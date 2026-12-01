//! SYSTEM ROUTE: designate paid account(s); Framerize auto-finds the paid
//! workspace, joins every other sessionful account in the DB to it, refreshes
//! + persists each scope, and serves from the funded members — spreading
//! Castle/device risk instead of concentrating on one login.
//!
//! Mounted once as `/api/system`; delete this file AND its one `.nest("/api/system", ...)`
//! line in `lib.rs::router` to remove the whole feature if Framer changes.
//!
//! Mechanics (verified, reference/analysis/verified-captures-2026-10-01.md):
//!   POST /web/teams/{teamId}/join-link {"joinLinkEnabled":true}  (cookie) -> {joinLink:{id}}
//!   POST /web/teams/join   {"joinLinkId": id}                     (cookie) -> 200 (grants editor)
//! Both are cookie-authenticated /web API calls done via `FramerClient::web_post_json`
//! using the account's stored session + the transport's X-Requested-By header —
//! NO browser spawn (no memory pressure, one HTTP round trip per account).

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use super::accounts::populate_extra_scopes;
use super::pool_control;
use super::AppState;
use framer_core::account::ManagedAccount;
use framer_core::port::Session;

pub fn system_routes(state: AppState) -> Router {
    Router::new()
        .route("/workspace", post(workspace_handler))
        .route("/join", post(join_handler))
        .with_state(state)
}

/// Mint (or reuse) the team's join link on an existing member. One POST.
async fn mint_join_link(
    s: &AppState,
    session: &Session,
    team: &str,
) -> Result<String, String> {
    let path = format!("/web/teams/{team}/join-link");
    let v = s
        .client
        .web_post_json(session, &path, json!({ "joinLinkEnabled": true }))
        .await
        .map_err(|e| format!("join-link {team}: {e}"))?;
    for p in ["/joinLink/id", "/joinLinkId", "/id"] {
        if let Some(id) = v.pointer(p).and_then(Value::as_str) {
            return Ok(id.to_string());
        }
    }
    Err(format!("join-link {team}: no id parsed from {v}"))
}

/// True if the account already belongs to `team` (current scope or an extra scope).
fn belongs_to(acc: &ManagedAccount, team: &str) -> bool {
    if let Some(t) = acc.current_team.as_ref() {
        if t.0 == team {
            return true;
        }
    }
    acc.extra_workspaces.iter().any(|ws| ws.team.0 == team)
}

async fn workspace_handler(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    let paid_ids: Vec<String> = body["paid"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if paid_ids.is_empty() {
        return bad("body.paid must be a non-empty array of account uuids");
    }
    let pool = match s.state.list().await {
        Ok(p) => p,
        Err(e) => return bad(format!("pool list: {e:?}")),
    };

    // Resolve the designated paid accounts and their teams.
    let mut paid_teams: Vec<String> = Vec::new();
    for pid in &paid_ids {
        if let Some(acc) = pool.iter().find(|a| a.id.0.to_string() == *pid) {
            if let Some(t) = acc.current_team.as_ref() {
                if !paid_teams.contains(&t.0) {
                    paid_teams.push(t.0.clone());
                }
            }
        }
    }
    if paid_teams.is_empty() {
        return bad("no paid team resolved from body.paid accounts");
    }

    // Mint one join link per paid team, via the first paid account with a session.
    let mut join_link_by_team: std::collections::HashMap<String, String> = Default::default();
    for team in &paid_teams {
        for pid in &paid_ids {
            let Some(paid) = pool.iter().find(|a| a.id.0.to_string() == *pid) else {
                continue;
            };
            let Ok(Some(sess)) = s.sessions.load(&paid.framer_user_id).await else {
                continue;
            };
            if let Ok(id) = mint_join_link(&s, &sess, team).await {
                join_link_by_team.insert(team.clone(), id);
                break;
            }
        }
    }

    let mut joined: Vec<String> = Vec::new();
    let mut already: Vec<String> = Vec::new();
    let mut no_session: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for acc in pool.iter() {
        if paid_ids.iter().any(|p| *p == acc.id.0.to_string()) {
            continue;
        }
        let session = match s.sessions.load(&acc.framer_user_id).await {
            Ok(Some(x)) => x,
            Ok(None) => {
                no_session.push(acc.id.0.to_string());
                continue;
            }
            Err(_) => {
                failed.push(acc.id.0.to_string());
                continue;
            }
        };
        // Already a member of a paid team? Just refresh + persist its scope.
        if paid_teams.iter().any(|t| belongs_to(acc, t)) {
            let mut owned = acc.clone();
            refresh(&s, &mut owned, &session).await;
            already.push(owned.id.0.to_string());
            continue;
        }
        // Join a paid team via its join link.
        let mut done = false;
        let mut owned = acc.clone();
        for team in &paid_teams {
            let Some(link) = join_link_by_team.get(team) else {
                continue;
            };
            match s
                .client
                .web_post_json(&session, "/web/teams/join", json!({ "joinLinkId": link }))
                .await
            {
                Ok(_) => {
                    refresh(&s, &mut owned, &session).await;
                    done = true;
                    break;
                }
                // 409 handled by the transport as "retryable 409 ..." already a member.
                Err(e) if e.contains("409") && e.to_lowercase().contains("member") => {
                    eprintln!("[team] {} already a member of {team} ({e})", sid(&owned.id));
                    refresh(&s, &mut owned, &session).await;
                    done = true;
                    break;
                }
                Err(e) => {
                    eprintln!("[team] join {} -> {team} failed: {e}", sid(&owned.id));
                }
            }
        }
        if done {
            joined.push(owned.id.0.to_string());
        } else {
            failed.push(owned.id.0.to_string());
        }
    }

    // Serving roster = members funded by the paid team's workspace. Exclude the
    // designated paid accounts (there is the join-link minter; the flagged owner
    // 5545c03a 402s on the canvas lane, so it must never serve).
    let mut eligible: Vec<String> = Vec::new();
    for id in already.iter().chain(joined.iter()) {
        if !eligible.contains(id) && !paid_ids.iter().any(|p| p == id) {
            eligible.push(id.clone());
        }
    }
    let mut report = json!({
        "paid": paid_ids,
        "paid_teams": paid_teams,
        "joined": joined,
        "already_members": already,
        "no_session": no_session,
        "failed": failed,
    });
    if !eligible.is_empty() {
        match set_eligibility(&s, &eligible).await {
            Ok(v) => {
                report["eligible"] = v;
                report["eligible_count"] = json!(eligible.len());
            }
            Err(e) => report["eligible_error"] = json!(e),
        }
    }
    (axum::http::StatusCode::OK, Json(report)).into_response()
}

async fn set_eligibility(s: &AppState, ids: &[String]) -> Result<Value, String> {
    let update: pool_control::ConfigUpdate =
        serde_json::from_value(json!({ "eligible_accounts": ids })).map_err(|e| format!("config parse: {e}"))?;
    match crate::pool_control::configure(State(s.clone()), Json(update)).await {
        Ok(cfg) => Ok(serde_json::to_value(cfg.0).unwrap_or(json!({}))),
        Err(e) => Err(format!("configure: {e:?}")),
    }
}

/// Single-account join primitive for agents: `{"account","paid","team"}`.
async fn join_handler(State(s): State<AppState>, Json(body): Json<Value>) -> Response {
    let Some(account_id) = body.get("account").and_then(Value::as_str) else {
        return bad("body.account (uuid, the account to join) required");
    };
    let Some(paid_id) = body.get("paid").and_then(Value::as_str) else {
        return bad("body.paid (uuid, an existing member of the team) required");
    };
    let Some(team) = body.get("team").and_then(Value::as_str) else {
        return bad("body.team (teamId) required");
    };
    let pool = match s.state.list().await {
        Ok(p) => p,
        Err(e) => return bad(format!("pool list: {e:?}")),
    };
    let account = match pool.iter().find(|a| a.id.0.to_string() == account_id) {
        Some(a) => a.clone(),
        None => return bad("unknown account"),
    };
    let paid = match pool.iter().find(|a| a.id.0.to_string() == paid_id) {
        Some(a) => a.clone(),
        None => return bad("unknown paid member"),
    };
    let paid_session = match s.sessions.load(&paid.framer_user_id).await {
        Ok(Some(x)) => x,
        _ => return bad("paid member has no session"),
    };
    let session = match s.sessions.load(&account.framer_user_id).await {
        Ok(Some(x)) => x,
        Ok(None) => return bad("account has no session"),
        Err(e) => return bad(format!("session: {e:?}")),
    };
    let link = match mint_join_link(&s, &paid_session, team).await {
        Ok(l) => l,
        Err(e) => return bad(e),
    };
    match s
        .client
        .web_post_json(&session, "/web/teams/join", json!({ "joinLinkId": link }))
        .await
    {
        Ok(v) => {
            let mut owned = account.clone();
            refresh(&s, &mut owned, &session).await;
            (axum::http::StatusCode::OK, Json(json!({ "joined": true, "team": team, "body": v }))).into_response()
        }
        Err(e) if e.contains("409") && e.to_lowercase().contains("member") => {
            let mut owned = account.clone();
            refresh(&s, &mut owned, &session).await;
            (axum::http::StatusCode::OK, Json(json!({ "joined": false, "already_member": true, "team": team, "error": e }))).into_response()
        }
        Err(e) => (axum::http::StatusCode::BAD_GATEWAY, Json(json!({ "joined": false, "error": e }))).into_response(),
    }
}

async fn refresh(s: &AppState, account: &mut ManagedAccount, session: &Session) {
    populate_extra_scopes(s, session, account).await;
    if let Err(e) = s.state.upsert(account).await {
        eprintln!("[team] scope persist failed: {e}");
    }
}

fn bad(message: impl Into<String>) -> Response {
    let message: String = message.into();
    (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

fn sid(id: &framer_core::ids::AccountId) -> String {
    id.0.to_string().chars().take(8).collect()
}
