//! Top-level `for-you` feed commands: `list`, `add`, `open`, `done`, `act`, `undo`, `log`, `dismiss`, `snooze`.
use super::output::Rendered;
use super::{CliError, Context, EXIT_NOT_FOUND, EXIT_SUCCESS};
use crate::for_you::OpenTarget;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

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

fn reject_flags(ctx: &Context, flags: &[&str], where_used: &str) -> Result<(), CliError> {
    for flag in flags {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `{where_used}`.")));
        }
    }
    Ok(())
}

pub fn list_command(ctx: &mut Context) -> Result<i32, CliError> {
    reject_flags(ctx, &["undo", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you")?;
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage("for-you list takes no positional arguments."));
    }
    let refresh = ctx.parsed.boolean("refresh");
    let body = if refresh {
        let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { REFRESH_TIMEOUT } else { ctx.timeout };
        ctx.client()?.request("POST", "/api/for-you/refresh", Some(&json!({})), Some(timeout))?
    } else {
        ctx.request("GET", "/api/for-you", None)?
    };
    let items = body["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let snoozed = body["snoozed"].as_array().map(Vec::as_slice).unwrap_or_default();
    let filtered = body["filtered"].as_bool().unwrap_or(false);
    let filtered_count = body["filteredCount"].as_u64().unwrap_or(0);
    ctx.emit(&body, || {
        if items.is_empty() {
            let mut notes = Vec::new();
            if filtered_count > 0 {
                notes.push(format!("{filtered_count} lower-priority items filtered"));
            }
            if !snoozed.is_empty() {
                notes.push(format!("{} snoozed", snoozed.len()));
            }
            let human = if !filtered && notes.is_empty() {
                "Nothing in For you. Run `for-you setup` to set up the local decision model (or Google API) and connect your apps.\n".to_string()
            } else if !notes.is_empty() {
                format!("Nothing urgent in For you ({}).\n", notes.join(", "))
            } else {
                "Nothing in For you.\n".to_string()
            };
            return Rendered::Both { human, quiet: String::new() };
        }
        let mut lines: Vec<String> = items.iter().map(format_item_line).collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if filtered_count > 0 {
            lines.push(format!("and {filtered_count} lower-priority items filtered"));
        }
        if !snoozed.is_empty() {
            lines.push(format!("and {} snoozed (`for-you snooze --undo <id>`)", snoozed.len()));
        }
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

pub fn add_command(ctx: &mut Context) -> Result<i32, CliError> {
    reject_flags(ctx, &["refresh", "undo", "hours"], "for-you add")?;
    let title = ctx.parsed.positionals.join(" ").trim().to_string();
    if title.is_empty() {
        return Err(CliError::usage(
            "for-you add <title> [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>] [--kind <kind>] [--id <id>]",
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
    reject_flags(ctx, &["refresh", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you done")?;
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("for-you done <id> [--undo]"));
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
    reject_flags(ctx, &["refresh", "undo", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you act")?;
    if ctx.parsed.positionals.len() != 2 {
        return Err(CliError::usage("for-you act <id> <archive|spam|trash|block>"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let action = ctx.parsed.positionals[1].clone();
    if !crate::config::SOURCE_ACTIONS.contains(&action.as_str()) {
        return Err(CliError::usage("for-you act <id> <archive|spam|trash|block>"));
    }
    let body = ctx.request("POST", "/api/for-you/act", Some(&json!({ "id": id, "action": action })))?;
    let entry_id = body["entry"]["id"].as_str().unwrap_or("");
    ctx.emit(&body, || Rendered::Secondary(format!("Ran {action} on {id} ({entry_id}).\n")));
    Ok(EXIT_SUCCESS)
}

pub fn undo_command(ctx: &mut Context) -> Result<i32, CliError> {
    reject_flags(ctx, &["refresh", "undo", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you undo")?;
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("for-you undo <action-id>"));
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
    reject_flags(ctx, &["refresh", "undo", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you log")?;
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage("for-you log [--json] [-q]"));
    }
    let body = ctx.request("GET", "/api/for-you/actions", None)?;
    let actions = body["actions"].as_array().map(Vec::as_slice).unwrap_or_default();
    ctx.emit(&body, || {
        if actions.is_empty() {
            return Rendered::Both { human: "No For you actions logged.\n".to_string(), quiet: String::new() };
        }
        let lines: Vec<String> = actions.iter().map(format_action_line).collect();
        let text = format!("{}\n", lines.join("\n"));
        Rendered::Both { human: text.clone(), quiet: text }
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
    reject_flags(ctx, &["refresh", "undo", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you open")?;
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("for-you open <id>"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let feed = ctx.request("GET", "/api/for-you", None)?;
    let Some(item) = feed["items"].as_array().and_then(|items| items.iter().find(|entry| entry["id"].as_str() == Some(id.as_str()))) else {
        return Err(CliError { exit_code: EXIT_NOT_FOUND, message: format!("No For you item matches {id}.") });
    };
    let Some(target) = item.get("open").and_then(OpenTarget::from_json) else {
        return Err(CliError::failure(format!("Item {id} has no local opener.")));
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
    reject_flags(ctx, &["refresh", "hours", "source", "from", "snippet", "kind", "id", "url"], "for-you dismiss")?;
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("for-you dismiss <id> [--undo]"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let body = ctx.request("POST", "/api/for-you/dismiss", Some(&json!({ "id": id, "undo": undo })))?;
    let sentence = if undo { format!("Restored {id}.\n") } else { format!("Dismissed {id}.\n") };
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

pub fn snooze_command(ctx: &mut Context) -> Result<i32, CliError> {
    reject_flags(ctx, &["refresh", "source", "from", "snippet", "kind", "id", "url"], "for-you snooze")?;
    if ctx.parsed.positionals.len() != 1 {
        return Err(CliError::usage("for-you snooze <id> [--hours <n>] [--undo]"));
    }
    let id = ctx.parsed.positionals[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let hours = match ctx.parsed.string("hours") {
        None => crate::for_you::DEFAULT_SNOOZE_HOURS,
        Some(raw) => match raw.trim().parse::<f64>() {
            Ok(h) if h.is_finite() && (1.0..=crate::for_you::MAX_SNOOZE_HOURS).contains(&h) => h,
            _ => return Err(CliError::usage("--hours must be a number between 1 and 720.")),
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
