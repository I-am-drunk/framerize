//! SYSTEM ROUTE: designate paid account(s); Framerize auto-finds the paid
//! workspace, joins every other sessionful account in the DB to it, and serves
//! from the funded members — spreading Castle/device risk instead of
//! concentrating on one login.
//!
//! Mounted once as `/api/system`; delete this file AND its one `.nest("/api/system", ...)`
//! line in `lib.rs::router` to remove the whole feature if Framer changes.
//!
//! Mechanics (verified, reference/analysis/verified-captures-2026-10-01.md):
//!   POST /web/teams/{teamId}/join-link {"joinLinkEnabled":true}  (cookie) -> {joinLink:{id}}
//!   POST /web/teams/join   {"joinLinkId": id}                     (cookie) -> 200 (grants editor)
//! Both are cookie-authenticated /web API calls via `FramerClient::web_post_json`
//! using the account's stored session — no browser, one HTTP round trip per account.

use std::collections::HashMap;
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

use super::accounts::populate_extra_scopes;
use super::pool_control;
use super::AppState;
use framer_core::account::{ManagedAccount, WorkspaceScope};
use framer_core::ids::{ProjectId, TeamId};
use framer_core::port::Session;

pub fn system_routes(state: AppState) -> Router {
    Router::new()
        .route("/workspace", post(workspace_handler))
        .route("/join", post(join_handler))
        .with_state(state)
}

/// Mint (or reuse) the team's join link on an existing member. One POST.
async fn mint_join_link(s: &AppState, session: &Session, team: &str) -> Result<String, String> {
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

fn belongs_to(acc: &ManagedAccount, team: &str) -> bool {
    if let Some(t) = acc.current_team.as_ref() {
        if t.0 == team {
            return true;
        }
    }
    acc.extra_workspaces.iter().any(|ws| ws.team.0 == team)
}

/// After confirming paid-team membership, ensure the account carries the paid
/// team's scope (the selector then sees it as funded), independent of scan
/// timing; pick up any other credited workspaces and persist.
async fn ensure_paid_scope(
    s: &AppState,
    account: &mut ManagedAccount,
    session: &Session,
    paid_team: &str,
    paid_project: &str,
) {
    populate_extra_scopes(s, session, account).await;
    if !belongs_to(account, paid_team) && !paid_project.is_empty() {
        account
            .extra_workspaces
            .push(WorkspaceScope { team: TeamId(paid_team.to_string()), project: ProjectId(paid_project.to_string()) });
    }
    if let Err(e) = s.state.upsert(account).await {
        eprintln!("[team] scope persist failed: {e}");
    }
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

    // Resolve the designated paid account(s): their teams become the join target,
    // and the first one with a current project supplies the paid scope.
    let mut paid_teams: Vec<String> = Vec::new();
    let mut paid_project = String::new();
    for pid in &paid_ids {
        if let Some(acc) = pool.iter().find(|a| a.id.0.to_string() == *pid) {
            if let Some(t) = acc.current_team.as_ref() {
                if !paid_teams.contains(&t.0) {
                    paid_teams.push(t.0.clone());
                }
            }
            if paid_project.is_empty() {
                if let Some(cp) = acc.current_project.as_ref() {
                    paid_project = cp.0.to_string();
                }
            }
        }
    }
    let paid_team = paid_teams.first().cloned().unwrap_or_default();
    if paid_team.is_empty() {
        return bad("no paid team resolved from body.paid accounts");
    }

    // Mint one join link for the paid team via the first paid account with a session.
    let mut join_link = String::new();
    'outer: for pid in &paid_ids {
        let Some(paid) = pool.iter().find(|a| a.id.0.to_string() == *pid) else {
            continue;
        };
        let Ok(Some(sess)) = s.sessions.load(&paid.framer_user_id).await else {
            continue;
        };
        if let Ok(id) = mint_join_link(&s, &sess, &paid_team).await {
            join_link = id;
            break 'outer;
        }
    }
    if join_link.is_empty() {
        return bad(format!("could not mint a join link for team {paid_team}"));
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
        let mut owned = acc.clone();
        if belongs_to(&owned, &paid_team) {
            ensure_paid_scope(&s, &mut owned, &session, &paid_team, &paid_project).await;
            already.push(owned.id.0.to_string());
            continue;
        }
        match s
            .client
            .web_post_json(&session, "/web/teams/join", json!({ "joinLinkId": join_link }))
            .await
        {
            Ok(_) => {
                ensure_paid_scope(&s, &mut owned, &session, &paid_team, &paid_project).await;
                eprintln!("[team] joined {} -> {paid_team}", sid(&owned.id));
                joined.push(owned.id.0.to_string());
            }
            // 409 = already a member; refresh + serve.
            Err(e) if e.contains("409") && e.to_lowercase().contains("member") => {
                ensure_paid_scope(&s, &mut owned, &session, &paid_team, &paid_project).await;
                eprintln!("[team] {} already member ({e})", sid(&owned.id));
                joined.push(owned.id.0.to_string());
            }
            Err(e) => {
                eprintln!("[team] join {} -> {paid_team} failed: {e}", sid(&owned.id));
                failed.push(owned.id.0.to_string());
            }
        }
    }

    // Serving roster = members funded by the paid team. Exclude the designated
    // paid accounts (the flagged owner 5545c03a 402s on canvas; it is the
    // join-link minter only).
    let mut eligible: Vec<String> = Vec::new();
    for id in already.iter().chain(joined.iter()) {
        if !eligible.contains(id) && !paid_ids.iter().any(|p| p == id) {
            eligible.push(id.clone());
        }
    }
    let mut report = json!({
        "paid": paid_ids,
        "paid_teams": paid_teams,
        "paid_project": paid_project,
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

/// Single-account join primitive: `{"account","paid","team"}`.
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
    let paid_project = paid.current_project.as_ref().map(|p| p.0.to_string()).unwrap_or_default();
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
    let mut owned = account.clone();
    let ok = match s
        .client
        .web_post_json(&session, "/web/teams/join", json!({ "joinLinkId": link }))
        .await
    {
        Ok(v) => {
            ensure_paid_scope(&s, &mut owned, &session, team, &paid_project).await;
            (json!({ "joined": true, "team": team, "body": v }), axum::http::StatusCode::OK)
        }
        Err(e) if e.contains("409") && e.to_lowercase().contains("member") => {
            ensure_paid_scope(&s, &mut owned, &session, team, &paid_project).await;
            (json!({ "joined": false, "already_member": true, "team": team, "error": e }), axum::http::StatusCode::OK)
        }
        Err(e) => (json!({ "joined": false, "error": e }), axum::http::StatusCode::BAD_GATEWAY),
    };
    (ok.1, Json(ok.0)).into_response()
}

fn bad(message: impl Into<String>) -> Response {
    let message: String = message.into();
    (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

fn sid(id: &framer_core::ids::AccountId) -> String {
    id.0.to_string().chars().take(8).collect()
}
