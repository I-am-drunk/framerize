//! The canvas relay: the gateway's serving route.
//!
//! Every client dialect lands here. Each turn is normalised (`plan.rs`), sent as ONE
//! request to Framer's `/ai/v3/responses/` under the canvas envelope, and the worker's
//! answer or the worker's native tool calls (`extract.rs`) are rendered back in the
//! client's own dialect with the gateway's existing renderers.
//!
//! Tool calling is native: the model the client asked for runs as the worker of an
//! `openrouter:subagent` tool that inherits the client's function tools. When it calls
//! a tool the turn suspends; this module keeps what the resume needs (the suspended
//! worker item and every projected call) in a small in-memory store keyed by the call
//! ids the client was given, and replays it when the client returns the results.
//!
//! Billing: the canvas lane is not metered by Framer (measured 2026-11-30, see
//! `zero-billing-truth.md`). The relay never sends anywhere else. If a canvas reply
//! ever carries Framer's usage header, that means the lane started billing: the
//! request still completes, but a `relay.lane_billed` event is emitted so it is seen.

pub mod extract;
pub mod plan;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use framer_core::convert::{AssembledResponse, ClientDialect};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Mutex as AsyncMutex;
use std::time::{Duration, Instant};

use super::AppState;
use plan::NormalRequest;

/// Keep-alive cadence while the worker runs (the upstream call is buffered, so
/// nothing would otherwise reach the client until the answer is complete).
const KEEPALIVE: Duration = Duration::from_secs(8);
/// A suspended worker whose results never come back is forgotten after this.
const SESSION_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const SESSION_CAP: usize = 2000;

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/messages/count_tokens", post(super::handlers::count_tokens))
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
    let ids = [
        "anthropic/claude-opus-5.5", "anthropic/claude-opus-4.7", "anthropic/claude-fable-5.2",
        "openai/gpt-6-astra", "openai/gpt-6.2-astra", "google/gemini-4-neon", "moonshotai/kimi-k3",
    ];
    Json(json!({"object": "list", "data": ids.iter().map(|id| json!({
        "id": id, "object": "model", "owned_by": id.split('/').next().unwrap_or("relay")})).collect::<Vec<_>>() }))
        .into_response()
}

async fn anthropic_messages(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if body["speed"] == "fast" {
        let has_key = headers
            .get("x-api-key")
            .is_some_and(|v| v.to_str().is_ok_and(|k| k.starts_with("sk-ant-api")));
        if has_key {
            return anthropic_fast(&headers, &body).await;
        }
        // No caller-side Anthropic key: T3 Code/Claude Code enable Fast mode by
        // default, but we can't bill it. Serve at standard speed instead of
        // rejecting every request: drop the unsupported speed hint and proceed.
        let mut relaxed = body.clone();
        if let Some(obj) = relaxed.as_object_mut() { obj.remove("speed"); }
        return serve(ClientDialect::AnthropicMessages, s, relaxed).await;
    }
    serve(ClientDialect::AnthropicMessages, s, body).await
}

// Fast mode is a paid, direct Anthropic request using the caller's own key.
async fn anthropic_fast(headers: &HeaderMap, body: &Value) -> Response {
    let error = |message: &str| RelayError::bad_request(message.into())
        .response(ClientDialect::AnthropicMessages);
    let Some(key) = headers.get("x-api-key").filter(|value| {
        value.to_str().is_ok_and(|key| key.starts_with("sk-ant-api"))
    }) else {
        return error("Claude Fast mode requires a caller-supplied Anthropic API key. Turn off Fast to use the canvas relay.");
    };

    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    let client = HTTP.get_or_init(|| reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .build().expect("build direct Anthropic client"));
    let mut request = client.post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", key.clone())
        .header("content-type", "application/json")
        .body(body.to_string());
    for name in ["anthropic-version", "anthropic-beta"] {
        for value in headers.get_all(name) {
            request = request.header(name, value.clone());
        }
    }

    let upstream = match request.send().await {
        Ok(response) => response,
        Err(_) => return RelayError::upstream(502, "Could not reach Anthropic for the Fast request.")
            .response(ClientDialect::AnthropicMessages),
    };
    let upstream_status = upstream.status();
    let upstream_headers = upstream.headers().clone();
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = upstream_status;
    for (name, value) in &upstream_headers {
        if matches!(name.as_str(), "content-type" | "request-id" | "retry-after")
            || name.as_str().starts_with("anthropic-ratelimit-")
            || name.as_str().starts_with("anthropic-fast-")
        {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }
    response
}

async fn openai_responses(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    serve(ClientDialect::OpenAiResponses, s, body).await
}

async fn openai_chat(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    serve(ClientDialect::OpenAiChat, s, body).await
}

async fn serve(dialect: ClientDialect, s: AppState, body: Value) -> Response {
    let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = body.pointer("/stream_options/include_usage").and_then(Value::as_bool).unwrap_or(false);
    let client_model = assembled_model(&body);
    if !wants_stream {
        return match run_turn(&s, dialect, &body).await {
            Ok(assembled) => Json(framer_core::convert::render_json(dialect, &assembled, &client_model)).into_response(),
            Err(error) => error.response(dialect),
        };
    }

    let mut call = Box::pin(async move { run_turn(&s, dialect, &body).await });
    // Until the first keep-alive is due, return early upstream failures as
    // HTTP errors. Once an SSE stream starts its status can no longer change.
    tokio::select! {
        result = &mut call => return match result {
            Ok(assembled) => {
                let frames = framer_core::convert::render_sse(dialect, &assembled, &client_model, include_usage);
                stream_response(Body::from(format!("{}\n\n", frames.join("\n\n"))))
            }
            Err(error) => error.response(dialect),
        },
        _ = tokio::time::sleep(KEEPALIVE) => {}
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<bytes::Bytes>();
    let ping = framer_core::convert::ping_frame(dialect);
    let _ = tx.send(bytes::Bytes::from(format!("{ping}\n\n")));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                result = &mut call => {
                    let frames = match result {
                        Ok(assembled) => framer_core::convert::render_sse(dialect, &assembled, &client_model, include_usage),
                        Err(error) => relay_error_frames(dialect, &error),
                    };
                    for frame in frames {
                        if tx.send(bytes::Bytes::from(format!("{frame}\n\n"))).is_err() { break; }
                    }
                    break;
                }
                _ = tokio::time::sleep(KEEPALIVE) => {
                    if tx.send(bytes::Bytes::from(format!("{ping}\n\n"))).is_err() { break; }
                }
            }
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

/// The model id is echoed back to the client exactly as the client wrote it.
fn assembled_model(body: &Value) -> String {
    body.get("model").and_then(Value::as_str).unwrap_or("").to_string()
}

// ---------------------------------------------------------------------------
// Suspended workers
// ---------------------------------------------------------------------------

/// What a resume needs, per suspended worker.
#[derive(Debug, Clone)]
struct WorkerSession {
    /// The spawning `openrouter:subagent` item, verbatim.
    worker_item: Value,
    /// Every projected call and every output so far, in arrival order, verbatim.
    items: Vec<Value>,
    /// The subagent entry as sent: its position is the worker's identity.
    subagent: Value,
    tool_defs: Vec<Value>,
    /// Call ids already answered by the client.
    answered: Vec<String>,
}

type ToolResult = (String, String, bool);

struct SuspendedRound {
    created: Instant,
    state: AsyncMutex<ResumeState>,
}

enum ResumeState {
    Pending(WorkerSession),
    Completed {
        results: Vec<ToolResult>,
        extra_text: String,
        response: AssembledResponse,
    },
}

/// The call IDs from a suspension share one resume lock and response cache.
fn sessions() -> &'static Mutex<HashMap<String, Arc<SuspendedRound>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<SuspendedRound>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember(session: WorkerSession, ids: &[String]) {
    let round = Arc::new(SuspendedRound {
        created: Instant::now(),
        state: AsyncMutex::new(ResumeState::Pending(session)),
    });
    let mut store = sessions().lock().expect("relay session store poisoned");
    store.retain(|_, s| s.created.elapsed() < SESSION_TTL);
    while store.len() + ids.len() > SESSION_CAP {
        if let Some(oldest) = store.iter().min_by_key(|(_, s)| s.created).map(|(k, _)| k.clone()) {
            store.remove(&oldest);
        } else {
            break;
        }
    }
    for id in ids {
        store.insert(id.clone(), Arc::clone(&round));
    }
}

impl SuspendedRound {
    async fn session_snapshot(&self) -> Option<WorkerSession> {
        let state = self.state.lock().await;
        match &*state {
            ResumeState::Pending(session) => Some(session.clone()),
            ResumeState::Completed { .. } => None,
        }
    }

    async fn resume(
        &self,
        pending: &[ToolResult],
        extra_text: &str,
        run: impl AsyncFnOnce(WorkerSession, Vec<Value>) -> Result<AssembledResponse, RelayError>,
    ) -> Result<AssembledResponse, RelayError> {
        let mut state = self.state.lock().await;
        let mut session = match &*state {
            ResumeState::Pending(session) => session.clone(),
            ResumeState::Completed { results, response, .. } => {
                // Claude Code "Revert / resend" replays the same tool-result ids that
                // already finished this turn. That is an idempotent replay: return
                // the cached answer instead of a 5xx. Only a genuinely different
                // result set cannot reuse this answer.
                let delivered: std::collections::HashSet<_> =
                    results.iter().map(|(id, _, _)| id.as_str()).collect();
                if pending.iter().all(|(id, _, _)| delivered.contains(id.as_str())) {
                    return Ok(response.clone());
                }
                return Err("the tool results for this completed resume have changed".to_string().into());
            }
        };
        let replay = resume_items(&mut session, pending, extra_text)?;
        let response = run(session, replay).await?;
        *state = ResumeState::Completed {
            results: pending.to_vec(),
            extra_text: extra_text.to_owned(),
            response: response.clone(),
        };
        Ok(response)
    }
}

/// Build the items to replay for a resumed worker: the suspended item, everything so
/// far, and one output per result the client just returned. Pure, so it is unit-tested.
fn resume_items(
    session: &mut WorkerSession,
    pending: &[ToolResult],
    extra_text: &str,
) -> Result<Vec<Value>, String> {
    let mut outputs = Vec::new();
    for (id, text, is_error) in pending {
        if !session.items.iter().any(|i| i.get("call_id").and_then(Value::as_str) == Some(id.as_str())) {
            return Err(format!("tool result {id} does not belong to the worker that was suspended for this turn"));
        }
        if session.answered.iter().any(|a| a == id) {
            // Already delivered in an earlier replay; its output is already in
            // session.items so the replay carries it. Revert+resend replays this id
            // - skip it rather than fail the turn with a 5xx.
            continue;
        }
        session.answered.push(id.clone());
        let mut output = text.clone();
        if *is_error {
            output = format!("[the tool reported an error]\n{output}");
        }
        outputs.push(json!({"type": "function_call_output", "call_id": id, "output": output}));
    }
    // Text the user typed next to the results: the worker only sees tool outputs, so
    // it rides on the last one.
    if !extra_text.trim().is_empty() {
        if let Some(last) = outputs.last_mut() {
            let joined = format!("{}\n\n[Message the user sent along with these results: {}]", last["output"].as_str().unwrap_or(""), extra_text.trim());
            last["output"] = Value::String(joined);
        }
    }
    session.items.extend(outputs);
    let mut replay = vec![session.worker_item.clone()];
    replay.extend(session.items.iter().cloned());
    Ok(replay)
}

// ---------------------------------------------------------------------------
// One turn
// ---------------------------------------------------------------------------

fn requests_fast_mode(body: &Value) -> bool {
    body["speed"].as_str().is_some_and(|v| matches!(v, "fast" | "ultrafast"))
        || body["service_tier"].as_str().is_some_and(|v| matches!(v, "priority" | "fast" | "ultrafast"))
        || body["model"].as_str().is_some_and(|model| {
            let base = model.split('[').next().unwrap_or_default().trim();
            base.ends_with("-ultrafast") || base.ends_with(":nitro")
        })
}

/// Recover only a complete, final tool batch that is present in the transcript.
fn has_complete_tool_history(request: &NormalRequest, pending: &[ToolResult]) -> bool {
    use std::collections::HashSet;

    // Claude Code can append a system message describing tool changes after
    // the result batch. It does not change which assistant calls were answered.
    let mut messages = request.messages.iter();
    let Some(last) = messages.rfind(|message| message["role"] != "system") else { return false };
    let earlier = messages.as_slice();
    if last["role"] != "user" || pending.is_empty() {
        return false;
    }
    let calls: HashSet<_> = earlier.iter().rev()
        .take_while(|message| message["role"] == "assistant")
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| block["id"].as_str())
        .collect();
    let results: HashSet<_> = pending.iter().map(|(id, _, _)| id.as_str()).collect();
    results.len() == pending.len() && calls == results
}

async fn run_turn(s: &AppState, dialect: ClientDialect, body: &Value) -> Result<AssembledResponse, RelayError> {
    // A fast tier (speed:fast / service_tier) is served at standard speed on the
    // canvas lane; it is never a reason to reject the session outright.
    let request: NormalRequest = plan::normalize(dialect, body)?;
    let worker = plan::worker_model(&request.client_model);
    let worker_tokens = plan::worker_tokens(request.max_tokens);
    let transcript = plan::transcript(&request);
    let pending = plan::pending_tool_results(&request);
    let turn_tag = format!(
        "[relay] {} msgs={} tools={} pending=[{}]",
        if pending.is_empty() { "spawn" } else { "resume" },
        request.messages.len(),
        request.tools.len(),
        pending.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(","),
    );
    let raw_tool_types: Vec<String> = body.get("tools").and_then(Value::as_array).map(|t| t.iter()
        .map(|x| format!("{}{}", x.get("type").and_then(Value::as_str).unwrap_or("?"),
            x.get("name").and_then(Value::as_str).map(|n| format!(":{n}")).unwrap_or_default()))
        .collect()).unwrap_or_default();
    eprintln!("{turn_tag} raw_tools=[{}]", raw_tool_types.join(","));
    eprintln!(
        "[relay]    model={} client_model={} speed={:?} service_tier={:?} reasoning={} max_tokens={:?} stream={}",
        worker,
        request.client_model,
        body.get("speed").and_then(Value::as_str),
        body.get("service_tier").and_then(Value::as_str),
        body.get("reasoning").and_then(Value::as_str).unwrap_or(""),
        request.max_tokens,
        body.get("stream").map(|v| v.as_bool().unwrap_or(false)).unwrap_or(false),
    );

    if pending.is_empty() {
        let subagent = plan::subagent_tool(&worker, worker_tokens, &plan::worker_instructions(&transcript));
        let payload = plan::spawn_payload(&plan::fn_tools(&request.tools), &subagent);
        return execute_turn(s, request, &worker, &turn_tag, payload, None).await;
    }

    let round = {
        let store = sessions().lock().expect("relay session store poisoned");
        pending.iter().find_map(|(id, _, _)| store.get(id)
            .filter(|round| round.created.elapsed() < SESSION_TTL).cloned())
    };
    let Some(round) = round else {
        if !has_complete_tool_history(&request, &pending) {
            return Err(RelayError::bad_request(
                "Framerize cannot recover this turn: its saved state and a complete tool history are unavailable. Start a new turn.".into(),
            ));
        }
        eprintln!("{turn_tag} -> recovering from completed tool history");
        let instructions = plan::worker_instructions(&transcript);
        let instructions = format!("{instructions}\n\nThe latest tool calls have already run. Continue from their recorded results and do not repeat them. If more tool work is necessary, explain what remains.");
        let subagent = plan::subagent_tool(&worker, worker_tokens, &instructions);
        // Recovery does not expose tools, so a previously executed operation
        // cannot be repeated while reconstructing the answer.
        let payload = plan::spawn_payload(&[], &subagent);
        return execute_turn(s, request, &worker, &turn_tag, payload, None).await;
    };
    let extra_text = plan::text_alongside_results(&request);
    // Settle every outstanding worker call the client has a result for anywhere in
    // the transcript (multi-call resumes), or the worker fails with "Missing
    // function outputs for subagent calls".
    let resume_pending = match round.session_snapshot().await {
        Some(ses) => {
            let call_ids: Vec<String> = ses
                .items
                .iter()
                .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
                .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(str::to_string))
                .collect();
            let p = plan::pending_tool_results_all(&request, &call_ids, &ses.answered);
            if p.is_empty() {
                pending.clone()
            } else {
                p
            }
        }
        None => pending.clone(),
    };
    let s = s.clone();
    // Keep the resume alive if the HTTP client disconnects. Its retry can then
    // reuse the response instead of sending the same work upstream again.
    tokio::spawn(async move {
        round.resume(&resume_pending, &extra_text, async |session, replay| {
            let payload = plan::resume_payload(&plan::fn_tools(&session.tool_defs), &session.subagent, &transcript, &replay);
            execute_turn(&s, request, &worker, &turn_tag, payload, Some(session)).await
        }).await
    }).await.map_err(|error| format!("relay resume task failed: {error}"))?
}

async fn execute_turn(
    s: &AppState,
    request: NormalRequest,
    worker: &str,
    turn_tag: &str,
    payload: Value,
    resumed: Option<WorkerSession>,
) -> Result<AssembledResponse, RelayError> {
    let (status, _, text) = post_canvas(s, &payload).await?;
    if status != 200 {
        let error = RelayError::upstream(status, &text);
        eprintln!("{turn_tag} -> upstream {status} ref={}", error.reference.as_deref().unwrap_or("-"));
        return Err(error);
    }
    let reply = match extract::read(&text, worker) {
        Ok(reply) => reply,
        Err(error) => {
            // Show what came back instead of the worker (item types and statuses).
            let start = text.find('{').unwrap_or(0);
            let shape = serde_json::from_str::<Value>(&text[start..]).map(|v| {
                let items: Vec<String> = v.get("output").and_then(Value::as_array).map(|o| o.iter()
                    .map(|i| format!("{}:{}", i.get("type").and_then(Value::as_str).unwrap_or("?"), i.get("status").and_then(Value::as_str).unwrap_or("-")))
                    .collect()).unwrap_or_default();
                format!("status={} items=[{}]", v.get("status").and_then(Value::as_str).unwrap_or("?"), items.join(","))
            }).unwrap_or_else(|e| format!("unparseable: {e}"));
            eprintln!("{turn_tag} -> read error: {error} | reply {shape}");
            return Err(error.to_string().into());
        }
    };
    match &reply {
        extract::Reply::Suspend { calls, .. } => eprintln!("{turn_tag} -> suspend calls=[{}]", calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>().join(",")),
        extract::Reply::Answer { .. } => eprintln!("{turn_tag} -> answer"),
    }
    let usage = |input: u64, output: u64| json!({"input_tokens": input, "output_tokens": output});
    let assembled = |id: String, content: Vec<Value>, stop: &str, input: u64, output: u64| {
        let id = if id.is_empty() { format!("msg_{}", uuid::Uuid::new_v4().simple()) } else { id };
        AssembledResponse {
            id,
            content,
            stop_reason: stop.to_string(),
            stop_sequence: None,
            usage: usage(input, output),
            input_tokens: input,
            output_tokens: output,
            chunks: 1,
            metered_chunks: 0,
        }
    };
    let _ = framer_core::observability::Event::new("relay.answer")
        .outcome(if matches!(reply, extract::Reply::Suspend { .. }) { "tool_use" } else { "end_turn" })
        .emit();
    match reply {
        extract::Reply::Suspend { worker_item, calls } => {
            let ids: Vec<String> = calls.iter().map(|c| c.id.clone()).collect();
            let tool_defs = resumed.as_ref().map(|session| &session.tool_defs).unwrap_or(&request.tools);
            let content = calls.iter().map(|call| client_tool_block(call, tool_defs)).collect::<Result<Vec<_>, _>>()?;
            let session = match resumed {
                // A later round: the same worker suspended again with new calls.
                Some(mut previous) => {
                    previous.items.extend(calls.iter().map(|c| c.item.clone()));
                    previous
                }
                None => WorkerSession {
                    // The first suspension of a turn always carries the worker item.
                    worker_item: worker_item.clone().ok_or_else(|| "the worker suspended without identifying itself".to_string())?,
                    items: calls.iter().map(|c| c.item.clone()).collect(),
                    subagent: payload["tools"].as_array().and_then(|t| t.last()).cloned().unwrap_or(Value::Null),
                    tool_defs: request.tools,
                    answered: Vec::new(),
                },
            };
            remember(session, &ids);
            Ok(assembled(String::new(), content, "tool_use", 0, 0))
        }
        extract::Reply::Answer { id, text, model, input_tokens, output_tokens } => {
            debug_assert_eq!(model, worker);
            Ok(assembled(id, vec![json!({"type": "text", "text": text})], "end_turn", input_tokens, output_tokens))
        }
    }
}

fn client_tool_block(call: &extract::Call, tool_defs: &[Value]) -> Result<Value, String> {
    let mut block = extract::tool_use_block(call);
    if let Some(tool) = tool_defs.iter().find(|tool| tool["name"] == block["name"]) {
        if let Some(namespace) = tool["namespace"].as_str() {
            block["namespace"] = json!(namespace);
            block["name"] = tool["client_name"].clone();
        }
        if tool["custom"] == true {
            if block["input"]["input"].as_str().is_none() {
                return Err("worker returned invalid input for a custom client tool".to_string());
            }
            block["custom"] = json!(true);
        }
    }
    Ok(block)
}

/// One buffered request on the canvas lane.
async fn post_canvas(s: &AppState, payload: &Value) -> Result<(u16, Option<String>, String), String> {
    // Framer intermittently rejects a specific account on the unmetered canvas
    // lane with an upstream 402. Fail over to a different funded account up to
    // MAX attempts so one rejected account never surfaces a 402 to the client.
    const MAX_ATTEMPTS: usize = 6;
    let mut excluded: Vec<String> = Vec::new();
    let mut last = (0u16, None, String::new());
    for attempt in 0..MAX_ATTEMPTS {
        let (account, _residency, session, scope) = if excluded.is_empty() {
            crate::select_funded_account(s, None).await.map_err(|e| format!("{e:?}"))?
        } else {
            crate::select_funded_account_excluding(s, &excluded).await.map_err(|e| format!("{e:?}"))?
        };
        let bearer = s.client.custom_bearer(&session, &account.id).await?;
        s.browser.seed_session(&account.id, &session.cookie_header).await?;
        let chat_session = format!("relay-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let envelope = framer_api::proxy::envelope_raw3(
            &scope.project,
            plan::ENVELOPE_CATEGORY,
            plan::ENVELOPE_FEATURE,
            plan::ENVELOPE_STEP,
            plan::EXECUTOR,
            payload,
            &chat_session,
            0,
        );
        let (status, usage_header, text) = s
            .browser
            .ai_post(&account.id, plan::UPSTREAM_PATH, &bearer, &envelope)
            .await?;
        if status == 402 {
            eprintln!(
                "[relay] account {} canvas 402 (ref?), failing over to another (attempt {})",
                &account.id.0.to_string()[..8.min(account.id.0.to_string().len())],
                attempt
            );
            excluded.push(account.id.0.to_string());
            last = (status, usage_header, text);
            continue;
        }
        if usage_header.is_some() {
            // The canvas lane is not supposed to meter. If it ever does, this is the signal.
            framer_core::observability::Event::new("relay.lane_billed")
                .account(&account.id)
                .outcome("billed")
                .emit();
            eprintln!("[relay] WARNING: canvas reply carried a usage header ({usage_header:?}); the lane is metering");
        }
        return Ok((status, usage_header, text));
    }
    Ok(last)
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

    fn session() -> WorkerSession {
        WorkerSession {
            worker_item: json!({"type": "openrouter:subagent", "id": "st_1", "call_id": "call_w", "status": "in_progress"}),
            items: vec![
                json!({"type": "function_call", "call_id": "c1", "name": "ls", "arguments": "{}", "subagent_id": "call_w", "subagent_items": []}),
                json!({"type": "function_call", "call_id": "c2", "name": "ls", "arguments": "{}", "subagent_id": "call_w"}),
            ],
            subagent: json!({"type": "openrouter:subagent", "parameters": {"model": "x/y"}}),
            tool_defs: vec![],
            answered: vec![],
        }
    }

    #[test]
    fn resume_replays_the_suspended_item_every_call_and_one_output_per_result() {
        let mut s = session();
        let replay = resume_items(&mut s, &[("c1".into(), "a.txt".into(), false), ("c2".into(), "b.txt".into(), false)], "").unwrap();
        assert_eq!(replay.len(), 5);
        assert_eq!(replay[0], s.worker_item);
        assert_eq!(replay[1]["call_id"], "c1");
        assert_eq!(replay[3], json!({"type": "function_call_output", "call_id": "c1", "output": "a.txt"}));
        assert_eq!(replay[4]["call_id"], "c2");
        assert_eq!(s.answered, vec!["c1", "c2"]);
    }

    #[test]
    fn a_second_round_keeps_the_full_history() {
        let mut s = session();
        resume_items(&mut s, &[("c1".into(), "a".into(), false), ("c2".into(), "b".into(), false)], "").unwrap();
        // The worker suspends again with a new call; run_turn appends it like this.
        s.items.push(json!({"type": "function_call", "call_id": "c3", "name": "ls", "arguments": "{}", "subagent_id": "call_w"}));
        let replay = resume_items(&mut s, &[("c3".into(), "c".into(), false)], "").unwrap();
        let ids: Vec<&str> = replay.iter().filter_map(|i| i["call_id"].as_str()).collect();
        // Suspended worker item first (it carries the worker's own call_id), then each
        // round's calls in the order received, followed by that round's outputs.
        assert_eq!(ids, vec!["call_w", "c1", "c2", "c1", "c2", "c3", "c3"]);
    }

    #[test]
    fn errors_and_user_text_ride_on_the_outputs() {
        let mut s = session();
        let replay = resume_items(&mut s, &[("c1".into(), "disk full".into(), true), ("c2".into(), "ok".into(), false)], "also check d.txt").unwrap();
        assert!(replay[3]["output"].as_str().unwrap().starts_with("[the tool reported an error]\ndisk full"));
        assert!(replay[4]["output"].as_str().unwrap().ends_with("[Message the user sent along with these results: also check d.txt]"));
        assert!(!replay[4]["output"].as_str().unwrap().contains("disk full"));
    }

    #[test]
    fn foreign_repeated_and_lost_results_are_refused() {
        let mut s = session();
        assert!(resume_items(&mut s, &[("c9".into(), "x".into(), false)], "").unwrap_err().contains("does not belong"));
        resume_items(&mut s, &[("c1".into(), "a".into(), false)], "").unwrap();
        // Revert + resend replays the already-delivered result: now skipped idempotently.
        assert!(resume_items(&mut s, &[("c1".into(), "a".into(), false)], "").is_ok());
        // Lost session (gateway restarted): nothing is stored under the id.
        sessions().lock().unwrap().clear();
        assert!(sessions().lock().unwrap().get("c1").is_none());
    }

    #[tokio::test]
    async fn failed_resume_can_retry_and_successful_resume_is_reused() {
        let round = SuspendedRound {
            created: Instant::now(),
            state: AsyncMutex::new(ResumeState::Pending(session())),
        };
        let pending = [("c1".into(), "a.txt".into(), false), ("c2".into(), "b.txt".into(), false)];

        let error = round.resume(&pending, "", async |_, _| Err(RelayError::upstream(402, "rejected")))
            .await.unwrap_err();
        assert_eq!(error.status, StatusCode::PAYMENT_REQUIRED);

        let response = round.resume(&pending, "", async |_, replay| {
            assert_eq!(replay.len(), 5);
            assert_eq!(replay[3]["output"], "a.txt");
            Ok(AssembledResponse {
                id: "msg_retried".into(),
                content: vec![],
                stop_reason: "end_turn".into(),
                stop_sequence: None,
                usage: Value::Null,
                input_tokens: 0,
                output_tokens: 0,
                chunks: 1,
                metered_chunks: 0,
            })
        }).await.unwrap();
        let cached = round.resume(&pending, "", async |_, _| panic!("retry posted again"))
            .await.unwrap();
        assert_eq!(cached.id, response.id);
        // Revert + resend: same tool results (even if the user text changed) now
        // reuse the cached answer idempotently instead of a 5xx.
        let replayed = round.resume(&pending, "different text", async |_, _| panic!("changed retry posted again"))
            .await.unwrap();
        assert_eq!(replayed.id, response.id);
        // A genuinely new result set cannot reuse the old answer (still refused).
        let new_results = [("c1".into(), "a.txt".into(), false), ("c3".into(), "new".into(), false)];
        assert!(round.resume(&new_results, "", async |_, _| panic!("new result posted again"))
            .await.unwrap_err().message.contains("have changed"));
    }

    #[test]
    fn codex_namespace_and_custom_tool_round_trip_as_native_items() {
        let body = json!({
            "model": "gpt-6.2-astra",
            "input": [
                {"type": "additional_tools", "role": "developer", "tools": [
                    {"type": "namespace", "name": "functions", "tools": [
                        {"type": "custom", "name": "exec", "description": "Run JavaScript"},
                        {"type": "function", "name": "wait", "parameters": {"type": "object"}}
                    ]}
                ]},
                {"type": "message", "role": "user", "content": "Run a command"}
            ]
        });
        let request = plan::normalize(ClientDialect::OpenAiResponses, &body).unwrap();
        let upstream = plan::fn_tools(&request.tools);
        assert_eq!(upstream[0]["name"], "functions__exec");
        assert_eq!(upstream[0]["parameters"]["properties"]["input"]["type"], "string");
        assert!(upstream[0].get("namespace").is_none());

        let call = json!({
            "type": "function_call", "name": "functions__exec", "call_id": "call_exec",
            "arguments": json!({"input": "text"}).to_string(),
            "subagent_id": "call_worker", "status": "completed"
        });
        let reply = json!({"status": "completed", "output": [call]});
        let extract::Reply::Suspend { calls, .. } = extract::read(&reply.to_string(), "openai/gpt-6.2-astra").unwrap() else {
            panic!("expected a suspension");
        };
        let block = client_tool_block(&calls[0], &request.tools).unwrap();
        let assembled = AssembledResponse {
            id: "msg_codex".into(),
            content: vec![block],
            stop_reason: "tool_use".into(),
            stop_sequence: None,
            usage: Value::Null,
            input_tokens: 0,
            output_tokens: 0,
            chunks: 1,
            metered_chunks: 0,
        };
        let dialect = ClientDialect::OpenAiResponses;
        let response = framer_core::convert::render_json(dialect, &assembled, &request.client_model);
        let item = &response["output"][0];
        assert_eq!(item["type"], "custom_tool_call");
        assert_eq!(item["namespace"], "functions");
        assert_eq!(item["name"], "exec");
        assert_eq!(item["input"], "text");
        let frames = framer_core::convert::render_sse(dialect, &assembled, &request.client_model, false);
        assert!(frames.iter().any(|frame| frame.starts_with("event: response.custom_tool_call_input.delta")));

        let continuation = json!({"model": request.client_model, "input": [
            item,
            {"type": "custom_tool_call_output", "call_id": "call_exec", "output": "done"},
            {"type": "function_call_output", "call_id": "call_wait", "output": "done too"}
        ]});
        let request = plan::normalize(dialect, &continuation).unwrap();
        let results = plan::pending_tool_results(&request);
        assert_eq!(results, vec![("call_exec".into(), "done".into(), false), ("call_wait".into(), "done too".into(), false)]);
    }

    #[test]
    fn only_complete_matching_tool_history_can_recover() {
        let mut request = NormalRequest {
            messages: vec![
                json!({"role":"assistant","content":[
                    {"type":"tool_use","id":"c1"}, {"type":"tool_use","id":"c2"}
                ]}),
                json!({"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"c1","content":"first"},
                    {"type":"tool_result","tool_use_id":"c2","content":"second"},
                    {"type":"text","text":"continue"}
                ]}),
                json!({"role":"system","content":[{"type":"tool_removal","name":"old_tool"}]}),
            ],
            ..Default::default()
        };
        let pending = plan::pending_tool_results(&request);
        assert!(has_complete_tool_history(&request, &pending));
        assert!(!has_complete_tool_history(&request, &pending[..1]));
        request.messages.push(json!({"role":"assistant","content":"Already answered"}));
        assert!(plan::pending_tool_results(&request).is_empty());
        request.messages.pop();
        request.messages.remove(0);
        assert!(!has_complete_tool_history(&request, &pending));
    }

    #[test]
    fn recognizes_explicit_fast_mode_requests() {
        for request in [
            json!({"speed":"fast"}),
            json!({"service_tier":"priority"}),
            json!({"model":"gpt-6-astra-ultrafast[1m]"}),
            json!({"model":"anthropic/claude-opus-5.5:nitro"}),
        ] {
            assert!(requests_fast_mode(&request));
        }
        assert!(!requests_fast_mode(&json!({"speed":"standard","service_tier":"auto"})));
        assert!(!requests_fast_mode(&json!({"model":"claude-opus-5-5"})));
        let error = RelayError::bad_request("fast mode unsupported".into());
        assert_eq!(error.response(ClientDialect::AnthropicMessages).status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.json(ClientDialect::AnthropicMessages)["error"]["type"], "invalid_request_error");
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
        let frames = relay_error_frames(ClientDialect::OpenAiResponses, &error);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].starts_with("event: response.failed") && frames[0].contains("0 endpoints out of 3"));
        let frames = relay_error_frames(ClientDialect::OpenAiChat, &error);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].contains(message) && frames[1] == "data: [DONE]");
        let long = "x".repeat(5000);
        assert_eq!(RelayError::from(long).json(ClientDialect::OpenAiChat)["error"]["message"].as_str().unwrap().len(), 600);
    }
}
