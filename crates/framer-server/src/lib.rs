//! HTTP server. It renders state and forwards typed calls into `framer-core`,
//! and mounts the relay (`relay/`), the serving route for every client.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use framer_core::account::ManagedAccount;
use framer_core::credits::Deps;
use framer_core::ids::AccountId;
use framer_core::port::{BrowserBridge, FramerClient, SessionStore, StateStore};
use serde::Deserialize;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::services::ServeDir;

mod accounts;
mod custom_admin;
mod custom_test;
/// The relay: the gateway's serving route.
mod relay;
mod team_sync;
mod serving_accounts;
mod pool_config;
mod pool_control;
pub use serving_accounts::{ServingAccountPolicy, SERVING_ACCOUNTS_ENV};
pub use pool_config::{PoolConfig, EligibleAccounts, AllAccounts, POOL_SETTING_KEY};
pub use pool_control::prewarm_accounts;
use pool_control::{lease_account, RequestResidency};

// Re-exported for endpoint tests.
#[cfg(test)]
pub(crate) use accounts::pool_shape;

#[derive(Clone)]
pub struct AppState {
    pub client: Arc<dyn FramerClient>,
    pub browser: Arc<dyn BrowserBridge>,
    pub sessions: Arc<dyn SessionStore>,
    pub state: Arc<dyn StateStore>,
    /// Paces requests against Framer's per-workspace concurrency cap so a large
    /// fleet queues instead of collecting 429s (framer_core::gate).
    pub gate: Arc<framer_core::gate::ConcurrencyGate>,
    /// Environment-level Castle-wave guard: pauses ALL traffic when refusals
    /// cluster across accounts (framer_core::wave).
    pub wave: Arc<framer_core::wave::WaveGuard>,
    /// Shared eligibility, residency and admission controls.
    pub serving_accounts: Arc<ServingAccountPolicy>,
}

pub fn router(state: AppState, web_dir: &str) -> Router {
    let api = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/accounts", get(accounts::accounts))
        .route("/pool", get(accounts::pool_shape))
        .route("/pool/config", get(pool_control::config).post(pool_control::configure))
        .route("/pool/activate", post(pool_control::activate))
        .route("/pool/park", post(pool_control::park))
        .route("/accounts/remove", post(accounts::remove_account))
        .route("/accounts/dedupe", post(accounts::dedupe_accounts))
        .route("/accounts/begin", post(begin_login))
        .route("/accounts/complete", post(complete_login))
        .route("/accounts/import", post(import_account))
        .route("/accounts/live", get(accounts::accounts_live))
        .with_state(state.clone());

    Router::new()
        .nest("/api", api)
        .nest("/api/custom", custom_admin::custom_routes(state.clone()))
        .nest("/api/system", team_sync::system_routes(state.clone()))
        .nest("/anthropic", relay::routes(state.clone()))
        .nest("/openai", relay::routes(state.clone()))
        .nest("/antigravity", relay::routes(state.clone()))
        .fallback_service(ServeDir::new(web_dir))
        .layer(axum::middleware::from_fn(access_log))
        // Claude Code sends multi-MB contexts (images, long histories): axum's
        // 2MB default was 413ing real sessions (2026-10-05).
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
}

async fn access_log(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let t0 = std::time::Instant::now();
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    if path != "/api/health" {
        use framer_core::observability::Event;
        Event::new("http.request")
            .field("method", method)
            .field("path", path)
            .field("status", status)
            .duration_ms(framer_core::observability::elapsed_ms(t0))
            .outcome(if status < 400 { "ok" } else { "error" })
            .emit();
    }
    resp
}

pub async fn serve(state: AppState, web_dir: &str, addr: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "framerize listening");
    axum::serve(listener, router(state, web_dir)).await
}

async fn pick_funded_scope(
    s: &AppState,
    account: &ManagedAccount,
    session: &framer_core::port::Session,
) -> Result<framer_core::account::WorkspaceScope, ApiError> {
    let scopes = account.all_scopes();
    if scopes.is_empty() {
        return Err(ApiError::Internal("account has no current project".into()));
    }
    let floor: f64 = framer_core::rotation::bill_floor();
    let mut funded: Vec<framer_core::account::WorkspaceScope> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for sc in &scopes {
        let team = sc.team.0.clone();
        // Live balance: fresh cache read, else fetch (one GET per stale team
        // per 60s -- the ledger endpoint is rate-limited, the cache carries it).
        let live = match framer_core::rotation::cached_live_balance(&team) {
            Some(b) => Some(b),
            None => match s.client.usage(session, &sc.team).await {
                Ok(snap) => {
                    framer_core::rotation::note_live_balance(&team, snap.available);
                    framer_core::rotation::note_live_renewal(&team, snap.renews_at.clone());
                    Some(snap.available)
                }
                Err(_) => None,
            },
        };
        if framer_core::rotation::is_saturated(&team) {
            skipped.push(format!("{} saturated", &team[..8.min(team.len())]));
            continue;
        }
        match live {
            Some(b) if b < floor => {
                skipped.push(format!("{} empty ({:.0})", &team[..8.min(team.len())], b));
            }
            Some(_) => funded.push(sc.clone()),
            // Unreadable ledger (rate-limited right now): admit it only if it
            // has never been seen empty -- the request's own ledger read at
            // dispatch will catch a dead one, and retry lands elsewhere.
            None => funded.push(sc.clone()),
        }
    }
    if funded.is_empty() {
        return Err(ApiError::ServingCapacity(format!(
            "account {} has no funded workspace (all skipped: {}); exclude it from the pool or credit a workspace",
            &account.id.0.to_string()[..8.min(account.id.0.to_string().len())],
            skipped.join(", ")
        )));
    }
    // FATTEST-SCOPE FIRST (2026-11-10, live-proved): the -0.010182 dust settles
    // land EXCLUSIVELY on thin scopes (~16.8 balance), never on 300+ ones.
    // Rank funded scopes by live balance desc; round-robin only among scopes
    // within 20% of the fattest (spreads load without touching thin ice).
    let bal = |sc: &framer_core::account::WorkspaceScope| -> f64 {
        framer_core::rotation::cached_live_balance(&sc.team.0).unwrap_or(f64::MAX)
    };
    let mut ranked = funded.clone();
    ranked.sort_by(|a, b| bal(b).partial_cmp(&bal(a)).unwrap_or(std::cmp::Ordering::Equal));
    let top = bal(&ranked[0]);
    let room: Vec<_> = ranked.into_iter().take_while(|sc| bal(sc) >= top * 0.8).collect();
    let room = if room.is_empty() { funded } else { room };
    let start = framer_core::rotation::next_scope_idx(&account.id.0.to_string(), room.len());
    Ok(room[start].clone())
}

pub(crate) async fn select_funded_account(
    s: &AppState,
    account_hdr: Option<String>,
) -> Result<(ManagedAccount, RequestResidency, framer_core::port::Session, framer_core::account::WorkspaceScope), ApiError> {
    select_funded_account_filtered(s, account_hdr, &[]).await
}

pub(crate) async fn select_funded_account_excluding(
    s: &AppState,
    excluded: &[String],
) -> Result<(ManagedAccount, RequestResidency, framer_core::port::Session, framer_core::account::WorkspaceScope), ApiError> {
    select_funded_account_filtered(s, None, excluded).await
}

async fn select_funded_account_filtered(
    s: &AppState,
    account_hdr: Option<String>,
    excluded: &[String],
) -> Result<(ManagedAccount, RequestResidency, framer_core::port::Session, framer_core::account::WorkspaceScope), ApiError> {
    // Try the WHOLE pool: dead accounts are dead-marked during the walk and
    // skipped fast on the next request; the first request after a restart may
    // still pay one live ledger read per account, then every later request is
    // instant. Each account is tried at most once. The attempt cap is learned
    // from the FIRST pool read (which also serves the first selection), so a
    // rejected request still costs exactly one read (admission tests count).
    let mut pool_len = usize::MAX;
    let mut tried: Vec<String> = excluded.iter().cloned().collect();
    // Resident-slot churn is transient: allow a bounded wait for a free slot.
    // Browsers boot in seconds-to-a-couple-minutes after a daemon restart, so a
    // first request during the warm-up window must wait for a resident to become
    // ready (up to this deadline) instead of surging an instant 502.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while tried.len() < pool_len {
        let pool = s.state.list().await.map_err(ApiError::Internal)?;
        pool_len = pool.len().max(1);
        let account = match if tried.is_empty() {
            s.serving_accounts.select(pool, account_hdr.as_deref())
        } else {
            s.serving_accounts.select_fresh(pool, &tried)
        } {
            Ok(a) => a,
            // Capacity is momentarily exhausted (every slot busy/transitioning):
            // wait a beat and re-select instead of surfacing an instant 503. The
            // deadline above bounds how long we wait.
            Err(ApiError::PoolBusy(_)) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                continue;
            }
            Err(e) => return Err(e),
        };
        // A selected account's browser may still be booting right after a daemon
        // restart ("browser is starting"); lease raises PoolBusy then. Wait (same
        // deadline) and re-select instead of surfacing an instant 502.
        let residency = match lease_account(s, account.id).await {
            Ok(lease) => RequestResidency::new(lease),
            Err(e @ ApiError::PoolBusy(_)) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                continue;
            }
            Err(e) => return Err(e),
        };
        // A cooling account must not 503 the request: fail over to a fresh
        // account (same as a dead one). The request only errors when every
        // account in the pool is cooling or dead at once.
        let account = match current_account(s, account.id).await {
            Ok(a) => a,
            Err(ApiError::AccountCooling { .. }) => {
                eprintln!(
                    "[select] account {} cooling; failing over",
                    &account.id.0.to_string()[..8.min(account.id.0.to_string().len())]
                );
                tried.push(account.id.0.to_string());
                continue;
            }
            Err(e) => return Err(e),
        };
        let session = s
            .sessions
            .load(&account.framer_user_id)
            .await
            .map_err(ApiError::Internal)?
            .ok_or_else(|| ApiError::Internal("account has no session".into()))?;
        match pick_funded_scope(s, &account, &session).await {
            Ok(scope) => return Ok((account, residency, session, scope)),
            Err(_e) => {
                eprintln!(
                    "[select] account {} has no funded workspace; failing over ({})",
                    &account.id.0.to_string()[..8.min(account.id.0.to_string().len())],
"(dead workspace)"
                );
                tried.push(account.id.0.to_string());
                continue;
            }
        }
    }
    Err(ApiError::ServingCapacity(
        "no account has a funded workspace right now (credit one or drop the dead ones from the pool)".into(),
    ))
}

async fn current_account(s: &AppState, id: AccountId) -> Result<ManagedAccount, ApiError> {
    let snapshot = s.serving_accounts.residents.snapshot()
        .map_err(|e| ApiError::PoolBusy(e.to_string()))?;
    if snapshot.residents.iter().any(|slot| slot.account == id
        && (slot.uncertain || slot.status == framer_core::resident_pool::ResidentStatus::Closing)) {
        return Err(ApiError::PoolBusy("account browser cleanup is unconfirmed or closing".into()));
    }
    let account = s.state.get(id).await.map_err(ApiError::Internal)?
        .ok_or_else(|| ApiError::InvalidRequest("account not found".into()))?;
    if let Some(remaining) = s.wave.check() {
        return Err(ApiError::Cooling { retry_after_secs: remaining.as_secs().saturating_add(1) });
    }
    let now = framer_core::rotation::now_ms();
    if let Some(until) = account.cooling_until_ms.filter(|until| *until > now) {
        return Err(ApiError::AccountCooling { retry_after_secs: until.saturating_sub(now).div_ceil(1000) });
    }
    Ok(account)
}

#[derive(Deserialize)]
pub(crate) struct RemoveBody {
    pub(crate) account_id: AccountId,
    /// Also drop the browser profile (cookies/storage/fingerprint). Off by
    /// default: a removed record can be re-imported, and wiping the profile
    /// regenerates the Castle device id, which is the pattern risk engines
    /// punish (reference/analysis/framer-castle-token.md).
    #[serde(default)]
    wipe_profile: bool,
}

#[derive(Deserialize)]
pub(crate) struct DedupeBody {
    /// Dry run unless true, so the operator sees the plan first.
    #[serde(default)]
    pub(crate) apply: bool,
}

#[derive(Deserialize)]
struct BeginLoginBody {
    pub(crate) account_id: AccountId,
    email: String,
}

async fn begin_login(
    State(s): State<AppState>,
    Json(body): Json<BeginLoginBody>,
) -> Result<&'static str, ApiError> {
    s.serving_accounts.require(&body.account_id)?;
    let _management = pool_control::management(&s, body.account_id, true).await?;
    // Mint + signin happen INSIDE the account's browser: api.framer.com
    // validates request/environment consistency (Origin/UA/TLS vs the Castle
    // token's fingerprint) and 400s the bare-HTTP-client variant — observed.
    use framer_core::observability as obs;
    let t0 = std::time::Instant::now();
    let req_id = uuid::Uuid::new_v4().to_string();
    let r = s.browser.auth_begin(&body.account_id, &body.email).await;
    let mut ev = obs::Event::new("login.begin")
        .request_id(&req_id)
        .account(&body.account_id)
        .field("email", obs::mask_email(&body.email))
        .duration_ms(obs::elapsed_ms(t0));
    ev = match &r {
        Ok(()) => ev.outcome("ok"),
        Err(e) => ev.error(e),
    };
    ev.emit();
    r.map_err(ApiError::Internal)?;
    Ok("sent")
}

#[derive(Deserialize)]
struct CompleteLoginBody {
    pub(crate) account_id: AccountId,
    /// Login email. Stored (normalized) as the human-readable identity and the
    /// dedupe key, so the same account cannot be added twice by accident.
    email: Option<String>,
    /// The uuid from the emailed link's #token fragment.
    email_token: String,
    /// Display alias for the account record (e.g. the email).
    alias: Option<String>,
    /// Project to scope inference to (20-char base62 id from the project URL).
    /// Can also be set later.
    project_id: Option<String>,
}

async fn complete_login(
    State(s): State<AppState>,
    Json(body): Json<CompleteLoginBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    s.serving_accounts.require(&body.account_id)?;
    let _management = pool_control::management(&s, body.account_id, true).await?;
    // In-page token exchange; returns the session cookie read out of the
    // browser jar via CDP plus the in-page /web/users/me payload.
    use framer_core::observability as obs;
    let t0 = std::time::Instant::now();
    let req_id = uuid::Uuid::new_v4().to_string();
    let r = s
        .browser
        .auth_complete(&body.account_id, &body.email_token)
        .await;
    let mut ev = obs::Event::new("login.complete")
        .request_id(&req_id)
        .account(&body.account_id)
        .duration_ms(obs::elapsed_ms(t0));
    ev = match &r {
        Ok(_) => ev.outcome("ok"),
        Err(e) => ev.error(e),
    };
    ev.emit();
    let (cookie_header, me) = r.map_err(ApiError::Internal)?;
    let user_id = me["id"]
        .as_str()
        .ok_or_else(|| ApiError::Internal("bad /web/users/me response".into()))?;
    let session = framer_core::port::Session {
        active_user: framer_core::ids::FramerUserId(user_id.to_string()),
        cookie_header,
    };
    s.sessions.save(&session).await.map_err(ApiError::Internal)?;

    // Claim the second workspace's 500-credit grant BEFORE admission scans
    // (first TWO workspaces each get one, verified 2026-10-05). Best-effort.
    {
        let _ = s.client.claim_workspace_grant(&session).await;
    }
    let spaces = me["spaces"].as_array().cloned().unwrap_or_default();
    let first_org = spaces.iter().find(|sp| sp["scope"].as_str() == Some("organization")).cloned();
    let team = first_org
        .as_ref()
        .and_then(|sp| sp["ownerId"].as_str())
        .map(|t| framer_core::ids::TeamId(t.to_string()));

    let mut account = s
        .state
        .get(body.account_id)
        .await
        .map_err(ApiError::Internal)?
        .unwrap_or_else(|| ManagedAccount {
            id: body.account_id,
            alias: body.alias.clone().unwrap_or_else(|| "account".into()),
            email: None,
            framer_user_id: session.active_user.clone(),
            castle_device_id: uuid::Uuid::new_v4().to_string(),
            proxy: None,
            current_team: None,
            current_project: None,
            extra_workspaces: Vec::new(),
            state: framer_core::account::AccountState::Ready,
            credit: None,
            consecutive_failures: 0,
            cooldown_step: 0,
            cooling_until_ms: None,
        });
    // Dedupe by email BEFORE anything else: adding the same account twice
    // splits its credit ledger across two records and makes rotation think it
    // has more capacity than it does.
    if let Some(raw) = body.email.as_deref() {
        let email = framer_core::account::normalize_email(raw);
        let pool = s.state.list().await.map_err(ApiError::Internal)?;
        if let Some(dup) = pool
            .iter()
            .find(|a| a.id != account.id && a.email.as_deref() == Some(email.as_str()))
        {
            return Err(ApiError::Internal(format!(
                "{email} is already added as account {} — not adding it twice",
                dup.alias,
            )));
        }
        // The email is the operator-facing name; a uuid is not.
        if body.alias.is_none() {
            account.alias = email.clone();
        }
        account.email = Some(email);
    }
    account.framer_user_id = session.active_user.clone();
    account.state = framer_core::account::AccountState::Ready;
    if let Some(a) = &body.alias {
        account.alias = a.clone();
    }
    if team.is_some() {
        account.current_team = team;
    }
    if let Some(pid) = &body.project_id {
        account.current_project = Some(framer_core::ids::ProjectId(pid.clone()));
    }
    s.state.upsert(&account).await.map_err(ApiError::Internal)?;

    // Admission: scan EVERY workspace concurrently and refuse the account if
    // none has credits. An account with no credited workspace cannot serve a
    // single request, so admitting it just feeds rotation guaranteed failures.
    // Parked as Exhausted (not deleted) so the operator can see why, and so it
    // becomes usable the moment credits appear.
    let deps = Deps {
        client: s.client.as_ref(),
        browser: s.browser.as_ref(),
        sessions: s.sessions.as_ref(),
        state: s.state.as_ref(),
    };
    let claimed = accounts::claimed_workspaces(&s, account.id).await?;
    let admission =
        framer_core::credits::admit(&deps, &mut account, &session, &claimed).await;
    if let Err(e) = admission {
        account.state = framer_core::account::AccountState::Exhausted;
        s.state.upsert(&account).await.map_err(ApiError::Internal)?;
        return Err(ApiError::Internal(e.to_string()));
    }

    // Project: adopt the workspace's newest, else CREATE one — every AI call
    // needs a projectId and a fresh workspace has none.
    if account.current_project.is_none() {
        if let Some(team) = account.current_team.clone() {
            match s.client.team_projects(&session, &team).await {
                Ok(projects) => {
                    if let Some(first) = projects.into_iter().next() {
                        account.current_project = Some(first);
                    }
                }
                Err(e) => eprintln!("[login] project listing failed: {e}"),
            }
            if account.current_project.is_none() {
                match s.client.create_project(&session, &team).await {
                    Ok(p) => {
                        eprintln!("[login] created project {}", p.0);
                        account.current_project = Some(p);
                    }
                    Err(e) => eprintln!("[login] project creation failed (non-fatal): {e}"),
                }
            }
        }
    }
    // Multi-workspace goose: claim every other credited workspace as a rotated
    // scope (each carries its own 429 budget).
    accounts::populate_extra_scopes(&s, &session, &mut account).await;
    s.state.upsert(&account).await.map_err(ApiError::Internal)?;

    Ok(Json(serde_json::json!({
        "status": "signed-in",
        "team": account.current_team.as_ref().map(|t| t.0.clone()),
        "credits": account.credit.as_ref().map(|c| c.available),
        "account_id": account.id.0,
        "framer_user_id": account.framer_user_id.0,
        "team": account.current_team.map(|t| t.0),
        "project": account.current_project.map(|p| p.0),
    })))
}

#[derive(Deserialize)]
struct ImportBody {
    pub(crate) account_id: AccountId,
    /// Optional per-account egress proxy (residential etc.) — applied to the
    /// account's browser immediately.
    proxy: Option<String>,
    /// A live `session=…` cookie value (or full `session=…` header) captured
    /// from any browser already logged into the account. Login is the only
    /// IP-reputation-sensitive step; importing a session minted elsewhere
    /// lets a daemon on a flagged/blocked network operate the account.
    session_cookie: String,
    /// Login email. Same role as in complete_login: operator-facing identity
    /// and dedupe key.
    email: Option<String>,
    alias: Option<String>,
    project_id: Option<String>,
    /// Pin the account to a specific workspace (team). Without it the first
    /// org is used — wrong when an account has multiple workspaces and the
    /// credited one isn't first (2026-10-05: workspace 2 grants are real).
    team_id: Option<String>,
}

async fn import_account(
    State(s): State<AppState>,
    Json(body): Json<ImportBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let management = pool_control::management(&s, body.account_id, false).await?;
    let cookie_header = if body.session_cookie.starts_with("session=") {
        body.session_cookie.clone()
    } else {
        format!("session={}", body.session_cookie)
    };
    // Probe with the cookie to learn the user id (transport-level; /web/*
    // reads are cookie-only and not Castle-gated).
    let probe = framer_core::port::Session {
        active_user: framer_core::ids::FramerUserId(String::new()),
        cookie_header: cookie_header.clone(),
    };
    let me = s.client.me(&probe).await.map_err(ApiError::Internal)?;
    let user_id = me["id"]
        .as_str()
        .ok_or_else(|| ApiError::Internal("bad /web/users/me response (cookie invalid?)".into()))?;
    let session = framer_core::port::Session {
        active_user: framer_core::ids::FramerUserId(user_id.to_string()),
        cookie_header,
    };
    s.sessions.save(&session).await.map_err(ApiError::Internal)?;

    // Claim the second workspace's 500-credit grant BEFORE admission scans
    // (first TWO workspaces each get one, verified 2026-10-05). Best-effort:
    // admission below decides usability either way.
    if body.team_id.is_none() {
        let _ = s.client.claim_workspace_grant(&session).await;
    }

    let spaces = me["spaces"].as_array().cloned().unwrap_or_default();
    let first_org = if let Some(tid) = &body.team_id {
        spaces.iter().find(|sp| sp["ownerId"].as_str() == Some(tid.as_str())).cloned()
    } else {
        spaces.iter().find(|sp| sp["scope"].as_str() == Some("organization")).cloned()
    };
    let team = first_org
        .as_ref()
        .and_then(|sp| sp["ownerId"].as_str())
        .map(|t| framer_core::ids::TeamId(t.to_string()));

    let mut account = s
        .state
        .get(body.account_id)
        .await
        .map_err(ApiError::Internal)?
        .unwrap_or_else(|| ManagedAccount {
            id: body.account_id,
            alias: body.alias.clone().unwrap_or_else(|| "imported".into()),
            email: None,
            framer_user_id: session.active_user.clone(),
            castle_device_id: uuid::Uuid::new_v4().to_string(),
            proxy: None,
            current_team: None,
            current_project: None,
            extra_workspaces: Vec::new(),
            state: framer_core::account::AccountState::Ready,
            credit: None,
            consecutive_failures: 0,
            cooldown_step: 0,
            cooling_until_ms: None,
        });
    // Same dedupe + naming rule as complete_login: one email, one account.
    if let Some(raw) = body.email.as_deref() {
        let email = framer_core::account::normalize_email(raw);
        let pool = s.state.list().await.map_err(ApiError::Internal)?;
        if let Some(dup) = pool
            .iter()
            .find(|a| a.id != account.id && a.email.as_deref() == Some(email.as_str()))
        {
            return Err(ApiError::Internal(format!(
                "{email} is already added as account {} — not adding it twice",
                dup.alias,
            )));
        }
        if body.alias.is_none() {
            account.alias = email.clone();
        }
        account.email = Some(email);
    }
    account.framer_user_id = session.active_user.clone();
    account.state = framer_core::account::AccountState::Ready;
    if let Some(a) = &body.alias {
        account.alias = a.clone();
    }
    if team.is_some() {
        account.current_team = team;
    }
    if let Some(pid) = &body.project_id {
        account.current_project = Some(framer_core::ids::ProjectId(pid.clone()));
    }
    if let Some(px) = &body.proxy {
        if account.proxy.as_ref() != Some(px) {
            s.serving_accounts.park_managed(s.browser.as_ref(), body.account_id).await?;
        }
        account.proxy = Some(px.clone());
    }
    s.browser.register_account_proxy(&body.account_id, account.proxy.clone()).await
        .map_err(ApiError::Internal)?;
    s.state.upsert(&account).await.map_err(ApiError::Internal)?;

    // Admission (same rule as complete_login): an account with no credited
    // workspace cannot serve a request, so refuse it rather than let rotation
    // discover that one failure at a time.
    {
        let deps = Deps {
            client: s.client.as_ref(),
            browser: s.browser.as_ref(),
            sessions: s.sessions.as_ref(),
            state: s.state.as_ref(),
        };
        let claimed = accounts::claimed_workspaces(&s, account.id).await?;
        if let Err(e) =
            framer_core::credits::admit(&deps, &mut account, &session, &claimed).await
        {
            account.state = framer_core::account::AccountState::Exhausted;
            s.state.upsert(&account).await.map_err(ApiError::Internal)?;
            return Err(ApiError::Internal(e.to_string()));
        }
        // Adopt an existing project if the account has one. Every AI call needs
        // a projectId, so an imported account without one is admitted but
        // unusable -- and was previously mistaken for dead by the dedupe sweep.
        if account.current_project.is_none() {
            if let Some(team) = account.current_team.clone() {
                match s.client.team_projects(&session, &team).await {
                    Ok(projects) => {
                        if let Some(first) = projects.into_iter().next() {
                            eprintln!(
                                "[import] {}: adopted project {}",
                                account.alias, first.0
                            );
                            account.current_project = Some(first);
                        }
                    }
                    // Listing is best-effort: a dashboard shape change must not
                    // fail an otherwise good import.
                    Err(e) => eprintln!("[import] project listing failed: {e}"),
                }
            }
        }
        // Still no project? CREATE one in the admitted workspace (a fresh
        // workspace has none, and every AI call needs a projectId).
        if account.current_project.is_none() {
            if let Some(team) = account.current_team.clone() {
                match s.client.create_project(&session, &team).await {
                    Ok(p) => {
                        eprintln!("[import] {}: created project {}", account.alias, p.0);
                        account.current_project = Some(p);
                        let _ = s.state.upsert(&account).await;
                    }
                    Err(e) => eprintln!("[import] project creation failed (non-fatal): {e}"),
                }
            }
        }
        // Multi-workspace goose: claim every other credited workspace as a
        // rotated scope (each carries its own 429 budget).
        accounts::populate_extra_scopes(&s, &session, &mut account).await;
        s.state.upsert(&account).await.map_err(ApiError::Internal)?;
    }

    // Release account mutation ownership before an independent warmup acquires it.
    drop(management);
    // Excluded records retain their saved session and registered proxy without
    // launching a browser. Later activation uses the same admission checks.
    if s.serving_accounts.allows(&body.account_id) {
        let browser = s.browser.clone();
        let state = s.clone();
        let id = body.account_id;
        tokio::spawn(async move {
            let Ok(_lease) = lease_account(&state, id).await else { return; };
            if current_account(&state, id).await.is_err() { return; }
            let t0 = std::time::Instant::now();
            let r = browser.castle_token(&id).await;
            framer_core::observability::Event::new("account.prewarm")
                .account(&id)
                .duration_ms(framer_core::observability::elapsed_ms(t0))
                .outcome(if r.is_ok() { "ok" } else { "error" })
                .emit();
        });
    }
    Ok(Json(serde_json::json!({
        "status": "imported",
        "serving_allowed": s.serving_accounts.allows(&body.account_id),
        "account_id": account.id.0,
        "framer_user_id": account.framer_user_id.0,
        "team": account.current_team.map(|t| t.0),
        "project": account.current_project.map(|p| p.0),
    })))
}

#[derive(Debug)]
enum ApiError {
    Internal(String),
    InvalidRequest(String),
    PoolBusy(String),
    ServingCapacity(String),
    Cooling { retry_after_secs: u64 },
    AccountCooling { retry_after_secs: u64 },
}

struct ShapedApiError(StatusCode, serde_json::Value);

impl axum::response::IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let account_cooling = matches!(&self, Self::AccountCooling { .. });
        match self {
            Self::InvalidRequest(message) => (StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error":{"code":"invalid_request","message":framer_core::convert::client_message(&message)}}))).into_response(),
            Self::PoolBusy(message) => (StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::RETRY_AFTER, "1")],
                Json(serde_json::json!({"error":{"code":"framerize_pool_busy",
                    "message":framer_core::convert::client_message(&message),"retry_after_seconds":1}}))).into_response(),
            Self::Internal(message) if framer_core::convert::is_spend_terminal(&message) => (
                StatusCode::PAYMENT_REQUIRED,
                Json(serde_json::json!({"error":{"code":"insufficient_credits",
                    "message": framer_core::convert::client_message(&message)}})),
            ).into_response(),
            Self::Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, framer_core::convert::client_message(&message)).into_response(),
            Self::ServingCapacity(message) if framer_core::convert::is_spend_terminal(&message) => {
                // Spend-terminal serving failure (dry pool / quarantined scope): 402, not
                // 503. T3 retries 503s (attempts 1..4+ measured); a dry pool fails every
                // resend identically, and a retry herd would hammer fresh funds on refill.
                (
                    StatusCode::PAYMENT_REQUIRED,
                    Json(serde_json::json!({"error":{"code":"insufficient_credits",
                        "message": framer_core::convert::client_message(&message)}})),
                ).into_response()
            }
            Self::ServingCapacity(message) => (StatusCode::SERVICE_UNAVAILABLE, framer_core::convert::client_message(&message)).into_response(),
            Self::Cooling { retry_after_secs } | Self::AccountCooling { retry_after_secs } => {
                // Rechecks can see recovered capacity or an in-flight success.
                // Their interval never shortens the underlying cooldown.
                let recheck_after_secs = retry_after_secs.clamp(1, 30);
                let (code, reason) = if account_cooling {
                    ("framerize_account_cooling", "Framerize has no ready account for this request.")
                } else {
                    ("framerize_cooling", "Framerize is temporarily paused after upstream security refusals.")
                };
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(axum::http::header::RETRY_AFTER, recheck_after_secs.to_string())],
                    Json(serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "overloaded_error",
                            "code": code,
                            "message": format!("{reason} Retry in {recheck_after_secs} seconds."),
                            "retry_after_seconds": recheck_after_secs,
                            "cooldown_remaining_seconds": retry_after_secs
                        }
                    })),
                ).into_response()
            }
        }
    }
}

impl axum::response::IntoResponse for ShapedApiError {
    fn into_response(self) -> axum::response::Response {
        (
            self.0,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&self.1).unwrap_or_else(|_| "{}".into()),
        )
            .into_response()
    }
}
