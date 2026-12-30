//! Configuration for `for-youd` and `for-you` (`~/.config/for-you/config.json`).
use crate::abort::Abort;
use crate::env::{Env, var};
use crate::xdg::{Base, base_dir, expand_home};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());

pub const DEFAULT_PORT: u16 = 7719;
pub const SOURCE_ACTIONS: [&str; 4] = ["archive", "spam", "trash", "block"];
const SOURCE_ACTION_KEYS: [&str; 8] = ["archive", "spam", "trash", "block", "undo_archive", "undo_spam", "undo_trash", "undo_block"];
const DEFAULT_SOURCE_EVERY: Duration = Duration::from_secs(5 * 60);
const MIN_SOURCE_EVERY_SECS: u64 = 30;
const MAX_SOURCE_EVERY_SECS: u64 = 24 * 60 * 60;
pub const DEFAULT_AUTO_REVIEW_COOLDOWN_SECS: u64 = 4 * 60 * 60;
pub const DEFAULT_BATCH_SETTLE_SECS: u64 = 20;
pub const DEFAULT_BATCH_MAX_WAIT_SECS: u64 = 10 * 60;
const MIN_AUTO_REVIEW_AT: usize = 1;
const MAX_AUTO_REVIEW_AT: usize = 100;
const MIN_AUTO_REVIEW_COOLDOWN_HOURS: u64 = 1;
const MAX_AUTO_REVIEW_COOLDOWN_HOURS: u64 = 168;
const MAX_BATCH_SETTLE_SECS: u64 = 600;
const MAX_BATCH_MAX_WAIT_SECS: u64 = 3600;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    pub port: Option<u16>,
    pub home: Option<String>,
    pub config_path: Option<PathBuf>,
}

/// One periodic read-only snapshot source in `config.json` (`sources`).
#[derive(Clone, Debug, PartialEq)]
pub struct SourceConfig {
    pub command: Vec<String>,
    pub every: Duration,
    pub on: Vec<String>,
    pub app: Option<String>,
    pub open_url: Option<String>,
    pub actions: BTreeMap<String, Vec<String>>,
    pub auto: BTreeMap<String, f64>,
    pub dry_run: bool,
}

/// Optional For you settings in `config.json` (`forYou`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForYouConfig {
    pub auto_review_at: Option<usize>,
    pub auto_review_cooldown: Duration,
    /// Optional argv template invoked when `forYou.autoReviewAt` triggers in the background (`{prompt}` placeholder).
    pub auto_review_command: Option<Vec<String>>,
    /// Optional default headless argv template invoked when a `for-you wait --do` rule fires (`{prompt}` placeholder).
    pub wait_command: Option<Vec<String>>,
    /// Sliding quiet settle window before background firehose arrivals wake the decision model (`0` = fast debounce).
    pub batch_settle: Duration,
    /// Hard upper bound on how long background firehose arrivals wait before flushing even under continuous traffic.
    pub batch_max_wait: Duration,
    /// Whether to watch and surface due local Markdown reminders in `~/Documents/Reminders/*.md`.
    pub reminders: bool,
}

impl Default for ForYouConfig {
    fn default() -> Self {
        Self {
            auto_review_at: None,
            auto_review_cooldown: Duration::from_secs(DEFAULT_AUTO_REVIEW_COOLDOWN_SECS),
            auto_review_command: None,
            wait_command: None,
            batch_settle: Duration::from_secs(DEFAULT_BATCH_SETTLE_SECS),
            batch_max_wait: Duration::from_secs(DEFAULT_BATCH_MAX_WAIT_SECS),
            reminders: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DaemonConfig {
    pub port: u16,
    pub home: PathBuf,
    pub config_path: PathBuf,
    pub decision_model: Option<String>,
    /// Optional argv template invoked by the bar widget's "Ask" / "Handle all" actions (`{prompt}` placeholder).
    pub agent_command: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConfigFile {
    pub port: Option<u16>,
    pub home: Option<String>,
    pub decision_model: Option<String>,
    pub events: BTreeMap<String, Vec<String>>,
    pub sources: BTreeMap<String, SourceConfig>,
    pub for_you: ForYouConfig,
    pub agent_command: Option<Vec<String>>,
}

/// Snapshot of the current in-memory configuration and any parse error from the last reload attempt.
#[derive(Clone, Debug)]
pub struct ConfigSnapshot {
    pub generation: u64,
    pub config: Arc<ConfigFile>,
    pub error: Option<String>,
}

type FileStamp = (u64, Option<SystemTime>, u64, i64, i64);
type ChangeCallback = Arc<dyn Fn(&ConfigSnapshot) + Send + Sync>;

const CONFIG_FALLBACK_POLL: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(2) };

struct ConfigStoreState {
    generation: u64,
    config: Arc<ConfigFile>,
    error: Option<String>,
    last_stamp: Option<FileStamp>,
    inotify_active: bool,
}

struct ConfigStoreInner {
    path: PathBuf,
    state: Mutex<ConfigStoreState>,
    changed: Condvar,
    listeners: Mutex<Vec<ChangeCallback>>,
}

/// Shared `inotify`-backed in-memory `Arc<ConfigFile>` store.
///
/// Replaces per-subsystem 2 s stat-polling loops and repeated disk parses with a single
/// `inotify` + `eventfd` watcher (falling back to mtime checking only if `inotify` is unavailable).
#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<ConfigStoreInner>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    std::fs::metadata(path).ok().map(|meta| (meta.ino(), meta.modified().ok(), meta.len(), meta.ctime(), meta.ctime_nsec()))
}

#[cfg(target_os = "linux")]
fn add_inotify_watch(fd: libc::c_int, path: &Path, mask: u32) -> Option<libc::c_int> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `fd` is an open inotify descriptor and `c_path` is NUL-terminated.
    let wd = unsafe { libc::inotify_add_watch(fd, c_path.as_ptr(), mask) };
    (wd >= 0).then_some(wd)
}

#[cfg(target_os = "linux")]
fn deepest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(dir) = cur {
        if dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

#[cfg(target_os = "linux")]
struct ConfigInotify {
    fd: OwnedFd,
    parent_wd: Option<libc::c_int>,
    watching_parent: bool,
    watched_dir: Option<PathBuf>,
    target_wd: Option<libc::c_int>,
    target_name: Option<String>,
    file_name: String,
}

#[cfg(target_os = "linux")]
impl ConfigInotify {
    fn open(config_path: &Path) -> Option<Self> {
        // SAFETY: syscall with standard flags; returns -1 on failure.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a fresh owned fd returned by `inotify_init1`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let file_name = config_path.file_name()?.to_string_lossy().into_owned();
        let mut set = Self { fd, parent_wd: None, watching_parent: false, watched_dir: None, target_wd: None, target_name: None, file_name };
        set.arm(config_path);
        Some(set)
    }

    fn as_raw_fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    fn disarm(&mut self) {
        if let Some(wd) = self.parent_wd.take() {
            // SAFETY: removes previously added watch descriptor from valid inotify fd.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        }
        if let Some(wd) = self.target_wd.take() {
            // SAFETY: removes previously added watch descriptor from valid inotify fd.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        }
        self.watching_parent = false;
        self.watched_dir = None;
        self.target_name = None;
    }

    fn arm(&mut self, config_path: &Path) {
        self.disarm();
        let Some(parent) = config_path.parent() else {
            return;
        };
        let file_mask = libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM
            | libc::IN_DELETE
            | libc::IN_CREATE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        let dir_mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
        if parent.is_dir() {
            self.parent_wd = add_inotify_watch(self.fd.as_raw_fd(), parent, file_mask);
            self.watching_parent = self.parent_wd.is_some();
            self.watched_dir = self.watching_parent.then(|| parent.to_path_buf());
            if config_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
                && let Ok(real) = std::fs::canonicalize(config_path)
                && let (Some(real_parent), Some(real_name)) = (real.parent(), real.file_name())
                && real_parent != parent
                && real_parent.is_dir()
            {
                self.target_wd = add_inotify_watch(self.fd.as_raw_fd(), real_parent, file_mask);
                if self.target_wd.is_some() {
                    self.target_name = Some(real_name.to_string_lossy().into_owned());
                }
            }
        } else if let Some(ancestor) = deepest_existing_dir(parent) {
            self.parent_wd = add_inotify_watch(self.fd.as_raw_fd(), &ancestor, dir_mask);
            self.watched_dir = self.parent_wd.is_some().then_some(ancestor);
        }
    }
}

impl ConfigStore {
    /// Load `path` once into memory without spawning a background watcher (uses mtime fallback on reads).
    pub fn new(path: PathBuf) -> Self {
        let stamp = file_stamp(&path);
        let (config, error) = match read_config_file(&path) {
            Ok(Some(cfg)) => (Arc::new(cfg), None),
            Ok(None) => (Arc::new(ConfigFile::default()), None),
            Err(err) => (Arc::new(ConfigFile::default()), Some(err)),
        };
        Self {
            inner: Arc::new(ConfigStoreInner {
                path,
                state: Mutex::new(ConfigStoreState { generation: 1, config, error, last_stamp: stamp, inotify_active: false }),
                changed: Condvar::new(),
                listeners: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Load `path` and watch it via Linux `inotify` + `eventfd` (`poll(..., -1)`, zero idle wakeups)
    /// until `stop` fires. Falls back to metadata-stamp polling on non-Linux platforms or if `inotify` cannot be initialized.
    pub fn watch(path: PathBuf, stop: Abort) -> Self {
        let store = Self::new(path.clone());
        #[cfg(target_os = "linux")]
        {
            let inotify = ConfigInotify::open(&path);
            let wake = stop.wake_fd().ok();
            if let Some(mut watches) = inotify {
                let active = watches.parent_wd.is_some();
                store.inner.state.lock().unwrap().inotify_active = active;
                // Catch any edit that raced between initial load and `inotify_add_watch`.
                let _ = store.reload_now();
                let thread_store = store.clone();
                std::thread::spawn(move || {
                    let _wake_guard = wake.as_ref().map(|(_, guard)| guard);
                    let wake_fd = wake.as_ref().map(|(w, _)| w.as_raw_fd());
                    let mut buf = [0u8; 4096];
                    while !stop.is_aborted() {
                        if watches.parent_wd.is_none() {
                            watches.arm(&path);
                            let active = watches.parent_wd.is_some();
                            thread_store.inner.state.lock().unwrap().inotify_active = active;
                            if !active {
                                stop.wait(CONFIG_FALLBACK_POLL);
                                continue;
                            }
                            let _ = thread_store.reload_now();
                        }
                        let ready = if let Some(wfd) = wake_fd {
                            let mut pfds = [
                                libc::pollfd { fd: watches.as_raw_fd(), events: libc::POLLIN, revents: 0 },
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
                            let mut pfd = libc::pollfd { fd: watches.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                            // SAFETY: `pfd` points to a single valid `pollfd` struct.
                            unsafe { libc::poll(&mut pfd, 1, 500) }
                        };
                        if ready <= 0 || stop.is_aborted() {
                            continue;
                        }
                        let mut need_reload = false;
                        let mut need_rearm = false;
                        loop {
                            // SAFETY: reads into stack buffer from valid non-blocking inotify fd.
                            let n = unsafe { libc::read(watches.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                            if n <= 0 {
                                break;
                            }
                            let bytes = &buf[..(n as usize)];
                            let header_len = std::mem::size_of::<libc::inotify_event>();
                            let mut offset = 0usize;
                            while offset + header_len <= bytes.len() {
                                // SAFETY: `inotify_event` read unaligned within received byte slice.
                                let ev = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<libc::inotify_event>()) };
                                let name_start = offset + header_len;
                                let name_len = (ev.len as usize).min(bytes.len().saturating_sub(name_start));
                                let name_slice = &bytes[name_start..name_start + name_len];
                                let nul = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                                let name = std::str::from_utf8(&name_slice[..nul]).unwrap_or("");
                                if (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED | libc::IN_Q_OVERFLOW)) != 0 {
                                    need_rearm = true;
                                    need_reload = true;
                                } else if Some(ev.wd) == watches.parent_wd {
                                    if watches.watching_parent {
                                        if name == watches.file_name || name.is_empty() {
                                            let only_create = (ev.mask & !libc::IN_CREATE) == 0;
                                            if only_create {
                                                if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                                                    need_rearm = true;
                                                    need_reload = true;
                                                }
                                            } else {
                                                need_reload = true;
                                                if (ev.mask & (libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_MOVED_FROM)) != 0
                                                    && (watches.target_wd.is_some()
                                                        || path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()))
                                                {
                                                    need_rearm = true;
                                                }
                                            }
                                        }
                                    } else if let Some(parent) = path.parent()
                                        && deepest_existing_dir(parent).as_deref() != watches.watched_dir.as_deref()
                                    {
                                        need_rearm = true;
                                        need_reload = true;
                                    }
                                } else if Some(ev.wd) == watches.target_wd && (watches.target_name.as_deref() == Some(name) || name.is_empty()) {
                                    need_reload = true;
                                }
                                offset = name_start + name_len;
                            }
                        }
                        if need_rearm {
                            watches.arm(&path);
                            let active = watches.parent_wd.is_some();
                            thread_store.inner.state.lock().unwrap().inotify_active = active;
                        }
                        if need_reload && !stop.is_aborted() {
                            let _ = thread_store.reload_now();
                        }
                    }
                });
                return store;
            }
        }
        // Fallback when `inotify` is unavailable (including macOS): poll metadata stamp only.
        let thread_store = store.clone();
        std::thread::spawn(move || {
            while !stop.wait(CONFIG_FALLBACK_POLL) {
                let stamp = file_stamp(&path);
                let changed = thread_store.inner.state.lock().unwrap().last_stamp != stamp;
                if changed {
                    let _ = thread_store.reload_now();
                }
            }
        });
        store
    }

    /// Return the current cached `Arc<ConfigFile>` with zero disk I/O while `inotify` is active.
    pub fn current(&self) -> Arc<ConfigFile> {
        let should_check = {
            let st = self.inner.state.lock().unwrap();
            if st.inotify_active {
                return st.config.clone();
            }
            st.last_stamp != file_stamp(&self.inner.path)
        };
        if should_check {
            return self.reload_now().config;
        }
        self.inner.state.lock().unwrap().config.clone()
    }

    pub fn snapshot(&self) -> ConfigSnapshot {
        let st = self.inner.state.lock().unwrap();
        ConfigSnapshot { generation: st.generation, config: st.config.clone(), error: st.error.clone() }
    }

    /// Register a callback invoked whenever the configuration or parse-error status changes.
    pub fn on_change(&self, cb: ChangeCallback) {
        self.inner.listeners.lock().unwrap().push(cb);
    }

    /// Force an immediate re-read from disk, notifying waiters and listeners if anything changed.
    pub fn reload_now(&self) -> ConfigSnapshot {
        let stamp = file_stamp(&self.inner.path);
        let read_result = read_config_file(&self.inner.path);
        let (snap, changed) = {
            let mut st = self.inner.state.lock().unwrap();
            st.last_stamp = stamp;
            let changed = match read_result {
                Ok(parsed) => {
                    let next = parsed.unwrap_or_default();
                    let changed = *st.config != next || st.error.is_some();
                    if changed {
                        st.config = Arc::new(next);
                        st.error = None;
                        st.generation += 1;
                    }
                    changed
                }
                Err(err) => {
                    let changed = st.error.as_deref() != Some(err.as_str());
                    if changed {
                        st.error = Some(err);
                        st.generation += 1;
                    }
                    changed
                }
            };
            (ConfigSnapshot { generation: st.generation, config: st.config.clone(), error: st.error.clone() }, changed)
        };
        if changed {
            self.inner.changed.notify_all();
            let listeners: Vec<ChangeCallback> = self.inner.listeners.lock().unwrap().clone();
            for cb in listeners {
                cb(&snap);
            }
        }
        snap
    }

    /// Block with zero idle wakeups until a configuration update newer than `seen_gen` arrives,
    /// or return `None` as soon as `stop` aborts.
    pub fn wait_update(&self, seen_gen: u64, stop: &Abort) -> Option<ConfigSnapshot> {
        let wake_inner = self.inner.clone();
        let _guard = stop.on_abort(move || {
            // Acquiring `state` before `notify_all` prevents lost wakeups before `Condvar::wait`.
            let _lock = wake_inner.state.lock().unwrap();
            wake_inner.changed.notify_all();
        });
        let mut st = self.inner.state.lock().unwrap();
        while st.generation <= seen_gen && !stop.is_aborted() {
            st = self.inner.changed.wait(st).unwrap();
        }
        if stop.is_aborted() {
            return None;
        }
        Some(ConfigSnapshot { generation: st.generation, config: st.config.clone(), error: st.error.clone() })
    }
}

pub fn default_home(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Data, home).join("for-you")
}

pub fn default_config_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("for-you").join("config.json")
}

pub fn config_path(env: &Env, home: &Path) -> PathBuf {
    var(env, "FOR_YOU_CONFIG").map(|path| expand_home(path, home)).unwrap_or_else(|| default_config_path(env, home))
}

fn resolve(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
}

fn only_keys(object: &Map<String, Value>, allowed: &[&str], prefix: &str, path: &str) -> Result<(), String> {
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("{path}: unknown key \"{prefix}{unknown}\"."));
    }
    Ok(())
}

fn valid_source_name(source: &str) -> bool {
    !source.is_empty() && source.len() <= 32 && source.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn parse_source_every(raw: &Value, path: &str) -> Result<Duration, String> {
    let wrong = || format!("{path}: \"sources.<name>.every\" must be a duration from 30s to 24h (like \"5m\", \"1h\", or \"90s\").");
    let text = raw.as_str().map(str::trim).filter(|s| s.len() >= 2 && s.is_ascii()).ok_or_else(wrong)?;
    let (digits, unit) = text.split_at(text.len() - 1);
    let count: u64 = digits.parse().ok().filter(|n| *n > 0).ok_or_else(wrong)?;
    let multiplier = match unit {
        "s" => 1u64,
        "m" => 60,
        "h" => 3600,
        _ => return Err(wrong()),
    };
    let secs = count.checked_mul(multiplier).ok_or_else(wrong)?;
    if !(MIN_SOURCE_EVERY_SECS..=MAX_SOURCE_EVERY_SECS).contains(&secs) {
        return Err(wrong());
    }
    Ok(Duration::from_secs(secs))
}

fn parse_sources(raw: &Value, path: &str) -> Result<BTreeMap<String, SourceConfig>, String> {
    let wrong = || {
        format!(
            "{path}: \"sources\" must map a source's name (lowercase letters, digits and hyphens) to {{ \"command\": [...], \"every\"?: \"5m\", \"on\"?: \"...\" | [...], \"app\"?: \"...\", \"openUrl\"?: \"https://...\", \"actions\"?: {{...}}, \"auto\"?: {{...}}, \"dryRun\"?: true }}."
        )
    };
    let entries = raw.as_object().ok_or_else(wrong)?;
    let mut parsed = BTreeMap::new();
    for (name, spec) in entries {
        if !valid_source_name(name) {
            return Err(wrong());
        }
        let obj = spec.as_object().ok_or_else(wrong)?;
        let within = format!("sources.{name}.");
        only_keys(obj, &["command", "every", "on", "app", "openUrl", "actions", "auto", "dryRun"], &within, path)?;
        let command: Vec<String> = obj
            .get("command")
            .and_then(Value::as_array)
            .and_then(|words| words.iter().map(|word| word.as_str().filter(|word| !word.is_empty()).map(str::to_string)).collect())
            .filter(|words: &Vec<String>| !words.is_empty())
            .ok_or_else(wrong)?;
        let every = match obj.get("every") {
            Some(raw_every) => parse_source_every(raw_every, path)?,
            None => DEFAULT_SOURCE_EVERY,
        };
        let on = match obj.get("on") {
            None => Vec::new(),
            Some(Value::String(one)) if valid_source_name(one) => vec![one.clone()],
            Some(Value::Array(list)) => {
                let names: Option<Vec<String>> = list.iter().map(|v| v.as_str().filter(|s| valid_source_name(s)).map(str::to_string)).collect();
                names.filter(|v| !v.is_empty()).ok_or_else(|| {
                    format!("{path}: \"sources.{name}.on\" must be a valid event source name or non-empty list of event source names.")
                })?
            }
            Some(_) => {
                return Err(format!("{path}: \"sources.{name}.on\" must be a valid event source name or non-empty list of event source names."));
            }
        };
        let app = match obj.get("app") {
            Some(raw_app) => {
                let text = raw_app
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 40 && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.app\" must be an app command name."))?;
                Some(text.to_string())
            }
            None => None,
        };
        let open_url = match obj.get("openUrl") {
            Some(raw_url) => {
                let text = raw_url
                    .as_str()
                    .map(str::trim)
                    .filter(|s| crate::for_you::valid_open_url(s))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.openUrl\" must be an https:// or allowlisted native app URL template."))?;
                Some(text.to_string())
            }
            None => None,
        };
        let mut actions = BTreeMap::new();
        if let Some(raw_actions) = obj.get("actions") {
            let map = raw_actions.as_object().ok_or_else(|| format!("{path}: \"sources.{name}.actions\" must be a JSON object."))?;
            only_keys(map, &SOURCE_ACTION_KEYS, &format!("sources.{name}.actions."), path)?;
            for (act_name, cmd_val) in map {
                let argv: Vec<String> = cmd_val
                    .as_array()
                    .and_then(|words| words.iter().map(|w| w.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect())
                    .filter(|words: &Vec<String>| !words.is_empty())
                    .ok_or_else(|| format!("{path}: \"sources.{name}.actions.{act_name}\" must be a non-empty list of strings."))?;
                actions.insert(act_name.clone(), argv);
            }
        }
        let mut auto = BTreeMap::new();
        if let Some(raw_auto) = obj.get("auto") {
            let map = raw_auto.as_object().ok_or_else(|| format!("{path}: \"sources.{name}.auto\" must be a JSON object."))?;
            only_keys(map, &SOURCE_ACTIONS, &format!("sources.{name}.auto."), path)?;
            for (act_name, threshold_val) in map {
                let threshold = threshold_val
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.50..=1.0).contains(v))
                    .ok_or_else(|| format!("{path}: \"sources.{name}.auto.{act_name}\" must be a number from 0.50 to 1.00."))?;
                if !actions.contains_key(act_name) {
                    return Err(format!("{path}: \"sources.{name}.auto.{act_name}\" requires \"sources.{name}.actions.{act_name}\"."));
                }
                auto.insert(act_name.clone(), threshold);
            }
        }
        let dry_run = match obj.get("dryRun") {
            Some(raw_dry) => raw_dry.as_bool().ok_or_else(|| format!("{path}: \"sources.{name}.dryRun\" must be a boolean."))?,
            None => true,
        };
        parsed.insert(name.clone(), SourceConfig { command, every, on, app, open_url, actions, auto, dry_run });
    }
    Ok(parsed)
}

/// Names `smscli` of messages-for-omarchy 0.40.0 as it is called since: `gmsgcli`, for Google Messages.
fn rename_smscli(events: &mut Value) {
    let Some(events) = events.as_object_mut() else { return };
    let of_smscli = |command: &Value| command.get(0).and_then(Value::as_str) == Some("smscli");
    for command in events.values_mut().filter(|command| of_smscli(command)) {
        command[0] = "gmsgcli".into();
    }
    if events.get("sms").is_some_and(|command| command.get(0).and_then(Value::as_str) == Some("gmsgcli"))
        && let Some(command) = events.shift_remove("sms")
    {
        events.entry("google-messages".to_string()).or_insert(command);
    }
}

fn parse_events(raw: &Value, path: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let wrong = || {
        format!(
            "{path}: \"events\" must map a source's name (lowercase letters, digits and hyphens) to its watch command, a list of words like [\"wacli\", \"watch\"]."
        )
    };
    let mut raw = raw.clone();
    rename_smscli(&mut raw);
    let sources = raw.as_object().ok_or_else(wrong)?;
    let mut events = BTreeMap::new();
    for (source, command) in sources {
        let named = valid_source_name(source);
        let words: Option<Vec<String>> =
            command.as_array().and_then(|words| words.iter().map(|word| word.as_str().filter(|word| !word.is_empty()).map(str::to_string)).collect());
        match words.filter(|words| named && !words.is_empty()) {
            Some(words) => drop(events.insert(source.clone(), words)),
            None => return Err(wrong()),
        }
    }
    Ok(events)
}

fn parse_for_you_config(raw: &Value, path: &str) -> Result<ForYouConfig, String> {
    let obj = raw.as_object().ok_or_else(|| format!("{path}: \"forYou\" must be a JSON object."))?;
    only_keys(
        obj,
        &["autoReviewAt", "autoReviewCooldownHours", "autoReviewCommand", "waitCommand", "batchSettleSeconds", "batchMaxWaitSeconds", "reminders"],
        "forYou.",
        path,
    )?;
    let mut cfg = ForYouConfig::default();
    if let Some(at) = obj.get("autoReviewAt") {
        let count = at.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| (MIN_AUTO_REVIEW_AT..=MAX_AUTO_REVIEW_AT).contains(n));
        cfg.auto_review_at =
            Some(count.ok_or_else(|| {
                format!("{path}: \"forYou.autoReviewAt\" must be a whole number from {MIN_AUTO_REVIEW_AT} to {MAX_AUTO_REVIEW_AT}.")
            })?);
    }
    if let Some(hours) = obj.get("autoReviewCooldownHours") {
        let count = hours.as_u64().filter(|n| (MIN_AUTO_REVIEW_COOLDOWN_HOURS..=MAX_AUTO_REVIEW_COOLDOWN_HOURS).contains(n));
        let valid = count.ok_or_else(|| {
            format!(
                "{path}: \"forYou.autoReviewCooldownHours\" must be a whole number from {MIN_AUTO_REVIEW_COOLDOWN_HOURS} to {MAX_AUTO_REVIEW_COOLDOWN_HOURS}."
            )
        })?;
        cfg.auto_review_cooldown = Duration::from_secs(valid * 3600);
    }
    if let Some(cmd) = obj.get("autoReviewCommand") {
        cfg.auto_review_command = Some(parse_command_argv(cmd, "forYou.autoReviewCommand", path)?);
    }
    if let Some(cmd) = obj.get("waitCommand") {
        cfg.wait_command = Some(parse_command_argv(cmd, "forYou.waitCommand", path)?);
    }
    if let Some(secs) = obj.get("batchSettleSeconds") {
        let valid = secs
            .as_u64()
            .filter(|n| *n <= MAX_BATCH_SETTLE_SECS)
            .ok_or_else(|| format!("{path}: \"forYou.batchSettleSeconds\" must be a whole number from 0 to {MAX_BATCH_SETTLE_SECS}."))?;
        cfg.batch_settle = Duration::from_secs(valid);
    }
    if let Some(secs) = obj.get("batchMaxWaitSeconds") {
        let valid = secs
            .as_u64()
            .filter(|n| *n <= MAX_BATCH_MAX_WAIT_SECS)
            .ok_or_else(|| format!("{path}: \"forYou.batchMaxWaitSeconds\" must be a whole number from 0 to {MAX_BATCH_MAX_WAIT_SECS}."))?;
        cfg.batch_max_wait = Duration::from_secs(valid);
    }
    if let Some(rem) = obj.get("reminders") {
        cfg.reminders = rem.as_bool().ok_or_else(|| format!("{path}: \"forYou.reminders\" must be a boolean."))?;
    }
    Ok(cfg)
}

fn parse_command_argv(raw: &Value, field: &str, path: &str) -> Result<Vec<String>, String> {
    let words: Option<Vec<String>> =
        raw.as_array().and_then(|list| list.iter().map(|w| w.as_str().filter(|s| !s.is_empty()).map(str::to_string)).collect());
    words
        .filter(|w| !w.is_empty() && !w[0].starts_with('-'))
        .ok_or_else(|| format!("{path}: \"{field}\" must be a non-empty argv array like [\"agy\", \"-i\", \"{{prompt}}\"]."))
}

/// The owner's decision model choice: `local` (`Some(None)`), or `<provider>/<model>` (`Some(Some(named))`).
pub fn decision_model_choice(said: &str) -> Option<Option<String>> {
    match said {
        "local" => Some(None),
        named => {
            let (provider, model) = named.split_once('/')?;
            let plain = |part: &str| {
                !part.is_empty()
                    && !part.starts_with('-')
                    && part.chars().all(|c| c.is_ascii_alphanumeric() || "._:-/@~".contains(c))
                    && part.split('/').all(|seg| !seg.is_empty() && !seg.starts_with('-') && seg != "." && seg != "..")
            };
            (named.len() <= 160 && plain(provider) && !provider.contains('/') && plain(model)).then(|| Some(named.to_string()))
        }
    }
}

fn validate_config(parsed: &Value, shown: &str) -> Result<ConfigFile, String> {
    let file = parsed.as_object().ok_or_else(|| format!("{shown} must contain a JSON object."))?;
    only_keys(file, &["port", "home", "decisionModel", "events", "sources", "forYou", "agentCommand"], "", shown)?;
    let mut config = ConfigFile::default();
    if let Some(port) = file.get("port") {
        let port = port.as_u64().and_then(|port| u16::try_from(port).ok());
        config.port = Some(port.ok_or_else(|| format!("{shown}: \"port\" must be a whole number from 0 to 65535."))?);
    }
    if let Some(dir) = file.get("home") {
        config.home = Some(dir.as_str().ok_or_else(|| format!("{shown}: \"home\" must be a string."))?.to_string());
    }
    if let Some(model) = file.get("decisionModel") {
        config.decision_model = model
            .as_str()
            .and_then(decision_model_choice)
            .ok_or_else(|| format!("{shown}: \"decisionModel\" must be \"local\" or \"<provider>/<model>\"."))?;
    }
    if let Some(events) = file.get("events") {
        config.events = parse_events(events, shown)?;
    }
    if let Some(sources) = file.get("sources") {
        config.sources = parse_sources(sources, shown)?;
    }
    if let Some(for_you) = file.get("forYou") {
        config.for_you = parse_for_you_config(for_you, shown)?;
    }
    if let Some(agent) = file.get("agentCommand") {
        config.agent_command = Some(parse_command_argv(agent, "agentCommand", shown)?);
    }
    Ok(config)
}

fn read_config_file(path: &Path) -> Result<Option<ConfigFile>, String> {
    let shown = path.display().to_string();
    let Some(text) = crate::private_file::read_text(path).map_err(|error| format!("Cannot read {shown}: {error}"))? else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|error| format!("{shown} is not valid JSON: {error}"))?;
    validate_config(&parsed, &shown).map(Some)
}

pub fn read_events(path: &Path) -> Result<BTreeMap<String, Vec<String>>, String> {
    Ok(read_config_file(path)?.map(|file| file.events).unwrap_or_default())
}

pub fn read_sources(path: &Path) -> Result<BTreeMap<String, SourceConfig>, String> {
    Ok(read_config_file(path)?.map(|file| file.sources).unwrap_or_default())
}

pub fn read_for_you_config(path: &Path) -> Result<ForYouConfig, String> {
    Ok(read_config_file(path)?.map(|file| file.for_you).unwrap_or_default())
}

pub fn read_agent_command(path: &Path) -> Result<Option<Vec<String>>, String> {
    Ok(read_config_file(path)?.and_then(|file| file.agent_command))
}

fn update_config_document(env: &Env, home: &Path, mutate: impl FnOnce(&mut Map<String, Value>) -> Result<bool, String>) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    let _guard = CONFIG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let raw_path = config_path(env, home);
    let path = if raw_path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        match std::fs::canonicalize(&raw_path) {
            Ok(real) => real,
            Err(_) => match std::fs::read_link(&raw_path) {
                Ok(target) if target.is_absolute() => target,
                Ok(target) => raw_path.parent().map_or(target.clone(), |p| p.join(target)),
                Err(_) => raw_path,
            },
        }
    } else {
        raw_path
    };
    let shown = path.display().to_string();
    let text = crate::private_file::read_text(&path).map_err(|error| format!("Cannot read {shown}: {error}"))?;
    let mut document: Value = match text.as_deref() {
        Some(text) => {
            let parsed: Value = serde_json::from_str(text).map_err(|error| format!("{shown} is not valid JSON: {error}"))?;
            validate_config(&parsed, &shown)?;
            parsed
        }
        None => Value::Object(Default::default()),
    };
    let keys = document.as_object_mut().ok_or_else(|| format!("{shown} must contain a JSON object."))?;
    if let Some(events) = keys.get_mut("events") {
        rename_smscli(events);
    }
    if !mutate(keys)? {
        return Ok(());
    }
    validate_config(&document, &shown)?;
    let written = |error: std::io::Error| format!("Cannot write {shown}: {error}");
    if let Some(directory) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(directory).map_err(written)?;
    }
    crate::private_file::write_json_atomic(&path, &document).map_err(written)
}

fn save_key(env: &Env, home: &Path, key: &str, value: Option<Value>) -> Result<(), String> {
    update_config_document(env, home, |keys| match value {
        Some(value) => {
            keys.insert(key.to_string(), value);
            Ok(true)
        }
        None => Ok(keys.shift_remove(key).is_some()),
    })
}

pub fn save_decision_model(env: &Env, home: &Path, named: Option<&str>) -> Result<(), String> {
    save_key(env, home, "decisionModel", named.map(|name| Value::String(name.to_string())))
}

pub fn merge_events_and_sources(
    env: &Env,
    home: &Path,
    events: &BTreeMap<String, Vec<String>>,
    sources: &BTreeMap<String, Value>,
    overwrite_existing: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut added_events = Vec::new();
    let mut added_sources = Vec::new();
    update_config_document(env, home, |keys| {
        let mut changed = false;
        if !events.is_empty() {
            let entry = keys.entry("events".to_string()).or_insert_with(|| Value::Object(Default::default()));
            let map = entry.as_object_mut().ok_or_else(|| "\"events\" must be a JSON object.".to_string())?;
            for (name, argv) in events {
                let val = Value::Array(argv.iter().map(|s| Value::String(s.clone())).collect());
                if (overwrite_existing || !map.contains_key(name)) && map.get(name) != Some(&val) {
                    map.insert(name.clone(), val);
                    added_events.push(name.clone());
                    changed = true;
                }
            }
        }
        if !sources.is_empty() {
            let entry = keys.entry("sources".to_string()).or_insert_with(|| Value::Object(Default::default()));
            let map = entry.as_object_mut().ok_or_else(|| "\"sources\" must be a JSON object.".to_string())?;
            for (name, spec) in sources {
                if (overwrite_existing || !map.contains_key(name)) && map.get(name) != Some(spec) {
                    map.insert(name.clone(), spec.clone());
                    added_sources.push(name.clone());
                    changed = true;
                }
            }
        }
        Ok(changed)
    })?;
    Ok((added_events, added_sources))
}

pub fn remove_events_and_sources(env: &Env, home: &Path, event_names: &[&str], source_names: &[&str]) -> Result<(Vec<String>, Vec<String>), String> {
    let mut removed_events = Vec::new();
    let mut removed_sources = Vec::new();
    update_config_document(env, home, |keys| {
        let mut changed = false;
        if let Some(map) = keys.get_mut("events").and_then(Value::as_object_mut) {
            for &name in event_names {
                if map.shift_remove(name).is_some() {
                    removed_events.push(name.to_string());
                    changed = true;
                }
            }
            if map.is_empty() {
                keys.shift_remove("events");
            }
        }
        if let Some(map) = keys.get_mut("sources").and_then(Value::as_object_mut) {
            for &name in source_names {
                if map.shift_remove(name).is_some() {
                    removed_sources.push(name.to_string());
                    changed = true;
                }
            }
            if map.is_empty() {
                keys.shift_remove("sources");
            }
        }
        Ok(changed)
    })?;
    Ok((removed_events, removed_sources))
}

pub fn save_reminders_enabled(env: &Env, home: &Path, enabled: bool) -> Result<(), String> {
    update_config_document(env, home, |keys| {
        if enabled {
            if let Some(fy) = keys.get_mut("forYou").and_then(Value::as_object_mut)
                && fy.shift_remove("reminders").is_some()
            {
                if fy.is_empty() {
                    keys.shift_remove("forYou");
                }
                return Ok(true);
            }
            return Ok(false);
        }
        let entry = keys.entry("forYou".to_string()).or_insert_with(|| Value::Object(Default::default()));
        let map = entry.as_object_mut().ok_or_else(|| "\"forYou\" must be a JSON object.".to_string())?;
        if map.get("reminders") == Some(&Value::Bool(false)) {
            return Ok(false);
        }
        map.insert("reminders".to_string(), Value::Bool(false));
        Ok(true)
    })
}

/// Preview which keys in `~/.config/ghost/config.json` are not yet present in `~/.config/for-you/config.json`.
pub fn ghost_config_importable_keys(env: &Env, home: &Path) -> Vec<String> {
    let ghost_cfg = base_dir(env, Base::Config, home).join("ghost").join("config.json");
    let Ok(Some(text)) = crate::private_file::read_text(&ghost_cfg) else { return Vec::new() };
    let Ok(Value::Object(ghost_obj)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let dst_path = config_path(env, home);
    let dst_obj = crate::private_file::read_text(&dst_path)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut keys = Vec::new();
    for key in ["decisionModel", "forYou"] {
        if ghost_obj.contains_key(key) && !dst_obj.contains_key(key) {
            keys.push(key.to_string());
        }
    }
    for key in ["events", "sources"] {
        if let Some(src_map) = ghost_obj.get(key).and_then(Value::as_object) {
            let dst_map = dst_obj.get(key).and_then(Value::as_object);
            for name in src_map.keys() {
                if !dst_map.is_some_and(|m| m.contains_key(name)) {
                    keys.push(format!("{key}.{name}"));
                }
            }
        }
    }
    keys
}

/// Import `events`, `sources`, `decisionModel`, and `forYou` from an existing `~/.config/ghost/config.json`
/// without overwriting already-configured keys in `~/.config/for-you/config.json`.
pub fn import_from_ghost_config(env: &Env, home: &Path) -> Result<Vec<String>, String> {
    let ghost_cfg = base_dir(env, Base::Config, home).join("ghost").join("config.json");
    let Some(text) = crate::private_file::read_text(&ghost_cfg).map_err(|e| format!("Cannot read {}: {e}", ghost_cfg.display()))? else {
        return Ok(Vec::new());
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|e| format!("{} is not valid JSON: {e}", ghost_cfg.display()))?;
    let Some(obj) = parsed.as_object() else {
        return Ok(Vec::new());
    };
    let mut imported = Vec::new();
    update_config_document(env, home, |keys| {
        let mut changed = false;
        for key in ["decisionModel", "forYou"] {
            if let Some(val) = obj.get(key)
                && !keys.contains_key(key)
            {
                let mut migrated = val.clone();
                // Explicit Ghost migration: preserve Ghost as the background auto-review handler
                // only when importing `forYou.autoReviewAt` from Ghost's own config.
                if key == "forYou"
                    && let Some(fy) = migrated.as_object_mut()
                    && fy.contains_key("autoReviewAt")
                    && !fy.contains_key("autoReviewCommand")
                {
                    fy.insert("autoReviewCommand".to_string(), serde_json::json!(["ghost", "say", "--aside", "-q", "--", "{prompt}"]));
                }
                keys.insert(key.to_string(), migrated);
                imported.push(key.to_string());
                changed = true;
            }
        }
        for key in ["events", "sources"] {
            if let Some(src_map) = obj.get(key).and_then(Value::as_object) {
                let dst = keys.entry(key.to_string()).or_insert_with(|| Value::Object(Default::default()));
                if let Some(dst_map) = dst.as_object_mut() {
                    for (name, val) in src_map {
                        if !dst_map.contains_key(name) {
                            dst_map.insert(name.clone(), val.clone());
                            imported.push(format!("{key}.{name}"));
                            changed = true;
                        }
                    }
                }
            }
        }
        Ok(changed)
    })?;
    Ok(imported)
}

pub fn load_config(overrides: &Overrides, env: &Env, home: &Path) -> Result<DaemonConfig, String> {
    let cfg_path = overrides.config_path.clone().unwrap_or_else(|| config_path(env, home));
    let file = read_config_file(&cfg_path)?.unwrap_or_default();
    let env_port = var(env, "FOR_YOU_PORT")
        .map(|raw| raw.parse::<u16>().map_err(|_| format!("Invalid port from FOR_YOU_PORT: {}", Value::String(raw.to_string()))))
        .transpose()?;
    let port = overrides.port.or(env_port).or(file.port).unwrap_or(DEFAULT_PORT);
    let raw_home = overrides
        .home
        .clone()
        .or_else(|| var(env, "FOR_YOU_HOME").map(str::to_string))
        .or(file.home)
        .unwrap_or_else(|| default_home(env, home).to_string_lossy().into_owned());
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    Ok(DaemonConfig {
        port,
        home: resolve(&cwd, &expand_home(&raw_home, home)),
        config_path: cfg_path,
        decision_model: file.decision_model,
        agent_command: file.agent_command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn smscli_of_an_older_config_is_gmsgcli() {
        let dir = std::env::temp_dir().join(format!("for-you-smscli-{}", crate::random::uuid()));
        let path = dir.join(".config/for-you/config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let env = Env::new();
        std::fs::write(&path, json!({ "events": { "sms": ["smscli", "watch", "--include-mine"], "whatsapp": ["wacli", "watch"] } }).to_string())
            .unwrap();
        let events = read_events(&path).unwrap();
        assert_eq!(events.keys().collect::<Vec<_>>(), ["google-messages", "whatsapp"]);
        assert_eq!(events["google-messages"], ["gmsgcli", "watch", "--include-mine"]);
        // Connecting it again adds no second one, and disconnecting it finds it.
        let (added, _) = merge_events_and_sources(&env, &dir, &events, &Default::default(), false).unwrap();
        assert!(added.is_empty(), "{added:?}");
        assert_eq!(remove_events_and_sources(&env, &dir, &["google-messages"], &[]).unwrap().0, ["google-messages"]);
        assert_eq!(read_events(&path).unwrap().keys().collect::<Vec<_>>(), ["whatsapp"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_defaults_validates_agent_command_and_imports_ghost_config() {
        let dir = std::env::temp_dir().join(format!("for-you-config-{}", crate::random::uuid()));
        let env = Env::new();
        let cfg = load_config(&Overrides::default(), &env, &dir).unwrap();
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.home, dir.join(".local/share/for-you"));

        std::fs::create_dir_all(dir.join(".config/ghost")).unwrap();
        std::fs::write(
            dir.join(".config/ghost/config.json"),
            json!({
                "model": "agy",
                "decisionModel": "google/gemini-decision-2",
                "events": { "whatsapp": ["wacli", "watch"] },
                "sources": { "mail": { "command": ["cloudmail", "inbox", "--json"] } },
                "forYou": { "autoReviewAt": 10 }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!ghost_config_importable_keys(&env, &dir).is_empty());
        let imported = import_from_ghost_config(&env, &dir).unwrap();
        assert!(imported.iter().any(|k| k == "decisionModel"));
        assert!(imported.iter().any(|k| k == "events.whatsapp"));
        assert!(imported.iter().any(|k| k == "sources.mail"));
        assert!(ghost_config_importable_keys(&env, &dir).is_empty());

        let loaded = load_config(&Overrides::default(), &env, &dir).unwrap();
        assert_eq!(loaded.decision_model.as_deref(), Some("google/gemini-decision-2"));
        assert_eq!(read_events(&loaded.config_path).unwrap().len(), 1);
        assert_eq!(read_sources(&loaded.config_path).unwrap().len(), 1);
        let fy = read_for_you_config(&loaded.config_path).unwrap();
        assert!(fy.reminders);
        assert_eq!(fy.auto_review_at, Some(10));
        assert_eq!(fy.batch_settle, Duration::from_secs(DEFAULT_BATCH_SETTLE_SECS));
        assert_eq!(fy.batch_max_wait, Duration::from_secs(DEFAULT_BATCH_MAX_WAIT_SECS));
        assert_eq!(
            fy.auto_review_command.as_deref(),
            Some(&["ghost".to_string(), "say".to_string(), "--aside".to_string(), "-q".to_string(), "--".to_string(), "{prompt}".to_string()][..])
        );

        let custom = validate_config(&json!({ "forYou": { "batchSettleSeconds": 45, "batchMaxWaitSeconds": 900 } }), "config.json").unwrap();
        assert_eq!(custom.for_you.batch_settle, Duration::from_secs(45));
        assert_eq!(custom.for_you.batch_max_wait, Duration::from_secs(900));
        assert!(validate_config(&json!({ "forYou": { "batchSettleSeconds": 601 } }), "config.json").is_err());
        assert!(validate_config(&json!({ "forYou": { "batchMaxWaitSeconds": 3601 } }), "config.json").is_err());

        save_reminders_enabled(&env, &dir, false).unwrap();
        assert!(!read_for_you_config(&loaded.config_path).unwrap().reminders);
        save_reminders_enabled(&env, &dir, true).unwrap();
        let fy = read_for_you_config(&loaded.config_path).unwrap();
        assert!(fy.reminders);
        assert_eq!(fy.auto_review_at, Some(10));
        assert_eq!(fy.batch_settle, Duration::from_secs(DEFAULT_BATCH_SETTLE_SECS));
        assert_eq!(fy.batch_max_wait, Duration::from_secs(DEFAULT_BATCH_MAX_WAIT_SECS));
        assert_eq!(
            fy.auto_review_command.as_deref(),
            Some(&["ghost".to_string(), "say".to_string(), "--aside".to_string(), "-q".to_string(), "--".to_string(), "{prompt}".to_string()][..])
        );

        let custom = validate_config(&json!({ "forYou": { "batchSettleSeconds": 45, "batchMaxWaitSeconds": 900 } }), "config.json").unwrap();
        assert_eq!(custom.for_you.batch_settle, Duration::from_secs(45));
        assert_eq!(custom.for_you.batch_max_wait, Duration::from_secs(900));
        assert!(validate_config(&json!({ "forYou": { "batchSettleSeconds": 601 } }), "config.json").is_err());
        assert!(validate_config(&json!({ "forYou": { "batchMaxWaitSeconds": 3601 } }), "config.json").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inotify_config_store_hot_reloads_atomic_renames_creates_and_keeps_valid_on_bad_json() {
        let dir = std::env::temp_dir().join(format!("for-you-config-watch-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("nested/for-you/config.json");
        let stop = Abort::new();
        let store = ConfigStore::watch(cfg_path.clone(), stop.clone());
        let initial = store.snapshot();
        assert!(initial.error.is_none());
        assert!(initial.config.sources.is_empty());

        // Repeated current() reads return the exact same Arc<ConfigFile> with zero disk I/O.
        let a = store.current();
        let b = store.current();
        assert!(Arc::ptr_eq(&a, &b));

        // Creating parent directories + atomic write wakes inotify watcher immediately.
        let seen = initial.generation;
        let waiter_store = store.clone();
        let waiter_stop = stop.clone();
        let waiter = std::thread::spawn(move || waiter_store.wait_update(seen, &waiter_stop));
        std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        crate::private_file::write_json_atomic(
            &cfg_path,
            &json!({ "sources": { "mail": { "command": ["cloudmail", "inbox", "--json"] } }, "forYou": { "reminders": false } }),
        )
        .unwrap();
        let updated = waiter.join().unwrap().expect("expected config update");
        assert!(updated.error.is_none());
        assert!(updated.config.sources.contains_key("mail"));
        assert!(!updated.config.for_you.reminders);
        assert_eq!(store.current().sources.len(), 1);

        // Corrupt write records an error while preserving the last valid Arc<ConfigFile>.
        let seen2 = updated.generation;
        let waiter_store = store.clone();
        let waiter_stop = stop.clone();
        let waiter = std::thread::spawn(move || waiter_store.wait_update(seen2, &waiter_stop));
        crate::private_file::write_text_atomic(&cfg_path, "{ invalid json").unwrap();
        let bad = waiter.join().unwrap().expect("expected error notification");
        assert!(bad.error.is_some());
        assert!(bad.config.sources.contains_key("mail"), "last valid config must stay active on parse error");

        // Atomic recovery clears the error and updates in-memory config.
        let seen3 = bad.generation;
        let waiter_store = store.clone();
        let waiter_stop = stop.clone();
        let waiter = std::thread::spawn(move || waiter_store.wait_update(seen3, &waiter_stop));
        crate::private_file::write_json_atomic(
            &cfg_path,
            &json!({
                "agentCommand": ["agy", "-i", "{prompt}"],
                "forYou": { "autoReviewAt": 5, "autoReviewCommand": ["claude", "-p", "{prompt}"] }
            }),
        )
        .unwrap();
        let recovered = waiter.join().unwrap().expect("expected recovery update");
        assert!(recovered.error.is_none());
        assert!(recovered.config.sources.is_empty());
        assert_eq!(recovered.config.agent_command.as_deref(), Some(&["agy".to_string(), "-i".to_string(), "{prompt}".to_string()][..]));
        assert_eq!(
            recovered.config.for_you.auto_review_command.as_deref(),
            Some(&["claude".to_string(), "-p".to_string(), "{prompt}".to_string()][..])
        );

        // Aborting wakes a blocked wait_update promptly and returns None.
        let seen4 = recovered.generation;
        let waiter_store = store.clone();
        let waiter_stop = stop.clone();
        let waiter = std::thread::spawn(move || waiter_store.wait_update(seen4, &waiter_stop));
        std::thread::sleep(Duration::from_millis(20));
        let t0 = std::time::Instant::now();
        stop.abort();
        assert!(waiter.join().unwrap().is_none());
        assert!(t0.elapsed() < Duration::from_millis(500));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
