//! `for-you setup`: guided wizard and one-command setup for the decision model
//! (local 0.8B CPU via `omarchy-local-ai` or cloud Gemini Decision 2), optional
//! app CLIs, local Reminders, and Ghost config import.
use super::common::{read_argument_file, typed_line};
use super::output::{Rendered, table};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::config;
use crate::decision_client::GOOGLE_MODEL_SPEC;
use crate::env::{Env, which};
use crate::setup::{
    self, APPS, AppSpec, AppStatus, DECISION_MODEL_ALIAS, DECISION_MODEL_REPO, DECISION_MODEL_SIZE, DecisionProbe, GOOGLE_AI_STUDIO_KEY_URL,
    GWSCLI_OAUTH_URL, InstallPlan, OMARCHY_MODELS_USE_CMD, build_install_plan, default_events_for, default_sources_for, ensure_for_youd_running,
    find_latest_google_oauth_client, is_macos_host, missing_omarchy_local_ai_error, open_url_in_browser, parse_app_selection, probe_apps,
    probe_decision, probe_integrations, probe_local_files, probe_omarchy_decision, remove_local_decision, save_gemini_api_key,
    setup_omarchy_decision, update_decision_model, wrap_terminal_command,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const ON_MAC: bool = cfg!(target_os = "macos");
#[cfg(target_os = "macos")]
const START_DAEMON_CMD: &str = "launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist";
#[cfg(not(target_os = "macos"))]
const START_DAEMON_CMD: &str = "systemctl --user enable --now for-youd.service";

const SETUP_REFRESH_TIMEOUT: Duration = Duration::from_secs(120);
const SETUP_SMOKE_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_RELOAD_WAIT: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_millis(2_500) };

#[derive(Clone, Debug, PartialEq, Eq)]
enum DecisionChoice {
    Local,
    Google(String),
    None,
    Update,
    Remove,
}

impl DecisionChoice {
    fn parse_flag(raw: &str) -> Result<Self, CliError> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "local" => Ok(Self::Local),
            "google" => Ok(Self::Google(GOOGLE_MODEL_SPEC.to_string())),
            "none" => Ok(Self::None),
            "update" => Ok(Self::Update),
            "remove" => Ok(Self::Remove),
            other if crate::decision_client::parse_google_decision_model(other).is_some() => Ok(Self::Google(other.to_string())),
            other => Err(CliError::usage(format!(
                "Unknown --decision \"{other}\". Allowed: local, google, google/gemini-decision-*, none, update, remove. Try: for-you setup --help"
            ))),
        }
    }

    fn parse_menu(raw: &str) -> Result<Self, CliError> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "1" | "local" => Ok(Self::Local),
            "2" | "google" => Ok(Self::Google(GOOGLE_MODEL_SPEC.to_string())),
            "3" | "none" => Ok(Self::None),
            other if crate::decision_client::parse_google_decision_model(other).is_some() => Ok(Self::Google(other.to_string())),
            other => Err(CliError::usage(format!("Unknown choice \"{other}\": enter 1, 2, or 3."))),
        }
    }
}

fn ensure_local_target(_ctx: &Context) -> Result<(), CliError> {
    Ok(())
}

fn try_daemon_get(ctx: &mut Context, path: &str) -> Option<Value> {
    ctx.client().ok()?.request("GET", path, None, Some(Duration::from_secs(5))).ok()
}

fn try_daemon_post(ctx: &mut Context, path: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
    let client = ctx.client().map_err(|e| e.message)?;
    client.request("POST", path, Some(body), Some(timeout)).map_err(|e| e.to_string())
}

fn try_daemon_put(ctx: &mut Context, path: &str, body: &Value) -> Result<Value, String> {
    let client = ctx.client().map_err(|e| e.message)?;
    client.request("PUT", path, Some(body), Some(Duration::from_secs(10))).map_err(|e| e.to_string())
}

/// Run a tiny 1-item classification through `for-youd` to prove the active decision model works end-to-end.
fn verify_decision_smoke(ctx: &mut Context) -> Result<(String, String), String> {
    let payload = json!({
        "state": {
            "today": "2026-12-13",
            "source": "mail",
            "from": "Newsletter <news@example.com>",
            "title": "Weekly digest",
            "snippet": "Top stories from this week"
        },
        "questions": {
            "needs_attention": {
                "type": "bool",
                "instructions": "Does this item need the owner's attention right now?",
                "criteria": {
                    "true": "Direct personal message, urgent alert, or task due soon",
                    "false": "Newsletter, promo, or routine digest"
                }
            }
        }
    });
    let reply = try_daemon_post(ctx, "/api/decide", &payload, SETUP_SMOKE_TIMEOUT)?;
    let model = reply["model"].as_str().unwrap_or("decision model").to_string();
    let where_str = reply["where"].as_str().unwrap_or("local").to_string();
    Ok((model, where_str))
}

fn plural(n: usize, singular: &str, plural_word: &str) -> String {
    if n == 1 { format!("1 {singular}") } else { format!("{n} {plural_word}") }
}

fn format_app_state(a: &AppStatus) -> String {
    if a.authenticated {
        format!("ready ({})", a.detail)
    } else if a.installed {
        if matches!(a.detail.as_str(), "not signed in" | "not linked" | "not configured") {
            "needs sign-in".to_string()
        } else {
            format!("needs sign-in ({})", a.detail)
        }
    } else {
        "not installed".to_string()
    }
}

fn is_interactive(ctx: &Context) -> bool {
    ctx.runtime.stdin.is_tty && ctx.runtime.stdout_is_tty && !ctx.parsed.boolean("json") && !ctx.parsed.boolean("quiet")
}

/// Read a line from stdin without terminal echo when possible (for pasting API keys interactively).
fn read_secret_line(ctx: &mut Context) -> String {
    let disable_echo = ctx.runtime.stdin.is_tty
        && which("stty", ctx.runtime.env)
            .and_then(|stty| {
                Command::new(stty)
                    .arg("-echo")
                    .env_clear()
                    .envs(ctx.runtime.env.iter())
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok()
            })
            .is_some_and(|s| s.success());
    let line = typed_line(&mut ctx.runtime.stdin.reader);
    if disable_echo {
        if let Some(stty) = which("stty", ctx.runtime.env) {
            let _ = Command::new(stty)
                .arg("echo")
                .env_clear()
                .envs(ctx.runtime.env.iter())
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        ctx.out("\n");
    }
    line
}

fn build_status_report(ctx: &mut Context, decision: &DecisionProbe, apps: &[AppStatus]) -> Value {
    let about = try_daemon_get(ctx, "/api/config");
    let daemon_reachable = about.is_some();
    let for_you = if daemon_reachable { try_daemon_get(ctx, "/api/for-you") } else { None };
    let cfg_path = config::config_path(ctx.runtime.env, ctx.runtime.home);
    let configured_events: Vec<String> = config::read_events(&cfg_path).unwrap_or_default().into_keys().collect();
    let configured_sources: Vec<String> = config::read_sources(&cfg_path).unwrap_or_default().into_keys().collect();
    let ghost_import_keys = config::ghost_config_importable_keys(ctx.runtime.env, ctx.runtime.home);
    let local_files = probe_local_files(ctx.runtime.env, ctx.runtime.home);
    let integrations = probe_integrations(ctx.runtime.env, ctx.runtime.home);

    let active_decision = about.as_ref().and_then(|a| a.get("decisionModel")).cloned().unwrap_or(Value::Bool(false));
    let has_active_decision = active_decision.is_object();
    let ready_unconfigured: Vec<&str> = apps.iter().filter(|a| a.authenticated && !a.configured).map(|a| a.spec.id).collect();
    let installed_unauthed: Vec<&str> = apps.iter().filter(|a| a.installed && !a.authenticated).map(|a| a.spec.id).collect();

    let mut next_steps: Vec<String> = Vec::new();
    if !daemon_reachable {
        next_steps.push(format!("Start for-youd: {START_DAEMON_CMD}"));
    }
    if !ghost_import_keys.is_empty() {
        next_steps.push("Import existing Ghost watchers/sources: for-you setup --import-ghost".to_string());
    }
    if !has_active_decision {
        if decision.omarchy_local_ai_installed || decision.local_reachable {
            next_steps.push(
                "Choose a decision model: `for-you setup --decision local --yes` (private 774 MiB CPU via omarchy-local-ai) OR `for-you setup --decision google --yes` (cloud Gemini Decision 2, zero download)"
                    .to_string(),
            );
        } else {
            next_steps.push(format!(
                "Configure cloud Gemini Decision 2: `for-you setup --decision google --yes` (zero download, works without omarchy-local-ai), or install omarchy-local-ai (`{OMARCHY_MODELS_USE_CMD}`) / set `LLAMA_DECISION_BASE_URL` for local CPU triage"
            ));
        }
    }
    if !ready_unconfigured.is_empty() {
        next_steps.push(format!("Wire ready apps into For you: for-you setup --apps {} --yes", ready_unconfigured.join(",")));
    }
    if !installed_unauthed.is_empty() {
        next_steps.push(format!("Sign in to installed apps: {}", installed_unauthed.join(", ")));
    }
    if integrations["agentSkill"]["installed"] != Value::Bool(true) {
        next_steps.push("Install agent skill for agy / Claude Code / Codex / Ghost: for-you skill install".to_string());
    }

    let local_available = decision.omarchy_local_ai_installed || decision.local_reachable;
    let decision_options = json!([
        {
            "id": "local",
            "model": DECISION_MODEL_ALIAS,
            "where": "local",
            "managedBy": "omarchy-local-ai",
            "available": local_available,
            "downloadSize": DECISION_MODEL_SIZE,
            "privacy": "Runs privately on your CPU via omarchy-local-ai (`omarchy models use ghost-decision-0.8b`) or any llama-server (`LLAMA_DECISION_BASE_URL`); nothing leaves your machine and works offline.",
            "ready": decision.local_reachable,
            "omarchyCommand": OMARCHY_MODELS_USE_CMD,
            "command": if local_available {
                "for-you setup --decision local --yes"
            } else {
                "Install omarchy-local-ai and run `omarchy models use ghost-decision-0.8b`, or use `--decision google`"
            },
        },
        {
            "id": "google",
            "model": GOOGLE_MODEL_SPEC,
            "where": "cloud",
            "recommended": !local_available,
            "downloadSize": "0 B",
            "privacy": "Sends item previews to Google's Decisions API (~$0.10/1M input tokens, free tier in AI Studio). Works anywhere with zero local model runtime required.",
            "keyPresent": decision.google_key_present,
            "keyUrl": GOOGLE_AI_STUDIO_KEY_URL,
            "keyPath": setup::gemini_key_path(ctx.runtime.env, ctx.runtime.home).display().to_string(),
            "ready": decision.google_key_present,
            "command": "for-you setup --decision google --yes",
        },
        {
            "id": "none",
            "where": "none",
            "privacy": "Skip for now; For you still surfaces items unfiltered.",
            "command": "for-you setup --decision none --yes",
        }
    ]);

    let detected_agents: Vec<&str> =
        ["agy", "claude", "codex", "ghost"].into_iter().filter(|bin| crate::env::which(bin, ctx.runtime.env).is_some()).collect();
    let cfg_path = config::config_path(ctx.runtime.env, ctx.runtime.home);
    let loaded_agent = config::load_config(&config::Overrides::default(), ctx.runtime.env, ctx.runtime.home).ok().and_then(|c| c.agent_command);
    let loaded_auto_review = config::read_for_you_config(&cfg_path).ok().and_then(|fy| fy.auto_review_command);

    let macos = is_macos_host(ctx.runtime.env);
    json!({
        "daemon": {
            "reachable": daemon_reachable,
            "serviceActive": setup::systemd_unit_active("for-youd.service", ctx.runtime.env),
        },
        "agents": {
            "detected": detected_agents,
            "agentCommand": loaded_agent,
            "autoReviewCommand": loaded_auto_review,
        },
        "ghostImportAvailable": {
            "available": !ghost_import_keys.is_empty(),
            "keys": ghost_import_keys,
            "command": "for-you setup --import-ghost",
        },
        "decision": {
            "active": active_decision,
            "probe": decision.to_json(),
            "options": decision_options,
        },
        "apps": apps.iter().map(|a| a.to_json(ctx.runtime.env, macos)).collect::<Vec<_>>(),
        "localFiles": local_files,
        "integrations": integrations,
        "forYou": {
            "configuredEvents": configured_events,
            "configuredSources": configured_sources,
            "remindersEnabled": local_files["reminders"]["enabled"],
            "filtered": for_you.as_ref().and_then(|f| f["filtered"].as_bool()).unwrap_or(false),
            "itemCount": for_you.as_ref().and_then(|f| f["items"].as_array()).map_or(0, Vec::len),
            "filteredCount": for_you.as_ref().and_then(|f| f["filteredCount"].as_u64()).unwrap_or(0),
        },
        "agentGuide": [
            "Every app is optional. Ask the user which apps they actually use (mail/calendar, chats, GitHub, local Markdown Reminders) and whether they prefer the local private 0.8B CPU model (via omarchy-local-ai) or cloud Gemini Decision 2 (zero download, works without omarchy-local-ai).",
            "Preview the exact batched install & auth plan first: `for-you setup --apps <csv|ready|none> --decision <local|google|none> --plan --json`.",
            "Execute non-interactive steps with `for-you setup --apps <csv|ready|none> --decision <local|google|none> --yes --json` (pass `--no-reminders` if they do not use ~/Documents/Reminders/*.md).",
            "For any returned `pendingInstallCommand` needing sudo or `needsAuth` sign-ins (or Google API key entry), launch `terminalCommand` in a terminal window so the user enters credentials directly; never ask for passwords, QR codes, or API keys in chat. Re-run `for-you setup --apps <csv> --yes --json` afterward to wire newly signed-in apps."
        ],
        "recommendedNextSteps": next_steps,
    })
}

fn format_status_human(body: &Value, apps: &[AppStatus], show_non_tty_hint: bool) -> String {
    let mut lines = Vec::new();
    let daemon_ok = body["daemon"]["reachable"] == Value::Bool(true);
    lines.push(format!("Daemon          {}", if daemon_ok { "running".to_string() } else { format!("not reachable ({START_DAEMON_CMD})") }));
    let dm = &body["decision"]["active"];
    let dm_line = if let Some(obj) = dm.as_object() {
        let name = obj.get("name").and_then(Value::as_str).or_else(|| obj.get("chosen").and_then(Value::as_str)).unwrap_or("active");
        let where_str = obj.get("where").and_then(Value::as_str).unwrap_or("local");
        format!("{name} ({where_str})")
    } else if body["decision"]["probe"]["omarchyModelInstalled"] == Value::Bool(true) {
        "installed in omarchy-local-ai, currently stopped (`for-you setup --decision local --yes`)".to_string()
    } else if body["decision"]["probe"]["omarchyLocalAiInstalled"] == Value::Bool(true) {
        "not configured (local 0.8B via omarchy-local-ai or cloud Gemini Decision 2)".to_string()
    } else {
        "not configured (cloud Gemini Decision 2 recommended; local 0.8B requires omarchy-local-ai or LLAMA_DECISION_BASE_URL)".to_string()
    };
    lines.push(format!("Decision model  {dm_line}"));
    let ev_n = body["forYou"]["configuredEvents"].as_array().map_or(0, Vec::len);
    let src_n = body["forYou"]["configuredSources"].as_array().map_or(0, Vec::len);
    let rem_note = if body["localFiles"]["reminders"]["enabled"] == Value::Bool(true) { "+ Reminders" } else { "Reminders off" };
    let fy_items = body["forYou"]["itemCount"].as_u64().unwrap_or(0);
    let fy_filt = body["forYou"]["filteredCount"].as_u64().unwrap_or(0);
    lines.push(format!("For you         {ev_n} watchers, {src_n} polled sources ({rem_note}) · {fy_items} surfaced, {fy_filt} filtered"));
    let skill_ok = body["integrations"]["agentSkill"]["installed"] == Value::Bool(true);
    let plugin_ok = body["integrations"]["barPlugin"]["installed"] == Value::Bool(true);
    lines.push(format!(
        "Integrations    bar plugin: {} · agent skill: {}",
        if plugin_ok { "installed" } else { "not installed" },
        if skill_ok { "installed" } else { "not installed (`for-you skill install`)" }
    ));
    lines.push(String::new());

    let mut rows: Vec<Vec<String>> = apps
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let state = format_app_state(a);
            let wired = if a.configured { "connected" } else { "—" };
            vec![format!("{}", i + 1), a.spec.id.to_string(), a.spec.group.to_string(), state, wired.to_string()]
        })
        .collect();
    let rem_exists = body["localFiles"]["reminders"]["exists"] == Value::Bool(true);
    let rem_enabled = body["localFiles"]["reminders"]["enabled"] == Value::Bool(true);
    rows.push(vec![
        "—".to_string(),
        "reminders".to_string(),
        "local".to_string(),
        if rem_exists { "built-in (~/Documents/Reminders)".to_string() } else { "optional (no folder yet)".to_string() },
        if rem_enabled { "enabled".to_string() } else { "disabled".to_string() },
    ]);
    rows.push(vec![
        "—".to_string(),
        "notes".to_string(),
        "local".to_string(),
        "never auto-scanned (private)".to_string(),
        "opt-in via icloud".to_string(),
    ]);
    lines.push(table(&rows, Some(&["#", "APP", "GROUP", "STATUS", "FOR YOU"])));

    if let Some(steps) = body["recommendedNextSteps"].as_array().filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push("Next:".to_string());
        for step in steps.iter().filter_map(Value::as_str) {
            lines.push(format!("  - {step}"));
        }
    }
    if show_non_tty_hint {
        lines.push(String::new());
        lines.push(
            "Run `for-you setup` in a terminal for the interactive wizard, or pass `--decision local|google|none --apps <list|ready|none> --yes` (add `--plan --json` to preview)."
                .to_string(),
        );
    }
    format!("{}\n", lines.join("\n"))
}

fn handle_remove_decision(ctx: &mut Context) -> Result<i32, CliError> {
    let removed = remove_local_decision(ctx.runtime.env, ctx.runtime.home).map_err(CliError::failure)?;
    let _ = try_daemon_put(ctx, "/api/decision-model", &json!({ "model": "local" }));
    let body = json!({ "ok": true, "removed": removed });
    let msg = if removed {
        "Removed local decision model (`omarchy-local-ai` / legacy standalone files).\n".to_string()
    } else {
        "Local decision model was not installed.\n".to_string()
    };
    ctx.emit(&body, || Rendered::Secondary(msg));
    Ok(EXIT_SUCCESS)
}

fn handle_disconnect(ctx: &mut Context, raw: &str) -> Result<i32, CliError> {
    let selected = parse_app_selection(raw, &APPS.iter().collect::<Vec<_>>(), &[]).map_err(CliError::usage)?;
    if selected.is_empty() {
        return Err(CliError::usage("Specify one or more apps to disconnect (e.g. `for-you setup --disconnect whatsapp,hey`)."));
    }
    let event_names: Vec<&str> = selected.iter().flat_map(|a| a.event_names.iter().copied()).collect();
    let source_names: Vec<&str> = selected.iter().flat_map(|a| a.source_names.iter().copied()).collect();
    let (rem_events, rem_sources) =
        config::remove_events_and_sources(ctx.runtime.env, ctx.runtime.home, &event_names, &source_names).map_err(CliError::failure)?;
    let body = json!({
        "ok": true,
        "disconnected": selected.iter().map(|a| a.id).collect::<Vec<_>>(),
        "removedEvents": rem_events,
        "removedSources": rem_sources,
    });
    let total = rem_events.len() + rem_sources.len();
    let msg = if total == 0 {
        "None of those apps were connected in for-you config.\n".to_string()
    } else {
        format!(
            "Disconnected {} and {} from for-you config.\n",
            plural(rem_events.len(), "watcher", "watchers"),
            plural(rem_sources.len(), "source", "sources"),
        )
    };
    ctx.emit(&body, || Rendered::Secondary(msg));
    Ok(EXIT_SUCCESS)
}

fn handle_import_ghost(ctx: &mut Context) -> Result<i32, CliError> {
    let imported = config::import_from_ghost_config(ctx.runtime.env, ctx.runtime.home).map_err(CliError::failure)?;
    let body = json!({ "ok": true, "imported": imported });
    let msg = if imported.is_empty() {
        "Nothing new to import from ~/.config/ghost/config.json.\n".to_string()
    } else {
        format!("Imported {} into ~/.config/for-you/config.json: {}.\n", plural(imported.len(), "entry", "entries"), imported.join(", "))
    };
    ctx.emit(&body, || Rendered::Secondary(msg));
    Ok(EXIT_SUCCESS)
}

fn handle_update_decision(ctx: &mut Context) -> Result<i32, CliError> {
    let interactive = is_interactive(ctx);
    let (recipe, detail) = update_decision_model(ctx.runtime.env, ctx.runtime.home, interactive).map_err(CliError::failure)?;
    let _ = try_daemon_put(ctx, "/api/decision-model", &json!({ "model": "local" }));
    let body = json!({ "ok": true, "recipe": recipe, "managedBy": "omarchy-local-ai", "detail": detail });
    let msg = if detail.is_empty() { format!("Updated local decision model `{recipe}` via omarchy-local-ai.\n") } else { format!("{detail}\n") };
    ctx.emit(&body, || Rendered::Secondary(msg));
    Ok(EXIT_SUCCESS)
}

fn can_sudo_noninteractive(env: &Env) -> bool {
    which("sudo", env)
        .and_then(|sudo| {
            Command::new(sudo).args(["-n", "true"]).env_clear().envs(env.iter()).stdout(Stdio::null()).stderr(Stdio::null()).status().ok()
        })
        .is_some_and(|s| s.success())
}

fn run_shell_command_foreground(command: &str, env: &Env, interactive: bool) -> Result<(), String> {
    let bash = which("bash", env).unwrap_or_else(|| Path::new("/bin/bash").to_path_buf());
    let mut cmd = Command::new(bash);
    cmd.args(["-euo", "pipefail", "-c", command]).env_clear().envs(env.iter());
    if interactive {
        cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let status = cmd.status().map_err(|e| format!("Failed to run installer command: {e}"))?;
        if status.success() { Ok(()) } else { Err(format!("Installer command exited with status {}.", status.code().unwrap_or(1))) }
    } else {
        cmd.stdin(Stdio::null());
        let output = cmd.output().map_err(|e| format!("Failed to run installer command: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if err.is_empty() {
                format!("Installer command exited with status {}.", output.status.code().unwrap_or(1))
            } else {
                format!("Installer command failed: {err}")
            })
        }
    }
}

fn run_interactive_auth(spec: &AppSpec, env: &Env) -> Result<(), String> {
    if spec.auth_argv.is_empty() {
        return Ok(());
    }
    let bin = which(spec.auth_argv[0], env).ok_or_else(|| format!("{} is not on PATH.", spec.auth_argv[0]))?;
    let status = Command::new(bin)
        .args(&spec.auth_argv[1..])
        .env_clear()
        .envs(env.iter())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("Failed to launch {}: {e}", spec.auth_argv[0]))?;
    if !status.success() {
        return Err(format!("{} exited with status {}.", spec.auth_argv.join(" "), status.code().unwrap_or(1)));
    }
    Ok(())
}

fn enable_sync_service(unit: &str, env: &Env) -> bool {
    if ON_MAC {
        let Some(launchctl) = which("launchctl", env) else { return false };
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let plist = crate::env::home(env).join(format!("Library/LaunchAgents/com.ferdousbhai.{unit}.plist"));
        let run = |args: &[&str]| {
            Command::new(&launchctl)
                .args(args)
                .env_clear()
                .envs(env.iter())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        // One that is loaded but stopped only needs a start.
        return run(&["bootstrap", &domain, &plist.to_string_lossy()]) || run(&["kickstart", &format!("{domain}/com.ferdousbhai.{unit}")]);
    }
    let Some(systemctl) = which("systemctl", env) else { return false };
    Command::new(systemctl)
        .args(["--user", "enable", "--now", unit])
        .env_clear()
        .envs(env.iter())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn collect_config_entries(selected: &[&AppSpec]) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, Value>) {
    let mut events = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for spec in selected {
        events.extend(default_events_for(spec.id));
        sources.extend(default_sources_for(spec.id));
    }
    (events, sources)
}

fn build_plan_response(
    decision_choice: Option<&DecisionChoice>,
    decision_probe: &DecisionProbe,
    selected: &[&AppSpec],
    apps: &[AppStatus],
    reminders_enabled: bool,
    env: &Env,
) -> (Value, InstallPlan) {
    let missing: Vec<&AppSpec> = selected.iter().copied().filter(|spec| !apps.iter().any(|a| a.spec.id == spec.id && a.installed)).collect();
    let install_plan = build_install_plan(&missing, is_macos_host(env));
    let (events, sources) = collect_config_entries(selected);
    let needs_auth: Vec<Value> = selected
        .iter()
        .filter(|spec| !apps.iter().any(|a| a.spec.id == spec.id && a.authenticated))
        .map(|spec| {
            json!({
                "app": spec.id,
                "cli": spec.cli,
                "authCommand": spec.sign_in(ON_MAC),
                "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), env),
                "oauthUrl": spec.oauth_url,
            })
        })
        .collect();
    let (decision_action, decision_model_label, decision_size, decision_command, decision_note) = match decision_choice {
        Some(DecisionChoice::Local) => {
            if decision_probe.local_reachable {
                ("use_existing_local", DECISION_MODEL_ALIAS.to_string(), "0 B".to_string(), None, None)
            } else if decision_probe.omarchy_model_installed {
                (
                    "start_omarchy_local",
                    DECISION_MODEL_ALIAS.to_string(),
                    "0 B".to_string(),
                    Some(format!("omarchy-local-ai start {}", decision_probe.omarchy_recipe.as_deref().unwrap_or(DECISION_MODEL_ALIAS))),
                    None,
                )
            } else if decision_probe.omarchy_local_ai_installed {
                (
                    "install_omarchy_local",
                    DECISION_MODEL_REPO.to_string(),
                    DECISION_MODEL_SIZE.to_string(),
                    Some(OMARCHY_MODELS_USE_CMD.to_string()),
                    None,
                )
            } else {
                ("local_unavailable_use_cloud", DECISION_MODEL_REPO.to_string(), "0 B".to_string(), None, Some(missing_omarchy_local_ai_error()))
            }
        }
        Some(DecisionChoice::Google(spec)) => (
            if decision_probe.google_key_present { "enable_google_existing_key" } else { "configure_google_api_key" },
            spec.clone(),
            "0 B".to_string(),
            None,
            None,
        ),
        Some(DecisionChoice::Update) => {
            if decision_probe.omarchy_local_ai_installed {
                (
                    "update_local",
                    DECISION_MODEL_ALIAS.to_string(),
                    "0 B".to_string(),
                    Some(format!("omarchy-local-ai update {}", decision_probe.omarchy_recipe.as_deref().unwrap_or(DECISION_MODEL_ALIAS))),
                    None,
                )
            } else {
                ("local_unavailable_use_cloud", DECISION_MODEL_ALIAS.to_string(), "0 B".to_string(), None, Some(missing_omarchy_local_ai_error()))
            }
        }
        Some(DecisionChoice::Remove) => ("remove_local", DECISION_MODEL_ALIAS.to_string(), "0 B".to_string(), None, None),
        Some(DecisionChoice::None) | None => ("skip", String::new(), "0 B".to_string(), None, None),
    };
    let plan = json!({
        "plan": true,
        "decisionAction": decision_action,
        "decisionModel": decision_model_label,
        "decisionSize": decision_size,
        "decisionCommand": decision_command,
        "decisionNote": decision_note,
        "googleKeyUrl": matches!(decision_choice, Some(DecisionChoice::Google(_))).then_some(GOOGLE_AI_STUDIO_KEY_URL),
        "selectedApps": selected.iter().map(|a| a.id).collect::<Vec<_>>(),
        "remindersEnabled": reminders_enabled,
        "missingApps": install_plan.apps,
        "oneCommandInstall": install_plan.command,
        "terminalInstallCommand": install_plan.command.as_deref().map(|c| wrap_terminal_command(c, env)),
        "installNeedsSudo": install_plan.needs_sudo,
        "needsAuth": needs_auth,
        "eventsToConfigure": events.keys().cloned().collect::<Vec<_>>(),
        "sourcesToConfigure": sources.keys().cloned().collect::<Vec<_>>(),
    });
    (plan, install_plan)
}

fn setup_local_decision(ctx: &mut Context, probe: &DecisionProbe, interactive: bool, quiet_logs: bool) -> Result<Value, CliError> {
    if !quiet_logs {
        if probe.local_reachable {
            ctx.out("Using running local decision model...\n");
        } else if probe.omarchy_model_installed {
            ctx.out(&format!("Starting `{DECISION_MODEL_ALIAS}` via omarchy-local-ai...\n"));
        } else if probe.omarchy_local_ai_installed {
            ctx.out(&format!("Setting up `{DECISION_MODEL_ALIAS}` ({DECISION_MODEL_SIZE}) via `{OMARCHY_MODELS_USE_CMD}`...\n"));
        }
    }
    let outcome = setup_omarchy_decision(ctx.runtime.env, ctx.runtime.home, interactive).map_err(CliError::failure)?;

    if try_daemon_put(ctx, "/api/decision-model", &json!({ "model": "local" })).is_err() {
        config::save_decision_model(ctx.runtime.env, ctx.runtime.home, None).map_err(CliError::failure)?;
    }
    let smoke = verify_decision_smoke(ctx).ok();
    if !quiet_logs {
        match (&smoke, outcome.port) {
            (Some((model, where_str)), Some(port)) => ctx.out(&format!("Decision model ready: {model} ({where_str}, port {port}).\n")),
            (Some((model, where_str)), None) => ctx.out(&format!("Decision model ready: {model} ({where_str}).\n")),
            (None, Some(port)) => {
                ctx.out(&format!("Local decision model `{}` running via {} on 127.0.0.1:{port}.\n", outcome.recipe, outcome.managed_by))
            }
            (None, None) => ctx.out(&format!("Local decision model `{}` ready via {}.\n", outcome.recipe, outcome.managed_by)),
        }
    }
    Ok(json!({
        "mode": "local",
        "model": outcome.recipe,
        "action": outcome.action,
        "managedBy": outcome.managed_by,
        "endpoint": outcome.endpoint,
        "port": outcome.port,
        "verified": smoke.is_some(),
    }))
}

fn setup_google_decision(
    ctx: &mut Context,
    model_spec: &str,
    interactive: bool,
    quiet_logs: bool,
    key_file: Option<&str>,
) -> Result<Value, CliError> {
    let mut key_saved_path: Option<String> = None;
    if let Some(path) = key_file {
        let raw = read_argument_file(path)?;
        let saved = save_gemini_api_key(ctx.runtime.env, ctx.runtime.home, &raw).map_err(CliError::usage)?;
        key_saved_path = Some(saved.display().to_string());
    } else if crate::decision_client::resolve_google_api_key(ctx.runtime.env, ctx.runtime.home).is_none() {
        if !interactive {
            return Err(CliError::usage(format!(
                "No Google API key found for {model_spec}. Create one at {GOOGLE_AI_STUDIO_KEY_URL}, then set GEMINI_API_KEY, pass --gemini-key-file <path>, or save it mode 0600 at ~/.config/for-you/gemini-api-key."
            )));
        }
        ctx.out(&format!("  Get a Google AI Studio API key (free tier available): {GOOGLE_AI_STUDIO_KEY_URL}\n"));
        ctx.out("  Open in browser now? [Y/n]: ");
        let open_ans = typed_line(&mut ctx.runtime.stdin.reader);
        if open_ans.is_empty() || open_ans.eq_ignore_ascii_case("y") || open_ans.eq_ignore_ascii_case("yes") {
            let _ = open_url_in_browser(GOOGLE_AI_STUDIO_KEY_URL, ctx.runtime.env);
        }
        ctx.out("  Paste your Google Gemini API key (input hidden, saved mode 0600 to ~/.config/for-you/gemini-api-key): ");
        let typed = read_secret_line(ctx);
        if typed.is_empty() {
            return Err(CliError::usage("No Google API key entered."));
        }
        let saved = save_gemini_api_key(ctx.runtime.env, ctx.runtime.home, &typed).map_err(CliError::usage)?;
        key_saved_path = Some(saved.display().to_string());
    } else if !quiet_logs {
        ctx.out("Using existing Google API key.\n");
    }

    if try_daemon_put(ctx, "/api/decision-model", &json!({ "model": model_spec })).is_err() {
        config::save_decision_model(ctx.runtime.env, ctx.runtime.home, Some(model_spec)).map_err(CliError::failure)?;
    }
    let smoke = verify_decision_smoke(ctx);
    let verified = smoke.is_ok();
    if !quiet_logs {
        match &smoke {
            Ok((model, _)) => ctx.out(&format!("Decision model ready: {model} (cloud).\n")),
            Err(err) => ctx.out(&format!("Configured {model_spec} (live check note: {err}).\n")),
        }
    }
    Ok(json!({
        "mode": "google",
        "model": model_spec,
        "keyFile": key_saved_path,
        "verified": verified,
        "verifyError": smoke.err(),
    }))
}

fn run_interactive_gmail_auth(ctx: &mut Context) -> Result<bool, String> {
    ctx.out("  Gmail & Google Calendar use a Google OAuth Desktop client JSON from:\n");
    ctx.out(&format!("    {GWSCLI_OAUTH_URL}\n"));
    ctx.out("  Open Google Cloud Console in your browser? [Y/n]: ");
    let open_ans = typed_line(&mut ctx.runtime.stdin.reader);
    if open_ans.is_empty() || open_ans.eq_ignore_ascii_case("y") || open_ans.eq_ignore_ascii_case("yes") {
        let _ = open_url_in_browser(GWSCLI_OAUTH_URL, ctx.runtime.env);
    }
    let detected = find_latest_google_oauth_client(ctx.runtime.home);
    let client_path = if let Some(found) = &detected {
        ctx.out(&format!("  Found {}. Press Enter to use it, paste another path, or type 'skip': ", found.display()));
        let ans = typed_line(&mut ctx.runtime.stdin.reader);
        if ans.eq_ignore_ascii_case("skip") || ans.eq_ignore_ascii_case("s") || ans.eq_ignore_ascii_case("n") {
            return Ok(false);
        } else if ans.is_empty() {
            found.display().to_string()
        } else {
            ans
        }
    } else {
        ctx.out("  Paste path to downloaded client_secret_*.json (or press Enter to skip for now): ");
        let ans = typed_line(&mut ctx.runtime.stdin.reader);
        if ans.is_empty() || ans.eq_ignore_ascii_case("skip") {
            return Ok(false);
        }
        ans
    };
    let expanded = crate::xdg::expand_home(&client_path, ctx.runtime.home);
    if !expanded.is_file() {
        return Err(format!("OAuth client file not found: {}", expanded.display()));
    }
    let gwscli = which("gwscli", ctx.runtime.env).ok_or_else(|| "gwscli is not on PATH.".to_string())?;
    let setup_status = Command::new(&gwscli)
        .args(["auth", "setup", &format!("--oauth_client_file={}", expanded.display())])
        .env_clear()
        .envs(ctx.runtime.env.iter())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("Failed to launch gwscli auth setup: {e}"))?;
    if !setup_status.success() {
        return Err(format!("gwscli auth setup exited with status {}.", setup_status.code().unwrap_or(1)));
    }
    let login_status = Command::new(&gwscli)
        .args(["auth", "login", "gmail", "calendar"])
        .env_clear()
        .envs(ctx.runtime.env.iter())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("Failed to launch gwscli auth login: {e}"))?;
    if !login_status.success() {
        return Err(format!("gwscli auth login exited with status {}.", login_status.code().unwrap_or(1)));
    }
    Ok(true)
}

pub fn setup_command(ctx: &mut Context) -> Result<i32, CliError> {
    ensure_local_target(ctx)?;

    let flag_status = ctx.parsed.boolean("status");
    let flag_plan = ctx.parsed.boolean("plan");
    let flag_yes = ctx.parsed.boolean("yes");
    let flag_force = ctx.parsed.boolean("force");
    let flag_no_install = ctx.parsed.boolean("no-install");
    let flag_no_auth = ctx.parsed.boolean("no-auth");
    let flag_reminders = ctx.parsed.boolean("reminders");
    let flag_no_reminders = ctx.parsed.boolean("no-reminders");
    let flag_import_ghost = ctx.parsed.boolean("import-ghost");
    let decision_arg = ctx.parsed.string("decision").map(str::to_string);
    let apps_arg = ctx.parsed.string("apps").map(str::to_string);
    let disconnect_arg = ctx.parsed.string("disconnect").map(str::to_string);
    let gemini_key_file = ctx.parsed.string("gemini-key-file").map(str::to_string);

    if flag_reminders && flag_no_reminders {
        return Err(CliError::usage("Choose either --reminders or --no-reminders, not both."));
    }
    let reminders_override: Option<bool> = if flag_reminders {
        Some(true)
    } else if flag_no_reminders {
        Some(false)
    } else {
        None
    };

    if flag_import_ghost {
        return handle_import_ghost(ctx);
    }
    if let Some(raw) = disconnect_arg.as_deref() {
        return handle_disconnect(ctx, raw);
    }
    let explicit_decision = match decision_arg.as_deref() {
        Some(raw) => Some(DecisionChoice::parse_flag(raw)?),
        None => None,
    };
    if !flag_plan {
        match explicit_decision {
            Some(DecisionChoice::Remove) => return handle_remove_decision(ctx),
            Some(DecisionChoice::Update) => return handle_update_decision(ctx),
            _ => {}
        }
    }

    let interactive = is_interactive(ctx);
    let emit_json = ctx.parsed.boolean("json");
    let quiet = ctx.parsed.boolean("quiet");
    let quiet_logs = emit_json || quiet;

    // Fast read-only probe first.
    let decision_probe = probe_decision(ctx.runtime.env, ctx.runtime.home);
    let mut apps = probe_apps(ctx.runtime.env, ctx.runtime.home);
    let offered: Vec<&'static AppSpec> = apps.iter().map(|a| a.spec).collect();
    let ready_ids: Vec<String> = apps.iter().filter(|a| a.authenticated).map(|a| a.spec.id.to_string()).collect();

    // Read-only status mode (or non-interactive invocation with no action flags).
    let no_action_flags =
        explicit_decision.is_none() && apps_arg.is_none() && reminders_override.is_none() && !flag_plan && !flag_yes && gemini_key_file.is_none();
    if flag_status || (!interactive && no_action_flags) {
        let body = build_status_report(ctx, &decision_probe, &apps);
        let show_hint = !flag_status && !interactive;
        ctx.emit(&body, || Rendered::Both {
            human: format_status_human(&body, &apps, show_hint),
            quiet: if body["daemon"]["reachable"] == Value::Bool(true) { "ok\n".to_string() } else { "daemon-stopped\n".to_string() },
        });
        return Ok(EXIT_SUCCESS);
    }

    // Dry-run / plan mode: zero mutations, returns exact one-command install & config plan.
    if flag_plan {
        let selected = match apps_arg.as_deref() {
            Some(raw) => parse_app_selection(raw, &offered, &ready_ids).map_err(CliError::usage)?,
            None => parse_app_selection("ready", &offered, &ready_ids).map_err(CliError::usage)?,
        };
        let decision_choice = explicit_decision.or(Some(if decision_probe.local_reachable {
            DecisionChoice::None
        } else if decision_probe.omarchy_local_ai_installed {
            DecisionChoice::Local
        } else {
            DecisionChoice::Google(GOOGLE_MODEL_SPEC.to_string())
        }));
        let reminders_enabled = reminders_override
            .unwrap_or_else(|| config::read_for_you_config(&config::config_path(ctx.runtime.env, ctx.runtime.home)).map_or(true, |c| c.reminders));
        let (plan_json, install_plan) =
            build_plan_response(decision_choice.as_ref(), &decision_probe, &selected, &apps, reminders_enabled, ctx.runtime.env);
        ctx.emit(&plan_json, || {
            let mut lines = vec![format!(
                "Decision model  {} ({})",
                plan_json["decisionAction"].as_str().unwrap_or("skip"),
                plan_json["decisionModel"].as_str().unwrap_or("none")
            )];
            if let Some(cmd) = plan_json["decisionCommand"].as_str() {
                lines.push(format!("Decision cmd    {cmd}"));
            }
            if let Some(note) = plan_json["decisionNote"].as_str() {
                lines.push(format!("Decision note   {note}"));
            }
            let sel: Vec<&str> = selected.iter().map(|a| a.id).collect();
            let rem_suffix = if reminders_enabled { "+ local Reminders" } else { "local Reminders off" };
            lines.push(format!("Selected apps   {} ({rem_suffix})", if sel.is_empty() { "(none)".to_string() } else { sel.join(", ") }));
            if let Some(cmd) = &install_plan.command {
                lines.push(format!("Install command {cmd}"));
            } else {
                lines.push("Install command none".to_string());
            }
            if let Some(auth) = plan_json["needsAuth"].as_array().filter(|a| !a.is_empty()) {
                lines.push("Sign-in needed:".to_string());
                for item in auth {
                    lines.push(format!("  - {}: {}", item["app"].as_str().unwrap_or(""), item["authCommand"].as_str().unwrap_or("")));
                }
            }
            let quiet_out = install_plan.command.clone().map_or_else(String::new, |c| format!("{c}\n"));
            Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet: quiet_out }
        });
        return Ok(EXIT_SUCCESS);
    }

    // Non-interactive mutating runs require `--yes` unless `--plan` / `--status`.
    if !interactive && !flag_yes {
        return Err(CliError::usage("Non-interactive setup requires --yes (or use --plan / --status to inspect first)."));
    }

    // ── Live Setup Execution ────────────────────────────────────────────
    let mut daemon_started = false;
    let about_initial = try_daemon_get(ctx, "/api/config");
    if about_initial.is_none() {
        if !quiet_logs {
            ctx.out("Starting for-youd.service...\n");
        }
        if ensure_for_youd_running(ctx.runtime.env) {
            daemon_started = true;
            for _ in 0..20 {
                if try_daemon_get(ctx, "/api/config").is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    }
    let about = try_daemon_get(ctx, "/api/config");
    let active_dm = about.as_ref().and_then(|a| a.get("decisionModel")).filter(|v| v.is_object()).cloned();

    if !quiet_logs && interactive {
        ctx.out("\nFor you setup — decision model & optional app integrations\n\n");
        let ghost_keys = config::ghost_config_importable_keys(ctx.runtime.env, ctx.runtime.home);
        if !ghost_keys.is_empty() {
            ctx.out(&format!(
                "Found {} in ~/.config/ghost/config.json ({}).\n",
                plural(ghost_keys.len(), "setting", "settings"),
                ghost_keys.join(", ")
            ));
            ctx.out("Import them into ~/.config/for-you/config.json now? [Y/n]: ");
            let ans = typed_line(&mut ctx.runtime.stdin.reader);
            if ans.is_empty() || ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes") {
                match config::import_from_ghost_config(ctx.runtime.env, ctx.runtime.home) {
                    Ok(imported) => {
                        ctx.out(&format!("Imported {} into for-you.\n\n", plural(imported.len(), "entry", "entries")));
                        apps = probe_apps(ctx.runtime.env, ctx.runtime.home);
                    }
                    Err(err) => ctx.out(&format!("Could not import Ghost config ({err}); continuing.\n\n")),
                }
            }
        }
    }

    // ── Step 1: Decision model (local private CPU or cloud Gemini Decision 2, or skip) ──
    let chosen_decision = if let Some(explicit) = explicit_decision {
        explicit
    } else if interactive {
        if let Some(dm) = &active_dm {
            let name = dm["name"].as_str().or_else(|| dm["chosen"].as_str()).unwrap_or("active");
            let where_str = dm["where"].as_str().unwrap_or("local");
            ctx.out(&format!("Step 1/3 · Decision model\n  Active: {name} ({where_str})\n"));
            ctx.out("  Keep active model? [Enter=keep, 1=local 0.8B, 2=cloud Gemini Decision 2, 3=remove local]: ");
            let ans = typed_line(&mut ctx.runtime.stdin.reader);
            match ans.as_str() {
                "" => DecisionChoice::None,
                "1" | "local" => DecisionChoice::Local,
                "2" | "google" | "cloud" | "gemini" => DecisionChoice::Google(GOOGLE_MODEL_SPEC.to_string()),
                "3" | "remove" => DecisionChoice::Remove,
                other => return Err(CliError::usage(format!("Unknown choice \"{other}\"."))),
            }
        } else {
            ctx.out("Step 1/3 · Decision model\n");
            let local_available = decision_probe.omarchy_local_ai_installed || decision_probe.local_reachable;
            let local_note = if decision_probe.local_reachable {
                "already running".to_string()
            } else if decision_probe.omarchy_model_installed {
                "installed in omarchy-local-ai (stopped)".to_string()
            } else if decision_probe.omarchy_local_ai_installed {
                format!("{DECISION_MODEL_SIZE} download via omarchy-local-ai")
            } else {
                "requires omarchy-local-ai (not installed) or LLAMA_DECISION_BASE_URL".to_string()
            };
            ctx.out(&format!("  [1] Local {DECISION_MODEL_ALIAS} — private on CPU · {local_note} · free · works offline\n"));
            let key_note = if decision_probe.google_key_present { "API key detected" } else { "Google AI Studio key" };
            let cloud_tag = if !local_available { "recommended here · " } else { "" };
            ctx.out(&format!(
                "  [2] Cloud Gemini Decision 2 ({GOOGLE_MODEL_SPEC}) — {cloud_tag}zero download · {key_note}\n      (sends item previews to Google · ~$0.10/1M tokens / free tier · works without omarchy-local-ai)\n"
            ));
            ctx.out("  [3] Skip for now (For you still works, unfiltered)\n");
            let default_choice = if !local_available
                || (decision_probe.google_key_present && !decision_probe.omarchy_model_installed && !decision_probe.local_reachable)
            {
                "2"
            } else {
                "1"
            };
            ctx.out(&format!("Choice [{default_choice}]: "));
            let ans = typed_line(&mut ctx.runtime.stdin.reader);
            let picked = if ans.is_empty() { default_choice } else { ans.as_str() };
            DecisionChoice::parse_menu(picked)?
        }
    } else if active_dm.is_some() {
        DecisionChoice::None
    } else if gemini_key_file.is_some() {
        DecisionChoice::Google(GOOGLE_MODEL_SPEC.to_string())
    } else {
        DecisionChoice::None
    };

    let decision_result = match &chosen_decision {
        DecisionChoice::Local => setup_local_decision(ctx, &decision_probe, interactive && !quiet_logs, quiet_logs)?,
        DecisionChoice::Google(model_spec) => setup_google_decision(ctx, model_spec, interactive, quiet_logs, gemini_key_file.as_deref())?,
        DecisionChoice::Update => return handle_update_decision(ctx),
        DecisionChoice::Remove => {
            let removed = remove_local_decision(ctx.runtime.env, ctx.runtime.home).map_err(CliError::failure)?;
            let _ = try_daemon_put(ctx, "/api/decision-model", &json!({ "model": "local" }));
            if !quiet_logs {
                ctx.out(if removed { "Removed local decision model.\n" } else { "Local decision model was not installed.\n" });
            }
            json!({ "mode": "removed", "removed": removed })
        }
        DecisionChoice::None => {
            if !quiet_logs && interactive && active_dm.is_none() {
                ctx.out("Skipped decision model (run `for-you setup --decision local` or `--decision google` anytime).\n");
            }
            json!({ "mode": if active_dm.is_some() { "kept" } else { "skipped" } })
        }
    };

    // ── Step 2: Select ONLY the optional apps the user uses + one-command selective install ──
    let current_reminders = config::read_for_you_config(&config::config_path(ctx.runtime.env, ctx.runtime.home)).map_or(true, |c| c.reminders);
    let mut final_reminders = reminders_override.unwrap_or(current_reminders);

    let selected_apps: Vec<&'static AppSpec> = if let Some(raw) = apps_arg.as_deref() {
        parse_app_selection(raw, &offered, &ready_ids).map_err(CliError::usage)?
    } else if interactive {
        ctx.out("\nStep 2/3 · Optional apps\n");
        let rows: Vec<Vec<String>> = apps
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let status = format_app_state(a);
                let tag = if a.configured { "connected" } else { "" };
                vec![format!("[{}]", i + 1), a.spec.id.to_string(), a.spec.group.to_string(), a.spec.label.to_string(), status, tag.to_string()]
            })
            .collect();
        ctx.out(&format!("{}\n", table(&rows, Some(&["#", "APP", "GROUP", "TOOL", "STATUS", "FOR YOU"]))));
        let rem_state = if final_reminders { "enabled" } else { "disabled" };
        ctx.out(&format!("  Local files: ~/Documents/Reminders/*.md ({rem_state}, optional) · ~/Documents/Notes/ (private, never auto-scanned)\n"));
        let all_ready_connected = !ready_ids.is_empty() && apps.iter().filter(|a| a.authenticated).all(|a| a.configured);
        let default_hint = if ready_ids.is_empty() {
            "Enter to skip".to_string()
        } else if all_ready_connected {
            format!("Enter to keep [{}]", ready_ids.join(", "))
        } else {
            format!("Enter for ready apps [{}]", ready_ids.join(", "))
        };
        ctx.out(&format!("Pick apps (numbers/names like 1,4,5, \"all\", \"none\", or {default_hint}): "));
        let typed = typed_line(&mut ctx.runtime.stdin.reader);
        let picked = if typed.is_empty() {
            if ready_ids.is_empty() { Vec::new() } else { parse_app_selection("ready", &offered, &ready_ids).map_err(CliError::usage)? }
        } else {
            parse_app_selection(&typed, &offered, &ready_ids).map_err(CliError::usage)?
        };
        if reminders_override.is_none() {
            let rem_prompt = if final_reminders { "[Y/n]" } else { "[y/N]" };
            ctx.out(&format!("Watch local Markdown reminders in ~/Documents/Reminders/*.md? {rem_prompt}: "));
            let rem_ans = typed_line(&mut ctx.runtime.stdin.reader);
            if !rem_ans.is_empty() {
                final_reminders = rem_ans.eq_ignore_ascii_case("y") || rem_ans.eq_ignore_ascii_case("yes");
            }
        }
        picked
    } else if !ready_ids.is_empty() {
        parse_app_selection("ready", &offered, &ready_ids).map_err(CliError::usage)?
    } else {
        Vec::new()
    };

    let reminders_changed = final_reminders != current_reminders;
    if reminders_changed {
        config::save_reminders_enabled(ctx.runtime.env, ctx.runtime.home, final_reminders).map_err(CliError::failure)?;
    }

    let missing_apps: Vec<&AppSpec> =
        selected_apps.iter().copied().filter(|spec| !apps.iter().any(|a| a.spec.id == spec.id && a.installed)).collect();
    let install_plan = build_install_plan(&missing_apps, is_macos_host(ctx.runtime.env));
    let mut installed_now = false;
    let mut pending_install_command: Option<String> = None;

    if let Some(cmd) = &install_plan.command {
        if flag_no_install {
            pending_install_command = Some(cmd.clone());
        } else if interactive {
            ctx.out(&format!("\nOne-command install for {}:\n  {cmd}\n", install_plan.apps.join(", ")));
            ctx.out("Install now? [Y/n]: ");
            let ans = typed_line(&mut ctx.runtime.stdin.reader);
            if ans.is_empty() || ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes") {
                run_shell_command_foreground(cmd, ctx.runtime.env, true).map_err(CliError::failure)?;
                installed_now = true;
                apps = probe_apps(ctx.runtime.env, ctx.runtime.home);
            } else {
                pending_install_command = Some(cmd.clone());
            }
        } else if !install_plan.needs_sudo || can_sudo_noninteractive(ctx.runtime.env) {
            run_shell_command_foreground(cmd, ctx.runtime.env, false).map_err(CliError::failure)?;
            installed_now = true;
            apps = probe_apps(ctx.runtime.env, ctx.runtime.home);
        } else {
            pending_install_command = Some(cmd.clone());
        }
    }

    // ── Step 3: Sign in (only selected unauthenticated apps), enable sync, wire For you ──
    let mut needs_auth: Vec<Value> = Vec::new();
    let mut started_sync: Vec<String> = Vec::new();

    if !selected_apps.is_empty() && interactive && !quiet_logs {
        ctx.out("\nStep 3/3 · Accounts & For you\n");
    }

    for spec in &selected_apps {
        let Some(status) = apps.iter().find(|a| a.spec.id == spec.id).cloned() else { continue };
        if !status.installed {
            needs_auth.push(json!({
                "app": spec.id,
                "cli": spec.cli,
                "reason": "not_installed",
                "authCommand": spec.sign_in(ON_MAC),
                "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
                "oauthUrl": spec.oauth_url,
            }));
            continue;
        }
        if status.authenticated {
            if let Some(unit) = spec.sync_service
                && status.sync_running == Some(false)
                && enable_sync_service(unit, ctx.runtime.env)
            {
                started_sync.push(unit.to_string());
            }
            continue;
        }
        if flag_no_auth || !interactive {
            needs_auth.push(json!({
                "app": spec.id,
                "cli": spec.cli,
                "reason": "needs_sign_in",
                "authCommand": spec.sign_in(ON_MAC),
                "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
                "oauthUrl": spec.oauth_url,
            }));
            continue;
        }
        if spec.id == "gmail" {
            match run_interactive_gmail_auth(ctx) {
                Ok(true) => {}
                Ok(false) => {
                    needs_auth.push(json!({
                        "app": spec.id,
                        "cli": spec.cli,
                        "reason": "skipped_sign_in",
                        "authCommand": spec.sign_in(ON_MAC),
                        "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
                        "oauthUrl": spec.oauth_url,
                    }));
                }
                Err(err) => {
                    ctx.out(&format!("  Gmail sign-in did not finish ({err}); skipping for now.\n"));
                    needs_auth.push(json!({
                        "app": spec.id,
                        "cli": spec.cli,
                        "reason": "auth_incomplete",
                        "authCommand": spec.sign_in(ON_MAC),
                        "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
                        "oauthUrl": spec.oauth_url,
                    }));
                }
            }
            continue;
        }
        ctx.out(&format!("  {} is not signed in yet. Run `{}` now? [Y/n]: ", spec.label, spec.sign_in(ON_MAC)));
        let ans = typed_line(&mut ctx.runtime.stdin.reader);
        if ans.is_empty() || ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes") {
            match run_interactive_auth(spec, ctx.runtime.env) {
                Ok(()) => {
                    if let Some(unit) = spec.sync_service
                        && enable_sync_service(unit, ctx.runtime.env)
                    {
                        started_sync.push(unit.to_string());
                    }
                }
                Err(err) => {
                    ctx.out(&format!("  Sign-in did not finish ({err}); skipping for now.\n"));
                    needs_auth.push(json!({
                        "app": spec.id,
                        "cli": spec.cli,
                        "reason": "auth_incomplete",
                        "authCommand": spec.sign_in(ON_MAC),
                        "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
                    }));
                }
            }
        } else {
            needs_auth.push(json!({
                "app": spec.id,
                "cli": spec.cli,
                "reason": "skipped_sign_in",
                "authCommand": spec.sign_in(ON_MAC),
                "terminalAuthCommand": wrap_terminal_command(&spec.sign_in(ON_MAC), ctx.runtime.env),
            }));
        }
    }

    // Re-probe after any interactive sign-in so we wire every ready selected app.
    if !selected_apps.is_empty() {
        apps = probe_apps(ctx.runtime.env, ctx.runtime.home);
    }

    let apps_to_wire: Vec<&AppSpec> =
        selected_apps.iter().copied().filter(|spec| apps.iter().any(|a| a.spec.id == spec.id && a.authenticated)).collect();

    let mut warnings: Vec<String> = Vec::new();
    if apps_to_wire.iter().any(|a| a.id == "hey") && apps_to_wire.iter().any(|a| a.id == "cloudmail") {
        warnings
            .push("Both HEY and Cloudmail are connected: avoid watching two accounts covering the same mailbox or items will duplicate.".to_string());
    }

    let (events_map, sources_map) = collect_config_entries(&apps_to_wire);
    let (added_events, added_sources) = if !events_map.is_empty() || !sources_map.is_empty() {
        config::merge_events_and_sources(ctx.runtime.env, ctx.runtime.home, &events_map, &sources_map, flag_force).map_err(CliError::failure)?
    } else {
        (Vec::new(), Vec::new())
    };

    // imsgcli brings the Mac's Messages now, so the older `icloud messages` source would show each twice.
    if apps_to_wire.iter().any(|a| a.id == "imessage") {
        config::remove_events_and_sources(ctx.runtime.env, ctx.runtime.home, &[], &["imessage"]).map_err(CliError::failure)?;
    }

    let config_changed = !added_events.is_empty() || !added_sources.is_empty() || reminders_changed;
    let mut for_you_snapshot: Option<Value> = None;
    let mut for_you_error: Option<String> = None;
    let daemon_now = try_daemon_get(ctx, "/api/config");
    if daemon_now.is_some() {
        if !quiet_logs {
            let has_dm = daemon_now.as_ref().and_then(|a| a.get("decisionModel")).is_some_and(Value::is_object);
            if has_dm {
                ctx.out("Refreshing For you with your decision model...\n");
            } else {
                ctx.out("Refreshing For you...\n");
            }
        }
        if config_changed {
            std::thread::sleep(CONFIG_RELOAD_WAIT);
        }
        match try_daemon_post(ctx, "/api/for-you/refresh", &json!({}), SETUP_REFRESH_TIMEOUT) {
            Ok(snap) => for_you_snapshot = Some(snap),
            Err(err) => for_you_error = Some(err),
        }
    }

    let mut result = Map::new();
    result.insert("ok".to_string(), json!(true));
    result.insert("daemonStarted".to_string(), json!(daemon_started));
    result.insert("daemonReachable".to_string(), json!(daemon_now.is_some()));
    result.insert("decision".to_string(), decision_result);
    result.insert("selectedApps".to_string(), json!(selected_apps.iter().map(|a| a.id).collect::<Vec<_>>()));
    result.insert("remindersEnabled".to_string(), json!(final_reminders));
    result.insert("wiredApps".to_string(), json!(apps_to_wire.iter().map(|a| a.id).collect::<Vec<_>>()));
    result.insert("installedAppsNow".to_string(), json!(installed_now));
    result.insert("pendingInstallCommand".to_string(), json!(pending_install_command));
    result.insert(
        "pendingInstallTerminalCommand".to_string(),
        json!(pending_install_command.as_deref().map(|c| wrap_terminal_command(c, ctx.runtime.env))),
    );
    result.insert("startedSyncServices".to_string(), json!(started_sync));
    result.insert("addedEvents".to_string(), json!(added_events));
    result.insert("addedSources".to_string(), json!(added_sources));
    result.insert("needsAuth".to_string(), Value::Array(needs_auth.clone()));
    result.insert("warnings".to_string(), json!(warnings));
    if let Some(snap) = &for_you_snapshot {
        result.insert(
            "forYou".to_string(),
            json!({
                "filtered": snap["filtered"],
                "itemCount": snap["items"].as_array().map_or(0, Vec::len),
                "filteredCount": snap["filteredCount"].as_u64().unwrap_or(0),
                "model": snap["model"],
            }),
        );
    }
    if let Some(err) = &for_you_error {
        result.insert("forYouError".to_string(), json!(err));
    }
    let integrations = probe_integrations(ctx.runtime.env, ctx.runtime.home);
    let skill_installed = integrations["agentSkill"]["installed"] == Value::Bool(true);
    result.insert("integrations".to_string(), integrations);

    let body = Value::Object(result);
    ctx.emit(&body, || {
        let mut lines = Vec::new();
        lines.push(String::new());
        lines.push("Summary".to_string());
        if let Some(cmd) = &pending_install_command {
            lines.push(format!("  Install missing apps (one command): {cmd}"));
        }
        if !added_events.is_empty() || !added_sources.is_empty() {
            lines.push(format!(
                "  Wired into ~/.config/for-you/config.json: {}, {} (shadow mode dryRun: true)",
                plural(added_events.len(), "watcher", "watchers"),
                plural(added_sources.len(), "source", "sources"),
            ));
        }
        if reminders_changed {
            lines.push(format!("  Local Reminders (~/Documents/Reminders/*.md): {}", if final_reminders { "enabled" } else { "disabled" }));
        }
        if !started_sync.is_empty() {
            lines.push(format!("  Started sync services: {}", started_sync.join(", ")));
        }
        for warn in &warnings {
            lines.push(format!("  Note: {warn}"));
        }
        if !needs_auth.is_empty() {
            lines.push("  Finish sign-in, then re-run `for-you setup` to connect:".to_string());
            for item in &needs_auth {
                lines.push(format!("    - {}: {}", item["app"].as_str().unwrap_or(""), item["authCommand"].as_str().unwrap_or("")));
            }
        }
        if let Some(snap) = &for_you_snapshot {
            let items = snap["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            let filt = snap["filteredCount"].as_u64().unwrap_or(0);
            let mode = if snap["filtered"] == Value::Bool(true) { "filtered" } else { "unfiltered" };
            lines.push(format!("  For you is live ({mode}): {} surfaced, {filt} filtered.", plural(items.len(), "item", "items")));
            for item in items.iter().take(4) {
                let src = item["source"].as_str().unwrap_or("");
                let title = item["title"].as_str().unwrap_or("");
                let from = item["from"].as_str().unwrap_or("");
                let who = if from.is_empty() { String::new() } else { format!("{from}: ") };
                lines.push(format!("    · [{src}] {who}{title}"));
            }
        } else if let Some(err) = &for_you_error {
            lines.push(format!("  For you refresh note: {err}"));
        } else {
            lines.push(format!("  Start for-youd to populate For you: {START_DAEMON_CMD}"));
        }
        let local_present = probe_omarchy_decision(ctx.runtime.env, ctx.runtime.home).recipe.is_some();
        let next = match (skill_installed, local_present) {
            (true, true) => "  Next: `for-you`, or `for-you setup --decision remove` to undo.",
            (true, false) => "  Next: `for-you`.",
            (false, true) => "  Next: `for-you`, `for-you skill install`, or `for-you setup --decision remove` to undo.",
            (false, false) => "  Next: `for-you` or `for-you skill install`.",
        };
        lines.push(next.to_string());
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet: "ok\n".to_string() }
    });
    Ok(EXIT_SUCCESS)
}
