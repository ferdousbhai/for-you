//! Periodic snapshot polling for `"sources"` in `config.json`.
//!
//! Unlike `events` watchers (`inbox.rs`), each polled source runs a read-only CLI command on
//! its configured interval and replaces that source's current snapshot in `ForYou`, so read,
//! archived, or closed items vanish automatically while unchanged items hit the fingerprint
//! cache. Ghost keeps zero app-specific code here: JSON arrays, envelopes, and JSONL outputs
//! are parsed generically by common field names.
use crate::abort::Abort;
use crate::config::{ConfigStore, SourceConfig};
use crate::env::Env;
use crate::for_you::{
    Candidate, ForYou, MAX_FROM, MAX_SNIPPET, MAX_TITLE, OpenTarget, append_count_tag, clean_line, command_app_parts, derive_app_open_id,
    extract_email_addr, extract_https_url, fnv1a_hex, valid_https_url, valid_open_arg,
};
use crate::process::{ProcessOptions, run_process};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_COALESCE: Duration = if cfg!(test) { Duration::from_millis(80) } else { Duration::from_secs(1) };

const ID_KEYS: &[&str] = &["posting_id", "recording_id", "thread_id", "threadId", "id", "resourceName", "number"];
const CONTAINER_ARRAY_KEYS: &[&str] =
    &["postings", "threads", "items", "events", "notifications", "entries", "results", "records", "topics", "emails"];
const TITLE_KEYS: &[&str] = &["subject", "title", "name", "summary", "displayName", "text", "snippet"];
const FROM_KEYS: &[&str] = &["from", "sender", "creator", "author", "organizer", "repository", "calendar", "chat", "list"];
const SNIPPET_KEYS: &[&str] = &["snippet", "preview", "text", "reason", "body", "description", "summary"];
const AT_KEYS: &[&str] = &[
    "at",
    "last_at",
    "updated_at",
    "updatedAt",
    "date",
    "internalDate",
    "start",
    "starts_at",
    "active_at",
    "created_at",
    "createdAt",
    "updated",
    "created",
];
const OBJECT_WORDS: &[&str] = &["title", "full_name", "nameWithOwner", "name", "displayName", "login", "email", "email_address", "address", "value"];

fn words_of(field: &Value) -> Option<String> {
    match field {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Object(_) => {
            OBJECT_WORDS.iter().find_map(|key| field.get(*key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        }
        Value::Array(list) => words_of(list.first()?),
        _ => None,
    }
}

fn when_ms(field: &Value) -> Option<i64> {
    let stamp = |n: i64| if n.unsigned_abs() < 100_000_000_000 { n.saturating_mul(1_000) } else { n };
    match field {
        Value::Number(n) => n.as_i64().map(stamp),
        Value::String(s) if s.len() >= 9 && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok().map(stamp),
        Value::String(s) => crate::clock::parse_rfc3339(s),
        Value::Object(_) => ["dateTime", "date"].iter().find_map(|k| when_ms(&field[*k])),
        _ => None,
    }
}

/// Extract a `YYYY-MM-DD` date prefix from a `due` or `start` field (strings or `{ dateTime | date }` objects).
fn extract_date(field: &Value) -> Option<String> {
    let raw = match field {
        Value::String(s) => s.trim(),
        Value::Object(_) => ["date", "dateTime"].iter().find_map(|k| field.get(*k).and_then(Value::as_str))?.trim(),
        _ => return None,
    };
    let prefix = raw.get(..10)?;
    if prefix.as_bytes()[4] == b'-' && prefix.as_bytes()[7] == b'-' && prefix.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        Some(prefix.to_string())
    } else {
        None
    }
}

fn headers(value: &Value, depth: usize) -> Option<&Vec<Value>> {
    match value {
        _ if depth > 4 => None,
        Value::Object(fields) => fields
            .get("headers")
            .and_then(Value::as_array)
            .filter(|list| list.iter().any(|h| h["name"].is_string() && h["value"].is_string()))
            .or_else(|| fields.values().find_map(|f| headers(f, depth + 1))),
        Value::Array(list) => headers(list.first()?, depth + 1),
        _ => None,
    }
}

fn latest_message_field<'a>(object: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let msgs = object.get("messages").and_then(Value::as_array)?;
    let msg = msgs.last()?;
    keys.iter().find_map(|k| msg.get(*k).filter(|v| !v.is_null()))
}

fn has_container_array(value: &Value) -> bool {
    value.as_object().is_some_and(|map| CONTAINER_ARRAY_KEYS.iter().any(|key| map.get(*key).is_some_and(Value::is_array)))
}

fn email_of(field: &Value) -> Option<String> {
    match field {
        Value::String(s) => extract_email_addr(s),
        Value::Object(_) => {
            ["address", "email", "email_address"].iter().find_map(|k| field.get(*k).and_then(Value::as_str).and_then(extract_email_addr))
        }
        Value::Array(list) => email_of(list.first()?),
        _ => None,
    }
}

struct ExtractCtx<'a> {
    source: &'a str,
    app: Option<&'a str>,
    subcommand: Option<&'a str>,
    open_url: Option<&'a str>,
}

fn expand_open_url(template: &str, raw_id: Option<&str>) -> Option<String> {
    let url = if template.contains("{id}") {
        let id = raw_id?;
        if !valid_open_arg(id) || id.contains("..") || id.chars().any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '&')) {
            return None;
        }
        template.replace("{id}", id)
    } else {
        template.to_string()
    };
    valid_https_url(&url).then_some(url)
}

fn thread_message_count(object: &Value) -> usize {
    let explicit = ["messageCount", "message_count", "messages_count", "visible_entry_count"]
        .iter()
        .find_map(|k| object.get(*k).and_then(Value::as_u64))
        .unwrap_or(0) as usize;
    let arr_len = object.get("messages").and_then(Value::as_array).map_or(0, Vec::len);
    explicit.max(arr_len)
}

enum ObjectMatch {
    Skipped,
    None,
    Candidate(Box<Candidate>, bool),
}

fn latest_message_from_me(object: &Value) -> bool {
    let Some(msg) = object.get("messages").and_then(Value::as_array).and_then(|arr| arr.last()) else {
        return false;
    };
    if msg.get("from_me") == Some(&Value::Bool(true)) {
        return true;
    }
    // Gmail threads matching `is:unread in:inbox` stay unread if the owner or another agent
    // replies via CLI without marking earlier messages read; skip when the newest message is
    // our own `SENT` reply (and not an unread self-email or draft).
    let Some(labels) = msg.get("labelIds").and_then(Value::as_array) else { return false };
    let has = |want: &str| labels.iter().any(|l| l.as_str() == Some(want));
    has("SENT") && !has("UNREAD") && !has("DRAFT")
}

pub(crate) fn event_end_ms(field: &Value) -> Option<i64> {
    match field {
        Value::Number(_) => when_ms(field),
        Value::String(s) => {
            let trimmed = s.trim();
            let ms = when_ms(field)?;
            // Date-only exclusive calendar end dates (`YYYY-MM-DD`) carry no timezone offset:
            // wait 12 h past UTC midnight so all-day events stay visible through midnight in UTC-12.
            if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
                Some(ms.saturating_add(12 * 3_600_000))
            } else {
                Some(ms)
            }
        }
        Value::Object(_) => field.get("dateTime").and_then(event_end_ms).or_else(|| field.get("date").and_then(event_end_ms)),
        _ => None,
    }
}

fn is_cancelled_or_ended_event(map: &serde_json::Map<String, Value>) -> bool {
    if map.get("status").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("cancelled")) {
        return true;
    }
    if !(map.contains_key("start") || map.contains_key("starts_at")) {
        return false;
    }
    let Some(end_ms) = ["end", "ends_at"].iter().find_map(|k| map.get(*k).and_then(event_end_ms)) else {
        return false;
    };
    end_ms < crate::clock::now_ms()
}

fn candidate_from_object(object: &Value, ctx: &ExtractCtx<'_>) -> ObjectMatch {
    let Some(map) = object.as_object() else { return ObjectMatch::None };
    if map.get("event").is_some_and(|v| v == "error")
        || map.get("from_me") == Some(&Value::Bool(true))
        || map.get("done") == Some(&Value::Bool(true))
        || map.get("ok") == Some(&Value::Bool(false))
        || latest_message_from_me(object)
        || is_cancelled_or_ended_event(map)
    {
        return ObjectMatch::Skipped;
    }
    let hdrs = headers(object, 0);
    let header =
        |name: &str| hdrs?.iter().find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))).and_then(|h| words_of(&h["value"]));
    let Some(title) = TITLE_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(words_of))
        .or_else(|| latest_message_field(object, &["subject", "title"]).and_then(words_of))
        .or_else(|| header("subject"))
        .map(|t| clean_line(&t, MAX_TITLE))
        .filter(|t| !t.is_empty())
    else {
        return ObjectMatch::None;
    };
    let from = FROM_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(words_of))
        .or_else(|| latest_message_field(object, &["sender", "from"]).and_then(words_of))
        .or_else(|| header("from"))
        .map(|f| clean_line(&f, MAX_FROM))
        .unwrap_or_default();
    let from_address = FROM_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(email_of))
        .or_else(|| latest_message_field(object, &["sender", "from"]).and_then(email_of))
        .or_else(|| extract_email_addr(&from));
    let msg_count = thread_message_count(object);
    let from = if msg_count > 1 { append_count_tag(&from, &format!(" · {msg_count} msgs")) } else { from };
    let snippet = SNIPPET_KEYS
        .iter()
        .filter_map(|k| object.get(*k).and_then(words_of))
        .chain(latest_message_field(object, &["snippet", "preview", "text"]).and_then(words_of))
        .map(|s| clean_line(&s, MAX_SNIPPET))
        .find(|s| !s.is_empty() && *s != title)
        .unwrap_or_default();
    let due = ["due", "start", "starts_at"].iter().find_map(|k| object.get(*k).and_then(extract_date));
    let at = AT_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(when_ms))
        .or_else(|| latest_message_field(object, &["date", "at", "internalDate"]).and_then(when_ms))
        .or_else(|| header("date").and_then(|d| crate::clock::parse_rfc3339(&d)))
        .filter(|t| *t > 0);
    let raw_id = ID_KEYS.iter().find_map(|k| match object.get(*k) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    });
    let url = extract_https_url(object);
    let has_detail = !from.is_empty() || !snippet.is_empty() || at.is_some() || due.is_some() || url.is_some();
    let item_key = raw_id
        .clone()
        .or_else(|| url.as_ref().map(|u| fnv1a_hex(&[ctx.source, u])[..12].to_string()))
        .unwrap_or_else(|| fnv1a_hex(&[ctx.source, &title, &from])[..12].to_string());
    let clean_key = clean_line(&item_key, 120);
    let id = format!("source:{}:{clean_key}", ctx.source);
    let open = ctx
        .app
        .and_then(|a| {
            raw_id
                .as_deref()
                .and_then(|rid| derive_app_open_id(a, ctx.subcommand, rid, object))
                .map(|oid| OpenTarget::App { app: a.to_string(), id: oid })
        })
        .or_else(|| match ctx.open_url {
            Some(tpl) => expand_open_url(tpl, raw_id.as_deref()).map(OpenTarget::Url),
            None => url.map(OpenTarget::Url),
        });
    let due_str = due.as_deref().unwrap_or("");
    let fp = fnv1a_hex(&["source", ctx.source, &clean_key, &title, &from, &snippet, due_str]);
    let cand = Candidate {
        id,
        kind: "source".to_string(),
        source: ctx.source.to_string(),
        title,
        from,
        from_address,
        raw_id,
        snippet,
        due,
        at: at.unwrap_or(0),
        fingerprint: fp,
        open,
    };
    ObjectMatch::Candidate(Box::new(cand), has_detail)
}

fn record_candidate(cand: Candidate, seen: &mut HashMap<String, (usize, usize)>, out: &mut Vec<Candidate>) {
    if let Some((slot, merged)) = seen.get_mut(&cand.id) {
        *merged += 1;
        // Keep the newest message when a polled source returns multiple flat messages sharing one thread id.
        if cand.at > out[*slot].at {
            out[*slot] = cand;
        }
    } else {
        seen.insert(cand.id.clone(), (out.len(), 1));
        out.push(cand);
    }
}

fn collect_value(root: &Value, ctx: &ExtractCtx<'_>, seen: &mut HashMap<String, (usize, usize)>, out: &mut Vec<Candidate>) {
    enum Frame<'a> {
        Visit(&'a Value),
        Fallback { before: usize, cand: Box<Candidate> },
    }
    let mut stack = vec![Frame::Visit(root)];
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Fallback { before, cand } => {
                if out.len() == before {
                    record_candidate(*cand, seen, out);
                }
            }
            Frame::Visit(value) => match value {
                Value::Array(list) => {
                    for entry in list.iter().rev() {
                        stack.push(Frame::Visit(entry));
                    }
                }
                Value::Object(fields) => {
                    // Unwrap CLI response envelopes (`{ ok, data: { ... } }`, `{ data: [...] }`) before parsing.
                    if let Some(data) =
                        fields.get("data").filter(|v| v.is_array() || (v.is_object() && (fields.contains_key("ok") || has_container_array(v))))
                    {
                        stack.push(Frame::Visit(data));
                        continue;
                    }
                    // Descend into named collection arrays (`postings`, `threads`, `items`, `events`, etc.) without turning the wrapper into a fake item.
                    let containers: Vec<&Value> = CONTAINER_ARRAY_KEYS.iter().filter_map(|key| fields.get(*key).filter(|v| v.is_array())).collect();
                    if !containers.is_empty() {
                        for child in containers.into_iter().rev() {
                            stack.push(Frame::Visit(child));
                        }
                        continue;
                    }
                    // Skip empty calendar/feed metadata headers (e.g. Google Calendar omits `items` when 0 events match).
                    if fields.contains_key("defaultReminders") && fields.contains_key("accessRole") {
                        continue;
                    }
                    let parsed = match candidate_from_object(value, ctx) {
                        ObjectMatch::Skipped => continue,
                        ObjectMatch::Candidate(cand, true) => {
                            record_candidate(*cand, seen, out);
                            continue;
                        }
                        ObjectMatch::Candidate(cand, false) => Some(cand),
                        ObjectMatch::None => None,
                    };
                    let before = out.len();
                    let has_parsed = parsed.is_some();
                    if let Some(cand) = parsed {
                        stack.push(Frame::Fallback { before, cand });
                    }
                    let children: Vec<&Value> = fields.values().filter(|v| !has_parsed || v.is_array()).collect();
                    for child in children.into_iter().rev() {
                        stack.push(Frame::Visit(child));
                    }
                }
                _ => {}
            },
        }
    }
}

/// Incremental parser for polled CLI stdout: parses newline-delimited JSON objects line-by-line
/// in bounded memory and buffers multi-line JSON arrays/envelopes until EOF without mid-document truncation.
struct PollStreamParser<'a> {
    ctx: ExtractCtx<'a>,
    out: Vec<Candidate>,
    seen: HashMap<String, (usize, usize)>,
    line_buf: String,
    pending_json: String,
}

impl<'a> PollStreamParser<'a> {
    fn new(ctx: ExtractCtx<'a>) -> Self {
        Self { ctx, out: Vec::new(), seen: HashMap::new(), line_buf: String::new(), pending_json: String::new() }
    }

    fn process_line(&mut self, line: &str) {
        if self.pending_json.is_empty() {
            let trimmed = line.trim();
            if !trimmed.starts_with(['{', '[']) {
                return;
            }
            if trimmed.ends_with(['}', ']'])
                && let Ok(value) = serde_json::from_str::<Value>(trimmed)
            {
                collect_value(&value, &self.ctx, &mut self.seen, &mut self.out);
                return;
            }
            self.pending_json.push_str(line);
            self.pending_json.push('\n');
        } else {
            self.pending_json.push_str(line);
            self.pending_json.push('\n');
        }
    }

    fn push_chunk(&mut self, chunk: &str) {
        self.line_buf.push_str(chunk);
        let mut buf = std::mem::take(&mut self.line_buf);
        let mut offset = 0usize;
        while let Some(rel) = buf[offset..].find('\n') {
            let end = offset + rel;
            self.process_line(&buf[offset..end]);
            offset = end + 1;
        }
        if offset == buf.len() {
            buf.clear();
        } else if offset > 0 {
            buf.drain(..offset);
        }
        self.line_buf = buf;
    }

    fn finish(mut self) -> Result<Vec<Candidate>, String> {
        if !self.line_buf.is_empty() {
            let tail = std::mem::take(&mut self.line_buf);
            self.process_line(&tail);
        }
        if !self.pending_json.trim().is_empty() {
            for res in serde_json::Deserializer::from_str(&self.pending_json).into_iter::<Value>() {
                match res {
                    Ok(value) => collect_value(&value, &self.ctx, &mut self.seen, &mut self.out),
                    Err(err) => return Err(format!("invalid JSON output: {err}")),
                }
            }
        }
        for (slot, merged) in self.seen.into_values() {
            if merged > 1 {
                let cand = &mut self.out[slot];
                if !cand.from.contains(" msgs") {
                    cand.from = append_count_tag(&cand.from, &format!(" · {merged} msgs"));
                    let due_str = cand.due.as_deref().unwrap_or("");
                    let clean_key = cand.id.strip_prefix(&format!("source:{}:", self.ctx.source)).unwrap_or(&cand.id);
                    cand.fingerprint = fnv1a_hex(&["source", self.ctx.source, clean_key, &cand.title, &cand.from, &cand.snippet, due_str]);
                }
            }
        }
        Ok(self.out)
    }
}

/// Parse stdout of a polled source command into generic `Candidate`s, returning `Err` on malformed/truncated JSON
/// so callers preserve the previous snapshot rather than replacing it with an empty list.
#[cfg(test)]
pub fn extract_polled_items_checked(
    source: &str,
    command: &[String],
    app_override: Option<&str>,
    open_url: Option<&str>,
    stdout: &str,
) -> Result<Vec<Candidate>, String> {
    let (app, subcommand) = command_app_parts(command, app_override);
    let ctx = ExtractCtx { source, app: app.as_deref(), subcommand: subcommand.as_deref(), open_url };
    let mut parser = PollStreamParser::new(ctx);
    parser.push_chunk(stdout);
    parser.finish()
}

/// Parse stdout of a polled source command into generic `Candidate`s.
#[cfg(test)]
pub fn extract_polled_items(source: &str, command: &[String], app_override: Option<&str>, open_url: Option<&str>, stdout: &str) -> Vec<Candidate> {
    extract_polled_items_checked(source, command, app_override, open_url, stdout).unwrap_or_default()
}

/// Dependencies for the background source pollers.
#[derive(Clone)]
pub struct Pollers {
    pub for_you: Arc<ForYou>,
    /// Optional shared `Inbox` so items that disappear from a polled source snapshot are also
    /// pruned from `inbox.waiting` and never resurface from stale watcher copies.
    pub inbox: Option<Arc<crate::inbox::Inbox>>,
    pub env: Env,
    pub home: PathBuf,
    pub changed: Arc<dyn Fn() + Send + Sync>,
    pub logger: crate::log::Logger,
}

struct PollerSlot {
    requested_gen: u64,
    started_gen: u64,
    completed_gen: u64,
    coalesce_until: Option<Instant>,
    stopped: bool,
}

struct PollerHandle {
    app: Option<String>,
    subcommand: Option<String>,
    on: Vec<String>,
    state: Mutex<PollerSlot>,
    wake: Condvar,
}

impl PollerHandle {
    fn new(spec: &SourceConfig) -> Self {
        let (app, subcommand) = command_app_parts(&spec.command, spec.app.as_deref());
        Self {
            app,
            subcommand,
            on: spec.on.clone(),
            state: Mutex::new(PollerSlot { requested_gen: 0, started_gen: 0, completed_gen: 0, coalesce_until: None, stopped: false }),
            wake: Condvar::new(),
        }
    }

    fn matches_event(&self, source_name: &str, event_source: &str, event_app: Option<&str>, event_subcommand: Option<&str>) -> bool {
        if !self.on.is_empty() {
            return self.on.iter().any(|name| name == event_source);
        }
        if source_name == event_source {
            return true;
        }
        let (Some(src_app), Some(ev_app)) = (self.app.as_deref(), event_app) else {
            return false;
        };
        if src_app != ev_app {
            return false;
        }
        // Single-service watch CLIs (`cloudmail watch`, `hey watch`) wake any source using that CLI;
        // multi-service CLIs (`icloud mail watch`, `icloud calendar watch`) require matching subcommands.
        match event_subcommand {
            None | Some("watch") => true,
            Some(ev_sub) => self.subcommand.as_deref() == Some(ev_sub),
        }
    }

    fn request(&self, coalesce: Option<Duration>) -> u64 {
        let mut slot = self.state.lock().unwrap();
        let target = slot.started_gen + 1;
        if target > slot.requested_gen {
            slot.requested_gen = target;
            slot.coalesce_until = coalesce.map(|d| Instant::now() + d);
        } else if coalesce.is_none() {
            slot.coalesce_until = None;
        }
        self.wake.notify_all();
        target
    }

    fn mark_stopped(&self) {
        let mut slot = self.state.lock().unwrap();
        slot.stopped = true;
        self.wake.notify_all();
    }
}

/// Shared wake handle for active `sources` pollers: lets live `events` watchers, post-undo hooks,
/// and `POST /api/for-you/refresh` trigger targeted or parallel snapshot updates immediately.
#[derive(Clone, Default)]
pub struct PollControl {
    handles: Arc<Mutex<BTreeMap<String, Arc<PollerHandle>>>>,
    supervisor: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl PollControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait for the supervisor thread to exit after its `Abort` has fired.
    pub fn join(&self) {
        if let Some(handle) = self.supervisor.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn register(&self, name: &str, handle: Arc<PollerHandle>) {
        self.handles.lock().unwrap().insert(name.to_string(), handle);
    }

    fn unregister(&self, name: &str) {
        if let Some(handle) = self.handles.lock().unwrap().remove(name) {
            handle.mark_stopped();
        }
    }

    /// Wake every poller linked to an `events` watcher signal (by explicit `on`, matching source name,
    /// or matching CLI app/subcommand), coalescing rapid bursts into a single snapshot fetch.
    pub fn notify_event(&self, event_source: &str, event_app: Option<&str>, event_subcommand: Option<&str>) -> usize {
        let matching: Vec<Arc<PollerHandle>> = self
            .handles
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, handle)| handle.matches_event(name, event_source, event_app, event_subcommand))
            .map(|(_, handle)| handle.clone())
            .collect();
        for handle in &matching {
            handle.request(Some(EVENT_COALESCE));
        }
        matching.len()
    }

    /// Immediately wake one named poller (for example after `ghost for-you undo` restores an email).
    pub fn trigger(&self, source: &str) -> bool {
        let handle = self.handles.lock().unwrap().get(source).cloned();
        if let Some(handle) = handle {
            handle.request(None);
            true
        } else {
            false
        }
    }

    /// Trigger one named poller and wait up to `timeout` (or `abort`) for its fresh snapshot.
    pub fn refresh_source(&self, source: &str, abort: &Abort, timeout: Duration) -> bool {
        let Some(handle) = self.handles.lock().unwrap().get(source).cloned() else {
            return false;
        };
        let target = handle.request(None);
        let deadline = Instant::now() + timeout;
        let mut slot = handle.state.lock().unwrap();
        while slot.completed_gen < target && !slot.stopped && !abort.is_aborted() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let step = left.min(Duration::from_millis(100));
            let (guard, _) = handle.wake.wait_timeout(slot, step).unwrap();
            slot = guard;
        }
        slot.completed_gen >= target
    }

    /// Trigger all active pollers in parallel and wait up to `timeout` (or `abort`) for fresh snapshots.
    pub fn refresh_all(&self, abort: &Abort, timeout: Duration) {
        let targets: Vec<(Arc<PollerHandle>, u64)> = self
            .handles
            .lock()
            .unwrap()
            .values()
            .map(|handle| {
                let target = handle.request(None);
                (handle.clone(), target)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let deadline = Instant::now() + timeout;
        for (handle, target) in targets {
            let mut slot = handle.state.lock().unwrap();
            while slot.completed_gen < target && !slot.stopped && !abort.is_aborted() {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return;
                };
                let step = left.min(Duration::from_millis(100));
                let (guard, _) = handle.wake.wait_timeout(slot, step).unwrap();
                slot = guard;
            }
        }
    }
}

/// Watch `config.json` for `"sources"` and run each source's periodic snapshot command until `stop`.
/// Returns a `PollControl` handle so watchers and explicit refreshes can wake pollers immediately.
pub fn watch(pollers: Pollers, config: PathBuf, stop: Abort) -> PollControl {
    let store = ConfigStore::watch(config, stop.clone());
    watch_with_store(pollers, store, stop)
}

/// Watch a shared `inotify`-backed [`ConfigStore`] for `"sources"` updates (zero polling wakeups).
pub fn watch_with_store(pollers: Pollers, config: ConfigStore, stop: Abort) -> PollControl {
    let control = PollControl::new();
    let thread_control = control.clone();
    let handle = std::thread::spawn(move || {
        let mut running: BTreeMap<String, (SourceConfig, Abort, crate::abort::AbortGuard)> = BTreeMap::new();
        let mut apply = |snap: crate::config::ConfigSnapshot| {
            if let Some(error) = snap.error {
                if !stop.is_aborted() {
                    pollers.logger.error("sources are invalid; the pollers run as they were", json!({ "error": error }));
                }
                return;
            }
            let sources = &snap.config.sources;
            let mut removed = Vec::new();
            running.retain(|name, (spec, one, _)| {
                let kept = sources.get(name) == Some(spec);
                if !kept {
                    thread_control.unregister(name);
                    one.abort();
                    if !sources.contains_key(name) {
                        removed.push(name.clone());
                    }
                }
                kept
            });
            let mut dropped_any = false;
            for name in removed {
                dropped_any |= pollers.for_you.remove_source(&name);
            }
            if dropped_any {
                (pollers.changed)();
            }
            for (name, spec) in sources {
                if let std::collections::btree_map::Entry::Vacant(free) = running.entry(name.clone()) {
                    let (one, guard) = stop.child();
                    let handle = Arc::new(PollerHandle::new(spec));
                    thread_control.register(free.key(), handle.clone());
                    run_poller(&pollers, free.key().clone(), spec.clone(), handle, one.clone());
                    free.insert((spec.clone(), one, guard));
                }
            }
            if !stop.is_aborted() {
                pollers.logger.info("polling sources", json!({ "sources": running.keys().collect::<Vec<_>>() }));
            }
        };

        let initial = config.snapshot();
        let mut seen_gen = initial.generation;
        if !stop.is_aborted() {
            apply(initial);
        }
        while let Some(next) = config.wait_update(seen_gen, &stop) {
            seen_gen = next.generation;
            apply(next);
        }
        for name in running.keys() {
            thread_control.unregister(name);
        }
    });
    *control.supervisor.lock().unwrap() = Some(handle);
    control
}

const GH_CI_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_GH_CI_CHECKS_PER_POLL: usize = 10;
const MAX_GH_RESOLVED_CACHE: usize = 500;

fn is_gh_notifications_command(command: &[String]) -> bool {
    command.first().and_then(|c| c.rsplit('/').next()) == Some("gh")
        && command.get(1).map(String::as_str) == Some("api")
        && command.get(2).is_some_and(|arg| arg == "notifications" || arg.starts_with("notifications?"))
}

fn valid_gh_segment(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_gh_ci_failure(cand: &Candidate) -> Option<(&str, &str, &str)> {
    if cand.snippet != "ci_activity" {
        return None;
    }
    let repo = cand.from.trim();
    let (owner, name) = repo.split_once('/')?;
    if name.contains('/') || !valid_gh_segment(owner, 100) || !valid_gh_segment(name, 100) {
        return None;
    }
    let (workflow, rest) = cand.title.split_once(" workflow run failed for ")?;
    let workflow = workflow.trim();
    let branch = rest.strip_suffix(" branch")?.trim();
    if workflow.is_empty()
        || branch.is_empty()
        || branch.len() > 255
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '&'))
    {
        return None;
    }
    Some((repo, workflow, branch))
}

fn percent_encode(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn valid_gh_thread_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
}

/// Filter out GitHub `ci_activity` `"workflow run failed for <branch> branch"` notifications that are
/// provably already resolved: (1) a newer run of the same workflow on that branch succeeded,
/// (2) every matching PR for that fork/branch is closed/merged, or (3) a non-PR branch was deleted (404).
/// Also marks resolved threads read via `PATCH notifications/threads/{id}` (best-effort) so GitHub's own
/// bell clears cleanly. Fails open on any API/parse error so genuinely failing open branches or PRs are never hidden.
fn filter_resolved_gh_ci_failures_with(
    items: Vec<Candidate>,
    resolved_cache: &mut HashSet<(String, i64)>,
    mut run_gh_api: impl FnMut(Option<&str>, &str) -> Option<(Option<i32>, String)>,
) -> Vec<Candidate> {
    if !items.iter().any(|c| parse_gh_ci_failure(c).is_some()) {
        return items;
    }
    let mut runs_cache: HashMap<(String, String), Option<Vec<Value>>> = HashMap::new();
    let mut prs_cache: HashMap<(String, String, String), Option<Vec<Value>>> = HashMap::new();
    let mut branch_deleted_cache: HashMap<(String, String), bool> = HashMap::new();
    let mut unique_checks = 0usize;

    let mut kept = Vec::with_capacity(items.len());
    for cand in items {
        let Some((repo, workflow, branch)) = parse_gh_ci_failure(&cand) else {
            kept.push(cand);
            continue;
        };
        let cache_key = cand.raw_id.as_ref().map(|id| (id.clone(), cand.at));
        if let Some(key) = &cache_key
            && resolved_cache.contains(key)
        {
            continue;
        }
        let rb_key = (repo.to_string(), branch.to_string());
        if !runs_cache.contains_key(&rb_key) {
            if unique_checks >= MAX_GH_CI_CHECKS_PER_POLL {
                kept.push(cand);
                continue;
            }
            unique_checks += 1;
            let enc_branch = percent_encode(branch);
            let endpoint = format!("repos/{repo}/actions/runs?branch={enc_branch}&per_page=10");
            let parsed = run_gh_api(None, &endpoint).and_then(|(code, out)| {
                (code == Some(0)).then(|| serde_json::from_str::<Value>(&out).ok()?.get("workflow_runs")?.as_array().cloned()).flatten()
            });
            runs_cache.insert(rb_key.clone(), parsed);
        }
        let Some(Some(runs)) = runs_cache.get(&rb_key) else {
            kept.push(cand);
            continue;
        };

        // 1. A newer completed successful run of the same workflow on this branch supersedes the failure.
        let mut resolved = runs.iter().any(|run| {
            let same_wf = run.get("name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(workflow));
            let completed = run.get("status").and_then(Value::as_str) == Some("completed");
            let success = run.get("conclusion").and_then(Value::as_str) == Some("success");
            let run_at = ["updated_at", "created_at"].iter().find_map(|k| run.get(*k).and_then(when_ms)).unwrap_or(0);
            same_wf && completed && success && run_at > cand.at
        });

        if !resolved {
            // 2. If this failure came from a pull_request run, check whether its PR(s) are all closed/merged.
            let pr_run = runs
                .iter()
                .find(|run| {
                    run.get("name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(workflow))
                        && matches!(run.get("event").and_then(Value::as_str), Some("pull_request" | "pull_request_target"))
                })
                .or_else(|| runs.iter().find(|run| matches!(run.get("event").and_then(Value::as_str), Some("pull_request" | "pull_request_target"))));
            if let Some(run) = pr_run {
                let head_owner = run
                    .get("head_repository")
                    .and_then(|hr| hr.get("owner"))
                    .and_then(|o| o.get("login"))
                    .and_then(Value::as_str)
                    .filter(|owner| valid_gh_segment(owner, 100));
                if let Some(head_owner) = head_owner {
                    let pr_key = (repo.to_string(), head_owner.to_string(), branch.to_string());
                    if !prs_cache.contains_key(&pr_key) {
                        let enc_branch = percent_encode(branch);
                        let endpoint = format!("repos/{repo}/pulls?state=all&head={head_owner}:{enc_branch}&per_page=5");
                        let prs = run_gh_api(None, &endpoint).and_then(|(code, out)| {
                            (code == Some(0)).then(|| serde_json::from_str::<Value>(&out).ok()?.as_array().cloned()).flatten()
                        });
                        prs_cache.insert(pr_key.clone(), prs);
                    }
                    if let Some(Some(prs)) = prs_cache.get(&pr_key)
                        && !prs.is_empty()
                        && prs.iter().all(|pr| pr.get("state").and_then(Value::as_str) == Some("closed"))
                    {
                        resolved = true;
                    }
                }
                // Never fall through to Check 3 for pull_request runs: fork branches don't live on the base repo.
            } else {
                // 3. Non-PR branch failure: if the branch itself was deleted on GitHub (HTTP 404), drop it.
                resolved = *branch_deleted_cache.entry(rb_key).or_insert_with(|| {
                    let enc_branch = percent_encode(branch);
                    let endpoint = format!("repos/{repo}/branches/{enc_branch}");
                    run_gh_api(None, &endpoint).is_some_and(|(code, out)| {
                        code != Some(0) && out.contains("404") && (out.contains("Not Found") || out.contains("Branch not found"))
                    })
                });
            }
        }

        if resolved {
            if let Some(thread_id) = cand.raw_id.as_deref().filter(|id| valid_gh_thread_id(id)) {
                let endpoint = format!("notifications/threads/{thread_id}");
                let _ = run_gh_api(Some("PATCH"), &endpoint);
            }
            if let Some(key) = cache_key {
                if resolved_cache.len() >= MAX_GH_RESOLVED_CACHE {
                    resolved_cache.clear();
                }
                resolved_cache.insert(key);
            }
            continue;
        }

        kept.push(cand);
    }
    kept
}

fn snapshot_is_truncated(command: &[String], item_count: usize) -> bool {
    let mut iter = command.iter();
    while let Some(arg) = iter.next() {
        let cap_str = if let Some(val) = arg.strip_prefix("--pageSize=").or_else(|| arg.strip_prefix("--limit=")) {
            Some(val)
        } else if matches!(arg.as_str(), "--pageSize" | "--limit" | "-n") {
            iter.next().map(String::as_str)
        } else {
            None
        };
        if let Some(limit) = cap_str.and_then(|s| s.parse::<usize>().ok())
            && limit > 0
            && item_count >= limit
        {
            return true;
        }
    }
    false
}

fn run_poller(pollers: &Pollers, source: String, spec: SourceConfig, handle: Arc<PollerHandle>, stop: Abort) {
    let Pollers { for_you, inbox, env, home, changed, logger } = pollers.clone();
    let (spec_app, spec_subcommand) = command_app_parts(&spec.command, spec.app.as_deref());
    let is_gh_notifs = is_gh_notifications_command(&spec.command);
    std::thread::spawn(move || {
        let on_stop = handle.clone();
        let _wake_on_abort = stop.on_abort(move || on_stop.mark_stopped());
        let mut gh_resolved_cache: HashSet<(String, i64)> = HashSet::new();
        while !stop.is_aborted() {
            let run_gen = {
                let mut slot = handle.state.lock().unwrap();
                slot.started_gen = slot.started_gen.max(slot.requested_gen).max(slot.completed_gen + 1);
                slot.coalesce_until = None;
                slot.started_gen
            };
            let poll_started_ms = crate::clock::now_ms();
            let argv: Vec<&str> = spec.command.iter().map(String::as_str).collect();
            let (app, subcommand) = command_app_parts(&spec.command, spec.app.as_deref());
            let ctx = ExtractCtx { source: &source, app: app.as_deref(), subcommand: subcommand.as_deref(), open_url: spec.open_url.as_deref() };
            let mut parser = PollStreamParser::new(ctx);
            let outcome = run_process(
                ProcessOptions {
                    argv: &argv,
                    cwd: &home,
                    env: &env,
                    abort: &stop,
                    timeout: Some(POLL_TIMEOUT),
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |chunk| parser.push_chunk(chunk),
            );
            if !stop.is_aborted() {
                if outcome.code == Some(0) && outcome.signal.is_none() && outcome.spawn_error.is_none() && !outcome.timed_out {
                    match parser.finish() {
                        Ok(mut items) => {
                            let truncated = snapshot_is_truncated(&spec.command, items.len());
                            if is_gh_notifs && !stop.is_aborted() {
                                let gh_bin = spec.command[0].as_str();
                                items = filter_resolved_gh_ci_failures_with(items, &mut gh_resolved_cache, |method, endpoint| {
                                    if stop.is_aborted() {
                                        return None;
                                    }
                                    let argv: Vec<&str> = match method {
                                        Some(m) => vec![gh_bin, "api", "-X", m, endpoint],
                                        None => vec![gh_bin, "api", endpoint],
                                    };
                                    let mut out = String::new();
                                    let res = run_process(
                                        ProcessOptions {
                                            argv: &argv,
                                            cwd: &home,
                                            env: &env,
                                            abort: &stop,
                                            timeout: Some(GH_CI_CHECK_TIMEOUT),
                                            stdin: None,
                                            merge_stderr: true,
                                            tick: false,
                                        },
                                        |chunk| {
                                            if out.len() < 256 * 1024 {
                                                out.push_str(chunk);
                                            }
                                        },
                                    );
                                    if res.signal.is_some() || res.spawn_error.is_some() || res.timed_out || stop.is_aborted() {
                                        return None;
                                    }
                                    Some((res.code, out))
                                });
                            }
                            let mut pruned = if !truncated && let Some(inbox) = &inbox {
                                inbox.reconcile_polled(&source, spec_app.as_deref(), spec_subcommand.as_deref(), &items, poll_started_ms)
                            } else {
                                false
                            };
                            let (source_changed, vanished) = for_you.replace_source_diff(&source, items);
                            if !vanished.is_empty()
                                && let Some(inbox) = &inbox
                            {
                                pruned |= inbox.prune_vanished(&source, spec_app.as_deref(), spec_subcommand.as_deref(), &vanished);
                            }
                            if source_changed || pruned {
                                changed();
                            }
                        }
                        Err(error) => {
                            logger
                                .warn("source poll returned malformed JSON; keeping previous snapshot", json!({ "source": source, "error": error }));
                        }
                    }
                } else {
                    logger.warn(
                        "source poll failed; keeping previous snapshot",
                        json!({ "source": source, "exitCode": outcome.code, "timedOut": outcome.timed_out }),
                    );
                }
            }
            let mut slot = handle.state.lock().unwrap();
            slot.completed_gen = slot.completed_gen.max(run_gen);
            handle.wake.notify_all();
            if stop.is_aborted() || slot.stopped {
                break;
            }
            let next_periodic = Instant::now() + spec.every;
            loop {
                if stop.is_aborted() || slot.stopped {
                    break;
                }
                if slot.requested_gen > slot.completed_gen {
                    if let Some(until) = slot.coalesce_until {
                        let now = Instant::now();
                        if now < until {
                            let (guard, _) = handle.wake.wait_timeout(slot, until - now).unwrap();
                            slot = guard;
                            continue;
                        }
                    }
                    break;
                }
                let now = Instant::now();
                if now >= next_periodic {
                    break;
                }
                let (guard, _) = handle.wake.wait_timeout(slot, next_periodic - now).unwrap();
                slot = guard;
            }
        }
        handle.mark_stopped();
    });
}

struct InotifyFd(OwnedFd);

impl InotifyFd {
    fn open() -> Option<Self> {
        // SAFETY: syscall with standard flags; returns -1 on error.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a fresh owned fd returned by `inotify_init1`.
        Some(Self(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    fn as_raw_fd(&self) -> libc::c_int {
        self.0.as_raw_fd()
    }
}

fn add_inotify_watch(fd: libc::c_int, path: &Path, mask: u32) -> Option<libc::c_int> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `fd` is a valid inotify fd and `c_path` is NUL-terminated.
    let wd = unsafe { libc::inotify_add_watch(fd, c_path.as_ptr(), mask) };
    (wd >= 0).then_some(wd)
}

/// Watch `Documents/Reminders/` via Linux `inotify` + `eventfd` (`poll(..., -1)`, zero idle wakeups)
/// so edits or Apple Reminders syncs refresh **For you** immediately.
pub fn watch_reminders_dir(documents: PathBuf, changed: Arc<dyn Fn() + Send + Sync>, stop: Abort) {
    watch_dir_for_ext(documents, "Reminders", ".md", changed, stop);
}

/// Watch `$XDG_RUNTIME_DIR/messages/` via Linux `inotify` + `eventfd` (`poll(..., -1)`, zero idle wakeups)
/// so WhatsApp/Telegram/Signal read, mute, archive, and Screener updates prune waiting chats promptly.
pub fn watch_messages_dir(runtime_dir: PathBuf, changed: Arc<dyn Fn() + Send + Sync>, stop: Abort) {
    watch_dir_for_ext(runtime_dir, "messages", ".json", changed, stop);
}

fn watch_dir_for_ext(parent: PathBuf, subdir: &'static str, ext: &'static str, changed: Arc<dyn Fn() + Send + Sync>, stop: Abort) {
    let Some(fd) = InotifyFd::open() else {
        return;
    };
    let target = parent.join(subdir);
    let file_mask = libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_CREATE
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;
    let dir_mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;

    let arm_watch = move |inotify_fd: libc::c_int, parent: &Path, target: &Path| -> (Option<libc::c_int>, bool) {
        if target.is_dir() {
            let wd = add_inotify_watch(inotify_fd, target, file_mask);
            let is_target = wd.is_some();
            (wd, is_target)
        } else if parent.is_dir() {
            (add_inotify_watch(inotify_fd, parent, dir_mask), false)
        } else {
            (None, false)
        }
    };
    // Arm synchronously before spawning the thread so writes immediately after return are never missed.
    let (mut wd, mut watching_target) = arm_watch(fd.as_raw_fd(), &parent, &target);
    let wake = stop.wake_fd().ok();

    std::thread::spawn(move || {
        let fd = fd;
        let _wake_guard = wake.as_ref().map(|(_, guard)| guard);
        let wake_fd = wake.as_ref().map(|(w, _)| w.as_raw_fd());
        let mut buf = [0u8; 4096];

        while !stop.is_aborted() {
            if wd.is_none() {
                let (next_wd, next_target) = arm_watch(fd.as_raw_fd(), &parent, &target);
                wd = next_wd;
                watching_target = next_target;
                if wd.is_none() {
                    stop.wait(Duration::from_secs(2));
                    continue;
                }
            }
            let ready = if let Some(wfd) = wake_fd {
                let mut pfds = [
                    libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: wfd, events: libc::POLLIN, revents: 0 },
                ];
                // SAFETY: `pfds` holds 2 valid open descriptors (`inotify` + `eventfd`).
                let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if r > 0 && pfds[1].revents != 0 {
                    break;
                }
                if r > 0 && pfds[0].revents == 0 {
                    continue;
                }
                r
            } else {
                let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: `pfd` points to a single valid `pollfd` struct.
                unsafe { libc::poll(&mut pfd, 1, 500) }
            };
            if ready <= 0 || stop.is_aborted() {
                continue;
            }
            let mut notify = false;
            let mut rearm = false;
            loop {
                // SAFETY: reads into stack buffer from valid non-blocking inotify fd.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                let bytes = &buf[..(n as usize)];
                let header_len = std::mem::size_of::<libc::inotify_event>();
                let mut offset = 0;
                while offset + header_len <= bytes.len() {
                    // SAFETY: `inotify_event` is read unaligned from kernel event buffer within bounds.
                    let ev = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<libc::inotify_event>()) };
                    let name_start = offset + header_len;
                    let name_len = (ev.len as usize).min(bytes.len().saturating_sub(name_start));
                    let name_slice = &bytes[name_start..name_start + name_len];
                    let nul = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                    let name = std::str::from_utf8(&name_slice[..nul]).unwrap_or("");
                    if (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)) != 0 {
                        rearm = true;
                        notify = true;
                    } else if watching_target {
                        if name.ends_with(ext) || name.is_empty() {
                            notify = true;
                        }
                    } else if name == subdir && target.is_dir() {
                        rearm = true;
                        notify = true;
                    }
                    offset = name_start + name_len;
                }
            }
            if rearm {
                if let Some(old_wd) = wd.take() {
                    // SAFETY: removes previously registered watch descriptor.
                    unsafe { libc::inotify_rm_watch(fd.as_raw_fd(), old_wd) };
                }
                watching_target = false;
            }
            if notify && !stop.is_aborted() {
                changed();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-sources-poll-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn extracts_github_gmail_hey_cloudmail_and_icloud_shapes_generically() {
        // GitHub notifications (`gh api notifications?participating=true`): nested subject.title, repository.full_name, html_url.
        let gh = json!([{
            "id": "99",
            "reason": "review_requested",
            "updated_at": "2026-12-11T08:00:00Z",
            "subject": { "title": "Fix OAuth refresh", "url": "https://api.github.com/repos/ferdousbhai/ghost/pulls/42" },
            "repository": { "full_name": "ferdousbhai/ghost", "html_url": "https://github.com/ferdousbhai/ghost" }
        }])
        .to_string();
        let gh_cmd: Vec<String> = ["gh", "api", "notifications?participating=true"].map(str::to_string).to_vec();
        let gh_items = extract_polled_items("github", &gh_cmd, None, None, &gh);
        assert_eq!(gh_items.len(), 1);
        assert_eq!(gh_items[0].title, "Fix OAuth refresh");
        assert_eq!(gh_items[0].from, "ferdousbhai/ghost");
        assert_eq!(gh_items[0].snippet, "review_requested");
        assert_eq!(gh_items[0].open, Some(OpenTarget::Url("https://github.com/ferdousbhai/ghost".into())));

        // Gmail (`gwscli gmail search_threads`): `threads` envelope, `viewUrl`, `messages[0].sender`.
        let gmail = json!({
            "threads": [{
                "id": "th_1",
                "viewUrl": "https://mail.google.com/mail/u/0/#inbox/th_1",
                "subject": "Quarterly invoice",
                "snippet": "Please confirm amount",
                "messages": [{ "sender": "Alice <alice@example.com>", "date": "2026-12-11T07:30:00Z" }]
            }]
        })
        .to_string();
        let gmail_cmd: Vec<String> = ["gwscli", "gmail", "search_threads"].map(str::to_string).to_vec();
        let gmail_items = extract_polled_items("gmail", &gmail_cmd, None, None, &gmail);
        assert_eq!(gmail_items.len(), 1);
        assert_eq!(gmail_items[0].title, "Quarterly invoice");
        assert_eq!(gmail_items[0].from, "Alice <alice@example.com>");
        assert_eq!(gmail_items[0].open, Some(OpenTarget::Url("https://mail.google.com/mail/u/0/#inbox/th_1".into())));

        // HEY (`hey box view imbox --json`): `{ data: [...] }`, `app_url`, `creator`.
        let hey = json!({
            "data": [{
                "id": 71,
                "subject": "Boat charter",
                "summary": "Can we depart Saturday?",
                "creator": { "name": "Sam", "email_address": "sam@example.com" },
                "app_url": "https://app.hey.com/topics/71",
                "updated_at": "2026-12-11T06:00:00Z"
            }]
        })
        .to_string();
        let hey_cmd: Vec<String> = ["hey", "box", "view", "imbox", "--json"].map(str::to_string).to_vec();
        let hey_items = extract_polled_items("hey", &hey_cmd, None, None, &hey);
        assert_eq!(hey_items.len(), 1);
        assert_eq!(hey_items[0].from, "Sam");
        assert_eq!(hey_items[0].open, Some(OpenTarget::Url("https://app.hey.com/topics/71".into())));

        // Cloudmail (`cloudmail inbox --unread --json`): native app opener `cloudmail open t_1`.
        let cm = json!({
            "ok": true,
            "data": [{ "id": "t_1", "subject": "Domain renewal", "snippet": "Expires soon", "from": { "name": "Registrar" }, "last_at": 1_765_000_000_000_i64 }]
        })
        .to_string();
        let cm_cmd: Vec<String> = ["cloudmail", "inbox", "--unread", "--json"].map(str::to_string).to_vec();
        let cm_items = extract_polled_items("mail", &cm_cmd, None, None, &cm);
        assert_eq!(cm_items.len(), 1);
        assert_eq!(cm_items[0].open, Some(OpenTarget::App { app: "cloudmail".into(), id: "t_1".into() }));

        // iCloud Calendar (`icloud calendar list --range today --quiet`): `icloud open calendar:<id>` + due date.
        let cal = json!([
            { "id": "home/ev1", "title": "Dentist", "calendar": "Personal", "start": "2026-12-11T14:00:00Z" },
            { "id": "home/ev2", "title": "Already finished", "done": true, "start": "2026-12-11T08:00:00Z" }
        ])
        .to_string();
        let cal_cmd: Vec<String> = ["icloud", "calendar", "list", "--range", "today", "--quiet"].map(str::to_string).to_vec();
        let cal_items = extract_polled_items("icloud-cal", &cal_cmd, None, None, &cal);
        assert_eq!(cal_items.len(), 1);
        assert_eq!(cal_items[0].due.as_deref(), Some("2026-12-11"));
        assert_eq!(cal_items[0].open, Some(OpenTarget::App { app: "icloud".into(), id: "calendar:home/ev1".into() }));

        // Real `hey box view imbox --json` nested envelope (`{ ok, data: { name, app_url, postings: [...] }, summary, breadcrumbs }`).
        let hey_real = json!({
            "ok": true,
            "summary": "Imbox — 1 posting",
            "breadcrumbs": [{ "action": "view", "command": "hey box view imbox", "description": "View box" }],
            "data": {
                "id": 1,
                "name": "Imbox",
                "app_url": "https://app.hey.com/boxes/1",
                "postings": [{
                    "id": 987,
                    "name": "Contract revision",
                    "summary": "Attached v2 for signature",
                    "creator": { "name": "Dana", "email_address": "dana@example.com" },
                    "active_at": "2026-12-11T09:00:00Z",
                    "app_url": "https://app.hey.com/topics/987"
                }]
            }
        })
        .to_string();
        let hey_real_items = extract_polled_items("hey", &hey_cmd, None, None, &hey_real);
        assert_eq!(hey_real_items.len(), 1);
        assert_eq!(hey_real_items[0].raw_id.as_deref(), Some("987"));
        assert_eq!(hey_real_items[0].title, "Contract revision");
        assert_eq!(hey_real_items[0].from_address.as_deref(), Some("dana@example.com"));
        assert_eq!(hey_real_items[0].open, Some(OpenTarget::Url("https://app.hey.com/topics/987".into())));

        // Real `gwscli gmail search_threads` (subject + sender live inside `messages[]`, thread id at top level).
        let gmail_real = json!({
            "threads": [{
                "id": "19abc",
                "messageCount": 2,
                "messages": [
                    { "id": "19abc", "subject": "Old", "sender": "A <a@example.com>", "threadId": "19abc" },
                    { "id": "19def", "subject": "Re: Budget", "sender": "Bob <bob@example.com>", "threadId": "19abc" }
                ]
            }],
            "resultCountEstimate": "1"
        })
        .to_string();
        let gmail_real_items = extract_polled_items("gmail", &gmail_cmd, None, Some("https://mail.google.com/mail/u/0/#inbox/{id}"), &gmail_real);
        assert_eq!(gmail_real_items.len(), 1);
        assert_eq!(gmail_real_items[0].raw_id.as_deref(), Some("19abc"));
        assert_eq!(gmail_real_items[0].title, "Re: Budget");
        assert_eq!(gmail_real_items[0].from, "Bob <bob@example.com> · 2 msgs");
        assert_eq!(gmail_real_items[0].at, 0);
        assert_eq!(gmail_real_items[0].from_address.as_deref(), Some("bob@example.com"));
        assert_eq!(gmail_real_items[0].open, Some(OpenTarget::Url("https://mail.google.com/mail/u/0/#inbox/19abc".into())));

        // Multiple flat messages sharing the same `threadId` merge onto the newest message with a count suffix.
        let flat_msgs = json!([
            { "id": "m1", "threadId": "th_flat", "subject": "Draft", "from": "Alice <a@example.com>", "at": 1_765_000_001_000_i64 },
            { "id": "m2", "threadId": "th_flat", "subject": "Re: Draft", "from": "Bob <b@example.com>", "at": 1_765_000_002_000_i64 }
        ])
        .to_string();
        let flat_items = extract_polled_items("gmail", &gmail_cmd, None, None, &flat_msgs);
        assert_eq!(flat_items.len(), 1);
        assert_eq!(flat_items[0].title, "Re: Draft");
        assert_eq!(flat_items[0].from, "Bob <b@example.com> · 2 msgs");
        assert_eq!(flat_items[0].at, 1_765_000_002_000);

        // Unsafe ids with path traversal or query injection are refused for openUrl templates.
        let bad_id = json!({ "threads": [{ "id": "19abc/../../evil", "subject": "Bad", "from": "a@b.com" }] }).to_string();
        let bad_items = extract_polled_items("gmail", &gmail_cmd, None, Some("https://mail.google.com/mail/u/0/#inbox/{id}"), &bad_id);
        assert_eq!(bad_items[0].open, None);

        // Empty Google Calendar response (`defaultReminders` + `accessRole` with no `items`) produces 0 candidates.
        let gcal_empty = json!({
            "summary": "owner@example.com",
            "updated": "2026-12-11T02:00:00.000Z",
            "timeZone": "UTC",
            "accessRole": "owner",
            "defaultReminders": [{ "method": "popup", "minutes": 30 }]
        })
        .to_string();
        let gcal_cmd: Vec<String> = ["gwscli", "calendar", "list_events"].map(str::to_string).to_vec();
        assert!(extract_polled_items("gcal", &gcal_cmd, None, None, &gcal_empty).is_empty());
    }

    #[test]
    fn hot_reloads_sources_replaces_snapshots_and_removes_dropped_sources() {
        let scratch = Scratch::new();
        let for_you = Arc::new(ForYou::open(crate::for_you::path(&scratch.0)));
        let script = scratch.0.join("poll.sh");
        let payload = scratch.0.join("payload.json");
        std::fs::write(
            &payload,
            json!([{ "id": "1", "title": "PR #12 needs review", "from": "octo", "html_url": "https://github.com/a/b/pull/12" }]).to_string(),
        )
        .unwrap();
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", payload.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = scratch.0.join("config.json");
        std::fs::write(&config, json!({}).to_string()).unwrap();
        let stop = Abort::new();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let pollers = Pollers {
            for_you: for_you.clone(),
            inbox: None,
            env: Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
            home: scratch.0.clone(),
            changed: Arc::new(move || {
                hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            logger: crate::log::Logger::silent(),
        };
        watch(pollers, config.clone(), stop.clone());

        let until = |pred: &dyn Fn() -> bool| (0..60).any(|_| pred() || (std::thread::sleep(Duration::from_millis(50)), false).1);

        // Adding a source polls immediately without restarting the daemon.
        std::fs::write(&config, json!({ "sources": { "github": { "command": [script.to_string_lossy()], "every": "5m" } } }).to_string()).unwrap();
        assert!(until(&|| for_you.polled().iter().any(|c| c.title == "PR #12 needs review")));
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);

        // Removing the source clears its snapshot immediately.
        std::fs::write(&config, json!({}).to_string()).unwrap();
        assert!(until(&|| for_you.polled().is_empty()));

        stop.abort();
    }

    #[test]
    fn poll_control_matches_events_wakes_pollers_and_refreshes_on_demand() {
        let make = |cmd: &[&str], on: &[&str]| {
            PollerHandle::new(&SourceConfig {
                command: cmd.iter().map(|s| (*s).to_string()).collect(),
                every: Duration::from_secs(1800),
                on: on.iter().map(|s| (*s).to_string()).collect(),
                app: None,
                open_url: None,
                actions: BTreeMap::new(),
                auto: BTreeMap::new(),
                dry_run: true,
            })
        };
        let cm = make(&["cloudmail", "inbox", "--unread"], &[]);
        assert!(cm.matches_event("cloudmail", "mail", Some("cloudmail"), Some("watch")));
        assert!(!cm.matches_event("cloudmail", "hey", Some("hey"), Some("watch")));

        let ic_mail = make(&["icloud", "mail", "list", "--unread"], &[]);
        let ic_cal = make(&["icloud", "calendar", "list", "--range", "today"], &[]);
        assert!(ic_mail.matches_event("icloud-mail", "icloud-mail", Some("icloud"), Some("mail")));
        assert!(!ic_cal.matches_event("icloud-cal", "icloud-mail", Some("icloud"), Some("mail")));
        assert!(ic_cal.matches_event("icloud-cal", "calendar", Some("icloud"), Some("calendar")));
        assert!(!ic_mail.matches_event("icloud-mail", "reminders", Some("icloud"), Some("reminders")));

        let pinned = make(&["gh", "api", "notifications"], &["custom-hook"]);
        assert!(pinned.matches_event("github", "custom-hook", None, None));
        assert!(!pinned.matches_event("github", "github", Some("gh"), Some("watch")));

        // End-to-end: a 1-hour poller wakes in < 1s on `notify_event` and on `refresh_all`.
        let scratch = Scratch::new();
        let for_you = Arc::new(ForYou::open(crate::for_you::path(&scratch.0)));
        let script = scratch.0.join("poll.sh");
        let payload = scratch.0.join("payload.json");
        let runs = scratch.0.join("runs");
        std::fs::write(&payload, json!([{ "id": "1", "title": "First", "from": "a@b.com" }]).to_string()).unwrap();
        std::fs::write(&script, format!("#!/bin/sh\necho x >> '{}'\ncat '{}'\n", runs.display(), payload.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = scratch.0.join("config.json");
        std::fs::write(
            &config,
            json!({ "sources": { "cloudmail": { "command": [script.to_string_lossy()], "every": "1h", "on": "mail" } } }).to_string(),
        )
        .unwrap();
        let stop = Abort::new();
        let pollers = Pollers {
            for_you: for_you.clone(),
            inbox: None,
            env: Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
            home: scratch.0.clone(),
            changed: Arc::new(|| {}),
            logger: crate::log::Logger::silent(),
        };
        let control = watch(pollers, config, stop.clone());
        let until = |pred: &dyn Fn() -> bool| (0..60).any(|_| pred() || (std::thread::sleep(Duration::from_millis(50)), false).1);
        assert!(until(&|| for_you.polled().iter().any(|c| c.title == "First")));

        // Update payload, fire a burst of 4 matching events -> coalesces into ONE immediate re-poll.
        std::fs::write(&payload, json!([{ "id": "2", "title": "After watch event", "from": "a@b.com" }]).to_string()).unwrap();
        for _ in 0..4 {
            assert_eq!(control.notify_event("mail", Some("cloudmail"), Some("watch")), 1);
        }
        assert!(until(&|| for_you.polled().iter().any(|c| c.title == "After watch event")));
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 2);

        // Explicit `refresh_all` fetches the latest snapshot synchronously before returning.
        std::fs::write(&payload, json!([{ "id": "3", "title": "After manual refresh", "from": "a@b.com" }]).to_string()).unwrap();
        control.refresh_all(&Abort::new(), Duration::from_secs(5));
        assert!(for_you.polled().iter().any(|c| c.title == "After manual refresh"));
        stop.abort();
    }

    #[test]
    fn watches_reminders_directory_for_live_markdown_edits() {
        let scratch = Scratch::new();
        let docs = scratch.0.join("Documents");
        let reminders = docs.join("Reminders");
        std::fs::create_dir_all(&reminders).unwrap();
        let stop = Abort::new();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cb = hits.clone();
        watch_reminders_dir(
            docs,
            Arc::new(move || {
                hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            stop.clone(),
        );
        std::thread::sleep(Duration::from_millis(120));
        std::fs::write(reminders.join("Work.md"), "- [ ] Ship event sync 📅 2026-12-12\n").unwrap();
        let fired = (0..40).any(|_| {
            if hits.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                true
            } else {
                std::thread::sleep(Duration::from_millis(50));
                false
            }
        });
        stop.abort();
        assert!(fired, "inotify reminder watcher did not fire after writing Work.md");
    }

    #[test]
    fn skips_replied_gmail_threads_and_cancelled_or_ended_calendar_events() {
        let gmail_cmd: Vec<String> = ["gwscli", "gmail", "search_threads"].map(str::to_string).to_vec();
        let gmail = json!({
            "threads": [
                {
                    "id": "th_replied",
                    "messages": [
                        { "id": "m1", "subject": "Invoice?", "sender": "bob@example.com", "labelIds": ["UNREAD", "INBOX"] },
                        { "id": "m2", "subject": "Re: Invoice?", "sender": "me@example.com", "labelIds": ["SENT", "INBOX"] }
                    ]
                },
                {
                    "id": "th_self_unread",
                    "messages": [
                        { "id": "m3", "subject": "Note to self", "sender": "me@example.com", "labelIds": ["UNREAD", "SENT", "INBOX"] }
                    ]
                },
                {
                    "id": "th_followup",
                    "messages": [
                        { "id": "m4", "subject": "Re: Invoice?", "sender": "me@example.com", "labelIds": ["SENT"] },
                        { "id": "m5", "subject": "Re: Invoice?", "sender": "bob@example.com", "labelIds": ["UNREAD", "INBOX"] }
                    ]
                }
            ]
        })
        .to_string();
        let items = extract_polled_items("gmail", &gmail_cmd, None, None, &gmail);
        let ids: Vec<&str> = items.iter().filter_map(|c| c.raw_id.as_deref()).collect();
        assert_eq!(ids, ["th_self_unread", "th_followup"]);

        let gcal_cmd: Vec<String> = ["gwscli", "calendar", "list_events"].map(str::to_string).to_vec();
        let future_end = crate::clock::iso(crate::clock::now_ms() + 3_600_000);
        let past_end = crate::clock::iso(crate::clock::now_ms() - 3_600_000);
        let gcal = json!({
            "events": [
                { "id": "e_cancelled", "status": "cancelled", "summary": "Cancelled call", "start": { "dateTime": future_end }, "end": { "dateTime": future_end } },
                { "id": "e_ended", "status": "confirmed", "summary": "Past standup", "start": { "dateTime": past_end }, "end": { "dateTime": past_end } },
                { "id": "e_past_allday", "status": "confirmed", "summary": "Last year", "start": { "date": "2020-01-01" }, "end": { "date": "2020-01-02" } },
                { "id": "e_upcoming", "status": "confirmed", "summary": "Dentist", "start": { "dateTime": future_end }, "end": { "dateTime": future_end } }
            ]
        })
        .to_string();
        let cal_items = extract_polled_items("gcal", &gcal_cmd, None, None, &gcal);
        let cal_ids: Vec<&str> = cal_items.iter().filter_map(|c| c.raw_id.as_deref()).collect();
        assert_eq!(cal_ids, ["e_upcoming"]);
    }

    #[test]
    fn parses_over_512kib_and_over_50_items_deep_envelopes_and_preserves_snapshot_on_truncated_json() {
        let gmail_cmd: Vec<String> = ["gwscli", "gmail", "search_threads"].map(str::to_string).to_vec();
        // 1) > 600 KiB JSON array with 70 items (past old 512 KiB and 50-item caps) parses whole.
        let pad = "p".repeat(9_000);
        let big_list: Vec<Value> = (0..70)
            .map(|i| json!({ "id": format!("m{i}"), "subject": format!("Thread {i}"), "from": "alice@example.com", "body_blob": pad }))
            .collect();
        let big_json = serde_json::to_string(&big_list).unwrap();
        assert!(big_json.len() > 600 * 1024);
        let parsed = extract_polled_items_checked("gmail", &gmail_cmd, None, None, &big_json).unwrap();
        assert_eq!(parsed.len(), 70);

        // 2) JSONL stream with 120 skipped records followed by 5 actionable records keeps all 5 (past old take(100)).
        let mut jsonl = String::new();
        for i in 0..120 {
            jsonl.push_str(&json!({ "id": format!("skip{i}"), "title": "Mine", "from_me": true }).to_string());
            jsonl.push('\n');
        }
        for i in 0..5 {
            jsonl.push_str(&json!({ "id": format!("keep{i}"), "title": format!("Action {i}"), "from": "bob@example.com" }).to_string());
            jsonl.push('\n');
        }
        let stream_items = extract_polled_items_checked("mail", &gmail_cmd, None, None, &jsonl).unwrap();
        assert_eq!(stream_items.len(), 5);

        // 3) Deeply nested envelope (depth 10 > old MAX_DEPTH = 6) extracts items cleanly.
        let mut deep = json!({ "id": "d1", "title": "Deep item", "from": "nested@example.com" });
        for level in 0..10 {
            deep = json!({ format!("wrap{level}"): deep });
        }
        let deep_items = extract_polled_items_checked("deep", &gmail_cmd, None, None, &deep.to_string()).unwrap();
        assert_eq!(deep_items.len(), 1);
        assert_eq!(deep_items[0].title, "Deep item");

        // 4) Truncated JSON returns Err and run_poller preserves the previous snapshot rather than wiping it.
        let truncated = &big_json[..big_json.len() / 2];
        assert!(extract_polled_items_checked("gmail", &gmail_cmd, None, None, truncated).is_err());

        let scratch = Scratch::new();
        let for_you = Arc::new(ForYou::open(crate::for_you::path(&scratch.0)));
        let script = scratch.0.join("poll.sh");
        let payload = scratch.0.join("payload.json");
        std::fs::write(&payload, json!([{ "id": "ok1", "title": "Keep me", "from": "a@b.com" }]).to_string()).unwrap();
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", payload.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = scratch.0.join("config.json");
        std::fs::write(&config, json!({ "sources": { "gmail": { "command": [script.to_string_lossy()], "every": "1h" } } }).to_string()).unwrap();
        let stop = Abort::new();
        let pollers = Pollers {
            for_you: for_you.clone(),
            inbox: None,
            env: Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
            home: scratch.0.clone(),
            changed: Arc::new(|| {}),
            logger: crate::log::Logger::silent(),
        };
        let control = watch(pollers, config, stop.clone());
        let until = |pred: &dyn Fn() -> bool| (0..60).any(|_| pred() || (std::thread::sleep(Duration::from_millis(50)), false).1);
        assert!(until(&|| for_you.polled().iter().any(|c| c.title == "Keep me")));

        // Corrupt/truncate payload -> refresh keeps the previous snapshot intact!
        std::fs::write(&payload, r#"[{"id":"broken","title":"half"#).unwrap();
        assert!(control.refresh_source("gmail", &Abort::new(), Duration::from_secs(5)));
        assert_eq!(for_you.polled().len(), 1);
        assert_eq!(for_you.polled()[0].title, "Keep me");
        stop.abort();
        control.join();
    }

    #[test]
    fn filters_resolved_github_ci_failures_and_preserves_open_pr_failures() {
        let mk_ci = |id: &str, repo: &str, title: &str, at: i64| Candidate {
            id: format!("source:github:{id}"),
            kind: "source".into(),
            source: "github".into(),
            title: title.into(),
            from: repo.into(),
            from_address: None,
            raw_id: Some(id.into()),
            snippet: "ci_activity".into(),
            due: None,
            at,
            fingerprint: id.into(),
            open: None,
        };
        let notif_at = crate::clock::parse_rfc3339("2026-12-23T01:52:11Z").unwrap();
        let items = vec![
            // 1. Subsequent green CI run on `main` -> resolved + PATCHed read!
            mk_ci("1001", "owner/app", "CI workflow run failed for main branch", notif_at),
            // 2. Merged/closed fork PR -> resolved + PATCHed read!
            mk_ci("1002", "owner/icloud", "Check workflow run failed for feat/cn branch", notif_at),
            // 3. Still-open fork PR -> MUST BE KEPT (never falsely treated as deleted upstream branch or PATCHed)!
            mk_ci("1003", "upstream/pkgs", "Check Shadowed Packages workflow run failed for my-pkg branch", notif_at),
            // 4. Deleted non-PR push branch (404) -> resolved + PATCHed read!
            mk_ci("1004", "owner/tool", "CI workflow run failed for old/topic branch", notif_at),
            // 5. Non-numeric thread id -> resolved locally, but refuses unsafe PATCH path!
            mk_ci("../bad", "owner/app", "CI workflow run failed for main branch", notif_at),
            // 6. Non-CI notification -> untouched without API calls!
            Candidate {
                id: "source:github:1005".into(),
                kind: "source".into(),
                source: "github".into(),
                title: "Fix auth".into(),
                from: "owner/app".into(),
                from_address: None,
                raw_id: Some("1005".into()),
                snippet: "mention".into(),
                due: None,
                at: notif_at,
                fingerprint: "m".into(),
                open: None,
            },
        ];

        let mut patched = Vec::new();
        let mut cache = HashSet::new();
        let filtered = filter_resolved_gh_ci_failures_with(items.clone(), &mut cache, |method, ep| {
            if method == Some("PATCH") {
                patched.push(ep.to_string());
                return Some((Some(0), String::new()));
            }
            match ep {
                "repos/owner/app/actions/runs?branch=main&per_page=10" => Some((
                    Some(0),
                    json!({ "workflow_runs": [{ "name": "CI", "status": "completed", "conclusion": "success", "updated_at": "2026-12-23T01:55:17Z", "event": "push" }] }).to_string(),
                )),
                "repos/owner/icloud/actions/runs?branch=feat%2Fcn&per_page=10" => Some((
                    Some(0),
                    json!({ "workflow_runs": [{ "name": "Check", "status": "completed", "conclusion": "failure", "updated_at": "2026-12-23T01:52:00Z", "event": "pull_request", "head_repository": { "owner": { "login": "contrib" } } }] }).to_string(),
                )),
                "repos/owner/icloud/pulls?state=all&head=contrib:feat%2Fcn&per_page=5" => {
                    Some((Some(0), json!([{ "number": 36, "state": "closed" }]).to_string()))
                }
                "repos/upstream/pkgs/actions/runs?branch=my-pkg&per_page=10" => Some((
                    Some(0),
                    json!({ "workflow_runs": [{ "name": "Check Shadowed Packages", "status": "completed", "conclusion": "failure", "updated_at": "2026-12-23T01:52:00Z", "event": "pull_request", "head_repository": { "owner": { "login": "me" } } }] }).to_string(),
                )),
                "repos/upstream/pkgs/pulls?state=all&head=me:my-pkg&per_page=5" => {
                    Some((Some(0), json!([{ "number": 1179, "state": "open" }]).to_string()))
                }
                "repos/owner/tool/actions/runs?branch=old%2Ftopic&per_page=10" => Some((
                    Some(0),
                    json!({ "workflow_runs": [{ "name": "CI", "status": "completed", "conclusion": "failure", "updated_at": "2026-12-23T01:51:00Z", "event": "push" }] }).to_string(),
                )),
                "repos/owner/tool/branches/old%2Ftopic" => Some((Some(1), "gh: Branch not found (HTTP 404)".to_string())),
                other => panic!("unexpected gh api call: {other}"),
            }
        });
        let kept_ids: Vec<&str> = filtered.iter().filter_map(|c| c.raw_id.as_deref()).collect();
        assert_eq!(kept_ids, vec!["1003", "1005"]);
        assert_eq!(patched, vec!["notifications/threads/1001", "notifications/threads/1002", "notifications/threads/1004"]);
        assert_eq!(cache.len(), 4);

        // Second poll hits `resolved_cache` for all resolved notifications (only checks `1003`, zero PATCH calls).
        let mut calls2 = Vec::new();
        let filtered2 = filter_resolved_gh_ci_failures_with(items, &mut cache, |method, ep| {
            assert!(method.is_none(), "cached notifications must not re-PATCH: {method:?} {ep}");
            calls2.push(ep.to_string());
            match ep {
                "repos/upstream/pkgs/actions/runs?branch=my-pkg&per_page=10" => Some((
                    Some(0),
                    json!({ "workflow_runs": [{ "name": "Check Shadowed Packages", "status": "completed", "conclusion": "failure", "updated_at": "2026-12-23T01:52:00Z", "event": "pull_request", "head_repository": { "owner": { "login": "me" } } }] }).to_string(),
                )),
                "repos/upstream/pkgs/pulls?state=all&head=me:my-pkg&per_page=5" => {
                    Some((Some(0), json!([{ "number": 1179, "state": "open" }]).to_string()))
                }
                other => panic!("cached resolved notification should not re-query: {other}"),
            }
        });
        let kept_ids2: Vec<&str> = filtered2.iter().filter_map(|c| c.raw_id.as_deref()).collect();
        assert_eq!(kept_ids2, vec!["1003", "1005"]);
        assert_eq!(calls2.len(), 2);

        // Truncation detection respects `--pageSize` and `--limit`.
        let cmd: Vec<String> = ["gwscli", "gmail", "search_threads", "--pageSize", "20"].map(str::to_string).to_vec();
        assert!(!snapshot_is_truncated(&cmd, 5));
        assert!(snapshot_is_truncated(&cmd, 20));
    }

    #[test]
    fn watches_messages_runtime_directory_for_live_state_updates() {
        let scratch = Scratch::new();
        let runtime = scratch.0.join("runtime");
        let messages = runtime.join("messages");
        std::fs::create_dir_all(&messages).unwrap();
        let stop = Abort::new();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cb = hits.clone();
        watch_messages_dir(
            runtime,
            Arc::new(move || {
                hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            stop.clone(),
        );
        std::thread::sleep(Duration::from_millis(120));
        std::fs::write(messages.join("whatsapp.json"), r#"{"at":1,"accounts":[]}"#).unwrap();
        let fired = (0..40).any(|_| {
            if hits.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                true
            } else {
                std::thread::sleep(Duration::from_millis(50));
                false
            }
        });
        stop.abort();
        assert!(fired, "inotify messages watcher did not fire after writing whatsapp.json");
    }
}
