//! Debug surface: one raw send, as given. The scripts under the gateway's
//! `scripts/` folder use it for probes.

use super::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use axum::Json;

pub fn custom_routes(state: AppState) -> Router {
    Router::new()
        .route("/raw_post", post(raw_post_handler))
        .with_state(state)
}

/// Raw send: `envelope` goes upstream byte-for-byte as given (only `castleToken` is
/// minted in-page), on `path`, from the account named by `account` or the
/// `x-framerize-account` header. Reports the X-Framer-Ai-Usage header every time so a
/// send can be told apart as counted or not. Never refunds.
async fn raw_post_handler(
    State(s): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let acct = body
        .get("account")
        .and_then(|v| v.as_str())
        .or_else(|| headers.get("x-framerize-account").and_then(|v| v.to_str().ok()))
        .map(|x| x.to_string());
    let (account, _res, session, scope) = match crate::select_funded_account(&s, acct).await {
        Ok(t) => t,
        Err(e) => {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("no funded: {e:?}")})))
                .into_response()
        }
    };
    let bearer = match s.client.custom_bearer(&session, &account.id).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": format!("bearer: {e}")})).into_response(),
            )
                .into_response()
        }
    };
    if s.browser.seed_session(&account.id, &session.cookie_header).await.is_err() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "seed fail"})).into_response(),
            )
                .into_response();
    }
    let Some(mut envelope) = body.get("envelope").cloned() else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "envelope required"}))).into_response();
    };
    // Convenience for probes: the literal "__scope__" as projectId means the account's own.
    if envelope.get("projectId").and_then(|v| v.as_str()) == Some("__scope__") {
        envelope["projectId"] = serde_json::Value::String(scope.project.0.clone());
    }
    let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("/ai/v3/chat/").to_string();
    let led0 = s.client.usage(&session, &scope.team).await.map(|x| x.available).unwrap_or(f64::NAN);
    let serve = s.browser.ai_post(&account.id, &path, &bearer, &envelope).await;
    let (status, usage_hdr, text) = match serve {
        Ok(t) => t,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("transport: {e}"), "account": account.id.0})))
                .into_response()
        }
    };
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let led1 = s.client.usage(&session, &scope.team).await.map(|x| x.available).unwrap_or(f64::NAN);
    eprintln!(
        "[raw-post] account={} path={path} -> status={status} usage={usage_hdr:?} len={}",
        &account.id.0.to_string()[..8],
        text.chars().count()
    );
    Json(serde_json::json!({
        "account": account.id.0, "team": scope.team.0, "path": path,
        "status": status, "usage_hdr": usage_hdr,
        "body": text.chars().take(600_000).collect::<String>(),
        "ledger_before": led0, "ledger_after": led1,
    }))
    .into_response()
}
