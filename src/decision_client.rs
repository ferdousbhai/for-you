//! Pure-Rust decision-model (`classifier`) HTTP client over `http::send`
//! (`libcurl` TLS + plain loopback TCP).
//!
//! Supports:
//! - Direct Google `google/gemini-decision-2` (default) and other `google/gemini-decision-*` models (`POST <base>/decisions`)
//! - Local `llama.cpp` native decision models (`POST <root>/v1/systemone`,
//!   models whose `/v1/models` `output_modalities` includes `"decisions"`),
//!   auto-discovered from `omarchy-local-ai` (`status.json` `kind == "decision"`)
//!   or `LLAMA_DECISION_BASE_URL` / `:9932` / `:9931`
use crate::abort::Abort;
use crate::decision::{DecisionItem, DecisionRequest, DecisionResponse, NO_DECISION_MODEL};
use crate::env::{Env, var};
use crate::http::{Address, KeepAlive, TextResponse, parse_retry_after, retry_delay, send_pooled_text, shared_pool};
use crate::turn::{Answering, Usage};
use crate::xdg::{Base, base_dir};
use serde_json::{Map, Value, json};
use std::io::Read;
#[cfg(test)]
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DEFAULT_GOOGLE_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_LLAMA_BASE_URL: &str = "http://127.0.0.1:9931";
const DEFAULT_LLAMA_DECISION_BASE_URL: &str = "http://127.0.0.1:9932";
pub const GOOGLE_MODEL_ID: &str = "gemini-decision-2";
pub const GOOGLE_MODEL_SPEC: &str = "google/gemini-decision-2";
const GOOGLE_MODEL_NAME: &str = "Gemini Decision 2";
const GOOGLE_CONTEXT_WINDOW: u64 = 262_144;
/// Input pricing in USD per 1M tokens for `google/gemini-decision-2`.
const GOOGLE_INPUT_COST_PER_M: f64 = 0.10;
const LLAMA_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
const LOCAL_PROBE_TTL: Duration = Duration::from_secs(5);
const LOCAL_DECISION_TIMEOUT: Duration = Duration::from_secs(60);
const CLOUD_TIMEOUT: Duration = Duration::from_secs(60);
const CLOUD_CONCURRENCY: usize = 12;
const CLOUD_POOL_IDLE_TTL: Duration = Duration::from_secs(45);
const CLOUD_MAX_RETRIES: usize = 2;
const MAX_RESPONSE_BYTES: u64 = 4 * 1_048_576;

const DECISION_WAY_OUT: &str =
    "To use another decision model, run `for-you decide model <provider>/<model>` (`for-you decide model list` shows them).";

/// One available decision model discovered locally or via configured credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedDecisionModel {
    pub provider: String,
    pub model: String,
    pub name: String,
    pub api: String,
    pub context: Option<u64>,
    pub local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LlamaModel {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) root: String,
    pub(crate) context: Option<u64>,
    api_key: Option<String>,
    recipe: Option<String>,
    native_decision: bool,
    chat_capable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LlamaTarget {
    root: String,
    api_key: Option<String>,
    recipe: Option<String>,
    display_name: Option<String>,
    ctx_hint: Option<u64>,
}

/// Recipe IDs in `omarchy-local-ai` are lowercase alphanumeric segments joined by single `.` or `-`.
fn is_valid_recipe_id(rid: &str) -> bool {
    !rid.is_empty() && rid.split(['.', '-']).all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// Shared `flock(LOCK_SH)` hold on `$HOME/.local/state/omarchy/agent-local/holds/<rid>`.
/// Prevents `omarchy models stop --unless-used` from evicting an `omarchy-local-ai` decision model mid-request.
/// Never unlinked on drop (unlinking breaks inode identity against `LOCK_EX | LOCK_NB`).
struct OmarchyHold {
    _file: Option<std::fs::File>,
}

impl OmarchyHold {
    fn acquire(home: &Path, recipe: &str) -> Self {
        use std::os::unix::io::AsRawFd;
        if !is_valid_recipe_id(recipe) {
            return Self { _file: None };
        }
        let holds_dir = home.join(".local/state/omarchy/agent-local/holds");
        if std::fs::create_dir_all(&holds_dir).is_err() {
            return Self { _file: None };
        }
        let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(holds_dir.join(recipe)) else {
            return Self { _file: None };
        };
        loop {
            // SAFETY: `file.as_raw_fd()` is an open descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
            if rc == 0 {
                return Self { _file: Some(file) };
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return Self { _file: None };
            }
        }
    }
}

impl Drop for OmarchyHold {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        if let Some(file) = &self._file {
            // Explicitly unlock so a concurrent fork() in another thread before exec() cannot linger the hold.
            // SAFETY: `file.as_raw_fd()` is an open descriptor owned by `self`.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedUrl {
    pub(crate) tls: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) base_path: String,
}

impl ParsedUrl {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | '@')) {
            return Err(format!("Invalid characters in URL \"{raw}\"."));
        }
        let (tls, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = trimmed.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(format!("Unsupported URL scheme in \"{raw}\" (expected http:// or https://)."));
        };
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, ""),
        };
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
            let (ipv6, tail) = after_bracket.split_once(']').ok_or_else(|| format!("Invalid IPv6 host in \"{raw}\"."))?;
            let port = match tail.strip_prefix(':') {
                Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(|| format!("Invalid port in \"{raw}\"."))?,
                None if tail.is_empty() => default_port,
                None => return Err(format!("Invalid host in \"{raw}\".")),
            };
            (ipv6.to_string(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(|| format!("Invalid port in \"{raw}\"."))?;
            (h.to_string(), port)
        } else {
            (authority.to_string(), default_port)
        };
        if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(format!("Missing host in \"{raw}\"."));
        }
        Ok(Self { tls, host, port, base_path: path.trim_end_matches('/').to_string() })
    }

    pub(crate) fn is_loopback(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost") || self.host == "::1" || self.host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub(crate) fn target(&self, suffix: &str) -> String {
        let clean = suffix.trim_start_matches('/');
        if self.base_path.is_empty() { format!("/{clean}") } else { format!("{}/{clean}", self.base_path) }
    }
}

fn normalize_llama_root(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string()
}

#[cfg(test)]
pub(crate) fn llama_root(env: &Env) -> String {
    normalize_llama_root(var(env, "LLAMA_BASE_URL").unwrap_or(DEFAULT_LLAMA_BASE_URL))
}

fn valid_api_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !trimmed.chars().any(char::is_control)).then(|| trimmed.to_string())
}

pub(crate) fn llama_api_key(env: &Env) -> Option<String> {
    var(env, "LLAMA_API_KEY").and_then(valid_api_key)
}

fn read_omarchy_local_key(home: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(home.join(".config/omarchy/agent-local/key")).ok()?.take(16 * 1024).read_to_string(&mut text).ok()?;
    valid_api_key(&text)
}

/// Active `kind == "decision"` models published by `omarchy-local-ai` in
/// `$HOME/.local/state/omarchy/agent-local/status.json`.
fn omarchy_decision_targets(home: &Path) -> Vec<LlamaTarget> {
    let mut text = String::new();
    let Ok(file) = std::fs::File::open(home.join(".local/state/omarchy/agent-local/status.json")) else {
        return Vec::new();
    };
    if file.take(4 << 20).read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(models) = parsed["models"].as_object() else {
        return Vec::new();
    };
    let key = read_omarchy_local_key(home);
    let mut out = Vec::new();
    for (rid, entry) in models {
        if entry["kind"].as_str() != Some("decision") || entry["unit"].as_str() != Some("active") {
            continue;
        }
        let raw_endpoint = entry["endpoint"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| entry["port"].as_u64().filter(|p| *p > 0 && *p <= u16::MAX as u64).map(|p| format!("http://127.0.0.1:{p}")));
        let Some(raw_endpoint) = raw_endpoint else { continue };
        let root = normalize_llama_root(&raw_endpoint);
        if !ParsedUrl::parse(&root).is_ok_and(|u| u.is_loopback()) {
            continue;
        }
        let display_name = entry["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let ctx_hint = entry["ctx"].as_u64().filter(|n| *n > 0);
        out.push(LlamaTarget { root, api_key: key.clone(), recipe: Some(rid.clone()), display_name, ctx_hint });
    }
    out
}

fn llama_decision_targets(env: &Env, home: &Path) -> Vec<LlamaTarget> {
    let decision_key = || var(env, "LLAMA_DECISION_API_KEY").or_else(|| var(env, "LLAMA_API_KEY")).and_then(valid_api_key);
    if let Some(raw) = var(env, "LLAMA_DECISION_BASE_URL") {
        return vec![LlamaTarget { root: normalize_llama_root(raw), api_key: decision_key(), recipe: None, display_name: None, ctx_hint: None }];
    }
    if let Some(raw) = var(env, "LLAMA_BASE_URL") {
        return vec![LlamaTarget { root: normalize_llama_root(raw), api_key: llama_api_key(env), recipe: None, display_name: None, ctx_hint: None }];
    }
    let mut targets = omarchy_decision_targets(home);
    for (root, api_key) in [(DEFAULT_LLAMA_DECISION_BASE_URL.to_string(), decision_key()), (DEFAULT_LLAMA_BASE_URL.to_string(), llama_api_key(env))] {
        if !targets.iter().any(|existing| existing.root == root) {
            targets.push(LlamaTarget { root, api_key, recipe: None, display_name: None, ctx_hint: None });
        }
    }
    targets
}

fn google_base_url(_env: &Env) -> String {
    #[cfg(test)]
    if let Some(raw) = var(_env, "GOOGLE_DECISIONS_BASE_URL") {
        return raw.trim().trim_end_matches('/').to_string();
    }
    DEFAULT_GOOGLE_BASE_URL.to_string()
}

/// Resolve the Google API key from env (`GEMINI_API_KEY`, `GOOGLE_API_KEY`),
/// `~/.config/for-you/gemini-api-key`, or read-only fallback `~/.config/ghost/gemini-api-key`.
pub fn resolve_google_api_key(env: &Env, home: &Path) -> Option<String> {
    for key in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
        if let Some(val) = var(env, key).and_then(valid_api_key) {
            return Some(val);
        }
    }
    let cfg_root = base_dir(env, Base::Config, home);
    for dir_name in ["for-you", "ghost"] {
        let key_file = cfg_root.join(dir_name).join("gemini-api-key");
        if let Ok(Some(text)) = crate::private_file::read_text(&key_file)
            && let Some(val) = valid_api_key(&text)
        {
            return Some(val);
        }
    }
    None
}

fn post_json_keep_alive(
    conn: &mut KeepAlive,
    parsed: &ParsedUrl,
    suffix: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout: Duration,
    abort: &Abort,
) -> Result<TextResponse, String> {
    let encoded = serde_json::to_vec(body).map_err(|e| format!("Failed to encode JSON request: {e}"))?;
    let target = parsed.target(suffix);
    conn.send_text_with_headers("POST", &target, headers, Some(&encoded), Some(timeout), Some(abort), MAX_RESPONSE_BYTES).map_err(|e| e.to_string())
}

fn http_json(
    parsed: &ParsedUrl,
    method: &str,
    suffix: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
    timeout: Option<Duration>,
    abort: Option<&Abort>,
) -> Result<(u16, String), String> {
    let encoded = match body {
        Some(v) => Some(serde_json::to_vec(v).map_err(|e| format!("Failed to encode JSON request: {e}"))?),
        None => None,
    };
    let target = parsed.target(suffix);
    let (status, _, text) = send_pooled_text(
        Address::Named { host: &parsed.host, port: parsed.port, tls: parsed.tls },
        method,
        &target,
        headers,
        encoded.as_deref(),
        timeout,
        abort,
        MAX_RESPONSE_BYTES,
    )
    .map_err(|e| e.to_string())?;
    Ok((status, text))
}

fn extract_error_detail(body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
            .or_else(|| parsed.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return msg.to_string();
    }
    let trimmed = body.trim();
    if trimmed.len() > 240 { format!("{}…", crate::text::prefix(trimmed, 240)) } else { trimmed.to_string() }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

/// Probe one `llama.cpp` server/router (`/v1/models`) for native decision and chat models.
fn discover_llama_models_at(target: &LlamaTarget) -> Vec<LlamaModel> {
    let Ok(parsed) = ParsedUrl::parse(&target.root) else { return Vec::new() };
    let auth_header = target.api_key.as_deref().map(|k| format!("Bearer {k}"));
    let mut headers: Vec<(&str, &str)> = vec![("accept", "application/json")];
    if let Some(auth) = auth_header.as_deref() {
        headers.push(("authorization", auth));
    }
    let Ok((status, text)) = http_json(&parsed, "GET", "/v1/models", &headers, None, Some(LLAMA_PROBE_TIMEOUT), None) else {
        return Vec::new();
    };
    if !(200..300).contains(&status) {
        return Vec::new();
    }
    let Ok(body) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let list = body["data"].as_array().or_else(|| body["models"].as_array()).map(Vec::as_slice).unwrap_or_default();
    let mut found = Vec::new();
    for entry in list {
        let id = entry["id"].as_str().or_else(|| entry["name"].as_str()).map(str::trim).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let modalities = entry["architecture"]["output_modalities"].as_array().or_else(|| entry["meta"]["output_modalities"].as_array());
        let native_decision = modalities.is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("decisions")));
        let chat_capable = match modalities {
            Some(arr) if !arr.is_empty() => arr.iter().any(|v| v.as_str() == Some("text")) || !native_decision,
            _ => true,
        };
        let context = entry["n_ctx"]
            .as_u64()
            .or_else(|| entry["meta"]["n_ctx"].as_u64())
            .or_else(|| entry["contextWindow"].as_u64())
            .or_else(|| entry["meta"]["n_ctx_train"].as_u64())
            .or_else(|| entry["n_ctx_train"].as_u64())
            .filter(|n| *n > 0)
            .or(target.ctx_hint);
        let api_name = entry["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let name = match api_name {
            Some(n) if n != id => n.to_string(),
            _ => target.display_name.clone().unwrap_or_else(|| id.to_string()),
        };
        found.push(LlamaModel {
            id: id.to_string(),
            name,
            root: target.root.clone(),
            context,
            api_key: target.api_key.clone(),
            recipe: target.recipe.clone(),
            native_decision,
            chat_capable,
        });
    }
    found
}

fn discover_llama_models_for_decisions(env: &Env, home: &Path) -> Vec<LlamaModel> {
    let mut found = Vec::new();
    for target in llama_decision_targets(env, home) {
        found.extend(discover_llama_models_at(&target));
    }
    found
}

fn native_decision_only(models: Vec<LlamaModel>) -> Vec<LlamaModel> {
    let mut out = Vec::new();
    for model in models {
        if model.native_decision && !out.iter().any(|existing: &LlamaModel| existing.id == model.id) {
            out.push(model);
        }
    }
    out
}

/// Reachable local `llama.cpp` native decision models (`output_modalities` includes `"decisions"`).
/// Short-circuits once an earlier target (e.g. an active `omarchy-local-ai` decision unit or port 9932) advertises a native decision model.
pub(crate) fn discover_llama_decision_models(env: &Env, home: &Path) -> Vec<LlamaModel> {
    let mut found = Vec::new();
    for target in llama_decision_targets(env, home) {
        let native = native_decision_only(discover_llama_models_at(&target));
        if !native.is_empty() {
            found.extend(native);
            break;
        }
    }
    found
}

/// Reachable local `llama.cpp` chat-capable models (excluding decision-only models like `qev-0.8b` or `Julia-1`).
#[cfg(test)]
pub(crate) fn discover_llama_chat_models(env: &Env) -> Vec<LlamaModel> {
    let target = LlamaTarget { root: llama_root(env), api_key: llama_api_key(env), recipe: None, display_name: None, ctx_hint: None };
    discover_llama_models_at(&target).into_iter().filter(|m| m.chat_capable).collect()
}

/// Parse a `google/gemini-decision-*` spec into its bare Google API model ID.
pub fn parse_google_decision_model(spec: &str) -> Option<&str> {
    let model_id = spec.strip_prefix("google/")?;
    let ver = model_id.strip_prefix("gemini-decision-")?;
    (!ver.is_empty() && ver.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))).then_some(model_id)
}

fn google_model_display_name(model_id: &str) -> String {
    if model_id == GOOGLE_MODEL_ID {
        return GOOGLE_MODEL_NAME.to_string();
    }
    if let Some(ver) = model_id.strip_prefix("gemini-decision-") { format!("Gemini Decision {ver}") } else { model_id.to_string() }
}

/// List reachable local native `llama.cpp` decision models plus `google/gemini-decision-2` (when a Google key is configured).
pub fn list_decision_models(env: &Env, home: &Path, search: &[String]) -> Vec<ListedDecisionModel> {
    let mut combined: Vec<ListedDecisionModel> = discover_llama_decision_models(env, home)
        .into_iter()
        .map(|m| {
            let local = ParsedUrl::parse(&m.root).is_ok_and(|u| u.is_loopback());
            ListedDecisionModel {
                provider: "llama.cpp".to_string(),
                model: m.id,
                name: m.name,
                api: "typesafe-system-one".to_string(),
                context: m.context,
                local,
            }
        })
        .collect();
    if resolve_google_api_key(env, home).is_some() {
        combined.push(ListedDecisionModel {
            provider: "google".to_string(),
            model: GOOGLE_MODEL_ID.to_string(),
            name: GOOGLE_MODEL_NAME.to_string(),
            api: "google-decisions".to_string(),
            context: Some(GOOGLE_CONTEXT_WINDOW),
            local: false,
        });
    }
    if search.is_empty() {
        return combined;
    }
    combined
        .into_iter()
        .filter(|entry| {
            let hay = format!("{}/{}", entry.provider, entry.model).to_ascii_lowercase();
            search.iter().all(|term| hay.contains(&term.to_ascii_lowercase()))
        })
        .collect()
}

fn google_wire_questions(questions: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (id, q) in questions {
        match q["type"].as_str().unwrap_or("") {
            "bool" => {
                let mut criteria = Map::new();
                if let Some(t) = q["criteria"]["true"].as_str().filter(|s| !s.trim().is_empty()) {
                    criteria.insert("true_description".to_string(), json!(t));
                }
                if let Some(f) = q["criteria"]["false"].as_str().filter(|s| !s.trim().is_empty()) {
                    criteria.insert("false_description".to_string(), json!(f));
                }
                let mut entry = json!({ "type": "noul", "instructions": q["instructions"] });
                if !criteria.is_empty() {
                    entry["criteria"] = Value::Object(criteria);
                }
                out.insert(id.clone(), entry);
            }
            "choice" => {
                out.insert(id.clone(), json!({ "type": "choice", "instructions": q["instructions"], "criteria": q["criteria"] }));
            }
            _ => {
                out.insert(id.clone(), json!({ "type": "score", "instructions": q["instructions"], "criteria": q["criteria"] }));
            }
        }
    }
    out
}

fn google_wire_input(item: &DecisionItem) -> Value {
    let text = match &item.state {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if item.images.is_empty() {
        return Value::String(text);
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    for img in &item.images {
        parts.push(json!({
            "type": "image",
            "data": img["data"],
            "mime_type": img["mimeType"],
        }));
    }
    Value::Array(parts)
}

fn parse_noul_answers(label: &str, raw_answers: &Value, questions: &Map<String, Value>) -> Result<Value, String> {
    let obj = raw_answers.as_object().ok_or_else(|| format!("{label} returned an unexpected response."))?;
    let mut parsed = Map::new();
    for (id, question) in questions {
        let Some(answer) = obj.get(id).and_then(Value::as_object) else {
            if id == "immediate" && questions.contains_key("needs_attention") && obj.contains_key("needs_attention") {
                parsed.insert(id.clone(), json!({ "type": "bool", "probability": 0.0 }));
                continue;
            }
            return Err(format!("{label} did not return an answer for {id}."));
        };
        match question["type"].as_str().unwrap_or("") {
            "bool" => {
                let noul = answer
                    .get("noul")
                    .and_then(Value::as_f64)
                    .filter(|n| answer.get("type").and_then(Value::as_str) == Some("noul") && n.is_finite() && (0.0..=1.0).contains(n))
                    .ok_or_else(|| format!("{label} did not return a bool answer for {id}."))?;
                parsed.insert(id.clone(), json!({ "type": "bool", "probability": noul }));
            }
            "choice" => {
                let valid_options = question.get("criteria").and_then(Value::as_object);
                let choice = answer
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|c| {
                        answer.get("type").and_then(Value::as_str) == Some("choice") && valid_options.is_none_or(|opts| opts.contains_key(*c))
                    })
                    .ok_or_else(|| format!("{label} did not return a choice answer for {id}."))?;
                let probs_obj = answer
                    .get("probabilities")
                    .and_then(Value::as_object)
                    .filter(|m| m.values().all(|v| v.as_f64().is_some_and(|n| n.is_finite() && (0.0..=1.0).contains(&n))))
                    .ok_or_else(|| format!("{label} did not return probabilities for {id}."))?;
                let conf = answer
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
                    .ok_or_else(|| format!("{label} did not return confidence for {id}."))?;
                parsed.insert(id.clone(), json!({ "type": "choice", "choice": choice, "probabilities": probs_obj, "confidence": conf }));
            }
            _ => {
                let score = answer
                    .get("score")
                    .and_then(Value::as_f64)
                    .filter(|n| answer.get("type").and_then(Value::as_str) == Some("score") && n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| format!("{label} did not return a score answer for {id}."))?;
                let conf = answer
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
                    .ok_or_else(|| format!("{label} did not return confidence for {id}."))?;
                parsed.insert(id.clone(), json!({ "type": "score", "score": score, "confidence": conf }));
            }
        }
    }
    Ok(Value::Object(parsed))
}

fn parse_google_usage(raw: Option<&Value>) -> Usage {
    let Some(u) = raw.and_then(Value::as_object) else { return Usage::default() };
    let num = |keys: &[&str]| keys.iter().find_map(|k| u.get(*k).and_then(Value::as_u64)).unwrap_or(0);
    let total_input = num(&["total_input_tokens", "totalInputTokens", "input_tokens"]);
    let cache_read = num(&["total_cached_tokens", "totalCachedTokens"]).min(total_input);
    let output = num(&["total_output_tokens", "totalOutputTokens", "output_tokens"]);
    let input = total_input.saturating_sub(cache_read);
    let cost = (total_input as f64 / 1_000_000.0) * GOOGLE_INPUT_COST_PER_M;
    Usage { input, cache_read, cache_write: 0, output, cost }
}

#[allow(clippy::too_many_arguments)]
fn classify_google_item(
    conn: &mut KeepAlive,
    parsed_url: &ParsedUrl,
    api_key: &str,
    model_id: &str,
    item: &DecisionItem,
    questions: &Map<String, Value>,
    wire_questions: &Map<String, Value>,
    abort: &Abort,
) -> (Value, Usage) {
    let payload = json!({
        "model": model_id,
        "input": google_wire_input(item),
        "questions": wire_questions,
    });
    let headers = [("content-type", "application/json"), ("accept", "application/json"), ("x-goog-api-key", api_key)];
    let mut last_err = String::new();
    for attempt in 0..=CLOUD_MAX_RETRIES {
        if abort.is_aborted() {
            return (json!({ "ok": false, "error": "Aborted." }), Usage::default());
        }
        let mut retry_after = None;
        match post_json_keep_alive(conn, parsed_url, "/decisions", &headers, &payload, CLOUD_TIMEOUT, abort) {
            Ok((status, _, text)) if (200..300).contains(&status) => match serde_json::from_str::<Value>(&text) {
                Ok(body) => {
                    let usage = parse_google_usage(body.get("usage"));
                    match parse_noul_answers("Google Decisions API", &body["answers"], questions) {
                        Ok(answers) => return (json!({ "ok": true, "answers": answers }), usage),
                        Err(err) => return (json!({ "ok": false, "error": err }), usage),
                    }
                }
                Err(err) => return (json!({ "ok": false, "error": format!("Google Decisions API returned invalid JSON: {err}") }), Usage::default()),
            },
            Ok((status, resp_headers, text)) => {
                let detail = extract_error_detail(&text);
                last_err = if detail.is_empty() {
                    format!("Google Decisions API returned {status}.")
                } else {
                    format!("Google Decisions API returned {status}: {detail}")
                };
                if !is_retryable_status(status) || attempt == CLOUD_MAX_RETRIES {
                    break;
                }
                retry_after = parse_retry_after(&resp_headers);
            }
            Err(err) => {
                last_err = if abort.is_aborted() { "Aborted.".to_string() } else { err };
                if abort.is_aborted() || attempt == CLOUD_MAX_RETRIES {
                    break;
                }
            }
        }
        abort.wait(retry_delay(Duration::from_secs(1 << attempt), retry_after, CLOUD_TIMEOUT));
    }
    (json!({ "ok": false, "error": last_err }), Usage::default())
}

fn system_one_wire_questions(questions: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (id, q) in questions {
        if q["type"].as_str() == Some("bool") {
            let mut criteria = Map::new();
            if let Some(t) = q["criteria"]["true"].as_str().filter(|s| !s.trim().is_empty()) {
                criteria.insert("true".to_string(), json!(t));
            }
            if let Some(f) = q["criteria"]["false"].as_str().filter(|s| !s.trim().is_empty()) {
                criteria.insert("false".to_string(), json!(f));
            }
            let mut entry = json!({ "type": "noul", "instructions": q["instructions"] });
            if !criteria.is_empty() {
                entry["criteria"] = Value::Object(criteria);
            }
            out.insert(id.clone(), entry);
        } else {
            out.insert(id.clone(), q.clone());
        }
    }
    out
}

fn classify_system_one_item(
    conn: &mut KeepAlive,
    parsed_url: &ParsedUrl,
    model: &LlamaModel,
    item: &DecisionItem,
    questions: &Map<String, Value>,
    wire_questions: &Map<String, Value>,
    abort: &Abort,
) -> (Value, Usage) {
    let mut payload = json!({
        "model": model.id,
        "state": item.state,
        "questions": wire_questions,
    });
    if !item.images.is_empty() {
        let images: Vec<Value> = item
            .images
            .iter()
            .filter_map(|img| {
                let mime = img["mimeType"].as_str().filter(|s| !s.is_empty())?;
                let data = img["data"].as_str().filter(|s| !s.is_empty())?;
                Some(Value::String(format!("data:{mime};base64,{data}")))
            })
            .collect();
        if !images.is_empty() {
            payload["images"] = Value::Array(images);
        }
    }
    let auth_header = model.api_key.as_deref().map(|k| format!("Bearer {k}"));
    let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json"), ("accept", "application/json")];
    if let Some(auth) = auth_header.as_deref() {
        headers.push(("authorization", auth));
    }
    match post_json_keep_alive(conn, parsed_url, "/v1/systemone", &headers, &payload, LOCAL_DECISION_TIMEOUT, abort) {
        Ok((status, _, text)) if (200..300).contains(&status) => match serde_json::from_str::<Value>(&text) {
            Ok(body) => {
                let usage = parse_google_usage(body.get("usage"));
                let usage = Usage { cost: 0.0, ..usage };
                match parse_noul_answers("System One API", &body["answers"], questions) {
                    Ok(answers) => (json!({ "ok": true, "answers": answers }), usage),
                    Err(err) => (json!({ "ok": false, "error": err }), usage),
                }
            }
            Err(err) => (json!({ "ok": false, "error": format!("System One API returned invalid JSON: {err}") }), Usage::default()),
        },
        Ok((status, _, text)) => {
            let detail = extract_error_detail(&text);
            let msg =
                if detail.is_empty() { format!("System One API returned {status}.") } else { format!("System One API returned {status}: {detail}") };
            (json!({ "ok": false, "error": msg }), Usage::default())
        }
        Err(err) => (json!({ "ok": false, "error": if abort.is_aborted() { "Aborted.".to_string() } else { err } }), Usage::default()),
    }
}

/// Stateful decision-model resolver and executor for `for-youd`.
pub struct DecisionClient {
    env: Env,
    home: PathBuf,
    named: Mutex<Option<String>>,
    local_probe: Mutex<Option<(Instant, Vec<LlamaModel>)>>,
    cloud_pool: Mutex<Vec<(String, Instant, KeepAlive)>>,
}

impl DecisionClient {
    pub fn new(env: Env, home: PathBuf, named: Option<String>) -> Self {
        Self { env, home, named: Mutex::new(named), local_probe: Mutex::new(None), cloud_pool: Mutex::new(Vec::new()) }
    }

    fn take_cloud_conn(&self, base: &str, parsed: &ParsedUrl) -> KeepAlive {
        let mut pool = self.cloud_pool.lock().unwrap();
        pool.retain(|(_, at, _)| at.elapsed() < CLOUD_POOL_IDLE_TTL);
        if let Some(pos) = pool.iter().position(|(key, _, _)| key == base) {
            return pool.swap_remove(pos).2;
        }
        KeepAlive::new(&parsed.host, parsed.port, parsed.tls)
    }

    fn return_cloud_conn(&self, base: String, conn: KeepAlive) {
        if !conn.is_open() {
            return;
        }
        let mut pool = self.cloud_pool.lock().unwrap();
        pool.retain(|(_, at, _)| at.elapsed() < CLOUD_POOL_IDLE_TTL);
        if pool.len() < CLOUD_CONCURRENCY {
            pool.push((base, Instant::now(), conn));
        }
    }

    pub fn choose(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
        *self.local_probe.lock().unwrap() = None;
    }

    fn probe_llama_cached(&self) -> Vec<LlamaModel> {
        {
            let guard = self.local_probe.lock().unwrap();
            if let Some((at, models)) = guard.as_ref()
                && at.elapsed() < LOCAL_PROBE_TTL
            {
                return models.clone();
            }
        }
        let found = discover_llama_decision_models(&self.env, &self.home);
        *self.local_probe.lock().unwrap() = Some((Instant::now(), found.clone()));
        found
    }

    pub fn deciding(&self) -> Option<Answering> {
        let chosen = self.named.lock().unwrap().clone();
        if let Some(spec) = chosen {
            if let Some(model_id) = spec.strip_prefix("llama.cpp/") {
                let found = self.probe_llama_cached().into_iter().find(|m| m.id == model_id);
                let cloud = found.as_ref().map(|m| !ParsedUrl::parse(&m.root).is_ok_and(|u| u.is_loopback())).unwrap_or_else(|| {
                    llama_decision_targets(&self.env, &self.home).first().is_some_and(|t| !ParsedUrl::parse(&t.root).is_ok_and(|u| u.is_loopback()))
                });
                return Some(Answering {
                    cloud,
                    runtime: None,
                    name: Some(found.as_ref().map_or_else(|| model_id.to_string(), |m| m.name.clone())),
                    context: found.and_then(|m| m.context),
                    tier: None,
                    chosen: Some(spec),
                });
            }
            if let Some(model_id) = parse_google_decision_model(&spec) {
                return Some(Answering {
                    cloud: true,
                    runtime: None,
                    name: Some(google_model_display_name(model_id)),
                    context: Some(GOOGLE_CONTEXT_WINDOW),
                    tier: None,
                    chosen: Some(spec),
                });
            }
            return None;
        }
        let picked = self.probe_llama_cached().into_iter().next()?;
        let cloud = !ParsedUrl::parse(&picked.root).is_ok_and(|u| u.is_loopback());
        Some(Answering { cloud, runtime: None, name: Some(picked.name), context: picked.context, tier: None, chosen: None })
    }

    pub fn decide(&self, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse, String> {
        let chosen = self.named.lock().unwrap().clone();
        if let Some(spec) = chosen {
            if let Some(model_id) = spec.strip_prefix("llama.cpp/") {
                let cached_hit = {
                    let cache = self.local_probe.lock().unwrap();
                    cache
                        .as_ref()
                        .filter(|(at, _)| at.elapsed() < LOCAL_PROBE_TTL)
                        .and_then(|(_, models)| models.iter().find(|m| m.id == model_id).cloned())
                };
                if let Some(hit) = cached_hit {
                    return self.run_llama(&hit, request, abort);
                }
                let all = discover_llama_models_for_decisions(&self.env, &self.home);
                let native = native_decision_only(all.clone());
                *self.local_probe.lock().unwrap() = Some((Instant::now(), native.clone()));
                if let Some(hit) = native.into_iter().find(|m| m.id == model_id) {
                    return self.run_llama(&hit, request, abort);
                }
                if all.iter().any(|m| m.id == model_id) {
                    return Err(format!(
                        "Local llama.cpp model \"{spec}\" is not a native decision model (its /v1/models output_modalities does not include \"decisions\"); chat models are not used for decisions. {DECISION_WAY_OUT}"
                    ));
                }
                let roots: Vec<String> = llama_decision_targets(&self.env, &self.home).into_iter().map(|t| t.root).collect();
                return Err(format!("Local llama.cpp decision model \"{spec}\" is not reachable at {}. {DECISION_WAY_OUT}", roots.join(", ")));
            }
            if let Some(model_id) = parse_google_decision_model(&spec) {
                return self.run_google(model_id, request, abort);
            }
            return Err(format!(
                "Unsupported decision model \"{spec}\". Use `google/{GOOGLE_MODEL_ID}`, `llama.cpp/<model>`, or `local`. {DECISION_WAY_OUT}"
            ));
        }
        let cached_hit = {
            let cache = self.local_probe.lock().unwrap();
            cache.as_ref().filter(|(at, _)| at.elapsed() < LOCAL_PROBE_TTL).and_then(|(_, models)| models.first().cloned())
        };
        let picked = match cached_hit {
            Some(hit) => hit,
            None => {
                let native = discover_llama_decision_models(&self.env, &self.home);
                *self.local_probe.lock().unwrap() = Some((Instant::now(), native.clone()));
                native.into_iter().next().ok_or_else(|| NO_DECISION_MODEL.to_string())?
            }
        };
        self.run_llama(&picked, request, abort)
    }

    fn run_google(&self, model_id: &str, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse, String> {
        let api_key = resolve_google_api_key(&self.env, &self.home).ok_or_else(|| {
            format!(
                "No Google API key configured for google/{model_id}: set GEMINI_API_KEY or write ~/.config/for-you/gemini-api-key. {DECISION_WAY_OUT}"
            )
        })?;
        let base = google_base_url(&self.env);
        let parsed = ParsedUrl::parse(&base)?;
        let wire_questions = google_wire_questions(&request.questions);
        let wire_questions_ref = &wire_questions;
        let n = request.items.len();
        let next = AtomicUsize::new(0);
        let slots: Mutex<Vec<Option<(Value, Usage)>>> = Mutex::new(vec![None; n]);
        let workers = CLOUD_CONCURRENCY.min(n).max(1);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next_ref = &next;
                let slots_ref = &slots;
                let parsed_ref = &parsed;
                let base_ref = base.as_str();
                let api_key_ref = api_key.as_str();
                scope.spawn(move || {
                    let mut conn = self.take_cloud_conn(base_ref, parsed_ref);
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= n {
                            break;
                        }
                        let res = classify_google_item(
                            &mut conn,
                            parsed_ref,
                            api_key_ref,
                            model_id,
                            &request.items[idx],
                            &request.questions,
                            wire_questions_ref,
                            abort,
                        );
                        slots_ref.lock().unwrap()[idx] = Some(res);
                    }
                    if !abort.is_aborted() {
                        self.return_cloud_conn(base_ref.to_string(), conn);
                    }
                });
            }
        });
        if abort.is_aborted() {
            return Err("Decision request aborted.".to_string());
        }
        let mut results = Vec::with_capacity(n);
        let mut total = Usage::default();
        for slot in slots.into_inner().unwrap() {
            let (val, u) = slot.unwrap_or_else(|| (json!({ "ok": false, "error": "Classification failed." }), Usage::default()));
            total.input += u.input;
            total.cache_read += u.cache_read;
            total.cache_write += u.cache_write;
            total.output += u.output;
            total.cost += u.cost;
            results.push(val);
        }
        Ok(DecisionResponse { model: format!("google/{model_id}"), cloud: true, results, usage: total })
    }

    fn run_llama(&self, model: &LlamaModel, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse, String> {
        let _hold = model.recipe.as_deref().map(|rid| OmarchyHold::acquire(&self.home, rid));
        let parsed = ParsedUrl::parse(&model.root)?;
        let wire_questions = system_one_wire_questions(&request.questions);
        let pool = shared_pool();
        let mut conn = pool.take(&parsed.host, parsed.port, parsed.tls);
        let mut results = Vec::with_capacity(request.items.len());
        let mut total = Usage::default();
        for item in &request.items {
            if abort.is_aborted() {
                return Err("Decision request aborted.".to_string());
            }
            let (val, u) = classify_system_one_item(&mut conn, &parsed, model, item, &request.questions, &wire_questions, abort);
            total.input += u.input;
            total.cache_read += u.cache_read;
            total.output += u.output;
            results.push(val);
        }
        if !abort.is_aborted() {
            pool.put(conn);
        }
        if !results.is_empty() && results.iter().all(|r| r["ok"] != Value::Bool(true)) {
            *self.local_probe.lock().unwrap() = None;
        }
        Ok(DecisionResponse { model: format!("llama.cpp/{}", model.id), cloud: !parsed.is_loopback(), results, usage: total })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Server;
    use std::sync::Arc;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-decision-client-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_questions() -> Map<String, Value> {
        json!({
            "keep": { "type": "bool", "instructions": "Keep it?", "criteria": { "true": "Important", "false": "Noise" } },
            "action": { "type": "choice", "instructions": "Disposition?", "criteria": { "handle": "Reply", "archive": "Skip" } },
            "priority": { "type": "score", "instructions": "Urgency?", "criteria": ["low", "high"] }
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    #[test]
    fn google_decisions_classifies_batch_retries_503_and_counts_usage() {
        let scratch = Scratch::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), move |mut req, resp| {
            assert_eq!(req.path, "/v1beta/decisions");
            assert_eq!(req.header("x-goog-api-key"), Some("test-google-key"));
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return resp.json(503, &json!({ "error": { "message": "temporary overload" } }));
            }
            let body: Value = serde_json::from_slice(&req.read_body(1 << 20).unwrap()).unwrap();
            assert!(matches!(body["model"].as_str(), Some("gemini-decision-2" | "gemini-decision-1")));
            assert_eq!(body["questions"]["keep"]["type"], "noul");
            assert_eq!(body["questions"]["keep"]["criteria"]["true_description"], "Important");
            resp.json(
                200,
                &json!({
                    "answers": {
                        "keep": { "type": "noul", "noul": 0.91 },
                        "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.88, "archive": 0.12 }, "confidence": 0.88 },
                        "priority": { "type": "score", "score": 0.85, "confidence": 0.9 }
                    },
                    "usage": { "total_input_tokens": 500, "total_cached_tokens": 100, "total_output_tokens": 0 }
                }),
            );
        })
        .unwrap();

        let env = Env::from([
            ("GEMINI_API_KEY".into(), "test-google-key".into()),
            ("GOOGLE_DECISIONS_BASE_URL".into(), format!("http://{}/v1beta", server.address)),
        ]);
        let client = DecisionClient::new(env.clone(), scratch.0.clone(), Some("google/gemini-decision-2".into()));
        assert_eq!(client.deciding().unwrap().name.as_deref(), Some("Gemini Decision 2"));
        let req = DecisionRequest {
            items: vec![
                DecisionItem { state: json!({ "subject": "Urgent" }), images: Vec::new() },
                DecisionItem { state: json!({ "subject": "Second" }), images: vec![json!({ "data": "AAAA", "mimeType": "image/png" })] },
            ],
            questions: sample_questions(),
            batch: true,
        };
        let res = client.decide(&req, &Abort::new()).unwrap();
        assert!(res.cloud);
        assert_eq!(res.model, "google/gemini-decision-2");
        assert_eq!(res.results.len(), 2);
        assert!(res.results.iter().all(|r| r["ok"] == true));
        assert_eq!(res.results[0]["answers"]["keep"]["probability"], 0.91);
        assert_eq!(res.results[0]["answers"]["action"]["choice"], "handle");
        assert_eq!(res.usage.input, 800);
        assert_eq!(res.usage.cache_read, 200);
        assert!((res.usage.cost - 0.0001).abs() < 1e-9);
        assert!(hits.load(Ordering::SeqCst) >= 3);
        // Legacy explicit pin to google/gemini-decision-1 continues to work.
        let v1 = DecisionClient::new(env, scratch.0.clone(), Some("google/gemini-decision-1".into()));
        assert_eq!(v1.deciding().unwrap().name.as_deref(), Some("Gemini Decision 1"));
        assert_eq!(v1.decide(&req, &Abort::new()).unwrap().model, "google/gemini-decision-1");
        server.close();
    }

    #[test]
    fn llama_uses_only_native_decision_models_and_refuses_chat_fallback() {
        let scratch = Scratch::new();
        let server = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), |mut req, resp| match req.path.as_str() {
            "/v1/models" => resp.json(
                200,
                &json!({
                    "data": [
                        { "id": "qwen-chat", "name": "Qwen Chat", "meta": { "n_ctx": 8192, "n_ctx_train": 32768 } },
                        { "id": "julia-1", "name": "Julia 1", "architecture": { "output_modalities": ["decisions"] }, "meta": { "n_ctx": 16384, "n_ctx_train": 65536 } }
                    ]
                }),
            ),
            "/v1/systemone" => {
                let body: Value = serde_json::from_slice(&req.read_body(1 << 20).unwrap()).unwrap();
                assert_eq!(body["model"], "julia-1");
                assert_eq!(body["questions"]["keep"]["type"], "noul");
                assert_eq!(body["questions"]["keep"]["criteria"], json!({ "true": "Important", "false": "Noise" }));
                assert!(body["questions"]["bare_bool"].get("criteria").is_none());
                assert_eq!(body["images"], json!(["data:image/png;base64,AAAA"]));
                resp.json(
                    200,
                    &json!({
                        "answers": {
                            "keep": { "type": "noul", "noul": 0.95 },
                            "bare_bool": { "type": "noul", "noul": 0.25 },
                            "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.9, "archive": 0.1 }, "confidence": 0.9 },
                            "priority": { "type": "score", "score": 0.9, "confidence": 0.9 }
                        }
                    }),
                )
            }
            other => panic!("unexpected llama.cpp endpoint called: {other}"),
        })
        .unwrap();

        let env = Env::from([("LLAMA_BASE_URL".into(), format!("http://{}", server.address))]);

        // Auto local discovers only the native decision model (`julia-1`), reports `chosen: None`, and prefers `meta.n_ctx`.
        let client = DecisionClient::new(env.clone(), scratch.0.clone(), None);
        let auto = client.deciding().unwrap();
        assert!(!auto.cloud);
        assert_eq!(auto.chosen, None);
        assert_eq!(auto.name.as_deref(), Some("Julia 1"));
        assert_eq!(auto.context, Some(16384));

        let mut questions = sample_questions();
        questions.insert("bare_bool".into(), json!({ "type": "bool", "instructions": "Bare?", "criteria": { "true": "", "false": "" } }));
        let req = DecisionRequest {
            items: vec![DecisionItem { state: json!({ "title": "Invoice" }), images: vec![json!({ "data": "AAAA", "mimeType": "image/png" })] }],
            questions,
            batch: false,
        };
        let native = client.decide(&req, &Abort::new()).unwrap();
        assert_eq!(native.model, "llama.cpp/julia-1");
        assert_eq!(native.results[0]["answers"]["keep"]["probability"], 0.95);
        assert_eq!(native.results[0]["answers"]["bare_bool"]["probability"], 0.25);
        assert_eq!(native.results[0]["answers"]["action"]["choice"], "handle");
        assert_eq!(native.results[0]["answers"]["priority"]["score"], 0.9);

        // Pinning a chat model is explicitly refused rather than falling back to chat logprobs.
        client.choose(Some("llama.cpp/qwen-chat".into()));
        let err = client.decide(&req, &Abort::new()).unwrap_err();
        assert!(err.contains("not a native decision model"), "unexpected error: {err}");

        // Model listing exposes only native decision models (chat models excluded).
        let listed = list_decision_models(&env, &scratch.0, &[]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].model, "julia-1");
        assert_eq!(listed[0].api, "typesafe-system-one");
        server.close();

        // A chat-only llama.cpp server has no decision model at all.
        let chat_only = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), |req, resp| match req.path.as_str() {
            "/v1/models" => resp.json(200, &json!({ "data": [{ "id": "qwen-chat", "name": "Qwen Chat" }] })),
            other => panic!("unexpected llama.cpp endpoint called on chat-only server: {other}"),
        })
        .unwrap();
        let chat_env = Env::from([("LLAMA_BASE_URL".into(), format!("http://{}", chat_only.address))]);
        let chat_client = DecisionClient::new(chat_env.clone(), scratch.0.clone(), None);
        assert!(chat_client.deciding().is_none());
        assert_eq!(chat_client.decide(&req, &Abort::new()).unwrap_err(), NO_DECISION_MODEL);
        assert!(list_decision_models(&chat_env, &scratch.0, &[]).is_empty());
        chat_only.close();
    }

    #[test]
    fn dedicated_decision_endpoint_runs_alongside_chat_server_and_refreshes_cache() {
        let scratch = Scratch::new();
        let chat_srv = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), |req, resp| match req.path.as_str() {
            "/v1/models" => resp.json(
                200,
                &json!({
                    "data": [{
                        "id": "inkling-2-mini",
                        "name": "Inkling 2 Mini",
                        "architecture": { "output_modalities": ["text"] },
                        "meta": { "n_ctx": 16384, "n_ctx_train": 262144 }
                    }]
                }),
            ),
            other => panic!("unexpected endpoint on chat server: {other}"),
        })
        .unwrap();
        let decision_srv = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), |mut req, resp| {
            assert_eq!(req.header("authorization"), Some("Bearer dec-secret"));
            match req.path.as_str() {
                "/v1/models" => resp.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "qev-0.8b-Q8_0.gguf",
                            "name": "qev-0.8b",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192, "n_ctx_train": 32768 }
                        }]
                    }),
                ),
                "/v1/systemone" => {
                    let body: Value = serde_json::from_slice(&req.read_body(1 << 20).unwrap()).unwrap();
                    assert_eq!(body["model"], "qev-0.8b-Q8_0.gguf");
                    resp.json(
                        200,
                        &json!({
                            "answers": {
                                "keep": { "type": "noul", "noul": 0.92 },
                                "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.92, "archive": 0.08 }, "confidence": 0.92 },
                                "priority": { "type": "score", "score": 0.8, "confidence": 0.9 }
                            },
                            "usage": { "input_tokens": 120, "output_tokens": 0 }
                        }),
                    )
                }
                other => panic!("unexpected endpoint on decision server: {other}"),
            }
        })
        .unwrap();

        // Default targets probe port 9932 first, then shared port 9931; explicit LLAMA_BASE_URL stays isolated.
        let defaults: Vec<String> = llama_decision_targets(&Env::new(), &scratch.0).into_iter().map(|t| t.root).collect();
        assert_eq!(defaults, vec![DEFAULT_LLAMA_DECISION_BASE_URL, DEFAULT_LLAMA_BASE_URL]);
        let base_only = Env::from([("LLAMA_BASE_URL".into(), format!("http://{}", chat_srv.address))]);
        assert_eq!(llama_decision_targets(&base_only, &scratch.0).len(), 1);

        let env = Env::from([
            ("LLAMA_BASE_URL".into(), format!("http://{}", chat_srv.address)),
            ("LLAMA_DECISION_BASE_URL".into(), format!("http://{}", decision_srv.address)),
            ("LLAMA_DECISION_API_KEY".into(), "dec-secret".into()),
        ]);

        // Chat discovery sees only Inkling 2 Mini with active slot context (16384, not 262144).
        let chat_models = discover_llama_chat_models(&env);
        assert_eq!(chat_models.len(), 1);
        assert_eq!(chat_models[0].id, "inkling-2-mini");
        assert_eq!(chat_models[0].context, Some(16384));

        // Decision discovery sees only qev-0.8b on the dedicated decision server with slot context 8192.
        let listed = list_decision_models(&env, &scratch.0, &[]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].model, "qev-0.8b-Q8_0.gguf");
        assert_eq!(listed[0].context, Some(8192));

        // Even when a stale empty probe was cached <5s ago, decide() probes live and refreshes deciding().
        let client = DecisionClient::new(env, scratch.0.clone(), None);
        *client.local_probe.lock().unwrap() = Some((Instant::now(), Vec::new()));
        assert!(client.deciding().is_none());

        let req = DecisionRequest {
            items: vec![DecisionItem { state: json!({ "subject": "Flight check-in" }), images: Vec::new() }],
            questions: sample_questions(),
            batch: false,
        };
        let res = client.decide(&req, &Abort::new()).unwrap();
        assert_eq!(res.model, "llama.cpp/qev-0.8b-Q8_0.gguf");
        assert_eq!(res.usage.input, 120);
        let refreshed = client.deciding().unwrap();
        assert_eq!(refreshed.chosen, None);
        assert_eq!(refreshed.name.as_deref(), Some("qev-0.8b"));
        assert_eq!(refreshed.context, Some(8192));

        chat_srv.close();
        decision_srv.close();
    }

    #[test]
    fn google_api_key_resolves_env_then_ghost_file_only() {
        let scratch = Scratch::new();
        let config_dir = scratch.0.join("cfg/ghost");
        std::fs::create_dir_all(&config_dir).unwrap();

        let base_env = Env::from([("XDG_CONFIG_HOME".into(), scratch.0.join("cfg").to_string_lossy().into_owned())]);
        assert_eq!(resolve_google_api_key(&base_env, &scratch.0), None);

        std::fs::write(config_dir.join("gemini-api-key"), "ghost-key\n").unwrap();
        assert_eq!(resolve_google_api_key(&base_env, &scratch.0).as_deref(), Some("ghost-key"));

        let mut env_override = base_env.clone();
        env_override.insert("GEMINI_API_KEY".into(), "env-key".into());
        assert_eq!(resolve_google_api_key(&env_override, &scratch.0).as_deref(), Some("env-key"));
    }

    #[test]
    fn rejects_invalid_urls_unsupported_specs_and_out_of_range_answers() {
        assert!(ParsedUrl::parse("https://evil.com\r\nX-Injected: 1").is_err());
        assert!(ParsedUrl::parse("https://user@evil.com/v1").is_err());
        assert!(ParsedUrl::parse("https://evil.com/v1?x=1").is_err());

        let scratch = Scratch::new();
        let client = DecisionClient::new(Env::new(), scratch.0.clone(), Some("bogus/model".into()));
        assert!(client.deciding().is_none());

        let qs = sample_questions();
        assert!(
            parse_noul_answers(
                "test",
                &json!({
                    "keep": { "type": "noul", "noul": 1.5 },
                    "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.9 }, "confidence": 0.9 },
                    "priority": { "type": "score", "score": 0.5, "confidence": 0.9 }
                }),
                &qs
            )
            .is_err()
        );
        assert!(
            parse_noul_answers(
                "test",
                &json!({
                    "keep": { "type": "noul", "noul": 0.5 },
                    "action": { "type": "choice", "choice": "invented", "probabilities": { "handle": 0.9 }, "confidence": 0.9 },
                    "priority": { "type": "score", "score": 0.5, "confidence": 0.9 }
                }),
                &qs
            )
            .is_err()
        );
    }

    #[test]
    fn decide_probes_cold_local_endpoint_only_once_when_no_decision_model_exists() {
        let scratch = Scratch::new();
        let probes = Arc::new(AtomicUsize::new(0));
        let probes_srv = probes.clone();
        let srv = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), move |req, resp| {
            if req.path == "/v1/models" {
                probes_srv.fetch_add(1, Ordering::SeqCst);
            }
            resp.json(200, &json!({ "data": [] }));
        })
        .unwrap();
        let env = Env::from([("LLAMA_DECISION_BASE_URL".into(), format!("http://{}", srv.address))]);
        let client = DecisionClient::new(env, scratch.0.clone(), None);
        let req = DecisionRequest {
            items: vec![DecisionItem { state: json!({ "subject": "Hi" }), images: Vec::new() }],
            questions: sample_questions(),
            batch: false,
        };
        assert_eq!(client.decide(&req, &Abort::new()).unwrap_err(), NO_DECISION_MODEL);
        assert_eq!(probes.load(Ordering::SeqCst), 1, "decide() must not re-probe back-to-back on cold miss");
        srv.close();
    }

    #[test]
    fn google_decisions_honors_retry_after_zero_on_429() {
        let scratch = Scratch::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), move |mut req, mut resp| {
            let n = hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = req.read_optional_body(1 << 20);
            if n == 0 {
                resp.set_header("retry-after", "0");
                return resp.json(429, &json!({ "error": { "message": "rate limited" } }));
            }
            resp.json(
                200,
                &json!({
                    "answers": {
                        "keep": { "type": "noul", "noul": 0.9 },
                        "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.9, "archive": 0.1 }, "confidence": 0.9 },
                        "priority": { "type": "score", "score": 0.8, "confidence": 0.9 }
                    },
                    "usage": { "total_input_tokens": 10, "total_cached_tokens": 0, "total_output_tokens": 0 }
                }),
            );
        })
        .unwrap();
        let env = Env::from([
            ("GEMINI_API_KEY".into(), "test-key".into()),
            ("GOOGLE_DECISIONS_BASE_URL".into(), format!("http://{}/v1beta", server.address)),
        ]);
        let client = DecisionClient::new(env, scratch.0.clone(), Some("google/gemini-decision-2".into()));
        let req = DecisionRequest {
            items: vec![DecisionItem { state: json!({ "subject": "Rate limit test" }), images: Vec::new() }],
            questions: sample_questions(),
            batch: false,
        };
        let started = Instant::now();
        let res = client.decide(&req, &Abort::new()).unwrap();
        assert_eq!(res.results[0]["ok"], true);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() < Duration::from_millis(500), "Retry-After: 0 should retry immediately");
        server.close();
    }

    #[test]
    fn omarchy_local_ai_status_discovers_active_decision_model_with_key_and_flock_hold() {
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::AtomicBool;

        let scratch = Scratch::new();
        let state_dir = scratch.0.join(".local/state/omarchy/agent-local");
        let cfg_dir = scratch.0.join(".config/omarchy/agent-local");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("key"), "  omarchy-secret-key\n").unwrap();

        let hold_path = state_dir.join("holds/ghost-decision-0.8b");
        let hold_path_srv = hold_path.clone();
        let hold_observed = Arc::new(AtomicBool::new(false));
        let hold_observed_srv = hold_observed.clone();

        let srv = Server::start(SocketAddr::from(([127, 0, 0, 1], 0)), move |mut req, resp| {
            assert_eq!(req.header("authorization"), Some("Bearer omarchy-secret-key"));
            match req.path.as_str() {
                "/v1/models" => resp.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "architecture": { "output_modalities": ["decisions"] }
                        }]
                    }),
                ),
                "/v1/systemone" => {
                    let body: Value = serde_json::from_slice(&req.read_body(1 << 20).unwrap()).unwrap();
                    assert_eq!(body["model"], "ghost-decision-0.8b");
                    // While in flight, `holds/ghost-decision-0.8b` must hold LOCK_SH so LOCK_EX | LOCK_NB fails.
                    let f = std::fs::OpenOptions::new().read(true).write(true).open(&hold_path_srv).expect("hold file exists while in flight");
                    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                    assert_ne!(rc, 0, "expected LOCK_EX | LOCK_NB to fail while decision request holds LOCK_SH");
                    hold_observed_srv.store(true, Ordering::SeqCst);
                    resp.json(
                        200,
                        &json!({
                            "answers": {
                                "keep": { "type": "noul", "noul": 0.94 },
                                "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.94, "archive": 0.06 }, "confidence": 0.94 },
                                "priority": { "type": "score", "score": 0.85, "confidence": 0.9 }
                            },
                            "usage": { "input_tokens": 88, "output_tokens": 0 }
                        }),
                    )
                }
                other => panic!("unexpected endpoint: {other}"),
            }
        })
        .unwrap();

        let status_json = json!({
            "models": {
                "qwen-text": {
                    "recipe": "qwen-text",
                    "kind": "text",
                    "unit": "active",
                    "port": 11435,
                    "endpoint": "http://127.0.0.1:11435/v1",
                    "ctx": 32768,
                    "name": "Qwen Text"
                },
                "stopped-decision": {
                    "recipe": "stopped-decision",
                    "kind": "decision",
                    "unit": "inactive",
                    "port": 11436,
                    "endpoint": "http://127.0.0.1:11436/v1",
                    "ctx": 8192,
                    "name": "Stopped Decision"
                },
                "ghost-decision-0.8b": {
                    "recipe": "ghost-decision-0.8b",
                    "kind": "decision",
                    "unit": "active",
                    "port": srv.address.port(),
                    "endpoint": format!("http://{}/v1", srv.address),
                    "ctx": 8192,
                    "name": "Ghost Decision 0.8B"
                }
            }
        });
        std::fs::write(state_dir.join("status.json"), status_json.to_string()).unwrap();

        // Explicit LLAMA_DECISION_BASE_URL still isolates tests from status.json.
        let isolated_env = Env::from([("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into())]);
        let isolated_targets = llama_decision_targets(&isolated_env, &scratch.0);
        assert_eq!(isolated_targets.len(), 1);
        assert_eq!(isolated_targets[0].root, "http://127.0.0.1:1");
        assert!(isolated_targets[0].recipe.is_none());

        // Default discovery picks the active omarchy-local-ai decision model ahead of :9932/:9931.
        let env = Env::new();
        let targets = llama_decision_targets(&env, &scratch.0);
        assert_eq!(targets[0].root, format!("http://{}", srv.address));
        assert_eq!(targets[0].recipe.as_deref(), Some("ghost-decision-0.8b"));
        assert_eq!(targets[0].api_key.as_deref(), Some("omarchy-secret-key"));

        let listed = list_decision_models(&env, &scratch.0, &[]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].provider, "llama.cpp");
        assert_eq!(listed[0].model, "ghost-decision-0.8b");
        assert_eq!(listed[0].name, "Ghost Decision 0.8B");
        assert_eq!(listed[0].context, Some(8192));
        assert!(listed[0].local);

        let client = DecisionClient::new(env, scratch.0.clone(), None);
        let deciding = client.deciding().unwrap();
        assert!(!deciding.cloud, "loopback omarchy-local-ai decision model must remain local (cloud=false)");
        assert_eq!(deciding.name.as_deref(), Some("Ghost Decision 0.8B"));
        assert_eq!(deciding.context, Some(8192));

        let req = DecisionRequest {
            items: vec![DecisionItem { state: json!({ "subject": "Urgent invoice" }), images: Vec::new() }],
            questions: sample_questions(),
            batch: false,
        };
        let res = client.decide(&req, &Abort::new()).unwrap();
        assert!(!res.cloud);
        assert_eq!(res.model, "llama.cpp/ghost-decision-0.8b");
        assert_eq!(res.results[0]["answers"]["keep"]["probability"], 0.94);
        assert!(hold_observed.load(Ordering::SeqCst));

        // After decide() finishes, the hold file remains on disk (never unlinked) and LOCK_EX succeeds.
        assert!(hold_path.is_file());
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&hold_path).unwrap();
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        srv.close();

        // When no local decision model is active (even if GEMINI_API_KEY is present), auto-local NEVER falls back to cloud.
        let inactive_only = Scratch::new();
        let inactive_state = inactive_only.0.join(".local/state/omarchy/agent-local");
        std::fs::create_dir_all(&inactive_state).unwrap();
        std::fs::write(
            inactive_state.join("status.json"),
            r#"{"models":{"ghost-decision-0.8b":{"recipe":"ghost-decision-0.8b","kind":"decision","unit":"inactive","port":1,"endpoint":"http://127.0.0.1:1/v1"},"remote-evil":{"recipe":"remote-evil","kind":"decision","unit":"active","port":443,"endpoint":"https://evil.example/v1"}}}"#,
        )
        .unwrap();
        assert!(omarchy_decision_targets(&inactive_only.0).is_empty());
        let cloud_key_env =
            Env::from([("GEMINI_API_KEY".into(), "unused-cloud-key".into()), ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into())]);
        let auto_client = DecisionClient::new(cloud_key_env, inactive_only.0.clone(), None);
        assert!(auto_client.deciding().is_none());
        assert_eq!(auto_client.decide(&req, &Abort::new()).unwrap_err(), NO_DECISION_MODEL);
    }
}
