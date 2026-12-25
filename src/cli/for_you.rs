//! Top-level `for-you` feed commands: `list`, `add`, `open`, `done`, `act`, `undo`, `log`, `dismiss`, `snooze`.
use super::output::Rendered;
use super::{CliError, Context, EXIT_NOT_FOUND, EXIT_SUCCESS};
use crate::for_you::OpenTarget;
use serde_json::{Map, Value, json};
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

fn resolve_system_opener(env: &crate::env::Env) -> Result<(String, PathBuf), CliError> {
    #[cfg(target_os = "macos")]
    {
        if let Some(found) = crate::env::which("open", env) {
            return Ok(("/usr/bin/open".to_string(), found));
        }
        let fallback = PathBuf::from("/usr/bin/open");
        if fallback.is_file() {
            Ok(("/usr/bin/open".to_string(), fallback))
        } else {
            Err(CliError::failure("Cannot find `/usr/bin/open` on this machine."))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::env::which("xdg-open", env)
            .map(|found| ("xdg-open".to_string(), found))
            .ok_or_else(|| CliError::failure("Cannot find `xdg-open` on PATH."))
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
    let (label, resolved, args): (String, PathBuf, Vec<String>) = match &target {
        OpenTarget::App { app, id: open_id } => {
            let resolved = crate::env::which(app, ctx.runtime.env).ok_or_else(|| CliError::failure(format!("Cannot find `{app}` on PATH.")))?;
            (app.clone(), resolved, vec!["open".to_string(), open_id.clone()])
        }
        OpenTarget::Url(url) => {
            let (label, resolved) = resolve_system_opener(ctx.runtime.env)?;
            (label, resolved, vec![url.clone()])
        }
        OpenTarget::File(raw_path) => {
            let docs = crate::xdg::documents_dir(ctx.runtime.env, ctx.runtime.home);
            let canonical_docs =
                std::fs::canonicalize(&docs).map_err(|err| CliError::failure(format!("Cannot inspect Documents directory: {err}")))?;
            let canonical_file =
                std::fs::canonicalize(Path::new(raw_path)).map_err(|err| CliError::failure(format!("Cannot open {raw_path}: {err}")))?;
            if !canonical_file.starts_with(&canonical_docs) || !canonical_file.is_file() {
                return Err(CliError::failure("Refusing to open a file outside the Documents directory."));
            }
            let (label, resolved) = resolve_system_opener(ctx.runtime.env)?;
            (label, resolved, vec![canonical_file.to_string_lossy().into_owned()])
        }
    };
    Command::new(resolved)
        .args(&args)
        .env_clear()
        .envs(ctx.runtime.env.iter())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| CliError::failure(format!("Failed to launch {label}: {err}")))?;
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
