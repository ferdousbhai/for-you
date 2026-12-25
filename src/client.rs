//! Loopback HTTP client for `for-youd`.
use crate::abort::Abort;
use crate::config::{Overrides, load_config};
use crate::env::Env;
use crate::http::{Address, send_pooled_text};
use crate::token::{api_token_path, read_api_token};
use serde_json::Value;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Unreachable(String),
    Unauthorized { token_path: PathBuf },
    Status { status: u16, code: Option<String>, message: String },
    Configuration(String),
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(why) => f.write_str(why),
            Self::Unauthorized { token_path } => {
                write!(f, "for-youd rejected the API token ({}). Try: for-youd api-token", token_path.display())
            }
            Self::Status { message, .. } | Self::Configuration(message) | Self::Protocol(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ClientError {}

#[derive(Clone)]
pub struct Client {
    env: Env,
    home: PathBuf,
    address: SocketAddr,
    token_path: PathBuf,
    token: Option<String>,
}

impl Client {
    pub fn discover(env: &Env, home: &Path) -> Result<Self, ClientError> {
        let config = load_config(&Overrides::default(), env, home)
            .map_err(|error| ClientError::Configuration(format!("invalid for-you configuration: {error}")))?;
        let token_path = api_token_path(env, home);
        let token = read_api_token(&token_path).map_err(ClientError::Configuration)?;
        Ok(Self { env: env.clone(), home: home.to_path_buf(), address: SocketAddr::from((Ipv4Addr::LOCALHOST, config.port)), token_path, token })
    }

    pub fn local(env: &Env, home: &Path) -> Result<Self, ClientError> {
        Self::discover(env, home)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn token_path(&self) -> Option<&Path> {
        Some(&self.token_path)
    }

    pub fn machine(&self) -> Option<&str> {
        None
    }

    fn unreachable(&self, error: &io::Error) -> ClientError {
        #[cfg(target_os = "macos")]
        const START_CMD: &str = "launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist";
        #[cfg(not(target_os = "macos"))]
        const START_CMD: &str = "systemctl --user enable --now for-youd.service";

        let msg = match error.kind() {
            io::ErrorKind::ConnectionRefused => {
                format!("for-youd is not running on {}. Try: {START_CMD}", self.address)
            }
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                format!("for-youd timed out on {}. Try: for-you status (or start it: {START_CMD})", self.address)
            }
            _ => {
                format!("cannot reach for-youd on {} ({error}). Try: {START_CMD}", self.address)
            }
        };
        ClientError::Unreachable(msg)
    }

    fn parse_body(text: String) -> Result<Value, ClientError> {
        if text.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(ClientError::Protocol("daemon response exceeded maximum size".to_string()));
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    pub fn request(&mut self, method: &str, path: &str, body: Option<&Value>, timeout: Option<Duration>) -> Result<Value, ClientError> {
        let timeout = timeout.unwrap_or(CONTROL_TIMEOUT);
        let raw_body = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        let abort = Abort::new();
        for attempt in 0..2 {
            let auth_header = self.token.as_ref().map(|tok| format!("Bearer {tok}"));
            let mut headers: Vec<(&str, &str)> = Vec::new();
            if let Some(auth) = &auth_header {
                headers.push(("authorization", auth.as_str()));
            }
            if raw_body.is_some() {
                headers.push(("content-type", "application/json"));
            }
            let result = send_pooled_text(
                Address::Socket(self.address),
                method,
                path,
                &headers,
                raw_body.as_deref(),
                Some(timeout),
                Some(&abort),
                MAX_RESPONSE_BYTES + 1,
            );
            // A request that timed out may have already been executed; only retry when the daemon refused
            // the connection (and moved ports) or returned 401 (and rotated its bearer token).
            let (status, _, text) = match result {
                Ok(ok) => ok,
                Err(err) if attempt == 0 && err.kind() == io::ErrorKind::ConnectionRefused => {
                    if let Ok(fresh) = Self::discover(&self.env, &self.home)
                        && fresh.address != self.address
                    {
                        *self = fresh;
                        continue;
                    }
                    return Err(self.unreachable(&err));
                }
                Err(err) => return Err(self.unreachable(&err)),
            };
            if status == 401 {
                if attempt == 0
                    && let Ok(fresh) = Self::discover(&self.env, &self.home)
                    && fresh.token != self.token
                {
                    *self = fresh;
                    continue;
                }
                return Err(ClientError::Unauthorized { token_path: self.token_path.clone() });
            }
            let value = Self::parse_body(text)?;
            if (200..300).contains(&status) {
                return Ok(value);
            }
            let code = value["error"]["code"].as_str().map(str::to_string);
            let message = value["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| format!("for-youd returned HTTP {status}"));
            return Err(ClientError::Status { status, code, message });
        }
        Err(ClientError::Unreachable("request failed".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Server;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn post_timeout_is_never_retried_while_401_token_rotation_retries_once() {
        let dir = std::env::temp_dir().join(format!("for-you-client-retry-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.json");
        let tok_path = dir.join("api-token");
        let tok_a = "a".repeat(64);
        let tok_b = "b".repeat(64);
        std::fs::write(&tok_path, format!("{tok_a}\n")).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_srv = post_hits.clone();
        let expected_b = format!("Bearer {tok_b}");
        let release = Abort::new();
        let release_srv = release.clone();
        let server = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            let _ = req.read_optional_body(64 * 1024);
            if req.path == "/api/slow-post" {
                post_hits_srv.fetch_add(1, Ordering::SeqCst);
                release_srv.wait(Duration::from_secs(5));
                return res.json(200, &json!({ "ok": true }));
            }
            if req.header("authorization") == Some(expected_b.as_str()) {
                res.json(200, &json!({ "ok": true }));
            } else {
                res.json(401, &json!({ "error": { "code": "unauthorized", "message": "Unauthorized" } }));
            }
        })
        .unwrap();

        std::fs::write(&cfg, json!({ "port": server.address.port() }).to_string()).unwrap();
        let env =
            Env::from([("FOR_YOU_CONFIG".into(), cfg.display().to_string()), ("FOR_YOU_API_TOKEN_FILE".into(), tok_path.display().to_string())]);
        let mut client = Client::discover(&env, &dir).unwrap();

        // A timed-out POST must fail without retrying so non-idempotent actions cannot duplicate.
        let err = client.request("POST", "/api/slow-post", Some(&json!({ "x": 1 })), Some(Duration::from_millis(120))).unwrap_err();
        assert!(matches!(err, ClientError::Unreachable(_)), "{err:?}");
        release.abort();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(post_hits.load(Ordering::SeqCst), 1, "timed-out POST must be sent exactly once");

        // Rotating token on disk triggers a single 401 refresh retry.
        std::fs::write(&tok_path, format!("{tok_b}\n")).unwrap();
        std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(client.request("GET", "/api/status", None, Some(Duration::from_secs(5))), Ok(json!({ "ok": true })));

        server.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
