//! Loopback HTTP client for `foryoud`.
use crate::abort::Abort;
use crate::config::{Overrides, load_config};
use crate::env::Env;
use crate::http::{Address, ClientRequest, ClientResponse, send};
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
            Self::Unreachable(why) => write!(f, "cannot reach foryoud: {why}"),
            Self::Unauthorized { token_path } => {
                write!(f, "unauthorized; run `foryoud api-token` as the machine owner (token file: {})", token_path.display())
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
            .map_err(|error| ClientError::Configuration(format!("invalid foryou configuration: {error}")))?;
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
        let why = match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "the request timed out".to_string(),
            _ => error.to_string(),
        };
        ClientError::Unreachable(why)
    }

    fn body_of(&self, response: &mut ClientResponse) -> Result<Value, ClientError> {
        let text = response.text(MAX_RESPONSE_BYTES + 1).map_err(|error| self.unreachable(&error))?;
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
            let req = ClientRequest {
                address: Address::Socket(self.address),
                method,
                target: path,
                headers: &headers,
                body: raw_body.as_deref(),
                timeout: Some(timeout),
                abort: Some(&abort),
            };
            let mut resp = match send(req) {
                Ok(r) => r,
                Err(err) if attempt == 0 => {
                    if let Ok(fresh) = Self::discover(&self.env, &self.home) {
                        *self = fresh;
                    }
                    if attempt == 0 {
                        continue;
                    }
                    return Err(self.unreachable(&err));
                }
                Err(err) => return Err(self.unreachable(&err)),
            };
            if resp.status == 401 {
                if attempt == 0
                    && let Ok(fresh) = Self::discover(&self.env, &self.home)
                    && fresh.token != self.token
                {
                    *self = fresh;
                    continue;
                }
                return Err(ClientError::Unauthorized { token_path: self.token_path.clone() });
            }
            let value = self.body_of(&mut resp)?;
            if (200..300).contains(&resp.status) {
                return Ok(value);
            }
            let code = value["error"]["code"].as_str().map(str::to_string);
            let message = value["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| format!("foryoud returned HTTP {}", resp.status));
            return Err(ClientError::Status { status: resp.status, code, message });
        }
        Err(ClientError::Unreachable("request failed".to_string()))
    }
}
