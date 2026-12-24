//! The daemon's logging surface: small, injectable, and never a place where a
//! message body or a credential can land. Callers log categorical facts —
//! ghost names, event counts, error classes — not message text.
use serde_json::{Map, Value};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Info => "info ",
            Self::Warn => "warn ",
            Self::Error => "error",
        }
    }
    fn journal_priority(self) -> u8 {
        match self {
            Self::Info => 6,
            Self::Warn => 4,
            Self::Error => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub level: Level,
    pub message: String,
    pub fields: Map<String, Value>,
}

type Sink = Arc<dyn Fn(&Record) + Send + Sync>;

#[derive(Clone)]
pub struct Logger {
    min: Level,
    sink: Option<Sink>,
    bound: Map<String, Value>,
}

fn stderr_dev_ino() -> Option<(u64, u64)> {
    // SAFETY: `fstat` writes into a stack-allocated `libc::stat` for fd 2 (stderr).
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(libc::STDERR_FILENO, &raw mut st) == 0).then_some((st.st_dev as u64, st.st_ino as u64))
    }
}

/// True when stderr is the journal stream systemd handed this process, not one a child inherited.
pub fn stderr_is_journal(journal_stream: Option<&str>) -> bool {
    let Some((dev, ino)) = journal_stream.and_then(|value| value.split_once(':')) else { return false };
    let (Ok(dev), Ok(ino)) = (dev.parse::<u64>(), ino.parse::<u64>()) else { return false };
    stderr_dev_ino().is_some_and(|(actual_dev, actual_ino)| actual_dev == dev && actual_ino == ino)
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token" | "authorization" | "api_key" | "apikey" | "vapid" | "vapidkey" | "secret" | "password" | "auth" | "x-goog-api-key"
    ) || lower.ends_with("_token")
        || lower.ends_with("_key")
        || lower.ends_with("_secret")
}

/// Redact inline bearer tokens and common API key prefixes in strings before emitting logs.
pub(crate) fn redact_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let mut cut = None;
        for marker in ["Bearer ", "bearer ", "x-goog-api-key:", "AIza", "sk-"] {
            if let Some(pos) = rest.find(marker)
                && cut.is_none_or(|(best, _)| pos < best)
            {
                cut = Some((pos, marker));
            }
        }
        let Some((pos, marker)) = cut else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos + marker.len()..];
        let trimmed = after.trim_start();
        let token_len = trimmed.bytes().take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}' | b')')).count();
        if matches!(marker, "Bearer " | "bearer " | "x-goog-api-key:") {
            out.push_str(marker);
            out.push_str("[REDACTED]");
            let ws_len = after.len() - trimmed.len();
            rest = &after[ws_len + token_len..];
        } else if token_len >= 12 {
            out.push_str("[REDACTED]");
            rest = &after[token_len..];
        } else {
            out.push_str(marker);
            rest = after;
        }
    }
    out
}

fn redact_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_str(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| if is_secret_key(&k) { (k, Value::String("[REDACTED]".to_string())) } else { (k, redact_value(v)) })
                .collect(),
        ),
        other => other,
    }
}

fn format(record: &Record) -> String {
    let message = record.message.replace(['\r', '\n'], " ");
    let suffix = if record.fields.is_empty() { String::new() } else { format!(" {}", Value::Object(record.fields.clone())) };
    format!("for-youd: {message}{suffix}")
}

/// A record as stderr gets it: for the journal, its priority and no time.
fn stderr_line(record: &Record, journal: bool) -> String {
    let message = format(record);
    if journal {
        format!("<{}>{message}", record.level.journal_priority())
    } else {
        format!("{} {} {message}", crate::clock::now_iso(), record.level.name())
    }
}

impl Logger {
    #[cfg(test)]
    pub fn silent() -> Self {
        Self { min: Level::Error, sink: None, bound: Map::new() }
    }

    pub fn new(min: Level, sink: impl Fn(&Record) + Send + Sync + 'static) -> Self {
        Self { min, sink: Some(Arc::new(sink)), bound: Map::new() }
    }

    /// One line per record on stderr. Under systemd a `<N>` prefix sets the
    /// journal priority, and journald adds the time and the unit's identifier.
    pub fn stderr(min: Level, journal: bool) -> Self {
        Self::new(min, move |record| eprintln!("{}", stderr_line(record, journal)))
    }

    /// A logger that keeps its records.
    #[cfg(test)]
    pub fn recording() -> (Self, Arc<std::sync::Mutex<Vec<Record>>>) {
        let records = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = records.clone();
        (Self::new(Level::Info, move |record| kept.lock().unwrap().push(record.clone())), records)
    }

    pub fn child(&self, fields: Value) -> Self {
        let mut bound = self.bound.clone();
        if let Value::Object(extra) = fields {
            bound.extend(extra);
        }
        Self { min: self.min, sink: self.sink.clone(), bound }
    }

    fn emit(&self, level: Level, message: &str, fields: Value) {
        let Some(sink) = &self.sink else { return };
        if level < self.min {
            return;
        }
        let mut merged = self.bound.clone();
        if let Value::Object(extra) = fields {
            merged.extend(extra);
        }
        let redacted = match redact_value(Value::Object(merged)) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        sink(&Record { level, message: redact_str(message), fields: redacted });
    }

    /// `fields` is a JSON object, or `Value::Null` for none.
    pub fn info(&self, message: &str, fields: Value) {
        self.emit(Level::Info, message, fields);
    }
    pub fn warn(&self, message: &str, fields: Value) {
        self.emit(Level::Warn, message, fields);
    }
    pub fn error(&self, message: &str, fields: Value) {
        self.emit(Level::Error, message, fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drops_what_is_below_its_level_and_formats_a_record_as_one_line() {
        let (logger, records) = Logger::recording();
        logger.child(json!({ "ghost": "casper" })).info("hello", json!({ "n": 1 }));
        assert_eq!(format(&records.lock().unwrap()[0]), r#"for-youd: hello {"ghost":"casper","n":1}"#);
        let kept = Arc::new(std::sync::Mutex::new(0));
        let count = kept.clone();
        let quiet = Logger::new(Level::Warn, move |_| *count.lock().unwrap() += 1);
        quiet.info("dropped", Value::Null);
        quiet.error("kept", Value::Null);
        assert_eq!(*kept.lock().unwrap(), 1);
    }

    #[test]
    fn merges_bound_fields_below_call_site_fields() {
        let (root, records) = Logger::recording();
        let logger = root.child(json!({ "ghost": "casper", "turn": "first", "inherited": true }));
        logger.info("opened", json!({ "turn": "second", "local": true }));
        // A child of a child keeps what its parent bound; the parent is unchanged by it.
        logger.child(json!({ "part": "hooks", "ghost": "wraith" })).error("failed", Value::Null);
        root.warn("bare", Value::Null);
        let records = records.lock().unwrap();
        let fields = |index: usize| Value::Object(records[index].fields.clone());
        assert_eq!((records[0].level, records[0].message.as_str()), (Level::Info, "opened"));
        assert_eq!(fields(0), json!({ "ghost": "casper", "turn": "second", "inherited": true, "local": true }));
        assert_eq!(fields(1), json!({ "ghost": "wraith", "turn": "first", "inherited": true, "part": "hooks" }));
        assert_eq!((records[2].level, fields(2)), (Level::Warn, json!({})));
    }

    #[test]
    fn prefixes_the_journal_priority_under_systemd_and_writes_a_timestamped_line_anywhere_else() {
        let stalled =
            Record { level: Level::Warn, message: "stalled".to_string(), fields: json!({ "ghost": "casper" }).as_object().unwrap().clone() };
        // journald adds the time itself.
        assert_eq!(stderr_line(&stalled, true), r#"<4>for-youd: stalled {"ghost":"casper"}"#);
        let priority = |level: Level| stderr_line(&Record { level, message: "m".to_string(), fields: Map::new() }, true);
        assert_eq!((priority(Level::Info).as_str(), priority(Level::Error).as_str()), ("<6>for-youd: m", "<3>for-youd: m"));
        let plain = stderr_line(&stalled, false);
        let (time, rest) = plain.split_once(' ').unwrap();
        assert_eq!(rest, r#"warn  for-youd: stalled {"ghost":"casper"}"#);
        // 2026-11-25T08:15:30.123Z
        let shape: String = time.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
        assert_eq!(shape, "0000-00-00T00:00:00.000Z");
        let failed = stderr_line(&Record { level: Level::Error, message: "m".to_string(), fields: Map::new() }, false);
        assert!(failed.ends_with("Z error for-youd: m"), "{failed}");
    }

    #[test]
    fn treats_an_inherited_journal_stream_that_is_not_this_stderr_as_no_journal() {
        assert!(!stderr_is_journal(None) && !stderr_is_journal(Some("1:1")) && !stderr_is_journal(Some("nonsense")));
        assert!(!stderr_is_journal(Some("1:1:1")) && !stderr_is_journal(Some(":")) && !stderr_is_journal(Some("")));
        // The stream systemd names is this stderr only when both numbers are its own.
        let (dev, ino) = stderr_dev_ino().unwrap();
        assert!(stderr_is_journal(Some(&format!("{dev}:{ino}"))));
        assert!(!stderr_is_journal(Some(&format!("{dev}:{}", ino + 1))));
    }

    #[test]
    fn redacts_secret_fields_inline_tokens_and_strips_newlines() {
        let (logger, records) = Logger::recording();
        logger.error(
            "failed\nBearer super-secret-token and AIzaSyD1234567890abcdef",
            json!({
                "api_key": "raw-key",
                "authorization": "Bearer xyz",
                "nested": { "vapid": "priv", "detail": "sk-live123456789012345" }
            }),
        );
        let rec = &records.lock().unwrap()[0];
        let line = format(rec);
        assert!(!line.contains('\n') && !line.contains('\r'), "{line}");
        assert!(!line.contains("super-secret-token"), "{line}");
        assert!(!line.contains("AIzaSyD1234567890abcdef"), "{line}");
        assert!(!line.contains("raw-key"), "{line}");
        assert!(!line.contains("Bearer xyz"), "{line}");
        assert!(!line.contains("priv"), "{line}");
        assert!(!line.contains("sk-live123456789012345"), "{line}");
        assert_eq!(rec.fields["api_key"], "[REDACTED]");
        assert_eq!(rec.fields["nested"]["vapid"], "[REDACTED]");
    }
}
