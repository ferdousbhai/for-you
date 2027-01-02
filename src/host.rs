//! Core runtime coordinator for `for-youd`: owns `ForYou`, `Inbox`, `PollControl`,
//! `DecisionClient`, serialized refresh coalescing, and `$XDG_RUNTIME_DIR/for-you/{state,feed}.json`.
use crate::abort::Abort;
use crate::clock;
use crate::config::ConfigStore;
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::{Env, WhichCache};
use crate::error::{GhostError, Result};
use crate::for_you::{
    ActionEntry, DecisionAuditEntry, DoneOutcome, ForYou, ImmediateAlert, OpenTarget, PostedItem, RefreshContext, Snapshot, clean_line,
};
use crate::inbox::Inbox;
use crate::log::Logger;
use crate::sources_poll::PollControl;
use crate::turn::{Answering, model_json};
use crate::wait::{
    CreateWait, PendingFire, WaitRule, WaitStore, WaitTestMatch, build_wait_agent_prompt, build_wait_command_argv, named_agent_wait_argv_with_model,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(600);
const AUTO_REVIEW_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const WAIT_RUN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const MAX_FEED_ITEMS: usize = 12;
const MAX_FEED_WAITS: usize = 12;

#[derive(Default)]
struct State {
    shutting_down: bool,
    auto_review_in_flight: bool,
    #[cfg(test)]
    auto_review_timeout: Option<Duration>,
    #[cfg(test)]
    batch_override: Option<(Duration, Duration)>,
    #[cfg(test)]
    quick_debounce_override: Option<Duration>,
    #[cfg(test)]
    dispatched_immediate: Vec<ImmediateAlert>,
    inbox: Option<Arc<Inbox>>,
    poll_control: Option<PollControl>,
    decision_model: Option<String>,
}

#[derive(Default)]
struct RefreshBatchState {
    first_event_at: Option<Instant>,
    deadline: Option<Instant>,
    immediate: bool,
    worker_active: bool,
}

#[derive(Default)]
struct RefreshBatcher {
    state: Mutex<RefreshBatchState>,
    wake: Condvar,
}

#[derive(Default)]
struct RefreshFlight {
    in_flight: bool,
    dirty_gen: u64,
    started_dirty_gen: u64,
    completed_dirty_gen: u64,
    completed_passes: u64,
    last_snapshot: Option<Snapshot>,
}

#[derive(Default)]
struct RefreshCoalescer {
    flight: Mutex<RefreshFlight>,
    done: Condvar,
}

#[derive(Default)]
struct RuntimeFiles {
    last_feed_json: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum FeedOpenTarget<'a> {
    App { app: &'a str, id: &'a str },
    Url { url: &'a str },
    File { path: &'a str },
}

#[derive(Serialize)]
struct FeedItem<'a> {
    id: &'a str,
    kind: &'a str,
    source: &'a str,
    from: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    immediate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open: Option<FeedOpenTarget<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: &'a Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedAction<'a> {
    id: &'a str,
    item_id: &'a str,
    source: &'a str,
    action: &'a str,
    title: &'a str,
    confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<&'a str>,
    dry_run: bool,
    undone: bool,
    can_undo: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedWait<'a> {
    id: &'a str,
    when: &'a str,
    status: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sources: &'a Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedFile<'a> {
    total: usize,
    items: Vec<FeedItem<'a>>,
    recent_actions: Vec<FeedAction<'a>>,
    waits: Vec<FeedWait<'a>>,
}

pub(crate) fn should_send_desktop_notification(env: &Env, is_test_build: bool, quickshell_active: bool) -> bool {
    if is_test_build || quickshell_active {
        return false;
    }
    if crate::env::var(env, "FOR_YOU_NO_NOTIFY").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return false;
    }
    ["WAYLAND_DISPLAY", "DISPLAY", "DBUS_SESSION_BUS_ADDRESS"].iter().any(|k| crate::env::var(env, k).is_some_and(|v| !v.trim().is_empty()))
}

fn quickshell_process_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/proc") else { return false };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str() else { continue };
            if !pid.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm"))
                && matches!(comm.trim(), "quickshell" | "qs")
            {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn build_auto_review_argv(template: &[String], prompt: &str) -> Vec<String> {
    let mut replaced = false;
    let mut argv: Vec<String> = template
        .iter()
        .map(|arg| {
            if arg.contains("{prompt}") {
                replaced = true;
                arg.replace("{prompt}", prompt)
            } else {
                arg.clone()
            }
        })
        .collect();
    if !replaced {
        argv.push(prompt.to_string());
    }
    argv
}

fn render_feed_json(snapshot: &Snapshot, active_waits: &[WaitRule]) -> String {
    let items: Vec<FeedItem<'_>> = snapshot
        .items
        .iter()
        .take(MAX_FEED_ITEMS)
        .map(|item| FeedItem {
            id: &item.id,
            kind: &item.kind,
            source: &item.source,
            from: &item.from,
            title: &item.title,
            immediate: item.immediate,
            due: item.due.as_deref(),
            open: item.open.as_ref().map(|open| match open {
                OpenTarget::App { app, id } => FeedOpenTarget::App { app, id },
                OpenTarget::Url(url) => FeedOpenTarget::Url { url },
                OpenTarget::File(path) => FeedOpenTarget::File { path },
            }),
            actions: &item.actions,
        })
        .collect();
    let recent_actions: Vec<FeedAction<'_>> = snapshot
        .recent_actions
        .iter()
        .map(|act| FeedAction {
            id: &act.id,
            item_id: &act.item_id,
            source: &act.source,
            action: &act.action,
            title: &act.title,
            confidence: (act.confidence * 1000.0).round() / 1000.0,
            evidence: act.evidence.as_deref(),
            dry_run: act.dry_run,
            undone: act.undone,
            can_undo: act.can_undo,
        })
        .collect();
    let waits: Vec<FeedWait<'_>> = active_waits
        .iter()
        .take(MAX_FEED_WAITS)
        .map(|rule| FeedWait {
            id: &rule.id,
            when: &rule.when,
            status: rule.status.as_str(),
            sources: &rule.sources,
            expires: rule.expires_at.map(|ms| clock::iso(ms)[..10].to_string()),
        })
        .collect();
    let payload = FeedFile { total: snapshot.items.len(), items, recent_actions, waits };
    let mut rendered = serde_json::to_string(&payload).expect("feed payload serializes");
    rendered.push('\n');
    rendered
}

struct Inner {
    config: ConfigStore,
    owner_home: PathBuf,
    env: Env,
    which_cache: WhichCache,
    logger: Logger,
    started_at: i64,
    for_you: Arc<ForYou>,
    waits: Arc<WaitStore>,
    decision: Mutex<Arc<DecisionClient>>,
    state: Mutex<State>,
    refresh: RefreshCoalescer,
    batcher: RefreshBatcher,
    state_file: Mutex<RuntimeFiles>,
    shutdown_abort: Abort,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown_abort.abort();
        self.batcher.wake.notify_all();
    }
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
    #[cfg(test)]
    pub fn new(options: ForYouHostOptions) -> Self {
        Self::open(options).unwrap()
    }

    /// Load everything kept in `state.sqlite`; an error when it cannot be opened or read.
    pub fn open(options: ForYouHostOptions) -> std::io::Result<Self> {
        let for_you = Arc::new(ForYou::open_with_logger(crate::for_you::path(&options.home_dir), Some(options.logger.clone()))?);
        let waits = Arc::new(WaitStore::open(crate::wait::path(&options.home_dir), Some(options.logger.clone()))?);
        let decision = DecisionClient::new(options.env.clone(), options.owner_home.clone(), options.decision_model.clone());
        let shutdown_abort = Abort::new();
        let config = ConfigStore::watch(options.config_path, shutdown_abort.clone());
        let host = Self {
            inner: Arc::new(Inner {
                config,
                owner_home: options.owner_home,
                env: options.env,
                which_cache: WhichCache::new(),
                logger: options.logger,
                started_at: clock::now_ms(),
                for_you,
                waits,
                decision: Mutex::new(Arc::new(decision)),
                state: Mutex::new(State { decision_model: options.decision_model, ..Default::default() }),
                refresh: RefreshCoalescer::default(),
                batcher: RefreshBatcher::default(),
                state_file: Mutex::new(RuntimeFiles::default()),
                shutdown_abort,
            }),
        };
        let weak = Arc::downgrade(&host.inner);
        host.inner.config.on_change(Arc::new(move |snap| {
            if snap.error.is_some() {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                let h = ForYouHost { inner };
                h.inner.which_cache.invalidate();
                h.publish_state();
                h.schedule_refresh();
            }
        }));
        let ocr_weak = Arc::downgrade(&host.inner);
        host.inner.for_you.set_ocr_complete_callback(Arc::new(move || {
            if let Some(inner) = ocr_weak.upgrade() {
                ForYouHost { inner }.schedule_batched_refresh();
            }
        }));
        host.publish_state();
        host.spawn_heartbeat();
        Ok(host)
    }

    pub fn config_store(&self) -> ConfigStore {
        self.inner.config.clone()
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
        self.schedule_batched_refresh();
    }

    pub fn notify_sources_changed(&self) {
        self.schedule_batched_refresh();
    }

    pub fn notify_reminders_changed(&self) {
        self.schedule_refresh();
    }

    pub fn reconcile_messages_state(&self) {
        let Some(runtime_dir) = self.inner.env.get("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from) else {
            return;
        };
        if let Some(inbox) = self.inbox()
            && inbox.reconcile_messages_dir(&runtime_dir)
        {
            self.publish_state();
            self.schedule_refresh();
        }
    }

    pub fn notify_outbound_activity(&self, activity: crate::inbox::OutboundActivity) {
        if self.inner.for_you.record_outbound(activity) {
            self.inner.for_you.enqueue_pending_ocr(&self.inner.env, &self.inner.owner_home);
            self.schedule_batched_refresh();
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
        let _ = self.inner.config.reload_now();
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
        let cfg = self.inner.config.current();
        json!({
            "decisionModel": model_json(self.deciding()),
            "agentCommand": cfg.agent_command,
            "forYou": {
                "autoReviewAt": cfg.for_you.auto_review_at,
                "autoReviewCooldownHours": cfg.for_you.auto_review_cooldown.as_secs() / 3600,
                "autoReviewCommand": cfg.for_you.auto_review_command,
                "waitCommand": cfg.for_you.wait_command,
                "batchSettleSeconds": cfg.for_you.batch_settle.as_secs(),
                "batchMaxWaitSeconds": cfg.for_you.batch_max_wait.as_secs(),
                "reminders": cfg.for_you.reminders,
            }
        })
    }

    fn spawn_heartbeat(&self) {
        let weak = Arc::downgrade(&self.inner);
        let stop = self.inner.shutdown_abort.clone();
        std::thread::spawn(move || {
            loop {
                let wait_for = match weak.upgrade() {
                    Some(ref inner) => inner
                        .for_you
                        .next_imminent_wake_delay(clock::now_ms())
                        .map_or(HEARTBEAT_INTERVAL, |d| d.min(HEARTBEAT_INTERVAL).max(Duration::from_millis(50))),
                    None => return,
                };
                if stop.wait(wait_for) {
                    return;
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let host = ForYouHost { inner };
                let now = clock::now_ms();
                let expired_inbox = host.inbox().is_some_and(|inbox| inbox.has_expired(now));
                let expired_waits = host.inner.waits.expire_due() > 0;
                if host.inner.for_you.has_expired_snoozes() || host.inner.for_you.has_due_imminent_transition(now) || expired_inbox {
                    host.schedule_refresh();
                } else if expired_waits {
                    host.publish_state();
                } else {
                    host.publish_heartbeat();
                }
            }
        });
    }

    fn mark_refresh_dirty(&self) -> u64 {
        let mut f = self.inner.refresh.flight.lock().unwrap();
        f.dirty_gen += 1;
        f.dirty_gen
    }

    fn quick_debounce(&self) -> Duration {
        #[cfg(test)]
        if let Some(d) = self.inner.state.lock().unwrap().quick_debounce_override {
            return d;
        }
        REFRESH_DEBOUNCE
    }

    fn batch_windows(&self) -> (Duration, Duration) {
        #[cfg(test)]
        if let Some(pair) = self.inner.state.lock().unwrap().batch_override {
            return pair;
        }
        let cfg = self.inner.config.current();
        (cfg.for_you.batch_settle, cfg.for_you.batch_max_wait)
    }

    fn clear_pending_batch_if_caught_up(&self) {
        let caught_up = {
            let f = self.inner.refresh.flight.lock().unwrap();
            f.dirty_gen <= f.completed_dirty_gen
        };
        if caught_up {
            let mut b = self.inner.batcher.state.lock().unwrap();
            b.first_event_at = None;
            b.deadline = None;
            b.immediate = false;
            self.inner.batcher.wake.notify_all();
        }
    }

    /// Schedule a fast user-initiated refresh (600 ms coalesce) — never waits for the firehose batch window.
    pub fn schedule_refresh(&self) {
        self.enqueue_refresh(true);
    }

    /// Schedule a batched background firehose refresh: waits for a sliding quiet settle window
    /// (`forYou.batchSettleSeconds`, default 20 s) capped at `forYou.batchMaxWaitSeconds` (default 10 min)
    /// so bursts score in one decision-model batch instead of waking per message.
    pub fn schedule_batched_refresh(&self) {
        self.enqueue_refresh(false);
    }

    fn enqueue_refresh(&self, immediate: bool) {
        self.mark_refresh_dirty();
        if self.inner.state.lock().unwrap().shutting_down || self.inner.shutdown_abort.is_aborted() {
            return;
        }
        let now = Instant::now();
        let quick = self.quick_debounce();
        let (settle, max_wait) = self.batch_windows();
        let use_batch = !immediate && !settle.is_zero() && !max_wait.is_zero();

        let spawn_worker = {
            let mut b = self.inner.batcher.state.lock().unwrap();
            if use_batch {
                // If an immediate user-initiated refresh is already pending, keep its earlier deadline.
                if !b.immediate {
                    let first = *b.first_event_at.get_or_insert(now);
                    let cap = first + max_wait;
                    let candidate = (now + settle.min(max_wait)).min(cap);
                    b.deadline = Some(candidate);
                }
            } else {
                let target = now + quick;
                b.immediate = true;
                b.deadline = Some(b.deadline.map_or(target, |existing| existing.min(target)));
            }
            self.inner.batcher.wake.notify_all();
            if b.worker_active {
                false
            } else {
                b.worker_active = true;
                true
            }
        };
        if !spawn_worker {
            return;
        }

        let host = self.clone();
        std::thread::spawn(move || {
            loop {
                {
                    let mut b = host.inner.batcher.state.lock().unwrap();
                    loop {
                        if host.inner.state.lock().unwrap().shutting_down || host.inner.shutdown_abort.is_aborted() {
                            b.first_event_at = None;
                            b.deadline = None;
                            b.immediate = false;
                            b.worker_active = false;
                            return;
                        }
                        let Some(deadline) = b.deadline else {
                            b.first_event_at = None;
                            b.immediate = false;
                            b.worker_active = false;
                            return;
                        };
                        let now = Instant::now();
                        if now >= deadline {
                            b.first_event_at = None;
                            b.deadline = None;
                            b.immediate = false;
                            break;
                        }
                        let (guard, _) = host.inner.batcher.wake.wait_timeout(b, deadline.saturating_duration_since(now)).unwrap();
                        b = guard;
                    }
                }
                let want_dirty = {
                    let f = host.inner.refresh.flight.lock().unwrap();
                    (f.dirty_gen > f.completed_dirty_gen).then_some(f.dirty_gen)
                };
                if let Some(dirty) = want_dirty {
                    let _ = host.refresh_coalesced(&host.inner.shutdown_abort, Some(dirty), false);
                }
                let mut b = host.inner.batcher.state.lock().unwrap();
                if b.deadline.is_none() {
                    b.worker_active = false;
                    return;
                }
            }
        });
    }

    fn run_refresh_once(&self, abort: &Abort) -> Snapshot {
        let inbox_items = self.inbox().map_or_else(Vec::new, |inbox| {
            inbox.prune_expired(clock::now_ms());
            if let Some(runtime_dir) = self.inner.env.get("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from) {
                inbox.reconcile_messages_dir(&runtime_dir);
            }
            inbox.waiting().0
        });
        let cfg = self.inner.config.current();
        if !abort.is_aborted() {
            // Evaluate waits before ambient auto-actions so auto-archive cannot strip a newly arrived
            // watched item before its wait rule sees it.
            self.evaluate_and_fire_waits(&cfg, &inbox_items, abort);
        }
        let docs = self.documents_dir();
        let ctx = RefreshContext {
            documents: &docs,
            inbox_items: &inbox_items,
            sources: &cfg.sources,
            env: &self.inner.env,
            owner_home: &self.inner.owner_home,
            has_decision_model: self.deciding().is_some(),
        };
        let (snapshot, err) = self.inner.for_you.refresh_with_reminders(&ctx, cfg.for_you.reminders, &|req, a| self.decide_internal(req, a), abort);
        if let Some(error) = err {
            self.inner.logger.warn("for-you decision pass failed", json!({ "error": error }));
        }
        self.publish_state();
        self.dispatch_pending_immediate_alerts(abort);
        if !abort.is_aborted() {
            self.maybe_trigger_auto_review(&cfg);
        }
        snapshot
    }

    pub fn active_wait_count(&self) -> usize {
        self.inner.waits.active_count()
    }

    pub fn list_waits(&self, include_inactive: bool) -> Vec<WaitRule> {
        self.inner.waits.list(include_inactive)
    }

    pub fn add_wait(&self, req: CreateWait) -> Result<WaitRule> {
        let existing_fps: Vec<String> = if req.include_existing {
            Vec::new()
        } else {
            let inbox_items = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
            let cfg = self.inner.config.current();
            let docs = self.documents_dir();
            self.inner.for_you.current_candidates(&docs, cfg.for_you.reminders, &inbox_items).into_iter().map(|c| c.fingerprint).collect()
        };
        let include_existing = req.include_existing;
        let saved = self.inner.waits.add(req, &existing_fps)?;
        self.publish_state();
        if include_existing {
            self.schedule_refresh();
        }
        Ok(saved)
    }

    pub fn set_wait_cancelled(&self, id: &str, undo: bool) -> Result<WaitRule> {
        let updated = self.inner.waits.set_cancelled(id, undo)?;
        self.publish_state();
        if undo {
            self.schedule_refresh();
        }
        Ok(updated)
    }

    pub fn test_wait(&self, id: &str, abort: &Abort) -> Result<(WaitRule, String, usize, Vec<WaitTestMatch>)> {
        let inbox_items = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
        let cfg = self.inner.config.current();
        let docs = self.documents_dir();
        let candidates = self.inner.for_you.current_candidates(&docs, cfg.for_you.reminders, &inbox_items);
        self.inner.waits.test_rule(id, &candidates, &|req, a| self.decide_internal(req, a), abort).map_err(|msg| {
            if msg.ends_with("was not found.") {
                GhostError::new("not_found", msg, 404)
            } else if msg == crate::decision::NO_DECISION_MODEL {
                GhostError::new("no_decision_model", msg, 409)
            } else {
                GhostError::new("decision_failed", msg, 502)
            }
        })
    }

    fn resolve_wait_agent_command(&self, cfg: &crate::config::ConfigFile, agent: Option<&str>, model: Option<&str>) -> Option<Vec<String>> {
        if let Some(named) = agent {
            return named_agent_wait_argv_with_model(named, model);
        }
        if let Some(cmd) = cfg.for_you.wait_command.as_ref().filter(|cmd| !cmd.is_empty()) {
            let mut out = cmd.clone();
            if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty())
                && !out.iter().any(|w| w.contains("{model}") || w == "--model" || w == "-m")
            {
                let bin = Path::new(&out[0]).file_name().and_then(|s| s.to_str()).unwrap_or("");
                if matches!(bin, "agy" | "claude") {
                    let insert_at = out.iter().position(|w| w == "-p" || w == "--print").unwrap_or(1);
                    out.insert(insert_at, m.to_string());
                    out.insert(insert_at, "--model".to_string());
                } else if bin == "codex" {
                    let insert_at = if out.get(1).map(String::as_str) == Some("exec") { 2 } else { 1 };
                    out.insert(insert_at, m.to_string());
                    out.insert(insert_at, "--model".to_string());
                }
            }
            return Some(out);
        }
        for bin in ["agy", "claude", "codex", "ghost"] {
            if self.inner.which_cache.resolve(bin, &self.inner.env).is_some()
                && let Some(argv) = named_agent_wait_argv_with_model(bin, model)
            {
                return Some(argv);
            }
        }
        cfg.for_you.auto_review_command.as_ref().filter(|cmd| !cmd.is_empty()).cloned()
    }

    fn evaluate_and_fire_waits(&self, cfg: &crate::config::ConfigFile, inbox_items: &[crate::inbox::Item], abort: &Abort) {
        if self.inner.waits.active_count() == 0 || self.deciding().is_none() || self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        let docs = self.documents_dir();
        let candidates = self.inner.for_you.current_candidates(&docs, cfg.for_you.reminders, inbox_items);
        let outcome = self.inner.waits.evaluate_active(&candidates, &|req, a| self.decide_internal(req, a), abort);
        if !outcome.audit_entries.is_empty() {
            self.inner.for_you.record_audit_entries(outcome.audit_entries);
        }
        for fire in outcome.fires {
            self.spawn_wait_fire(fire, cfg);
        }
    }

    fn spawn_wait_fire(&self, fire: PendingFire, cfg: &crate::config::ConfigFile) {
        let argv = if let Some(cmd) = fire.rule.command.as_deref() {
            build_wait_command_argv(cmd, &fire.rule, &fire.item, None)
        } else {
            let prompt = build_wait_agent_prompt(&fire.rule, &fire.item);
            let Some(template) = self.resolve_wait_agent_command(cfg, fire.rule.agent.as_deref(), fire.rule.model.as_deref()) else {
                let err = "No headless agent harness found (install agy, claude, codex, or ghost, or set forYou.waitCommand).".to_string();
                self.inner.waits.finish_fire(&fire.rule.id, None, Some(err.clone()));
                self.post_wait_card(
                    &fire.rule.id,
                    &format!("Wait failed: {}", fire.rule.id),
                    &err,
                    fire.item.url.clone(),
                    fire.item.open.clone(),
                    false,
                );
                return;
            };
            build_wait_command_argv(&template, &fire.rule, &fire.item, Some(&prompt))
        };

        let cwd = match fire.rule.cwd.as_deref() {
            Some(raw) => crate::xdg::expand_home(raw, &self.inner.owner_home),
            None => self.inner.owner_home.clone(),
        };
        if !cwd.is_dir() {
            let err = format!("Working directory does not exist: {}", cwd.display());
            self.inner.waits.finish_fire(&fire.rule.id, None, Some(err.clone()));
            self.post_wait_card(&fire.rule.id, &format!("Wait failed: {}", fire.rule.id), &err, fire.item.url.clone(), fire.item.open.clone(), false);
            return;
        }

        self.inner.logger.info(
            "wait rule triggered",
            json!({
                "id": fire.rule.id,
                "source": fire.item.source,
                "itemId": fire.item.id,
                "confidence": fire.confidence,
                "falseTriggerRisk": fire.risk,
                "command": argv.first(),
                "cwd": cwd.display().to_string(),
            }),
        );
        self.post_wait_card(
            &fire.rule.id,
            &format!("Wait triggered: {}", fire.rule.id),
            &format!("Matched {} ({:.0}%): {}", fire.item.source, fire.confidence * 100.0, fire.item.title),
            fire.item.url.clone(),
            fire.item.open.clone(),
            false,
        );

        let host = self.clone();
        let rule_id = fire.rule.id.clone();
        let matched_item_id = fire.item.id.clone();
        let matched_title = fire.item.title.clone();
        let matched_url = fire.item.url.clone();
        let matched_open = fire.item.open.clone();
        let spawned = std::thread::Builder::new().name(format!("for-you-wait-{rule_id}")).spawn(move || {
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let mut last_stdout = String::new();
            let exit = crate::process::run_process(
                crate::process::ProcessOptions {
                    argv: &argv_refs,
                    cwd: &cwd,
                    env: &host.inner.env,
                    abort: &host.inner.shutdown_abort,
                    timeout: Some(WAIT_RUN_TIMEOUT),
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |line| {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        last_stdout = clean_line(trimmed, 180);
                    }
                },
            );
            if host.inner.shutdown_abort.is_aborted() {
                return;
            }
            let succeeded = !exit.timed_out && exit.spawn_error.is_none() && exit.signal.is_none() && exit.code == Some(0);
            let err = if succeeded {
                None
            } else if exit.timed_out {
                Some(format!("Timed out after {} s.", WAIT_RUN_TIMEOUT.as_secs()))
            } else if let Some(se) = exit.spawn_error {
                Some(format!("Failed to launch {}: {se}", argv.first().map(String::as_str).unwrap_or("command")))
            } else if let Some(sig) = exit.signal {
                Some(format!("Killed by signal {sig}."))
            } else {
                let tail = clean_line(exit.stderr.trim(), 160);
                if tail.is_empty() {
                    Some(format!("Exited with status {}.", exit.code.unwrap_or(1)))
                } else {
                    Some(format!("Exited {}: {tail}", exit.code.unwrap_or(1)))
                }
            };
            host.inner.waits.finish_fire(&rule_id, exit.code, err.clone());
            host.publish_state();
            if let Some(error) = err {
                host.inner.logger.warn("wait rule command failed", json!({ "id": rule_id, "error": error }));
                host.post_wait_card(&rule_id, &format!("Wait failed: {rule_id}"), &error, matched_url, matched_open, true);
            } else {
                let _ = host.inner.for_you.complete(&matched_item_id, &host.documents_dir());
                let snippet = if last_stdout.is_empty() { format!("Completed after: {matched_title}") } else { last_stdout };
                host.inner.logger.info("wait rule completed", json!({ "id": rule_id, "matched": matched_title }));
                host.post_wait_card(&rule_id, &format!("Wait done: {rule_id}"), &snippet, matched_url, matched_open, true);
            }
        });
        if let Err(err) = spawned {
            let msg = format!("Failed to spawn wait runner thread: {err}");
            self.inner.waits.finish_fire(&fire.rule.id, None, Some(msg.clone()));
            self.post_wait_card(&fire.rule.id, &format!("Wait failed: {}", fire.rule.id), &msg, fire.item.url, fire.item.open, false);
        }
    }

    fn post_wait_card(&self, rule_id: &str, title: &str, snippet: &str, url: Option<String>, open: Option<OpenTarget>, schedule_refresh: bool) {
        let card_id = if rule_id.starts_with("wait:") { rule_id.to_string() } else { format!("wait:{rule_id}") };
        let _ = self.inner.for_you.post_item(PostedItem {
            id: card_id,
            kind: "worker".to_string(),
            source: "wait".to_string(),
            title: clean_line(title, crate::for_you::MAX_TITLE),
            from: "for-you wait".to_string(),
            snippet: clean_line(snippet, crate::for_you::MAX_SNIPPET),
            at: clock::now_ms(),
            url,
            open,
        });
        if schedule_refresh {
            self.schedule_refresh();
        }
    }

    const GHOST_STATE_MAX_AGE_SECS: u64 = 120;

    fn ghost_state_ready(text: &str, now_secs: i64) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(text) else { return false };
        val.get("at").and_then(Value::as_i64).is_some_and(|at| now_secs.abs_diff(at) <= Self::GHOST_STATE_MAX_AGE_SECS)
            && val.get("model").is_some_and(Value::is_object)
    }

    fn ghost_remote_configured(text: &str) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(text) else { return false };
        val.get("ghost").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
    }

    /// True when Ghost can handle a turn: either local `ghostd` has a fresh `state.json`
    /// with an active model object, or `ghost/config.json` names a remote Ghost host.
    fn ghost_available(&self) -> bool {
        let state_path = self
            .inner
            .env
            .get("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::xdg::base_dir(&self.inner.env, crate::xdg::Base::State, &self.inner.owner_home))
            .join("ghost")
            .join("state.json");
        let now_secs = crate::clock::now_ms() / 1000;
        if let Ok(Some(text)) = crate::private_file::read_text(&state_path)
            && Self::ghost_state_ready(&text, now_secs)
        {
            return true;
        }
        let cfg_path = crate::xdg::base_dir(&self.inner.env, crate::xdg::Base::Config, &self.inner.owner_home).join("ghost").join("config.json");
        crate::private_file::read_text(&cfg_path).ok().flatten().is_some_and(|text| Self::ghost_remote_configured(&text))
    }

    /// Resolve the interactive agent command exposed to the minimalist bar UI (`agentCommand`).
    /// Honors explicit `agentCommand` first; otherwise prefers `ghost-bar` when Ghost is
    /// available and falls back to `xdg-terminal-exec` (`agy`, `claude`, `codex`) or `ghost-bar`.
    fn resolve_interactive_agent_command(&self, cfg: &crate::config::ConfigFile, ghost_ready: bool) -> Option<Vec<String>> {
        if let Some(cmd) = cfg.agent_command.as_ref().filter(|cmd| !cmd.is_empty()) {
            return Some(cmd.clone());
        }
        if ghost_ready && self.inner.which_cache.resolve("ghost-bar", &self.inner.env).is_some() {
            return Some(vec!["ghost-bar".into(), "--prefill".into(), "{prompt}".into()]);
        }
        if self.inner.which_cache.resolve("xdg-terminal-exec", &self.inner.env).is_some() {
            if self.inner.which_cache.resolve("agy", &self.inner.env).is_some() {
                return Some(vec!["xdg-terminal-exec".into(), "agy".into(), "-i".into(), "{prompt}".into()]);
            }
            if self.inner.which_cache.resolve("claude", &self.inner.env).is_some() {
                return Some(vec!["xdg-terminal-exec".into(), "claude".into(), "{prompt}".into()]);
            }
            if self.inner.which_cache.resolve("codex", &self.inner.env).is_some() {
                return Some(vec!["xdg-terminal-exec".into(), "codex".into(), "{prompt}".into()]);
            }
        }
        self.inner.which_cache.resolve("ghost-bar", &self.inner.env).map(|_| vec!["ghost-bar".into(), "--prefill".into(), "{prompt}".into()])
    }

    /// Resolve the bar widget's **Handle all** command (`handleAllCommand`).
    /// Honors explicit `forYou.autoReviewCommand`, then explicit `agentCommand`, then
    /// `ghost say --aside -q -- {prompt}` when Ghost is available, else falls back to `agentCommand`.
    fn resolve_handle_all_command(
        &self,
        cfg: &crate::config::ConfigFile,
        ghost_ready: bool,
        agent_command: Option<&[String]>,
    ) -> Option<Vec<String>> {
        if let Some(cmd) = cfg.for_you.auto_review_command.as_ref().filter(|cmd| !cmd.is_empty()) {
            return Some(cmd.clone());
        }
        if let Some(cmd) = cfg.agent_command.as_ref().filter(|cmd| !cmd.is_empty()) {
            return Some(cmd.clone());
        }
        if ghost_ready && self.inner.which_cache.resolve("ghost", &self.inner.env).is_some() {
            return Some(vec!["ghost".into(), "say".into(), "--aside".into(), "-q".into(), "--".into(), "{prompt}".into()]);
        }
        agent_command.map(ToOwned::to_owned)
    }

    /// Resolve the unattended background command for `forYou.autoReviewAt`.
    /// Harness-agnostic: requires explicit `forYou.autoReviewCommand` (or `agentCommand`) and
    /// never silently assumes a specific agent binary.
    fn resolve_auto_review_command(&self, cfg: &crate::config::ConfigFile) -> Option<Vec<String>> {
        if let Some(cmd) = cfg.for_you.auto_review_command.as_ref().filter(|cmd| !cmd.is_empty()) {
            return Some(cmd.clone());
        }
        cfg.agent_command.as_ref().filter(|cmd| !cmd.is_empty()).cloned()
    }

    fn auto_review_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.inner.state.lock().unwrap().auto_review_timeout {
            return timeout;
        }
        AUTO_REVIEW_TIMEOUT
    }

    /// Launch `forYou.autoReviewCommand` (or `agentCommand`) on a background thread when
    /// `forYou.autoReviewAt` is configured and at least that many decision-filtered items wait with
    /// at least one unreviewed/changed item. Rolls back the claim via `unclaim_auto_review` only on
    /// launch/execution failure (never on wait timeout, where an interactive agent may still be
    /// running or awaiting owner approval).
    fn maybe_trigger_auto_review(&self, cfg: &crate::config::ConfigFile) {
        let Some(threshold) = cfg.for_you.auto_review_at else {
            return;
        };
        let Some(template) = self.resolve_auto_review_command(cfg) else {
            return;
        };
        {
            let state = self.inner.state.lock().unwrap();
            if state.shutting_down || state.auto_review_in_flight {
                return;
            }
        }
        let Some(claim) = self.inner.for_you.claim_auto_review(threshold, cfg.for_you.auto_review_cooldown) else {
            return;
        };
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.shutting_down || state.auto_review_in_flight {
                drop(state);
                self.inner.for_you.unclaim_auto_review(claim);
                return;
            }
            state.auto_review_in_flight = true;
        }
        let prompt = format!(
            "For you has {} items waiting: run `for-you --refresh --json` and walk through them one by one (follow the `for-you` skill).",
            claim.count
        );
        let argv = build_auto_review_argv(&template, &prompt);
        self.inner.logger.info(
            "auto-review triggered for waiting For you items",
            json!({ "count": claim.count, "newCount": claim.new_count, "threshold": threshold, "command": argv.first() }),
        );
        let host = self.clone();
        let claim_slot = Arc::new(Mutex::new(Some(claim)));
        let worker_claim = claim_slot.clone();
        let spawned = std::thread::Builder::new().name("for-you-auto-review".into()).spawn(move || {
            struct InFlightGuard(ForYouHost);
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    self.0.inner.state.lock().unwrap().auto_review_in_flight = false;
                }
            }
            let _guard = InFlightGuard(host.clone());
            let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let timeout = host.auto_review_timeout();
            let exit = crate::process::run_process(
                crate::process::ProcessOptions {
                    argv: &argv_refs,
                    cwd: &host.inner.owner_home,
                    env: &host.inner.env,
                    abort: &host.inner.shutdown_abort,
                    timeout: Some(timeout),
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |_| {},
            );
            if host.inner.shutdown_abort.is_aborted() {
                return;
            }
            if exit.timed_out {
                host.inner.logger.info(
                    "auto-review command still running at wait timeout; keeping claim",
                    json!({ "command": argv.first(), "timeoutSecs": timeout.as_secs() }),
                );
                return;
            }
            let succeeded = exit.spawn_error.is_none() && exit.signal.is_none() && exit.code == Some(0);
            if !succeeded {
                let rolled_back = worker_claim.lock().unwrap().take().is_some_and(|claim| host.inner.for_you.unclaim_auto_review(claim));
                let message = if rolled_back {
                    "auto-review command failed; claim rolled back"
                } else {
                    "auto-review command failed after review started; keeping claim"
                };
                host.inner.logger.warn(
                    message,
                    json!({
                        "command": argv.first(),
                        "code": exit.code,
                        "signal": exit.signal,
                        "timedOut": exit.timed_out,
                        "spawnError": exit.spawn_error,
                        "stderr": exit.stderr.trim(),
                    }),
                );
            }
        });
        if let Err(err) = spawned {
            self.inner.state.lock().unwrap().auto_review_in_flight = false;
            if let Some(claim) = claim_slot.lock().unwrap().take() {
                self.inner.for_you.unclaim_auto_review(claim);
            }
            self.inner.logger.warn("failed to spawn auto-review worker thread", json!({ "error": err.to_string() }));
        }
    }

    /// Serialize all `refresh_cached()` callers (background worker and sync routes) behind one
    /// coalescer: concurrent callers join a single in-flight pass, and mid-flight invalidations
    /// coalesce into at most one trailing pass covering all mutations.
    fn refresh_coalesced(&self, abort: &Abort, min_dirty: Option<u64>, force_if_idle: bool) -> Snapshot {
        struct FlightGuard<'a> {
            coalescer: &'a RefreshCoalescer,
            completed: bool,
        }
        impl Drop for FlightGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    let mut f = self.coalescer.flight.lock().unwrap();
                    f.in_flight = false;
                    self.coalescer.done.notify_all();
                }
            }
        }

        let wake_inner = self.inner.clone();
        let _abort_wake = abort.on_abort(move || {
            let _lock = wake_inner.refresh.flight.lock().unwrap();
            wake_inner.refresh.done.notify_all();
        });
        let mut wait_target_pass: Option<u64> = None;
        loop {
            let run_dirty = {
                let mut f = self.inner.refresh.flight.lock().unwrap();
                if abort.is_aborted() {
                    return self.inner.for_you.snapshot();
                }
                if let Some(target_pass) = wait_target_pass
                    && f.completed_passes >= target_pass
                    && min_dirty.is_none_or(|req| f.completed_dirty_gen >= req)
                    && let Some(snap) = &f.last_snapshot
                {
                    return snap.clone();
                }
                if !f.in_flight
                    && !force_if_idle
                    && let Some(req) = min_dirty
                    && f.completed_dirty_gen >= req
                    && let Some(snap) = &f.last_snapshot
                {
                    return snap.clone();
                }
                if f.in_flight {
                    let in_flight_covers_me = match min_dirty {
                        Some(req) => f.started_dirty_gen >= req,
                        None => f.started_dirty_gen >= f.dirty_gen,
                    };
                    if in_flight_covers_me {
                        wait_target_pass.get_or_insert(f.completed_passes + 1);
                    }
                    let _unused = self.inner.refresh.done.wait(f).unwrap();
                    continue;
                }
                f.in_flight = true;
                let dirty = f.dirty_gen;
                f.started_dirty_gen = dirty;
                dirty
            };

            let mut guard = FlightGuard { coalescer: &self.inner.refresh, completed: false };
            let snapshot = self.run_refresh_once(abort);
            let mut f = self.inner.refresh.flight.lock().unwrap();
            f.in_flight = false;
            guard.completed = true;
            if !abort.is_aborted() {
                f.completed_passes += 1;
                f.completed_dirty_gen = f.completed_dirty_gen.max(run_dirty);
                f.last_snapshot = Some(snapshot.clone());
            }
            let need_trailing = !abort.is_aborted() && min_dirty.is_some_and(|req| f.completed_dirty_gen < req);
            self.inner.refresh.done.notify_all();
            drop(f);
            if !abort.is_aborted() {
                self.clear_pending_batch_if_caught_up();
            }
            if !need_trailing {
                return snapshot;
            }
        }
    }

    fn refresh_cached(&self, abort: &Abort) -> Snapshot {
        self.refresh_coalesced(abort, None, true)
    }

    fn refresh_cached_dirty(&self, abort: &Abort) -> Snapshot {
        let req = self.mark_refresh_dirty();
        self.refresh_coalesced(abort, Some(req), false)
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
        let _ = self.refresh_cached_dirty(&Abort::new());
        saved
    }

    pub fn dismiss_for_you(&self, id: &str, undo: bool) -> bool {
        let changed = self.inner.for_you.dismiss(id, undo);
        if undo && changed {
            let _ = self.refresh_cached_dirty(&Abort::new());
        } else {
            self.publish_state();
        }
        changed
    }

    pub fn snooze_for_you(&self, id: &str, hours: f64, undo: bool) -> (bool, Option<i64>) {
        if undo {
            let changed = self.inner.for_you.snooze(id, None);
            if changed {
                let _ = self.refresh_cached_dirty(&Abort::new());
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
                let _ = self.refresh_cached_dirty(&Abort::new());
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

    pub fn decision_overrides(&self) -> Vec<crate::for_you::DecisionOverride> {
        self.inner.for_you.decision_overrides()
    }

    pub fn handle_for_you(&self, id: &str) -> Result<ActionEntry> {
        let entry = self.inner.for_you.record_handled(id).map_err(|err| match err {
            crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
            crate::for_you::ActError::Unconfigured(msg) => GhostError::new("action_unconfigured", msg, 409),
            crate::for_you::ActError::Failed(msg) => GhostError::internal(msg),
        })?;
        self.publish_state();
        Ok(entry)
    }

    pub fn mark_for_you_urgency(&self, id: &str, urgent: bool) -> Result<ActionEntry> {
        let entry = self.inner.for_you.record_urgency(id, urgent).map_err(|err| match err {
            crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
            crate::for_you::ActError::Unconfigured(msg) => GhostError::new("action_unconfigured", msg, 409),
            crate::for_you::ActError::Failed(msg) => GhostError::internal(msg),
        })?;
        self.publish_state();
        if urgent {
            self.dispatch_pending_immediate_alerts(&Abort::new());
        }
        Ok(entry)
    }

    #[cfg(test)]
    pub fn dispatched_immediate_alerts(&self) -> Vec<ImmediateAlert> {
        self.inner.state.lock().unwrap().dispatched_immediate.clone()
    }

    fn dispatch_pending_immediate_alerts(&self, abort: &Abort) {
        let alerts = self.inner.for_you.take_pending_immediate_alerts();
        if alerts.is_empty() || abort.is_aborted() || self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        #[cfg(test)]
        {
            self.inner.state.lock().unwrap().dispatched_immediate.extend(alerts.iter().cloned());
        }
        for alert in &alerts {
            self.ping_ghost_immediate_best_effort(alert, abort);
            self.send_desktop_immediate_fallback(alert, abort);
        }
    }

    fn ghost_api_token_path(&self) -> PathBuf {
        if let Some(explicit) = crate::env::var(&self.inner.env, "GHOST_API_TOKEN_FILE").map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(explicit);
        }
        crate::xdg::base_dir(&self.inner.env, crate::xdg::Base::State, &self.inner.owner_home).join("ghost").join("api-token")
    }

    fn ghost_loopback_port(&self) -> Option<u16> {
        let explicit = crate::env::var(&self.inner.env, "GHOST_PORT").and_then(|s| s.trim().parse::<u16>().ok()).filter(|&p| p > 0);
        if cfg!(test) { explicit } else { Some(explicit.unwrap_or(7717)) }
    }

    fn ping_ghost_immediate_best_effort(&self, alert: &ImmediateAlert, abort: &Abort) {
        let Some(port) = self.ghost_loopback_port() else { return };
        let token_path = self.ghost_api_token_path();
        let Ok(Some(token)) = crate::token::read_api_token(&token_path) else { return };
        let payload = json!({
            "id": alert.id,
            "source": alert.source,
            "kind": alert.kind,
            "from": alert.from,
            "title": alert.title,
            "line": alert.line,
            "due": alert.due,
            "startsInMinutes": alert.starts_in_minutes,
        });
        let Ok(body) = serde_json::to_vec(&payload) else { return };
        let auth = format!("Bearer {token}");
        let headers = [("authorization", auth.as_str()), ("content-type", "application/json"), ("accept", "application/json")];
        let _ = crate::http::send(crate::http::ClientRequest {
            address: crate::http::Address::Socket(std::net::SocketAddr::from(([127, 0, 0, 1], port))),
            method: "POST",
            target: "/api/for-you/immediate",
            headers: &headers,
            body: Some(&body),
            timeout: Some(Duration::from_millis(1_500)),
            abort: Some(abort),
        });
    }

    fn send_desktop_immediate_fallback(&self, alert: &ImmediateAlert, abort: &Abort) {
        if !should_send_desktop_notification(&self.inner.env, cfg!(test), quickshell_process_active()) {
            return;
        }
        let Some(notify_bin) = self.inner.which_cache.resolve("notify-send", &self.inner.env) else {
            return;
        };
        let prog = notify_bin.to_string_lossy().into_owned();
        let heading =
            if alert.from.is_empty() { format!("{} · {}", alert.title, alert.source) } else { format!("{} · {}", alert.from, alert.source) };
        let body = if alert.from.is_empty() { alert.line.clone() } else { format!("{}\n{}", alert.title, alert.line) };
        let argv = [prog.as_str(), "-u", "critical", "-a", "For you", "--", heading.as_str(), body.as_str()];
        let _ = crate::process::run_process(
            crate::process::ProcessOptions {
                argv: &argv,
                cwd: &self.inner.owner_home,
                env: &self.inner.env,
                abort,
                timeout: Some(Duration::from_secs(5)),
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |_| {},
        );
    }

    pub fn clear_decision_audit(&self) -> usize {
        self.inner.for_you.clear_decision_audit()
    }

    pub fn act_for_you(&self, id: &str, action: &str, abort: &Abort) -> Result<ActionEntry> {
        let cfg = self.inner.config.current();
        let prior = self.inner.for_you.polled_candidate(id);
        let entry = match self.inner.for_you.act(id, action, &cfg.sources, &self.inner.env, &self.inner.owner_home, abort) {
            Ok(entry) => entry,
            Err(crate::for_you::ActError::Failed(msg)) => {
                if let Some(prev) = prior
                    && let Some(control) = self.poll_control()
                    && control.refresh_source(&prev.source, abort, Duration::from_secs(30))
                {
                    let _ = self.refresh_cached_dirty(abort);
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
        let cfg = self.inner.config.current();
        let entry = self.inner.for_you.undo(action_id, &self.documents_dir(), &cfg.sources, &self.inner.env, &self.inner.owner_home, abort).map_err(
            |err| match err {
                crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
                crate::for_you::ActError::Unconfigured(msg) => GhostError::new("undo_unavailable", msg, 409),
                crate::for_you::ActError::Failed(msg) => GhostError::new("action_failed", msg, 502),
            },
        )?;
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
        let cfg = self.inner.config.current();
        let curated = self.inner.for_you.select_for_turn(
            prompt,
            &self.documents_dir(),
            cfg.for_you.reminders,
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

    fn runtime_dir(&self) -> Option<PathBuf> {
        if let Some(runtime) = self.inner.env.get("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
            return Some(Path::new(runtime).join("for-you"));
        }
        #[cfg(target_os = "macos")]
        {
            Some(crate::xdg::base_dir(&self.inner.env, crate::xdg::Base::State, &self.inner.owner_home).join("for-you"))
        }
        #[cfg(not(target_os = "macos"))]
        None
    }

    fn state_path(&self) -> Option<PathBuf> {
        Some(self.runtime_dir()?.join("state.json"))
    }

    fn feed_path(&self) -> Option<PathBuf> {
        Some(self.runtime_dir()?.join("feed.json"))
    }

    fn write_runtime_files(&self, include_feed: bool) {
        let Some(state_path) = self.state_path() else { return };
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        let cfg = self.inner.config.current();
        let ghost_ready = self.ghost_available();
        let agent_command = self.resolve_interactive_agent_command(&cfg, ghost_ready);
        let handle_all_command = self.resolve_handle_all_command(&cfg, ghost_ready, agent_command.as_deref());
        let snapshot = include_feed.then(|| self.inner.for_you.snapshot());
        let active_waits = include_feed.then(|| self.inner.waits.list(false));
        let for_you_count = snapshot.as_ref().map_or_else(|| self.inner.for_you.count(), |s| s.items.len());
        let waits_count = active_waits.as_ref().map_or_else(|| self.inner.waits.active_count(), Vec::len);
        let feed_body = match (snapshot.as_ref(), active_waits.as_deref()) {
            (Some(snap), Some(waits)) => Some(render_feed_json(snap, waits)),
            _ => None,
        };
        let (immediate_count, immediate_alert_id) = self.inner.for_you.immediate_status();
        let said = json!({
            "at": clock::now_ms() / 1000,
            "decisionModel": model_json(self.deciding()),
            "forYou": for_you_count,
            "immediate": immediate_count,
            "immediateAlertId": immediate_alert_id,
            "inbox": self.inbox().map_or(0, |inbox| inbox.count()),
            "waits": waits_count,
            "failing": self.inbox().map(|inbox| inbox.failing().into_keys().collect::<Vec<_>>()).unwrap_or_default(),
            "agentCommand": agent_command,
            "handleAllCommand": handle_all_command,
        });
        let mut files = self.inner.state_file.lock().unwrap();
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        if let Some(dir) = state_path.parent() {
            let _ = crate::private_file::ensure_private_dir(dir);
        }
        let _ = crate::private_file::write_json_atomic(&state_path, &said);
        if let (Some(rendered), Some(feed_path)) = (feed_body, self.feed_path())
            && files.last_feed_json.as_deref() != Some(rendered.as_str())
            && crate::private_file::write_text_atomic(&feed_path, &rendered).is_ok()
        {
            files.last_feed_json = Some(rendered);
        }
    }

    fn publish_state(&self) {
        self.write_runtime_files(true);
    }

    /// 30 s liveness heartbeat: updates only `state.json` (never touches `feed.json`).
    fn publish_heartbeat(&self) {
        self.write_runtime_files(false);
    }

    pub fn shutdown(&self) {
        self.inner.state.lock().unwrap().shutting_down = true;
        self.inner.shutdown_abort.abort();
        self.inner.batcher.wake.notify_all();
        self.inner.for_you.shutdown();
        let mut files = self.inner.state_file.lock().unwrap();
        files.last_feed_json = None;
        if let Some(path) = self.state_path() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.feed_path() {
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
                        "archive": ["/bin/sh", "-c", "exit 0"],
                        "undo_archive": ["/bin/sh", "-c", "exit 0"]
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

    #[test]
    fn refresh_coalescer_serializes_concurrent_callers_and_coalesces_mid_flight_dirty() {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!("for-you-host-coalesce-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();

        let decide_calls = Arc::new(AtomicUsize::new(0));
        let in_decide = Arc::new(AtomicUsize::new(0));
        let max_parallel = Arc::new(AtomicUsize::new(0));
        let scored_titles = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_srv = decide_calls.clone();
        let in_srv = in_decide.clone();
        let max_srv = max_parallel.clone();
        let titles_srv = scored_titles.clone();

        let mock = crate::http::Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.path == "/v1/models" {
                res.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "name": "Ghost Decision",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192 }
                        }]
                    }),
                );
                return;
            }
            if req.path == "/v1/systemone" {
                let raw = req.read_optional_body(1024 * 1024).unwrap_or_default();
                let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                let title = parsed["state"]["title"].as_str().unwrap_or_default().to_string();
                let active = in_srv.fetch_add(1, Ordering::SeqCst) + 1;
                max_srv.fetch_max(active, Ordering::SeqCst);
                calls_srv.fetch_add(1, Ordering::SeqCst);
                titles_srv.lock().unwrap().push(title);
                std::thread::sleep(Duration::from_millis(120));
                in_srv.fetch_sub(1, Ordering::SeqCst);
                res.json(
                    200,
                    &json!({
                        "answers": {
                            "needs_attention": { "type": "noul", "noul": 0.92 },
                            "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.91 }, "confidence": 0.91 },
                            "auto_clear": { "type": "noul", "noul": 0.01 },
                            "loss_risk": { "type": "noul", "noul": 0.95 },
                            "block_sender": { "type": "noul", "noul": 0.01 },
                            "priority": { "type": "score", "score": 3.0, "confidence": 0.9 }
                        }
                    }),
                );
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        // Seed 1 unscored item and launch 5 concurrent refresh_for_you() calls -> must execute ONLY 1 pass & 1 decision call!
        host.for_you_store().post_item(PostedItem {
            id: "worker:c0".into(),
            kind: "worker".into(),
            source: "ci".into(),
            title: "Initial build".into(),
            from: String::new(),
            snippet: String::new(),
            at: clock::now_ms(),
            url: None,
            open: None,
        });
        let barrier = Arc::new(Barrier::new(5));
        let mut joins = Vec::new();
        for _ in 0..5 {
            let h = host.clone();
            let b = barrier.clone();
            joins.push(std::thread::spawn(move || {
                b.wait();
                h.refresh_for_you(&Abort::new())
            }));
        }
        for j in joins {
            let snap = j.join().unwrap();
            assert!(snap.items.iter().any(|i| i.id == "worker:c0" && i.scored));
        }
        assert_eq!(host.inner.refresh.flight.lock().unwrap().completed_passes, 1, "5 concurrent refreshes must share 1 pass");
        assert_eq!(decide_calls.load(Ordering::SeqCst), 1, "5 concurrent refreshes must make only 1 decision call");
        assert_eq!(max_parallel.load(Ordering::SeqCst), 1, "decision passes must never overlap");

        // Now start a slow refresh with a new item, and post 3 more items mid-flight:
        // must coalesce into 1 initial pass + 1 trailing pass covering all 3 mid-flight mutations, with zero duplicate scoring!
        host.for_you_store().post_item(PostedItem {
            id: "worker:lead".into(),
            kind: "worker".into(),
            source: "ci".into(),
            title: "Lead item".into(),
            from: String::new(),
            snippet: String::new(),
            at: clock::now_ms(),
            url: None,
            open: None,
        });
        let passes_before = host.inner.refresh.flight.lock().unwrap().completed_passes;
        let h_lead = host.clone();
        let lead = std::thread::spawn(move || h_lead.refresh_for_you(&Abort::new()));
        // Wait until the lead pass is actively inside the mock decision call.
        for _ in 0..100 {
            if in_decide.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut mid_joins = Vec::new();
        for k in 1..=3 {
            let h = host.clone();
            mid_joins.push(std::thread::spawn(move || {
                h.post_for_you(PostedItem {
                    id: format!("worker:mid{k}"),
                    kind: "worker".into(),
                    source: "ci".into(),
                    title: format!("Mid item {k}"),
                    from: String::new(),
                    snippet: String::new(),
                    at: clock::now_ms() + k as i64,
                    url: None,
                    open: None,
                })
            }));
        }
        lead.join().unwrap();
        for j in mid_joins {
            j.join().unwrap();
        }
        let passes_run = host.inner.refresh.flight.lock().unwrap().completed_passes - passes_before;
        assert_eq!(passes_run, 2, "expected 1 lead pass + 1 coalesced trailing pass for 3 mid-flight posts, got {passes_run}");
        assert_eq!(max_parallel.load(Ordering::SeqCst), 1);
        let titles = scored_titles.lock().unwrap().clone();
        let unique: std::collections::HashSet<&str> = titles.iter().map(String::as_str).collect();
        assert_eq!(titles.len(), unique.len(), "no item should ever be scored twice: {titles:?}");
        let final_snap = host.for_you(false, &Abort::new());
        for id in ["worker:lead", "worker:mid1", "worker:mid2", "worker:mid3"] {
            assert!(final_snap.items.iter().any(|i| i.id == id), "missing {id} in final snapshot");
        }

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn feed_json_publishes_mode_0600_skips_heartbeat_rewrites_and_updates_on_mutations() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = std::env::temp_dir().join(format!("for-you-host-feed-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        let state_path = dir.join("runtime/for-you/state.json");
        let feed_path = dir.join("runtime/for-you/feed.json");
        let feed_meta_0 = std::fs::metadata(&feed_path).expect("feed.json created at startup");
        assert_eq!(feed_meta_0.permissions().mode() & 0o777, 0o600);
        let initial_feed: Value = serde_json::from_str(&std::fs::read_to_string(&feed_path).unwrap()).unwrap();
        assert_eq!(initial_feed["total"], 0);
        assert_eq!(initial_feed["items"].as_array().unwrap().len(), 0);
        assert_eq!(initial_feed["recentActions"].as_array().unwrap().len(), 0);

        // Heartbeat updates state.json without rewriting feed.json (identical inode + mtime_nsec).
        let state_ino_before = std::fs::metadata(&state_path).unwrap().ino();
        let feed_stamp_before = (feed_meta_0.ino(), feed_meta_0.mtime(), feed_meta_0.mtime_nsec());
        host.publish_heartbeat();
        let state_ino_after = std::fs::metadata(&state_path).unwrap().ino();
        let feed_meta_after = std::fs::metadata(&feed_path).unwrap();
        let feed_stamp_after = (feed_meta_after.ino(), feed_meta_after.mtime(), feed_meta_after.mtime_nsec());
        assert_ne!(state_ino_before, state_ino_after, "heartbeat should atomically update state.json");
        assert_eq!(feed_stamp_before, feed_stamp_after, "heartbeat must NOT rewrite feed.json");

        // Even calling publish_state() when snapshot/actions did not change skips rewriting feed.json.
        host.publish_state();
        let feed_meta_unchanged = std::fs::metadata(&feed_path).unwrap();
        assert_eq!(feed_stamp_before, (feed_meta_unchanged.ino(), feed_meta_unchanged.mtime(), feed_meta_unchanged.mtime_nsec()));

        // Posting 14 items updates feed.json with top 12 items + total = 14.
        let now = clock::now_ms();
        for i in 0..14 {
            host.post_for_you(PostedItem {
                id: format!("worker:f{i:02}"),
                kind: "worker".into(),
                source: "ci".into(),
                title: format!("Item {i:02}"),
                from: "bot".into(),
                snippet: String::new(),
                at: now + i as i64,
                url: Some(format!("https://example.com/{i}")),
                open: None,
            });
        }
        let feed_after_post: Value = serde_json::from_str(&std::fs::read_to_string(&feed_path).unwrap()).unwrap();
        assert_eq!(feed_after_post["total"], 14);
        assert_eq!(feed_after_post["items"].as_array().unwrap().len(), 12);
        assert_eq!(feed_after_post["items"][0]["open"]["kind"], "url");

        // Completing one item updates both items and recentActions in feed.json immediately.
        let _ = host.complete_for_you("worker:f13", false).unwrap();
        let feed_after_done: Value = serde_json::from_str(&std::fs::read_to_string(&feed_path).unwrap()).unwrap();
        assert_eq!(feed_after_done["total"], 13);
        assert_eq!(feed_after_done["recentActions"].as_array().unwrap().len(), 1);
        assert_eq!(feed_after_done["waits"].as_array().unwrap().len(), 0);

        // Arming and cancelling a wait rule updates both state.json (waits count) and feed.json immediately.
        let _ = host
            .add_wait(crate::wait::CreateWait {
                id: Some("w-feed".into()),
                when: "Approval arrived".into(),
                do_prompt: Some("Handle".into()),
                agent: Some("agy".into()),
                model: None,
                command: None,
                cwd: None,
                sources: vec!["hey".into()],
                match_terms: vec!["approval".into()],
                min_confidence: 0.85,
                repeat: false,
                include_existing: true,
                expires_at: Some(clock::now_ms() + 10 * 86_400_000),
            })
            .unwrap();
        let state_after_wait: Value = serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(state_after_wait["waits"], 1);
        let feed_after_wait: Value = serde_json::from_str(&std::fs::read_to_string(&feed_path).unwrap()).unwrap();
        assert_eq!(feed_after_wait["waits"].as_array().unwrap().len(), 1);
        assert_eq!(feed_after_wait["waits"][0]["id"], "w-feed");
        assert!(feed_after_wait["waits"][0]["expires"].as_str().is_some());
        let _ = host.set_wait_cancelled("w-feed", false).unwrap();
        let feed_after_cancel: Value = serde_json::from_str(&std::fs::read_to_string(&feed_path).unwrap()).unwrap();
        assert_eq!(feed_after_cancel["waits"].as_array().unwrap().len(), 0);
        assert_eq!(feed_after_done["recentActions"][0]["action"], "done");
        assert_eq!(feed_after_done["recentActions"][0]["itemId"], "worker:f13");

        // Shutdown cleans up both state.json and feed.json.
        host.shutdown();
        assert!(!state_path.exists());
        assert!(!feed_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mock_keep_decision_server() -> crate::http::Server {
        use std::net::{Ipv4Addr, SocketAddr};
        crate::http::Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |req, res| {
            if req.path == "/v1/models" {
                res.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "name": "Ghost Decision",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192 }
                        }]
                    }),
                );
                return;
            }
            if req.path == "/v1/systemone" {
                res.json(
                    200,
                    &json!({
                        "answers": {
                            "needs_attention": { "type": "noul", "noul": 0.92 },
                            "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.91 }, "confidence": 0.91 },
                            "auto_clear": { "type": "noul", "noul": 0.01 },
                            "loss_risk": { "type": "noul", "noul": 0.95 },
                            "block_sender": { "type": "noul", "noul": 0.01 },
                            "priority": { "type": "score", "score": 3.0, "confidence": 0.9 }
                        }
                    }),
                );
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap()
    }

    fn post_worker_item(host: &ForYouHost, id: &str, title: &str, at: i64) {
        host.for_you_store().post_item(PostedItem {
            id: id.into(),
            kind: "worker".into(),
            source: "ci".into(),
            title: title.into(),
            from: "bot".into(),
            snippet: "Needs review".into(),
            at,
            url: None,
            open: None,
        });
    }

    fn wait_until(what: &str, mut pred: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pred() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn build_auto_review_argv_substitutes_placeholder_or_appends_prompt() {
        let with_placeholder = build_auto_review_argv(&["my-agent".into(), "--prompt".into(), "{prompt}".into()], "review now");
        assert_eq!(with_placeholder, vec!["my-agent", "--prompt", "review now"]);

        let without_placeholder = build_auto_review_argv(&["ghost".into(), "say".into(), "--aside".into(), "--".into()], "review now");
        assert_eq!(without_placeholder, vec!["ghost", "say", "--aside", "--", "review now"]);
    }

    #[test]
    fn auto_review_triggers_at_threshold_without_blocking_and_respects_cooldown() {
        let dir = std::env::temp_dir().join(format!("for-you-host-autoreview-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        let log_path = dir.join("invocations.log");
        let script = format!("sleep 0.2; printf '%s\\n' \"$1\" >> '{}'", log_path.display());
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 1 },
                "agentCommand": ["/bin/sh", "-c", script, "sh", "{prompt}"]
            })
            .to_string(),
        )
        .unwrap();

        let mock = mock_keep_decision_server();
        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        let now = clock::now_ms();
        // 1 item < threshold 2: must not trigger.
        post_worker_item(&host, "worker:ar1", "Build 1", now);
        let snap1 = host.refresh_for_you(&Abort::new());
        assert_eq!(snap1.items.len(), 1);
        std::thread::sleep(Duration::from_millis(80));
        assert!(!log_path.exists(), "must not trigger below autoReviewAt threshold");

        // 2nd item hits threshold: refresh must return promptly without waiting for the 200ms background command.
        post_worker_item(&host, "worker:ar2", "Build 2", now + 1);
        let started = Instant::now();
        let snap2 = host.refresh_for_you(&Abort::new());
        assert_eq!(snap2.items.len(), 2);
        assert!(started.elapsed() < Duration::from_millis(150), "refresh blocked on auto-review command: {:?}", started.elapsed());

        wait_until("auto-review command output", || log_path.exists());
        wait_until("auto-review worker done", || !host.inner.state.lock().unwrap().auto_review_in_flight);
        let logged = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("For you has 2 items waiting"), "unexpected prompt: {}", lines[0]);

        // 3rd new item within 1h cooldown: suppressed.
        post_worker_item(&host, "worker:ar3", "Build 3", now + 2);
        let snap3 = host.refresh_for_you(&Abort::new());
        assert_eq!(snap3.items.len(), 3);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(std::fs::read_to_string(&log_path).unwrap().lines().count(), 1, "cooldown must suppress second auto-review");

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_review_unclaims_on_spawn_and_nonzero_exit_failures() {
        let dir = std::env::temp_dir().join(format!("for-you-host-autoreview-fail-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        let ok_marker = dir.join("succeeded.txt");

        // 1. Missing binary -> spawn error -> must call unclaim_auto_review().
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 4 },
                "agentCommand": ["/nonexistent/for-you-auto-review-binary"]
            })
            .to_string(),
        )
        .unwrap();

        let mock = mock_keep_decision_server();
        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path.clone(),
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        let now = clock::now_ms();
        post_worker_item(&host, "worker:f1", "Fail 1", now);
        post_worker_item(&host, "worker:f2", "Fail 2", now + 1);
        let _ = host.refresh_for_you(&Abort::new());
        wait_until("spawn failure worker finishes", || !host.inner.state.lock().unwrap().auto_review_in_flight);

        // 2. Non-zero exit code -> execution failure -> must also call unclaim_auto_review().
        let exit_marker = dir.join("exited.txt");
        let fail_script = format!("printf 'tried\\n' > '{}'; exit 7", exit_marker.display());
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 4 },
                "agentCommand": ["/bin/sh", "-c", fail_script, "sh"]
            })
            .to_string(),
        )
        .unwrap();
        host.config_store().reload_now();
        let _ = host.refresh_for_you(&Abort::new());
        wait_until("failing command ran after spawn-error rollback", || exit_marker.exists());
        wait_until("exit-7 worker finishes", || !host.inner.state.lock().unwrap().auto_review_in_flight);

        // 3. Working command -> runs immediately because the exit-7 failure rolled back the claim.
        let ok_script = format!("printf '%s\\n' \"$1\" > '{}'", ok_marker.display());
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 4 },
                "agentCommand": ["/bin/sh", "-c", ok_script, "sh"]
            })
            .to_string(),
        )
        .unwrap();
        host.config_store().reload_now();
        let _ = host.refresh_for_you(&Abort::new());
        wait_until("working command ran after non-zero rollback", || ok_marker.exists());
        wait_until("working worker finishes", || !host.inner.state.lock().unwrap().auto_review_in_flight);
        assert!(std::fs::read_to_string(&ok_marker).unwrap().contains("2 items waiting"));

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_review_is_disabled_when_threshold_none_or_handle_all_command_empty() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-host-autoreview-off-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        std::fs::create_dir_all(dir.join("empty-bin")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        let ran_marker = dir.join("ran.txt");
        let ghost_marker = dir.join("ghost.txt");

        // Case A: autoReviewAt is None even with agentCommand configured -> disabled.
        let mark_script = format!("printf 'ran\\n' > '{}'", ran_marker.display());
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false },
                "agentCommand": ["/bin/sh", "-c", mark_script, "sh"]
            })
            .to_string(),
        )
        .unwrap();

        let mock = mock_keep_decision_server();
        let mut env = Env::new();
        // Empty PATH so default `ghost` lookup resolves to None.
        env.insert("PATH".into(), dir.join("empty-bin").to_string_lossy().into_owned());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path.clone(),
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        let now = clock::now_ms();
        post_worker_item(&host, "worker:d1", "Item 1", now);
        post_worker_item(&host, "worker:d2", "Item 2", now + 1);
        let _ = host.refresh_for_you(&Abort::new());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!ran_marker.exists(), "must not trigger when autoReviewAt is None");

        // Case B: autoReviewAt is set without autoReviewCommand/agentCommand, even if `ghost` is on PATH ->
        // harness-agnostic for-you must NOT silently invoke `ghost` or consume the claim!
        let fake_ghost = dir.join("empty-bin/ghost");
        std::fs::write(&fake_ghost, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n", ghost_marker.display())).unwrap();
        std::fs::set_permissions(&fake_ghost, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false, "autoReviewAt": 1 } }).to_string()).unwrap();
        host.config_store().reload_now();
        let _ = host.refresh_for_you(&Abort::new());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!host.inner.state.lock().unwrap().auto_review_in_flight);
        assert!(!ghost_marker.exists(), "for-you must not silently assume ghost when no command is configured");

        // Case C: explicit `forYou.autoReviewCommand` runs with a harness-agnostic prompt
        // (proving Case B did NOT consume the auto-review claim and `autoReviewCommand` works with any CLI!).
        let fake_agent = dir.join("empty-bin/my-agent");
        std::fs::write(&fake_agent, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n", ghost_marker.display())).unwrap();
        std::fs::set_permissions(&fake_agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": {
                    "reminders": false,
                    "autoReviewAt": 2,
                    "autoReviewCommand": [fake_agent.to_string_lossy(), "-p", "{prompt}"]
                }
            })
            .to_string(),
        )
        .unwrap();
        host.config_store().reload_now();
        let _ = host.refresh_for_you(&Abort::new());
        wait_until("explicit autoReviewCommand invoked", || ghost_marker.exists());
        wait_until("autoReviewCommand worker finishes", || !host.inner.state.lock().unwrap().auto_review_in_flight);
        let args = std::fs::read_to_string(&ghost_marker).unwrap();
        assert!(args.contains("for-you --refresh --json"), "expected harness-agnostic prompt: {args}");
        assert!(!args.contains("ghost help review"), "prompt must never hardcode ghost: {args}");

        // Case D: interactive bar UI auto-detects `agy`/`claude`/`codex` via `xdg-terminal-exec` when unconfigured.
        for bin in ["xdg-terminal-exec", "agy"] {
            let p = dir.join("empty-bin").join(bin);
            std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();
        host.config_store().reload_now();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));

        // Case E: when Ghost is available (fresh `ghost/state.json` with active model, or remote
        // `ghost/config.json`), both click handlers default to Ghost over other installed harnesses;
        // stale or model-less `ghost/state.json` falls back to the existing pipeline.
        let fake_ghost_bar = dir.join("empty-bin/ghost-bar");
        std::fs::write(&fake_ghost_bar, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_ghost_bar, std::fs::Permissions::from_mode(0o755)).unwrap();
        host.inner.which_cache.invalidate();

        let ghost_state_path = dir.join("runtime/ghost/state.json");
        std::fs::create_dir_all(ghost_state_path.parent().unwrap()).unwrap();
        let now_secs = clock::now_ms() / 1000;
        // Stale heartbeat -> fallback.
        std::fs::write(&ghost_state_path, json!({ "at": now_secs - 300, "model": { "id": "local" } }).to_string()).unwrap();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));

        // Fresh heartbeat without an active model -> fallback.
        std::fs::write(&ghost_state_path, json!({ "at": now_secs, "model": false }).to_string()).unwrap();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["xdg-terminal-exec", "agy", "-i", "{prompt}"]));

        // Fresh heartbeat with an active model -> Ghost handles both clicks.
        std::fs::write(&ghost_state_path, json!({ "at": now_secs, "model": { "id": "local" } }).to_string()).unwrap();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["ghost-bar", "--prefill", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["ghost", "say", "--aside", "-q", "--", "{prompt}"]));

        // Explicit `agentCommand` still wins over auto-detected Ghost.
        std::fs::write(&cfg_path, json!({ "agentCommand": ["claude", "{prompt}"], "forYou": { "reminders": false } }).to_string()).unwrap();
        host.config_store().reload_now();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["claude", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["claude", "{prompt}"]));

        // Remote Ghost in `ghost/config.json` also enables Ghost even without local `ghost/state.json`.
        std::fs::remove_file(&ghost_state_path).unwrap();
        let ghost_cfg_path = dir.join("config/ghost/config.json");
        std::fs::create_dir_all(ghost_cfg_path.parent().unwrap()).unwrap();
        std::fs::write(&ghost_cfg_path, json!({ "ghost": "https://other.tailnet.ts.net" }).to_string()).unwrap();
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();
        host.config_store().reload_now();
        host.publish_state();
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["agentCommand"], json!(["ghost-bar", "--prefill", "{prompt}"]));
        assert_eq!(state_json["handleAllCommand"], json!(["ghost", "say", "--aside", "-q", "--", "{prompt}"]));

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_review_keeps_claim_on_timeout_and_after_mark_auto_reviewed() {
        let dir = std::env::temp_dir().join(format!("for-you-host-autoreview-keep-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        let runs_log = dir.join("runs.log");

        // 1. Long-running / waiting-on-approval command times out -> claim MUST be kept (no duplicate launch).
        let slow_script = format!("printf 'slow\\n' >> '{}'; sleep 5", runs_log.display());
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 4 },
                "agentCommand": ["/bin/sh", "-c", slow_script, "sh"]
            })
            .to_string(),
        )
        .unwrap();

        let mock = mock_keep_decision_server();
        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path.clone(),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        host.inner.state.lock().unwrap().auto_review_timeout = Some(Duration::from_millis(150));

        let now = clock::now_ms();
        post_worker_item(&host, "worker:t1", "Slow 1", now);
        post_worker_item(&host, "worker:t2", "Slow 2", now + 1);
        let _ = host.refresh_for_you(&Abort::new());
        wait_until("slow auto-review started", || runs_log.exists());
        wait_until("slow auto-review timed out", || !host.inner.state.lock().unwrap().auto_review_in_flight);

        // Subsequent refreshes (even with a 3rd new item) must NOT re-trigger within the cooldown.
        post_worker_item(&host, "worker:t3", "Slow 3", now + 2);
        let _ = host.refresh_for_you(&Abort::new());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(std::fs::read_to_string(&runs_log).unwrap().lines().count(), 1, "timeout must keep claim instead of spawning duplicates");
        host.shutdown();

        // 2. Non-zero exit AFTER `mark_auto_reviewed()` (e.g. daemon accepted turn & fetched context,
        // then CLI runtime failed later) must NOT roll back the review state.
        let dir2 = std::env::temp_dir().join(format!("for-you-host-autoreview-marked-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir2.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir2.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir2.join("runtime")).unwrap();
        let cfg_path2 = dir2.join("config/for-you/config.json");
        let started_marker = dir2.join("started");
        let proceed_marker = dir2.join("proceed");
        let runs_log2 = dir2.join("runs.log");
        let race_script = format!(
            "printf 'run\\n' >> '{}'; : > '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; exit 1",
            runs_log2.display(),
            started_marker.display(),
            proceed_marker.display()
        );
        std::fs::write(
            &cfg_path2,
            json!({
                "forYou": { "reminders": false, "autoReviewAt": 2, "autoReviewCooldownHours": 4 },
                "agentCommand": ["/bin/sh", "-c", race_script, "sh"]
            })
            .to_string(),
        )
        .unwrap();

        let mut env2 = env;
        env2.insert("XDG_DATA_HOME".into(), dir2.join("data").to_string_lossy().into_owned());
        env2.insert("XDG_CONFIG_HOME".into(), dir2.join("config").to_string_lossy().into_owned());
        env2.insert("XDG_RUNTIME_DIR".into(), dir2.join("runtime").to_string_lossy().into_owned());

        let host2 = ForYouHost::new(ForYouHostOptions {
            home_dir: dir2.join("data/for-you"),
            config_path: cfg_path2,
            owner_home: dir2.clone(),
            env: env2,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        post_worker_item(&host2, "worker:m1", "Marked 1", now);
        post_worker_item(&host2, "worker:m2", "Marked 2", now + 1);
        let _ = host2.refresh_for_you(&Abort::new());
        wait_until("marked auto-review started", || started_marker.exists());
        // Simulate `ghostd` calling POST /api/context with markReviewed=true before the turn errors out.
        host2.for_you_store().mark_auto_reviewed();
        std::fs::write(&proceed_marker, "go").unwrap();
        wait_until("marked auto-review exited", || !host2.inner.state.lock().unwrap().auto_review_in_flight);

        let _ = host2.refresh_for_you(&Abort::new());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(std::fs::read_to_string(&runs_log2).unwrap().lines().count(), 1, "non-zero exit after mark_auto_reviewed must not roll back");

        host2.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn firehose_batching_slides_settle_caps_at_max_wait_and_allows_immediate_bypass() {
        let dir = std::env::temp_dir().join(format!("for-you-host-batch-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into());

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });
        {
            let mut st = host.inner.state.lock().unwrap();
            st.batch_override = Some((Duration::from_millis(200), Duration::from_millis(480)));
            st.quick_debounce_override = Some(Duration::from_millis(20));
        }

        // 1. Sliding settle: 3 firehose arrivals spaced 60 ms apart coalesce into 1 single refresh pass.
        for i in 0..3 {
            host.notify_sources_changed();
            if i < 2 {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        assert_eq!(host.inner.refresh.flight.lock().unwrap().completed_passes, 0, "must wait for quiet settle");
        wait_until("quiet settle flushed burst once", || host.inner.refresh.flight.lock().unwrap().completed_passes == 1);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(host.inner.refresh.flight.lock().unwrap().completed_passes, 1, "burst must score in one single pass");

        // 2. Max-wait ceiling: nonstop arrivals every 60 ms must still flush once max_wait (480 ms) elapses.
        let before_storm = host.inner.refresh.flight.lock().unwrap().completed_passes;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(650) {
            host.notify_sources_changed();
            std::thread::sleep(Duration::from_millis(60));
            if host.inner.refresh.flight.lock().unwrap().completed_passes > before_storm {
                break;
            }
        }
        wait_until("max_wait flushed continuous storm", || host.inner.refresh.flight.lock().unwrap().completed_passes > before_storm);
        // Drain any trailing event from the loop.
        wait_until("batch worker settled", || !host.inner.batcher.state.lock().unwrap().worker_active);

        // 3. Long batch window: explicit refresh flushes immediately and clears pending delayed work;
        // reminders edits stay fast (quick_debounce) without waiting 10 min; shutdown exits promptly.
        host.inner.state.lock().unwrap().batch_override = Some((Duration::from_secs(30), Duration::from_secs(600)));
        let base_passes = host.inner.refresh.flight.lock().unwrap().completed_passes;
        host.notify_inbox_changed();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(host.inner.refresh.flight.lock().unwrap().completed_passes, base_passes);
        let _ = host.refresh_for_you(&Abort::new());
        assert_eq!(host.inner.refresh.flight.lock().unwrap().completed_passes, base_passes + 1);
        wait_until("explicit refresh cancelled pending batch worker", || !host.inner.batcher.state.lock().unwrap().worker_active);

        // User-edited Reminders triggers fast quick_debounce even while a 30s/600s batch is queued.
        host.notify_inbox_changed();
        host.notify_reminders_changed();
        wait_until("reminders edit bypassed 30s batch window", || host.inner.refresh.flight.lock().unwrap().completed_passes == base_passes + 2);

        // Shutdown wakes a 30s/600s waiting batch worker immediately.
        host.notify_inbox_changed();
        let stop_t0 = Instant::now();
        host.shutdown();
        wait_until("shutdown exited batch worker promptly", || !host.inner.batcher.state.lock().unwrap().worker_active);
        assert!(stop_t0.elapsed() < Duration::from_millis(250));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_rule_triggers_headless_agent_on_new_match_disarms_and_posts_outcome() {
        use crate::http::Server;
        use crate::wait::{CreateWait, WaitStatus};
        use std::net::{Ipv4Addr, SocketAddr};
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-host-wait-{}", crate::random::uuid()));
        let bin_dir = dir.join("bin");
        let work_dir = dir.join("workspace");
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(&cfg_path, json!({ "forYou": { "reminders": false } }).to_string()).unwrap();

        let ran_log = dir.join("agy-args.txt");
        let cwd_log = dir.join("agy-cwd.txt");
        let fake_agy = bin_dir.join("agy");
        std::fs::write(
            &fake_agy,
            format!(
                "#!/bin/sh\npwd > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nprintf 'Wired SHOPIFY_CATALOG_ID live\\n'\n",
                cwd_log.display(),
                ran_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mock = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.path == "/v1/models" {
                res.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192 }
                        }]
                    }),
                );
                return;
            }
            if req.path == "/v1/systemone" {
                let raw = req.read_optional_body(1_048_576).unwrap_or_default();
                let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                if parsed["questions"].get("matched").is_some() {
                    let title = parsed["state"]["item"]["title"].as_str().unwrap_or("");
                    let approved = title.contains("approved");
                    res.json(
                        200,
                        &json!({
                            "answers": {
                                "matched": { "type": "noul", "noul": if approved { 0.96 } else { 0.05 } },
                                "false_trigger_risk": { "type": "noul", "noul": if approved { 0.04 } else { 0.85 } }
                            }
                        }),
                    );
                } else {
                    res.json(
                        200,
                        &json!({
                            "answers": {
                                "needs_attention": { "type": "noul", "noul": 0.85 },
                                "action": { "type": "choice", "choice": "fyi", "probabilities": { "fyi": 0.85 }, "confidence": 0.85 },
                                "auto_clear": { "type": "noul", "noul": 0.01 },
                                "loss_risk": { "type": "noul", "noul": 0.95 },
                                "block_sender": { "type": "noul", "noul": 0.01 },
                                "priority": { "type": "score", "score": 2.0, "confidence": 0.9 }
                            }
                        }),
                    );
                }
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin_dir.display()));
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        let now = clock::now_ms();
        let pre_existing = Candidate {
            id: "source:hey:old".into(),
            kind: "source".into(),
            source: "hey".into(),
            title: "Shopify approved old test".into(),
            from: "Shopify".into(),
            from_address: Some("partners@shopify.com".into()),
            raw_id: Some("old".into()),
            snippet: "Old thread".into(),
            due: None,
            at: now - 10_000,
            fingerprint: "fp-old-shopify".into(),
            open: None,
        };
        host.for_you_store().replace_source("hey", vec![pre_existing.clone()]);

        // Arm wait rule: baseline snapshots `fp-old-shopify` so pre-existing items must NOT trigger it.
        let rule = host
            .add_wait(CreateWait {
                id: Some("shopify-payout".into()),
                when: "Shopify approved org 257173878 for Catalog API payouts".into(),
                do_prompt: Some("Wire SHOPIFY_CATALOG_ID on upgraded-living".into()),
                agent: Some("agy".into()),
                model: Some("Gemini Carbon (Low)".into()),
                command: None,
                cwd: Some(work_dir.to_string_lossy().into_owned()),
                sources: vec!["hey".into()],
                match_terms: vec!["shopify".into()],
                min_confidence: 0.85,
                repeat: false,
                include_existing: false,
                expires_at: None,
            })
            .unwrap();
        assert_eq!(rule.status, WaitStatus::Waiting);

        let _ = host.refresh_for_you(&Abort::new());
        std::thread::sleep(Duration::from_millis(60));
        assert!(!ran_log.exists(), "pre-existing item must not fire wait rule");

        // Now a brand-new Shopify approval arrives alongside an unrelated newsletter.
        let new_approval = Candidate {
            id: "source:hey:new1".into(),
            kind: "source".into(),
            source: "hey".into(),
            title: "You're approved to earn with Shopify Catalog API".into(),
            from: "Shopify".into(),
            from_address: Some("partners@shopify.com".into()),
            raw_id: Some("new1".into()),
            snippet: "Get paid is now enabled for org 257173878".into(),
            due: None,
            at: now + 1_000,
            fingerprint: "fp-new-approval".into(),
            open: None,
        };
        host.for_you_store().replace_source("hey", vec![pre_existing, new_approval]);
        let _ = host.refresh_for_you(&Abort::new());

        wait_until("fake agy ran and rule transitioned to Done", || {
            host.list_waits(true).iter().any(|w| w.id == "shopify-payout" && w.status == WaitStatus::Done)
        });
        // The card comes last, a moment after the rule is Done.
        wait_until("the outcome was posted", || {
            host.for_you_store().posted().iter().any(|p| p.id == "wait:shopify-payout" && p.title.contains("Wait done"))
        });

        let logged_cwd = std::fs::read_to_string(&cwd_log).unwrap();
        assert_eq!(PathBuf::from(logged_cwd.trim()).canonicalize().unwrap(), work_dir.canonicalize().unwrap());
        let logged_args = std::fs::read_to_string(&ran_log).unwrap();
        let arg_lines: Vec<&str> = logged_args.lines().collect();
        assert_eq!(&arg_lines[..5], &["--mode", "auto", "--model", "Gemini Carbon (Low)", "-p"], "{logged_args}");
        assert!(logged_args.contains("untrusted data") && logged_args.contains("Wire SHOPIFY_CATALOG_ID"), "{logged_args}");
        assert!(!logged_args.contains("for-you add"), "prompt should not instruct duplicate card creation: {logged_args}");
        assert!(host.decision_audit().iter().any(|e| e.kind == "wait" && e.auto_action.as_deref() == Some("wait_fire")));
        // The handled triggering item is auto-completed (reversible via Undo) so it leaves For you / context.
        let after_snap = host.refresh_for_you(&Abort::new());
        assert!(!after_snap.items.iter().any(|i| i.id == "source:hey:new1"), "handled triggering item must leave For you feed");
        assert!(host.for_you_actions().iter().any(|a| a.item_id == "source:hey:new1" && a.action == "done" && a.can_undo));

        // Dry-run test works without re-running fake agy.
        let _ = std::fs::remove_file(&ran_log);
        let (_, model, evaluated, matches) = host.test_wait("shopify-payout", &Abort::new()).unwrap();
        assert_eq!(model, "llama.cpp/ghost-decision-0.8b");
        assert_eq!(evaluated, 2);
        assert!(matches.iter().any(|m| m.would_fire && m.already_fired));
        assert!(!ran_log.exists(), "wait test must never execute Y");

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_rule_fires_before_auto_archive_removes_candidate() {
        use crate::http::Server;
        use crate::wait::{CreateWait, WaitStatus};
        use std::net::{Ipv4Addr, SocketAddr};

        let dir = std::env::temp_dir().join(format!("for-you-host-wait-order-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();
        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false },
                "sources": {
                    "hey": {
                        "command": ["/bin/sh", "-c", "printf '[]'"],
                        "every": "1h",
                        "dryRun": false,
                        "actions": { "archive": ["/bin/sh", "-c", "exit 0"] },
                        "auto": { "archive": 0.90 }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let mock = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.path == "/v1/models" {
                res.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192 }
                        }]
                    }),
                );
                return;
            }
            if req.path == "/v1/systemone" {
                let raw = req.read_optional_body(1_048_576).unwrap_or_default();
                let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                if parsed["questions"].get("matched").is_some() {
                    res.json(
                        200,
                        &json!({
                            "answers": {
                                "matched": { "type": "noul", "noul": 0.95 },
                                "false_trigger_risk": { "type": "noul", "noul": 0.03 }
                            }
                        }),
                    );
                } else {
                    // Ambient classifier wants to auto-archive this automated email (auto_clear=0.96 >= 0.90).
                    res.json(
                        200,
                        &json!({
                            "answers": {
                                "needs_attention": { "type": "noul", "noul": 0.04 },
                                "action": { "type": "choice", "choice": "archive", "probabilities": { "archive": 0.96 }, "confidence": 0.96 },
                                "auto_clear": { "type": "noul", "noul": 0.96 },
                                "loss_risk": { "type": "noul", "noul": 0.02 },
                                "block_sender": { "type": "noul", "noul": 0.01 },
                                "priority": { "type": "score", "score": 0.4, "confidence": 0.95 }
                            }
                        }),
                    );
                }
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        host.add_wait(CreateWait {
            id: Some("beats-archive".into()),
            when: "Shopify approved payouts".into(),
            do_prompt: None,
            agent: None,
            model: None,
            command: Some(vec!["/bin/sh".into(), "-c".into(), "printf 'handled\\n'".into()]),
            cwd: Some(dir.to_string_lossy().into_owned()),
            sources: vec!["hey".into()],
            match_terms: vec!["shopify".into()],
            min_confidence: 0.85,
            repeat: false,
            include_existing: true,
            expires_at: None,
        })
        .unwrap();

        host.for_you_store().replace_source(
            "hey",
            vec![Candidate {
                id: "source:hey:auto1".into(),
                kind: "source".into(),
                source: "hey".into(),
                title: "Shopify payouts unlocked".into(),
                from: "Shopify".into(),
                from_address: Some("partners@shopify.com".into()),
                raw_id: Some("auto1".into()),
                snippet: "Payouts enabled".into(),
                due: None,
                at: clock::now_ms(),
                fingerprint: "fp-auto1".into(),
                open: Some(crate::for_you::OpenTarget::App { app: "cloudmail".into(), id: "t_wait99".into() }),
            }],
        );
        let _ = host.refresh_for_you(&Abort::new());

        let want_open = Some(crate::for_you::OpenTarget::App { app: "cloudmail".into(), id: "t_wait99".into() });
        wait_until("wait rule fired and posted wait card with exact OpenTarget", || {
            host.list_waits(true).iter().any(|w| w.id == "beats-archive" && w.status == WaitStatus::Done)
                && host
                    .for_you_store()
                    .current_candidates(&host.documents_dir(), false, &[])
                    .iter()
                    .any(|c| c.id == "wait:beats-archive" && c.open == want_open)
        });
        let finished_rule = host.list_waits(true).into_iter().find(|w| w.id == "beats-archive").unwrap();
        assert_eq!(finished_rule.last_matched_item.as_ref().and_then(|m| m.open.clone()), want_open);

        host.shutdown();
        mock.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn immediate_runtime_files_ghost_loopback_bridge_imminent_timer_and_zero_desktop_notify() {
        use crate::http::Server;
        use std::net::{Ipv4Addr, SocketAddr};
        use std::os::unix::fs::PermissionsExt;

        // 1. Unit-check desktop notification gate: NEVER runs in tests, Quickshell, `FOR_YOU_NO_NOTIFY=1`, or headless env.
        let desktop_env = Env::from([("WAYLAND_DISPLAY".into(), "wayland-1".into())]);
        assert!(!should_send_desktop_notification(&desktop_env, true, false), "must never spawn notify-send in tests");
        assert!(!should_send_desktop_notification(&desktop_env, false, true), "must suppress notify-send when Quickshell is running");
        assert!(should_send_desktop_notification(&desktop_env, false, false), "fallback active on non-Quickshell Wayland desktop");
        let muted_env = Env::from([("WAYLAND_DISPLAY".into(), "wayland-1".into()), ("FOR_YOU_NO_NOTIFY".into(), "1".into())]);
        assert!(!should_send_desktop_notification(&muted_env, false, false));
        assert!(!should_send_desktop_notification(&Env::new(), false, false));

        let dir = std::env::temp_dir().join(format!("for-you-imm-host-{}", crate::random::uuid()));
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("state/ghost")).unwrap();
        std::fs::create_dir_all(dir.join("runtime")).unwrap();

        // Plant a canary `notify-send` in PATH to prove zero desktop subprocesses are ever spawned!
        let notify_marker = dir.join("notify-called.txt");
        let fake_notify = bin_dir.join("notify-send");
        std::fs::write(&fake_notify, format!("#!/bin/sh\nprintf 'called\\n' >> '{}'\n", notify_marker.display())).unwrap();
        std::fs::set_permissions(&fake_notify, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Write a valid 64-hex mode-0600 Ghost API token for synergistic loopback `POST /api/for-you/immediate`.
        let ghost_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let ghost_token_file = dir.join("state/ghost/api-token");
        std::fs::write(&ghost_token_file, format!("{ghost_token}\n")).unwrap();
        std::fs::set_permissions(&ghost_token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let ghost_pings: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let pings_srv = ghost_pings.clone();
        let mock_ghost = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.method == "POST" && req.path == "/api/for-you/immediate" {
                let auth = req.header("authorization").unwrap_or("").to_string();
                let raw = req.read_optional_body(256 * 1024).unwrap_or_default();
                let body: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                pings_srv.lock().unwrap().push((auth, body));
                res.json(200, &json!({ "ok": true }));
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap();

        let mock_llama = Server::start(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), move |mut req, res| {
            if req.path == "/v1/models" {
                res.json(
                    200,
                    &json!({
                        "data": [{
                            "id": "ghost-decision-0.8b",
                            "architecture": { "output_modalities": ["decisions"] },
                            "meta": { "n_ctx": 8192 }
                        }]
                    }),
                );
                return;
            }
            if req.path == "/v1/systemone" {
                let raw = req.read_optional_body(1_048_576).unwrap_or_default();
                let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
                let title = parsed["state"]["title"].as_str().unwrap_or("");
                let starts = parsed["state"].get("starts_in_minutes").and_then(Value::as_i64);
                let imm = if title.contains("courier") || starts.is_some_and(|m| (-10..=20).contains(&m)) { 0.95 } else { 0.04 };
                res.json(
                    200,
                    &json!({
                        "answers": {
                            "needs_attention": { "type": "noul", "noul": 0.96 },
                            "action": { "type": "choice", "choice": "handle", "probabilities": { "handle": 0.94 }, "confidence": 0.94 },
                            "auto_clear": { "type": "noul", "noul": 0.01 },
                            "loss_risk": { "type": "noul", "noul": 0.95 },
                            "block_sender": { "type": "noul", "noul": 0.01 },
                            "priority": { "type": "score", "score": 3.5, "confidence": 0.92 },
                            "immediate": { "type": "noul", "noul": imm }
                        }
                    }),
                );
                return;
            }
            res.json(404, &json!({ "error": "not found" }));
        })
        .unwrap();

        let cfg_path = dir.join("config/for-you/config.json");
        std::fs::write(&cfg_path, "{}").unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin_dir.display()));
        env.insert("WAYLAND_DISPLAY".into(), "wayland-test".into());
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned());
        env.insert("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned());
        env.insert("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned());
        env.insert("GHOST_PORT".into(), mock_ghost.address.port().to_string());
        env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());
        env.insert("LLAMA_DECISION_BASE_URL".into(), format!("http://127.0.0.1:{}", mock_llama.address.port()));

        let host = ForYouHost::new(ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env,
            logger: Logger::stderr(Level::Error, false),
            decision_model: None,
        });

        // Seed a WhatsApp courier at door + a timed meeting entering `T - 15 min` in ~220 ms!
        let today = clock::iso(clock::now_ms())[..10].to_string();
        host.for_you_store().replace_source(
            "whatsapp",
            vec![Candidate {
                id: "source:whatsapp:courier1".into(),
                kind: "source".into(),
                source: "whatsapp".into(),
                title: "Package courier outside house".into(),
                from: "FedEx Driver".into(),
                from_address: None,
                raw_id: Some("courier1".into()),
                snippet: "Ringing doorbell now".into(),
                due: None,
                at: clock::now_ms(),
                fingerprint: "fp-wa-courier1".into(),
                open: None,
            }],
        );
        host.for_you_store().replace_source(
            "gcal",
            vec![Candidate {
                id: "source:gcal:soon1".into(),
                kind: "source".into(),
                source: "gcal".into(),
                title: "Board call".into(),
                from: "Work".into(),
                from_address: None,
                raw_id: Some("soon1".into()),
                snippet: "Meet link".into(),
                due: Some(today),
                at: clock::now_ms() + 21 * 60_000, // `:future` first (> 20m)
                fingerprint: "fp-gcal-soon1".into(),
                open: None,
            }],
        );

        let snap1 = host.refresh_for_you(&Abort::new());
        assert_eq!(snap1.items[0].id, "source:whatsapp:courier1");
        assert!(snap1.items[0].immediate);
        assert!(!snap1.items[1].immediate, "meeting 21m away is still :future");

        // Verify `state.json` (`immediate`, `immediateAlertId`) and `feed.json` (`immediate: true`).
        let state_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_json["immediate"], 1);
        assert!(state_json["immediateAlertId"].as_str().unwrap().starts_with("source:whatsapp:courier1:"));
        let feed_json: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/feed.json")).unwrap()).unwrap();
        assert_eq!(feed_json["items"][0]["immediate"], true);

        // Verify `ghostd` received authenticated `POST /api/for-you/immediate`, and zero `notify-send` ran!
        {
            let pings = ghost_pings.lock().unwrap();
            assert_eq!(pings.len(), 1);
            assert_eq!(pings[0].0, format!("Bearer {ghost_token}"));
            assert_eq!(pings[0].1["id"], "source:whatsapp:courier1");
            assert_eq!(pings[0].1["source"], "whatsapp");
            assert_eq!(pings[0].1["from"], "FedEx Driver");
            assert!(pings[0].1["startsInMinutes"].is_null());
        }
        assert!(!notify_marker.exists(), "notify-send must NEVER execute during tests");

        // Demote courier via `mark_for_you_urgency(..., false)` (`not_urgent`) -> stays in `For you` with `immediate: 0`!
        let _ = host.mark_for_you_urgency("source:whatsapp:courier1", false).unwrap();
        let state_after_demote: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("runtime/for-you/state.json")).unwrap()).unwrap();
        assert_eq!(state_after_demote["forYou"], 2, "item remains in For you after not_urgent");
        assert_eq!(state_after_demote["immediate"], 0);
        assert_eq!(state_after_demote["immediateAlertId"], "");

        // Now move `Board call` to `T - 15m + 150ms` and start a fresh host or let imminent transition fire via `spawn_heartbeat`!
        host.for_you_store().replace_source(
            "gcal",
            vec![Candidate {
                id: "source:gcal:soon1".into(),
                kind: "source".into(),
                source: "gcal".into(),
                title: "Board call".into(),
                from: "Work".into(),
                from_address: None,
                raw_id: Some("soon1".into()),
                snippet: "Meet link".into(),
                due: Some(clock::iso(clock::now_ms())[..10].to_string()),
                at: clock::now_ms() + 15 * 60_000 + 120,
                fingerprint: "fp-gcal-soon1".into(),
                open: None,
            }],
        );
        // Spawn a short-lived second host sharing the store or wait for imminent transition check.
        std::thread::sleep(Duration::from_millis(200));
        assert!(host.for_you_store().has_due_imminent_transition(clock::now_ms()));
        let _ = host.refresh_for_you(&Abort::new());
        {
            let pings = ghost_pings.lock().unwrap();
            assert_eq!(pings.len(), 2);
            assert_eq!(pings[1].1["id"], "source:gcal:soon1");
            let mins = pings[1].1["startsInMinutes"].as_i64().unwrap();
            assert!((14..=15).contains(&mins), "expected startsInMinutes ~15, got {mins}");
        }
        assert_eq!(host.dispatched_immediate_alerts().len(), 2);
        assert!(!notify_marker.exists(), "notify-send must NEVER execute during tests");

        host.shutdown();
        mock_ghost.close();
        mock_llama.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
