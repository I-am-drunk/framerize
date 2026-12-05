//! Debug test surface: one route that sends ANY request to Framer as one
//! pool account and returns the raw answer. For probing routes the gateway
//! does not serve (usage reads, odd methods, custom headers, raw bodies).
//!
//! Rules baked in: the Pro account is refused, any refund path is refused,
//! and `do_refund` in a body is refused.
//!
//! POST /api/custom/test/raw
//!   { "account": "<id>", "path": "/ai/v3/usage/total/?projectId=__scope__",
//!     "method": "GET", "headers": {...}, "body": "<raw text>" | null,
//!     "auth": "ai" | "cookie" | "none"      (default "ai" for /ai/*, else "cookie")
//!     "mode": "page" | "direct"             (default "page": from the account's browser page)
//!     "castle": true | false                (page mode only; default true for POST to /ai/)
//!     "timeout": seconds                    (page mode, default 180) }
//! `__scope__` anywhere in the path or body is replaced with the account's own project id.

use super::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

const PRO: &str = "5545c03a-0d3c-4640-8a93-91ff51b3532a";

pub fn test_routes(state: AppState) -> Router {
    Router::new()
        .route("/test/raw", post(test_raw_handler))
        .with_state(state)
}

async fn test_raw_handler(State(s): State<AppState>, Json(body): Json<serde_json::Value>) -> Response {
    let acct = body.get("account").and_then(|v| v.as_str()).map(|x| x.to_string());
    let Some(acct) = acct else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "account required"}))).into_response();
    };
    if acct == PRO {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "the Pro account is off limits"}))).into_response();
    }
    let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let raw_body = body.get("body").cloned();
    let body_text = match &raw_body {
        Some(serde_json::Value::String(t)) => t.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    let low = format!("{} {}", path, body_text).to_lowercase();
    if low.contains("refund") {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "refund is refused by rule"}))).into_response();
    }
    let (account, _res, session, scope) = match crate::select_funded_account(&s, Some(acct)).await {
        Ok(t) => t,
        Err(e) => {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("no funded: {e:?}")})))
                .into_response()
        }
    };
    let path = path.replace("__scope__", &scope.project.0);
    let body_text = body_text.replace("__scope__", &scope.project.0);
    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("GET").to_uppercase();
    let is_ai = path.starts_with("/ai/");
    let auth = body
        .get("auth")
        .and_then(|v| v.as_str())
        .unwrap_or(if is_ai { "ai" } else { "cookie" })
        .to_string();
    let mut headers: serde_json::Map<String, serde_json::Value> = body
        .get("headers")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    headers.insert("x-requested-by".into(), serde_json::json!("Framer"));
    let is_post_ai = method == "POST" && is_ai;
    let castle = body.get("castle").and_then(|v| v.as_bool()).unwrap_or(is_post_ai);
    let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("page").to_string();

    if mode == "direct" {
        // Plain request from the gateway host itself: no browser, no device token.
        let client = match reqwest::Client::builder()
            .user_agent("Framerize/0.1")
            .timeout(std::time::Duration::from_secs(170))
            .build()
        {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))).into_response(),
        };
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
        let url = format!("https://api.framer.com{}", path);
        let mut req = client.request(m, &url);
        for (k, v) in &headers {
            if let Some(v) = v.as_str() {
                req = req.header(k.as_str(), v);
            }
        }
        let has_body = !matches!(raw_body, None | Some(serde_json::Value::Null));
        match auth.as_str() {
            "ai" => {
                let bearer = match s.client.custom_bearer(&session, &account.id).await {
                    Ok(b) => b,
                    Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("bearer: {e}")}))).into_response(),
                };
                req = req.bearer_auth(bearer);
            }
            "cookie" => req = req.header("cookie", &session.cookie_header),
            _ => {}
        }
        if has_body {
            req = req.body(body_text);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("transport: {e}")}))).into_response(),
        };
        let status = resp.status().as_u16();
        let rh: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).to_string()))
            .collect();
        let text = resp.text().await.unwrap_or_default();
        return Json(serde_json::json!({
            "mode": "direct", "account": account.id.0, "path": path, "method": method,
            "status": status, "headers": rh, "body": text,
        }))
        .into_response();
    }

    // Page mode: from the account's own browser page.
    let bearer = if auth == "ai" {
        match s.client.custom_bearer(&session, &account.id).await {
            Ok(b) => Some(b),
            Err(e) => {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("bearer: {e}")})))
                    .into_response()
            }
        }
    } else if auth == "cookie" {
        // credentials:include in the page carries the session cookie itself.
        if let Err(e) = s.browser.seed_session(&account.id, &session.cookie_header).await {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"error": format!("seed: {e}")}))).into_response();
        }
        None
    } else {
        None
    };
    let req = serde_json::json!({
        "path": path,
        "method": method,
        "headers": headers,
        "body": if has_body(&raw_body) { serde_json::Value::String(body_text) } else { serde_json::Value::Null },
        "bearer": bearer,
        "castle": castle,
        "projectId": if is_ai { serde_json::json!(scope.project.0) } else { serde_json::Value::Null },
        "timeout": body.get("timeout").and_then(|v| v.as_u64()).unwrap_or(180),
    });
    let v = match s.browser.ai_fetch(&account.id, &req).await {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error": format!("page: {e}")}))).into_response()
        }
    };
    Json(serde_json::json!({
        "mode": "page", "account": account.id.0, "path": path, "method": method,
        "status": v.get("status").cloned().unwrap_or(serde_json::Value::Null),
        "headers": v.get("headers").cloned().unwrap_or(serde_json::json!({})),
        "body": v.get("text").cloned().unwrap_or(serde_json::Value::String(String::new())),
    }))
    .into_response()
}

fn has_body(v: &Option<serde_json::Value>) -> bool {
    !matches!(v, None | Some(serde_json::Value::Null))
}
