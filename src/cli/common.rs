//! What several verbs share: reading stdin and files named on the command line.
use super::{CliError, Stdin};
use serde_json::Value;
use std::io::Read;

/// All of stdin as text; with `cap`, more bytes than that is an error.
pub(crate) fn stdin_text(stdin: &mut Stdin, cap: Option<u64>) -> Result<String, String> {
    let mut bytes = Vec::new();
    // One byte past the cap tells an input at the cap from one over it.
    (&mut stdin.reader).take(cap.map_or(u64::MAX, |cap| cap + 1)).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    match cap {
        Some(cap) if bytes.len() as u64 > cap => Err(format!("stdin exceeds {cap} bytes.")),
        _ => Ok(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

/// One trimmed line typed at an interactive terminal prompt (empty on EOF or blank line).
pub(crate) fn typed_line(reader: &mut dyn Read) -> String {
    let (mut line, mut byte) = (Vec::new(), [0u8; 1]);
    while reader.read(&mut byte).is_ok_and(|read| read == 1) && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    String::from_utf8_lossy(&line).trim().to_string()
}

/// Maximum bytes read from a single CLI argument file (16 MiB).
const MAX_ARG_FILE_BYTES: u64 = 16 * 1_048_576;

/// A file named on the command line, read before `for-youd` is asked: one that
/// cannot be read or exceeds the size cap is a usage error.
pub(crate) fn read_argument_file(path: &str) -> Result<String, CliError> {
    let file = std::fs::File::open(path).map_err(|error| CliError::usage(format!("Cannot read {path}: {error}")))?;
    let mut bytes = Vec::new();
    file.take(MAX_ARG_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|error| CliError::usage(format!("Cannot read {path}: {error}")))?;
    if bytes.len() as u64 > MAX_ARG_FILE_BYTES {
        return Err(CliError::usage(format!("{path} exceeds {MAX_ARG_FILE_BYTES} bytes.")));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn read_argument_json(path: &str) -> Result<Value, CliError> {
    serde_json::from_str(&read_argument_file(path)?).map_err(|_| CliError::usage(format!("{path} is not valid JSON")))
}
