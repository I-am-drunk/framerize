//! Harness switching: point coding tools at the gateway, or back at their own
//! subscriptions. Used by `framerize setup`, `framerize uninstall`,
//! `framerize status` and the `framerize harnesses` screen.
//!
//! Each harness has exactly two modes. Switching adds or removes only this
//! program's own settings, so a config edited while on Framerize keeps that edit
//! after `uninstall`. The first time a file is touched a copy is kept under
//! `~/.framerize/setup-backup/`. When nothing else has changed since, going
//! back restores that copy byte for byte.
//!
//! The tools' home is `FRAMERIZE_TOOLS_HOME`, else the user folder under
//! `/mnt/c/Users` that holds a tool's config (this CLI runs in WSL, the tools
//! usually run on Windows), else `$HOME`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Framerize,
    Subscription,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Framerize => "Framerize",
            Mode::Subscription => "Subscription",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harness {
    pub id: &'static str,
    pub name: &'static str,
    pub mode: Mode,
    /// Why it cannot be switched, when it cannot.
    pub unavailable: Option<String>,
}

pub fn name_of(id: &str) -> &'static str {
    match id {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        _ => "Unknown",
    }
}

const MARKER: &str = "framerize";
const CLAUDE_URL_KEY: &str = "ANTHROPIC_BASE_URL";
const CLAUDE_TOKEN_KEY: &str = "ANTHROPIC_AUTH_TOKEN";
const CODEX_TABLE: &str = "[model_providers.framerize]";

// ------------------------------------------------------------------ locations

fn tools_home() -> Result<PathBuf, String> {
    if let Some(h) = std::env::var("FRAMERIZE_TOOLS_HOME").ok().filter(|h| !h.trim().is_empty()) {
        return Ok(PathBuf::from(h.trim()));
    }
    if let Ok(entries) = fs::read_dir("/mnt/c/Users") {
        let mut users: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
                p.is_dir() && !n.starts_with('.') && !matches!(n.as_str(), "public" | "default" | "all users")
            })
            .collect();
        users.sort();
        // Sandbox and system folders can sit there too. When more than one is
        // left, the one holding a tool's own config folder wins.
        if users.len() > 1 {
            let with_tools: Vec<PathBuf> = users.iter()
                .filter(|p| p.join(".claude").exists() || p.join(".codex").exists())
                .cloned()
                .collect();
            if with_tools.len() == 1 {
                return Ok(with_tools[0].clone());
            }
        }
        if users.len() == 1 {
            return Ok(users[0].clone());
        }
    }
    std::env::var("HOME").map(PathBuf::from).map_err(|_| "cannot find the tools' home folder; set FRAMERIZE_TOOLS_HOME".into())
}

fn claude_settings(home: &Path) -> PathBuf {
    home.join(".claude").join("settings.json")
}

fn codex_config(home: &Path) -> PathBuf {
    home.join(".codex").join("config.toml")
}

fn backup(home: &Path, name: &str) -> PathBuf {
    home.join(".framerize").join("setup-backup").join(name)
}

fn read(file: &Path) -> String {
    fs::read_to_string(file).unwrap_or_default()
}

fn write(file: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::write(file, text).map_err(|e| format!("{}: {e}", file.display()))
}

/// Keep the first text this program ever saw for a file. Never overwritten.
fn keep_original(home: &Path, name: &str, text: &str) -> Result<(), String> {
    let copy = backup(home, name);
    if copy.exists() || text.is_empty() {
        return Ok(());
    }
    write(&copy, text)
}

/// Write `next` unless the file already holds it. Backs up the current text first.
fn swap(home: &Path, file: &Path, name: &str, current: &str, next: String) -> Result<(), String> {
    if next == current {
        return Ok(());
    }
    keep_original(home, name, current)?;
    write(file, &next)
}

// ------------------------------------------------------------------ Claude Code
//
// Framerize mode sets two keys in the `env` object of settings.json. The login
// itself is never touched.

fn parse_json(text: &str, label: &str) -> Result<serde_json::Value, String> {
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(text).map_err(|e| format!("{label} is not valid JSON: {e}"))
}

/// Is this `env` key one this program set?
fn ours(env: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    let value = env.get(key).and_then(|v| v.as_str());
    match key {
        CLAUDE_TOKEN_KEY => value == Some(MARKER),
        CLAUDE_URL_KEY => value.is_some_and(|u| {
            u.trim_end_matches('/').ends_with("/anthropic") && (u.contains("127.0.0.1") || u.contains("localhost"))
        }),
        _ => false,
    }
}

/// The settings text with Framerize on, from any starting text.
fn claude_on(text: &str, url: &str) -> Result<String, String> {
    let mut settings = parse_json(text, "settings.json")?;
    if !settings.is_object() {
        return Err("settings.json is not an object".into());
    }
    let env = settings["env"].as_object().cloned().unwrap_or_default();
    settings["env"] = serde_json::Value::Object(env.into_iter()
        .chain([(CLAUDE_URL_KEY.to_string(), serde_json::json!(format!("{url}/anthropic"))),
                (CLAUDE_TOKEN_KEY.to_string(), serde_json::json!(MARKER))])
        .collect());
    Ok(format!("{}\n", serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?))
}

/// The gateway URL the current settings point at, when it is one of ours.
fn claude_url(settings: &serde_json::Value) -> Option<String> {
    let env = settings["env"].as_object()?;
    if !ours(env, CLAUDE_URL_KEY) {
        return None;
    }
    env[CLAUDE_URL_KEY].as_str().map(|u| u.trim_end_matches('/').trim_end_matches("/anthropic").to_string())
}

/// The settings text with Framerize off. `before` is the first text this
/// program ever saw for the file: a value it replaced is taken from there.
fn claude_off(text: &str, before: Option<&str>) -> Result<String, String> {
    let mut settings = parse_json(text, "settings.json")?;
    let previous = before.and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok());
    if let Some(env) = settings["env"].as_object_mut() {
        for key in [CLAUDE_URL_KEY, CLAUDE_TOKEN_KEY] {
            if !ours(env, key) {
                continue;
            }
            let replaced = previous.as_ref().map(|p| &p["env"][key]).filter(|v| !v.is_null()).cloned();
            match replaced {
                Some(value) => env.insert(key.to_string(), value),
                None => env.remove(key),
            };
        }
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?))
}

fn claude_is_ours(text: &str) -> bool {
    parse_json(text, "settings.json").ok()
        .and_then(|s| s["env"].as_object().map(|env| ours(env, CLAUDE_TOKEN_KEY) || ours(env, CLAUDE_URL_KEY)))
        .unwrap_or(false)
}

fn claude_set(home: &Path, mode: Mode, url: &str) -> Result<(), String> {
    let file = claude_settings(home);
    let text = read(&file);
    let name = "claude-settings.json";
    match mode {
        Mode::Framerize => swap(home, &file, name, &text, claude_on(&text, url)?),
        Mode::Subscription => {
            if !claude_is_ours(&text) {
                return Ok(());
            }
            let before = read(&backup(home, name));
            let url = claude_url(&parse_json(&text, "settings.json")?).unwrap_or_default();
            // This program created the file: going back removes it again.
            if before.is_empty() && claude_on("", &url).is_ok_and(|on| on == text) {
                fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
                return Ok(());
            }
            // Nothing else changed since setup: the original comes back exactly as it was.
            let untouched = claude_on(&before, &url).is_ok_and(|on| on == text);
            let next = if untouched { before } else { claude_off(&text, (!before.is_empty()).then_some(before.as_str()))? };
            write(&file, &next)
        }
    }
}

// ------------------------------------------------------------------ Codex
//
// Framerize mode sets the top-level `model_provider` and adds the provider
// table. Going back removes both and restores a provider the config had before.

fn codex_table(url: &str) -> String {
    format!(
        "{CODEX_TABLE}\nname = \"Framerize\"\nbase_url = \"{url}/openai/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\n\n"
    )
}

/// Lines that set the top-level provider. Top-level keys come before any table.
fn codex_providers(text: &str) -> Vec<&str> {
    text.lines().take_while(|l| !l.trim_start().starts_with('['))
        .filter(|l| l.starts_with("model_provider") && l.contains('=')).collect()
}

fn codex_value(line: &str) -> Option<&str> {
    line.trim().strip_prefix("model_provider")?.trim().strip_prefix('=')?.trim().split('#').next()?.trim().trim_matches('"').into()
}

/// The text without this program's provider line and table.
fn codex_off(text: &str, before: Option<&str>) -> String {
    let previous = before.and_then(|b| codex_providers(b).first().and_then(|l| codex_value(l)).filter(|v| *v != MARKER));
    let mut out: Vec<&str> = Vec::new();
    let mut in_ours = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_ours = t == CODEX_TABLE;
        }
        if in_ours {
            continue;
        }
        let top = !out.iter().any(|l| l.trim_start().starts_with('['));
        if top && t.starts_with("model_provider") {
            continue;
        }
        out.push(line);
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() && text.ends_with('\n') {
        joined.push('\n');
    }
    match previous {
        Some(provider) if codex_providers(&joined).is_empty() => format!("model_provider = \"{provider}\"\n{joined}"),
        _ => joined,
    }
}

/// The text with Framerize on, from any starting text. The provider table goes
/// right after the top-level keys and before the first other table, so whatever
/// Codex appends to the end of the file later lands outside it.
fn codex_on(text: &str, url: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("config.toml is empty; open Codex once so it creates it".into());
    }
    let stripped = codex_off(text, None);
    let lines: Vec<&str> = stripped.lines().collect();
    let first_table = lines.iter().position(|l| l.trim_start().starts_with('[')).unwrap_or(lines.len());
    let top: String = lines[..first_table].join("\n").trim_end_matches('\n').to_string();
    let rest: String = lines[first_table..].join("\n");
    let mut out = format!("model_provider = \"{MARKER}\"\n{top}\n\n{}", codex_table(url));
    if !rest.trim().is_empty() {
        out.push_str(&rest);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// The gateway URL the current config points at, when the provider is ours.
fn codex_url(text: &str) -> Option<String> {
    if !codex_providers(text).iter().any(|l| codex_value(l) == Some(MARKER)) {
        return None;
    }
    text.lines().find_map(|l| l.trim().strip_prefix("base_url = \"")?.trim_end_matches('"').strip_suffix("/openai/v1")).map(str::to_string)
}

fn codex_set(home: &Path, mode: Mode, url: &str) -> Result<(), String> {
    let file = codex_config(home);
    let text = read(&file);
    let name = "codex-config.toml";
    match mode {
        Mode::Framerize => swap(home, &file, name, &text, codex_on(&text, url)?),
        Mode::Subscription => {
            let Some(our_url) = codex_url(&text) else { return Ok(()) };
            let before = read(&backup(home, name));
            // Nothing else changed since setup: the original comes back exactly as it was.
            let next = if codex_on(&before, &our_url).is_ok_and(|on| on == text) { before } else { codex_off(&text, (!before.is_empty()).then_some(before.as_str())) };
            write(&file, &next)
        }
    }
}

// ------------------------------------------------------------------ the set

/// Every harness and its current mode, as read from the tools' own files.
pub fn snapshot() -> Vec<Harness> {
    let home = tools_home();
    let claude_file = home.as_ref().map(|h| claude_settings(h));
    let codex_file = home.as_ref().map(|h| codex_config(h));
    vec![
        Harness {
            id: "claude",
            name: name_of("claude"),
            mode: if claude_file.as_ref().is_ok_and(|f| claude_is_ours(&read(f))) { Mode::Framerize } else { Mode::Subscription },
            unavailable: match (&home, claude_file.as_ref()) {
                (Err(e), _) => Some(e.clone()),
                (_, Ok(f)) if !f.exists() => Some("not installed (no ~/.claude/settings.json)".into()),
                _ => None,
            },
        },
        Harness {
            id: "codex",
            name: name_of("codex"),
            mode: if codex_file.as_ref().is_ok_and(|f| codex_url(&read(f)).is_some()) { Mode::Framerize } else { Mode::Subscription },
            unavailable: match (&home, codex_file.as_ref()) {
                (Err(e), _) => Some(e.clone()),
                (_, Ok(f)) if !f.exists() => Some("not installed (no ~/.codex/config.toml)".into()),
                _ => None,
            },
        },
        Harness {
            id: "antigravity",
            name: name_of("antigravity"),
            mode: Mode::Subscription,
            unavailable: Some("the Antigravity CLI only takes a Gemini-format endpoint, which the gateway does not serve yet".into()),
        },
    ]
}

/// Switch one harness. Returns a short line saying what happened.
pub fn set(harness: &Harness, mode: Mode, url: &str) -> Result<String, String> {
    if let Some(reason) = &harness.unavailable {
        return Err(reason.clone());
    }
    let home = tools_home()?;
    match harness.id {
        "claude" => claude_set(&home, mode, url)?,
        "codex" => codex_set(&home, mode, url)?,
        other => return Err(format!("{other} cannot be switched yet")),
    }
    Ok(format!("{} → {}", harness.name, mode.label()))
}

/// Switch every harness that can be switched.
pub fn set_all(mode: Mode, url: &str) -> Vec<Result<String, String>> {
    snapshot().into_iter().filter(|h| h.unavailable.is_none() && h.mode != mode).map(|h| set(&h, mode, url)).collect()
}

/// One line per harness, for `framerize status` and for agents.
pub fn status(url: &str, gateway_up: Option<bool>) -> String {
    let mut out = String::new();
    out.push_str(&match gateway_up {
        Some(true) => format!("gateway running at {url}"),
        Some(false) => format!("GATEWAY NOT RUNNING at {url}: Framerize mode fails until it is started"),
        None => format!("gateway {url}"),
    });
    out.push('\n');
    for h in snapshot() {
        match &h.unavailable {
            Some(reason) => out.push_str(&format!("{}: unavailable ({reason})\n", h.name)),
            None => out.push_str(&format!("{}: {}\n", h.name, h.mode.label())),
        }
    }
    out
}

/// Is the gateway answering? Never waits more than a moment.
pub async fn gateway_up(url: &str) -> bool {
    let url = url.trim_end_matches('/').to_string();
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_millis(1500)).build() else { return false };
    matches!(client.get(format!("{url}/anthropic/api/hello")).send().await, Ok(r) if r.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("framerize-harness-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const URL: &str = "http://127.0.0.1:8787";

    #[test]
    fn claude_round_trip_is_byte_identical_when_nothing_else_changed() {
        let home = temp_home("claude-bytes");
        let file = claude_settings(&home);
        // A formatting no pretty-printer would produce on its own.
        let original = "{\n    \"model\":  \"opus\",\n    \"theme\":  \"auto\"\n}\n";
        write(&file, original).unwrap();

        claude_set(&home, Mode::Framerize, URL).unwrap();
        let on = read(&file);
        assert!(claude_is_ours(&on));
        assert!(on.contains("\"ANTHROPIC_BASE_URL\": \"http://127.0.0.1:8787/anthropic\""));
        assert!(on.contains("\"model\": \"opus\""));

        claude_set(&home, Mode::Subscription, "").unwrap();
        assert_eq!(read(&file), original, "the original comes back exactly");
        assert!(!claude_is_ours(&read(&file)));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_keeps_an_edit_made_while_on_framerize() {
        let home = temp_home("claude-edit");
        let file = claude_settings(&home);
        write(&file, "{\n  \"model\": \"opus\"\n}\n").unwrap();
        claude_set(&home, Mode::Framerize, URL).unwrap();
        let mut edited = parse_json(&read(&file), "x").unwrap();
        edited["model"] = serde_json::json!("sonnet");
        write(&file, &format!("{}\n", serde_json::to_string_pretty(&edited).unwrap())).unwrap();
        claude_set(&home, Mode::Subscription, "").unwrap();
        let off = parse_json(&read(&file), "x").unwrap();
        assert_eq!(off["model"], "sonnet");
        assert!(off["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(off["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_puts_back_values_it_replaced() {
        let home = temp_home("claude-foreign");
        let file = claude_settings(&home);
        let original = r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.example.com","ANTHROPIC_AUTH_TOKEN":"mine"}}"#;
        write(&file, original).unwrap();
        claude_set(&home, Mode::Framerize, URL).unwrap();
        assert!(read(&file).contains("127.0.0.1"));
        claude_set(&home, Mode::Subscription, "").unwrap();
        assert_eq!(read(&file), original);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_uninstall_before_setup_changes_nothing() {
        let home = temp_home("claude-untouched");
        let file = claude_settings(&home);
        let original = "{\n  \"env\": {\n    \"A\": \"1\"\n  }\n}\n";
        write(&file, original).unwrap();
        claude_set(&home, Mode::Subscription, "").unwrap();
        assert_eq!(read(&file), original);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_round_trip_keeps_later_edits_and_restores_the_previous_provider() {
        let home = temp_home("codex");
        let file = codex_config(&home);
        let original = "model = \"gpt-6-luna\"\nmodel_provider = \"openai\"\n\n[mcp_servers.node_repl]\ncommand = \"node\"\n";
        write(&file, original).unwrap();

        codex_set(&home, Mode::Framerize, URL).unwrap();
        let on = read(&file);
        assert!(on.starts_with("model_provider = \"framerize\"\n"));
        assert!(on.contains("base_url = \"http://127.0.0.1:8787/openai/v1\""));
        assert_eq!(codex_providers(&on), vec!["model_provider = \"framerize\""], "replaced, not duplicated");
        assert!(on.contains("[mcp_servers.node_repl]\ncommand = \"node\""));

        // Setting it again changes nothing.
        codex_set(&home, Mode::Framerize, URL).unwrap();
        assert_eq!(read(&file), on);

        // An edit made while on Framerize survives going back, and the old provider returns.
        write(&file, &format!("{on}[tui]\ntheme = \"dark\"\n")).unwrap();
        codex_set(&home, Mode::Subscription, "").unwrap();
        let off = read(&file);
        assert!(off.starts_with("model_provider = \"openai\"\n"), "{off}");
        assert!(!off.contains("framerize"), "{off}");
        assert!(off.contains("[tui]\ntheme = \"dark\""), "{off}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_round_trip_is_byte_identical_when_nothing_else_changed() {
        let home = temp_home("codex-exact");
        let file = codex_config(&home);
        let original = "model = \"gpt-6-luna\"\nmodel_provider = \"openai\"\n\n[mcp_servers.node_repl]\ncommand = \"node\"\n";
        write(&file, original).unwrap();
        codex_set(&home, Mode::Framerize, URL).unwrap();
        assert_ne!(read(&file), original);
        codex_set(&home, Mode::Subscription, "").unwrap();
        assert_eq!(read(&file), original);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_setup_creates_the_file_and_uninstall_removes_it_again() {
        let home = temp_home("claude-new");
        let file = claude_settings(&home);
        assert!(!file.exists());
        claude_set(&home, Mode::Framerize, URL).unwrap();
        assert!(file.exists());
        claude_set(&home, Mode::Subscription, "").unwrap();
        assert!(!file.exists());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_uninstall_before_setup_changes_nothing() {
        let home = temp_home("codex-untouched");
        let file = codex_config(&home);
        let original = "model = \"gpt-6-luna\"\nmodel_provider = \"openai\"\n";
        write(&file, original).unwrap();
        codex_set(&home, Mode::Subscription, "").unwrap();
        assert_eq!(read(&file), original);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_without_a_previous_provider_gets_no_line_back() {
        let home = temp_home("codex-bare");
        let file = codex_config(&home);
        write(&file, "model = \"gpt-6-luna\"\n\n[projects.'x']\ntrust_level = \"trusted\"\n").unwrap();
        codex_set(&home, Mode::Framerize, URL).unwrap();
        let mut edited = read(&file);
        edited.push_str("# a later comment\n");
        write(&file, &edited).unwrap();
        codex_set(&home, Mode::Subscription, "").unwrap();
        let off = read(&file);
        assert!(codex_providers(&off).is_empty(), "{off}");
        assert!(!off.contains("framerize"), "{off}");
        assert!(off.contains("[projects.'x']\ntrust_level = \"trusted\""), "{off}");
        assert!(off.contains("# a later comment"));
        let _ = fs::remove_dir_all(&home);
    }
}
