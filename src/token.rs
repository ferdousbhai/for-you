//! Bearer token for `for-youd`'s loopback HTTP API (`$XDG_STATE_HOME/for-you/api-token`, mode 0600).
use crate::env::{Env, var};
use crate::xdg::{Base, base_dir};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) fn token_matches(expected: &str, presented: &str) -> bool {
    let (a, b) = (expected.as_bytes(), presented.as_bytes());
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

const TOKEN_FILE_BYTES: u64 = 65;

/// `$FOR_YOU_API_TOKEN_FILE`, else `$XDG_STATE_HOME/for-you/api-token`, else under `~/.local/state`.
pub fn api_token_path(env: &Env, home: &Path) -> PathBuf {
    match var(env, "FOR_YOU_API_TOKEN_FILE") {
        Some(explicit) => PathBuf::from(explicit),
        None => base_dir(env, Base::State, home).join("for-you").join("api-token"),
    }
}

pub fn read_api_token(path: &Path) -> Result<Option<String>, String> {
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot open token file {}: {error}", path.display())),
    };
    let info = file.metadata().map_err(|error| error.to_string())?;
    if !info.is_file() {
        return Err(format!("Token file {} is not a regular file.", path.display()));
    }
    if info.permissions().mode() & 0o077 != 0 {
        return Err(format!("Token file {} must be readable only by its owner (mode 0600).", path.display()));
    }
    let mut text = String::new();
    let read = (&mut file).take(TOKEN_FILE_BYTES + 1).read_to_string(&mut text).is_ok();
    let token = text.strip_suffix('\n').filter(|token| token.len() == 64 && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    match token {
        Some(token) if read => Ok(Some(token.to_string())),
        _ => Err(format!("Token file {} is malformed; delete it and restart for-youd.", path.display())),
    }
}

pub(crate) fn ensure_api_token(path: &Path) -> Result<(String, bool), String> {
    if let Some(existing) = read_api_token(path)? {
        return Ok((existing, false));
    }
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|error| error.to_string())?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.{}.tmp", std::process::id(), crate::random::hex(&crate::random::bytes::<4>())));
    let token = crate::random::hex(&crate::random::bytes::<32>());
    let write_res = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).and_then(|mut file| {
        file.write_all(format!("{token}\n").as_bytes())?;
        file.sync_all()
    });
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    let linked = std::fs::hard_link(&temporary, path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Ok(()) => Ok((token, true)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            read_api_token(path)?.map(|token| (token, false)).ok_or_else(|| format!("Token file {} vanished.", path.display()))
        }
        Err(error) => Err(error.to_string()),
    }
}

pub fn api_token_command(args: &[String], path: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if let Some(unknown) = args.iter().find(|arg| *arg != "--quiet" && *arg != "-q") {
        let _ = writeln!(err, "api-token: unknown option {unknown}");
        return 2;
    }
    match ensure_api_token(path) {
        Ok((token, _)) => {
            let _ = if args.is_empty() {
                write!(out, "{token}\n\nStored at {} (mode 0600). Delete it and restart for-youd to rotate.\n", path.display())
            } else {
                writeln!(out, "{token}")
            };
            0
        }
        Err(message) => {
            let _ = writeln!(err, "api-token: {message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_token_enforces_mode_0600_refuses_symlinks_and_matches_exactly() {
        let dir = std::env::temp_dir().join(format!("for-you-token-{}", crate::random::uuid()));
        let token_path = dir.join("state/api-token");
        let (tok, created) = ensure_api_token(&token_path).unwrap();
        assert!(created);
        assert_eq!(tok.len(), 64);
        assert_eq!(std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(ensure_api_token(&token_path).unwrap(), (tok.clone(), false));

        assert!(token_matches(&tok, &tok));
        assert!(!token_matches(&tok, ""));
        assert!(!token_matches("", ""));
        let other_last = if tok.ends_with('0') { '1' } else { '0' };
        assert!(!token_matches(&tok, &format!("{}{other_last}", &tok[..63])));

        // Mode 0644 must be rejected.
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_api_token(&token_path).is_err());
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_api_token(&token_path).unwrap(), Some(tok));

        // Symlinked token file must be refused via O_NOFOLLOW.
        let link = dir.join("state/link-token");
        std::os::unix::fs::symlink(&token_path, &link).unwrap();
        assert!(read_api_token(&link).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
