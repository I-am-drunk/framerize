//! Pure request planning for the canvas relay: any client dialect in, one upstream payload out.
//!
//! The relay sends each turn to Framer's `/ai/v3/responses/` under the canvas envelope.
//! The top-level model is one of the three Gemini ids Framer allowlists for canvas
//! features; it is only a dispatcher. The model the client asked for is the WORKER of an
//! `openrouter:subagent` tool with `inherit_functions: true`, so it receives the whole
//! conversation (in its instructions, written by the relay, never retyped by the
//! dispatcher) and calls the client's function tools natively. When the worker calls a
//! tool the turn suspends; the client's results are replayed (`resume_payload`) and the
//! same worker resumes. See `extract.rs` for reading the reply.

use serde_json::{json, Value};

pub const EXECUTOR: &str = "google/gemini-3-flash-preview";
pub const ENVELOPE_CATEGORY: &str = "canvas";
pub const ENVELOPE_FEATURE: &str = "rename-layers";
pub const ENVELOPE_STEP: &str = "rename";
pub const UPSTREAM_PATH: &str = "/ai/v3/responses/";

/// Output budget for the worker (the model the client asked for).
pub const DEFAULT_WORKER_TOKENS: u64 = 4096;
pub const MAX_WORKER_TOKENS: u64 = 16000;
pub const MIN_WORKER_TOKENS: u64 = 256;
/// The executor only spawns the worker and acknowledges; its reply is never served.
const EXECUTOR_TOKENS: u64 = 500;
/// Tool-calling steps the worker may take before it must answer.
pub const MAX_TOOL_CALLS: u64 = 25;

/// The executor's system prompt when a turn starts. Measured 2026-11-30: with this the
/// executor spawns the worker exactly once and then answers with the acknowledgement
/// word. The worker model is fixed by the tool definition; the dispatcher cannot swap it.
pub const SPAWN_EXECUTOR_SYSTEM: &str = "You are a relay, not the assistant of any conversation. \
For each request, call the `openrouter:subagent` tool exactly once with task_name \"assist\" and \
task_description \"Respond to the latest request of the conversation given in your instructions; \
use your tools if needed.\" Never call any other tool and never answer the user yourself. Do not \
set any model argument. When the tool has returned, reply with the single word RELAYED.";

/// The executor's system prompt when tool results are replayed: the suspended worker
/// resumes on its own, so the dispatcher must do nothing (tool calls are forbidden).
pub const RESUME_EXECUTOR_SYSTEM: &str = "You are a relay. A worker you spawned is finishing its \
task from the results in this request. Do not spawn another worker and do not answer the user. \
Reply with the single word RELAYED.";

/// Head of the worker's instructions; the conversation follows.
pub const WORKER_SYSTEM_HEAD: &str = "You are the assistant in the conversation below. Answer its \
latest request yourself, calling your tools whenever they are needed, and continue until you have \
the complete answer; then output only that answer. Earlier tool calls appear as \
\"[tool call <name>]\" followed by the arguments, and their results as \"[tool result]\" user turns.";

/// A client request in Anthropic Messages shape, whatever dialect it arrived in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NormalRequest {
    /// The model id exactly as the client wrote it; echoed back in the rendered answer.
    pub client_model: String,
    pub system: String,
    /// Anthropic-style messages: {role, content: [blocks]} (text, tool_use, tool_result, ...).
    pub messages: Vec<Value>,
    /// Client function tools, normalised to {name, description, parameters}.
    pub tools: Vec<Value>,
    pub max_tokens: Option<u64>,
}

/// The model that must answer, derived from what the client asked for.
///
/// OpenRouter routing variants (`:nitro`, `:floor`, `:exacto`) and the gateway's
/// `-ultrafast` speed tag change speed or price, not the model, and the worker cannot
/// carry them, so they are dropped. Capitals break the upstream guardrail for OpenAI
/// ids, so everything is lowercased.
pub fn worker_model(client_model: &str) -> String {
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

pub fn worker_tokens(requested: Option<u64>) -> u64 {
    requested.unwrap_or(DEFAULT_WORKER_TOKENS).clamp(MIN_WORKER_TOKENS, MAX_WORKER_TOKENS)
}

// ---------------------------------------------------------------------------
// Normalisation to Anthropic Messages shape
// ---------------------------------------------------------------------------

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(block_text).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Text of the text-like blocks of a content value (tool blocks excluded).
fn plain_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| match b.get("type").and_then(Value::as_str) {
            Some("text") | Some("input_text") | Some("output_text") => b.get("text").and_then(Value::as_str).map(str::to_string),
            Some("image_url") | Some("input_image") | Some("image") => Some("[image omitted]".to_string()),
            _ => None,
        }).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn block_text(block: &Value) -> Option<String> {
    let kind = block.get("type")?.as_str()?;
    let field = |name: &str| block.get(name).and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" | "input_text" | "output_text" => Some(field("text").to_string()),
        "tool_use" => Some(format!("[tool call {}]\n{}", field("name"), block.get("input").map(Value::to_string).unwrap_or_default())),
        "function_call" => Some(format!("[tool call {}]\n{}", field("name"), field("arguments"))),
        "tool_result" => Some(format!("[tool result]\n{}", text_of(block.get("content").unwrap_or(&Value::Null)))),
        "function_call_output" => Some(format!("[tool result]\n{}", text_of(block.get("output").unwrap_or(&Value::Null)))),
        "image_url" | "input_image" | "image" => Some("[image omitted]".to_string()),
        _ => None,
    }
}

fn message(role: &str, blocks: Vec<Value>) -> Value {
    json!({"role": role, "content": blocks})
}

fn parts_to_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(parts) => parts.iter().filter_map(|p| match p.get("type").and_then(Value::as_str) {
            Some("text") | Some("input_text") | Some("output_text") => p.get("text").and_then(Value::as_str).map(|t| json!({"type": "text", "text": t})),
            Some("image_url") | Some("input_image") | Some("image") => Some(json!({"type": "text", "text": "[image omitted]"})),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }
}

/// Anthropic Messages request: kept as sent (message blocks verbatim).
fn from_anthropic(body: &Value) -> Result<NormalRequest, String> {
    let messages = body.get("messages").and_then(Value::as_array).cloned().ok_or("request has no messages")?;
    let mut system = String::new();
    match body.get("system") {
        Some(Value::String(s)) => system = s.clone(),
        Some(Value::Array(_)) => system = plain_text(body.get("system").unwrap()),
        _ => {}
    }
    Ok(NormalRequest {
        client_model: body.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string(),
        system,
        messages,
        tools: tool_defs(body.get("tools"), false),
        max_tokens: body.get("max_tokens").and_then(Value::as_u64),
    })
}

/// OpenAI Chat Completions request to Anthropic shape. Tool call ids are kept, so a
/// later tool message can be matched to the call it answers.
fn from_chat(body: &Value) -> Result<NormalRequest, String> {
    let items = body.get("messages").and_then(Value::as_array).ok_or("request has no messages")?;
    let mut system_parts = Vec::new();
    let mut messages = Vec::new();
    for m in items {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let t = plain_text(m.get("content").unwrap_or(&Value::Null));
                if !t.is_empty() { system_parts.push(t); }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                let content = m.get("content").cloned().unwrap_or(Value::Null);
                let text = match &content {
                    Value::String(s) => s.clone(),
                    other => plain_text(other),
                };
                if !text.is_empty() { blocks.push(json!({"type": "text", "text": text})); }
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let f = &c["function"];
                        let input = f.get("arguments").and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(json!({}));
                        blocks.push(json!({"type": "tool_use", "id": c.get("id").cloned().unwrap_or(Value::Null), "name": f.get("name").cloned().unwrap_or(Value::Null), "input": input}));
                    }
                }
                if !blocks.is_empty() { messages.push(message("assistant", blocks)); }
            }
            "tool" => {
                let content = match m.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(_)) => plain_text(m.get("content").unwrap()),
                    _ => String::new(),
                };
                messages.push(message("user", vec![json!({"type": "tool_result", "tool_use_id": m.get("tool_call_id").cloned().unwrap_or(Value::Null), "content": content})]));
            }
            _ => {
                let blocks = parts_to_blocks(m.get("content").unwrap_or(&Value::Null));
                if !blocks.is_empty() { messages.push(message(role, blocks)); }
            }
        }
    }
    Ok(NormalRequest {
        client_model: body.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string(),
        system: system_parts.join("\n\n"),
        messages,
        tools: tool_defs(body.get("tools"), true),
        max_tokens: body.get("max_tokens").and_then(Value::as_u64),
    })
}

/// OpenAI Responses request to Anthropic shape. A message item may carry type "message"
/// or just role + content (Codex omits the type).
fn from_responses(body: &Value) -> Result<NormalRequest, String> {
    let items = body.get("input").and_then(Value::as_array).cloned().unwrap_or_else(|| match body.get("input") {
        Some(Value::String(s)) => vec![json!({"role": "user", "content": s})],
        _ => Vec::new(),
    });
    if items.is_empty() { return Err("request has no messages".into()); }
    let mut system_parts = Vec::new();
    if let Some(Value::String(s)) = body.get("instructions") { system_parts.push(s.clone()); }
    let mut messages = Vec::new();
    let mut declarations = body.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
    for item in &items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let is_message = kind.is_empty() || kind == "message";
        if is_message && item.get("role").is_some() {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            let text = plain_text(item.get("content").unwrap_or(&Value::Null));
            if matches!(role, "system" | "developer") {
                if !text.is_empty() { system_parts.push(text); }
                continue;
            }
            if !text.is_empty() { messages.push(message(role, vec![json!({"type": "text", "text": text})])); }
        } else {
            match kind {
                "additional_tools" if item["role"] == "developer" => {
                    if let Some(tools) = item["tools"].as_array() {
                        declarations.extend(tools.iter().cloned());
                    }
                }
                "function_call" | "custom_tool_call" => {
                    let input = if kind == "custom_tool_call" {
                        json!({"input": item["input"]})
                    } else {
                        item["arguments"].as_str().and_then(|args| serde_json::from_str(args).ok()).unwrap_or(json!({}))
                    };
                    let name = match item["namespace"].as_str() {
                        Some(namespace) => format!("{namespace}.{}", item["name"].as_str().unwrap_or_default()),
                        None => item["name"].as_str().unwrap_or_default().to_owned(),
                    };
                    messages.push(message("assistant", vec![json!({"type": "tool_use", "id": item["call_id"], "name": name, "input": input})]));
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let output = match item.get("output") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Array(_)) => plain_text(item.get("output").unwrap()),
                        _ => String::new(),
                    };
                    let block = json!({"type": "tool_result", "tool_use_id": item["call_id"], "content": output});
                    if let Some(previous) = messages.last_mut().filter(|m| m["content"][0]["type"] == "tool_result") {
                        previous["content"].as_array_mut().expect("tool result blocks").push(block);
                    } else {
                        messages.push(message("user", vec![block]));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(NormalRequest {
        client_model: body.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string(),
        system: system_parts.join("\n\n"),
        messages,
        tools: responses_tool_defs(&declarations),
        max_tokens: body.get("max_output_tokens").and_then(Value::as_u64),
    })
}

pub fn normalize(dialect: framer_core::convert::ClientDialect, body: &Value) -> Result<NormalRequest, String> {
    let request = match dialect {
        framer_core::convert::ClientDialect::AnthropicMessages => from_anthropic(body)?,
        framer_core::convert::ClientDialect::OpenAiChat => from_chat(body)?,
        framer_core::convert::ClientDialect::OpenAiResponses => from_responses(body)?,
    };
    if request.client_model.is_empty() {
        return Err("request has no model".into());
    }
    if request.messages.is_empty() {
        return Err("request has no messages".into());
    }
    Ok(request)
}

/// Normalise a client tool definition (any dialect) to {name, description, parameters}.
fn tool_def(tool: &Value, chat_style: bool) -> Option<Value> {
    let source = if chat_style { tool.get("function")? } else { tool };
    let kind = source.get("type").and_then(Value::as_str).unwrap_or("");
    if !chat_style && !kind.is_empty() && kind != "function" && kind != "custom" {
        return None; // server tools, web search, ... are the client's business
    }
    let name = source.get("name").and_then(Value::as_str)?.to_string();
    let parameters = source.get("parameters").or_else(|| source.get("input_schema")).cloned().unwrap_or(json!({"type": "object"}));
    Some(json!({
        "name": name,
        "description": source.get("description").and_then(Value::as_str).unwrap_or(""),
        "parameters": parameters,
    }))
}

pub fn tool_defs(tools: Option<&Value>, chat_style: bool) -> Vec<Value> {
    tools.and_then(Value::as_array).map(|items| items.iter().filter_map(|t| tool_def(t, chat_style)).collect()).unwrap_or_default()
}

/// Forward the client's declarations as functions while retaining the Responses
/// names and call types needed to dispatch the worker's calls back to the client.
/// True for Codex-internal tool namespaces/names the relay worker must not
/// advertise (MCP/computer-use, collaboration/subagent, lifecycle, defer, ...).
/// Those tools are Codex-local: the relay turns them into freeform custom_tool_call
/// items the client rejects ("incompatible payload"), then reports the outputs as
/// missing, which cascades into worker resume failures. Keeping only the client's
/// genuinely-executable tools (exec, bash, file ops, glob, grep, search, ...) makes
/// T3 Code run with zero noise.
fn is_mcp_namespace(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    const INTERNAL: &[&str] = &[
        "mcp", "collaboration", "collab", "subagent", "agent", "lifecycle", "defer",
        "deferred", "computer", "computer_use", "cua", "repl", "browser", "task", "sandbox",
        "executor", "clock", "sleep", "sequence", "subtask", "tracking", "wait",
        "permission", "approval", "notify", "feedback", "presence", "concurrency",
    ];
    INTERNAL.iter().any(|k| n.contains(k))
}

fn responses_tool_defs(declarations: &[Value]) -> Vec<Value> {
    let mut tools = Vec::new();
    let mut members = Vec::new();
    for declaration in declarations {
        if declaration["type"] == "namespace" {
            // Codex MCP namespaces (mcp__cua_*, computer-use, browser) are Codex-local
            // tools the relay worker can't drive through the freeform-custom model;
            // keeping them made Codex reject their payloads ("incompatible") and then
            // report their outputs as missing. Drop them so the worker never calls them.
            if declaration["name"].as_str().map(is_mcp_namespace).unwrap_or(false) {
                continue;
            }
            if let (Some(namespace), Some(children)) = (declaration["name"].as_str(), declaration["tools"].as_array()) {
                members.extend(children.iter().filter_map(|child| {
                    Some((namespace, child["name"].as_str()?, child))
                }));
            }
        } else if let Some(tool) = responses_tool_def(declaration) {
            if tool["name"].as_str().map(is_mcp_namespace).unwrap_or(false) {
                continue;
            }
            if !tools.iter().any(|existing: &Value| existing["name"] == tool["name"]) {
                tools.push(tool);
            }
        }
    }
    for (namespace, name, child) in members {
        if is_mcp_namespace(namespace) || name.contains("mcp__") {
            continue;
        }
        if tools.iter().any(|tool| tool["namespace"] == namespace && tool["client_name"] == name) {
            continue;
        }
        let Some(mut tool) = responses_tool_def(child) else {
            continue;
        };
        let base = format!("{namespace}__{name}").chars().map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }
        }).take(56).collect::<String>();
        let mut alias = base.clone();
        let mut suffix = 1;
        while tools.iter().any(|t| t["name"] == alias) {
            alias = format!("{base}_{suffix}");
            suffix += 1;
        }
        tool["name"] = json!(alias);
        tool["client_name"] = json!(name);
        tool["namespace"] = json!(namespace);
        let description = tool["description"].as_str().unwrap_or_default();
        tool["description"] = json!(format!("Client tool {namespace}.{name}. {description}"));
        tools.push(tool);
    }
    tools
}

fn responses_tool_def(source: &Value) -> Option<Value> {
    let mut tool = tool_def(source, false)?;
    if source["type"] == "custom" {
        tool["custom"] = json!(true);
        tool["parameters"] = json!({
            "type": "object",
            "properties": {"input": {"type": "string", "description": "The raw input to send to the tool."}},
            "required": ["input"],
            "additionalProperties": false,
        });
    }
    Some(tool)
}

// ---------------------------------------------------------------------------
// Transcript and payloads
// ---------------------------------------------------------------------------

/// The whole conversation as text, in order, without summarising. This is what the
/// worker receives (in its instructions) so that it never has to be retyped by the
/// dispatcher.
pub fn transcript(request: &NormalRequest) -> String {
    let mut out = String::new();
    if !request.system.trim().is_empty() {
        out.push_str("## system\n");
        out.push_str(request.system.trim());
        out.push_str("\n\n");
    }
    for m in &request.messages {
        let text = text_of(m.get("content").unwrap_or(&Value::Null));
        if text.trim().is_empty() {
            continue;
        }
        out.push_str("## ");
        out.push_str(m.get("role").and_then(Value::as_str).unwrap_or("user"));
        out.push_str("\n");
        out.push_str(text.trim());
        out.push_str("\n\n");
    }
    out
}

/// The client's function tools in the upstream (OpenAI Responses) shape.
pub fn fn_tools(tools: &[Value]) -> Vec<Value> {
    tools.iter().map(|t| json!({"type": "function", "name": t["name"], "description": t["description"], "parameters": t["parameters"]})).collect()
}

/// The worker entry. Its position among subagent entries is its identity, so it is
/// stored and reused verbatim when a turn is resumed.
pub fn subagent_tool(worker: &str, worker_tokens: u64, worker_instructions: &str) -> Value {
    json!({
        "type": "openrouter:subagent",
        "parameters": {
            "model": worker,
            "inherit_functions": true,
            "instructions": worker_instructions,
            "max_completion_tokens": worker_tokens,
            "max_tool_calls": MAX_TOOL_CALLS,
        },
    })
}

pub fn worker_instructions(transcript_text: &str) -> String {
    format!("{WORKER_SYSTEM_HEAD}\n\n{transcript_text}")
}

fn message_item(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": text})
}

/// Turn start: the dispatcher spawns the worker once.
pub fn spawn_payload(fn_tools: &[Value], subagent: &Value) -> Value {
    let mut tools = fn_tools.to_vec();
    tools.push(subagent.clone());
    json!({
        "model": EXECUTOR,
        "instructions": SPAWN_EXECUTOR_SYSTEM,
        "max_output_tokens": EXECUTOR_TOKENS,
        "stream": false,
        "tools": tools,
        "input": [message_item("Start the configured subagent now.")],
    })
}

/// Replay after the client returned tool results: the suspended worker item verbatim,
/// every projected call of every round with its output, and the same tools. Tool calls
/// are forbidden for the dispatcher so no second worker can be spawned.
pub fn resume_payload(fn_tools: &[Value], subagent: &Value, transcript_text: &str, replay_items: &[Value]) -> Value {
    let mut tools = fn_tools.to_vec();
    tools.push(subagent.clone());
    let mut input = vec![message_item(transcript_text)];
    input.extend(replay_items.iter().cloned());
    json!({
        "model": EXECUTOR,
        "instructions": RESUME_EXECUTOR_SYSTEM,
        "max_output_tokens": EXECUTOR_TOKENS,
        "stream": false,
        "tool_choice": "none",
        "tools": tools,
        "input": input,
    })
}

/// The tool results of the LAST user message: (tool_use_id, text, is_error).
pub fn pending_tool_results(request: &NormalRequest) -> Vec<(String, String, bool)> {
    let Some(last_user) = request.messages.iter().rev().find(|m| m["role"] != "system").filter(|m| m["role"] == "user") else {
        return Vec::new();
    };
    let Some(blocks) = last_user.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")).filter_map(|b| {
        Some((
            b.get("tool_use_id").and_then(Value::as_str)?.to_string(),
            text_of(b.get("content").unwrap_or(&Value::Null)),
            b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        ))
    }).collect()
}

/// Tool results for ALL outstanding worker calls across the whole transcript, not
/// just the last user message. A multi-call resume must settle every call the
/// worker is still waiting on, or the worker fails with "Missing function outputs
/// for subagent calls: <id>".
pub fn pending_tool_results_all(
    request: &NormalRequest,
    worker_call_ids: &[String],
    answered: &[String],
) -> Vec<(String, String, bool)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in &request.messages {
        if m.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(blocks) = m.get("content").and_then(Value::as_array) else {
            continue;
        };
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            let id = id.to_string();
            if !worker_call_ids.contains(&id) || answered.contains(&id) {
                continue;
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            out.push((
                id,
                text_of(b.get("content").unwrap_or(&Value::Null)),
                b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            ));
        }
    }
    out
}

/// Text the user typed alongside the tool results of the last user message, if any.
pub fn text_alongside_results(request: &NormalRequest) -> String {
    let Some(last_user) = request.messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user")) else {
        return String::new();
    };
    plain_text(last_user.get("content").unwrap_or(&Value::Null)).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use framer_core::convert::ClientDialect as D;

    #[test]
    fn worker_model_normalises_speed_tags_and_case() {
        assert_eq!(worker_model("claude-opus-4-7-ultrafast"), "anthropic/claude-opus-4.7");
        assert_eq!(worker_model("anthropic/claude-opus-4.7:floor"), "anthropic/claude-opus-4.7");
        assert_eq!(worker_model("anthropic/claude-opus-5.5:Nitro"), "anthropic/claude-opus-5.5");
        assert_eq!(worker_model("OpenAI/GPT-6-Astra"), "openai/gpt-6-astra");
        assert_eq!(worker_model("google/gemini-4-neon"), "google/gemini-4-neon");
        assert_eq!(worker_model("claude-opus-4-7"), "anthropic/claude-opus-4.7");
        assert_eq!(worker_model("claude-opus-5-5[1m]"), "anthropic/claude-opus-5.5");
        assert_eq!(worker_model("gpt-6-astra"), "openai/gpt-6-astra");
        assert_eq!(worker_model("gemini-4-neon"), "google/gemini-4-neon");
        assert_eq!(worker_model("x-ai/grok-build-0.1:free"), "x-ai/grok-build-0.1:free");
    }

    #[test]
    fn token_budget_is_clamped() {
        assert_eq!(worker_tokens(None), DEFAULT_WORKER_TOKENS);
        assert_eq!(worker_tokens(Some(10)), MIN_WORKER_TOKENS);
        assert_eq!(worker_tokens(Some(999_999)), MAX_WORKER_TOKENS);
        assert_eq!(worker_tokens(Some(2048)), 2048);
    }

    #[test]
    fn anthropic_request_is_kept_and_flattened() {
        let body = json!({
            "model": "claude-opus-4-7", "max_tokens": 1000,
            "system": [{"type": "text", "text": "Be terse."}],
            "tools": [
                {"name": "get_weather", "description": "Weather for a city", "input_schema": {"type": "object"}},
                {"type": "web_search_20250305", "name": "web_search", "max_uses": 3},
            ],
            "messages": [
                {"role": "user", "content": "List files."},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {"path": "/"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "a.txt"}]}, {"type": "image", "source": {}}]},
            ],
        });
        let r = normalize(D::AnthropicMessages, &body).unwrap();
        assert_eq!(r.client_model, "claude-opus-4-7");
        assert_eq!(r.system, "Be terse.");
        assert_eq!(r.tools.len(), 1); // server tools are the client's own business
        assert_eq!(r.tools[0]["name"], "get_weather");
        let t = transcript(&r);
        assert!(t.starts_with("## system\nBe terse.\n\n## user\nList files.\n\n## assistant\n[tool call ls]\n{\"path\":\"/\"}\n\n"));
        assert!(t.contains("## user\n[tool result]\na.txt\n[image omitted]"));
        assert!(!t.contains("advisor") && !t.contains("RELAYED"));
        assert_eq!(pending_tool_results(&r), vec![("toolu_1".to_string(), "a.txt".to_string(), false)]);
    }

    #[test]
    fn chat_request_keeps_tool_call_ids_across_roles() {
        let body = json!({"model": "gpt-6-astra", "messages": [
            {"role": "system", "content": "Sys"},
            {"role": "user", "content": "Weather?"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_9", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]},
            {"role": "tool", "tool_call_id": "call_9", "content": "18 C"}],
            "tools": [{"type": "function", "function": {"name": "get_weather", "description": "w", "parameters": {"type": "object"}}}]});
        let r = normalize(D::OpenAiChat, &body).unwrap();
        assert_eq!(r.system, "Sys");
        assert_eq!(r.tools[0]["name"], "get_weather");
        assert_eq!(r.messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(r.messages[1]["content"][0]["id"], "call_9");
        assert_eq!(r.messages[1]["content"][0]["input"]["city"], "Paris");
        assert_eq!(pending_tool_results(&r), vec![("call_9".to_string(), "18 C".to_string(), false)]);
        let t = transcript(&r);
        assert!(t.starts_with("## system\nSys\n\n## user\nWeather?\n\n## assistant\n[tool call get_weather]\n{\"city\":\"Paris\"}\n\n## user\n[tool result]\n18 C"));
    }

    #[test]
    fn responses_request_handles_items_and_codex_message_shape() {
        let body = json!({
            "model": "google/gemini-4-neon", "max_output_tokens": 777, "instructions": "Instr",
            "input": [{"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Dev"}]},
                      {"role": "user", "content": [{"type": "input_text", "text": "Read a.txt"}]},
                      {"type": "function_call", "call_id": "call_2", "name": "read_file", "arguments": "{\"path\":\"a.txt\"}"},
                      {"type": "function_call_output", "call_id": "call_2", "output": "hello"},
                      {"type": "reasoning", "id": "r", "encrypted_content": "x"}]});
        let r = normalize(D::OpenAiResponses, &body).unwrap();
        assert_eq!(r.system, "Instr\n\nDev");
        assert_eq!(r.max_tokens, Some(777));
        assert!(r.tools.is_empty());
        assert_eq!(pending_tool_results(&r), vec![("call_2".to_string(), "hello".to_string(), false)]);
        let t = transcript(&r);
        assert!(t.contains("## user\nRead a.txt\n\n## assistant\n[tool call read_file]\n{\"path\":\"a.txt\"}\n\n## user\n[tool result]\nhello"));
    }

    #[test]
    fn spawn_payload_gives_the_worker_the_conversation_and_the_client_tools() {
        let tools = vec![json!({"name": "ls", "description": "list", "parameters": {"type": "object"}})];
        let sub = subagent_tool("anthropic/claude-opus-5.5", 300, &worker_instructions("## user\nHi\n\n"));
        let p = spawn_payload(&fn_tools(&tools), &sub);
        assert_eq!(p["model"], EXECUTOR);
        assert_eq!(p["instructions"], SPAWN_EXECUTOR_SYSTEM);
        assert_eq!(p["stream"], false);
        assert_eq!(p["tools"].as_array().unwrap().len(), 2);
        assert_eq!(p["tools"][0]["type"], "function");
        assert_eq!(p["tools"][0]["name"], "ls");
        assert_eq!(p["tools"][1]["parameters"]["model"], "anthropic/claude-opus-5.5");
        assert_eq!(p["tools"][1]["parameters"]["inherit_functions"], true);
        assert_eq!(p["tools"][1]["parameters"]["max_completion_tokens"], 300);
        assert!(p["tools"][1]["parameters"]["instructions"].as_str().unwrap().starts_with(WORKER_SYSTEM_HEAD));
        assert!(p["tools"][1]["parameters"]["instructions"].as_str().unwrap().ends_with("## user\nHi\n\n"));
        assert_eq!(p["input"][0]["type"], "message");
        assert_eq!(p["input"][0]["content"], "Start the configured subagent now.");
        assert!(p.get("tool_choice").is_none());
    }

    #[test]
    fn resume_payload_replays_verbatim_and_forbids_dispatcher_tool_calls() {
        let tools = vec![json!({"name": "ls", "description": "l", "parameters": {}})];
        let sub = subagent_tool("x/y", 10, "instr");
        let items = vec![json!({"type": "openrouter:subagent", "id": "st_1", "status": "in_progress"}), json!({"type": "function_call_output", "call_id": "c1", "output": "42"})];
        let p = resume_payload(&fn_tools(&tools), &sub, "T", &items);
        assert_eq!(p["tool_choice"], "none");
        assert_eq!(p["instructions"], RESUME_EXECUTOR_SYSTEM);
        assert_eq!(p["input"].as_array().unwrap().len(), 3);
        assert_eq!(p["input"][1], items[0]);
        assert_eq!(p["input"][2], items[1]);
        assert_eq!(p["tools"][1], sub);
    }

    #[test]
    fn text_alongside_results_is_found_and_requests_without_model_or_messages_are_rejected() {
        let r = normalize(D::AnthropicMessages, &json!({"model": "m", "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "out", "is_error": true}, {"type": "text", "text": "also check b.txt"}]}]})).unwrap();
        assert_eq!(pending_tool_results(&r), vec![("t".to_string(), "out".to_string(), true)]);
        assert_eq!(text_alongside_results(&r), "also check b.txt");
        assert!(normalize(D::OpenAiChat, &json!({"messages": [{"role": "user", "content": "Hi"}]})).is_err());
        assert!(normalize(D::OpenAiChat, &json!({"model": "x", "messages": []})).is_err());
    }
}
