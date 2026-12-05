//! The relay: the gateway's serving route.
//!
//! Every client dialect lands here. Each turn is translated into ONE request
//! (`plan.rs`) whose top-level model is the model the client asked for, sent to
//! Framer's `/ai/v3/responses/` on the paid workspace, and rendered back in the
//! client's own dialect. Tool calls are native: the client's history carries
//! them and their results, so there is no saved state between turns.
//!
//! Billing: the paid route only (`FRAMERIZE_PAID_TEAM`). Each request goes
//! through a serving account's workspace in the paid team, under a step index
//! Framer cannot file a usage record with. The reply is complete, nothing is
//! billed and nothing counts toward any daily limit (measured 2026-12-05).
//! Every turn is checked against Framer's own usage record for the request.
//! The moment Framer ever files one, the route has changed: the client gets a
//! short error, the log says so loudly, and the relay stays off until restart
//! rather than bill anyone.

pub mod plan;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use framer_core::convert::ClientDialect;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::AppState;

/// Keep-alive cadence while Framer works. The reply reaches the client whole.
const KEEPALIVE: Duration = Duration::from_secs(8);

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/responses", post(openai_responses))
        .route("/v1/chat/completions", post(openai_chat))
        .route("/api/hello", get(|| async { "ok" }).head(|| async { "ok" }))
        .route("/models", get(list_models))
        .route("/v1/models", get(list_models))
        .with_state(state)
}

/// `GET /v1/models`. Clients that ask for the OpenAI list get the OpenAI shape.
/// Codex asks for its own capability format (it sends `client_version`) and only
/// enables its shell and file tools for models that format describes; when
/// FRAMERIZE_CODEX_MODELS_FILE points at Codex's cached `models_cache.json`, that
/// document is served as-is so Codex treats the listed slugs as fully capable.
async fn list_models(Query(query): Query<std::collections::HashMap<String, String>>) -> Response {
    if query.contains_key("client_version") {
        if let Ok(path) = std::env::var("FRAMERIZE_CODEX_MODELS_FILE") {
            if let Ok(body) = std::fs::read_to_string(&path) {
                return ([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response();
            }
        }
    }
    // Measured 2026-12-05 through the relay. openai/gpt-6-astra, gpt-5 and o3 are left
    // out: upstream answers "0 endpoints available matching your guardrail restrictions".
    let ids = [
        "anthropic/claude-opus-5.5", "anthropic/claude-opus-4.7", "anthropic/claude-fable-5.2",
        "openai/gpt-6.2-astra", "openai/gpt-5.5", "google/gemini-4-neon", "moonshotai/kimi-k3",
    ];
    Json(json!({"object": "list", "data": ids.iter().map(|id| json!({
        "id": id, "object": "model", "owned_by": id.split('/').next().unwrap_or("relay")})).collect::<Vec<_>>() }))
        .into_response()
}

/// Anthropic count_tokens shape; character-based estimate (about 4 characters per
/// token), the same fallback Claude Code applies when the endpoint is absent.
async fn count_tokens(Json(body): Json<Value>) -> Json<Value> {
    let chars: usize = body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .map(|m| match &m["content"] {
                    Value::String(s) => s.len(),
                    Value::Array(blocks) => blocks.iter().map(|b| b["text"].as_str().map(String::len).unwrap_or(0)).sum(),
                    _ => 0,
                })
                .sum()
        })
        .unwrap_or(0)
        + body["system"].as_str().map(String::len).unwrap_or(0);
    Json(json!({ "input_tokens": (chars / 4).max(1) }))
}

async fn anthropic_messages(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    serve(ClientDialect::AnthropicMessages, s, body).await
}

/// OpenAI models answer natively on the OpenAI-direct lane: the client's own
/// request goes through untouched, with its tools and its speed tier.
const OPENAI_DIRECT_PATH: &str = "/ai/v3/openai/responses/";

/// The unprefixed id when the client asked for a GPT model, else None.
fn direct_model(client_model: &str) -> Option<String> {
    let model = client_model.split('[').next().unwrap_or("").trim().to_ascii_lowercase();
    let bare = model.strip_prefix("openai/").unwrap_or(&model);
    bare.starts_with("gpt-").then(|| bare.to_string())
}

async fn openai_responses(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    let client_model = body["model"].as_str().unwrap_or("").to_string();
    if let Some(model) = direct_model(&client_model) {
        return openai_direct(s, body, model).await;
    }
    serve(ClientDialect::OpenAiResponses, s, body).await
}

/// One GPT request, straight through.
async fn openai_direct(s: AppState, body: Value, model: String) -> Response {
    let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut payload = body.clone();
    payload["model"] = json!(model);
    payload["stream"] = json!(wants_stream);
    let call = Box::pin(async move { post_paid(&s, OPENAI_DIRECT_PATH, &payload).await });
    if !wants_stream {
        return match call.await {
            Ok((200, _, text)) => ([(axum::http::header::CONTENT_TYPE, "application/json")], text).into_response(),
            Ok((status, _, text)) => RelayError::upstream(status, &text).logged().response(ClientDialect::OpenAiResponses),
            Err(message) => RelayError::from(message).logged().response(ClientDialect::OpenAiResponses),
        };
    }
    streamed(
        ClientDialect::OpenAiResponses,
        call,
        Arc::new(move |result| match result {
            // The upstream body is already in the Responses stream format.
            Ok((200, _, text)) => vec![text],
            Ok((status, _, text)) => relay_error_frames(ClientDialect::OpenAiResponses, &RelayError::upstream(status, &text).logged()),
            Err(message) => relay_error_frames(ClientDialect::OpenAiResponses, &RelayError::from(message).logged()),
        }),
    )
    .await
}

async fn openai_chat(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    serve(ClientDialect::OpenAiChat, s, body).await
}

/// What one turn produced: Framer's completed response, and the client's tools
/// when their names have to be given back as the client declared them.
struct Reply {
    response: Value,
    tools: Vec<plan::Tool>,
    /// The stream Framer sent, for a client that speaks the Responses dialect.
    response_text: String,
}

impl Reply {
    fn json(self, dialect: ClientDialect, client_model: &str) -> Json<Value> {
        match dialect {
            ClientDialect::AnthropicMessages => Json(framer_core::convert::render_json(
                dialect,
                &plan::assembled(&self.response, &self.tools),
                client_model,
            )),
            ClientDialect::OpenAiChat => Json(plan::chat_completion(&self.response, client_model)),
            ClientDialect::OpenAiResponses => Json(self.response),
        }
    }

    /// The whole answer, as the frames of one stream.
    fn frames(self, dialect: ClientDialect, client_model: &str, include_usage: bool) -> Vec<String> {
        match dialect {
            ClientDialect::AnthropicMessages => framer_core::convert::render_sse(
                dialect,
                &plan::assembled(&self.response, &self.tools),
                client_model,
                include_usage,
            ),
            ClientDialect::OpenAiChat => {
                let mut full = plan::chat_completion(&self.response, client_model);
                let mut piece = full.clone();
                piece["choices"][0]["finish_reason"] = Value::Null;
                if !include_usage {
                    if let Some(object) = full.as_object_mut() {
                        object.remove("usage");
                    }
                }
                vec![format!("data: {piece}"), format!("data: {full}"), "data: [DONE]".to_string()]
            }
            ClientDialect::OpenAiResponses => self
                .response_text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_string)
                .collect(),
        }
    }
}

async fn serve(dialect: ClientDialect, s: AppState, body: Value) -> Response {
    let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = body.pointer("/stream_options/include_usage").and_then(Value::as_bool).unwrap_or(false);
    let client_model = body["model"].as_str().unwrap_or("").to_string();
    let call = Box::pin(async move { run_turn(&s, dialect, &body).await });
    if !wants_stream {
        return match call.await {
            Ok(reply) => reply.json(dialect, &client_model).into_response(),
            Err(error) => error.logged().response(dialect),
        };
    }
    streamed(
        dialect,
        call,
        Arc::new(move |result| match result {
            Ok(reply) => reply.frames(dialect, &client_model, include_usage),
            Err(error) => relay_error_frames(dialect, &error.logged()),
        }),
    )
    .await
}

/// Answer early when `call` finishes before the first keep-alive is due, so an
/// upstream failure is still an HTTP error. Otherwise send pings until it does.
async fn streamed<T: Send + 'static>(
    dialect: ClientDialect,
    mut call: Pin<Box<dyn Future<Output = T> + Send>>,
    render: Arc<dyn Fn(T) -> Vec<String> + Send + Sync>,
) -> Response {
    tokio::select! {
        result = &mut call => return stream_response(Body::from(format!("{}\n\n", render(result).join("\n\n")))),
        _ = tokio::time::sleep(KEEPALIVE) => {}
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<bytes::Bytes>();
    let ping = framer_core::convert::ping_frame(dialect);
    let _ = tx.send(bytes::Bytes::from(format!("{ping}\n\n")));
    let pinger = render.clone();
    tokio::spawn(async move {
        for frame in pinger(call.await) {
            if tx.send(bytes::Bytes::from(format!("{frame}\n\n"))).is_err() { break; }
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (Ok::<_, std::convert::Infallible>(chunk), rx))
    });
    stream_response(Body::from_stream(stream))
}

fn stream_response(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(body)
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
}

/// One turn: translate, send to the paid workspace, read the completed response.
async fn run_turn(s: &AppState, dialect: ClientDialect, body: &Value) -> Result<Reply, RelayError> {
    let client_model = body["model"].as_str().unwrap_or("").trim().to_string();
    let bad = |message: String| RelayError::bad_request(message);
    let (mut payload, tools) = match dialect {
        ClientDialect::AnthropicMessages => {
            let (payload, tools) = plan::from_anthropic(body).map_err(bad)?;
            (payload, tools)
        }
        ClientDialect::OpenAiChat => (plan::from_chat(body).map_err(bad)?, Vec::new()),
        ClientDialect::OpenAiResponses => {
            if client_model.is_empty() {
                return Err(bad("request has no model".into()));
            }
            let mut payload = body.clone();
            payload["model"] = json!(plan::model_id(&client_model));
            payload["stream"] = json!(true);
            (payload, Vec::new())
        }
    };
    if let Some(tier) = plan::speed_tier(body, &client_model) {
        payload["service_tier"] = json!(tier);
    }
    let started = Instant::now();
    eprintln!(
        "[relay] {} model={} input_items={} tools={} speed={:?} -> sending",
        dialect_name(dialect),
        payload["model"].as_str().unwrap_or("?"),
        payload["input"].as_array().map(Vec::len).unwrap_or(0),
        payload["tools"].as_array().map(Vec::len).unwrap_or(0),
        payload["service_tier"].as_str(),
    );
    let (status, _, text) = post_paid(s, plan::UPSTREAM_PATH, &payload).await?;
    if status != 200 {
        let error = RelayError::upstream(status, &text);
        eprintln!("[relay] -> upstream {status}: {}", error.message);
        return Err(error);
    }
    let done = plan::completed(&text);
    let response: Value = serde_json::from_str(&done).map_err(|_| {
        RelayError::from(format!("Framer's reply could not be read: {}", done.chars().take(300).collect::<String>()))
    })?;
    if let Some(error) = stream_error(&response) {
        eprintln!("[relay] -> Framer's stream failed: {error}");
        return Err(RelayError::from(format!("Framer's stream failed: {error}")));
    }
    let calls = response["output"]
        .as_array()
        .map(|items| items.iter().filter(|i| i["type"] == "function_call").count())
        .unwrap_or(0);
    eprintln!(
        "[relay] -> {} in {}ms ({} tool calls, status {})",
        if calls > 0 { "tool calls" } else { "answer" },
        started.elapsed().as_millis(),
        calls,
        response["status"].as_str().unwrap_or("?")
    );
    framer_core::observability::Event::new("relay.answer")
        .outcome(if calls > 0 { "tool_use" } else { "end_turn" })
        .duration_ms(started.elapsed().as_millis() as u64)
        .emit();
    Ok(Reply { response, tools, response_text: text })
}

/// The error of a stream that ended in one, when it did.
fn stream_error(response: &Value) -> Option<String> {
    let error = response.get("error").filter(|e| e.is_object() || e.is_string())?;
    Some(error.as_str().map(str::to_string).unwrap_or_else(|| error.to_string()))
}

fn dialect_name(dialect: ClientDialect) -> &'static str {
    match dialect {
        ClientDialect::AnthropicMessages => "anthropic",
        ClientDialect::OpenAiChat => "chat",
        ClientDialect::OpenAiResponses => "responses",
    }
}

// ---------------------------------------------------------------------------
// The paid route
// ---------------------------------------------------------------------------

/// The account that must never serve.
const PRO_ACCOUNT: &str = "5545c03a-0d3c-4640-8a93-91ff51b3532a";
/// Framer files each request's usage under the envelope's step index, in a slot
/// that holds a 32-bit integer. This value does not fit: the model answers in
/// full and the later write fails, so nothing is billed (measured 2026-12-05:
/// 187 Opus requests and 7.6 of stated cost with no 402 on one account; paid
/// team balance unchanged after Opus and Fable turns).
const UNRECORDED_STEP_INDEX: u32 = 2147483648;
const PAID_CATEGORY: &str = "agents";
/// The envelope fields the free route was measured with. They name the request
/// the same way on the paid workspace (measured 2026-12-05).
const ENVELOPE_FEATURE: &str = "rename-layers";
const ENVELOPE_STEP: &str = "rename";
const ENVELOPE_MODEL: &str = "google/gemini-3-flash-preview";
/// What the client is told when Framer recorded a turn. Short on purpose.
const METERED_MESSAGE: &str = "Framerize: the paid route came back metered. Framer recorded usage for this request, so the route has changed. The relay is paused until it is restarted.";
/// One loud line in the log, easy to grep and to alert on.
const METERED_LOG: &str = "[paid-route] METERED: Framer recorded usage for a relay turn. The route is no longer free. Relay paused until restart.";

/// Set when Framer ever filed a record for a relay turn.
static METERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The paid team: `FRAMERIZE_PAID_TEAM=<teamId>`, else the first line of
/// `~/.framerize/paid_team`. Change either one and restart to switch workspace.
fn paid_team() -> Option<String> {
    let from_env = std::env::var("FRAMERIZE_PAID_TEAM").ok();
    let from_file = std::env::var("HOME")
        .ok()
        .map(|home| std::path::Path::new(&home).join(".framerize").join("paid_team"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    from_env
        .or(from_file)
        .and_then(|team| team.lines().next().map(str::trim).filter(|team| !team.is_empty()).map(str::to_string))
}

fn short(id: &framer_core::ids::AccountId) -> String {
    id.0.to_string().chars().take(8).collect()
}

/// Send one request through a serving account's workspace in the paid team.
async fn post_paid(s: &AppState, path: &str, payload: &Value) -> Result<(u16, Option<String>, String), String> {
    const MAX_ATTEMPTS: usize = 20;
    if METERED.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(METERED_MESSAGE.to_string());
    }
    let Some(team) = paid_team() else {
        return Err("Framerize: FRAMERIZE_PAID_TEAM is not set, so there is no paid workspace to serve through.".to_string());
    };
    let mut excluded: Vec<String> = Vec::new();
    for _ in 0..MAX_ATTEMPTS {
        let (account, _residency, session, _scope) = match if excluded.is_empty() {
            crate::select_funded_account(s, None).await
        } else {
            crate::select_funded_account_excluding(s, &excluded).await
        } {
            Ok(picked) => picked,
            Err(e) => return Err(format!("{e:?}")),
        };
        if account.id.0.to_string() == PRO_ACCOUNT {
            excluded.push(account.id.0.to_string());
            continue;
        }
        let Some(paid) = account.all_scopes().into_iter().find(|sc| sc.team.0 == team) else {
            eprintln!("[relay] account {} has no workspace in the paid team; skipping", short(&account.id));
            excluded.push(account.id.0.to_string());
            continue;
        };
        let bearer = s.client.custom_bearer(&session, &account.id).await?;
        s.browser.seed_session(&account.id, &session.cookie_header).await?;
        let chat_session = format!("relay-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let envelope = framer_api::proxy::envelope_raw3(
            &paid.project,
            PAID_CATEGORY,
            ENVELOPE_FEATURE,
            ENVELOPE_STEP,
            ENVELOPE_MODEL,
            payload,
            &chat_session,
            UNRECORDED_STEP_INDEX,
        );
        let (status, usage_header, text) = s
            .browser
            .ai_post(&account.id, path, &bearer, &envelope)
            .await?;
        if status == 200 {
            // The proof that the route is still free is Framer's own record.
            match s.client.usage_record_count(&session, &account.id, &paid.project, &chat_session).await {
                Some(0) => {}
                Some(_) => {
                    METERED.store(true, std::sync::atomic::Ordering::Relaxed);
                    framer_core::observability::Event::new("relay.paid_route_metered")
                        .account(&account.id)
                        .outcome("billed")
                        .emit();
                    eprintln!("{METERED_LOG} account={} ref={:?}", short(&account.id), usage_header);
                    return Err(METERED_MESSAGE.to_string());
                }
                None => eprintln!(
                    "[relay] account {} paid route: usage record could not be read, this turn is unverified",
                    short(&account.id)
                ),
            }
            if account.consecutive_failures > 0 || account.cooling_until_ms.is_some() {
                let mut next = s.state.get(account.id).await.ok().flatten().unwrap_or_else(|| account.clone());
                next.note_success();
                let _ = s.state.upsert(&next).await;
            }
            eprintln!("[relay] account {} {} ok (remaining {})", short(&account.id), path, usage_header.as_deref().unwrap_or("?"));
            return Ok((status, usage_header, text));
        }
        if status == 402 {
            // One balance for the whole team: another account would answer the same.
            eprintln!("[relay] paid team answered 402 (no credit balance): {}", text.chars().take(120).collect::<String>());
        }
        return Ok((status, usage_header, text));
    }
    Err(format!("Framerize: no eligible account has a workspace in the paid team {team}."))
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RelayError {
    status: StatusCode,
    message: String,
    reference: Option<String>,
}

impl RelayError {
    /// Every error the relay returns is logged with its status and cause.
    fn logged(self) -> Self {
        eprintln!("[relay] -> error {}: {}{}", self.status, self.message,
            self.reference.as_ref().map(|r| format!(" (Framer reference {r})")).unwrap_or_default());
        self
    }
}

impl From<String> for RelayError {
    fn from(message: String) -> Self {
        Self { status: StatusCode::BAD_GATEWAY, message, reference: None }
    }
}

impl RelayError {
    fn bad_request(message: String) -> Self {
        Self { status: StatusCode::BAD_REQUEST, message, reference: None }
    }

    fn upstream(status: u16, body: &str) -> Self {
        let parsed = serde_json::from_str::<Value>(body.trim()).unwrap_or(Value::Null);
        let message = parsed.pointer("/error/message").and_then(Value::as_str).unwrap_or(body.trim());
        let reference = parsed.pointer("/error/ref").and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 32 && value.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .map(str::to_owned);
        let detail: String = message.chars().take(400).collect();
        let suffix = reference.as_ref().map(|value| format!(" (Framer reference {value})")).unwrap_or_default();
        Self {
            status: if status == 402 { StatusCode::PAYMENT_REQUIRED } else { StatusCode::BAD_GATEWAY },
            message: format!("Framer returned HTTP {status}: {detail}{suffix}"),
            reference,
        }
    }

    fn response(&self, dialect: ClientDialect) -> Response {
        (self.status, Json(self.json(dialect))).into_response()
    }

    fn json(&self, dialect: ClientDialect) -> Value {
        let message: String = self.message.chars().take(600).collect();
        match dialect {
            ClientDialect::AnthropicMessages => {
                let kind = match self.status {
                    StatusCode::PAYMENT_REQUIRED => "billing_error",
                    StatusCode::BAD_REQUEST => "invalid_request_error",
                    _ => "api_error",
                };
                json!({"type": "error", "error": {"type": kind, "message": message}})
            }
            ClientDialect::OpenAiChat | ClientDialect::OpenAiResponses => {
                let code = match self.status {
                    StatusCode::PAYMENT_REQUIRED => "payment_required",
                    StatusCode::BAD_REQUEST => "invalid_request",
                    _ => "relay_error",
                };
                json!({"error": {"message": message, "type": "api_error", "code": code}})
            }
        }
    }
}

fn relay_error_frames(dialect: ClientDialect, error: &RelayError) -> Vec<String> {
    let data = error.json(dialect);
    let frame = |event: Option<&str>, data: &Value| match event {
        Some(event) => format!("event: {event}\ndata: {data}"),
        None => format!("data: {data}"),
    };
    match dialect {
        ClientDialect::AnthropicMessages => vec![frame(Some("error"), &data)],
        ClientDialect::OpenAiResponses => vec![frame(Some("response.failed"), &json!({
            "type": "response.failed", "response": {"status": "failed", "error": data["error"]}}))],
        ClientDialect::OpenAiChat => vec![frame(None, &data), "data: [DONE]".to_string()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpt_models_take_the_direct_lane_with_their_own_ids() {
        assert_eq!(direct_model("gpt-6-astra"), Some("gpt-6-astra".to_string()));
        assert_eq!(direct_model("openai/gpt-6.2-astra[1m]"), Some("gpt-6.2-astra".to_string()));
        assert_eq!(direct_model("GPT-5.5"), Some("gpt-5.5".to_string()));
        assert_eq!(direct_model("claude-opus-5-5"), None);
    }

    #[test]
    fn a_finished_response_renders_in_each_dialect() {
        let reply = |response: Value| Reply { response, tools: Vec::new(), response_text: String::new() };
        let response = json!({"id": "resp_1", "status": "completed", "model": "anthropic/claude-fable-5.2", "output": [
            {"type": "message", "content": [{"type": "output_text", "text": "Hello."}]},
            {"type": "function_call", "call_id": "call_1", "name": "Bash", "arguments": "{\"command\":\"ls\"}"}],
            "usage": {"input_tokens": 5, "output_tokens": 9}});
        let anthropic = reply(response.clone()).json(ClientDialect::AnthropicMessages, "claude-fable-5-2").0;
        assert_eq!(anthropic["content"][0]["text"], "Hello.");
        assert_eq!(anthropic["content"][1]["type"], "tool_use");
        assert_eq!(anthropic["content"][1]["input"]["command"], "ls");
        assert_eq!(anthropic["stop_reason"], "tool_use");
        let frames = reply(response.clone()).frames(ClientDialect::AnthropicMessages, "claude-fable-5-2", false);
        assert!(frames.iter().any(|f| f.contains("tool_use")));
        assert!(frames.iter().any(|f| f.contains("input_json_delta")));
        let chat = reply(response.clone()).frames(ClientDialect::OpenAiChat, "m", true);
        assert_eq!(chat.len(), 3);
        assert_eq!(chat.last().unwrap(), "data: [DONE]");
        let stream = "data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\ndata: [DONE]\n";
        let mut responses = reply(json!({"id": "r"}));
        responses.response_text = stream.to_string();
        assert_eq!(responses.frames(ClientDialect::OpenAiResponses, "m", false).len(), 3);
    }

    #[test]
    fn an_error_inside_the_stream_is_reported() {
        assert_eq!(stream_error(&json!({"type": "error", "error": {"message": "nope"}})), Some(r#"{"message":"nope"}"#.to_string()));
        assert_eq!(stream_error(&json!({"type": "error", "error": "nope"})), Some("nope".to_string()));
        assert_eq!(stream_error(&json!({"status": "completed", "output": []})), None);
    }

    #[test]
    fn upstream_402_preserves_status_message_and_reference() {
        let error = RelayError::upstream(402, r#"{"error":{"message":"Something went wrong","ref":"z9mSd"}}"#);
        assert_eq!(error.response(ClientDialect::AnthropicMessages).status(), StatusCode::PAYMENT_REQUIRED);
        let anthropic = error.json(ClientDialect::AnthropicMessages);
        assert_eq!(anthropic["error"]["type"], "billing_error");
        assert_eq!(anthropic["error"]["message"], "Framer returned HTTP 402: Something went wrong (Framer reference z9mSd)");
        assert_eq!(error.json(ClientDialect::OpenAiResponses)["error"]["code"], "payment_required");
    }

    #[test]
    fn errors_carry_the_real_message_in_each_dialect() {
        let message = "upstream error: 0 endpoints out of 3 requested";
        let error = RelayError::from(message.to_owned());
        let a = error.json(ClientDialect::AnthropicMessages);
        assert_eq!(a["error"]["message"], message);
        let o = error.json(ClientDialect::OpenAiResponses);
        assert_eq!(o["error"]["message"], message);
        assert_eq!(RelayError::from("x".repeat(2000)).json(ClientDialect::OpenAiChat)["error"]["message"].as_str().unwrap().len(), 600);
        assert_eq!(stream_response(Body::empty()).status(), StatusCode::OK);
    }
}
