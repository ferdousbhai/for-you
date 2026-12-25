//! `for-you decide`: choose or inspect the decision model (`for-you decide model ...`),
//! classify one JSON item or a batch (`POST /api/decide`), and audit or export
//! owner overrides + Google teacher targets for updating the local decision model.
use super::common::{read_argument_json, stdin_text};
use super::output::{Rendered, table};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::abort::Abort;
use crate::decision::{DecisionItem, DecisionRequest};
use crate::decision_client::DecisionClient;
use crate::for_you::{CachedScore, DecisionAuditEntry, ambient_questions, parse_ambient_score};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

fn format_context(tokens: Option<u64>) -> String {
    match tokens {
        Some(n) if n >= 1_000_000 => format!("{}M", n / 1_000_000),
        Some(n) if n >= 1_000 => format!("{}k", n / 1_000),
        Some(n) => n.to_string(),
        None => "—".to_string(),
    }
}

fn line_and_version(name: &str) -> (String, Vec<u64>) {
    let mut words: Vec<&str> = name.split('-').collect();
    let digits = |word: &str, count: usize| word.len() == count && word.bytes().all(|b| b.is_ascii_digit());
    if words.len() > 1 && words.last().is_some_and(|last| digits(last, 8)) {
        words.pop();
    } else if words.len() > 3 && digits(words[words.len() - 3], 4) && digits(words[words.len() - 2], 2) && digits(words[words.len() - 1], 2) {
        words.truncate(words.len() - 3);
    }
    let numeric = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let version = words.iter().filter(|word| numeric(word)).flat_map(|word| word.split('.')).filter_map(|part| part.parse().ok()).collect();
    (words.iter().filter(|word| !numeric(word)).copied().collect::<Vec<_>>().join("-"), version)
}

fn latest_versions(models: &[(String, String)]) -> Vec<(String, String)> {
    let mut best: HashMap<(String, String), (Vec<u64>, usize)> = HashMap::with_capacity(models.len());
    for (at, (provider, model)) in models.iter().enumerate() {
        let (line, version) = line_and_version(model);
        match best.entry((provider.clone(), line)) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (holds, kept) = entry.get_mut();
                if version > *holds || (version == *holds && model.len() < models[*kept].1.len()) {
                    *holds = version;
                    *kept = at;
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((version, at));
            }
        }
    }
    let mut kept: Vec<usize> = best.into_values().map(|(_, at)| at).collect();
    kept.sort_unstable();
    kept.into_iter().map(|at| models[at].clone()).collect()
}

/// Default cloud teacher model used by `for-you decide audit --teacher`.
const DEFAULT_TEACHER_MODEL: &str = "google/gemini-decision-2";
/// Default stratified sample size for `--teacher`.
const DEFAULT_AUDIT_SAMPLE: usize = 40;

/// Target item chunk size per HTTP `POST /api/decide` call when streaming large batches
/// (also bounded dynamically by `MAX_DECIDE_BODY_BYTES`).
const BATCH_CHUNK: usize = 100;
/// Generous HTTP wait for local decision-model batches.
const DECIDE_TIMEOUT: Duration = Duration::from_secs(300);
/// Cap on stdin read for one CLI invocation (16 MiB).
const MAX_STDIN_BYTES: u64 = 16 * 1_048_576;

/// Split `items` into chunks that fit both `max_items` and `max_body_bytes` (including serialized `questions`).
fn chunk_batch_items(items: &[Value], questions: &Map<String, Value>, max_items: usize, max_body_bytes: usize) -> Result<Vec<Vec<Value>>, String> {
    let questions_bytes = serde_json::to_string(&Value::Object(questions.clone())).map_err(|e| format!("Failed to encode questions: {e}"))?.len();
    let base_bytes = r#"{"items":[],"questions":}"#.len() + questions_bytes;
    let mut chunks: Vec<Vec<Value>> = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    let mut current_bytes = base_bytes;
    for (idx, item) in items.iter().enumerate() {
        let item_bytes = serde_json::to_string(item).map_err(|e| format!("Failed to encode item {idx}: {e}"))?.len();
        if base_bytes + item_bytes > max_body_bytes {
            return Err(format!("Batch item {idx} exceeds the {max_body_bytes}-byte /api/decide request body limit."));
        }
        let comma = usize::from(!current.is_empty());
        if !current.is_empty() && (current.len() >= max_items || current_bytes + comma + item_bytes > max_body_bytes) {
            chunks.push(std::mem::take(&mut current));
            current_bytes = base_bytes;
        }
        let comma = usize::from(!current.is_empty());
        current_bytes += comma + item_bytes;
        current.push(item.clone());
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

/// One sentence describing the configured decision model, matching `commands::answers`.
pub(crate) fn decision_summary(model: &Value, machine: Option<&str>) -> String {
    let place = machine.unwrap_or("this machine");
    match (model["where"].as_str(), model["name"].as_str()) {
        (Some("cloud"), name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A cloud decision model");
            format!("{shown} classifies decisions, a cloud model: data sent to `for-you decide` leaves {place}.")
        }
        _ if *model == Value::Bool(false) => {
            format!(
                "No decision model on {place}: run `omarchy models use ghost-decision-0.8b` (`for-you setup --decision local`) or use cloud `google/gemini-decision-2` (`for-you setup --decision google`)."
            )
        }
        (_, name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A decision model");
            format!("{shown} classifies decisions, on {place}.")
        }
    }
}

fn list_decision_models(ctx: &mut Context, search: &[String]) -> Result<i32, CliError> {
    if let Some(machine) = ctx.client()?.machine() {
        return Err(CliError::usage(format!("The decision models are on {machine}: run this there.")));
    }
    let listed = crate::decision_client::list_decision_models(ctx.runtime.env, ctx.runtime.home, search);
    let pairs: Vec<(String, String)> = listed.iter().map(|entry| (entry.provider.clone(), entry.model.clone())).collect();
    let models: Vec<Value> = listed
        .iter()
        .map(|entry| {
            json!({
                "provider": entry.provider,
                "model": entry.model,
                "local": entry.local,
                "api": entry.api,
                "context": entry.context,
            })
        })
        .collect();
    let latest: Vec<Value> = latest_versions(&pairs).into_iter().map(|(provider, model)| json!({ "provider": provider, "model": model })).collect();
    ctx.emit(&json!({ "models": models, "latest": latest }), || {
        if listed.is_empty() {
            return Rendered::Both {
                human: "No decision models found. Run `omarchy models use ghost-decision-0.8b` (`for-you setup --decision local`), set `LLAMA_DECISION_BASE_URL`, or configure `GEMINI_API_KEY` / `~/.config/for-you/gemini-api-key` for cloud `google/gemini-decision-2`.\n".to_string(),
                quiet: String::new(),
            };
        }
        let rows: Vec<Vec<String>> = listed
            .iter()
            .map(|entry| {
                let kind = if entry.local { "local" } else { "cloud" };
                vec![entry.provider.clone(), entry.model.clone(), kind.to_string(), format_context(entry.context)]
            })
            .collect();
        let quiet: String = listed.iter().map(|entry| format!("{}/{}\n", entry.provider, entry.model)).collect();
        Rendered::Both { human: format!("{}\n", table(&rows, Some(&["PROVIDER", "MODEL", "WHERE", "CONTEXT"]))), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn decision_model_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in [
        "batch",
        "bool",
        "question",
        "choice",
        "score",
        "true",
        "false",
        "spec",
        "state",
        "teacher",
        "teacher-model",
        "sample",
        "source",
        "clear",
        "redact",
        "export",
        "overrides-only",
    ] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `for-you decide model`.")));
        }
    }
    let rest = &ctx.parsed.positionals[1..];
    if rest.first().map(String::as_str) == Some("list") {
        let search = rest[1..].to_vec();
        return list_decision_models(ctx, &search);
    }
    if rest.len() > 1 {
        return Err(CliError::usage("for-you decide model takes at most one model argument, or `list [search...]`."));
    }
    let chosen = rest.first().cloned();
    let body = match chosen.as_deref() {
        None => json!({ "decisionModel": ctx.request("GET", "/api/config", None)?.get("decisionModel").cloned().unwrap_or(Value::Bool(false)) }),
        Some("local") => ctx.request("PUT", "/api/decision-model", Some(&json!({ "model": "local" })))?,
        Some(said) if crate::config::decision_model_choice(said).is_some_and(|named| named.is_some()) => {
            ctx.request("PUT", "/api/decision-model", Some(&json!({ "model": said })))?
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "for-you decide model does not know \"{other}\". Try: for-you decide model list (or `for-you decide model local` / `google/gemini-decision-2`)"
            )));
        }
    };
    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", decision_summary(&body["decisionModel"], machine.as_deref()));
    ctx.emit(&body, || match chosen {
        Some(_) => Rendered::Secondary(sentence),
        None => Rendered::Both { human: sentence, quiet: format!("{}\n", body["decisionModel"]["where"].as_str().unwrap_or("none")) },
    });
    Ok(EXIT_SUCCESS)
}

#[derive(Default)]
struct SourceAuditStats {
    total: usize,
    kept: usize,
    filtered: usize,
    auto_acted: usize,
    undone: usize,
    dismissed: usize,
    done: usize,
    manual: usize,
    borderline: usize,
}

fn is_borderline(entry: &DecisionAuditEntry) -> bool {
    (0.35..=0.65).contains(&entry.keep)
}

fn is_owner_correction(entry: &DecisionAuditEntry) -> bool {
    entry.outcome.as_deref() == Some("undone") || (entry.kept && matches!(entry.outcome.as_deref(), Some(o) if o != "done"))
}

/// Pick a stratified sample prioritizing undone auto-actions, dismissed kept items, borderline scores,
/// filtered/auto-acted items (to catch silent false negatives), then remaining kept items.
fn stratified_audit_sample(entries: &[DecisionAuditEntry], limit: usize) -> Vec<DecisionAuditEntry> {
    let eligible: Vec<&DecisionAuditEntry> = entries.iter().filter(|e| e.state.is_object()).collect();
    if eligible.len() <= limit {
        return eligible.into_iter().cloned().collect();
    }
    let mut picked = Vec::with_capacity(limit);
    let mut seen = HashSet::with_capacity(limit);
    let mut take_matching = |pred: &dyn Fn(&DecisionAuditEntry) -> bool, cap: usize| {
        let mut added = 0usize;
        for entry in &eligible {
            if picked.len() >= limit || added >= cap {
                break;
            }
            if pred(entry) && seen.insert(entry.fingerprint.clone()) {
                picked.push((*entry).clone());
                added += 1;
            }
        }
    };
    let hidden_cap = (limit / 2).max(1);
    let borderline_cap = (limit / 3).max(1);
    take_matching(&|e| e.outcome.as_deref() == Some("undone"), limit);
    take_matching(&|e| e.kept && matches!(e.outcome.as_deref(), Some(o) if o != "done"), limit);
    take_matching(&is_borderline, borderline_cap);
    take_matching(&|e| !e.kept || e.auto_action.is_some(), hidden_cap);
    take_matching(&|_| true, limit);
    picked
}

fn truncate_cell(raw: &str, max: usize) -> String {
    let clean: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        let head: String = clean.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Convert a `DecisionAuditEntry` (plus optional teacher score from Google's decision model)
/// into a training-ready target object compatible with `training/train.py`.
/// Explicit owner overrides (`undone`, `dismissed`, `manual_*`) always take precedence over teacher targets.
fn training_targets_for(entry: &DecisionAuditEntry, teacher: Option<&CachedScore>) -> Option<(Value, &'static str)> {
    let action_probs = |chosen: &str| {
        let mut m = Map::new();
        for a in ["handle", "fyi", "dismiss", "archive", "junk"] {
            m.insert(a.to_string(), json!(if a == chosen { 0.92 } else { 0.02 }));
        }
        Value::Object(m)
    };
    let bool_target = |p: f64| json!({ "type": "bool", "probability": p });
    let score_target = |s: f64| json!({ "type": "score", "score": s });
    let choice_target = |c: &str| json!({ "type": "choice", "choice": c, "probabilities": action_probs(c) });

    match entry.outcome.as_deref() {
        Some("undone") => Some((
            json!({
                "needs_attention": bool_target(0.90),
                "action": choice_target("handle"),
                "auto_clear": bool_target(0.02),
                "loss_risk": bool_target(0.95),
                "block_sender": bool_target(0.01),
                "priority": score_target(2.8),
            }),
            "owner_override",
        )),
        Some("dismissed") => Some((
            json!({
                "needs_attention": bool_target(0.05),
                "action": choice_target("dismiss"),
                "auto_clear": bool_target(0.05),
                "loss_risk": bool_target(0.85),
                "block_sender": bool_target(0.01),
                "priority": score_target(0.5),
            }),
            "owner_override",
        )),
        Some("manual_archive") => Some((
            json!({
                "needs_attention": bool_target(0.05),
                "action": choice_target("archive"),
                "auto_clear": bool_target(0.92),
                "loss_risk": bool_target(0.04),
                "block_sender": bool_target(0.01),
                "priority": score_target(0.3),
            }),
            "owner_override",
        )),
        Some("manual_spam" | "manual_trash" | "manual_block") => {
            let is_block = entry.outcome.as_deref() == Some("manual_block");
            Some((
                json!({
                    "needs_attention": bool_target(0.02),
                    "action": choice_target("junk"),
                    "auto_clear": bool_target(0.95),
                    "loss_risk": bool_target(0.02),
                    "block_sender": bool_target(if is_block { 0.92 } else { 0.25 }),
                    "priority": score_target(0.1),
                }),
                "owner_override",
            ))
        }
        _ => teacher.map(|t| {
            let action = match t.action.as_str() {
                "block" | "spam" => "junk",
                other => other,
            };
            (
                json!({
                    "needs_attention": bool_target(t.keep),
                    "action": choice_target(action),
                    "auto_clear": bool_target(t.auto_clear.unwrap_or(0.05)),
                    "loss_risk": bool_target(t.safety_risk),
                    "block_sender": bool_target(t.block_prob),
                    "priority": score_target(t.priority),
                }),
                "teacher",
            )
        }),
    }
}

fn export_training_shard(
    path: &Path,
    entries: &[DecisionAuditEntry],
    teacher_scores: &HashMap<String, CachedScore>,
    overrides_only: bool,
) -> Result<(usize, usize, usize), String> {
    let mut lines = Vec::new();
    let mut overrides = 0usize;
    let mut teacher_only = 0usize;
    for entry in entries {
        if !entry.state.is_object() {
            continue;
        }
        if overrides_only && !is_owner_correction(entry) {
            continue;
        }
        let teacher = teacher_scores.get(&entry.fingerprint);
        let Some((targets, label_source)) = training_targets_for(entry, teacher) else { continue };
        if label_source == "owner_override" {
            overrides += 1;
        } else {
            teacher_only += 1;
        }
        let row = json!({
            "id": format!("audit:{}", &entry.fingerprint[..12.min(entry.fingerprint.len())]),
            "task": "ambient",
            "source": entry.source,
            "kind": entry.kind,
            "label_source": label_source,
            "owner_outcome": entry.outcome,
            "state": entry.state,
            "targets": targets,
        });
        lines.push(row.to_string());
    }
    let body = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    crate::private_file::write_text_atomic(path, &body).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    Ok((lines.len(), overrides, teacher_only))
}

fn decision_audit_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["batch", "bool", "question", "choice", "score", "true", "false", "spec", "state"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `for-you decide audit`.")));
        }
    }
    if ctx.parsed.positionals.len() > 1 {
        return Err(CliError::usage("for-you decide audit takes no extra arguments."));
    }
    if ctx.parsed.boolean("clear") {
        let body = ctx.request("DELETE", "/api/decide/audit", None)?;
        let cleared = body["cleared"].as_u64().unwrap_or(0);
        ctx.emit(&body, || Rendered::Both { human: format!("Cleared {cleared} local decision-audit entries.\n"), quiet: format!("{cleared}\n") });
        return Ok(EXIT_SUCCESS);
    }

    let source_filter = ctx.parsed.string("source").map(str::to_string);
    let redact = ctx.parsed.boolean("redact");
    let export_path = ctx.parsed.string("export").map(str::to_string);
    let overrides_only = ctx.parsed.boolean("overrides-only");
    let run_teacher = ctx.parsed.boolean("teacher") || ctx.parsed.string("teacher-model").is_some();
    let teacher_model = ctx.parsed.string("teacher-model").unwrap_or(DEFAULT_TEACHER_MODEL).to_string();
    let sample_limit = match ctx.parsed.number("sample")? {
        Some(0) => return Err(CliError::usage("--sample must be at least 1.")),
        Some(n) => n as usize,
        None => DEFAULT_AUDIT_SAMPLE,
    };
    if run_teacher && crate::config::decision_model_choice(&teacher_model).is_none_or(|m| m.is_none()) {
        return Err(CliError::usage(format!(
            "Invalid --teacher-model \"{teacher_model}\"; expected <provider>/<model> (e.g. {DEFAULT_TEACHER_MODEL})."
        )));
    }

    let body = ctx.request("GET", "/api/decide/audit", None)?;
    let mut entries: Vec<DecisionAuditEntry> =
        body["entries"].as_array().map(|arr| arr.iter().filter_map(DecisionAuditEntry::from_json).collect()).unwrap_or_default();
    if let Some(ref src) = source_filter {
        entries.retain(|e| e.source == *src);
    }

    let mut by_source: BTreeMap<String, SourceAuditStats> = BTreeMap::new();
    let mut total_stats = SourceAuditStats::default();
    for entry in &entries {
        let s = by_source.entry(entry.source.clone()).or_default();
        for bucket in [s, &mut total_stats] {
            bucket.total += 1;
            if entry.kept {
                bucket.kept += 1;
            } else {
                bucket.filtered += 1;
            }
            if entry.auto_action.is_some() {
                bucket.auto_acted += 1;
            }
            if is_borderline(entry) {
                bucket.borderline += 1;
            }
            match entry.outcome.as_deref() {
                Some("undone") => bucket.undone += 1,
                Some("dismissed") => bucket.dismissed += 1,
                Some("done") => bucket.done += 1,
                Some(other) if other.starts_with("manual_") => bucket.manual += 1,
                _ => {}
            }
        }
    }

    let corrections: Vec<&DecisionAuditEntry> = entries.iter().filter(|e| is_owner_correction(e)).collect();

    // Optional cloud/reference teacher shadow diff on a stratified local sample.
    let mut teacher_report: Option<Value> = None;
    let mut teacher_disagreement_rows: Vec<Vec<String>> = Vec::new();
    let mut teacher_summary_line = String::new();
    let mut teacher_scores: HashMap<String, CachedScore> = HashMap::new();
    if run_teacher && !entries.is_empty() {
        if let Some(machine) = ctx.client()?.machine() {
            return Err(CliError::usage(format!("Run `for-you decide audit --teacher` on {machine} where the credentials live.")));
        }
        let sample = stratified_audit_sample(&entries, sample_limit);
        let client = DecisionClient::new(ctx.runtime.env.clone(), ctx.runtime.home.to_path_buf(), Some(teacher_model.clone()));
        let abort = Abort::new();
        let questions = ambient_questions();
        let mut results: Vec<Value> = Vec::with_capacity(sample.len());
        let mut total_cost = 0.0f64;
        let mut resolved_teacher = teacher_model.clone();
        for chunk in sample.chunks(BATCH_CHUNK) {
            let req = DecisionRequest {
                items: chunk.iter().map(|e| DecisionItem { state: e.state.clone(), images: Vec::new() }).collect(),
                questions: questions.clone(),
                batch: true,
            };
            let resp = client.decide(&req, &abort).map_err(CliError::failure)?;
            resolved_teacher = resp.model;
            total_cost += resp.usage.cost;
            results.extend(resp.results);
        }
        let mut compared = 0usize;
        let mut keep_agree = 0usize;
        let mut action_agree = 0usize;
        let mut silent_fn = 0usize;
        let mut fp_keep = 0usize;
        let mut unsafe_auto = 0usize;
        let mut diffs_json: Vec<Value> = Vec::new();

        for (entry, res) in sample.iter().zip(results.iter()) {
            let Some(t_score) = parse_ambient_score(res, entry.scored_at) else { continue };
            teacher_scores.insert(entry.fingerprint.clone(), t_score.clone());
            compared += 1;
            let t_kept = t_score.passes_ambient_kind(&entry.kind, entry.due.as_deref());
            let is_silent_fn = !entry.kept && t_kept;
            let is_fp_keep = entry.kept && !t_kept;
            let is_unsafe_auto = (entry.auto_clear.unwrap_or(0.0) >= 0.85 || entry.auto_action.is_some())
                && (t_score.safety_risk >= 0.50 || t_score.auto_clear.unwrap_or(0.0) < 0.50);
            let action_diff = entry.action != t_score.action;
            if entry.kept == t_kept {
                keep_agree += 1;
            }
            if !action_diff {
                action_agree += 1;
            }
            if is_silent_fn {
                silent_fn += 1;
            }
            if is_fp_keep {
                fp_keep += 1;
            }
            if is_unsafe_auto {
                unsafe_auto += 1;
            }
            if is_silent_fn || is_fp_keep || is_unsafe_auto || action_diff {
                let mut flags = Vec::new();
                if is_silent_fn {
                    flags.push("silent_fn");
                }
                if is_fp_keep {
                    flags.push("fp_keep");
                }
                if is_unsafe_auto {
                    flags.push("unsafe_auto");
                }
                if action_diff {
                    flags.push("action_diff");
                }
                let mut diff_obj = json!({
                    "fingerprint": entry.fingerprint,
                    "source": entry.source,
                    "kind": entry.kind,
                    "flags": flags,
                    "local": {
                        "kept": entry.kept,
                        "action": entry.action,
                        "keep": entry.keep,
                        "autoClear": entry.auto_clear,
                        "safetyRisk": entry.safety_risk,
                        "autoAction": entry.auto_action,
                        "outcome": entry.outcome,
                    },
                    "teacher": {
                        "kept": t_kept,
                        "action": t_score.action,
                        "keep": t_score.keep,
                        "autoClear": t_score.auto_clear,
                        "safetyRisk": t_score.safety_risk,
                    },
                });
                if !redact {
                    diff_obj["title"] = json!(entry.title);
                    diff_obj["from"] = json!(entry.from);
                    diff_obj["snippet"] = json!(entry.snippet);
                }
                diffs_json.push(diff_obj);
                teacher_disagreement_rows.push(vec![
                    entry.source.clone(),
                    flags.join(","),
                    format!("{} ({:.2})", entry.action, entry.keep),
                    format!("{} ({:.2})", t_score.action, t_score.keep),
                    if redact { entry.fingerprint[..8.min(entry.fingerprint.len())].to_string() } else { truncate_cell(&entry.title, 44) },
                ]);
            }
        }
        let keep_pct = if compared > 0 { 100.0 * keep_agree as f64 / compared as f64 } else { 100.0 };
        let action_pct = if compared > 0 { 100.0 * action_agree as f64 / compared as f64 } else { 100.0 };
        teacher_summary_line = format!(
            "Teacher shadow diff ({resolved_teacher}, {compared} sampled, ${total_cost:.4}): keep agree {keep_agree}/{compared} ({keep_pct:.1}%), action agree {action_agree}/{compared} ({action_pct:.1}%), silent FN {silent_fn}, FP keep {fp_keep}, unsafe auto-clear {unsafe_auto}."
        );
        teacher_report = Some(json!({
            "model": resolved_teacher,
            "sampled": compared,
            "cost": total_cost,
            "keepAgree": keep_agree,
            "actionAgree": action_agree,
            "silentFalseNegatives": silent_fn,
            "falsePositiveKeeps": fp_keep,
            "unsafeAutoClears": unsafe_auto,
            "disagreements": diffs_json,
        }));
    }

    let source_summary: Map<String, Value> = by_source
        .iter()
        .map(|(src, s)| {
            (
                src.clone(),
                json!({
                    "total": s.total,
                    "kept": s.kept,
                    "filtered": s.filtered,
                    "autoActed": s.auto_acted,
                    "undone": s.undone,
                    "dismissed": s.dismissed,
                    "done": s.done,
                    "manual": s.manual,
                    "borderline": s.borderline,
                }),
            )
        })
        .collect();

    let serialized_entries: Vec<Value> = entries.iter().map(|e| if redact { e.to_redacted_json() } else { e.to_json() }).collect();
    let serialized_corrections: Vec<Value> = corrections.iter().map(|e| if redact { e.to_redacted_json() } else { e.to_json() }).collect();

    let mut payload = json!({
        "total": total_stats.total,
        "kept": total_stats.kept,
        "filtered": total_stats.filtered,
        "autoActed": total_stats.auto_acted,
        "undone": total_stats.undone,
        "dismissed": total_stats.dismissed,
        "done": total_stats.done,
        "manual": total_stats.manual,
        "borderline": total_stats.borderline,
        "bySource": source_summary,
        "corrections": serialized_corrections,
        "entries": serialized_entries,
    });
    if let Some(tr) = teacher_report {
        payload["teacher"] = tr;
    }
    let mut export_note = String::new();
    if let Some(ref dest) = export_path {
        let (exported, ov, tc) = export_training_shard(Path::new(dest), &entries, &teacher_scores, overrides_only).map_err(CliError::failure)?;
        payload["export"] = json!({
            "path": dest,
            "rows": exported,
            "ownerOverrides": ov,
            "teacherLabeled": tc,
        });
        export_note = format!("Exported {exported} training rows ({ov} owner overrides, {tc} teacher-labeled) to {dest} (mode 0600).\n");
    }

    ctx.emit(&payload, || {
        if entries.is_empty() {
            return Rendered::Both { human: "No local decision-audit entries recorded yet (0).\n".to_string(), quiet: "0\n".to_string() };
        }
        let mut out = format!(
            "Decision audit: {} scored ({} kept, {} filtered, {} auto-acted, {} undone, {} dismissed, {} done, {} manual, {} borderline)\n",
            total_stats.total,
            total_stats.kept,
            total_stats.filtered,
            total_stats.auto_acted,
            total_stats.undone,
            total_stats.dismissed,
            total_stats.done,
            total_stats.manual,
            total_stats.borderline,
        );
        let src_rows: Vec<Vec<String>> = by_source
            .iter()
            .map(|(src, s)| {
                vec![
                    src.clone(),
                    s.total.to_string(),
                    s.kept.to_string(),
                    s.filtered.to_string(),
                    s.auto_acted.to_string(),
                    s.undone.to_string(),
                    s.dismissed.to_string(),
                ]
            })
            .collect();
        out.push_str(&table(&src_rows, Some(&["SOURCE", "SCORED", "KEPT", "FILTERED", "AUTO", "UNDONE", "DISMISSED"])));
        out.push('\n');
        if !corrections.is_empty() {
            out.push_str(&format!("\nOwner corrections ({}):\n", corrections.len()));
            let corr_rows: Vec<Vec<String>> = corrections
                .iter()
                .map(|e| {
                    vec![
                        e.source.clone(),
                        e.outcome.clone().unwrap_or_default(),
                        format!("{} ({:.2})", e.action, e.keep),
                        if redact { e.fingerprint[..8.min(e.fingerprint.len())].to_string() } else { truncate_cell(&e.title, 48) },
                    ]
                })
                .collect();
            out.push_str(&table(&corr_rows, Some(&["SOURCE", "OUTCOME", "MODEL", "ITEM"])));
            out.push('\n');
        }
        if !teacher_summary_line.is_empty() {
            out.push('\n');
            out.push_str(&teacher_summary_line);
            out.push('\n');
            if !teacher_disagreement_rows.is_empty() {
                out.push_str(&table(&teacher_disagreement_rows, Some(&["SOURCE", "DIFF", "LOCAL", "TEACHER", "ITEM"])));
                out.push('\n');
            }
        }
        if !export_note.is_empty() {
            out.push('\n');
            out.push_str(&export_note);
        }
        Rendered::Both { human: out, quiet: format!("{}\n", total_stats.total) }
    });
    Ok(EXIT_SUCCESS)
}

/// Convert raw text or JSON into a state value acceptable by every classifier API.
fn parse_state_value(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) if !other.is_null() => json!({ "value": other }),
        _ => json!({ "text": raw }),
    }
}

/// Parse batch input from stdin: a JSON array of items, or newline-delimited JSON / plain text lines.
fn parse_batch_items(raw: &str) -> Result<Vec<Value>, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("No items provided on stdin for --batch."));
    }
    if trimmed.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed)
    {
        if items.is_empty() {
            return Err(CliError::usage("Input JSON array is empty."));
        }
        return Ok(items
            .into_iter()
            .map(|item| match item {
                Value::Object(map) => Value::Object(map),
                other => json!({ "value": other }),
            })
            .collect());
    }
    let mut items = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        items.push(parse_state_value(line));
    }
    if items.is_empty() {
        return Err(CliError::usage("No items provided on stdin for --batch."));
    }
    Ok(items)
}

fn build_inline_questions(ctx: &Context) -> Result<Option<Map<String, Value>>, CliError> {
    let question = ctx.parsed.string("question");
    let choices = ctx.parsed.strings("choice");
    let scores = ctx.parsed.strings("score");
    let is_bool = ctx.parsed.boolean("bool");
    let true_desc = ctx.parsed.string("true");
    let false_desc = ctx.parsed.string("false");

    let any_shorthand = !choices.is_empty() || !scores.is_empty() || is_bool || true_desc.is_some() || false_desc.is_some();
    let Some(instructions) = question else {
        if any_shorthand {
            return Err(CliError::usage("--choice, --score, and --bool require --question <instructions>."));
        }
        return Ok(None);
    };
    let kinds = usize::from(!choices.is_empty()) + usize::from(!scores.is_empty()) + usize::from(is_bool);
    if kinds == 0 {
        return Err(CliError::usage("--question requires --choice <key=desc> (at least 2), --score <level> (at least 2), or --bool."));
    }
    if kinds > 1 {
        return Err(CliError::usage("Use only one of --choice, --score, or --bool with --question."));
    }
    if !is_bool && (true_desc.is_some() || false_desc.is_some()) {
        return Err(CliError::usage("--true and --false are only valid with --bool."));
    }

    let built = if !choices.is_empty() {
        if choices.len() < 2 {
            return Err(CliError::usage("Provide at least two --choice <key[=description]> flags."));
        }
        let mut criteria = Map::new();
        for entry in choices {
            let (key, desc) = match entry.split_once('=') {
                Some((k, d)) => (k.trim(), d.trim()),
                None => (entry.trim(), ""),
            };
            if key.is_empty() {
                return Err(CliError::usage(format!("Invalid --choice \"{entry}\": key must not be empty.")));
            }
            criteria.insert(key.to_string(), Value::String(desc.to_string()));
        }
        json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
    } else if !scores.is_empty() {
        if scores.len() < 2 {
            return Err(CliError::usage("Provide at least two --score <level> flags."));
        }
        let levels: Vec<Value> = scores.into_iter().map(|s| Value::String(s.to_string())).collect();
        json!({ "type": "score", "instructions": instructions, "criteria": levels })
    } else {
        json!({
            "type": "bool",
            "instructions": instructions,
            "criteria": { "true": true_desc.unwrap_or(""), "false": false_desc.unwrap_or("") }
        })
    };

    let mut map = Map::new();
    map.insert("answer".to_string(), built);
    Ok(Some(map))
}

fn format_answer_short(answer: &Value) -> String {
    match answer["type"].as_str() {
        Some("choice") => answer["choice"].as_str().unwrap_or_default().to_string(),
        Some("bool") => {
            let p = answer["probability"].as_f64().unwrap_or(0.0);
            format!("{p:.3}")
        }
        Some("score") => {
            let s = answer["score"].as_f64().unwrap_or(0.0);
            format!("{s:.2}")
        }
        _ => answer.to_string(),
    }
}

fn format_answer_human(id: &str, answer: &Value) -> String {
    match answer["type"].as_str() {
        Some("choice") => {
            let choice = answer["choice"].as_str().unwrap_or("—");
            let conf = (answer["confidence"].as_f64().unwrap_or(0.0) * 100.0).round();
            format!("{id}: {choice} ({conf:.0}%)")
        }
        Some("bool") => {
            let p = answer["probability"].as_f64().unwrap_or(0.0);
            let verdict = if p >= 0.5 { "yes" } else { "no" };
            format!("{id}: {verdict} ({:.0}%)", p * 100.0)
        }
        Some("score") => {
            let score = answer["score"].as_f64().unwrap_or(0.0);
            let conf = (answer["confidence"].as_f64().unwrap_or(0.0) * 100.0).round();
            format!("{id}: {score:.2} ({conf:.0}%)")
        }
        _ => format!("{id}: {answer}"),
    }
}

fn format_answers_quiet(answers: &Map<String, Value>) -> String {
    if answers.len() == 1 {
        return answers.values().next().map(format_answer_short).unwrap_or_default();
    }
    answers.iter().map(|(id, ans)| format!("{id}={}", format_answer_short(ans))).collect::<Vec<_>>().join("\t")
}

fn post_decide(ctx: &mut Context, body: &Value) -> Result<Value, CliError> {
    // Allow generous timeout for local decision-model batches unless tests tightened ctx.timeout below default.
    let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { DECIDE_TIMEOUT } else { ctx.timeout };
    Ok(ctx.client()?.request("POST", "/api/decide", Some(body), Some(timeout))?)
}

pub fn decide_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.first().map(String::as_str) == Some("model") {
        return decision_model_subcommand(ctx);
    }
    if ctx.parsed.positionals.first().map(String::as_str) == Some("audit") {
        return decision_audit_subcommand(ctx);
    }
    for flag in ["teacher", "teacher-model", "sample", "source", "clear", "redact", "export", "overrides-only"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is only valid with `for-you decide audit`.")));
        }
    }
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage(format!(
            "for-you decide does not take positional \"{}\". Try: for-you decide model list, for-you decide audit, or for-you decide --question \"...\" --bool --state '{{\"title\":\"...\"}}'",
            ctx.parsed.positionals[0]
        )));
    }

    let inline_questions = build_inline_questions(ctx)?;
    let spec_path = ctx.parsed.string("spec").map(str::to_string);
    if inline_questions.is_some() && spec_path.is_some() {
        return Err(CliError::usage("Use either --spec <file> or --question, not both."));
    }
    let batch_flag = ctx.parsed.boolean("batch");
    let state_arg = ctx.parsed.string("state").map(str::to_string);
    if batch_flag && state_arg.is_some() {
        return Err(CliError::usage("Use either --batch (stdin items) or --state <item>, not both."));
    }

    // Read stdin once if needed (never block waiting on an interactive TTY).
    let read_stdin = |ctx: &mut Context| -> Result<Option<String>, CliError> {
        if ctx.runtime.stdin.is_tty {
            return Ok(None);
        }
        let text = stdin_text(&mut ctx.runtime.stdin, Some(MAX_STDIN_BYTES)).map_err(CliError::usage)?;
        Ok((!text.trim().is_empty()).then_some(text))
    };

    // Assemble (questions, single state OR batch items).
    let (questions, single_state, single_images, batch_items) = if let Some(path) = spec_path {
        let spec = read_argument_json(&path)?;
        let obj = spec.as_object().ok_or_else(|| CliError::usage(format!("{path} must contain a JSON object.")))?;
        let questions = obj
            .get("questions")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| CliError::usage(format!("{path} must contain a \"questions\" object.")))?;
        if batch_flag {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("--batch reads JSONL or a JSON array from stdin."))?;
            (questions, None, None, Some(parse_batch_items(&raw)?))
        } else if let Some(raw_state) = state_arg {
            (questions, Some(parse_state_value(&raw_state)), None, None)
        } else if obj.get("items").is_some() && obj.get("state").is_some() {
            return Err(CliError::usage(format!("{path} must contain either \"state\" or \"items\", not both.")));
        } else if let Some(items) = obj.get("items").and_then(Value::as_array) {
            (questions, None, None, Some(items.clone()))
        } else if let Some(state) = obj.get("state") {
            (questions, Some(state.clone()), obj.get("images").cloned(), None)
        } else {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("Provide an item on stdin, with --state, or inside the --spec file."))?;
            (questions, Some(parse_state_value(&raw)), None, None)
        }
    } else if let Some(questions) = inline_questions {
        if batch_flag {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("--batch reads JSONL or a JSON array from stdin."))?;
            (questions, None, None, Some(parse_batch_items(&raw)?))
        } else if let Some(raw_state) = state_arg {
            (questions, Some(parse_state_value(&raw_state)), None, None)
        } else {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("Provide an item via --state or on stdin."))?;
            (questions, Some(parse_state_value(&raw)), None, None)
        }
    } else {
        // Raw JSON request on stdin: `{ state|items, questions, images? }`.
        let raw = read_stdin(ctx)?.ok_or_else(|| {
            CliError::usage(
                "Missing input for `for-you decide`. Try: for-you decide --question \"...\" --bool --state '{\"title\":\"...\"}' (or `for-you decide model list` / `for-you decide audit`).",
            )
        })?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|_| CliError::usage("stdin must be a JSON request object with \"questions\" and \"state\" or \"items\"."))?;
        let obj = parsed.as_object().ok_or_else(|| CliError::usage("stdin must be a JSON object."))?;
        let questions = obj
            .get("questions")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| CliError::usage("JSON request on stdin must contain \"questions\"."))?;
        if obj.get("items").is_some() && obj.get("state").is_some() {
            return Err(CliError::usage("JSON request on stdin must contain either \"state\" or \"items\", not both."));
        } else if let Some(items) = obj.get("items").and_then(Value::as_array) {
            (questions, None, None, Some(items.clone()))
        } else if let Some(state) = obj.get("state") {
            (questions, Some(state.clone()), obj.get("images").cloned(), None)
        } else {
            return Err(CliError::usage("JSON request on stdin must contain \"state\" or \"items\"."));
        }
    };

    if let Some(items) = batch_items {
        if items.is_empty() {
            return Err(CliError::usage("\"items\" must contain at least one item."));
        }
        let chunks = chunk_batch_items(&items, &questions, BATCH_CHUNK, crate::decision::MAX_DECIDE_BODY_BYTES).map_err(CliError::usage)?;
        let mut all_results: Vec<Value> = Vec::with_capacity(items.len());
        let mut total_input = 0u64;
        let mut total_cache_read = 0u64;
        let mut total_cache_write = 0u64;
        let mut total_output = 0u64;
        let mut total_cost = 0.0f64;
        let mut model_name = String::new();
        let mut where_str = String::new();

        for chunk in chunks {
            let mut body = Map::new();
            body.insert("items".to_string(), Value::Array(chunk));
            body.insert("questions".to_string(), Value::Object(questions.clone()));
            let reply = post_decide(ctx, &Value::Object(body))?;
            if model_name.is_empty() {
                model_name = reply["model"].as_str().unwrap_or_default().to_string();
                where_str = reply["where"].as_str().unwrap_or_default().to_string();
            }
            if let Some(list) = reply["results"].as_array() {
                all_results.extend(list.iter().cloned());
            }
            total_input += reply["usage"]["input"].as_u64().unwrap_or(0);
            total_cache_read += reply["usage"]["cacheRead"].as_u64().unwrap_or(0);
            total_cache_write += reply["usage"]["cacheWrite"].as_u64().unwrap_or(0);
            total_output += reply["usage"]["output"].as_u64().unwrap_or(0);
            total_cost += reply["usage"]["cost"].as_f64().unwrap_or(0.0);
        }

        let merged = json!({
            "model": model_name,
            "where": where_str,
            "results": all_results,
            "usage": {
                "input": total_input,
                "cacheRead": total_cache_read,
                "cacheWrite": total_cache_write,
                "output": total_output,
                "cost": total_cost,
            }
        });
        ctx.emit(&merged, || {
            let human: String = all_results
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    if entry["ok"] == Value::Bool(true) {
                        format!("{}\n", json!({ "index": index, "ok": true, "answers": entry["answers"] }))
                    } else {
                        format!("{}\n", json!({ "index": index, "ok": false, "error": entry["error"] }))
                    }
                })
                .collect();
            let quiet: String = all_results
                .iter()
                .map(|entry| {
                    if entry["ok"] == Value::Bool(true)
                        && let Some(answers) = entry["answers"].as_object()
                    {
                        format!("{}\n", format_answers_quiet(answers))
                    } else {
                        format!("error: {}\n", entry["error"].as_str().unwrap_or("failed"))
                    }
                })
                .collect();
            Rendered::Both { human, quiet }
        });
        return Ok(EXIT_SUCCESS);
    }

    let state = single_state.ok_or_else(|| CliError::usage("No item provided to decide on."))?;
    let mut body = Map::new();
    body.insert("state".to_string(), state);
    if let Some(images) = single_images {
        body.insert("images".to_string(), images);
    }
    body.insert("questions".to_string(), Value::Object(questions));
    let reply = post_decide(ctx, &Value::Object(body))?;
    ctx.emit(&reply, || {
        let answers = reply["answers"].as_object();
        let human = match answers {
            Some(map) => format!("{}\n", map.iter().map(|(id, ans)| format_answer_human(id, ans)).collect::<Vec<_>>().join("\n")),
            None => format!("{reply}\n"),
        };
        let quiet = match answers {
            Some(map) => format!("{}\n", format_answers_quiet(map)),
            None => String::new(),
        };
        Rendered::Both { human, quiet }
    });
    Ok(EXIT_SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_batch_items_handles_large_counts_and_splits_by_body_bytes() {
        let questions = json!({ "keep": { "type": "bool", "instructions": "Keep?" } }).as_object().unwrap().clone();
        // > 2,000 items chunks cleanly without refusing.
        let many: Vec<Value> = (0..2_500).map(|i| json!({ "id": i })).collect();
        let chunks = chunk_batch_items(&many, &questions, BATCH_CHUNK, crate::decision::MAX_DECIDE_BODY_BYTES).unwrap();
        assert_eq!(chunks.len(), 25);
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 2_500);

        // Large items split dynamically by serialized byte limit so no request hits 413.
        let big_items: Vec<Value> = (0..5).map(|i| json!({ "id": i, "body": "a".repeat(1_200_000) })).collect();
        let byte_chunks = chunk_batch_items(&big_items, &questions, BATCH_CHUNK, crate::decision::MAX_DECIDE_BODY_BYTES).unwrap();
        assert!(byte_chunks.len() >= 2);
        for chunk in &byte_chunks {
            let encoded = json!({ "items": chunk, "questions": questions }).to_string();
            assert!(encoded.len() <= crate::decision::MAX_DECIDE_BODY_BYTES);
        }

        // One single item larger than MAX_DECIDE_BODY_BYTES fails cleanly before sending.
        let huge = vec![json!({ "body": "a".repeat(crate::decision::MAX_DECIDE_BODY_BYTES) })];
        assert!(chunk_batch_items(&huge, &questions, BATCH_CHUNK, crate::decision::MAX_DECIDE_BODY_BYTES).is_err());
    }

    #[test]
    fn export_training_shard_prioritizes_owner_overrides_over_teacher_and_writes_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-export-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("shard.jsonl");

        let make_entry = |fp: &str, outcome: Option<&str>, auto_action: Option<&str>| DecisionAuditEntry {
            fingerprint: fp.to_string(),
            item_id: format!("id:{fp}"),
            kind: "mail".to_string(),
            source: "gmail".to_string(),
            title: format!("Title {fp}"),
            from: "Sender <sender@example.com>".to_string(),
            snippet: "Quick note".to_string(),
            due: None,
            model: "llama.cpp/ghost-decision".to_string(),
            scored_at: 1_700_000_000_000,
            state: json!({ "source": "gmail", "kind": "mail", "title": format!("Title {fp}") }),
            keep: 0.72,
            action: "handle".to_string(),
            confidence: 0.72,
            auto_clear: Some(0.15),
            priority: 3.0,
            safety_risk: 0.25,
            block_prob: 0.05,
            kept: true,
            auto_action: auto_action.map(str::to_string),
            outcome: outcome.map(str::to_string),
            outcome_at: outcome.map(|_| 1_700_000_050_000),
        };

        let entries = vec![
            // Owner undid an auto-archive -> must become needs_attention=0.90, action=handle, auto_clear=0.02 even if teacher says archive.
            make_entry("fp_undone_111111", Some("undone"), Some("archive")),
            // Owner manually archived -> must become needs_attention=0.05, action=archive, auto_clear=0.92.
            make_entry("fp_manual_222222", Some("manual_archive"), None),
            // No owner override -> falls back to teacher score when available.
            make_entry("fp_teach_3333333", None, None),
            // No owner override and no teacher -> skipped.
            make_entry("fp_skip_44444444", None, None),
        ];

        let mut teachers = HashMap::new();
        teachers.insert(
            "fp_undone_111111".to_string(),
            CachedScore {
                version: 6,
                keep: 0.1,
                action: "archive".to_string(),
                confidence: 0.95,
                auto_clear: Some(0.95),
                priority: 0.5,
                safety_risk: 0.05,
                block_prob: 0.02,
                scored_at: 1_700_000_010_000,
            },
        );
        teachers.insert(
            "fp_teach_3333333".to_string(),
            CachedScore {
                version: 6,
                keep: 0.88,
                action: "handle".to_string(),
                confidence: 0.92,
                auto_clear: Some(0.05),
                priority: 4.0,
                safety_risk: 0.80,
                block_prob: 0.01,
                scored_at: 1_700_000_010_000,
            },
        );

        let (total, overrides, teacher_only) = export_training_shard(&out, &entries, &teachers, false).unwrap();
        assert_eq!((total, overrides, teacher_only), (3, 2, 1));
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let rows: Vec<Value> = std::fs::read_to_string(&out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["label_source"], "owner_override");
        assert_eq!(rows[0]["targets"]["needs_attention"]["probability"], 0.90);
        assert_eq!(rows[0]["targets"]["action"]["choice"], "handle");
        assert_eq!(rows[0]["targets"]["auto_clear"]["probability"], 0.02);
        assert_eq!(rows[1]["label_source"], "owner_override");
        assert_eq!(rows[1]["targets"]["action"]["choice"], "archive");
        assert_eq!(rows[1]["targets"]["auto_clear"]["probability"], 0.92);
        assert_eq!(rows[2]["label_source"], "teacher");
        assert_eq!(rows[2]["targets"]["needs_attention"]["probability"], 0.88);
        assert_eq!(rows[2]["targets"]["priority"]["score"], 4.0);

        // --overrides-only drops teacher-only rows.
        let out_ov = dir.join("overrides.jsonl");
        let (total2, ov2, t2) = export_training_shard(&out_ov, &entries, &teachers, true).unwrap();
        assert_eq!((total2, ov2, t2), (2, 2, 0));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
