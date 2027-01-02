//! `for-you learn`: inspect status, consolidate personal For you judgments (`--now`),
//! save a SummonGhost key (`--key <sg_live_...>`), or roll back in `<1 s` (`--undo`).
use super::output::Rendered;
use super::{CliError, Context, EXIT_SUCCESS};
use crate::learn;
use serde_json::{Value, json};

pub fn learn_command(ctx: &mut Context) -> Result<i32, CliError> {
    let pos: Vec<&str> = ctx.parsed.positionals.iter().map(String::as_str).collect();
    let mut undo = ctx.parsed.boolean("undo");
    match pos.as_slice() {
        [] => {}
        ["undo"] => undo = true,
        [other, ..] => {
            return Err(CliError::usage(format!(
                "for-you learn does not know \"{other}\". Try: for-you learn, for-you learn --now, or for-you learn --undo"
            )));
        }
    }

    let now = ctx.parsed.boolean("now");
    let force = ctx.parsed.boolean("force");
    let key_arg = ctx.parsed.string("key").map(str::to_string);

    if now && undo {
        return Err(CliError::usage("Use either --now or --undo, not both."));
    }
    if undo && (force || key_arg.is_some()) {
        return Err(CliError::usage("--force and --key cannot be combined with --undo."));
    }
    if force && !now {
        return Err(CliError::usage("--force requires `for-you learn --now`."));
    }

    if let Some(raw_key) = key_arg {
        let saved_path = learn::save_summonghost_key(ctx.runtime.env, ctx.runtime.home, &raw_key).map_err(CliError::usage)?;
        if !now {
            let body = json!({
                "ok": true,
                "configured": true,
                "keyPath": saved_path.display().to_string(),
            });
            ctx.emit(&body, || Rendered::Secondary(format!("Saved SummonGhost key to {} (mode 0600).\n", saved_path.display())));
            return Ok(EXIT_SUCCESS);
        }
    }

    if undo {
        let body = learn::run_learn_undo(ctx.runtime.env, ctx.runtime.home).map_err(CliError::failure)?;
        let active_after = body["activeRunId"].as_str().filter(|s| !s.is_empty());
        let line = match active_after {
            Some(id) => format!("Restored previous For you memory ({id}).\n"),
            None => "Restored default For you memory.\n".to_string(),
        };
        ctx.emit(&body, || Rendered::Secondary(line));
        return Ok(EXIT_SUCCESS);
    }

    if now {
        let body = learn::run_learn_now(ctx.runtime.env, ctx.runtime.home, force).map_err(CliError::failure)?;
        let before = body["scoreBefore"].as_u64().unwrap_or(0);
        let after = body["scoreAfter"].as_u64().unwrap_or(0);
        let total = body["examTotal"].as_u64().unwrap_or(0);
        let delta = after.saturating_sub(before);
        let mut text = if total > 0 && delta > 0 {
            format!("Updated For you · {after}/{total} on your recent calls (+{delta})\n")
        } else if total > 0 {
            format!("Updated For you · {after}/{total} on your recent calls\n")
        } else {
            "Updated For you.\n".to_string()
        };
        if let Some(receipts) = body["receipts"].as_array() {
            for r in receipts.iter().filter_map(Value::as_str) {
                text.push_str(&format!("  - {r}\n"));
            }
        }
        ctx.emit(&body, || Rendered::Both { human: text, quiet: format!("{}\n", body["runId"].as_str().unwrap_or("")) });
        return Ok(EXIT_SUCCESS);
    }

    let body = learn::learn_status(ctx.runtime.env, ctx.runtime.home).map_err(CliError::failure)?;
    ctx.emit(&body, || {
        let pending = body["pendingOverrides"].as_u64().unwrap_or(0);
        let min_ov = body["minOverrides"].as_u64().unwrap_or(25);
        let mut out = String::new();
        if let Some(active) = body["active"].as_object() {
            let before = active.get("score_before").and_then(Value::as_u64).unwrap_or(0);
            let after = active.get("score_after").and_then(Value::as_u64).unwrap_or(0);
            let total = active.get("exam_total").and_then(Value::as_u64).unwrap_or(0);
            let delta = after.saturating_sub(before);
            if total > 0 && delta > 0 {
                out.push_str(&format!("For you memory: updated · {after}/{total} on your recent calls (+{delta})\n"));
            } else if total > 0 {
                out.push_str(&format!("For you memory: updated · {after}/{total} on your recent calls\n"));
            } else {
                out.push_str("For you memory: updated\n");
            }
            if let Some(receipts) = active.get("receipts").and_then(Value::as_array) {
                for r in receipts.iter().filter_map(Value::as_str) {
                    out.push_str(&format!("  - {r}\n"));
                }
            }
            if pending >= min_ov {
                out.push_str(&format!("{pending} new calls ready — run `for-you learn --now`.\n"));
            } else {
                out.push_str(&format!("{pending}/{min_ov} new calls toward next update.\n"));
            }
        } else if pending >= min_ov {
            out.push_str(&format!("For you memory: {pending} calls ready — run `for-you learn --now`.\n"));
        } else {
            out.push_str(&format!("For you memory: {pending}/{min_ov} calls learned toward your first update.\n"));
        }
        Rendered::Both { human: out, quiet: format!("{pending}\n") }
    });
    Ok(EXIT_SUCCESS)
}
