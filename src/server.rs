//! Authenticated loopback-only HTTP API for `for-youd`.
use crate::abort::Abort;
use crate::clock;
use crate::config;
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::for_you::{
    DoneOutcome, MAX_FROM, MAX_KIND, MAX_SNIPPET, MAX_SOURCE, MAX_TITLE, OpenTarget, PostedItem, clean_line, valid_id, valid_open_url,
};
use crate::host::ForYouHost;
use crate::http::{Request, Responder, Server};
use crate::log::Logger;
use crate::token::{api_token_path, ensure_api_token, token_matches};
use serde_json::{Map, Value, json};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

const MAX_JSON_BODY: usize = 64 * 1024;
const MAX_DECIDE_BODY: usize = 4 * 1024 * 1024;

pub struct ServerOptions {
    pub host: ForYouHost,
    pub logger: Logger,
    pub port: u16,
    pub env: Env,
    pub home: PathBuf,
}

pub struct Listening {
    pub port: u16,
    pub token: String,
    server: Server,
}

impl Listening {
    pub fn close(self) {
        self.server.close();
    }
}

fn bearer_token(header: Option<&str>) -> &str {
    let Some(header) = header else { return "" };
    let rest = header.trim_start_matches(' ');
    let Some(scheme) = rest.get(..6) else { return "" };
    if !scheme.eq_ignore_ascii_case("bearer") || !rest[6..].starts_with(' ') {
        return "";
    }
    let token = rest[6..].trim_matches(' ');
    if token.is_empty() || token.contains(char::is_whitespace) { "" } else { token }
}

fn read_json_object(req: &mut Request, max_bytes: usize) -> Result<Map<String, Value>> {
    let raw = req.read_optional_body(max_bytes)?;
    if raw.is_empty() {
        return Ok(Map::new());
    }
    let val: Value = serde_json::from_slice(&raw).map_err(|e| GhostError::invalid(format!("Request body must be valid JSON: {e}")))?;
    val.as_object().cloned().ok_or_else(|| GhostError::invalid("Request body must be a JSON object."))
}

pub fn start_server(options: ServerOptions) -> std::result::Result<Listening, String> {
    let token_path = api_token_path(&options.env, &options.home);
    let (token, _) = ensure_api_token(&token_path)?;
    let expected = Arc::new(token.clone());
    let host = options.host;
    let env = options.env;
    let home = options.home;
    let logger = options.logger;
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, options.port));
    let server = Server::start(bind, move |mut req, mut res| {
        res.set_header("cross-origin-resource-policy", "same-origin");
        res.set_header("x-content-type-options", "nosniff");
        if req.header("origin").is_some() || req.headers("sec-fetch-site").any(|v| v.eq_ignore_ascii_case("cross-site")) {
            res.error(&GhostError::new("forbidden_origin", "Browser cross-origin requests are refused.", 403));
            return;
        }
        let presented = bearer_token(req.header("authorization"));
        if !token_matches(&expected, presented) {
            res.set_header("www-authenticate", "Bearer");
            res.error(&GhostError::new("unauthorized", "A valid bearer token is required.", 401));
            return;
        }
        let reply = dispatch(&host, &env, &home, &mut req, &res);
        match reply {
            Ok((status, body)) => res.json(status, &body),
            Err(err) => {
                if err.status >= 500 {
                    logger.error("request failed", json!({ "path": req.path, "code": err.code, "message": err.message }));
                }
                res.error(&err);
            }
        }
    })
    .map_err(|e| e.to_string())?;
    let port = server.address.port();
    Ok(Listening { port, token, server })
}

fn dispatch(host: &ForYouHost, env: &Env, home: &std::path::Path, req: &mut Request, res: &Responder) -> Result<(u16, Value)> {
    let caller_gone = || res.peer_gone().unwrap_or_default();
    let segs = req.segments();
    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["api", "status"]) => Ok((
            200,
            json!({
                "version": crate::VERSION,
                "startedAt": clock::iso(host.started_at()),
                "decisionModel": crate::turn::model_json(host.deciding()),
                "forYou": host.for_you_store().count(),
                "inbox": host.inbox().map_or(0, |i| i.count()),
                "waits": host.active_wait_count(),
                "failing": host.inbox().map(|i| i.failing()).unwrap_or_default(),
            }),
        )),
        ("GET", ["api", "config"]) => Ok((200, host.config_summary())),
        ("PUT", ["api", "decision-model"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let named = body
                .get("model")
                .and_then(Value::as_str)
                .and_then(config::decision_model_choice)
                .ok_or_else(|| GhostError::invalid("model must be \"local\" or \"<provider>/<model>\"."))?;
            config::save_decision_model(env, home, named.as_deref()).map_err(|e| GhostError::new("config_unwritable", e, 500))?;
            host.choose_decision(named);
            Ok((200, json!({ "decisionModel": crate::turn::model_json(host.deciding()) })))
        }
        ("GET", ["api", "inbox"]) => {
            let body = match host.inbox() {
                Some(inbox) => {
                    let (items, dropped) = inbox.waiting();
                    json!({
                        "watching": inbox.watching(),
                        "items": items.iter().map(crate::inbox::Item::to_json).collect::<Vec<_>>(),
                        "dropped": dropped,
                        "failing": inbox.failing(),
                    })
                }
                None => json!({ "watching": false, "items": [], "dropped": 0, "failing": {} }),
            };
            Ok((200, body))
        }
        ("GET", ["api", "for-you"]) => {
            let force = req.query("refresh").is_some_and(|v| v == "1" || v == "true");
            let abort = if force { caller_gone() } else { Abort::new() };
            Ok((200, host.for_you(force, &abort).to_json()))
        }
        ("POST", ["api", "for-you"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .map(|s| clean_line(s, MAX_TITLE))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| GhostError::invalid("\"title\" must be a non-empty string."))?;
            let kind = body
                .get("kind")
                .and_then(Value::as_str)
                .map(|s| clean_line(s, MAX_KIND))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "worker".to_string());
            let source = body
                .get("source")
                .and_then(Value::as_str)
                .map(|s| clean_line(s, MAX_SOURCE))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "external".to_string());
            let from = body.get("from").and_then(Value::as_str).map(|s| clean_line(s, MAX_FROM)).unwrap_or_default();
            let snippet = body.get("snippet").and_then(Value::as_str).map(|s| clean_line(s, MAX_SNIPPET)).unwrap_or_default();
            let id = match body.get("id").and_then(Value::as_str) {
                Some(raw) if valid_id(raw) => raw.to_string(),
                Some(_) => return Err(GhostError::invalid("\"id\" contains unsupported characters.")),
                None => format!("{kind}:{source}:{}", &crate::random::uuid()[..8]),
            };
            let url = match body.get("url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) if valid_open_url(raw) => Some(raw.to_string()),
                Some(_) => return Err(GhostError::invalid("\"url\" must be an https:// or allowlisted native app URL.")),
                None => None,
            };
            let open = match body.get("open") {
                Some(raw) if !raw.is_null() => {
                    let parsed = OpenTarget::from_json(raw).ok_or_else(|| GhostError::invalid("\"open\" must be a valid open target."))?;
                    Some(parsed)
                }
                _ => None,
            };
            let saved = host.post_for_you(PostedItem { id, kind, source, title, from, snippet, at: clock::now_ms(), url, open });
            Ok((201, json!({ "item": saved.to_json() })))
        }
        ("POST", ["api", "for-you", "refresh"]) => {
            let abort = caller_gone();
            Ok((200, host.refresh_for_you(&abort).to_json()))
        }
        ("POST", ["api", "for-you", "done"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid For you item id."))?;
            let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
            match host.complete_for_you(id, undo)? {
                DoneOutcome::Done(entry) => Ok((200, json!({ "ok": true, "id": id, "done": true, "entry": entry.to_json() }))),
                DoneOutcome::Undone { changed } => Ok((200, json!({ "ok": true, "id": id, "done": false, "changed": changed }))),
            }
        }
        ("POST", ["api", "for-you", "act"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid For you item id."))?;
            let raw_action = body.get("action").and_then(Value::as_str).unwrap_or("");
            if matches!(raw_action, "handle" | "handled" | "reply" | "ask") {
                let entry = host.handle_for_you(id)?;
                return Ok((200, json!({ "ok": true, "outcome": "handled", "entry": entry.to_json() })));
            }
            if raw_action == "urgent" {
                let entry = host.mark_for_you_urgency(id, true)?;
                return Ok((200, json!({ "ok": true, "outcome": "urgent", "immediate": true, "entry": entry.to_json() })));
            }
            if matches!(raw_action, "not_urgent" | "not-urgent") {
                let entry = host.mark_for_you_urgency(id, false)?;
                return Ok((200, json!({ "ok": true, "outcome": "not_urgent", "immediate": false, "entry": entry.to_json() })));
            }
            let action = Some(raw_action)
                .filter(|a| config::SOURCE_ACTIONS.contains(a))
                .ok_or_else(|| GhostError::invalid("\"action\" must be archive, spam, trash, block, handle, urgent, or not_urgent."))?;
            let abort = caller_gone();
            let entry = host.act_for_you(id, action, &abort)?;
            Ok((200, json!({ "ok": true, "entry": entry.to_json() })))
        }
        ("POST", ["api", "for-you", "undo"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid action id."))?;
            let abort = caller_gone();
            let entry = host.undo_for_you(id, &abort)?;
            Ok((200, json!({ "ok": true, "entry": entry.to_json() })))
        }
        ("GET", ["api", "for-you", "actions"]) => {
            let actions: Vec<Value> = host.for_you_actions().iter().map(crate::for_you::ActionEntry::to_json).collect();
            Ok((200, json!({ "actions": actions })))
        }
        ("POST", ["api", "for-you", "dismiss"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid For you item id."))?;
            let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
            let changed = host.dismiss_for_you(id, undo);
            Ok((200, json!({ "ok": true, "id": id, "dismissed": !undo, "changed": changed })))
        }
        ("POST", ["api", "for-you", "snooze"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid For you item id."))?;
            let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
            let hours = match body.get("hours") {
                None => 24.0,
                Some(v) => v
                    .as_f64()
                    .filter(|h| h.is_finite() && (1.0..=720.0).contains(h))
                    .ok_or_else(|| GhostError::invalid("\"hours\" must be between 1 and 720."))?,
            };
            let (changed, until) = host.snooze_for_you(id, hours, undo);
            Ok((200, json!({ "ok": true, "id": id, "snoozed": !undo, "until": until, "changed": changed })))
        }
        ("POST", ["api", "context"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("");
            let mark_reviewed = body.get("markReviewed").and_then(Value::as_bool).unwrap_or(false);
            let abort = caller_gone();
            Ok((200, host.turn_context(prompt, mark_reviewed, &abort)))
        }
        ("POST", ["api", "wake"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let source = body.get("source").and_then(Value::as_str);
            let app = body.get("app").and_then(Value::as_str);
            let sub = body.get("subcommand").and_then(Value::as_str);
            host.wake_pollers(source, app, sub);
            Ok((200, json!({ "ok": true })))
        }
        ("POST", ["api", "decide"]) => {
            let body = read_json_object(req, MAX_DECIDE_BODY)?;
            let parsed = crate::decision::parse_request(&body).map_err(GhostError::invalid)?;
            let abort = caller_gone();
            let resp = host.decide(&parsed, &abort)?;
            let json = resp.to_http_json(parsed.batch).map_err(|msg| GhostError::new("decision_failed", msg, 502))?;
            Ok((200, json))
        }
        ("GET", ["api", "decide", "audit"]) => {
            let entries: Vec<Value> = host.decision_audit().iter().map(crate::for_you::DecisionAuditEntry::to_json).collect();
            let overrides: Vec<Value> = host.decision_overrides().iter().map(crate::for_you::DecisionOverride::to_json).collect();
            Ok((200, json!({ "total": entries.len(), "entries": entries, "overridesTotal": overrides.len(), "overrides": overrides })))
        }
        ("DELETE", ["api", "decide", "audit"]) => {
            let cleared = host.clear_decision_audit();
            Ok((200, json!({ "ok": true, "cleared": cleared })))
        }
        ("GET", ["api", "waits"]) => {
            let include_all = req.query("all").is_some_and(|v| v == "1" || v == "true");
            let waits: Vec<Value> = host.list_waits(include_all).iter().map(crate::wait::WaitRule::to_json).collect();
            Ok((200, json!({ "waits": waits, "activeCount": host.active_wait_count() })))
        }
        ("POST", ["api", "waits"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let parsed = crate::wait::parse_create_wait(&body).map_err(GhostError::invalid)?;
            let saved = host.add_wait(parsed)?;
            Ok((201, json!({ "wait": saved.to_json() })))
        }
        ("POST", ["api", "waits", "remove"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid wait rule id."))?;
            let undo = body.get("undo").and_then(Value::as_bool).unwrap_or(false);
            let updated = host.set_wait_cancelled(id, undo)?;
            Ok((200, json!({ "ok": true, "wait": updated.to_json() })))
        }
        ("POST", ["api", "waits", "test"]) => {
            let body = read_json_object(req, MAX_JSON_BODY)?;
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| valid_id(s))
                .ok_or_else(|| GhostError::invalid("\"id\" must be a valid wait rule id."))?;
            let abort = caller_gone();
            let (wait, model, evaluated, matches) = host.test_wait(id, &abort)?;
            Ok((200, json!({ "wait": wait.to_json(), "model": model, "evaluated": evaluated, "matches": matches })))
        }
        (_, ["api", ..]) => Err(GhostError::new("not_found", format!("No route matches {} {}", req.method, req.path), 404)),
        _ => Err(GhostError::new("not_found", "Not found.", 404)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Client;
    use crate::host::ForYouHostOptions;
    use crate::log::Level;

    #[test]
    fn authenticated_http_round_trips_for_you_context_wake_and_audit() {
        let dir = std::env::temp_dir().join(format!("for-you-server-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("Documents/Reminders")).unwrap();
        let today = clock::now_iso()[..10].to_string();
        std::fs::write(dir.join("Documents/Reminders/Work.md"), format!("- [ ] Ship for-you 📅 {today}\n")).unwrap();

        let mut env = Env::new();
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("XDG_DOCUMENTS_DIR".into(), dir.join("Documents").to_string_lossy().into_owned());
        // Never probe any live llama.cpp server running on the developer's machine.
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

        let home_dir = dir.join("data/for-you");
        let cfg_path = dir.join("config/for-you/config.json");
        let host = ForYouHost::new(ForYouHostOptions {
            home_dir,
            config_path: cfg_path,
            owner_home: dir.clone(),
            env: env.clone(),
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        let listening = start_server(ServerOptions {
            host: host.clone(),
            logger: Logger::stderr(Level::Error, false),
            port: 0,
            env: env.clone(),
            home: dir.clone(),
        })
        .unwrap();

        env.insert("FOR_YOU_PORT".into(), listening.port.to_string());
        let mut client = Client::discover(&env, &dir).unwrap();

        let st = client.request("GET", "/api/status", None, None).unwrap();
        assert_eq!(st["version"], crate::VERSION);

        let posted =
            client.request("POST", "/api/for-you", Some(&json!({ "id": "worker:build", "source": "ci", "title": "Build green" })), None).unwrap();
        assert_eq!(posted["item"]["id"], "worker:build");

        let feed = client.request("GET", "/api/for-you", None, None).unwrap();
        let items = feed["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["id"] == "worker:build"));
        assert!(items.iter().any(|i| i["kind"] == "reminder" && i["title"] == "Ship for-you"));

        // Verify state.json was published atomically for the bar plugin.
        let state_raw = std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap();
        let state_json: Value = serde_json::from_str(&state_raw).unwrap();
        assert!(state_json["forYou"].as_u64().unwrap() >= 2);

        let wake = client.request("POST", "/api/wake", Some(&json!({ "app": "cloudmail", "subcommand": "archive" })), None).unwrap();
        assert_eq!(wake["ok"], true);

        let audit = client.request("GET", "/api/decide/audit", None, None).unwrap();
        assert_eq!(audit["total"], 0);

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_bearer_token_cross_origin_refusal_and_security_headers_on_every_route() {
        use crate::http::{Address, ClientRequest, send};

        let dir = std::env::temp_dir().join(format!("for-you-server-sec-{}", crate::random::uuid()));
        let mut env = Env::new();
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("XDG_DOCUMENTS_DIR".into(), dir.join("Documents").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: dir.join("config/for-you/config.json"),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        let listening =
            start_server(ServerOptions { host: host.clone(), logger: Logger::stderr(Level::Error, false), port: 0, env, home: dir.clone() }).unwrap();

        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, listening.port));
        let auth = format!("Bearer {}", listening.token);

        // Missing or wrong bearer token is rejected with 401 + WWW-Authenticate on every route.
        for (method, path) in [
            ("GET", "/api/status"),
            ("GET", "/api/config"),
            ("GET", "/api/for-you"),
            ("POST", "/api/for-you/done"),
            ("POST", "/api/decide"),
            ("GET", "/nonexistent"),
        ] {
            let resp =
                send(ClientRequest { address: Address::Socket(addr), method, target: path, headers: &[], body: None, timeout: None, abort: None })
                    .unwrap();
            assert_eq!(resp.status, 401, "{method} {path} must reject unauthenticated requests");
            assert_eq!(resp.header("www-authenticate"), Some("Bearer"));
            assert_eq!(resp.header("cross-origin-resource-policy"), Some("same-origin"));
            assert_eq!(resp.header("x-content-type-options"), Some("nosniff"));

            let wrong = send(ClientRequest {
                address: Address::Socket(addr),
                method,
                target: path,
                headers: &[("authorization", "Bearer 0000000000000000000000000000000000000000000000000000000000000000")],
                body: None,
                timeout: None,
                abort: None,
            })
            .unwrap();
            assert_eq!(wrong.status, 401, "{method} {path} must reject invalid tokens");
        }

        // Browser Origin and Sec-Fetch-Site: cross-site (including repeated header) are refused with 403 even with a valid token.
        let with_origin = send(ClientRequest {
            address: Address::Socket(addr),
            method: "GET",
            target: "/api/status",
            headers: &[("authorization", auth.as_str()), ("origin", "https://evil.example")],
            body: None,
            timeout: None,
            abort: None,
        })
        .unwrap();
        assert_eq!(with_origin.status, 403);
        assert_eq!(with_origin.header("cross-origin-resource-policy"), Some("same-origin"));
        assert_eq!(with_origin.header("x-content-type-options"), Some("nosniff"));

        let cross_site = send(ClientRequest {
            address: Address::Socket(addr),
            method: "GET",
            target: "/api/status",
            headers: &[("authorization", auth.as_str()), ("sec-fetch-site", "same-origin"), ("sec-fetch-site", "cross-site")],
            body: None,
            timeout: None,
            abort: None,
        })
        .unwrap();
        assert_eq!(cross_site.status, 403);

        // Authorized local request without browser cross-origin headers succeeds with security headers.
        let ok = send(ClientRequest {
            address: Address::Socket(addr),
            method: "GET",
            target: "/api/status",
            headers: &[("authorization", auth.as_str())],
            body: None,
            timeout: None,
            abort: None,
        })
        .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.header("cross-origin-resource-policy"), Some("same-origin"));
        assert_eq!(ok.header("x-content-type-options"), Some("nosniff"));

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
