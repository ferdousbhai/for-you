//! Reads and atomic writes for the files ghostd keeps in a ghost home and its
//! own state: small control files are capped at 1 MiB and decoded strictly on
//! read, high-volume daemon state stores (`for-you.json`, `inbox.json`) use
//! compact JSON without the 1 MiB control-file ceiling, and all writes go
//! private (0600) through a temporary file and one rename.
use serde_json::Value;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

const MAX_PRIVATE_FILE_BYTES: u64 = 1_048_576;

/// Make `dir` and its parents with owner-only permissions (0700).
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// The control file's text, or None when it does not exist; past 1 MiB or invalid UTF-8 is an error naming the file.
pub fn read_text(path: &Path) -> Result<Option<String>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_PRIVATE_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(format!("{} exceeds the 1 MiB limit.", path.display()));
    }
    String::from_utf8(bytes).map(Some).map_err(|_| format!("{} is not valid UTF-8.", path.display()))
}

/// Read a daemon-owned state file (`for-you.json`, `inbox.json`) without the 1 MiB control-file cap,
/// returning `Ok(None)` when absent.
pub fn read_state_text(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// `value` as the files hold it: two-space indented JSON and a final newline.
fn pretty(value: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(value).expect("a JSON value serializes"))
}

/// Replace `path` with `value` as pretty JSON, private (0600), through a
/// per-writer temporary file and one rename, so a reader never sees a torn
/// file and two concurrent writers never share a temporary name.
pub fn write_json_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let rendered = pretty(value);
    if rendered.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(io::Error::other(format!("{} would exceed the 1 MiB private-file limit.", path.display())));
    }
    write_text_atomic(path, &rendered)
}

/// Replace `path` with `value` as compact JSON (one line + newline), private (0600),
/// through a per-writer temporary file and one rename. Used for daemon-owned state stores
/// like `for-you.json` and `inbox.json`, which are not constrained by the 1 MiB control-file cap.
pub fn write_json_compact_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let mut rendered = serde_json::to_string(value).expect("a JSON value serializes");
    rendered.push('\n');
    write_text_atomic(path, &rendered)
}

/// Replace `path` with `text`, private (0600), through a temporary file and one rename.
pub fn write_text_atomic(path: &Path, text: &str) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.{}.tmp", std::process::id(), crate::random::uuid()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn state_stores_round_trip_above_one_mib_while_control_files_stay_capped() {
        let dir = std::env::temp_dir().join(format!("ghost-private-file-{}", crate::random::uuid()));
        ensure_private_dir(&dir).unwrap();
        let big = json!({ "payload": "x".repeat(1_250_000) });

        let control = dir.join("config.json");
        assert!(write_json_atomic(&control, &big).is_err());

        let state = dir.join("for-you.json");
        write_json_compact_atomic(&state, &big).unwrap();
        assert!(read_text(&state).is_err(), "control-file reader still enforces 1 MiB cap");
        let loaded = read_state_text(&state).unwrap().expect("state text");
        let parsed: Value = serde_json::from_str(&loaded).unwrap();
        assert_eq!(parsed["payload"].as_str().unwrap().len(), 1_250_000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
