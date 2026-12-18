//! `foryou setup` core: detects daemon, decision model, and companion CLI status,
//! manages the local `ghost-decision-0.8b` CPU service (`127.0.0.1:9932`) with
//! atomic model updates/rollback, generates minimal one-command selective app
//! installs, and wires `events` and `sources` in `~/.config/foryou/config.json`.
use crate::abort::Abort;
use crate::config::{self, Overrides};
use crate::decision_client;
use crate::env::{Env, var, which};
use crate::http::{Address, ClientRequest, send};
use crate::private_file;
use crate::process::{ProcessOptions, run_process};
use crate::xdg::{Base, base_dir};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DECISION_MODEL_REPO: &str = "ferdous/ghost-decision-0.8b-GGUF";
pub const DECISION_MODEL_FILE: &str = "ghost-decision-0.8b-Q8_0.gguf";
pub const DECISION_MODEL_ALIAS: &str = "ghost-decision-0.8b";
pub const DECISION_MODEL_URL: &str = "https://huggingface.co/ferdous/ghost-decision-0.8b-GGUF/resolve/main/ghost-decision-0.8b-Q8_0.gguf";
pub const DECISION_MODEL_SUMS_URL: &str = "https://huggingface.co/ferdous/ghost-decision-0.8b-GGUF/resolve/main/SHA256SUMS";
pub const DECISION_MODEL_SHA256: &str = "6e2c60cef360dd57560a33faa12e319e42b03a279a7544f4af704de829208d53";
pub const DECISION_MODEL_SIZE: &str = "774 MiB";
pub const DECISION_DEFAULT_PORT: u16 = 9932;
pub const GOOGLE_AI_STUDIO_KEY_URL: &str = "https://aistudio.google.com/apikey";
pub const GWSCLI_OAUTH_URL: &str = "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=desktop&isAgent=true";

const LLAMA_RELEASE: &str = "b13171";
const LLAMA_ARM64_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b13171/llama-b13171-bin-ubuntu-arm64.tar.gz";
const LLAMA_ARM64_SHA256: &str = "3e4742f96a224d3e28f5eddb9e35dbe69927e63f9abde50fd42231038c4e237d";
const LLAMA_X64_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b13171/llama-b13171-bin-ubuntu-x64.tar.gz";
const LLAMA_X64_SHA256: &str = "9dfd06783e12d2d03db426fa77497f380acea847b8b3ce1c24b9d6b11b401e9b";

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const HEALTH_WAIT: Duration = Duration::from_secs(25);

/// How an optional companion app is installed on Omarchy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// `messages/install.sh | sudo bash -s -- <pkg...>`
    MessagesPkg(&'static str),
    /// `icloud/install.sh | sudo bash -s -- icloud-mail icloud-calendar icloud-reminders icloud-notes`
    IcloudCore,
    /// `cloudmail/install.sh | sudo bash`
    Cloudmail,
    /// `omarchy pkg add <pkg...>`
    OmarchyPkg(&'static str),
    /// Google Workspace CLI installer + telemetry off + skill install (no sudo).
    Gwscli,
}

impl InstallKind {
    pub fn needs_sudo(self) -> bool {
        !matches!(self, Self::Gwscli)
    }
}

/// One optional companion app integration supported by `foryou setup`.
#[derive(Clone, Copy, Debug)]
pub struct AppSpec {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub cli: &'static str,
    pub aliases: &'static [&'static str],
    pub sync_service: Option<&'static str>,
    pub install: InstallKind,
    pub auth_hint: &'static str,
    pub auth_argv: &'static [&'static str],
    pub oauth_url: Option<&'static str>,
    pub event_names: &'static [&'static str],
    pub source_names: &'static [&'static str],
}

pub const APPS: &[AppSpec] = &[
    AppSpec {
        id: "whatsapp",
        group: "chats",
        label: "WhatsApp",
        cli: "wacli",
        aliases: &["wacli", "wa"],
        sync_service: Some("wacli-sync"),
        install: InstallKind::MessagesPkg("wacli"),
        auth_hint: "wacli auth && systemctl --user enable --now wacli-sync",
        auth_argv: &["wacli", "auth"],
        oauth_url: None,
        event_names: &["whatsapp"],
        source_names: &[],
    },
    AppSpec {
        id: "telegram",
        group: "chats",
        label: "Telegram",
        cli: "tgcli",
        aliases: &["tgcli", "tg"],
        sync_service: Some("tgcli-sync"),
        install: InstallKind::MessagesPkg("tgcli"),
        auth_hint: "tgcli auth && systemctl --user enable --now tgcli-sync",
        auth_argv: &["tgcli", "auth"],
        oauth_url: None,
        event_names: &["telegram"],
        source_names: &[],
    },
    AppSpec {
        id: "signal",
        group: "chats",
        label: "Signal",
        cli: "sigcli",
        aliases: &["sigcli", "sig"],
        sync_service: Some("sigcli-sync"),
        install: InstallKind::MessagesPkg("sigcli"),
        auth_hint: "sigcli auth && systemctl --user enable --now sigcli-sync",
        auth_argv: &["sigcli", "auth"],
        oauth_url: None,
        event_names: &["signal"],
        source_names: &[],
    },
    AppSpec {
        id: "icloud",
        group: "mail",
        label: "iCloud (Mail, Calendar, Reminders, Notes)",
        cli: "icloud",
        aliases: &["apple", "notes"],
        sync_service: None,
        install: InstallKind::IcloudCore,
        auth_hint: "icloud auth login",
        auth_argv: &["icloud", "auth", "login"],
        oauth_url: None,
        event_names: &["icloud-mail", "icloud-calendar", "icloud-reminders"],
        source_names: &["icloud-mail", "icloud-cal"],
    },
    AppSpec {
        id: "gmail",
        group: "mail",
        label: "Gmail & Google Calendar",
        cli: "gwscli",
        aliases: &["gwscli", "google", "gcal"],
        sync_service: None,
        install: InstallKind::Gwscli,
        auth_hint: "gwscli auth setup --oauth_client_file=<client.json> && gwscli auth login gmail calendar",
        auth_argv: &[],
        oauth_url: Some(GWSCLI_OAUTH_URL),
        event_names: &[],
        source_names: &["gmail", "gcal"],
    },
    AppSpec {
        id: "hey",
        group: "mail",
        label: "HEY Mail",
        cli: "hey",
        aliases: &["hey-cli"],
        sync_service: None,
        install: InstallKind::OmarchyPkg("hey-cli"),
        auth_hint: "hey auth login",
        auth_argv: &["hey", "auth", "login"],
        oauth_url: None,
        event_names: &["hey"],
        source_names: &["hey"],
    },
    AppSpec {
        id: "cloudmail",
        group: "mail",
        label: "Cloudmail",
        cli: "cloudmail",
        aliases: &["cmail"],
        sync_service: None,
        install: InstallKind::Cloudmail,
        auth_hint: "cloudmail init",
        auth_argv: &["cloudmail", "init"],
        oauth_url: None,
        event_names: &["cloudmail"],
        source_names: &["cloudmail"],
    },
    AppSpec {
        id: "github",
        group: "code",
        label: "GitHub (Notifications & PR reviews)",
        cli: "gh",
        aliases: &["gh", "github-cli"],
        sync_service: None,
        install: InstallKind::OmarchyPkg("github-cli"),
        auth_hint: "gh auth login",
        auth_argv: &["gh", "auth", "login"],
        oauth_url: None,
        event_names: &[],
        source_names: &["github", "github-prs"],
    },
];

pub fn find_app(token: &str) -> Option<&'static AppSpec> {
    let norm = token.trim().to_ascii_lowercase();
    APPS.iter().find(|spec| spec.id == norm || spec.cli == norm || spec.aliases.contains(&norm.as_str()))
}

/// Resolve a comma- or space-separated list of app names/numbers/aliases (plus `all`/`ready`/`none`).
pub fn parse_app_selection(raw: &str, ready_ids: &[String]) -> Result<Vec<&'static AppSpec>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("skip") {
        return Ok(Vec::new());
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(APPS.iter().collect());
    }
    if trimmed.eq_ignore_ascii_case("ready") {
        return Ok(APPS.iter().filter(|a| ready_ids.iter().any(|r| r == a.id)).collect());
    }
    let mut picked = Vec::new();
    let mut seen = BTreeSet::new();
    for part in trimmed.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        let spec = if let Ok(num) = part.parse::<usize>() {
            num.checked_sub(1)
                .and_then(|idx| APPS.get(idx))
                .ok_or_else(|| format!("Unknown app number \"{part}\": pick numbers from 1 to {} or app names.", APPS.len()))?
        } else {
            find_app(part).ok_or_else(|| {
                let valid: Vec<&str> = APPS.iter().map(|a| a.id).collect();
                format!("Unknown app \"{part}\". Available apps: {}.", valid.join(", "))
            })?
        };
        if seen.insert(spec.id) {
            picked.push(spec);
        }
    }
    Ok(picked)
}

/// Default `events` entries Ghost adds when connecting `app_id`.
pub fn default_events_for(app_id: &str) -> BTreeMap<String, Vec<String>> {
    let v = |words: &[&str]| words.iter().map(|w| (*w).to_string()).collect();
    match app_id {
        "whatsapp" => BTreeMap::from([("whatsapp".into(), v(&["wacli", "watch", "--include-mine"]))]),
        "telegram" => BTreeMap::from([("telegram".into(), v(&["tgcli", "watch", "--include-mine"]))]),
        "signal" => BTreeMap::from([("signal".into(), v(&["sigcli", "watch", "--include-mine"]))]),
        "icloud" => BTreeMap::from([
            ("icloud-mail".into(), v(&["icloud", "mail", "watch"])),
            ("icloud-calendar".into(), v(&["icloud", "calendar", "watch"])),
            ("icloud-reminders".into(), v(&["icloud", "reminders", "watch"])),
        ]),
        "hey" => BTreeMap::from([(
            "hey".into(),
            v(&["hey", "watch", "--json", "--box", "imbox", "--events", "new,updated,deleted,resync", "--since", "{since}"]),
        )]),
        "cloudmail" => BTreeMap::from([("cloudmail".into(), v(&["cloudmail", "watch"]))]),
        _ => BTreeMap::new(),
    }
}

/// Default `sources` entries Ghost adds when connecting `app_id`.
/// Every source with destructive actions starts in `"dryRun": true` shadow mode.
pub fn default_sources_for(app_id: &str) -> BTreeMap<String, Value> {
    match app_id {
        "icloud" => BTreeMap::from([
            (
                "icloud-mail".into(),
                json!({
                    "command": ["icloud", "mail", "list", "--unread", "--quiet"],
                    "every": "5m",
                    "on": "icloud-mail",
                    "actions": {
                        "archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "archive"],
                        "trash": ["icloud", "mail", "delete", "{id}"]
                    },
                    "auto": { "archive": 0.90 },
                    "dryRun": true
                }),
            ),
            (
                "icloud-cal".into(),
                json!({
                    "command": ["icloud", "calendar", "list", "--range", "today", "--quiet"],
                    "every": "30m",
                    "on": "icloud-calendar"
                }),
            ),
        ]),
        "gmail" => BTreeMap::from([
            (
                "gmail".into(),
                json!({
                    "command": ["gwscli", "gmail", "search_threads", "--query", "is:unread in:inbox"],
                    "every": "5m",
                    "openUrl": "https://mail.google.com/mail/u/0/#inbox/{id}",
                    "actions": {
                        "archive": ["gwscli", "gmail", "unlabel_thread", "--threadId", "{id}", "--labelIds", "INBOX"],
                        "undo_archive": ["gwscli", "gmail", "label_thread", "--threadId", "{id}", "--labelIds", "INBOX"],
                        "spam": ["gwscli", "gmail", "mark_thread_spam", "--threadId", "{id}"],
                        "trash": ["gwscli", "gmail", "trash_thread", "--threadId", "{id}"]
                    },
                    "auto": { "archive": 0.90 },
                    "dryRun": true
                }),
            ),
            (
                "gcal".into(),
                json!({
                    "command": ["gwscli", "calendar", "list_events", "--pageSize", "15"],
                    "every": "15m"
                }),
            ),
        ]),
        "hey" => BTreeMap::from([(
            "hey".into(),
            json!({
                "command": ["hey", "box", "view", "imbox", "--quiet", "--jq", "[.postings[] | select(.seen != true)]"],
                "every": "30m",
                "on": "hey",
                "actions": {
                    "archive": ["hey", "move", "--to", "feed", "{id}"],
                    "undo_archive": ["hey", "move", "--to", "imbox", "{id}"],
                    "spam": ["hey", "spam", "{id}"],
                    "trash": ["hey", "trash", "{id}"]
                },
                "auto": { "archive": 0.90 },
                "dryRun": true
            }),
        )]),
        "cloudmail" => BTreeMap::from([(
            "cloudmail".into(),
            json!({
                "command": ["cloudmail", "inbox", "--unread", "--quiet"],
                "every": "30m",
                "on": "cloudmail",
                "actions": {
                    "archive": ["cloudmail", "thread", "archive", "{id}"],
                    "undo_archive": ["cloudmail", "thread", "unarchive", "{id}"],
                    "block": ["cloudmail", "screener", "block", "{from}"]
                },
                "auto": { "archive": 0.90 },
                "dryRun": true
            }),
        )]),
        "github" => BTreeMap::from([
            (
                "github".into(),
                json!({
                    "command": ["gh", "api", "notifications?participating=true"],
                    "every": "5m",
                    "actions": {
                        "archive": ["gh", "api", "-X", "PATCH", "notifications/threads/{id}"]
                    },
                    "dryRun": true
                }),
            ),
            (
                "github-prs".into(),
                json!({
                    "command": ["gh", "search", "prs", "--review-requested=@me", "--state=open", "--json", "url,title,repository,author,updatedAt"],
                    "every": "15m"
                }),
            ),
        ]),
        _ => BTreeMap::new(),
    }
}

/// One batched shell command that installs ONLY the requested missing apps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub apps: Vec<String>,
    pub command: Option<String>,
    pub needs_sudo: bool,
}

pub fn build_install_plan(missing: &[&AppSpec]) -> InstallPlan {
    let mut messages_pkgs: Vec<&str> = Vec::new();
    let mut omarchy_pkgs: Vec<&str> = Vec::new();
    let mut want_icloud = false;
    let mut want_cloudmail = false;
    let mut want_gwscli = false;
    let mut apps = Vec::new();

    for spec in missing {
        apps.push(spec.id.to_string());
        match spec.install {
            InstallKind::MessagesPkg(pkg) => {
                if !messages_pkgs.contains(&pkg) {
                    messages_pkgs.push(pkg);
                }
            }
            InstallKind::IcloudCore => want_icloud = true,
            InstallKind::Cloudmail => want_cloudmail = true,
            InstallKind::OmarchyPkg(pkg) => {
                if !omarchy_pkgs.contains(&pkg) {
                    omarchy_pkgs.push(pkg);
                }
            }
            InstallKind::Gwscli => want_gwscli = true,
        }
    }

    let mut parts: Vec<String> = Vec::new();
    let mut needs_sudo = false;

    if !messages_pkgs.is_empty() {
        needs_sudo = true;
        parts.push(format!("curl -fsSL https://ferdousbhai.com/messages/install.sh | sudo bash -s -- {}", messages_pkgs.join(" ")));
    }
    if want_icloud {
        needs_sudo = true;
        parts.push(
            "curl -fsSL https://ferdousbhai.com/icloud/install.sh | sudo bash -s -- icloud-mail icloud-calendar icloud-reminders icloud-notes"
                .to_string(),
        );
    }
    if want_cloudmail {
        needs_sudo = true;
        parts.push("curl -fsSL https://ferdousbhai.com/cloudmail/install.sh | sudo bash".to_string());
    }
    if !omarchy_pkgs.is_empty() {
        needs_sudo = true;
        parts.push(format!("omarchy pkg add {}", omarchy_pkgs.join(" ")));
    }
    if want_gwscli {
        parts.push(
            r#"tmp=$(mktemp -d) && curl -fsSL -o "$tmp/install.sh" https://dl.google.com/workspace-cli/install.sh && bash "$tmp/install.sh" && rm -rf "$tmp" && gwscli logging off && gwscli skills install --dir ~/.agents/skills"#
                .to_string(),
        );
    }

    let command = if parts.is_empty() { None } else { Some(parts.join(" && ")) };
    InstallPlan { apps, command, needs_sudo }
}

/// Live status of one optional app on this machine.
#[derive(Clone, Debug)]
pub struct AppStatus {
    pub spec: &'static AppSpec,
    pub installed: bool,
    pub authenticated: bool,
    pub sync_running: Option<bool>,
    pub configured: bool,
    pub detail: String,
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Wrap an interactive shell command in Omarchy's floating terminal launcher when available,
/// so AI agents can launch sudo/QR/OAuth sign-in flows cleanly without ever reading secrets.
pub fn wrap_terminal_command(command: &str, env: &Env) -> String {
    if which("omarchy-launch-floating-terminal-with-presentation", env).is_some() {
        format!("omarchy-launch-floating-terminal-with-presentation {}", shell_single_quote(command))
    } else {
        command.to_string()
    }
}

/// Best-effort open a URL in the user's browser (interactive human wizard helper only).
pub fn open_url_in_browser(url: &str, env: &Env) -> bool {
    let launcher = which("omarchy-launch-browser", env).or_else(|| which("xdg-open", env));
    let Some(bin) = launcher else { return false };
    Command::new(bin).arg(url).env_clear().envs(env.iter()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
}

/// Find the newest downloaded Google OAuth Desktop client JSON in `~/Downloads/` (`client_secret*.json`).
pub fn find_latest_google_oauth_client(home: &Path) -> Option<PathBuf> {
    let downloads = home.join("Downloads");
    let entries = std::fs::read_dir(downloads).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with("client_secret") && name.ends_with(".json")) || !path.is_file() {
            continue;
        }
        let mtime = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

/// Inspect built-in local Markdown directories (`~/Documents/Reminders` and `~/Documents/Notes`).
pub fn probe_local_files(env: &Env, home: &Path) -> Value {
    let docs = crate::xdg::documents_dir(env, home);
    let reminders_dir = docs.join("Reminders");
    let notes_dir = docs.join("Notes");
    let fy_cfg = config::read_for_you_config(&config::config_path(env, home)).unwrap_or_default();
    let reminder_files = std::fs::read_dir(&reminders_dir)
        .ok()
        .map(|entries| entries.flatten().filter(|e| e.path().is_file() && e.path().extension().and_then(|x| x.to_str()) == Some("md")).count())
        .unwrap_or(0);
    json!({
        "reminders": {
            "optional": true,
            "path": reminders_dir.display().to_string(),
            "exists": reminders_dir.is_dir(),
            "fileCount": reminder_files,
            "enabled": fy_cfg.reminders,
            "toggleHint": "Pass --no-reminders or --reminders to `foryou setup` (stored at forYou.reminders in config.json).",
        },
        "notes": {
            "optional": true,
            "path": notes_dir.display().to_string(),
            "exists": notes_dir.is_dir(),
            "autoScanned": false,
            "note": "Notes/ is never auto-scanned or indexed for privacy; optional iCloud Notes sync is included if you enable the `icloud` app.",
        }
    })
}

/// Inspect whether the Omarchy bar plugin and universal agent skill are installed.
pub fn probe_integrations(env: &Env, home: &Path) -> Value {
    let plugin_dir = base_dir(env, Base::Config, home).join("omarchy/plugins/ferdousbhai.foryou");
    let skill_path = home.join(".agents/skills/foryou/SKILL.md");
    json!({
        "barPlugin": {
            "installed": plugin_dir.join("manifest.json").is_file(),
            "path": plugin_dir.display().to_string(),
        },
        "agentSkill": {
            "installed": skill_path.is_file(),
            "path": skill_path.display().to_string(),
            "installCommand": "foryou skill install",
        }
    })
}

impl AppStatus {
    pub fn to_json(&self, env: &Env) -> Value {
        let one = build_install_plan(&[self.spec]);
        json!({
            "id": self.spec.id,
            "group": self.spec.group,
            "label": self.spec.label,
            "cli": self.spec.cli,
            "optional": true,
            "installed": self.installed,
            "authenticated": self.authenticated,
            "syncRunning": self.sync_running,
            "configured": self.configured,
            "detail": self.detail,
            "installCommand": one.command,
            "terminalInstallCommand": one.command.as_deref().map(|c| wrap_terminal_command(c, env)),
            "needsSudo": self.spec.install.needs_sudo(),
            "authCommand": self.spec.auth_hint,
            "terminalAuthCommand": wrap_terminal_command(self.spec.auth_hint, env),
            "oauthUrl": self.spec.oauth_url,
            "authInteractive": true,
        })
    }
}

fn run_quick(argv: &[&str], env: &Env) -> Option<(i32, String, String)> {
    let mut out = String::new();
    let abort = Abort::new();
    let res = run_process(
        ProcessOptions { argv, cwd: Path::new("/"), env, abort: &abort, timeout: Some(PROBE_TIMEOUT), stdin: None, merge_stderr: false, tick: false },
        |chunk| {
            if out.len() < 64 * 1024 {
                out.push_str(chunk);
            }
        },
    );
    Some((res.code?, out, res.stderr))
}

fn probe_messages_doctor(cli: &str, env: &Env) -> (bool, Option<bool>, String) {
    let Some((code, stdout, _)) = run_quick(&[cli, "doctor", "--json"], env) else {
        return (false, None, "check timed out".to_string());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&stdout) else {
        return (false, None, if code == 0 { "not linked".into() } else { "check failed".into() });
    };
    let accounts = parsed["data"]["accounts"].as_array().map(Vec::as_slice).unwrap_or_default();
    let linked = accounts.iter().filter(|a| a["linked"] == Value::Bool(true)).count();
    let sync = parsed["data"]["sync_running"].as_bool();
    if linked == 0 {
        (false, sync, "not linked".to_string())
    } else {
        let acct_word = if linked == 1 { "1 account linked".to_string() } else { format!("{linked} accounts linked") };
        let detail = if sync == Some(false) { format!("{acct_word} (sync stopped)") } else { acct_word };
        (true, sync, detail)
    }
}

fn probe_one_app(spec: &'static AppSpec, env: &Env, configured_events: &BTreeSet<String>, configured_sources: &BTreeSet<String>) -> AppStatus {
    let configured =
        spec.event_names.iter().any(|n| configured_events.contains(*n)) || spec.source_names.iter().any(|n| configured_sources.contains(*n));
    let installed = which(spec.cli, env).is_some();
    if !installed {
        return AppStatus { spec, installed: false, authenticated: false, sync_running: None, configured, detail: "not installed".to_string() };
    }

    let (authenticated, sync_running, detail) = match spec.id {
        "whatsapp" | "telegram" | "signal" => probe_messages_doctor(spec.cli, env),
        "icloud" => match run_quick(&["icloud", "auth", "status", "--json"], env) {
            Some((_, stdout, _)) => match serde_json::from_str::<Value>(&stdout) {
                Ok(v) if v["data"]["signed_in"] == Value::Bool(true) => {
                    let who = v["data"]["apple_id"].as_str().unwrap_or("signed in").to_string();
                    (true, None, who)
                }
                _ => (false, None, "not signed in".to_string()),
            },
            None => (false, None, "check timed out".to_string()),
        },
        "gmail" => match run_quick(&["gwscli", "auth", "status"], env) {
            Some((0, stdout, _)) if stdout.contains("gmail") || stdout.contains("calendar") || stdout.contains("Granted") => {
                let mut scopes = Vec::new();
                if stdout.contains("gmail") {
                    scopes.push("gmail");
                }
                if stdout.contains("calendar") {
                    scopes.push("calendar");
                }
                let detail = if scopes.is_empty() { "signed in".to_string() } else { scopes.join(", ") };
                (true, None, detail)
            }
            _ => (false, None, "not signed in".to_string()),
        },
        "hey" => match run_quick(&["hey", "auth", "status", "--json"], env) {
            Some((_, stdout, _)) => match serde_json::from_str::<Value>(&stdout) {
                Ok(v) if v["data"]["authenticated"] == Value::Bool(true) && v["data"]["expired"] != Value::Bool(true) => {
                    (true, None, "signed in".to_string())
                }
                Ok(v) if v["data"]["expired"] == Value::Bool(true) => (false, None, "session expired".to_string()),
                _ => (false, None, "not signed in".to_string()),
            },
            None => (false, None, "check timed out".to_string()),
        },
        "cloudmail" => match run_quick(&["cloudmail", "status", "--json"], env) {
            Some((0, stdout, _)) => match serde_json::from_str::<Value>(&stdout) {
                Ok(v) if v["ok"] == Value::Bool(true) => (true, None, "connected".to_string()),
                _ => (false, None, "not configured".to_string()),
            },
            _ => (false, None, "not configured".to_string()),
        },
        "github" => match run_quick(&["gh", "auth", "status"], env) {
            Some((0, stdout, stderr)) => {
                let combined = format!("{stdout}\n{stderr}");
                let user = combined
                    .lines()
                    .find_map(|line| {
                        let (_, rest) = line.split_once("account ")?;
                        rest.split_whitespace().next().map(str::to_string)
                    })
                    .unwrap_or_else(|| "signed in".to_string());
                (true, None, user)
            }
            _ => (false, None, "not signed in".to_string()),
        },
        _ => (false, None, "unknown".to_string()),
    };

    AppStatus { spec, installed: true, authenticated, sync_running, configured, detail }
}

/// Probe all 8 companion apps in parallel (<400 ms typical).
pub fn probe_apps(env: &Env, home: &Path) -> Vec<AppStatus> {
    let cfg_path = config::config_path(env, home);
    let configured_events: BTreeSet<String> = config::read_events(&cfg_path).unwrap_or_default().into_keys().collect();
    let configured_sources: BTreeSet<String> = config::read_sources(&cfg_path).unwrap_or_default().into_keys().collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = APPS.iter().map(|spec| scope.spawn(|| probe_one_app(spec, env, &configured_events, &configured_sources))).collect();
        handles.into_iter().map(|h| h.join().expect("app probe thread")).collect()
    })
}

// ── Local decision model paths & lifecycle ──────────────────────────────

pub fn decision_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Data, home).join("foryou").join("decision")
}

pub fn model_path(env: &Env, home: &Path) -> PathBuf {
    decision_dir(env, home).join(DECISION_MODEL_FILE)
}

pub fn model_backup_path(env: &Env, home: &Path) -> PathBuf {
    decision_dir(env, home).join(format!("{DECISION_MODEL_FILE}.prev"))
}

pub fn runtime_dir(env: &Env, home: &Path) -> PathBuf {
    decision_dir(env, home).join("runtime")
}

pub fn managed_llama_server(env: &Env, home: &Path) -> PathBuf {
    runtime_dir(env, home).join("llama-server")
}

pub fn decision_unit_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("systemd").join("user").join("foryou-decision.service")
}

pub fn gemini_key_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("foryou").join("gemini-api-key")
}

pub fn decision_port(env: &Env) -> u16 {
    var(env, "FORYOU_DECISION_PORT")
        .or_else(|| var(env, "GHOST_DECISION_PORT"))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(DECISION_DEFAULT_PORT)
}

pub fn model_download_spec(env: &Env) -> (String, Option<String>) {
    match var(env, "FORYOU_DECISION_MODEL_URL").or_else(|| var(env, "GHOST_DECISION_MODEL_URL")) {
        Some(custom) => {
            (custom.to_string(), var(env, "FORYOU_DECISION_MODEL_SHA256").or_else(|| var(env, "GHOST_DECISION_MODEL_SHA256")).map(str::to_string))
        }
        None => (DECISION_MODEL_URL.to_string(), Some(DECISION_MODEL_SHA256.to_string())),
    }
}

pub fn runtime_download_spec(env: &Env) -> Result<(String, Option<String>, &'static str), String> {
    if let Some(custom) = var(env, "FORYOU_DECISION_RUNTIME_URL").or_else(|| var(env, "GHOST_DECISION_RUNTIME_URL")) {
        return Ok((
            custom.to_string(),
            var(env, "FORYOU_DECISION_RUNTIME_SHA256").or_else(|| var(env, "GHOST_DECISION_RUNTIME_SHA256")).map(str::to_string),
            "custom",
        ));
    }
    match std::env::consts::ARCH {
        "aarch64" => Ok((LLAMA_ARM64_URL.to_string(), Some(LLAMA_ARM64_SHA256.to_string()), "19 MB")),
        "x86_64" => Ok((LLAMA_X64_URL.to_string(), Some(LLAMA_X64_SHA256.to_string()), "23 MB")),
        other => Err(format!(
            "No prebuilt llama-server tarball for CPU architecture \"{other}\". Install llama.cpp ({LLAMA_RELEASE}+) on PATH or set FORYOU_DECISION_LLAMA_SERVER."
        )),
    }
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get().clamp(2, 6)).unwrap_or(4)
}

/// Render the hardened systemd user unit for the local decision model server.
pub fn render_decision_service(server_bin: &Path, model_file: &Path, port: u16, threads: usize) -> String {
    let quote = |p: &Path| {
        let s = p.to_string_lossy();
        if s.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
            format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
        } else {
            s.into_owned()
        }
    };
    format!(
        "[Unit]\n\
         Description=For you local decision model ({DECISION_MODEL_ALIAS})\n\
         Documentation=https://huggingface.co/{DECISION_MODEL_REPO}\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} -m {} --alias {DECISION_MODEL_ALIAS} --host 127.0.0.1 --port {port} -ngl 0 -c 8192 -t {threads} --no-webui\n\
         SyslogIdentifier=foryou-decision\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         TimeoutStopSec=10s\n\
         PrivateTmp=yes\n\
         NoNewPrivileges=yes\n\
         ProtectSystem=strict\n\
         ProtectKernelTunables=yes\n\
         ProtectKernelModules=yes\n\
         ProtectControlGroups=yes\n\
         RestrictSUIDSGID=yes\n\
         LockPersonality=yes\n\
         MemoryHigh=2G\n\
         Nice=5\n\
         UMask=0077\n\
         Slice=session.slice\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        quote(server_bin),
        quote(model_file),
    )
}

/// Snapshot of local decision-model files, service state, and Google key presence.
#[derive(Clone, Debug)]
pub struct DecisionProbe {
    pub local_model_present: bool,
    pub local_runtime_present: bool,
    pub local_unit_present: bool,
    pub local_service_active: bool,
    pub local_reachable: bool,
    pub local_models: Vec<String>,
    pub google_key_present: bool,
    pub configured_model: Option<String>,
}

impl DecisionProbe {
    pub fn to_json(&self, env: &Env, home: &Path) -> Value {
        json!({
            "localModelPresent": self.local_model_present,
            "localModelPath": model_path(env, home).display().to_string(),
            "localRuntimePresent": self.local_runtime_present,
            "localUnitPresent": self.local_unit_present,
            "localServiceActive": self.local_service_active,
            "localReachable": self.local_reachable,
            "localModels": self.local_models,
            "googleKeyPresent": self.google_key_present,
            "configured": self.configured_model,
            "defaultRepo": DECISION_MODEL_REPO,
            "defaultSize": DECISION_MODEL_SIZE,
        })
    }
}

pub fn systemd_unit_active(unit: &str, env: &Env) -> bool {
    run_quick(&["systemctl", "--user", "is-active", "--quiet", unit], env).is_some_and(|(code, _, _)| code == 0)
}

pub fn probe_decision(env: &Env, home: &Path) -> DecisionProbe {
    let listed = decision_client::list_decision_models(env, home, &[]);
    let local_models: Vec<String> = listed.iter().filter(|m| m.local).map(|m| format!("{}/{}", m.provider, m.model)).collect();
    let cfg_decision = config::load_config(&Overrides::default(), env, home).ok().and_then(|c| c.decision_model);
    let custom_server =
        var(env, "FORYOU_DECISION_LLAMA_SERVER").or_else(|| var(env, "GHOST_DECISION_LLAMA_SERVER")).map(PathBuf::from).is_some_and(|p| p.is_file());
    DecisionProbe {
        local_model_present: model_path(env, home).is_file(),
        local_runtime_present: custom_server || managed_llama_server(env, home).is_file(),
        local_unit_present: decision_unit_path(env, home).is_file(),
        local_service_active: systemd_unit_active("foryou-decision.service", env) || systemd_unit_active("ghost-decision.service", env),
        local_reachable: !local_models.is_empty(),
        local_models,
        google_key_present: decision_client::resolve_google_api_key(env, home).is_some(),
        configured_model: cfg_decision,
    }
}

/// Compute lowercase hex SHA-256 of `path` using system `sha256sum`.
pub fn sha256_file(path: &Path, env: &Env) -> Result<String, String> {
    let path_str = path.to_string_lossy();
    let output = Command::new(which("sha256sum", env).unwrap_or_else(|| PathBuf::from("sha256sum")))
        .arg(path_str.as_ref())
        .env_clear()
        .envs(env.iter())
        .output()
        .map_err(|e| format!("Failed to run sha256sum: {e}"))?;
    if !output.status.success() {
        return Err(format!("sha256sum failed on {}: {}", path.display(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let hash = stdout.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("Unexpected sha256sum output for {}.", path.display()));
    }
    Ok(hash)
}

/// Download `url` into `dest` via resumable `curl`, verifying `expected_sha256` before atomic rename.
pub fn download_verified(url: &str, dest: &Path, expected_sha256: Option<&str>, show_progress: bool, env: &Env) -> Result<bool, String> {
    if dest.is_file() {
        if let Some(expected) = expected_sha256 {
            if sha256_file(dest, env).is_ok_and(|got| got.eq_ignore_ascii_case(expected)) {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    if let Some(parent) = dest.parent() {
        private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let curl = which("curl", env).ok_or_else(|| "curl is required to download the decision model.".to_string())?;
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part_path = PathBuf::from(part);

    for attempt in 0..2 {
        let resuming = part_path.is_file();
        let mut cmd = Command::new(&curl);
        cmd.arg("-fL")
            .arg("--connect-timeout")
            .arg("15")
            .arg("--speed-time")
            .arg("30")
            .arg("--speed-limit")
            .arg("10240")
            .arg("--retry")
            .arg("3")
            .arg("--retry-delay")
            .arg("2");
        if resuming {
            cmd.arg("-C").arg("-");
        }
        if show_progress {
            cmd.arg("--progress-bar");
        } else {
            cmd.arg("-sS");
        }
        cmd.arg("-o").arg(&part_path).arg(url).env_clear().envs(env.iter()).stdin(Stdio::null());
        if show_progress {
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        }
        let status = cmd.output().map_err(|e| format!("Failed to run curl: {e}"))?;
        if !status.status.success() {
            let code = status.status.code().unwrap_or(1);
            let detail = String::from_utf8_lossy(&status.stderr).trim().to_string();
            // Preserve `.part` across transient errors so the next run resumes via `-C -`.
            // Discard `.part` only on range errors (curl exit 33 / HTTP 416) when resuming.
            let range_error = resuming && (code == 33 || detail.contains("416"));
            if attempt == 0 && range_error {
                let _ = std::fs::remove_file(&part_path);
                continue;
            }
            return Err(if detail.is_empty() {
                format!("Download failed for {url} (exit {code}).")
            } else {
                format!("Download failed for {url}: {detail}")
            });
        }
        if let Some(expected) = expected_sha256 {
            let got = sha256_file(&part_path, env)?;
            if !got.eq_ignore_ascii_case(expected) {
                let _ = std::fs::remove_file(&part_path);
                if attempt == 0 {
                    continue;
                }
                return Err(format!("SHA-256 mismatch for {}: expected {expected}, got {got}.", dest.display()));
            }
        }
        std::fs::rename(&part_path, dest).map_err(|e| format!("Cannot save {}: {e}", dest.display()))?;
        return Ok(true);
    }
    Err(format!("Download failed for {url}."))
}

/// Ensure a verified `llama-server` CPU runtime is installed under `$XDG_DATA_HOME/ghost/decision/runtime/`.
pub fn ensure_llama_runtime(env: &Env, home: &Path, show_progress: bool) -> Result<(PathBuf, bool), String> {
    if let Some(override_bin) = var(env, "GHOST_DECISION_LLAMA_SERVER") {
        let p = PathBuf::from(override_bin);
        if p.is_file() {
            return Ok((p, false));
        }
        return Err(format!("GHOST_DECISION_LLAMA_SERVER points to missing file {}.", p.display()));
    }
    let bin = managed_llama_server(env, home);
    if bin.is_file() {
        return Ok((bin, false));
    }
    let (url, sha, _) = runtime_download_spec(env)?;
    let dir = runtime_dir(env, home);
    let stage = decision_dir(env, home).join(format!(".runtime-stage-{}", crate::random::uuid()));
    private_file::ensure_private_dir(&stage).map_err(|e| format!("Cannot create staging directory: {e}"))?;
    let archive = stage.join("llama.tar.gz");
    let res = (|| -> Result<PathBuf, String> {
        download_verified(&url, &archive, sha.as_deref(), show_progress, env)?;
        let unpacked = stage.join("unpacked");
        std::fs::create_dir_all(&unpacked).map_err(|e| format!("Cannot create unpack dir: {e}"))?;
        let tar = which("tar", env).ok_or_else(|| "tar is required to unpack llama-server.".to_string())?;
        let out = Command::new(tar)
            .args(["-xzf"])
            .arg(&archive)
            .arg("-C")
            .arg(&unpacked)
            .env_clear()
            .envs(env.iter())
            .output()
            .map_err(|e| format!("Failed to run tar: {e}"))?;
        if !out.status.success() {
            return Err(format!("Failed to unpack llama-server archive: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let server_src =
            find_named_file(&unpacked, "llama-server", 3).ok_or_else(|| "Downloaded llama.cpp archive did not contain llama-server.".to_string())?;
        let src_dir = server_src.parent().ok_or_else(|| "Invalid llama-server path in archive.".to_string())?;
        let next_dir = decision_dir(env, home).join(format!(".runtime-new-{}", crate::random::uuid()));
        private_file::ensure_private_dir(&next_dir).map_err(|e| format!("Cannot create runtime dir: {e}"))?;
        // Copy llama-server and its sibling shared libraries (preserving symlinks like libllama.so.1 -> libllama.so.1.1.1).
        for entry in std::fs::read_dir(src_dir).map_err(|e| format!("Cannot read unpacked runtime: {e}"))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let keep = name_str == "llama-server" || name_str.ends_with(".so") || name_str.contains(".so.");
            if !keep {
                continue;
            }
            let src_path = entry.path();
            let dst_path = next_dir.join(&name);
            let meta = std::fs::symlink_metadata(&src_path).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&src_path).map_err(|e| e.to_string())?;
                std::os::unix::fs::symlink(target, &dst_path).map_err(|e| format!("Cannot link {}: {e}", dst_path.display()))?;
            } else if meta.is_file() {
                std::fs::copy(&src_path, &dst_path).map_err(|e| format!("Cannot copy {}: {e}", dst_path.display()))?;
                if name_str == "llama-server" {
                    std::fs::set_permissions(&dst_path, std::fs::Permissions::from_mode(0o755))
                        .map_err(|e| format!("Cannot chmod {}: {e}", dst_path.display()))?;
                }
            }
        }
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("Cannot replace {}: {e}", dir.display()))?;
        }
        std::fs::rename(&next_dir, &dir).map_err(|e| format!("Cannot install {}: {e}", dir.display()))?;
        let installed_bin = dir.join("llama-server");
        let check = Command::new(&installed_bin).arg("--version").env_clear().envs(env.iter()).output();
        if !check.is_ok_and(|o| o.status.success()) {
            return Err(format!("Installed llama-server at {} failed --version check.", installed_bin.display()));
        }
        Ok(installed_bin)
    })();
    let _ = std::fs::remove_dir_all(&stage);
    res.map(|p| (p, true))
}

fn find_named_file(dir: &Path, target: &str, max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if entry.file_name().to_string_lossy() == target && p.is_file() {
            return Some(p);
        }
        if p.is_dir()
            && let Some(hit) = find_named_file(&p, target, max_depth - 1)
        {
            return Some(hit);
        }
    }
    None
}

/// Write `ghost-decision.service` and enable + start it, then wait until `/health` returns 200.
pub fn install_and_start_decision_service(env: &Env, home: &Path, server_bin: &Path, model_file: &Path) -> Result<u16, String> {
    let port = decision_port(env);
    let unit_path = decision_unit_path(env, home);
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let unit_text = render_decision_service(server_bin, model_file, port, default_threads());
    private_file::write_text_atomic(&unit_path, &unit_text).map_err(|e| format!("Cannot write {}: {e}", unit_path.display()))?;
    // User systemd units are conventionally 0644 (non-secret paths).
    let _ = std::fs::set_permissions(&unit_path, std::fs::Permissions::from_mode(0o644));

    let run_systemctl = |args: &[&str]| -> Result<(), String> {
        let out = Command::new(which("systemctl", env).unwrap_or_else(|| PathBuf::from("systemctl")))
            .args(args)
            .env_clear()
            .envs(env.iter())
            .output()
            .map_err(|e| format!("Failed to run systemctl {}: {e}", args.join(" ")))?;
        if !out.status.success() {
            return Err(format!("systemctl {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(())
    };
    // Hand off port 9932 cleanly if an older `ghost-decision.service` unit is active.
    if systemd_unit_active("ghost-decision.service", env) {
        let _ = run_systemctl(&["--user", "disable", "--now", "ghost-decision.service"]);
    }
    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&["--user", "enable", "foryou-decision.service"])?;
    run_systemctl(&["--user", "restart", "foryou-decision.service"])?;

    wait_decision_health(port, HEALTH_WAIT)?;
    Ok(port)
}

pub fn wait_decision_health(port: u16, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(resp) = send(ClientRequest {
            address: Address::Named { host: "127.0.0.1", port, tls: false },
            method: "GET",
            target: "/health",
            headers: &[],
            body: None,
            timeout: Some(Duration::from_millis(500)),
            abort: None,
        }) && resp.status == 200
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "Local decision server did not become healthy on 127.0.0.1:{port} within {}s (check `journalctl --user -u foryou-decision -e`).",
        timeout.as_secs()
    ))
}

/// Verify that `path` starts with the 4-byte `GGUF` magic header.
pub fn validate_gguf_header(path: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|_| format!("{} is too small to be a GGUF file.", path.display()))?;
    if &magic != b"GGUF" {
        return Err(format!("{} is not a valid GGUF file (bad header).", path.display()));
    }
    Ok(())
}

/// Atomically install a locally trained/updated GGUF model, backing up any existing model to `.prev`.
/// When `restart_service` is true and a runtime is installed, restarts `foryou-decision.service`
/// and automatically rolls back to `.prev` if `/health` fails.
pub fn install_local_model_file(env: &Env, home: &Path, src: &Path, restart_service: bool) -> Result<(PathBuf, String, bool), String> {
    validate_gguf_header(src)?;
    let dest = model_path(env, home);
    let backup = model_backup_path(env, home);
    if let Some(parent) = dest.parent() {
        private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let src_sha = sha256_file(src, env)?;
    let tmp = dest.with_extension(format!("gguf.tmp.{}", std::process::id()));
    std::fs::copy(src, &tmp).map_err(|e| format!("Cannot copy {} to {}: {e}", src.display(), tmp.display()))?;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    let had_prev = dest.is_file();
    if had_prev {
        std::fs::copy(&dest, &backup).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("Cannot back up previous model to {}: {e}", backup.display())
        })?;
        let _ = std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Cannot activate model at {}: {e}", dest.display())
    })?;

    if restart_service {
        let server_bin = var(env, "FORYOU_DECISION_LLAMA_SERVER")
            .or_else(|| var(env, "GHOST_DECISION_LLAMA_SERVER"))
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .unwrap_or_else(|| managed_llama_server(env, home));
        if server_bin.is_file()
            && let Err(err) = install_and_start_decision_service(env, home, &server_bin, &dest)
        {
            if had_prev && backup.is_file() {
                let _ = std::fs::rename(&backup, &dest);
                let _ = install_and_start_decision_service(env, home, &server_bin, &dest);
            }
            return Err(format!("New model failed health check (rolled back to previous model): {err}"));
        }
    }
    Ok((dest, src_sha, had_prev))
}

/// Parse a `SHA256SUMS` file and return the 64-hex digest matching `filename`.
pub fn parse_sha256sums_for(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let clean_name = name.trim_start_matches('*').rsplit('/').next().unwrap_or(name);
        if clean_name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Check Hugging Face `SHA256SUMS` and update the installed GGUF if a newer digest is published,
/// keeping `.prev` backup and auto-rolling back if the restarted server fails `/health`.
pub fn update_decision_model(env: &Env, home: &Path, show_progress: bool, restart_service: bool) -> Result<(bool, String), String> {
    let dir = decision_dir(env, home);
    private_file::ensure_private_dir(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    // Serialize updates so two concurrent invocations cannot race on the deterministic `.update.part` file.
    let lock_file =
        OpenOptions::new().create(true).append(true).open(dir.join(".update.lock")).map_err(|e| format!("Cannot open decision update lock: {e}"))?;
    // SAFETY: `lock_file` is an open file descriptor owned for the duration of this update.
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Another decision model update is already in progress.".to_string());
    }

    let sums_url = var(env, "FORYOU_DECISION_SUMS_URL").unwrap_or(DECISION_MODEL_SUMS_URL);
    let tmp_sums = dir.join(format!("SHA256SUMS.tmp.{}", std::process::id()));
    let tmp_sums_part = dir.join(format!("SHA256SUMS.tmp.{}.part", std::process::id()));
    let sums_res = download_verified(sums_url, &tmp_sums, None, false, env);
    let sums_text = match sums_res {
        Ok(_) => std::fs::read_to_string(&tmp_sums).map_err(|e| format!("Cannot read SHA256SUMS: {e}")),
        Err(err) => Err(err),
    };
    let _ = std::fs::remove_file(&tmp_sums);
    let _ = std::fs::remove_file(&tmp_sums_part);
    let sums_text = sums_text?;
    let expected = parse_sha256sums_for(&sums_text, DECISION_MODEL_FILE)
        .ok_or_else(|| format!("Remote SHA256SUMS at {sums_url} did not list {DECISION_MODEL_FILE}."))?;
    let dest = model_path(env, home);
    if dest.is_file() && sha256_file(&dest, env).ok().as_deref() == Some(expected.as_str()) {
        return Ok((false, expected));
    }
    let (url, _) = model_download_spec(env);
    // Deterministic staging path so interrupted multi-hundred-MiB updates resume via `.update.part`.
    let staged = dir.join(format!("{DECISION_MODEL_FILE}.update"));
    download_verified(&url, &staged, Some(&expected), show_progress, env)?;
    let res = install_local_model_file(env, home, &staged, restart_service);
    let _ = std::fs::remove_file(&staged);
    drop(lock_file);
    res.map(|(_, sha, _)| (true, sha))
}

/// Restore the `.prev` backup GGUF and restart `foryou-decision.service`.
pub fn rollback_decision_model(env: &Env, home: &Path, restart_service: bool) -> Result<PathBuf, String> {
    let dest = model_path(env, home);
    let backup = model_backup_path(env, home);
    if !backup.is_file() {
        return Err(format!("No previous decision model backup found at {}.", backup.display()));
    }
    validate_gguf_header(&backup)?;
    std::fs::rename(&backup, &dest).map_err(|e| format!("Cannot restore {}: {e}", dest.display()))?;
    if restart_service {
        let server_bin = var(env, "FORYOU_DECISION_LLAMA_SERVER")
            .or_else(|| var(env, "GHOST_DECISION_LLAMA_SERVER"))
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .unwrap_or_else(|| managed_llama_server(env, home));
        if server_bin.is_file() {
            let _ = install_and_start_decision_service(env, home, &server_bin, &dest)?;
        }
    }
    Ok(dest)
}

/// Reversible removal: stops & disables `foryou-decision.service`, deletes the unit file and
/// `$XDG_DATA_HOME/foryou/decision/`, and resets `decisionModel` if it was pinned to `llama.cpp/*`.
pub fn remove_local_decision(env: &Env, home: &Path) -> Result<bool, String> {
    let mut removed_anything = false;
    let unit = decision_unit_path(env, home);
    let data = decision_dir(env, home);

    if let Some(systemctl) = which("systemctl", env) {
        let _ = Command::new(&systemctl).args(["--user", "disable", "--now", "foryou-decision.service"]).env_clear().envs(env.iter()).output();
    }
    if unit.exists() {
        std::fs::remove_file(&unit).map_err(|e| format!("Cannot remove {}: {e}", unit.display()))?;
        removed_anything = true;
        if let Some(systemctl) = which("systemctl", env) {
            let _ = Command::new(&systemctl).args(["--user", "daemon-reload"]).env_clear().envs(env.iter()).output();
        }
    }
    if data.exists() {
        std::fs::remove_dir_all(&data).map_err(|e| format!("Cannot remove {}: {e}", data.display()))?;
        removed_anything = true;
    }
    if config::load_config(&Overrides::default(), env, home).ok().and_then(|c| c.decision_model).is_some_and(|m| m.starts_with("llama.cpp/")) {
        config::save_decision_model(env, home, None)?;
        removed_anything = true;
    }
    Ok(removed_anything)
}

/// Atomically store a Google Gemini API key at `$XDG_CONFIG_HOME/ghost/gemini-api-key` (mode 0600).
pub fn save_gemini_api_key(env: &Env, home: &Path, raw_key: &str) -> Result<PathBuf, String> {
    let key = raw_key.trim();
    if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Google API key must be a single non-empty token with no whitespace.".to_string());
    }
    let path = gemini_key_path(env, home);
    if let Some(parent) = path.parent() {
        private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    private_file::write_text_atomic(&path, &format!("{key}\n")).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    Ok(path)
}

/// Ensure `foryoud.service` is running if installed via systemd. Returns true if started or already active.
pub fn ensure_foryoud_running(env: &Env) -> bool {
    if systemd_unit_active("foryoud.service", env) {
        return true;
    }
    let Some(systemctl) = which("systemctl", env) else { return false };
    Command::new(systemctl)
        .args(["--user", "enable", "--now", "foryoud.service"])
        .env_clear()
        .envs(env.iter())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn selective_install_plan_batches_only_requested_apps() {
        let wa = find_app("whatsapp").unwrap();
        let tg = find_app("telegram").unwrap();
        let icloud = find_app("icloud").unwrap();
        let hey = find_app("hey").unwrap();
        let gh = find_app("github").unwrap();
        let gmail = find_app("gmail").unwrap();

        let only_wa = build_install_plan(&[wa]);
        assert_eq!(only_wa.command.as_deref(), Some("curl -fsSL https://ferdousbhai.com/messages/install.sh | sudo bash -s -- wacli"));
        assert!(only_wa.needs_sudo);

        let mixed = build_install_plan(&[wa, tg, icloud, hey, gh]);
        assert_eq!(
            mixed.command.as_deref(),
            Some(
                "curl -fsSL https://ferdousbhai.com/messages/install.sh | sudo bash -s -- wacli tgcli \
                 && curl -fsSL https://ferdousbhai.com/icloud/install.sh | sudo bash -s -- icloud-mail icloud-calendar icloud-reminders icloud-notes \
                 && omarchy pkg add hey-cli github-cli"
            )
        );
        assert!(!mixed.command.as_deref().unwrap().contains("sigcli"));
        assert!(!mixed.command.as_deref().unwrap().contains("cloudmail"));

        let only_gmail = build_install_plan(&[gmail]);
        assert!(!only_gmail.needs_sudo);
        assert!(only_gmail.command.as_deref().unwrap().contains("dl.google.com/workspace-cli/install.sh"));

        let empty = build_install_plan(&[]);
        assert_eq!(empty.command, None);
        assert!(!empty.needs_sudo);
    }

    #[test]
    fn parse_app_selection_accepts_names_aliases_numbers_and_keywords() {
        let ready = vec!["whatsapp".to_string(), "github".to_string()];
        assert_eq!(parse_app_selection("1, 8, wacli", &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(), ["whatsapp", "github"]);
        assert_eq!(parse_app_selection("ready", &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(), ["whatsapp", "github"]);
        assert_eq!(parse_app_selection("none", &ready).unwrap().len(), 0);
        assert_eq!(parse_app_selection("all", &ready).unwrap().len(), APPS.len());
        assert_eq!(
            parse_app_selection("gwscli,cmail,gh", &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(),
            ["gmail", "cloudmail", "github"]
        );
        assert!(parse_app_selection("99", &ready).is_err());
        assert!(parse_app_selection("slack", &ready).is_err());
    }

    #[test]
    fn default_events_and_sources_validate_against_ghost_config_schema() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-cfg-{}", crate::random::uuid()));
        let env = Env::new();
        let mut all_events = BTreeMap::new();
        let mut all_sources = BTreeMap::new();
        for app in APPS {
            all_events.extend(default_events_for(app.id));
            all_sources.extend(default_sources_for(app.id));
        }
        let (added_e, added_s) = config::merge_events_and_sources(&env, &dir, &all_events, &all_sources, false).unwrap();
        assert!(!added_e.is_empty() && !added_s.is_empty());
        // Every default source with actions starts safely in shadow mode (dryRun: true).
        let sources = config::read_sources(&config::config_path(&env, &dir)).unwrap();
        for (name, spec) in &sources {
            if !spec.actions.is_empty() {
                assert!(spec.dry_run, "source {name} with actions must default to dryRun: true");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn decision_service_template_binds_loopback_cpu_and_hardens_unit() {
        let text =
            render_decision_service(Path::new("/home/u/.local/share/ghost/decision/runtime/llama-server"), Path::new("/home/u/m.gguf"), 9932, 4);
        assert!(text.contains("--host 127.0.0.1 --port 9932 -ngl 0 -c 8192 -t 4 --no-webui"));
        assert!(text.contains("--alias ghost-decision-0.8b"));
        assert!(text.contains("ProtectSystem=strict"));
        assert!(text.contains("NoNewPrivileges=yes"));
    }

    #[test]
    fn gemini_key_saves_mode_0600_and_rejects_bad_keys() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-key-{}", crate::random::uuid()));
        let env = Env::new();
        assert!(save_gemini_api_key(&env, &dir, "   ").is_err());
        assert!(save_gemini_api_key(&env, &dir, "bad key").is_err());
        let p = save_gemini_api_key(&env, &dir, "AIzaSyExampleKey123").unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(decision_client::resolve_google_api_key(&env, &dir).as_deref(), Some("AIzaSyExampleKey123"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_verified_runtime_unpack_and_remove_local_decision_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("ghost-setup-e2e-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut env = Env::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());

        // 1. Create a fake model payload and verify file:// download + SHA-256 verification + cache hit + mismatch refusal.
        let src_model = dir.join("source.gguf");
        std::fs::write(&src_model, b"GGUF-fake-decision-weights-v1").unwrap();
        let expected_sha = sha256_file(&src_model, &env).unwrap();
        let file_url = format!("file://{}", src_model.display());
        let dest = model_path(&env, &dir);
        assert!(download_verified(&file_url, &dest, Some(&expected_sha), false, &env).unwrap());
        // Second call hits cache with zero redownload.
        assert!(!download_verified(&file_url, &dest, Some(&expected_sha), false, &env).unwrap());
        // Wrong checksum is rejected cleanly without touching destination.
        let bad_dest = dir.join("bad.gguf");
        assert!(download_verified(&file_url, &bad_dest, Some(&"0".repeat(64)), false, &env).is_err());
        assert!(!bad_dest.exists());

        // 2. Pack a fake llama-server tarball (with a .so symlink) and verify ensure_llama_runtime unpacks & validates it.
        let pkg_root = dir.join("llama-fake");
        std::fs::create_dir_all(&pkg_root).unwrap();
        let fake_bin = pkg_root.join("llama-server");
        std::fs::write(&fake_bin, "#!/bin/sh\necho 'version: 1.1.1-test'\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(pkg_root.join("libllama.so.1.1.1"), b"fake-so").unwrap();
        std::os::unix::fs::symlink("libllama.so.1.1.1", pkg_root.join("libllama.so.1")).unwrap();
        std::fs::write(pkg_root.join("unrelated-tool"), b"skip-me").unwrap();
        let tar_path = dir.join("llama.tar.gz");
        assert!(Command::new("tar").args(["-czf"]).arg(&tar_path).arg("-C").arg(&dir).arg("llama-fake").status().unwrap().success());
        let tar_sha = sha256_file(&tar_path, &env).unwrap();

        env.insert("GHOST_DECISION_RUNTIME_URL".into(), format!("file://{}", tar_path.display()));
        env.insert("GHOST_DECISION_RUNTIME_SHA256".into(), tar_sha);
        let (installed_bin, downloaded) = ensure_llama_runtime(&env, &dir, false).unwrap();
        assert!(downloaded);
        assert!(installed_bin.is_file());
        assert!(runtime_dir(&env, &dir).join("libllama.so.1").symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!runtime_dir(&env, &dir).join("unrelated-tool").exists());
        // Second call reuses existing runtime.
        assert!(!ensure_llama_runtime(&env, &dir, false).unwrap().1);

        // 3. Write a unit file and verify remove_local_decision cleans unit + model + runtime cleanly.
        let unit = decision_unit_path(&env, &dir);
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, render_decision_service(&installed_bin, &dest, 9932, 4)).unwrap();
        // Keep systemctl off PATH so we never touch the host's user systemd during unit tests.
        let mut isolated_env = env.clone();
        isolated_env.insert("PATH".into(), dir.join("empty-bin").to_string_lossy().into_owned());
        assert!(remove_local_decision(&isolated_env, &dir).unwrap());
        assert!(!unit.exists());
        assert!(!decision_dir(&env, &dir).exists());

        // 4. Local model swap, remote SHA256SUMS update, and rollback.
        let v1 = dir.join("v1.gguf");
        let v2 = dir.join("v2.gguf");
        std::fs::write(&v1, b"GGUF-v1-weights").unwrap();
        std::fs::write(&v2, b"GGUF-v2-weights-updated").unwrap();
        let (_, sha1, had1) = install_local_model_file(&env, &dir, &v1, false).unwrap();
        assert!(!had1);
        let sums_file = dir.join("SHA256SUMS");
        let sha2 = sha256_file(&v2, &env).unwrap();
        std::fs::write(&sums_file, format!("{sha2}  {DECISION_MODEL_FILE}\n")).unwrap();
        env.insert("FORYOU_DECISION_SUMS_URL".into(), format!("file://{}", sums_file.display()));
        env.insert("FORYOU_DECISION_MODEL_URL".into(), format!("file://{}", v2.display()));
        let (updated, got_sha) = update_decision_model(&env, &dir, false, false).unwrap();
        assert!(updated && got_sha == sha2);
        assert!(!update_decision_model(&env, &dir, false, false).unwrap().0);
        let restored = rollback_decision_model(&env, &dir, false).unwrap();
        assert_eq!(sha256_file(&restored, &env).unwrap(), sha1);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn download_verified_passes_stall_timeouts_preserves_part_on_transient_error_and_resets_only_on_416() {
        let dir = std::env::temp_dir().join(format!("foryou-setup-curl-{}", crate::random::uuid()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let args_log = dir.join("curl-args.log");
        let fake_curl = bin.join("curl");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{}"
out=""
resuming=0
prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  if [ "$a" = "-C" ]; then resuming=1; fi
  prev="$a"
done
case "${{FAKE_CURL_MODE:-ok}}" in
  transient)
    printf 'partial-bytes' > "$out"
    echo "transient network reset" >&2
    exit 18
    ;;
  range416)
    if [ "$resuming" = "1" ]; then
      echo "curl: (33) HTTP server doesn't seem to support byte ranges" >&2
      exit 33
    fi
    printf 'fresh-full-payload' > "$out"
    exit 0
    ;;
  *)
    printf 'fresh-full-payload' > "$out"
    exit 0
    ;;
esac
"#,
            args_log.display()
        );
        std::fs::write(&fake_curl, script).unwrap();
        std::fs::set_permissions(&fake_curl, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));

        // 1. Transient error (exit 18) preserves `.part` for later resume and passes stall timeouts.
        env.insert("FAKE_CURL_MODE".into(), "transient".into());
        let dest = dir.join("model.gguf");
        let part = dir.join("model.gguf.part");
        let err = download_verified("https://example.invalid/m.gguf", &dest, None, false, &env).unwrap_err();
        assert!(err.contains("transient network reset"), "{err}");
        assert!(part.is_file(), ".part must be preserved on transient curl error");
        assert_eq!(std::fs::read_to_string(&part).unwrap(), "partial-bytes");
        let logged = std::fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("--connect-timeout 15"), "{logged}");
        assert!(logged.contains("--speed-time 30"), "{logged}");
        assert!(logged.contains("--speed-limit 10240"), "{logged}");

        // 2. Exit 33 (HTTP 416 range error) while resuming deletes `.part` and retries cleanly from scratch.
        env.insert("FAKE_CURL_MODE".into(), "range416".into());
        assert!(download_verified("https://example.invalid/m.gguf", &dest, None, false, &env).unwrap());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "fresh-full-payload");
        assert!(!part.exists());

        // 3. `update_decision_model` uses a deterministic `.update.part` path (no PID suffix) across retries.
        let sums = dir.join("SHA256SUMS");
        std::fs::write(&sums, format!("{}  {DECISION_MODEL_FILE}\n", "a".repeat(64))).unwrap();
        env.insert("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned());
        env.insert("FORYOU_DECISION_SUMS_URL".into(), format!("file://{}", sums.display()));
        env.insert("FORYOU_DECISION_MODEL_URL".into(), "https://example.invalid/new.gguf".into());
        let script2 = r#"#!/bin/sh
out=""
url=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  prev="$a"
  url="$a"
done
case "$url" in
  file://*)
    cp "${url#file://}" "$out"
    exit 0
    ;;
  *)
    printf 'partial-update' > "$out"
    echo "network drop" >&2
    exit 18
    ;;
esac
"#;
        std::fs::write(&fake_curl, script2).unwrap();
        std::fs::set_permissions(&fake_curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(update_decision_model(&env, &dir, false, false).is_err());
        let expected_part = decision_dir(&env, &dir).join(format!("{DECISION_MODEL_FILE}.update.part"));
        assert!(expected_part.is_file(), "update must use deterministic .update.part path");

        std::fs::remove_dir_all(dir).unwrap();
    }
}
