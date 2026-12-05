//! Translation between a client's dialect and the one request Framer answers.
//!
//! The requested model is the top-level request on the paid workspace (measured
//! 2026-12-05: Fable 5.2 and Opus 5.5 answer directly, stream their text, call
//! functions natively and take the results back). No dispatcher, no worker.
//! The request always streams: a reply that is not streamed is silent while the
//! model thinks and the connection dies at about 60 seconds (measured: a 150
//! second turn failed non-streamed at 60.8 s and completed streamed).

use serde_json::{json, Value};

pub const UPSTREAM_PATH: &str = "/ai/v3/responses/";
/// The largest output budget passed through.
pub const MAX_OUTPUT_TOKENS: u64 = 128000;

/// The upstream id for what the client asked for.
///
/// OpenRouter routing variants (`:nitro`, `:floor`, `:exacto`) and the `-ultrafast`
/// speed tag change speed or price, not the model, and are dropped. Capitals
/// break the upstream guardrail for OpenAI ids, so everything is lowercased.
pub fn model_id(client_model: &str) -> String {
    let trimmed = client_model.trim();
    // Claude Code style context-window tags such as "[1m]" are not part of the id.
    let untagged = trimmed.split('[').next().unwrap_or(trimmed).trim();
    let base = untagged.strip_suffix("-ultrafast").unwrap_or(untagged);
    let stem = match base.rsplit_once(':') {
        Some((stem, suffix)) if matches!(suffix.to_ascii_lowercase().as_str(), "nitro" | "floor" | "exacto") => stem,
        _ => base,
    };
    let lower = stem.to_ascii_lowercase();
    if lower.contains('/') {
        return lower;
    }
    // A bare catalog name such as "claude-opus-4-7" names the dotted id "claude-opus-4.7".
    let dotted = match lower.rsplit_once('-') {
        Some((head, tail)) if tail.len() <= 2 && tail.bytes().all(|b| b.is_ascii_digit())
            && head.ends_with(|c: char| c.is_ascii_digit()) => format!("{head}.{tail}"),
        _ => lower.clone(),
    };
    let owner = match dotted.as_str() {
        id if id.starts_with("claude") || id.starts_with("opus") || id.starts_with("sonnet")
            || id.starts_with("haiku") || id.starts_with("fable") => "anthropic",
        id if id.starts_with("gpt-") => "openai",
        id if id.starts_with("gemini") => "google",
        id if id.starts_with("glm") => "z-ai",
        id if id.starts_with("kimi") => "moonshotai",
        id if id.starts_with("grok") => "x-ai",
        _ => return dotted,
    };
    format!("{owner}/{dotted}")
}

/// The speed tier a client asked for, when it asked: `priority` for fast mode,
/// `ultrafast` for OpenAI models only (the only ones that sell it).
pub fn speed_tier(body: &Value, client_model: &str) -> Option<&'static str> {
    let model = client_model.to_ascii_lowercase();
    let flag = |name: &str, values: &[&str]| body[name].as_str().is_some_and(|v| values.contains(&v));
    let asked_fast = flag("speed", &["fast", "ultrafast"])
        || flag("service_tier", &["priority", "fast", "ultrafast"])
        || model.contains("ultrafast")
        || model.contains(":nitro");
    if !asked_fast {
        return None;
    }
    let asked_ultra = flag("speed", &["ultrafast"])
        || flag("service_tier", &["ultrafast"])
        || model.contains("ultrafast");
    match (asked_ultra, model.starts_with("gpt-") || model.starts_with("openai/gpt-")) {
        (true, true) => Some("ultrafast"),
        _ => Some("priority"),
    }
}

/// The body Framer returned, as one JSON document. A stream is `data: {...}`
/// events ending in `data: [DONE]`; the completed event carries the whole
/// response, the same object a non-stream reply is.
pub fn completed(body: &str) -> String {
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    if events.is_empty() {
        return body.trim_start().to_string();
    }
    // The last event that ends the response; an unfinished stream falls back to
    // its last event, which the reader then reports.
    let ends = |event: &Value| {
        event["type"].as_str().is_some_and(|t| {
            matches!(t, "response.completed" | "response.incomplete" | "response.failed" | "error")
        })
    };
    let last = events.iter().rev().find(|e| ends(e)).or_else(|| events.last()).cloned().unwrap_or(Value::Null);
    match &last["response"] {
        Value::Object(_) => last["response"].to_string(),
        _ => last.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Anthropic Messages -> Responses
// ---------------------------------------------------------------------------

/// The name a tool is declared and called under upstream.
fn wire_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(64)
        .collect()
}

/// One client tool, with the name to give back to the client.
#[derive(Clone)]
pub struct Tool {
    /// The name on the wire.
    pub wire: String,
    /// The name the client declared.
    pub name: String,
    /// The client's namespace, when it declared one.
    pub namespace: Option<String>,
}

fn client_tool(source: &Value, name: &str, namespace: Option<&str>) -> Option<Tool> {
    if source["type"].as_str().is_some_and(|kind| kind != "custom") {
        return None; // server tools (web search, ...) are the client's business
    }
    let namespace = namespace.or_else(|| source["namespace"].as_str()).map(str::to_string);
    let wire = match &namespace {
        Some(namespace) => wire_name(&format!("{namespace}__{name}")),
        None => wire_name(name),
    };
    Some(Tool { wire, name: name.to_string(), namespace })
}

fn anthropic_tools(body: &Value) -> Vec<Tool> {
    body["tools"]
        .as_array()
        .map(|tools| tools.iter().filter_map(|t| client_tool(t, t["name"].as_str()?, None)).collect())
        .unwrap_or_default()
}

fn image_part(block: &Value) -> Option<Value> {
    let url = match block["source"]["type"].as_str()? {
        "base64" => format!(
            "data:{};base64,{}",
            block["source"]["media_type"].as_str().unwrap_or("image/png"),
            block["source"]["data"].as_str().unwrap_or_default()
        ),
        "url" => block["source"]["url"].as_str()?.to_string(),
        _ => return None,
    };
    Some(json!({"type": "input_image", "image_url": url}))
}

fn result_text(block: &Value) -> String {
    match &block["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part["type"].as_str() {
                Some("text") => part["text"].as_str().unwrap_or_default().to_string(),
                Some("image") => "[image omitted]".to_string(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn item(role: &str, parts: Vec<Value>) -> Value {
    json!({"type": "message", "role": role, "content": parts})
}

fn text_part(role: &str, text: &str) -> Value {
    let kind = if role == "assistant" { "output_text" } else { "input_text" };
    json!({"type": kind, "text": text})
}

/// The client's messages as Responses input items, in order. Model tool calls
/// are `function_call` items and their results `function_call_output` items, so
/// a turn resumes on the client's own history.
fn anthropic_input(messages: &[Value], tools: &[Tool]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let mut parts: Vec<Value> = Vec::new();
        let mut flush = |parts: &mut Vec<Value>, out: &mut Vec<Value>| {
            if !parts.is_empty() {
                out.push(item(role, std::mem::take(parts)));
            }
        };
        match &message["content"] {
            Value::String(text) => parts.push(text_part(role, text)),
            Value::Array(blocks) => {
                for block in blocks {
                    match block["type"].as_str().unwrap_or("") {
                        "text" => parts.push(text_part(role, block["text"].as_str().unwrap_or_default())),
                        "image" => {
                            if let Some(image) = image_part(block) {
                                parts.push(image);
                            }
                        }
                        "tool_use" => {
                            flush(&mut parts, &mut out);
                            let tool = tools.iter().find(|t| t.name == block["name"].as_str().unwrap_or("")).map(|t| t.wire.as_str());
                            out.push(json!({
                                "type": "function_call",
                                "call_id": block["id"],
                                "name": tool.unwrap_or_else(|| block["name"].as_str().unwrap_or("")),
                                "arguments": block["input"].to_string(),
                            }));
                        }
                        "tool_result" => {
                            flush(&mut parts, &mut out);
                            out.push(json!({"type": "function_call_output", "call_id": block["tool_use_id"], "output": result_text(block)}));
                        }
                        // Thinking blocks are the model's own; it does not take them back.
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        flush(&mut parts, &mut out);
    }
    out
}

/// `reasoning.effort` from what the client asked for.
fn anthropic_effort(body: &Value) -> Option<&'static str> {
    let named = |effort: &str| match effort {
        "max" => Some("xhigh"),
        "low" | "medium" | "high" | "xhigh" => Some(match effort {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            _ => "xhigh",
        }),
        _ => None,
    };
    if let Some(effort) = body.pointer("/output_config/effort").and_then(Value::as_str).and_then(named) {
        return Some(effort);
    }
    match body.pointer("/thinking/budget_tokens").and_then(Value::as_u64)? {
        0..=7999 => Some("low"),
        8000..=31999 => Some("medium"),
        32000..=63999 => Some("high"),
        _ => Some("xhigh"),
    }
}

/// An Anthropic Messages request as a Responses request, and the client's tools.
pub fn from_anthropic(body: &Value) -> Result<(Value, Vec<Tool>), String> {
    let client_model = body["model"].as_str().unwrap_or("").trim();
    if client_model.is_empty() {
        return Err("request has no model".into());
    }
    let messages = body["messages"].as_array().filter(|m| !m.is_empty()).ok_or("request has no messages")?;
    let tools = anthropic_tools(body);
    let system = match &body["system"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .map(|b| b["text"].as_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    };
    let mut request = json!({
        "model": model_id(client_model),
        "input": anthropic_input(messages, &tools),
        "stream": true,
        "max_output_tokens": body["max_tokens"].as_u64().unwrap_or(4096).clamp(1, MAX_OUTPUT_TOKENS),
    });
    if !system.trim().is_empty() {
        request["instructions"] = json!(system);
    }
    if !tools.is_empty() {
        request["tools"] = Value::Array(
            body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    client_tool(t, t["name"].as_str()?, None)?;
                    Some(json!({
                        "type": "function",
                        "name": tools.iter().find(|w| w.name == t["name"].as_str().unwrap_or("")).map(|w| w.wire.as_str()),
                        "description": t["description"].as_str().unwrap_or(""),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type": "object"})),
                    }))
                })
                .collect(),
        );
    }
    request["tool_choice"] = match body.pointer("/tool_choice/type").and_then(Value::as_str) {
        Some("any") => json!("required"),
        Some("tool") => json!({"type": "function", "name": tools
            .iter()
            .find(|t| t.name == body.pointer("/tool_choice/name").and_then(Value::as_str).unwrap_or(""))
            .map(|t| t.wire.as_str())
            .unwrap_or("")}),
        Some("none") => json!("none"),
        _ => json!("auto"),
    };
    if let Some(effort) = anthropic_effort(body) {
        request["reasoning"] = json!({"effort": effort});
    }
    for name in ["temperature", "top_p"] {
        if body[name].is_number() {
            request[name] = body[name].clone();
        }
    }
    Ok((request, tools))
}

// ---------------------------------------------------------------------------
// Responses -> the client's dialect
// ---------------------------------------------------------------------------

/// Framer's completed response as the gateway's assembled answer.
pub fn assembled(response: &Value, tools: &[Tool]) -> framer_core::convert::AssembledResponse {
    let mut content: Vec<Value> = Vec::new();
    let mut calls = 0;
    for item in response["output"].as_array().into_iter().flatten() {
        match item["type"].as_str().unwrap_or("") {
            "message" => {
                let text: String = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "output_text")
                    .map(|part| part["text"].as_str().unwrap_or_default())
                    .collect();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
            }
            "function_call" => {
                calls += 1;
                let wire = item["name"].as_str().unwrap_or("");
                let tool = tools.iter().find(|t| t.wire == wire);
                let mut block = json!({
                    "type": "tool_use",
                    "id": item["call_id"],
                    "name": tool.map(|t| t.name.as_str()).unwrap_or(wire),
                    "input": item["arguments"].as_str().and_then(|a| serde_json::from_str::<Value>(a).ok()).unwrap_or(json!({})),
                });
                if let Some(namespace) = tool.and_then(|t| t.namespace.as_deref()) {
                    block["namespace"] = json!(namespace);
                }
                content.push(block);
            }
            _ => {}
        }
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let stop = if calls > 0 {
        "tool_use"
    } else if response["status"] == "incomplete" && response.pointer("/incomplete_details/reason").and_then(Value::as_str) == Some("max_output_tokens") {
        "max_tokens"
    } else {
        "end_turn"
    };
    let tokens = |name: &str| response.pointer(&format!("/usage/{name}")).and_then(Value::as_u64).unwrap_or(0);
    let (input_tokens, output_tokens) = (tokens("input_tokens"), tokens("output_tokens"));
    framer_core::convert::AssembledResponse {
        id: response["id"].as_str().unwrap_or_default().to_string(),
        content,
        stop_reason: stop.to_string(),
        stop_sequence: None,
        usage: json!({"input_tokens": input_tokens, "output_tokens": output_tokens}),
        input_tokens,
        output_tokens,
        chunks: 1,
        metered_chunks: 0,
    }
}

/// Framer's completed response as a chat completion.
pub fn chat_completion(response: &Value, client_model: &str) -> Value {
    let answer = assembled(response, &[]);
    let tool_calls: Vec<Value> = answer
        .content
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| json!({"id": b["id"], "type": "function", "function": {"name": b["name"], "arguments": b["input"].to_string()}}))
        .collect();
    let text: String = answer
        .content
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("");
    let mut message = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text) }});
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let finish = match answer.stop_reason.as_str() {
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        _ => "stop",
    };
    json!({
        "id": answer.id,
        "object": "chat.completion",
        "created": 0,
        "model": client_model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": {"prompt_tokens": answer.input_tokens, "completion_tokens": answer.output_tokens,
            "total_tokens": answer.input_tokens + answer.output_tokens},
    })
}

// ---------------------------------------------------------------------------
// OpenAI Chat Completions -> Responses
// ---------------------------------------------------------------------------

/// A chat request as a Responses request. Tool call ids are kept, so a later
/// tool message is the output of the call it answers.
pub fn from_chat(body: &Value) -> Result<Value, String> {
    let client_model = body["model"].as_str().unwrap_or("").trim();
    if client_model.is_empty() {
        return Err("request has no model".into());
    }
    let messages = body["messages"].as_array().filter(|m| !m.is_empty()).ok_or("request has no messages")?;
    let mut input = Vec::new();
    let mut system = Vec::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        if matches!(role, "system" | "developer") {
            if let Some(text) = message["content"].as_str() {
                system.push(text.to_string());
            }
            continue;
        }
        if role == "tool" {
            input.push(json!({"type": "function_call_output", "call_id": message["tool_call_id"], "output": message["content"].as_str().unwrap_or_default()}));
            continue;
        }
        let mut parts = Vec::new();
        match &message["content"] {
            Value::String(text) if !text.is_empty() => parts.push(text_part(role, text)),
            Value::Array(blocks) => {
                for block in blocks {
                    match block["type"].as_str().unwrap_or("") {
                        "text" => parts.push(text_part(role, block["text"].as_str().unwrap_or_default())),
                        "image_url" => parts.push(json!({"type": "input_image", "image_url": block["image_url"]["url"]})),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            input.push(item(role, parts));
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            input.push(json!({
                "type": "function_call",
                "call_id": call["id"],
                "name": call["function"]["name"],
                "arguments": call["function"]["arguments"].as_str().unwrap_or("{}"),
            }));
        }
    }
    let mut request = json!({"model": model_id(client_model), "input": input, "stream": true});
    if !system.is_empty() {
        request["instructions"] = json!(system.join("\n\n"));
    }
    let tools: Vec<Value> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "function")
        .map(|t| json!({"type": "function", "name": t["function"]["name"], "description": t["function"]["description"], "parameters": t["function"]["parameters"]}))
        .collect();
    if !tools.is_empty() {
        request["tools"] = Value::Array(tools);
    }
    request["tool_choice"] = match &body["tool_choice"] {
        Value::String(choice) => match choice.as_str() {
            "required" => json!("required"),
            "none" => json!("none"),
            _ => json!("auto"),
        },
        Value::Object(_) => json!({"type": "function", "name": body["tool_choice"]["function"]["name"]}),
        _ => json!("auto"),
    };
    let max = body["max_completion_tokens"].as_u64().or_else(|| body["max_tokens"].as_u64());
    if let Some(max) = max {
        request["max_output_tokens"] = json!(max.clamp(1, MAX_OUTPUT_TOKENS));
    }
    for name in ["temperature", "top_p"] {
        if body[name].is_number() {
            request[name] = body[name].clone();
        }
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_ids_are_lowercased_prefixed_and_untagged() {
        assert_eq!(model_id("claude-opus-5-5"), "anthropic/claude-opus-5.5");
        assert_eq!(model_id("Claude-Fable-5.2[1m]"), "anthropic/claude-fable-5.2");
        assert_eq!(model_id("gpt-6-astra-ultrafast"), "openai/gpt-6-astra");
        assert_eq!(model_id("openrouter/auto"), "openrouter/auto");
    }

    #[test]
    fn fast_is_priority_and_ultrafast_is_openai_only() {
        assert_eq!(speed_tier(&json!({"speed": "fast"}), "claude-opus-5-5"), Some("priority"));
        assert_eq!(speed_tier(&json!({}), "gpt-6-astra-ultrafast"), Some("ultrafast"));
        assert_eq!(speed_tier(&json!({"speed": "ultrafast"}), "claude-opus-5-5"), Some("priority"));
        assert_eq!(speed_tier(&json!({}), "claude-opus-5-5"), None);
    }

    #[test]
    fn completed_takes_the_response_of_the_last_ending_event() {
        let body = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"a\",\"status\":\"in_progress\"}}\n\n\
            data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n\
            data: {\"type\":\"response.completed\",\"response\":{\"id\":\"a\",\"status\":\"completed\"}}\n\n\
            data: [DONE]\n";
        let done: Value = serde_json::from_str(&completed(body)).unwrap();
        assert_eq!(done["status"], "completed");
        assert_eq!(completed("  {\"id\":\"a\"}"), "{\"id\":\"a\"}");
        let cut = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"a\",\"status\":\"in_progress\"}}\n";
        assert_eq!(serde_json::from_str::<Value>(&completed(cut)).unwrap()["status"], "in_progress");
    }

    #[test]
    fn anthropic_history_becomes_native_calls_and_outputs() {
        let body = json!({
            "model": "claude-fable-5-2", "max_tokens": 64000, "system": [{"type": "text", "text": "Be brief."}],
            "tools": [{"name": "Bash", "description": "run", "input_schema": {"type": "object"}},
                      {"name": "search", "namespace": "fs", "description": "find", "input_schema": {"type": "object"}},
                      {"type": "web_search_20250305", "name": "web_search"}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "list files"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}}]},
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "..."}, {"type": "text", "text": "Looking."},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
                    {"type": "tool_use", "id": "toolu_2", "name": "search", "namespace": "fs", "input": {"q": "a"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "README.md"},
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "text", "text": "a.txt"}], "is_error": true},
                    {"type": "text", "text": "go on"}]},
            ],
            "tool_choice": {"type": "any"}, "output_config": {"effort": "max"},
        });
        let (request, tools) = from_anthropic(&body).unwrap();
        assert_eq!(request["model"], "anthropic/claude-fable-5.2");
        assert_eq!(request["stream"], true);
        assert_eq!(request["max_output_tokens"], 64000);
        assert_eq!(request["instructions"], "Be brief.");
        assert_eq!(request["tool_choice"], "required");
        assert_eq!(request["reasoning"]["effort"], "xhigh");
        assert_eq!(request["tools"].as_array().unwrap().len(), 2);
        let names: Vec<&str> = request["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Bash", "fs__search"]);
        let input = request["input"].as_array().unwrap();
        let kinds: Vec<&str> = input.iter().map(|i| i["type"].as_str().unwrap_or("")).collect();
        assert_eq!(kinds, ["message", "message", "function_call", "function_call", "function_call_output", "function_call_output", "message"]);
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(input[3]["name"], "fs__search");
        assert_eq!(input[5]["call_id"], "toolu_2");
        assert_eq!(input[6]["content"][0]["text"], "go on");
        assert_eq!(tools.iter().find(|t| t.name == "search").unwrap().namespace.as_deref(), Some("fs"));
    }

    #[test]
    fn an_answer_with_calls_returns_to_the_client_in_its_own_names() {
        let tools = [Tool { wire: "fs__search".into(), name: "search".into(), namespace: Some("fs".into()) }];
        let response = json!({"id": "resp_1", "status": "completed", "output": [
            {"type": "reasoning", "encrypted_content": "x"},
            {"type": "message", "content": [{"type": "output_text", "text": "Found."}]},
            {"type": "function_call", "call_id": "call_1", "name": "fs__search", "arguments": "{\"q\":\"a\"}"}
        ], "usage": {"input_tokens": 12, "output_tokens": 7}});
        let answer = assembled(&response, &tools);
        assert_eq!(answer.stop_reason, "tool_use");
        assert_eq!(answer.input_tokens, 12);
        assert_eq!(answer.content[0]["text"], "Found.");
        assert_eq!(answer.content[1]["name"], "search");
        assert_eq!(answer.content[1]["namespace"], "fs");
        assert_eq!(answer.content[1]["input"]["q"], "a");
        let chat = chat_completion(&response, "claude-fable-5-2");
        assert_eq!(chat["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(chat["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "fs__search");
        assert_eq!(chat["usage"]["total_tokens"], 19);
    }

    #[test]
    fn a_cut_off_answer_says_so_and_an_empty_one_still_has_a_block() {
        let cut = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []});
        let answer = assembled(&cut, &[]);
        assert_eq!(answer.stop_reason, "max_tokens");
        assert_eq!(answer.content[0]["type"], "text");
        assert_eq!(assembled(&json!({"status": "completed", "output": []}), &[]).stop_reason, "end_turn");
    }

    #[test]
    fn chat_history_and_tool_declarations_translate() {
        let body = json!({"model": "gpt-6.2-astra", "messages": [
            {"role": "system", "content": "sys"}, {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "out"}],
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}, {"type": "web_search"}],
            "tool_choice": {"type": "function", "function": {"name": "f"}}, "max_tokens": 500});
        let request = from_chat(&body).unwrap();
        assert_eq!(request["model"], "openai/gpt-6.2-astra");
        assert_eq!(request["instructions"], "sys");
        assert_eq!(request["max_output_tokens"], 500);
        assert_eq!(request["tool_choice"]["name"], "f");
        assert_eq!(request["tools"].as_array().unwrap().len(), 1);
        let input = request["input"].as_array().unwrap();
        assert_eq!(input.iter().map(|i| i["type"].as_str().unwrap()).collect::<Vec<_>>(), ["message", "function_call", "function_call_output"]);
    }

    #[test]
    fn requests_without_a_model_or_messages_are_refused() {
        assert!(from_anthropic(&json!({"messages": [{"role": "user", "content": "x"}]})).is_err());
        assert!(from_anthropic(&json!({"model": "m", "messages": []})).is_err());
        assert!(from_chat(&json!({"model": "m"})).is_err());
    }
}
