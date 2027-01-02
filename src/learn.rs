//! Standalone + synergistic `for-you learn` consolidation engine (`summonghost.com` integration).
//!
//! - Discovers `SUMMONGHOST_ORIGIN` + API key (`SUMMONGHOST_API_KEY` -> `SG_API_KEY` ->
//!   `$XDG_CONFIG_HOME/summonghost/api-key` -> `$XDG_CONFIG_HOME/for-you/summonghost-key` ->
//!   `$XDG_CONFIG_HOME/ghost/summonghost-key`).
//! - Holds out 20% of local overrides on-device, posts the 80% canonical JSONL shard to
//!   `POST /api/training/runs`, polls `/api/training/runs/<id>`, verifies `promotionPassed != false`
//!   and SHA-256 + `GGUF` magic on `/api/training/runs/<id>/download`.
//! - Runs a `<3 s` local replay exam against `/v1/systemone` when reachable, computes up to 3
//!   deterministic plain-English receipts, atomically installs `active.gguf` + `active.json` into
//!   `$XDG_STATE_HOME/omarchy/agent-local/adapters/ghost-decision-0.8b/` (plus mirror in
//!   `$XDG_DATA_HOME/ghost-decision/adapters/` if present), refits `calibration.json` on residuals
//!   (saving `calibration.prev.json`), best-effort syncs `/api/account/memory`, and supports `<1 s`
//!   atomic rollback (`for-you learn --undo`).
use crate::abort::Abort;
use crate::calibration::{self, OverrideSample};
use crate::clock;
use crate::config::{self, Overrides};
use crate::decision::{DecisionItem, DecisionRequest};
use crate::decision_client::{DecisionClient, ParsedUrl, discover_llama_decision_models};
use crate::env::{Env, var};
use crate::for_you::{
    CachedScore, DecisionAuditEntry, DecisionOverride, ambient_questions, ambient_v2_questions, canonical_export_row,
    canonical_targets_for_outcome_with_raw, mark_overrides_consolidated_in_db, parse_ambient_score, read_overrides_from_db,
    unmark_consolidated_run_in_db,
};
use crate::http::{Address, ClientRequest, send};
use crate::private_file;
use crate::setup::reload_omarchy_decision_if_active;
use crate::sha256::sha256_hex;
use crate::sqlite::{STATE_DB_FILENAME, SqliteDb};
use crate::xdg::{Base, base_dir};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::io::{self, BufWriter, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_SUMMONGHOST_ORIGIN: &str = "https://summonghost.com";
pub const DEFAULT_BASE_REVISION: &str = "538d9c86bae4a89ed9b413226da9ce9cedd714b6";
pub const TARGET_MODEL: &str = "ghost-decision-0.8b";
pub const MIN_OVERRIDES_FOR_LEARN: usize = 25;

const MAX_ADAPTER_BYTES: u64 = 64 * 1_048_576;
const MAX_JSON_BYTES: u64 = 4 * 1_048_576;
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_MAX_WAIT: Duration = Duration::from_secs(45 * 60);
const LOCAL_EXAM_DEADLINE: Duration = Duration::from_millis(2_800);
const MAX_LOCAL_EXAM_ITEMS: usize = 16;

fn clean_api_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && trimmed.len() <= 256 && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())).then(|| trimmed.to_string())
}

pub fn summonghost_origin(env: &Env) -> String {
    var(env, "SUMMONGHOST_ORIGIN").map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_SUMMONGHOST_ORIGIN).trim_end_matches('/').to_string()
}

pub fn summonghost_key_save_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("summonghost").join("api-key")
}

/// Discover SummonGhost API key in exact precedence order:
/// `SUMMONGHOST_API_KEY` -> `SG_API_KEY` -> `$XDG_CONFIG_HOME/summonghost/api-key` ->
/// `$XDG_CONFIG_HOME/for-you/summonghost-key` -> `$XDG_CONFIG_HOME/ghost/summonghost-key`.
pub fn resolve_summonghost_key(env: &Env, home: &Path) -> Option<(String, String)> {
    for env_name in ["SUMMONGHOST_API_KEY", "SG_API_KEY"] {
        if let Some(key) = var(env, env_name).and_then(clean_api_key) {
            return Some((key, format!("env:{env_name}")));
        }
    }
    let cfg_root = base_dir(env, Base::Config, home);
    let candidates = [cfg_root.join("summonghost/api-key"), cfg_root.join("for-you/summonghost-key"), cfg_root.join("ghost/summonghost-key")];
    for path in candidates {
        if let Ok(Some(text)) = private_file::read_text(&path)
            && let Some(key) = clean_api_key(&text)
        {
            return Some((key, path.display().to_string()));
        }
    }
    None
}

pub fn save_summonghost_key(env: &Env, home: &Path, raw_key: &str) -> Result<PathBuf, String> {
    let key = clean_api_key(raw_key).ok_or_else(|| "API key must be a non-empty token without spaces.".to_string())?;
    let path = summonghost_key_save_path(env, home);
    if let Some(parent) = path.parent() {
        private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    private_file::write_text_atomic(&path, &format!("{key}\n")).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    Ok(path)
}

pub fn for_you_data_dir(env: &Env, home: &Path) -> PathBuf {
    if let Ok(cfg) = config::load_config(&Overrides::default(), env, home) {
        return cfg.home;
    }
    base_dir(env, Base::Data, home).join("for-you")
}

pub fn adapter_primary_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::State, home).join("omarchy/agent-local/adapters").join(TARGET_MODEL)
}

pub fn adapter_mirror_dir(env: &Env, home: &Path) -> Option<PathBuf> {
    let dir = base_dir(env, Base::Data, home).join("ghost-decision/adapters");
    dir.is_dir().then_some(dir)
}

fn should_reload_services(env: &Env) -> bool {
    if var(env, "FOR_YOU_NO_SERVICE_RELOAD").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return false;
    }
    if cfg!(test) {
        return var(env, "FOR_YOU_TEST_ALLOW_FAKE_OMARCHY").is_some_and(|v| v == "1");
    }
    true
}

fn write_bytes_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_file::ensure_private_dir(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), crate::random::uuid()));
    let res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|file| {
            let mut writer = BufWriter::new(file);
            writer.write_all(bytes)?;
            writer.flush()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn copy_file_atomic_0600(src: &Path, dst: &Path) -> io::Result<()> {
    let mut bytes = Vec::new();
    std::fs::File::open(src)?.take(MAX_ADAPTER_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ADAPTER_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} exceeds {} bytes", src.display(), MAX_ADAPTER_BYTES)));
    }
    write_bytes_atomic_0600(dst, &bytes)
}

fn read_json_if_exists(path: &Path) -> Option<Value> {
    private_file::read_text(path).ok().flatten().and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
}

fn load_all_overrides(data_dir: &Path) -> Result<Vec<DecisionOverride>, String> {
    let db_path = data_dir.join(STATE_DB_FILENAME);
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let db = SqliteDb::open(db_path.clone()).map_err(|e| format!("Cannot open {}: {e}", db_path.display()))?;
    let conn = db.lock();
    let mut overrides = read_overrides_from_db(&conn).map_err(|e| format!("Cannot read {}: {e}", db_path.display()))?;
    let mut seen: HashSet<String> = overrides.iter().map(|o| o.fingerprint.clone()).collect();

    // Merge any legacy scored outcome rows still only in `decision_audit`.
    if let Ok(audit_raws) = conn.query("SELECT json FROM decision_audit WHERE outcome IS NOT NULL ORDER BY seq DESC;", &[], |r| r.text(0)) {
        for raw in audit_raws {
            let Ok(val) = serde_json::from_str::<Value>(&raw) else { continue };
            let Some(entry) = DecisionAuditEntry::from_json(&val) else { continue };
            let Some(outcome) = entry.outcome.clone() else { continue };
            if canonical_targets_for_outcome_with_raw(Some(&outcome), entry.immediate, None).is_none() || !seen.insert(entry.fingerprint.clone()) {
                continue;
            }
            let at = entry.outcome_at.filter(|&t| t > 0).unwrap_or(entry.scored_at);
            let mut ms = json!({
                "model": entry.model,
                "keep": entry.keep,
                "rawKeep": entry.keep,
                "immediate": entry.immediate,
                "rawImmediate": entry.immediate,
                "action": entry.action,
                "confidence": entry.confidence,
                "priority": entry.priority,
                "safetyRisk": entry.safety_risk,
                "blockProb": entry.block_prob,
                "kept": entry.kept,
                "scoredAt": entry.scored_at,
            });
            if let Some(ac) = entry.auto_clear {
                ms["autoClear"] = json!(ac);
                ms["rawAutoClear"] = json!(ac);
            }
            overrides.push(DecisionOverride {
                fingerprint: entry.fingerprint,
                item_id: entry.item_id,
                source: entry.source.clone(),
                kind: entry.kind.clone(),
                from_address: crate::for_you::extract_email_addr(&entry.from).unwrap_or(entry.from),
                state: crate::for_you::normalized_ambient_state(&entry.state, &entry.source, &entry.kind),
                model_scores: ms,
                outcome,
                at,
                consolidated_run_id: None,
            });
        }
    }
    overrides.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.fingerprint.cmp(&b.fingerprint)));
    Ok(overrides)
}

/// Deterministic 80% train / 20% on-device held-out exam split.
/// Held-out 20% never leaves `127.0.0.1`.
pub fn split_overrides_80_20(overrides: &[DecisionOverride]) -> (Vec<DecisionOverride>, Vec<DecisionOverride>) {
    let n = overrides.len();
    if n <= 1 {
        return (overrides.to_vec(), overrides.to_vec());
    }
    let exam_target = ((n as f64) * 0.20).round().max(1.0) as usize;
    let exam_target = exam_target.min(n - 1);
    let mut train = Vec::with_capacity(n - exam_target);
    let mut exam = Vec::with_capacity(exam_target);
    for (i, ov) in overrides.iter().enumerate() {
        if i % 5 == 4 && exam.len() < exam_target {
            exam.push(ov.clone());
        } else {
            train.push(ov.clone());
        }
    }
    while exam.len() < exam_target && train.len() > 1 {
        if let Some(tail) = train.pop() {
            exam.push(tail);
        }
    }
    (train, exam)
}

fn build_shard_jsonl(train_overrides: &[DecisionOverride]) -> Result<String, String> {
    let questions = ambient_v2_questions();
    let mut lines = Vec::with_capacity(train_overrides.len());
    for ov in train_overrides {
        let Some((targets, label_source)) = canonical_targets_for_outcome_with_raw(Some(&ov.outcome), ov.raw_immediate(), None) else {
            continue;
        };
        let row = canonical_export_row(&ov.fingerprint, &ov.source, &ov.kind, label_source, Some(&ov.outcome), ov.at, &ov.state, &questions, targets);
        lines.push(row.to_string());
    }
    if lines.is_empty() {
        return Err("No valid For you overrides available to build update.".to_string());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn address_for(parsed: &ParsedUrl) -> Address<'_> {
    if !parsed.tls
        && let Ok(ip) = parsed.host.parse::<IpAddr>()
    {
        return Address::Socket(SocketAddr::new(ip, parsed.port));
    }
    Address::Named { host: &parsed.host, port: parsed.port, tls: parsed.tls }
}

fn extract_api_error(status: u16, body_text: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body_text)
        && let Some(msg) = val["error"]["message"].as_str().or_else(|| val["error"].as_str()).or_else(|| val["message"].as_str())
        && !msg.trim().is_empty()
    {
        return msg.trim().to_string();
    }
    let trimmed = body_text.trim();
    if trimmed.is_empty() {
        format!("SummonGhost returned HTTP {status}.")
    } else {
        format!("SummonGhost returned HTTP {status}: {}", trimmed.chars().take(180).collect::<String>())
    }
}

fn request_json(
    parsed_origin: &ParsedUrl,
    api_key: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
    abort: &Abort,
) -> Result<(u16, Value), String> {
    let target = parsed_origin.target(path);
    let auth = format!("Bearer {api_key}");
    let encoded = match body {
        Some(v) => Some(serde_json::to_vec(v).map_err(|e| format!("Failed to encode request JSON: {e}"))?),
        None => None,
    };
    let mut headers = vec![("authorization", auth.as_str()), ("accept", "application/json")];
    if encoded.is_some() {
        headers.push(("content-type", "application/json"));
    }
    let mut resp = send(ClientRequest {
        address: address_for(parsed_origin),
        method,
        target: &target,
        headers: &headers,
        body: encoded.as_deref(),
        timeout: Some(timeout),
        abort: Some(abort),
    })
    .map_err(|e| format!("Failed to reach SummonGhost ({method} {target}): {e}"))?;
    let text = resp.text(MAX_JSON_BYTES).map_err(|e| format!("Failed reading SummonGhost response ({method} {target}): {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(extract_api_error(resp.status, &text));
    }
    let parsed_val: Value = serde_json::from_str(&text).map_err(|e| format!("SummonGhost returned invalid JSON ({method} {target}): {e}"))?;
    Ok((resp.status, parsed_val))
}

fn download_bytes(parsed_origin: &ParsedUrl, api_key: &str, path: &str, abort: &Abort) -> Result<Vec<u8>, String> {
    let target = parsed_origin.target(path);
    let auth = format!("Bearer {api_key}");
    let headers = [("authorization", auth.as_str()), ("accept", "application/octet-stream")];
    let mut resp = send(ClientRequest {
        address: address_for(parsed_origin),
        method: "GET",
        target: &target,
        headers: &headers,
        body: None,
        timeout: Some(DOWNLOAD_TIMEOUT),
        abort: Some(abort),
    })
    .map_err(|e| format!("Failed downloading update ({target}): {e}"))?;
    if !(200..300).contains(&resp.status) {
        let text = resp.text(64 * 1024).unwrap_or_default();
        return Err(extract_api_error(resp.status, &text));
    }
    let mut bytes = Vec::new();
    (&mut resp.body).take(MAX_ADAPTER_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("Download interrupted: {e}"))?;
    if bytes.is_empty() {
        return Err("Downloaded update file was empty.".to_string());
    }
    if bytes.len() as u64 > MAX_ADAPTER_BYTES {
        return Err(format!("Downloaded update exceeds the {} MiB safety cap.", MAX_ADAPTER_BYTES / 1_048_576));
    }
    Ok(bytes)
}

fn valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn exam_matches_outcome(score: &CachedScore, ov: &DecisionOverride) -> bool {
    let due = ov.state.get("due").and_then(Value::as_str);
    let kept = score.passes_ambient_kind(&ov.kind, due);
    let clear = score.auto_clear.unwrap_or(0.0);
    let is_imm = kept
        && score.immediate >= 0.65
        && score.block_prob < 0.35
        && !matches!(score.action.as_str(), "junk" | "spam" | "block" | "archive" | "dismiss")
        && clear < 0.80;
    match ov.outcome.as_str() {
        "urgent" => kept && clear < 0.50 && is_imm,
        "not_urgent" | "snoozed" => kept && clear < 0.50 && !is_imm,
        "handled" | "undone" | "done" | "auto_done" => kept && clear < 0.50,
        "dismissed" => !kept && !is_imm,
        "manual_archive" | "manual_spam" | "manual_trash" | "manual_block" => {
            !kept && !is_imm && (clear >= 0.50 || matches!(score.action.as_str(), "archive" | "spam" | "block"))
        }
        _ => kept,
    }
}

fn stored_score_of(ov: &DecisionOverride) -> CachedScore {
    let e = ov.to_audit_entry();
    CachedScore {
        version: 7,
        keep: ov.raw_keep(),
        action: e.action,
        confidence: e.confidence,
        auto_clear: Some(ov.raw_auto_clear()),
        priority: e.priority,
        safety_risk: e.safety_risk,
        block_prob: e.block_prob,
        immediate: ov.raw_immediate(),
        scored_at: e.scored_at,
    }
}

fn score_local_exam_batch(env: &Env, home: &Path, model_id: &str, exam: &[DecisionOverride], deadline: Instant) -> Option<Vec<CachedScore>> {
    if exam.is_empty() || Instant::now() >= deadline {
        return None;
    }
    let client = DecisionClient::new(env.clone(), home.to_path_buf(), Some(format!("llama.cpp/{model_id}")));
    let abort = Abort::new();
    let req = DecisionRequest {
        items: exam.iter().map(|ov| DecisionItem { state: ov.state.clone(), images: Vec::new() }).collect(),
        questions: ambient_questions(),
        batch: true,
    };
    let resp = client.decide(&req, &abort).ok()?;
    if Instant::now() > deadline || resp.results.len() != exam.len() {
        return None;
    }
    let now = clock::now_ms();
    let mut scores = Vec::with_capacity(exam.len());
    for res in &resp.results {
        scores.push(parse_ambient_score(res, now)?);
    }
    Some(scores)
}

fn sender_bucket_key(ov: &DecisionOverride) -> String {
    ov.sender_key().or_else(|| ov.domain()).unwrap_or_else(|| format!("{}:{}", ov.source, ov.from_address.trim().to_ascii_lowercase()))
}

/// Generate up to 3 deterministic, zero-PII, zero-jargon plain-English receipts (`<= 140` chars each).
pub fn build_plain_english_receipts(items: &[&DecisionOverride]) -> Vec<String> {
    let mut urgent_count = 0usize;
    let mut not_urgent_senders = BTreeSet::new();
    let mut keep_senders = BTreeSet::new();
    let mut has_receipt_like = false;
    let mut dismiss_senders = BTreeSet::new();
    let mut archive_senders = BTreeSet::new();
    let mut snooze_senders = BTreeSet::new();

    for ov in items {
        let sk = sender_bucket_key(ov);
        match ov.outcome.as_str() {
            "urgent" => {
                urgent_count += 1;
            }
            "not_urgent" => {
                not_urgent_senders.insert(sk);
            }
            "handled" | "undone" | "done" | "auto_done" => {
                let hay = format!(
                    "{} {}",
                    ov.state.get("title").and_then(Value::as_str).unwrap_or(""),
                    ov.state.get("snippet").and_then(Value::as_str).unwrap_or("")
                )
                .to_ascii_lowercase();
                if hay.contains("receipt") || hay.contains("invoice") || hay.contains("order") || hay.contains("statement") {
                    has_receipt_like = true;
                }
                keep_senders.insert(sk);
            }
            "dismissed" => {
                if ov.raw_immediate() >= 0.65 {
                    not_urgent_senders.insert(sk.clone());
                }
                dismiss_senders.insert(sk);
            }
            "manual_archive" | "manual_spam" | "manual_trash" | "manual_block" => {
                archive_senders.insert(sk);
            }
            "snoozed" => {
                if ov.raw_immediate() >= 0.65 {
                    not_urgent_senders.insert(sk);
                } else {
                    snooze_senders.insert(sk);
                }
            }
            _ => {}
        }
    }

    let noun = |n: usize| if n == 1 { "1 sender".to_string() } else { format!("{n} senders") };
    let mut receipts = Vec::new();
    if urgent_count > 0 {
        receipts.push("Alerts you right away for deliveries & imminent meetings".to_string());
    }
    if !not_urgent_senders.is_empty() {
        receipts.push(format!("Stops interrupting you right away for updates from {}", noun(not_urgent_senders.len())));
    }
    if !keep_senders.is_empty() && receipts.len() < 3 {
        let what = if has_receipt_like { "receipts & updates" } else { "replies & updates" };
        receipts.push(format!("Keeps {what} from {} in For you", noun(keep_senders.len())));
    }
    if !dismiss_senders.is_empty() && receipts.len() < 3 {
        receipts.push(format!("Clears dismissed updates from {}", noun(dismiss_senders.len())));
    }
    if !archive_senders.is_empty() && receipts.len() < 3 {
        receipts.push(format!("Archives routine mail from {}", noun(archive_senders.len())));
    }
    if !snooze_senders.is_empty() && receipts.len() < 3 {
        receipts.push(format!("Lowers urgency on snoozed items from {}", noun(snooze_senders.len())));
    }
    for r in &mut receipts {
        if r.chars().count() > 140 {
            *r = r.chars().take(139).collect::<String>() + "…";
        }
    }
    receipts.truncate(3);
    receipts
}

fn install_adapter_in_dir(dir: &Path, gguf_bytes: &[u8], active_meta: &Value, run_id: &str) -> Result<Option<String>, String> {
    private_file::ensure_private_dir(dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    let active_gguf = dir.join("active.gguf");
    let active_json = dir.join("active.json");
    let prev_gguf = dir.join("previous.gguf");
    let prev_json = dir.join("previous.json");

    let prior_meta = read_json_if_exists(&active_json);
    let prior_run_id = prior_meta.as_ref().and_then(|m| m["run_id"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);

    if active_gguf.is_file() && prior_meta.is_some() {
        copy_file_atomic_0600(&active_gguf, &prev_gguf).map_err(|e| format!("Cannot archive {}: {e}", prev_gguf.display()))?;
        copy_file_atomic_0600(&active_json, &prev_json).map_err(|e| format!("Cannot archive {}: {e}", prev_json.display()))?;
    } else {
        let _ = std::fs::remove_file(&prev_gguf);
        let base_marker = json!({ "base_only": true, "replaced_run_id": run_id });
        private_file::write_json_atomic(&prev_json, &base_marker).map_err(|e| format!("Cannot write {}: {e}", prev_json.display()))?;
    }

    write_bytes_atomic_0600(&active_gguf, gguf_bytes).map_err(|e| format!("Cannot write {}: {e}", active_gguf.display()))?;
    private_file::write_json_atomic(&active_json, active_meta).map_err(|e| format!("Cannot write {}: {e}", active_json.display()))?;
    Ok(prior_run_id)
}

fn rollback_adapter_in_dir(dir: &Path) -> Result<(bool, Option<String>, Option<String>), String> {
    let active_gguf = dir.join("active.gguf");
    let active_json = dir.join("active.json");
    let prev_gguf = dir.join("previous.gguf");
    let prev_json = dir.join("previous.json");

    let current_meta = read_json_if_exists(&active_json);
    let undone_run_id = current_meta.as_ref().and_then(|m| m["run_id"].as_str()).filter(|s| !s.is_empty()).map(str::to_string);

    let Some(prev_meta) = read_json_if_exists(&prev_json) else {
        return Ok((false, undone_run_id, None));
    };

    if prev_meta.get("base_only").and_then(Value::as_bool) == Some(true) || !prev_gguf.is_file() {
        let _ = std::fs::remove_file(&active_gguf);
        let _ = std::fs::remove_file(&active_json);
        let _ = std::fs::remove_file(&prev_gguf);
        let _ = std::fs::remove_file(&prev_json);
        return Ok((true, undone_run_id, None));
    }

    let restored_run_id = prev_meta["run_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    copy_file_atomic_0600(&prev_gguf, &active_gguf).map_err(|e| format!("Cannot restore {}: {e}", active_gguf.display()))?;
    private_file::write_json_atomic(&active_json, &prev_meta).map_err(|e| format!("Cannot restore {}: {e}", active_json.display()))?;
    let _ = std::fs::remove_file(&prev_gguf);
    let _ = std::fs::remove_file(&prev_json);
    Ok((true, undone_run_id, restored_run_id))
}

fn can_undo_local(primary_dir: &Path, data_dir: &Path) -> bool {
    primary_dir.join("previous.json").is_file() || data_dir.join(calibration::CALIBRATION_PREV_FILENAME).is_file()
}

fn sync_account_memory_best_effort(parsed_origin: &ParsedUrl, api_key: &str, summary: &Value) {
    let abort = Abort::new();
    let payload = json!({ "summary": summary });
    let _ = request_json(parsed_origin, api_key, "PUT", "/api/account/memory", Some(&payload), Duration::from_secs(10), &abort);
}

pub fn learn_status(env: &Env, home: &Path) -> Result<Value, String> {
    let origin = summonghost_origin(env);
    let key_info = resolve_summonghost_key(env, home);
    let data_dir = for_you_data_dir(env, home);
    let primary_dir = adapter_primary_dir(env, home);
    let mirror_dir = adapter_mirror_dir(env, home);
    let overrides = load_all_overrides(&data_dir)?;
    let total_overrides = overrides.len();
    let pending_overrides = overrides.iter().filter(|o| o.consolidated_run_id.is_none()).count();
    let active = read_json_if_exists(&primary_dir.join("active.json"));
    let previous = read_json_if_exists(&primary_dir.join("previous.json"));
    let previous_run_id = previous.as_ref().and_then(|p| if p["base_only"] == Value::Bool(true) { None } else { p["run_id"].as_str() }).unwrap_or("");
    let cal_present = data_dir.join(calibration::CALIBRATION_FILENAME).is_file();
    let can_undo = can_undo_local(&primary_dir, &data_dir);

    Ok(json!({
        "origin": origin,
        "apiKeyConfigured": key_info.is_some(),
        "apiKeySource": key_info.map(|(_, src)| src),
        "totalOverrides": total_overrides,
        "pendingOverrides": pending_overrides,
        "minOverrides": MIN_OVERRIDES_FOR_LEARN,
        "ready": pending_overrides >= MIN_OVERRIDES_FOR_LEARN,
        "calibrationPresent": cal_present,
        "adapterDir": primary_dir.display().to_string(),
        "mirrorAdapterDir": mirror_dir.map(|d| d.display().to_string()),
        "active": active,
        "previousRunId": previous_run_id,
        "canUndo": can_undo,
    }))
}

pub fn run_learn_now(env: &Env, home: &Path, force: bool) -> Result<Value, String> {
    let origin = summonghost_origin(env);
    let parsed_origin = ParsedUrl::parse(&origin)?;
    let (api_key, _) = resolve_summonghost_key(env, home).ok_or_else(|| {
        format!(
            "No SummonGhost API key found. Save one with `for-you learn --key <sg_live_...>` (stored mode 0600 in {}).",
            summonghost_key_save_path(env, home).display()
        )
    })?;

    let data_dir = for_you_data_dir(env, home);
    let all_overrides = load_all_overrides(&data_dir)?;
    let pending_overrides = all_overrides.iter().filter(|o| o.consolidated_run_id.is_none()).count();
    if all_overrides.is_empty() {
        return Err("No For you calls recorded yet. Use Dismiss, Undo, Snooze, or Done in For you first.".to_string());
    }
    if !force && pending_overrides < MIN_OVERRIDES_FOR_LEARN {
        return Err(format!(
            "Need at least {MIN_OVERRIDES_FOR_LEARN} new For you calls before updating ({pending_overrides}/{MIN_OVERRIDES_FOR_LEARN} so far)."
        ));
    }

    let (train_set, held_out_set) = split_overrides_80_20(&all_overrides);
    let shard_text = build_shard_jsonl(&train_set)?;
    let abort = Abort::new();

    // 1. Create hosted consolidation run with 80% shard while keeping 20% strictly local on-device.
    let create_payload = json!({
        "targetModel": TARGET_MODEL,
        "shardText": shard_text,
        "overrideCount": all_overrides.len(),
    });
    let (_, created) = request_json(&parsed_origin, &api_key, "POST", "/api/training/runs", Some(&create_payload), HTTP_TIMEOUT, &abort)?;
    let initial_run = created.get("run").unwrap_or(&created);
    let run_id = initial_run["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
        .ok_or_else(|| "SummonGhost did not return a valid run ID.".to_string())?
        .to_string();

    // 2. Poll `/api/training/runs/<id>` until terminal.
    let poll_ms_override = var(env, "FOR_YOU_LEARN_POLL_MS").and_then(|s| s.parse::<u64>().ok()).filter(|&ms| ms > 0);
    let poll_started = Instant::now();
    let mut poll_step = 0u64;
    let final_run = loop {
        let (_, polled) = request_json(&parsed_origin, &api_key, "GET", &format!("/api/training/runs/{run_id}"), None, HTTP_TIMEOUT, &abort)?;
        let run = polled.get("run").cloned().unwrap_or(polled);
        let status = run["status"].as_str().unwrap_or("");
        match status {
            "succeeded" => break run,
            "failed_gate" => {
                return Err("Update did not pass quality and safety checks; existing For you memory was kept unchanged.".to_string());
            }
            "failed" | "cancelled" | "preempted" => {
                let err = run["error"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("Update did not complete.");
                return Err(format!("For you update stopped ({status}): {err}"));
            }
            "queued" | "provisioning" | "training" | "evaluating" | "uploading" | "running" => {
                if poll_started.elapsed() >= POLL_MAX_WAIT {
                    return Err("Timed out waiting for SummonGhost update to finish.".to_string());
                }
                let sleep_ms = poll_ms_override.unwrap_or_else(|| (500 + poll_step.min(8) * 250).min(2_500));
                poll_step += 1;
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }
            other => {
                return Err(format!("Unexpected update status \"{other}\" from SummonGhost."));
            }
        }
    };

    // 3. Verify promotion gate (`promotionPassed != false`) and SHA-256 checksum.
    let promo_top = final_run.get("promotionPassed").and_then(Value::as_bool);
    let promo_nested =
        final_run.get("report").and_then(|r| r.get("promotion")).and_then(|p| p.get("promote").or_else(|| p.get("passed"))).and_then(Value::as_bool);
    if promo_top == Some(false) || promo_nested == Some(false) {
        return Err("Update failed safety promotion checks; refusing to install.".to_string());
    }
    let expected_sha = final_run["artifactSha256"]
        .as_str()
        .map(str::trim)
        .filter(|s| valid_sha256_hex(s))
        .ok_or_else(|| "Update download could not be verified (missing checksum).".to_string())?
        .to_ascii_lowercase();
    let base_revision = final_run["baseRevision"]
        .as_str()
        .or_else(|| final_run["report"]["base_revision"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_BASE_REVISION)
        .to_string();

    let bytes = download_bytes(&parsed_origin, &api_key, &format!("/api/training/runs/{run_id}/download"), &abort)?;
    if bytes.len() < 4 || &bytes[..4] != b"GGUF" {
        return Err("Downloaded update file is invalid.".to_string());
    }
    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        return Err(format!("Checksum mismatch on downloaded update (expected {expected_sha}, got {actual_sha})."));
    }

    // 4. Stage candidate, run `<3 s` local replay exam if `/v1/systemone` is reachable, and install atomically.
    let primary_dir = adapter_primary_dir(env, home);
    let mirror_dir = adapter_mirror_dir(env, home);
    private_file::ensure_private_dir(&primary_dir).map_err(|e| format!("Cannot create {}: {e}", primary_dir.display()))?;
    let staging_path = primary_dir.join(format!(".staging-{run_id}.gguf"));
    write_bytes_atomic_0600(&staging_path, &bytes).map_err(|e| format!("Cannot stage {}: {e}", staging_path.display()))?;

    let exam_slice: &[DecisionOverride] = &held_out_set[..held_out_set.len().min(MAX_LOCAL_EXAM_ITEMS)];
    let exam_total = exam_slice.len();
    let exam_start = Instant::now();
    let exam_deadline = exam_start + LOCAL_EXAM_DEADLINE;
    let local_model = discover_llama_decision_models(env, home).into_iter().next();

    let before_scores = local_model
        .as_ref()
        .and_then(|m| score_local_exam_batch(env, home, &m.id, exam_slice, exam_deadline))
        .unwrap_or_else(|| exam_slice.iter().map(stored_score_of).collect());
    let score_before = exam_slice.iter().zip(before_scores.iter()).filter(|(ov, sc)| exam_matches_outcome(sc, ov)).count();

    let installed_at = clock::now_iso();
    let provisional_meta = json!({
        "sha256": actual_sha,
        "base_revision": base_revision,
        "run_id": run_id,
        "installed_at": installed_at,
        "receipts": [],
        "score_before": score_before,
        "score_after": score_before,
        "exam_total": exam_total,
    });

    let prior_run_id = install_adapter_in_dir(&primary_dir, &bytes, &provisional_meta, &run_id)?;
    let _ = std::fs::remove_file(&staging_path);
    if let Some(ref mirror) = mirror_dir {
        let _ = install_adapter_in_dir(mirror, &bytes, &provisional_meta, &run_id);
    }

    let allow_reload = should_reload_services(env);
    let mut reloaded = false;
    if allow_reload {
        reloaded = reload_omarchy_decision_if_active(env, home);
    }

    let (score_after, receipts, residual_failures) = if let Some(ref m) = local_model
        && let Some(after_scores) = score_local_exam_batch(env, home, &m.id, exam_slice, exam_deadline)
    {
        let after_ok_count = exam_slice.iter().zip(after_scores.iter()).filter(|(ov, sc)| exam_matches_outcome(sc, ov)).count();
        if after_ok_count < score_before {
            let _ = rollback_adapter_in_dir(&primary_dir);
            if let Some(ref mirror) = mirror_dir {
                let _ = rollback_adapter_in_dir(mirror);
            }
            if allow_reload {
                let _ = reload_omarchy_decision_if_active(env, home);
            }
            return Err(format!(
                "Candidate update scored lower on your held-out For you calls ({after_ok_count}/{exam_total} vs {score_before}/{exam_total}); kept previous version."
            ));
        }
        let mut flips: Vec<&DecisionOverride> = Vec::new();
        let mut residuals: Vec<DecisionOverride> = Vec::new();
        for (i, ov) in exam_slice.iter().enumerate() {
            let was_ok = exam_matches_outcome(&before_scores[i], ov);
            let now_ok = exam_matches_outcome(&after_scores[i], ov);
            if !was_ok && now_ok {
                flips.push(ov);
            }
            if !now_ok {
                let mut res_ov = ov.clone();
                res_ov.model_scores["rawKeep"] = json!(after_scores[i].keep);
                res_ov.model_scores["rawImmediate"] = json!(after_scores[i].immediate);
                if let Some(ac) = after_scores[i].auto_clear {
                    res_ov.model_scores["rawAutoClear"] = json!(ac);
                }
                residuals.push(res_ov);
            }
        }
        let source_for_receipts: Vec<&DecisionOverride> = if !flips.is_empty() { flips } else { all_overrides.iter().collect() };
        (after_ok_count, build_plain_english_receipts(&source_for_receipts), residuals)
    } else {
        let all_refs: Vec<&DecisionOverride> = all_overrides.iter().collect();
        (exam_total.max(score_before), build_plain_english_receipts(&all_refs), Vec::new())
    };

    let final_meta = json!({
        "sha256": actual_sha,
        "base_revision": base_revision,
        "run_id": run_id,
        "installed_at": installed_at,
        "receipts": receipts,
        "score_before": score_before,
        "score_after": score_after,
        "exam_total": exam_total,
    });
    private_file::write_json_atomic(&primary_dir.join("active.json"), &final_meta)
        .map_err(|e| format!("Cannot update {}: {e}", primary_dir.join("active.json").display()))?;
    if let Some(ref mirror) = mirror_dir {
        let _ = private_file::write_json_atomic(&mirror.join("active.json"), &final_meta);
    }

    // 5. Mark consolidated overrides in SQLite and refit `calibration.json` on post-update residuals (saving `calibration.prev.json`).
    let db_path = data_dir.join(STATE_DB_FILENAME);
    if db_path.is_file()
        && let Ok(db) = SqliteDb::open(db_path)
    {
        let conn = db.lock();
        let consolidated_fps: Vec<String> = all_overrides.iter().map(|o| o.fingerprint.clone()).collect();
        let _ = mark_overrides_consolidated_in_db(&conn, &consolidated_fps, &run_id);
    }
    let keys: Vec<(Option<String>, Option<String>)> = residual_failures.iter().map(|ov| (ov.sender_key(), ov.domain())).collect();
    let samples: Vec<OverrideSample<'_>> = residual_failures
        .iter()
        .zip(keys.iter())
        .map(|(ov, (sk, dom))| OverrideSample {
            source: &ov.source,
            kind: &ov.kind,
            sender_key: sk.as_deref(),
            domain: dom.as_deref(),
            raw_keep: ov.raw_keep(),
            raw_auto_clear: ov.raw_auto_clear(),
            raw_immediate: ov.raw_immediate(),
            outcome: &ov.outcome,
        })
        .collect();
    let residual_cal = calibration::fit_calibration(&samples);
    calibration::save_calibration(&data_dir, &residual_cal, true).map_err(|e| format!("Cannot save residual calibration: {e}"))?;

    // 6. Best-effort sync summary to `PUT /api/account/memory`.
    let prev_id_str = prior_run_id.unwrap_or_default();
    let memory_summary = json!({
        "pendingOverrides": 0,
        "lastUpdatedAt": installed_at,
        "activeRunId": run_id,
        "previousRunId": prev_id_str,
        "scoreBefore": score_before,
        "scoreAfter": score_after,
        "examTotal": exam_total,
        "receipts": receipts,
    });
    sync_account_memory_best_effort(&parsed_origin, &api_key, &memory_summary);

    Ok(json!({
        "ok": true,
        "runId": run_id,
        "previousRunId": prev_id_str,
        "baseRevision": base_revision,
        "sha256": actual_sha,
        "trainRows": train_set.len(),
        "heldOutRows": held_out_set.len(),
        "scoreBefore": score_before,
        "scoreAfter": score_after,
        "examTotal": exam_total,
        "receipts": receipts,
        "adapterDir": primary_dir.display().to_string(),
        "reloaded": reloaded,
    }))
}

pub fn run_learn_undo(env: &Env, home: &Path) -> Result<Value, String> {
    let data_dir = for_you_data_dir(env, home);
    let primary_dir = adapter_primary_dir(env, home);
    let mirror_dir = adapter_mirror_dir(env, home);

    let (adapter_restored, undone_run_id, restored_run_id) = rollback_adapter_in_dir(&primary_dir)?;
    if let Some(ref mirror) = mirror_dir {
        let _ = rollback_adapter_in_dir(mirror);
    }
    let cal_restored = calibration::restore_previous_calibration(&data_dir).map_err(|e| format!("Cannot restore previous calibration: {e}"))?;

    if !adapter_restored && !cal_restored {
        return Err("No previous For you update to undo.".to_string());
    }

    let mut unmarked = 0usize;
    if let Some(ref run_id) = undone_run_id {
        let db_path = data_dir.join(STATE_DB_FILENAME);
        if db_path.is_file()
            && let Ok(db) = SqliteDb::open(db_path)
        {
            let conn = db.lock();
            unmarked = unmark_consolidated_run_in_db(&conn, run_id).unwrap_or(0);
        }
    }

    let mut reloaded = false;
    if should_reload_services(env) {
        reloaded = reload_omarchy_decision_if_active(env, home);
    }

    if let (Ok(parsed_origin), Some((api_key, _))) = (ParsedUrl::parse(&summonghost_origin(env)), resolve_summonghost_key(env, home)) {
        let pending = load_all_overrides(&data_dir).map(|o| o.iter().filter(|x| x.consolidated_run_id.is_none()).count()).unwrap_or(unmarked);
        let active_meta = read_json_if_exists(&primary_dir.join("active.json"));
        let summary = json!({
            "pendingOverrides": pending,
            "lastUpdatedAt": clock::now_iso(),
            "activeRunId": restored_run_id.clone().unwrap_or_default(),
            "previousRunId": "",
            "scoreBefore": active_meta.as_ref().and_then(|m| m["score_before"].as_u64()).unwrap_or(0),
            "scoreAfter": active_meta.as_ref().and_then(|m| m["score_after"].as_u64()).unwrap_or(0),
            "examTotal": active_meta.as_ref().and_then(|m| m["exam_total"].as_u64()).unwrap_or(0),
            "receipts": active_meta.as_ref().and_then(|m| m["receipts"].as_array()).cloned().unwrap_or_default(),
        });
        sync_account_memory_best_effort(&parsed_origin, &api_key, &summary);
    }

    Ok(json!({
        "ok": true,
        "undoneRunId": undone_run_id,
        "activeRunId": restored_run_id,
        "adapterRestored": adapter_restored,
        "calibrationRestored": cal_restored,
        "restoredOverrides": unmarked,
        "reloaded": reloaded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::for_you::upsert_override_row;
    use crate::http::Server;
    use std::net::Ipv4Addr;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn api_key_discovery_honors_exact_five_tier_precedence_and_saves_mode_0600() {
        let dir = std::env::temp_dir().join(format!("for-you-learn-keys-{}", crate::random::uuid()));
        let cfg = dir.join("xdg-config");
        std::fs::create_dir_all(cfg.join("ghost")).unwrap();
        std::fs::create_dir_all(cfg.join("for-you")).unwrap();

        let mut env = Env::from([("XDG_CONFIG_HOME".into(), cfg.to_string_lossy().into_owned())]);

        // Tier 5: $XDG_CONFIG_HOME/ghost/summonghost-key
        private_file::write_text_atomic(&cfg.join("ghost/summonghost-key"), "sg_live_tier5_ghost\n").unwrap();
        assert_eq!(resolve_summonghost_key(&env, &dir).unwrap().0, "sg_live_tier5_ghost");

        // Tier 4: $XDG_CONFIG_HOME/for-you/summonghost-key
        private_file::write_text_atomic(&cfg.join("for-you/summonghost-key"), "sg_live_tier4_foryou\n").unwrap();
        assert_eq!(resolve_summonghost_key(&env, &dir).unwrap().0, "sg_live_tier4_foryou");

        // Tier 3: `save_summonghost_key` -> $XDG_CONFIG_HOME/summonghost/api-key (mode 0600)
        let saved = save_summonghost_key(&env, &dir, "  sg_live_tier3_shared  ").unwrap();
        assert_eq!(saved, cfg.join("summonghost/api-key"));
        assert_eq!(std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(resolve_summonghost_key(&env, &dir).unwrap().0, "sg_live_tier3_shared");

        // Tier 2: SG_API_KEY
        env.insert("SG_API_KEY".into(), "sg_live_tier2_env".into());
        assert_eq!(resolve_summonghost_key(&env, &dir).unwrap().0, "sg_live_tier2_env");

        // Tier 1: SUMMONGHOST_API_KEY
        env.insert("SUMMONGHOST_API_KEY".into(), "sg_live_tier1_env".into());
        assert_eq!(resolve_summonghost_key(&env, &dir).unwrap().0, "sg_live_tier1_env");

        assert!(save_summonghost_key(&env, &dir, "bad key with spaces").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn learn_cli_now_exam_receipts_mirror_gate_rejection_and_fast_undo_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("for-you-learn-e2e-{}", crate::random::uuid()));
        let cfg_dir = dir.join("config");
        let data_dir = dir.join("data");
        let state_dir = dir.join("state");
        let fy_data = data_dir.join("for-you");
        let mirror_adapters = data_dir.join("ghost-decision/adapters");
        std::fs::create_dir_all(&fy_data).unwrap();
        std::fs::create_dir_all(&mirror_adapters).unwrap();

        // Seed an initial pre-consolidation calibration.json so `--now` -> `--undo` verifies calibration.prev.json swap.
        let mut initial_cal = calibration::CalibrationFile::default();
        initial_cal.sender_keep_shift.insert("gmail:receipts@stripe.com".into(), 1.25);
        calibration::save_calibration(&fy_data, &initial_cal, false).unwrap();

        // Seed 10 overrides first (below the 25-override threshold).
        let db = SqliteDb::open(fy_data.join(STATE_DB_FILENAME)).unwrap();
        let insert_override = |idx: usize| {
            let is_keep = idx.is_multiple_of(2);
            let outcome = if is_keep { if idx.is_multiple_of(4) { "undone" } else { "handled" } } else { "dismissed" };
            let sender = if is_keep {
                format!("Stripe {} <billing{}@stripe.com>", idx % 3, idx % 3)
            } else {
                format!("Promo {} <news{}@promo.example>", idx % 3, idx % 3)
            };
            let addr = if is_keep { format!("billing{}@stripe.com", idx % 3) } else { format!("news{}@promo.example", idx % 3) };
            let title = if is_keep { format!("Stripe receipt #{idx}") } else { format!("Promo newsletter #{idx}") };
            let ov = DecisionOverride {
                fingerprint: format!("fp_override_{idx:04}"),
                item_id: format!("source:gmail:{idx}"),
                source: "gmail".into(),
                kind: "source".into(),
                from_address: addr,
                state: json!({
                    "today": "2027-01-02",
                    "kind": "source",
                    "source": "gmail",
                    "from": sender,
                    "title": title,
                    "snippet": format!("Body for item {idx}"),
                    "due": Value::Null,
                }),
                model_scores: json!({
                    "model": "llama.cpp/ghost-decision-0.8b",
                    "keep": if is_keep { 0.15 } else { 0.82 },
                    "rawKeep": if is_keep { 0.15 } else { 0.82 },
                    "action": if is_keep { "archive" } else { "fyi" },
                    "confidence": 0.85,
                    "autoClear": if is_keep { 0.88 } else { 0.05 },
                    "rawAutoClear": if is_keep { 0.88 } else { 0.05 },
                    "priority": if is_keep { 0.4 } else { 2.4 },
                    "safetyRisk": 0.50,
                    "blockProb": 0.01,
                    "kept": !is_keep,
                    "scoredAt": 1_700_000_000_000i64 + (idx as i64) * 1000,
                }),
                outcome: outcome.into(),
                at: 1_700_000_010_000i64 + (idx as i64) * 1000,
                consolidated_run_id: None,
            };
            let conn = db.lock();
            upsert_override_row(&conn, &ov).unwrap();
        };
        for i in 0..10 {
            insert_override(i);
        }

        // Mock local `/v1/systemone` server that inspects `active.gguf` on disk to simulate before/after LoRA swap!
        let primary_adapter_gguf = state_dir.join("omarchy/agent-local/adapters/ghost-decision-0.8b/active.gguf");
        let llama_adapter_check = primary_adapter_gguf.clone();
        let mock_llama =
            Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/v1/models") => {
                    res.json(
                        200,
                        &json!({
                            "data": [{
                                "id": "ghost-decision-0.8b",
                                "name": "Ghost Decision 0.8B",
                                "n_ctx": 8192,
                                "architecture": { "output_modalities": ["decisions"] }
                            }]
                        }),
                    );
                }
                ("POST", "/v1/systemone") => {
                    let body_bytes = req.read_optional_body(512 * 1024).unwrap_or_default();
                    let payload: Value = serde_json::from_slice(&body_bytes).unwrap_or_default();
                    let title = payload["state"]["title"].as_str().unwrap_or("");
                    let adapter_loaded = llama_adapter_check.is_file();
                    let is_receipt = title.contains("receipt");
                    let (keep, action, clear, prio) = if adapter_loaded {
                        if is_receipt { (0.92, "handle", 0.02, 3.0) } else { (0.08, "dismiss", 0.05, 0.4) }
                    } else if is_receipt {
                        (0.15, "archive", 0.88, 0.4)
                    } else {
                        (0.82, "handle", 0.05, 2.5)
                    };
                    res.json(
                        200,
                        &json!({
                            "answers": {
                                "needs_attention": { "type": "noul", "noul": keep },
                                "action": {
                                    "type": "choice",
                                    "choice": action,
                                    "confidence": 0.90,
                                    "probabilities": {
                                        "archive": if action == "archive" { 0.90 } else { 0.025 },
                                        "dismiss": if action == "dismiss" { 0.90 } else { 0.025 },
                                        "fyi": 0.025,
                                        "handle": if action == "handle" { 0.90 } else { 0.025 },
                                        "junk": 0.025
                                    }
                                },
                                "auto_clear": { "type": "noul", "noul": clear },
                                "loss_risk": { "type": "noul", "noul": 0.50 },
                                "block_sender": { "type": "noul", "noul": 0.01 },
                                "priority": { "type": "score", "score": prio, "confidence": 0.88 }
                            }
                        }),
                    );
                }
                _ => res.json(404, &json!({ "error": "not found" })),
            })
            .unwrap();

        // Mock `SUMMONGHOST_ORIGIN` server.
        #[derive(Default)]
        struct SgMockState {
            run_seq: usize,
            polls_for_current: usize,
            mode: String, // "ok", "bad_sha", "failed_gate"
            last_create_body: Option<Value>,
            last_memory_put: Option<Value>,
            current_bytes: Vec<u8>,
            current_sha: String,
        }
        let gguf_v1 = b"GGUF\x03\x00\x00\x00mock-lora-weights-v1-personal-for-you".to_vec();
        let sha_v1 = sha256_hex(&gguf_v1);
        let sg_state = Arc::new(Mutex::new(SgMockState {
            run_seq: 0,
            polls_for_current: 0,
            mode: "ok".into(),
            last_create_body: None,
            last_memory_put: None,
            current_bytes: gguf_v1.clone(),
            current_sha: sha_v1.clone(),
        }));
        let sg_state_srv = sg_state.clone();
        let auth_failures = Arc::new(AtomicUsize::new(0));
        let auth_failures_srv = auth_failures.clone();

        let mock_sg = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.header("authorization") != Some("Bearer sg_live_cli_key_99") {
                auth_failures_srv.fetch_add(1, Ordering::SeqCst);
                res.json(401, &json!({ "error": { "message": "Invalid SummonGhost API key." } }));
                return;
            }
            let segs = req.segments();
            match (req.method.as_str(), segs.as_slice()) {
                ("POST", ["api", "training", "runs"]) => {
                    let raw = req.read_optional_body(2 * 1_048_576).unwrap();
                    let body: Value = serde_json::from_slice(&raw).unwrap();
                    let mut st = sg_state_srv.lock().unwrap();
                    st.run_seq += 1;
                    st.polls_for_current = 0;
                    st.last_create_body = Some(body);
                    let run_id = format!("run_{}", st.run_seq);
                    res.json(201, &json!({ "run": { "id": run_id, "status": "queued" } }));
                }
                ("GET", ["api", "training", "runs", run_id]) => {
                    let mut st = sg_state_srv.lock().unwrap();
                    st.polls_for_current += 1;
                    if st.polls_for_current == 1 {
                        res.json(200, &json!({ "run": { "id": run_id, "status": "training" } }));
                        return;
                    }
                    match st.mode.as_str() {
                        "failed_gate" => {
                            res.json(200, &json!({ "run": { "id": run_id, "status": "failed_gate", "promotionPassed": false } }));
                        }
                        "bad_sha" => {
                            res.json(
                                200,
                                &json!({
                                    "run": {
                                        "id": run_id,
                                        "status": "succeeded",
                                        "promotionPassed": true,
                                        "baseRevision": DEFAULT_BASE_REVISION,
                                        "artifactSha256": "0000000000000000000000000000000000000000000000000000000000000000"
                                    }
                                }),
                            );
                        }
                        _ => {
                            res.json(
                                200,
                                &json!({
                                    "run": {
                                        "id": run_id,
                                        "status": "succeeded",
                                        "promotionPassed": true,
                                        "baseRevision": DEFAULT_BASE_REVISION,
                                        "artifactSha256": st.current_sha
                                    }
                                }),
                            );
                        }
                    }
                }
                ("GET", ["api", "training", "runs", _run_id, "download"]) => {
                    let bytes = sg_state_srv.lock().unwrap().current_bytes.clone();
                    res.bytes(200, &[("content-type", "application/octet-stream")], &bytes);
                }
                ("PUT", ["api", "account", "memory"]) => {
                    let raw = req.read_optional_body(256 * 1024).unwrap();
                    let body: Value = serde_json::from_slice(&raw).unwrap();
                    sg_state_srv.lock().unwrap().last_memory_put = Some(body);
                    res.json(200, &json!({ "ok": true }));
                }
                _ => res.json(404, &json!({ "error": "not found" })),
            }
        })
        .unwrap();

        let env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), cfg_dir.to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), data_dir.to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), state_dir.to_string_lossy().into_owned()),
            ("SUMMONGHOST_ORIGIN".into(), format!("http://127.0.0.1:{}", mock_sg.address.port())),
            ("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock_llama.address.port())),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("FOR_YOU_LEARN_POLL_MS".into(), "5".into()),
            ("FOR_YOU_NO_SERVICE_RELOAD".into(), "1".into()),
        ]);

        let run_cli = |args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut rt = crate::cli::Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = crate::cli::main(&owned, &mut rt);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        // 1. `--help` advertises `learn` with clean, zero-jargon summary.
        let (h_code, h_out, _) = run_cli(&["--help"]);
        assert_eq!(h_code, 0);
        assert!(h_out.contains("learn"), "{h_out}");

        // 2. Save key via `for-you learn --key <sg_live_...>`.
        let (k_code, k_out, k_err) = run_cli(&["learn", "--key", "sg_live_cli_key_99"]);
        assert_eq!(k_code, 0, "{k_err}");
        assert!(k_out.contains("Saved SummonGhost key"));
        assert_eq!(std::fs::metadata(cfg_dir.join("summonghost/api-key")).unwrap().permissions().mode() & 0o777, 0o600);

        // 3. With only 10 overrides (< 25), `for-you learn --now` refuses cleanly without hitting the network.
        let (low_code, _, low_err) = run_cli(&["learn", "--now"]);
        assert_ne!(low_code, 0);
        assert!(low_err.contains("10/25"), "{low_err}");
        assert_eq!(sg_state.lock().unwrap().run_seq, 0);

        // 4. Add remaining 20 overrides (total = 30 >= 25) and run `for-you learn --now` (human output + status check).
        for i in 10..30 {
            insert_override(i);
        }
        let (now_code, now_human, now_err) = run_cli(&["learn", "--now"]);
        assert_eq!(now_code, 0, "stderr: {now_err}");
        assert!(now_human.contains("Updated For you · 6/6 on your recent calls (+6)"), "{now_human}");
        assert!(now_human.contains("Keeps receipts & updates from"), "{now_human}");
        assert!(now_human.contains("Clears dismissed updates from"), "{now_human}");
        for banned_jargon in ["LoRA", "GGUF", "Q8_0", "shard", "epoch", "L4", "tokens"] {
            assert!(!now_human.contains(banned_jargon), "UI output leaked ML jargon {banned_jargon}: {now_human}");
        }

        // Verify 80/20 holdout & uploaded payload on mock server.
        {
            let st = sg_state.lock().unwrap();
            let create_body = st.last_create_body.as_ref().unwrap();
            assert_eq!(create_body["targetModel"], "ghost-decision-0.8b");
            assert_eq!(create_body["overrideCount"], 30);
            let lines: Vec<Value> = create_body["shardText"].as_str().unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert_eq!(lines.len(), 24, "80% of 30 overrides uploaded, 20% (6) held out locally");
            assert!(lines.iter().all(|r| r["track"] == "ambient" && r["questions"].is_object()));

            let mem = st.last_memory_put.as_ref().expect("must PUT /api/account/memory");
            assert_eq!(mem["summary"]["activeRunId"], "run_1");
            assert_eq!(mem["summary"]["scoreBefore"], 0);
            assert_eq!(mem["summary"]["scoreAfter"], 6);
            assert_eq!(mem["summary"]["examTotal"], 6);
            assert_eq!(mem["summary"]["pendingOverrides"], 0);
        }

        // Verify primary & mirror adapter directories + active.json schema + mode 0600 + calibration.prev.json.
        let primary_dir = state_dir.join("omarchy/agent-local/adapters/ghost-decision-0.8b");
        for adir in [&primary_dir, &mirror_adapters] {
            assert_eq!(std::fs::read(adir.join("active.gguf")).unwrap(), gguf_v1);
            assert_eq!(std::fs::metadata(adir.join("active.gguf")).unwrap().permissions().mode() & 0o777, 0o600);
            let meta: Value = serde_json::from_str(&std::fs::read_to_string(adir.join("active.json")).unwrap()).unwrap();
            assert_eq!(meta["sha256"], sha_v1);
            assert_eq!(meta["base_revision"], DEFAULT_BASE_REVISION);
            assert_eq!(meta["run_id"], "run_1");
            assert_eq!(meta["score_before"], 0);
            assert_eq!(meta["score_after"], 6);
            assert_eq!(meta["exam_total"], 6);
            assert!(!meta["receipts"].as_array().unwrap().is_empty());
        }
        assert!(fy_data.join("calibration.prev.json").is_file());

        // 4b. Undoing the very first update (`run_1`) detaches `active.gguf` cleanly back to base weights
        // and restores pre-update `calibration.json` + pending overrides; re-running `--now` re-installs cleanly!
        let (first_undo_code, first_undo_raw, first_undo_err) = run_cli(&["learn", "--undo", "--json"]);
        assert_eq!(first_undo_code, 0, "{first_undo_err}");
        let first_undo: Value = serde_json::from_str(&first_undo_raw).unwrap();
        assert_eq!(first_undo["undoneRunId"], "run_1");
        assert!(first_undo["activeRunId"].is_null());
        assert!(!primary_dir.join("active.gguf").exists(), "1st-update undo detaches active.gguf back to base");
        assert!(!mirror_adapters.join("active.gguf").exists());
        assert_eq!(calibration::load_calibration(&fy_data), initial_cal);

        let (re_code, _, re_err) = run_cli(&["learn", "--now"]);
        assert_eq!(re_code, 0, "{re_err}");
        let active_v1_re: Value = serde_json::from_str(&std::fs::read_to_string(primary_dir.join("active.json")).unwrap()).unwrap();
        assert_eq!(active_v1_re["run_id"], "run_2");

        // 5. Bad SHA-256 and `failed_gate` must fail closed without overwriting `run_2`!
        sg_state.lock().unwrap().mode = "bad_sha".into();
        let (bad_sha_code, _, bad_sha_err) = run_cli(&["learn", "--now", "--force"]);
        assert_ne!(bad_sha_code, 0);
        assert!(bad_sha_err.contains("Checksum mismatch"), "{bad_sha_err}");
        let still_v1: Value = serde_json::from_str(&std::fs::read_to_string(primary_dir.join("active.json")).unwrap()).unwrap();
        assert_eq!(still_v1["run_id"], "run_2");

        sg_state.lock().unwrap().mode = "failed_gate".into();
        let (gate_code, _, gate_err) = run_cli(&["learn", "--now", "--force"]);
        assert_ne!(gate_code, 0);
        assert!(gate_err.contains("kept unchanged"), "{gate_err}");
        let still_v1_after_gate: Value = serde_json::from_str(&std::fs::read_to_string(primary_dir.join("active.json")).unwrap()).unwrap();
        assert_eq!(still_v1_after_gate["run_id"], "run_2");

        // 6. Second valid update (`run_5`) archives `run_2` into `previous.{gguf,json}`, and `for-you learn --undo` swaps back in < 1 s!
        let gguf_v2 = b"GGUF\x03\x00\x00\x00mock-lora-weights-v2-personal-for-you".to_vec();
        let sha_v2 = sha256_hex(&gguf_v2);
        {
            let mut st = sg_state.lock().unwrap();
            st.mode = "ok".into();
            st.current_bytes = gguf_v2.clone();
            st.current_sha = sha_v2.clone();
        }
        let (v2_code, v2_json_raw, v2_err) = run_cli(&["learn", "--now", "--force", "--json"]);
        assert_eq!(v2_code, 0, "{v2_err}");
        let v2_json: Value = serde_json::from_str(&v2_json_raw).unwrap();
        assert_eq!(v2_json["runId"], "run_5");
        assert_eq!(v2_json["previousRunId"], "run_2");
        assert_eq!(std::fs::read(primary_dir.join("active.gguf")).unwrap(), gguf_v2);
        assert_eq!(std::fs::read(primary_dir.join("previous.gguf")).unwrap(), gguf_v1);

        let undo_t0 = Instant::now();
        let (undo_code, undo_raw, undo_err) = run_cli(&["learn", "--undo", "--json"]);
        let undo_elapsed = undo_t0.elapsed();
        assert_eq!(undo_code, 0, "{undo_err}");
        assert!(undo_elapsed < Duration::from_secs(1), "learn --undo took {undo_elapsed:?}");
        let undo_json: Value = serde_json::from_str(&undo_raw).unwrap();
        assert_eq!(undo_json["undoneRunId"], "run_5");
        assert_eq!(undo_json["activeRunId"], "run_2");
        assert_eq!(std::fs::read(primary_dir.join("active.gguf")).unwrap(), gguf_v1);
        assert_eq!(std::fs::read(mirror_adapters.join("active.gguf")).unwrap(), gguf_v1);
        assert_eq!(auth_failures.load(Ordering::SeqCst), 0);

        // 7. Plain-English receipts cover `urgent` and `not_urgent` / false-immediate demotions with zero ML jargon.
        let urg_ov = DecisionOverride {
            fingerprint: "fp-urg-99".into(),
            item_id: "inbox:whatsapp:courier".into(),
            source: "whatsapp".into(),
            kind: "inbox".into(),
            from_address: "courier".into(),
            state: json!({ "source": "whatsapp", "kind": "inbox", "from": "Courier", "title": "At front door" }),
            model_scores: json!({ "keep": 0.90, "rawKeep": 0.90, "immediate": 0.20, "rawImmediate": 0.20 }),
            outcome: "urgent".into(),
            at: 1_700_000_000_000,
            consolidated_run_id: None,
        };
        let not_urg_ov = DecisionOverride {
            fingerprint: "fp-noturg-99".into(),
            item_id: "source:gmail:bot".into(),
            source: "gmail".into(),
            kind: "source".into(),
            from_address: "alerts@noisy.example".into(),
            state: json!({ "source": "gmail", "kind": "source", "from": "alerts@noisy.example", "title": "Flash update" }),
            model_scores: json!({ "keep": 0.85, "rawKeep": 0.85, "immediate": 0.82, "rawImmediate": 0.82 }),
            outcome: "not_urgent".into(),
            at: 1_700_000_000_001,
            consolidated_run_id: None,
        };
        let imm_receipts = build_plain_english_receipts(&[&urg_ov, &not_urg_ov]);
        assert_eq!(
            imm_receipts,
            vec![
                "Alerts you right away for deliveries & imminent meetings".to_string(),
                "Stops interrupting you right away for updates from 1 sender".to_string(),
            ]
        );

        mock_sg.close();
        mock_llama.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
