//! Core runtime coordinator for `for-youd`: owns `ForYou`, `Inbox`, `PollControl`,
//! `DecisionClient`, background refresh scheduling, and `$XDG_RUNTIME_DIR/for-you/state.json`.
use crate::abort::Abort;
use crate::clock;
use crate::config;
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::for_you::{ActionEntry, DecisionAuditEntry, DoneOutcome, ForYou, PostedItem, RefreshContext, Snapshot};
use crate::inbox::Inbox;
use crate::log::Logger;
use crate::sources_poll::PollControl;
use crate::turn::{Answering, model_json};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(600);

#[derive(Default)]
struct State {
    shutting_down: bool,
    dirty: bool,
    refreshing: bool,
    inbox: Option<Arc<Inbox>>,
    poll_control: Option<PollControl>,
    decision_model: Option<String>,
}

struct Inner {
    config_path: PathBuf,
    owner_home: PathBuf,
    env: Env,
    logger: Logger,
    started_at: i64,
    for_you: Arc<ForYou>,
    decision: Mutex<Arc<DecisionClient>>,
    state: Mutex<State>,
    state_file: Mutex<()>,
    shutdown_abort: Abort,
}

#[derive(Clone)]
pub struct ForYouHost {
    inner: Arc<Inner>,
}

pub struct ForYouHostOptions {
    pub home_dir: PathBuf,
    pub config_path: PathBuf,
    pub owner_home: PathBuf,
    pub env: Env,
    pub logger: Logger,
    pub decision_model: Option<String>,
}

impl ForYouHost {
    pub fn new(options: ForYouHostOptions) -> Self {
        let _ = std::fs::create_dir_all(&options.home_dir);
        let for_you = Arc::new(ForYou::open_with_logger(crate::for_you::path(&options.home_dir), Some(options.logger.clone())));
        let decision = DecisionClient::new(options.env.clone(), options.owner_home.clone(), options.decision_model.clone());
        let host = Self {
            inner: Arc::new(Inner {
                config_path: options.config_path,
                owner_home: options.owner_home,
                env: options.env,
                logger: options.logger,
                started_at: clock::now_ms(),
                for_you,
                decision: Mutex::new(Arc::new(decision)),
                state: Mutex::new(State { decision_model: options.decision_model, ..Default::default() }),
                state_file: Mutex::new(()),
                shutdown_abort: Abort::new(),
            }),
        };
        host.publish_state();
        host.spawn_heartbeat();
        host
    }

    pub fn for_you_store(&self) -> Arc<ForYou> {
        self.inner.for_you.clone()
    }

    pub fn started_at(&self) -> i64 {
        self.inner.started_at
    }

    pub fn documents_dir(&self) -> PathBuf {
        crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home)
    }

    pub fn attach_inbox(&self, inbox: Arc<Inbox>) {
        self.inner.state.lock().unwrap().inbox = Some(inbox);
        self.publish_state();
    }

    pub fn attach_poll_control(&self, control: PollControl) {
        self.inner.state.lock().unwrap().poll_control = Some(control);
    }

    pub fn inbox(&self) -> Option<Arc<Inbox>> {
        self.inner.state.lock().unwrap().inbox.clone()
    }

    pub fn poll_control(&self) -> Option<PollControl> {
        self.inner.state.lock().unwrap().poll_control.clone()
    }

    pub fn notify_inbox_changed(&self) {
        self.publish_state();
        self.schedule_refresh();
    }

    pub fn notify_sources_changed(&self) {
        self.schedule_refresh();
    }

    pub fn notify_outbound_activity(&self, activity: crate::inbox::OutboundActivity) {
        if self.inner.for_you.record_outbound(activity) {
            self.schedule_refresh();
        }
    }

    pub fn wake_pollers(&self, source: Option<&str>, app: Option<&str>, subcommand: Option<&str>) {
        if let Some(control) = self.poll_control() {
            control.notify_event(source.unwrap_or(""), app, subcommand);
        }
    }

    pub fn deciding(&self) -> Option<Answering> {
        let client = self.inner.decision.lock().unwrap().clone();
        client.deciding()
    }

    pub fn choose_decision(&self, named: Option<String>) {
        self.inner.state.lock().unwrap().decision_model = named.clone();
        *self.inner.decision.lock().unwrap() = Arc::new(DecisionClient::new(self.inner.env.clone(), self.inner.owner_home.clone(), named));
        self.publish_state();
        self.schedule_refresh();
    }

    pub fn decide(&self, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse> {
        let client = self.inner.decision.lock().unwrap().clone();
        client.decide(request, abort).map_err(|msg| {
            if msg == crate::decision::NO_DECISION_MODEL {
                GhostError::new("no_decision_model", msg, 409)
            } else {
                GhostError::new("decision_failed", msg, 502)
            }
        })
    }

    fn decide_internal(&self, request: &DecisionRequest, abort: &Abort) -> std::result::Result<DecisionResponse, String> {
        let client = self.inner.decision.lock().unwrap().clone();
        client.decide(request, abort)
    }

    pub fn config_summary(&self) -> Value {
        let agent = config::read_agent_command(&self.inner.config_path).ok().flatten();
        let fy = config::read_for_you_config(&self.inner.config_path).unwrap_or_default();
        json!({
            "decisionModel": model_json(self.deciding()),
            "agentCommand": agent,
            "forYou": {
                "autoReviewAt": fy.auto_review_at,
                "autoReviewCooldownHours": fy.auto_review_cooldown.as_secs() / 3600,
                "reminders": fy.reminders,
            }
        })
    }

    fn spawn_heartbeat(&self) {
        let host = self.clone();
        std::thread::spawn(move || {
            while !host.inner.shutdown_abort.wait(HEARTBEAT_INTERVAL) {
                if host.inner.for_you.has_expired_snoozes() {
                    host.schedule_refresh();
                } else {
                    host.publish_state();
                }
            }
        });
    }

    pub fn schedule_refresh(&self) {
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.shutting_down {
                return;
            }
            state.dirty = true;
            if state.refreshing {
                return;
            }
            state.refreshing = true;
        }
        let host = self.clone();
        std::thread::spawn(move || {
            loop {
                if host.inner.shutdown_abort.wait(REFRESH_DEBOUNCE) {
                    let mut state = host.inner.state.lock().unwrap();
                    state.dirty = false;
                    state.refreshing = false;
                    return;
                }
                {
                    let mut state = host.inner.state.lock().unwrap();
                    if state.shutting_down {
                        state.dirty = false;
                        state.refreshing = false;
                        return;
                    }
                    state.dirty = false;
                }
                let _ = host.refresh_cached(&host.inner.shutdown_abort);
                let mut state = host.inner.state.lock().unwrap();
                if !state.dirty || state.shutting_down {
                    state.refreshing = false;
                    return;
                }
            }
        });
    }

    fn refresh_cached(&self, abort: &Abort) -> Snapshot {
        let inbox_items = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
        let sources = config::read_sources(&self.inner.config_path).unwrap_or_default();
        let fy = config::read_for_you_config(&self.inner.config_path).unwrap_or_default();
        let docs = self.documents_dir();
        let ctx = RefreshContext {
            documents: &docs,
            inbox_items: &inbox_items,
            sources: &sources,
            env: &self.inner.env,
            owner_home: &self.inner.owner_home,
            has_decision_model: self.deciding().is_some(),
        };
        let (snapshot, err) = self.inner.for_you.refresh_with_reminders(&ctx, fy.reminders, &|req, a| self.decide_internal(req, a), abort);
        if let Some(error) = err {
            self.inner.logger.warn("for-you decision pass failed", json!({ "error": error }));
        }
        self.publish_state();
        snapshot
    }

    pub fn refresh_for_you(&self, abort: &Abort) -> Snapshot {
        if let Some(control) = self.poll_control() {
            control.refresh_all(abort, Duration::from_secs(60));
        }
        self.refresh_cached(abort)
    }

    pub fn for_you(&self, force_refresh: bool, abort: &Abort) -> Snapshot {
        if force_refresh {
            return self.refresh_for_you(abort);
        }
        let current = self.inner.for_you.snapshot();
        if current.updated_at.is_none() {
            return self.refresh_cached(abort);
        }
        current
    }

    pub fn post_for_you(&self, item: PostedItem) -> PostedItem {
        let saved = self.inner.for_you.post_item(item);
        let _ = self.refresh_cached(&Abort::new());
        saved
    }

    pub fn dismiss_for_you(&self, id: &str, undo: bool) -> bool {
        let changed = self.inner.for_you.dismiss(id, undo);
        if undo && changed {
            let _ = self.refresh_cached(&Abort::new());
        } else {
            self.publish_state();
        }
        changed
    }

    pub fn snooze_for_you(&self, id: &str, hours: f64, undo: bool) -> (bool, Option<i64>) {
        if undo {
            let changed = self.inner.for_you.snooze(id, None);
            if changed {
                let _ = self.refresh_cached(&Abort::new());
            }
            return (changed, None);
        }
        let until = clock::now_ms() + (hours * 3_600_000.0).round() as i64;
        let changed = self.inner.for_you.snooze(id, Some(until));
        self.publish_state();
        (changed, Some(until))
    }

    pub fn complete_for_you(&self, id: &str, undo: bool) -> Result<DoneOutcome> {
        if undo {
            let changed = self.inner.for_you.uncomplete(id, &self.documents_dir()).map_err(GhostError::internal)?;
            if changed {
                let _ = self.refresh_cached(&Abort::new());
            }
            return Ok(DoneOutcome::Undone { changed });
        }
        let entry = self.inner.for_you.complete(id, &self.documents_dir()).map_err(|err| match err {
            crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
            crate::for_you::ActError::Unconfigured(msg) => GhostError::new("action_unconfigured", msg, 409),
            crate::for_you::ActError::Failed(msg) => GhostError::internal(msg),
        })?;
        self.publish_state();
        Ok(DoneOutcome::Done(Box::new(entry)))
    }

    pub fn for_you_actions(&self) -> Vec<ActionEntry> {
        self.inner.for_you.action_log()
    }

    pub fn decision_audit(&self) -> Vec<DecisionAuditEntry> {
        self.inner.for_you.decision_audit()
    }

    pub fn clear_decision_audit(&self) -> usize {
        self.inner.for_you.clear_decision_audit()
    }

    pub fn act_for_you(&self, id: &str, action: &str, abort: &Abort) -> Result<ActionEntry> {
        let sources = config::read_sources(&self.inner.config_path).unwrap_or_default();
        let prior = self.inner.for_you.polled_candidate(id);
        let entry = match self.inner.for_you.act(id, action, &sources, &self.inner.env, &self.inner.owner_home, abort) {
            Ok(entry) => entry,
            Err(crate::for_you::ActError::Failed(msg)) => {
                if let Some(prev) = prior
                    && let Some(control) = self.poll_control()
                    && control.refresh_source(&prev.source, abort, Duration::from_secs(30))
                {
                    let _ = self.refresh_cached(abort);
                    if self.inner.for_you.polled_candidate(id).is_none() {
                        return Ok(ActionEntry {
                            id: format!("stale-{}", &crate::random::uuid()[..8]),
                            item_id: prev.id,
                            raw_id: prev.raw_id.unwrap_or_default(),
                            source: prev.source,
                            action: action.to_string(),
                            title: prev.title,
                            from: prev.from,
                            from_address: prev.from_address,
                            confidence: 1.0,
                            dry_run: false,
                            undone: false,
                            can_undo: false,
                            at: clock::now_ms(),
                            member_ids: Vec::new(),
                            evidence: None,
                        });
                    }
                }
                return Err(GhostError::new("action_failed", msg, 502));
            }
            Err(crate::for_you::ActError::NotFound(msg)) => return Err(GhostError::new("not_found", msg, 404)),
            Err(crate::for_you::ActError::Unconfigured(msg)) => return Err(GhostError::new("action_unconfigured", msg, 409)),
        };
        self.publish_state();
        if let Some(control) = self.poll_control() {
            control.trigger(&entry.source);
        }
        self.schedule_refresh();
        Ok(entry)
    }

    pub fn undo_for_you(&self, action_id: &str, abort: &Abort) -> Result<ActionEntry> {
        let sources = config::read_sources(&self.inner.config_path).unwrap_or_default();
        let entry =
            self.inner.for_you.undo(action_id, &self.documents_dir(), &sources, &self.inner.env, &self.inner.owner_home, abort).map_err(|err| {
                match err {
                    crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
                    crate::for_you::ActError::Unconfigured(msg) => GhostError::new("undo_unavailable", msg, 409),
                    crate::for_you::ActError::Failed(msg) => GhostError::new("action_failed", msg, 502),
                }
            })?;
        self.publish_state();
        if let Some(control) = self.poll_control() {
            control.trigger(&entry.source);
        }
        self.schedule_refresh();
        Ok(entry)
    }

    /// Pop waiting inbox items and build the curated `<for-you>` (or fallback `<inbox>`) context block
    /// for an external agent turn (e.g. Ghost, Agy, Claude Code, Codex).
    pub fn turn_context(&self, prompt: &str, mark_reviewed: bool, abort: &Abort) -> Value {
        if mark_reviewed {
            self.inner.for_you.mark_auto_reviewed();
        }
        let (taken_inbox, more_inbox) = self.inbox().map(|inbox| inbox.take_items()).unwrap_or_default();
        let remaining_inbox = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
        let fy = config::read_for_you_config(&self.inner.config_path).unwrap_or_default();
        let curated = self.inner.for_you.select_for_turn(
            prompt,
            &self.documents_dir(),
            fy.reminders,
            &taken_inbox,
            &remaining_inbox,
            self.deciding().is_some(),
            &|req, a| self.decide_internal(req, a),
            abort,
        );
        self.publish_state();
        match curated {
            Some(block) if !block.is_empty() => json!({ "block": block, "source": "for-you" }),
            Some(_) => json!({ "block": null, "source": "none" }),
            None => match Inbox::format_handed(&taken_inbox, more_inbox) {
                Some(block) => json!({ "block": block, "source": "inbox" }),
                None => json!({ "block": null, "source": "none" }),
            },
        }
    }

    fn state_path(&self) -> Option<PathBuf> {
        let runtime = self.inner.env.get("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
        Some(Path::new(runtime).join("for-you").join("state.json"))
    }

    fn publish_state(&self) {
        let Some(path) = self.state_path() else { return };
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        let configured_agent = config::read_agent_command(&self.inner.config_path).ok().flatten();
        let has_ghost_bar = crate::env::which("ghost-bar", &self.inner.env).is_some();
        let has_ghost = crate::env::which("ghost", &self.inner.env).is_some();
        let agent_command = configured_agent.clone().or_else(|| has_ghost_bar.then(|| vec!["ghost-bar".to_string(), "--prefill".to_string()]));
        let handle_all_command = if configured_agent.is_some() {
            configured_agent
        } else if has_ghost {
            Some(vec!["ghost".to_string(), "say".to_string(), "--aside".to_string(), "-q".to_string(), "--".to_string()])
        } else {
            None
        };
        let said = json!({
            "at": clock::now_ms() / 1000,
            "decisionModel": model_json(self.deciding()),
            "forYou": self.inner.for_you.count(),
            "inbox": self.inbox().map_or(0, |inbox| inbox.count()),
            "agentCommand": agent_command,
            "handleAllCommand": handle_all_command,
        });
        let _file = self.inner.state_file.lock().unwrap();
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = crate::private_file::ensure_private_dir(dir);
        }
        let _ = crate::private_file::write_json_atomic(&path, &said);
    }

    pub fn shutdown(&self) {
        self.inner.state.lock().unwrap().shutting_down = true;
        self.inner.shutdown_abort.abort();
        if let Some(path) = self.state_path() {
            let _file = self.inner.state_file.lock().unwrap();
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::for_you::Candidate;
    use crate::log::Level;
    use crate::sources_poll::{Pollers, watch};
    use std::time::Instant;

    #[test]
    fn act_and_undo_return_immediately_without_blocking_on_slow_poller() {
        let dir = std::env::temp_dir().join(format!("for-you-host-act-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();

        let cfg_path = dir.join("config/for-you/config.json");
        let cfg = json!({
            "sources": {
                "mail": {
                    "command": ["/bin/sh", "-c", "sleep 10"],
                    "every": "1h",
                    "dryRun": false,
                    "actions": {
                        "archive": ["/bin/true"],
                        "undo_archive": ["/bin/true"]
                    }
                }
            }
        });
        std::fs::write(&cfg_path, cfg.to_string()).unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path.clone(),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        let watching = Abort::new();
        let polled_host = host.clone();
        let control = watch(
            Pollers {
                for_you: host.for_you_store(),
                inbox: None,
                env: env.clone(),
                home: dir.clone(),
                changed: Arc::new(move || polled_host.notify_sources_changed()),
                logger: Logger::stderr(Level::Error, false),
            },
            cfg_path,
            watching.clone(),
        );
        host.attach_poll_control(control);

        host.for_you_store().replace_source(
            "mail",
            vec![Candidate {
                id: "source:mail:m1".into(),
                raw_id: Some("m1".into()),
                kind: "source".into(),
                source: "mail".into(),
                title: "Invoice due".into(),
                from: "Alice".into(),
                from_address: Some("alice@example.com".into()),
                snippet: "Please review".into(),
                due: None,
                at: clock::now_ms(),
                fingerprint: "fp-m1".into(),
                open: None,
            }],
        );
        let _ = host.for_you(false, &Abort::new());
        assert!(host.for_you_store().snapshot().items.iter().any(|i| i.id == "source:mail:m1"));

        let t0 = Instant::now();
        let entry = host.act_for_you("source:mail:m1", "archive", &Abort::new()).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2), "act_for_you blocked for {:?}", t0.elapsed());
        assert!(!host.for_you_store().snapshot().items.iter().any(|i| i.id == "source:mail:m1"));

        let t1 = Instant::now();
        let undone = host.undo_for_you(&entry.id, &Abort::new()).unwrap();
        assert!(t1.elapsed() < Duration::from_secs(2), "undo_for_you blocked for {:?}", t1.elapsed());
        assert!(undone.undone);

        watching.abort();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
