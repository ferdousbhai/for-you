//! `for-you wait`: generalizable "waiting for X, when X happens do Y" CLI commands.
use super::output::Rendered;
use super::{CliError, Context, EXIT_SUCCESS};
use serde_json::{Map, Value, json};
use std::time::Duration;

const TEST_TIMEOUT: Duration = Duration::from_secs(120);

pub fn wait_command(ctx: &mut Context) -> Result<i32, CliError> {
    let pos = ctx.parsed.positionals.clone();
    let (before_dd, after_dd) = match ctx.parsed.dash_dash_at {
        Some(idx) => (&pos[..idx], &pos[idx..]),
        None => (pos.as_slice(), &[][..]),
    };
    match before_dd.first().map(String::as_str) {
        None | Some("list") => Err(CliError::usage(
            "Read wait rules directly from SQLite: Try: sqlite3 -readonly -json ~/.local/share/for-you/state.sqlite \"SELECT id, status, when_cond, repeat, fire_count, expires_at FROM waits\" (or `for-you wait add|remove|test`)",
        )),
        Some("add") => add_wait(ctx, &before_dd[1..], after_dd),
        Some("remove") => remove_wait(ctx, &before_dd[1..], after_dd),
        Some("test") => test_wait(ctx, &before_dd[1..], after_dd),
        Some("cancel" | "rm" | "delete") => {
            let id = before_dd.get(1).map(String::as_str).unwrap_or("<id>");
            Err(CliError::usage(format!("Use `for-you wait remove {id}` (supports --undo to re-arm).")))
        }
        Some(other) => Err(CliError::usage(format!("Unknown subcommand \"{other}\" for `for-you wait`. Try: for-you wait <add|remove|test>"))),
    }
}

fn add_wait(ctx: &mut Context, rest: &[String], trailing_cmd: &[String]) -> Result<i32, CliError> {
    let when = rest.join(" ").trim().to_string();
    if when.is_empty() {
        return Err(CliError::usage(
            "Missing condition. Try: for-you wait add \"<when X happens>\" --do \"<do Y>\" [--source hey,gmail] [--match keyword]",
        ));
    }
    let do_prompt = ctx.parsed.string("do").map(str::to_string);
    if do_prompt.is_none() && trailing_cmd.is_empty() {
        return Err(CliError::usage("Missing action Y. Pass --do \"<task prompt>\" [--agent agy|claude|codex|ghost] or -- <command> [args...]."));
    }
    if do_prompt.is_some() && !trailing_cmd.is_empty() {
        return Err(CliError::usage("Pass either --do \"<prompt>\" or -- <command> [args...], not both."));
    }

    let mut payload = Map::new();
    payload.insert("when".into(), Value::String(when));
    if let Some(prompt) = do_prompt {
        payload.insert("do".into(), Value::String(prompt));
    }
    if !trailing_cmd.is_empty() {
        payload.insert("command".into(), json!(trailing_cmd));
    }
    for (flag, key) in [("id", "id"), ("agent", "agent"), ("model", "model"), ("cwd", "cwd")] {
        if let Some(val) = ctx.parsed.string(flag) {
            payload.insert(key.into(), Value::String(val.to_string()));
        }
    }
    let sources: Vec<String> =
        ctx.parsed.strings("source").into_iter().flat_map(|s| s.split(',')).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if !sources.is_empty() {
        payload.insert("sources".into(), json!(sources));
    }
    let match_terms: Vec<String> =
        ctx.parsed.strings("match").into_iter().flat_map(|s| s.split(',')).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if !match_terms.is_empty() {
        payload.insert("match".into(), json!(match_terms));
    }
    if let Some(raw_conf) = ctx.parsed.string("confidence") {
        let parsed: f64 = raw_conf.parse().map_err(|_| CliError::usage("--confidence must be a number between 0.50 and 1.00 (e.g. 0.90)."))?;
        payload.insert("minConfidence".into(), json!(parsed));
    }
    if let Some(raw_exp) = ctx.parsed.string("expires") {
        let parsed: f64 = raw_exp
            .parse()
            .ok()
            .filter(|d: &f64| d.is_finite() && *d > 0.0 && *d <= crate::wait::MAX_EXPIRES_DAYS)
            .ok_or_else(|| CliError::usage("--expires must be a number of days between 1 and 365 (e.g. --expires 30)."))?;
        payload.insert("expiresDays".into(), json!(parsed));
    }
    if ctx.parsed.boolean("repeat") {
        payload.insert("repeat".into(), Value::Bool(true));
    }
    if ctx.parsed.boolean("include-existing") {
        payload.insert("includeExisting".into(), Value::Bool(true));
    }

    let body = ctx.request("POST", "/api/waits", Some(&Value::Object(payload)))?;
    let wait = &body["wait"];
    let id = wait["id"].as_str().unwrap_or("");
    let checked = wait["checkedCount"].as_u64().unwrap_or(0);
    let exp = wait["expiresAt"].as_i64().map(|ms| format!(", expires {}", &crate::clock::iso(ms)[..10])).unwrap_or_default();
    ctx.emit(&body, || {
        let baseline = if checked > 0 {
            format!(" (ignoring {checked} existing items{exp})")
        } else if !exp.is_empty() {
            format!(" ({})", exp.trim_start_matches(", "))
        } else {
            String::new()
        };
        Rendered::Both { human: format!("Armed wait {id}{baseline}. Remove: for-you wait remove {id}\n"), quiet: format!("{id}\n") }
    });
    Ok(EXIT_SUCCESS)
}

fn remove_wait(ctx: &mut Context, rest: &[String], trailing: &[String]) -> Result<i32, CliError> {
    if rest.len() != 1 || !trailing.is_empty() {
        return Err(CliError::usage("Expected one wait id. Try: for-you wait remove <id> [--undo]"));
    }
    let id = rest[0].clone();
    let undo = ctx.parsed.boolean("undo");
    let payload = if undo { json!({ "id": id, "undo": true }) } else { json!({ "id": id }) };
    let body = ctx.request("POST", "/api/waits/remove", Some(&payload))?;
    ctx.emit(&body, || {
        let msg = if undo { format!("Re-armed wait {id}.\n") } else { format!("Cancelled wait {id}. Undo: for-you wait remove {id} --undo\n") };
        Rendered::Secondary(msg)
    });
    Ok(EXIT_SUCCESS)
}

fn test_wait(ctx: &mut Context, rest: &[String], trailing: &[String]) -> Result<i32, CliError> {
    if rest.len() != 1 || !trailing.is_empty() {
        return Err(CliError::usage("Expected one wait id. Try: for-you wait test <id>"));
    }
    let id = rest[0].clone();
    let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { TEST_TIMEOUT } else { ctx.timeout };
    let body = ctx.client()?.request("POST", "/api/waits/test", Some(&json!({ "id": id })), Some(timeout))?;
    let evaluated = body["evaluated"].as_u64().unwrap_or(0);
    let matches = body["matches"].as_array().cloned().unwrap_or_default();
    ctx.emit(&body, || {
        if evaluated == 0 {
            return Rendered::Both { human: format!("No current items matched the prefilter for {id}.\n"), quiet: String::new() };
        }
        let mut lines = vec![format!("Dry run for {id} ({evaluated} candidate(s) evaluated):")];
        for m in &matches {
            let fire = if m["wouldFire"].as_bool().unwrap_or(false) { "WOULD FIRE" } else { "skip" };
            let conf = m["confidence"].as_f64().unwrap_or(0.0) * 100.0;
            let risk = m["falseTriggerRisk"].as_f64().unwrap_or(1.0) * 100.0;
            let src = m["item"]["source"].as_str().unwrap_or("");
            let title = m["item"]["title"].as_str().unwrap_or("");
            let seen = if m["alreadyFired"].as_bool().unwrap_or(false) {
                " [already fired]"
            } else if m["alreadyChecked"].as_bool().unwrap_or(false) {
                " [baseline/checked]"
            } else {
                ""
            };
            lines.push(format!("  [{fire}] match={conf:.0}% risk={risk:.0}% · {src}: {title}{seen}"));
        }
        let text = format!("{}\n", lines.join("\n"));
        Rendered::Both { human: text.clone(), quiet: text }
    });
    Ok(EXIT_SUCCESS)
}
