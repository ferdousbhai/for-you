//! Top-level `for-you` feed commands: `list`, `add`, `open`, `done`, `act`, `undo`, `log`, `dismiss`, `snooze`.
use super::output::Rendered;
use super::{CliError, Context, EXIT_NOT_FOUND, EXIT_SUCCESS};
use crate::for_you::{OPEN_APPS, OpenTarget, percent_encode_uri_component, valid_native_open_url, valid_open_arg, valid_open_url};
use serde_json::{Map, Value, json};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const DEFAULT_LIST_LIMIT: usize = 20;

pub(crate) fn parse_limit(ctx: &Context, verb: &str) -> Result<Option<usize>, CliError> {
    match ctx.parsed.number("limit")? {
        Some(0) => Err(CliError::usage(format!("--limit must be at least 1. Try: for-you {verb} --limit {DEFAULT_LIST_LIMIT}"))),
        Some(n) => Ok(Some(n as usize)),
        None => Ok(None),
    }
}

fn format_item_line(item: &Value) -> String {
    let kind = item["kind"].as_str().unwrap_or("item");
    let source = item["source"].as_str().unwrap_or("");
    let action = item["action"].as_str().unwrap_or("fyi");
    let due = item["due"].as_str();
    let tag = match kind {
        "inbox" | "source" => format!("{action} · {source}"),
        "reminder" => match due {
            Some(due) => format!("reminder · due {due} · {source}"),
            None => format!("reminder · {source}"),
        },
        _ => format!("{kind} · {source}"),
    };
    let from = item["from"].as_str().unwrap_or("");
    let who = if from.is_empty() { String::new() } else { format!("{from}: ") };
    let title = item["title"].as_str().unwrap_or("");
    let snippet = item["snippet"].as_str().unwrap_or("");
    let detail = if snippet.is_empty() { String::new() } else { format!(" — {snippet}") };
    let id = item["id"].as_str().unwrap_or("");
    format!("[{tag}] {who}{title}{detail}  ({id})")
}

pub fn list_command(ctx: &mut Context) -> Result<i32, CliError> {
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage("for-you list takes no positional arguments. Try: for-you list --limit 20"));
    }
    let explicit_limit = parse_limit(ctx, "list")?;
    let refresh = ctx.parsed.boolean("refresh");
    let mut body = if refresh {
        let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { REFRESH_TIMEOUT } else { ctx.timeout };
        ctx.client()?.request("POST", "/api/for-you/refresh", Some(&json!({})), Some(timeout))?
    } else {
        ctx.request("GET", "/api/for-you", None)?
    };
    let all_items = body["items"].as_array().cloned().unwrap_or_default();
    let total = all_items.len();
    let snoozed_count = body["snoozed"].as_array().map_or(0, Vec::len);
    let filtered = body["filtered"].as_bool().unwrap_or(false);
    let filtered_count = body["filteredCount"].as_u64().unwrap_or(0);
    let display_limit = explicit_limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let shown = total.min(display_limit);
    if let Some(lim) = explicit_limit
        && ctx.parsed.boolean("json")
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("items".to_string(), Value::Array(all_items.iter().take(lim).cloned().collect()));
        obj.insert("total".to_string(), json!(total));
        obj.insert("truncated".to_string(), json!(total > lim));
    }
    ctx.emit(&body, || {
        if total == 0 {
            let mut notes = Vec::new();
            if filtered_count > 0 {
                notes.push(format!("{filtered_count} lower-priority items filtered"));
            }
            if snoozed_count > 0 {
                notes.push(format!("{snoozed_count} snoozed"));
            }
            let human = if !filtered && notes.is_empty() {
                "Nothing in For you (0). Try: for-you setup --status\n".to_string()
            } else if !notes.is_empty() {
                format!("Nothing urgent in For you (0; {}).\n", notes.join(", "))
            } else {
                "Nothing urgent in For you (0).\n".to_string()
            };
            return Rendered::Both { human, quiet: String::new() };
        }
        let mut lines: Vec<String> = all_items.iter().take(display_limit).map(format_item_line).collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if shown < total {
            lines.push(format!("showing {shown} of {total} (pass --limit {total} for all)"));
        }
        if filtered_count > 0 {
            lines.push(format!("and {filtered_count} lower-priority items filtered"));
        }
        if snoozed_count > 0 {
            lines.push(format!("and {snoozed_count} snoozed (`for-you snooze --undo <id>`)"));
        }
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

pub fn add_command(ctx: &mut Context) -> Result<i32, CliError> {
    let title = ctx.parsed.positionals.join(" ").trim().to_string();
    if title.is_empty() {
        return Err(CliError::usage(
            "Missing title. Try: for-you add \"<title>\" [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>]",
        ));
    }
    let mut payload = Map::new();
    payload.insert("title".to_string(), Value::String(title));
    for key in ["source", "from", "snippet", "kind", "id", "url"] {
        if let Some(value) = ctx.parsed.string(key) {
            payload.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    let body = ctx.request("POST", "/api/for-you", Some(&Value::Object(payload)))?;
    let id = body["item"]["id"].as_str().unwrap_or("");
    ctx.emit(&body, || Rendered::Secondary(format!("Added to For you ({id}).\n")));
    Ok(EXIT_SUCCESS)
}

pub fn done_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("Expected one item id. Try: for-you done <id> [--undo] (list ids: for-you --json)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let payload = if undo { json!({ "id": id, "undo": true }) } else { json!({ "id": id }) };
    let body = ctx.request("POST", "/api/for-you/done", Some(&payload))?;
    let sentence = if undo { format!("Restored {id}.\n") } else { format!("Completed {id}.\n") };
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

pub fn act_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 2 {
        return Err(CliError::usage("Expected <id> and <action>. Try: for-you act <id> <archive|spam|trash|block> (list ids: for-you --json)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let action = ctx.parsed.positionals[1].clone();
    if !crate::config::SOURCE_ACTIONS.contains(&action.as_str()) {
        return Err(CliError::usage(format!("Unknown action \"{action}\". Allowed: archive, spam, trash, block. Try: for-you act {id} archive")));
    }
    let body = ctx.request("POST", "/api/for-you/act", Some(&json!({ "id": id, "action": action })))?;
    let entry_id = body["entry"]["id"].as_str().unwrap_or("");
    let dry_run = body["entry"]["dryRun"].as_bool().unwrap_or(false);
    let can_undo = body["entry"]["canUndo"].as_bool().unwrap_or(false);
    ctx.emit(&body, || {
        let msg = if dry_run {
            format!("Dry run (nothing changed): would {action} {id} ({entry_id}).\n")
        } else if can_undo && !entry_id.is_empty() {
            format!("Ran {action} on {id} ({entry_id}). Undo: for-you undo {entry_id}\n")
        } else {
            format!("Ran {action} on {id} ({entry_id}).\n")
        };
        Rendered::Secondary(msg)
    });
    Ok(EXIT_SUCCESS)
}

pub fn undo_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("Expected one action id. Try: for-you undo <action-id> (list ids: for-you log)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let body = ctx.request("POST", "/api/for-you/undo", Some(&json!({ "id": id })))?;
    ctx.emit(&body, || Rendered::Secondary(format!("Undid {id}.\n")));
    Ok(EXIT_SUCCESS)
}

fn format_action_line(entry: &Value) -> String {
    let dry = entry["dryRun"].as_bool().unwrap_or(false);
    let undone = entry["undone"].as_bool().unwrap_or(false);
    let action = entry["action"].as_str().unwrap_or("");
    let state = if undone {
        format!("undone {action}")
    } else if dry {
        format!("would {action}")
    } else {
        action.to_string()
    };
    let source = entry["source"].as_str().unwrap_or("");
    let from = entry["from"].as_str().unwrap_or("");
    let who = if from.is_empty() { String::new() } else { format!("{from}: ") };
    let title = entry["title"].as_str().unwrap_or("");
    let id = entry["id"].as_str().unwrap_or("");
    let evidence = entry["evidence"].as_str().filter(|s| !s.is_empty());
    if action == "done" && !dry {
        if let Some(ev) = evidence {
            let head = if undone {
                format!("undone auto-done · {source}")
            } else {
                let conf = (entry["confidence"].as_f64().unwrap_or(0.0) * 100.0).round() as u64;
                format!("auto-done · {source} · {conf}%")
            };
            return format!("[{head}] {who}{title} (via {ev})  ({id})");
        }
        return format!("[{state} · {source}] {who}{title}  ({id})");
    }
    let conf = (entry["confidence"].as_f64().unwrap_or(0.0) * 100.0).round() as u64;
    format!("[{state} · {source} · {conf}%] {who}{title}  ({id})")
}

pub fn log_command(ctx: &mut Context) -> Result<i32, CliError> {
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage("for-you log takes no positional arguments. Try: for-you log --limit 20"));
    }
    let explicit_limit = parse_limit(ctx, "log")?;
    let mut body = ctx.request("GET", "/api/for-you/actions", None)?;
    let all_actions = body["actions"].as_array().cloned().unwrap_or_default();
    let total = all_actions.len();
    let display_limit = explicit_limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let shown = total.min(display_limit);
    if let Some(lim) = explicit_limit
        && ctx.parsed.boolean("json")
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("actions".to_string(), Value::Array(all_actions.iter().take(lim).cloned().collect()));
        obj.insert("total".to_string(), json!(total));
        obj.insert("truncated".to_string(), json!(total > lim));
    }
    ctx.emit(&body, || {
        if total == 0 {
            return Rendered::Both { human: "No For you actions logged (0).\n".to_string(), quiet: String::new() };
        }
        let mut lines: Vec<String> = all_actions.iter().take(display_limit).map(format_action_line).collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if shown < total {
            lines.push(format!("showing {shown} of {total} (pass --limit {total} for all)"));
        }
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenPlan {
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub focus_class: Option<String>,
}

fn resolve_system_opener(env: &crate::env::Env, is_macos: bool) -> Result<(String, PathBuf), CliError> {
    if is_macos {
        if let Some(found) = crate::env::which("open", env) {
            return Ok(("/usr/bin/open".to_string(), found));
        }
        let fallback = PathBuf::from("/usr/bin/open");
        if fallback.is_file() {
            Ok(("/usr/bin/open".to_string(), fallback))
        } else {
            Err(CliError::failure("Cannot find `/usr/bin/open` on this machine."))
        }
    } else {
        crate::env::which("xdg-open", env)
            .map(|found| ("xdg-open".to_string(), found))
            .ok_or_else(|| CliError::failure("Cannot find `xdg-open` on PATH."))
    }
}

/// Wayland app class (`hyprctl clients -j` `.class`) to focus before invoking `<app> open <id>` on Hyprland.
/// Messaging CLIs (`wacli`/`tgcli`/`sigcli`/`gmsgcli`/`imsgcli`) already focus `messages` themselves.
fn linux_focus_class(app: &str, open_id: &str) -> Option<String> {
    match app {
        "cloudmail" => Some("cloudmail".to_string()),
        "lastbook" => Some("lastbook".to_string()),
        "icloud" => {
            let (sub, _) = open_id.split_once(':')?;
            matches!(sub, "mail" | "calendar" | "reminders" | "notes" | "contacts" | "photos" | "findmy").then(|| format!("icloud-{sub}"))
        }
        _ => None,
    }
}

/// Extract the native Apple Messages deep link (`messages://open?chat=<chat>`) from an `imsgcli`
/// `<account>/<chat>[#<msg>]` open ID when running on macOS without the Linux-only `messages` GTK app.
fn macos_imsgcli_messages_url(open_id: &str) -> Option<String> {
    let (_, rest) = open_id.split_once('/')?;
    let chat = rest.rsplit_once('#').map_or(rest, |(c, _)| c).trim();
    if chat.is_empty() || chat.contains('/') || chat.contains('#') {
        return None;
    }
    let url = format!("messages://open?chat={}", percent_encode_uri_component(chat));
    valid_native_open_url(&url).then_some(url)
}

pub(crate) fn resolve_open_plan(target: &OpenTarget, env: &crate::env::Env, home: &Path, is_macos: bool) -> Result<OpenPlan, CliError> {
    match target {
        OpenTarget::App { app, id: open_id } => {
            if !OPEN_APPS.contains(&app.as_str()) || !valid_open_arg(open_id) {
                return Err(CliError::failure("Refusing to open an unsupported app target."));
            }
            // `messages-for-omarchy`'s `messages` GTK app is Linux-only; on macOS, open `imsgcli` chats directly in Apple Messages.app.
            if is_macos
                && app == "imsgcli"
                && crate::env::which("messages", env).is_none()
                && let Some(url) = macos_imsgcli_messages_url(open_id)
            {
                let (label, program) = resolve_system_opener(env, true)?;
                return Ok(OpenPlan { label, program, args: vec![url], focus_class: None });
            }
            let program = crate::env::which(app, env).ok_or_else(|| CliError::failure(format!("Cannot find `{app}` on PATH.")))?;
            let focus_class = if is_macos { None } else { linux_focus_class(app, open_id) };
            Ok(OpenPlan { label: app.clone(), program, args: vec!["open".to_string(), open_id.clone()], focus_class })
        }
        OpenTarget::Url(url) => {
            if !valid_open_url(url) {
                return Err(CliError::failure("Refusing to open an unsupported URL."));
            }
            let (label, program) = resolve_system_opener(env, is_macos)?;
            Ok(OpenPlan { label, program, args: vec![url.clone()], focus_class: None })
        }
        OpenTarget::File(raw_path) => {
            let docs = crate::xdg::documents_dir(env, home);
            let canonical_docs =
                std::fs::canonicalize(&docs).map_err(|err| CliError::failure(format!("Cannot inspect Documents directory: {err}")))?;
            let canonical_file =
                std::fs::canonicalize(Path::new(raw_path)).map_err(|err| CliError::failure(format!("Cannot open {raw_path}: {err}")))?;
            if !canonical_file.starts_with(&canonical_docs) || !canonical_file.is_file() {
                return Err(CliError::failure("Refusing to open a file outside the Documents directory."));
            }
            let (label, program) = resolve_system_opener(env, is_macos)?;
            Ok(OpenPlan { label, program, args: vec![canonical_file.to_string_lossy().into_owned()], focus_class: None })
        }
    }
}

#[cfg(target_os = "linux")]
fn valid_hypr_address(addr: &str) -> bool {
    addr.strip_prefix("0x").is_some_and(|hex| !hex.is_empty() && hex.len() <= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Best-effort focus of an already-open Hyprland window before handing it an exact-item deep link.
/// Wayland compositors ignore passive `window.present()` focus requests across windows/workspaces.
#[cfg(target_os = "linux")]
fn focus_hyprland_window(class: &str, env: &crate::env::Env, home: &Path) {
    if !env.get("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|sig| !sig.trim().is_empty()) {
        return;
    }
    let Some(hyprctl) = crate::env::which("hyprctl", env) else {
        return;
    };
    let hypr = hyprctl.to_string_lossy().into_owned();
    let abort = crate::abort::Abort::new();
    let mut out = String::new();
    let listed = crate::process::run_process(
        crate::process::ProcessOptions {
            argv: &[hypr.as_str(), "clients", "-j"],
            cwd: home,
            env,
            abort: &abort,
            timeout: Some(Duration::from_millis(1_500)),
            stdin: None,
            merge_stderr: false,
            tick: false,
        },
        |chunk| {
            if out.len() < 256 * 1024 {
                out.push_str(chunk);
            }
        },
    );
    if listed.code != Some(0) {
        return;
    }
    let Ok(Value::Array(clients)) = serde_json::from_str::<Value>(&out) else {
        return;
    };
    let Some(address) = clients.iter().find_map(|c| {
        (c.get("class").and_then(Value::as_str) == Some(class))
            .then(|| c.get("address").and_then(Value::as_str).filter(|a| valid_hypr_address(a)).map(str::to_string))
            .flatten()
    }) else {
        return;
    };
    let modern = format!("hl.dsp.focus({{ window = \"address:{address}\" }})");
    let first = crate::process::run_process(
        crate::process::ProcessOptions {
            argv: &[hypr.as_str(), "dispatch", modern.as_str()],
            cwd: home,
            env,
            abort: &abort,
            timeout: Some(Duration::from_millis(1_500)),
            stdin: None,
            merge_stderr: false,
            tick: false,
        },
        |_| {},
    );
    if first.code != Some(0) {
        let target = format!("address:{address}");
        let _ = crate::process::run_process(
            crate::process::ProcessOptions {
                argv: &[hypr.as_str(), "dispatch", "focuswindow", target.as_str()],
                cwd: home,
                env,
                abort: &abort,
                timeout: Some(Duration::from_millis(1_500)),
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |_| {},
        );
    }
}

pub fn open_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("Expected one item id. Try: for-you open <id> (list ids: for-you --json)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let feed = ctx.request("GET", "/api/for-you", None)?;
    let Some(item) = feed["items"].as_array().and_then(|items| items.iter().find(|entry| entry["id"].as_str() == Some(id.as_str()))) else {
        return Err(CliError { exit_code: EXIT_NOT_FOUND, message: format!("No For you item matches {id}. Try: for-you --json") });
    };
    let Some(target) = item.get("open").and_then(OpenTarget::from_json) else {
        return Err(CliError::failure(format!("Item {id} has no local opener. Try: for-you --json to inspect it.")));
    };
    let plan = resolve_open_plan(&target, ctx.runtime.env, ctx.runtime.home, cfg!(target_os = "macos"))?;
    #[cfg(target_os = "linux")]
    if let Some(class) = plan.focus_class.as_deref() {
        focus_hyprland_window(class, ctx.runtime.env, ctx.runtime.home);
    }
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .env_clear()
        // Drop Quickshell's allocator cap so launched desktop apps and browsers run unconstrained.
        .envs(ctx.runtime.env.iter().filter(|(k, _)| k.as_str() != "MALLOC_CONF"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe and detaches the launched desktop app into its own session.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map_err(|err| CliError::failure(format!("Failed to launch {}: {err}", plan.label)))?;
    let body = json!({ "ok": true, "id": id, "open": target.to_json() });
    ctx.emit(&body, || Rendered::Secondary(format!("Opened {id}.\n")));
    Ok(EXIT_SUCCESS)
}

pub fn dismiss_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("Expected one item id. Try: for-you dismiss <id> [--undo] (list ids: for-you --json)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let body = ctx.request("POST", "/api/for-you/dismiss", Some(&json!({ "id": id, "undo": undo })))?;
    let sentence = if undo { format!("Restored {id}.\n") } else { format!("Dismissed {id}.\n") };
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

pub fn snooze_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("Expected one item id. Try: for-you snooze <id> [--hours 24] [--undo] (list ids: for-you --json)"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let hours = match ctx.parsed.string("hours") {
        None => crate::for_you::DEFAULT_SNOOZE_HOURS,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(h) if h.is_finite() && (1.0..=crate::for_you::MAX_SNOOZE_HOURS).contains(&h) => h,
            _ => return Err(CliError::usage("--hours must be a number between 1 and 720. Try: for-you snooze <id> --hours 24")),
        },
    };
    let payload = if undo { json!({ "id": id, "undo": true }) } else { json!({ "id": id, "hours": hours }) };
    let body = ctx.request("POST", "/api/for-you/snooze", Some(&payload))?;
    let sentence = if undo {
        format!("Unsnoozed {id}.\n")
    } else if hours.fract() == 0.0 {
        format!("Snoozed {id} for {}h.\n", hours as u64)
    } else {
        format!("Snoozed {id} for {hours}h.\n")
    };
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}
