//! Pure reply reading for the canvas relay: Framer's Responses JSON in, either the
//! worker's answer or the worker's native tool calls out.
//!
//! Only the `openrouter:subagent` worker is ever served. A turn that carries projected
//! `function_call` items (those with a `subagent_id`) is a suspension: the worker
//! called client tools and waits for their results. Otherwise the worker item must be
//! completed with an `outcome` and must name the model the client asked for. Anything
//! else (the worker failed, no worker ran, a different model answered, an upstream
//! error object) is an error. The relay never serves the dispatcher's own words and
//! never silently swaps models.

use serde_json::Value;

pub const WORKER_ITEM: &str = "openrouter:subagent";

/// One native tool call made by the worker.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// The id the client will see on the tool_use block and echo back with its result.
    pub id: String,
    pub name: String,
    /// The arguments exactly as upstream serialised them.
    pub arguments: String,
    /// The projected item, verbatim; it must be replayed to resume the worker.
    pub item: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The worker called tools. `worker_item` is the suspended worker item, verbatim,
    /// on the first suspension of a turn; a later suspension of the same worker does
    /// not restate it, so it is absent then and the caller supplies the stored one.
    Suspend { worker_item: Option<Value>, calls: Vec<Call> },
    /// The worker finished. `id` is the upstream generation id.
    Answer { id: String, text: String, model: String, input_tokens: u64, output_tokens: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExtractError {
    /// The body was not a JSON object at all (transport garbage, HTML error page).
    NotJson(String),
    /// Framer or OpenRouter returned an error object (allowlist refusal, guardrail, ...).
    Upstream(String),
    /// No worker ran: the dispatcher answered without spawning one.
    NoWorker,
    /// The worker item is present but failed.
    WorkerFailed(String),
    /// The worker answered with a model other than the one requested.
    WrongModel { wanted: String, got: String },
    /// The completed worker item does not say which model answered.
    WorkerUnverified,
    /// A suspension without any tool call, or a completed worker with no usable outcome.
    Empty,
}

impl std::fmt::Display for ExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson(head) => write!(f, "upstream reply was not JSON: {head}"),
            Self::Upstream(message) => write!(f, "upstream error: {message}"),
            Self::NoWorker => write!(f, "the dispatcher did not start the worker"),
            Self::WorkerFailed(message) => write!(f, "worker failed: {message}"),
            Self::WrongModel { wanted, got } => write!(f, "worker answered as {got}, not the requested {wanted}"),
            Self::WorkerUnverified => write!(f, "the worker did not report which model answered"),
            Self::Empty => write!(f, "the worker returned no text (its token budget may be too small)"),
        }
    }
}

/// The body Framer returned, as one JSON document. A stream is `data: {...}`
/// events ending in `data: [DONE]`; the completed event carries the whole
/// response, the same object a non-stream reply is.
pub fn completed(body: &str) -> String {
    let events: Vec<Value> = body.lines()
        .filter_map(|line| line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:")))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .collect();
    if events.is_empty() {
        return body.trim_start().to_string();
    }
    let terminal = |event: &&Value| event["type"].as_str().is_some_and(|t| t.starts_with("response.") || t == "error")
        && !event["type"].as_str().is_some_and(|t| t.ends_with("created") || t.ends_with("in_progress"));
    let last = events.iter().rev().find(terminal).or_else(|| events.last()).expect("events is not empty");
    match &last["response"] {
        Value::Object(_) => last["response"].to_string(),
        _ => last.to_string(),
    }
}

pub fn read(body: &str, wanted: &str) -> Result<Reply, ExtractError> {
    // Framer prefixes the JSON with blank whitespace lines.
    let start = body.find('{').ok_or_else(|| ExtractError::NotJson(body.chars().take(120).collect()))?;
    let value: Value = serde_json::from_str(&body[start..])
        .map_err(|_| ExtractError::NotJson(body[start..].chars().take(120).collect()))?;
    if let Some(error) = value.get("error").filter(|e| e.is_object() || e.is_string()) {
        return Err(ExtractError::Upstream(error.to_string()));
    }
    let output = value.get("output").and_then(Value::as_array).cloned().unwrap_or_default();

    // Native calls: projected function_call items carry the worker's id.
    let mut calls = Vec::new();
    for item in &output {
        if item.get("type").and_then(Value::as_str) == Some("function_call") && item.get("subagent_id").is_some() {
            let (Some(id), Some(name)) = (item.get("call_id").and_then(Value::as_str), item.get("name").and_then(Value::as_str)) else {
                return Err(ExtractError::Empty);
            };
            calls.push(Call {
                id: id.to_string(),
                name: name.to_string(),
                arguments: item.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                item: item.clone(),
            });
        }
    }
    let workers: Vec<&Value> = output.iter().filter(|i| i.get("type").and_then(Value::as_str) == Some(WORKER_ITEM)).collect();
    if !calls.is_empty() {
        let worker_item = match workers
            .iter()
            .find(|w| w.get("status").and_then(Value::as_str) == Some("in_progress"))
            .or_else(|| workers.first())
        {
            Some(w) => Some((*w).clone()),
            None => None,
        };
        return Ok(Reply::Suspend { worker_item, calls });
    }
    let Some(worker) = workers.iter().rev().find(|w| w.get("status").and_then(Value::as_str) == Some("completed")) else {
        if let Some(failed) = workers.iter().find(|w| matches!(w.get("status").and_then(Value::as_str), Some("error") | Some("failed"))) {
            let reason = failed
                .get("error")
                .or_else(|| failed.get("outcome"))
                .or_else(|| failed.get("message"))
                .map(Value::to_string)
                .unwrap_or_else(|| failed.to_string());
            if let Some(outcome) = failed.get("outcome").and_then(Value::as_str) {
                return Err(ExtractError::WorkerFailed(format!("outcome: {outcome} | {reason}")));
            }
            return Err(ExtractError::WorkerFailed(reason));
        }
        return Err(if workers.is_empty() { ExtractError::NoWorker } else { ExtractError::Empty });
    };
    let model = worker.get("model").and_then(Value::as_str).unwrap_or("");
    if model.is_empty() {
        return Err(ExtractError::WorkerUnverified);
    }
    if model != wanted {
        return Err(ExtractError::WrongModel { wanted: wanted.to_string(), got: model.to_string() });
    }
    let text = worker.get("outcome").and_then(Value::as_str).unwrap_or("").to_string();
    // Role confusion guard: the worker echoing the dispatcher's acknowledgement word
    // is not the client's answer.
    let normalized = text.trim().trim_matches(|c| c == '.' || c == '!' || c == '`').to_ascii_lowercase();
    if text.trim().is_empty() || normalized == "relayed" {
        return Err(ExtractError::Empty);
    }
    let number = |name: &str| value.pointer(&format!("/usage/{name}")).and_then(Value::as_u64).unwrap_or(0);
    Ok(Reply::Answer {
        id: value.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
        text,
        model: model.to_string(),
        input_tokens: number("input_tokens"),
        output_tokens: number("output_tokens"),
    })
}

/// The worker's call as a tool_use block for the client; `id` is the id the client
/// echoes back, so it must stay exactly as upstream issued it.
pub fn tool_use_block(call: &Call) -> Value {
    let input = serde_json::from_str::<Value>(&call.arguments).unwrap_or(serde_json::json!({}));
    serde_json::json!({"type": "tool_use", "id": call.id, "name": call.name, "input": input})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(output: serde_json::Value, status: &str) -> String {
        format!(r#"
         {{"id":"gen-1796054700-AbDZo3aKTI5YRHtaVRUg","object":"response","created_at":1796054700,
          "model":"google/gemini-3-flash-preview","status":"{status}","completed_at":1796054706,
          "output":{output},"error":null,
          "usage":{{"input_tokens":53311,"output_tokens":99,"total_tokens":53410,"cost":0.169}}}}"#, output = output)
    }
    /// The dispatcher's acknowledgement message, as it appears in every reply.
    fn relayed() -> Value {
        json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"RELAYED"}]})
    }
    const WANTED: &str = "anthropic/claude-opus-5.5";

    #[test]
    fn a_suspension_yields_the_workers_native_calls_and_the_suspended_item() {
        // Shape captured from a live reply on 2026-11-30.
        let output = json!([
            {"type":"reasoning","id":"rs_1","status":"completed","summary":[],"encrypted_content":"x"},
            {"type":"openrouter:subagent","id":"st_tmp_bcwzgzb6hp9","call_id":"call_1151588134000178261","status":"in_progress","task_name":"assist","task_description":"Answer concisely."},
            {"type":"function_call","id":"fc_tmp_6k74cdp51v6","call_id":"toolu_01Ft5D9WiUSLnwxN7mpux6f3","status":"completed","name":"get_weather","arguments":"{\"city\": \"Paris\"}","subagent_id":"call_1151588134000178261","subagent_items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"x"}]}]},
            relayed()
        ]);
        let reply = read(&body(output, "completed"), WANTED).unwrap();
        let Reply::Suspend { worker_item: Some(worker_item), calls } = reply else { panic!("expected a suspension with the worker item") };
        assert_eq!(worker_item["id"], "st_tmp_bcwzgzb6hp9");
        assert_eq!(worker_item["status"], "in_progress");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_01Ft5D9WiUSLnwxN7mpux6f3");
        assert_eq!(calls[0].name, "get_weather");
        assert!(calls[0].item.get("subagent_items").is_some(), "replay needs the opaque transcript");
        let block = tool_use_block(&calls[0]);
        assert_eq!(block, json!({"type":"tool_use","id":"toolu_01Ft5D9WiUSLnwxN7mpux6f3","name":"get_weather","input":{"city":"Paris"}}));
    }

    #[test]
    fn a_completed_worker_item_is_the_answer() {
        let output = json!([
            {"type":"openrouter:subagent","id":"st_tmp_j0p5l0wvmp9","call_id":"call_1151588134000178261","status":"completed","task_name":"assist","task_description":"d","outcome":"Right now it's sunny and 21C in Paris.","model":"anthropic/claude-opus-5.5"},
            relayed()
        ]);
        let reply = read(&body(output, "completed"), WANTED).unwrap();
        assert_eq!(reply, Reply::Answer {
            id: "gen-1796054700-AbDZo3aKTI5YRHtaVRUg".into(),
            text: "Right now it's sunny and 21C in Paris.".into(),
            model: WANTED.into(),
            input_tokens: 53311,
            output_tokens: 99,
        });
    }

    #[test]
    fn a_substituted_or_unverified_model_is_never_served() {
        let other = json!([{"type":"openrouter:subagent","status":"completed","call_id":"c","outcome":"hi","model":"google/gemini-2.0-flash-exp:free"}, relayed()]);
        assert_eq!(read(&body(other, "completed"), WANTED).unwrap_err(),
            ExtractError::WrongModel { wanted: WANTED.into(), got: "google/gemini-2.0-flash-exp:free".into() });
        let unverified = json!([{"type":"openrouter:subagent","status":"completed","call_id":"c","outcome":"hi"}, relayed()]);
        assert_eq!(read(&body(unverified, "completed"), WANTED).unwrap_err(), ExtractError::WorkerUnverified);
    }

    #[test]
    fn verified_worker_can_return_short_acknowledgements() {
        for word in ["done.", "OK"] {
            let response = json!([{"type":"openrouter:subagent","status":"completed","call_id":"c","outcome":word,"model":WANTED}, relayed()]);
            assert!(matches!(read(&body(response, "completed"), WANTED), Ok(Reply::Answer { text, .. }) if text == word));
        }
    }

    #[test]
    fn failed_missing_and_empty_workers_are_errors() {
        let failed = json!([{"type":"openrouter:subagent","status":"error","call_id":"c","error":"worker could not be resumed"}, relayed()]);
        assert!(matches!(read(&body(failed, "completed"), WANTED), Err(ExtractError::WorkerFailed(m)) if m.contains("resumed")));
        assert_eq!(read(&body(json!([relayed()]), "completed"), WANTED).unwrap_err(), ExtractError::NoWorker);
        for word in ["RELAYED", ""] {
            let ack = json!([{"type":"openrouter:subagent","status":"completed","call_id":"c","outcome":word,"model":"anthropic/claude-opus-5.5"}, relayed()]);
            assert_eq!(read(&body(ack, "completed"), WANTED).unwrap_err(), ExtractError::Empty, "{word}");
        }
    }

    #[test]
    fn upstream_error_objects_and_garbage_are_reported_as_such() {
        let err = read(r#"{"error":{"message":"model is not allowed for this feature","status":400}}"#, WANTED).unwrap_err();
        assert!(matches!(err, ExtractError::Upstream(m) if m.contains("not allowed")));
        assert!(matches!(read("<html>502</html>", WANTED).unwrap_err(), ExtractError::NotJson(_)));
    }

    #[test]
    fn a_later_suspension_carries_only_the_new_calls() {
        // Measured 2026-11-30: when a resumed worker suspends again, the reply holds the
        // round's new projected calls and does not restate the worker item.
        let output = json!([
            {"type":"function_call","call_id":"toolu_c3","name":"Read","arguments":"{\"file_path\":\"hello.txt\"}","status":"completed","subagent_id":"call_w","subagent_items":[{"type":"message","role":"user","content":[]}]},
            relayed()
        ]);
        let reply = read(&body(output.clone(), "completed"), WANTED).unwrap();
        assert_eq!(reply, Reply::Suspend { worker_item: None, calls: vec![Call {
            id: "toolu_c3".into(), name: "Read".into(), arguments: "{\"file_path\":\"hello.txt\"}".into(), item: output[0].clone() }] });
    }

    #[test]
    fn dispatcher_made_calls_are_not_workers_calls() {
        // A function_call without subagent_id was made by the dispatcher, not the worker.
        let output = json!([{"type":"function_call","call_id":"x","name":"ls","arguments":"{}"}, relayed()]);
        assert_eq!(read(&body(output, "completed"), WANTED).unwrap_err(), ExtractError::NoWorker);
    }
}
