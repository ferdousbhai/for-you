//! `for-you setup` core: detects daemon, decision model, and companion CLI status,
//! delegates local `ghost-decision-0.8b` lifecycle to `omarchy-local-ai`
//! (`omarchy models use ghost-decision-0.8b`) while offering cloud Gemini Decision 2
//! (`google/gemini-decision-2`) anywhere, generates minimal one-command selective app
//! installs, and wires `events` and `sources` in `~/.config/for-you/config.json`.
use crate::abort::Abort;
use crate::config::{self, Overrides};
use crate::decision_client;
use crate::env::{Env, which};
use crate::private_file;
use crate::process::{ProcessOptions, run_process};
use crate::xdg::{Base, base_dir};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const DECISION_MODEL_RECIPE: &str = "ghost-decision-0.8b";
pub const DECISION_MODEL_REPO: &str = "ferdous/ghost-decision-0.8b-GGUF";
pub const DECISION_MODEL_ALIAS: &str = "ghost-decision-0.8b";
pub const DECISION_MODEL_SIZE: &str = "774 MiB";
pub const OMARCHY_LOCAL_AI_CMD: &str = "omarchy-local-ai";
pub const OMARCHY_MODELS_USE_CMD: &str = "omarchy models use ghost-decision-0.8b";
pub const GOOGLE_AI_STUDIO_KEY_URL: &str = "https://aistudio.google.com/apikey";
pub const GWSCLI_OAUTH_URL: &str = "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=desktop&isAgent=true";

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// How an optional companion app is installed.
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
    /// `ghost/install.sh | bash`: Ghost.app and its `icloud` helper on macOS (no sudo).
    GhostMac,
}

/// One optional companion app integration supported by `for-you setup`.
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
    pub macos_only: bool,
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
        macos_only: false,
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
        macos_only: false,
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
        macos_only: false,
    },
    AppSpec {
        id: "android-sms",
        group: "chats",
        label: "SMS (Android)",
        cli: "smscli",
        aliases: &["smscli", "texts"],
        sync_service: Some("smscli-sync"),
        install: InstallKind::MessagesPkg("smscli"),
        auth_hint: "smscli auth && systemctl --user enable --now smscli-sync",
        auth_argv: &["smscli", "auth"],
        oauth_url: None,
        event_names: &["sms"],
        source_names: &[],
        macos_only: false,
    },
    AppSpec {
        id: "icloud",
        group: "mail",
        label: "iCloud (Mail, Calendar, Reminders, Notes)",
        cli: "icloud",
        aliases: &["apple", "notes"],
        sync_service: None,
        install: InstallKind::IcloudCore,
        auth_hint: "icloud auth sign-in",
        auth_argv: &["icloud", "auth", "sign-in"],
        oauth_url: None,
        event_names: &["icloud-mail", "icloud-calendar", "icloud-reminders"],
        source_names: &["icloud-mail", "icloud-cal"],
        macos_only: false,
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
        macos_only: false,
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
        macos_only: false,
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
        macos_only: false,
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
        macos_only: false,
    },
    AppSpec {
        id: "imessage",
        group: "chats",
        label: "iMessage & SMS (Apple Messages)",
        cli: "smscli",
        aliases: &["messages", "sms", "apple-messages"],
        sync_service: Some("smscli-sync"),
        install: InstallKind::MessagesPkg("smscli"),
        auth_hint: "smscli auth --iphone && systemctl --user enable --now smscli-sync",
        auth_argv: &["smscli", "auth", "--iphone"],
        oauth_url: None,
        event_names: &["sms"],
        source_names: &["imessage"], // before smscli read Messages: `icloud messages`
        macos_only: true,
    },
    AppSpec {
        id: "apple-mail",
        group: "mail",
        label: "Apple Mail (macOS)",
        cli: "icloud",
        aliases: &["mail-app", "applemail"],
        sync_service: None,
        install: InstallKind::GhostMac,
        auth_hint: "icloud mail list --unread --limit 1 --quiet",
        auth_argv: &[],
        oauth_url: None,
        event_names: &[],
        source_names: &["apple-mail"],
        macos_only: true,
    },
    AppSpec {
        id: "apple-reminders",
        group: "tasks",
        label: "Apple Reminders (macOS)",
        cli: "icloud",
        aliases: &["apple-tasks", "reminders-app"],
        sync_service: None,
        install: InstallKind::GhostMac,
        auth_hint: "icloud reminders list --quiet",
        auth_argv: &[],
        oauth_url: None,
        event_names: &[],
        source_names: &["apple-reminders"],
        macos_only: true,
    },
    AppSpec {
        id: "apple-calendar",
        group: "calendar",
        label: "Apple Calendar (macOS)",
        cli: "icloud",
        aliases: &["cal-app", "applecal", "ical"],
        sync_service: None,
        install: InstallKind::GhostMac,
        auth_hint: "icloud calendar list --range today --quiet",
        auth_argv: &[],
        oauth_url: None,
        event_names: &[],
        source_names: &["apple-calendar"],
        macos_only: true,
    },
];

impl AppSpec {
    /// The command that signs in and then keeps the app synced, in this system's words.
    pub fn sign_in(&self, macos: bool) -> String {
        match (macos, self.sync_service) {
            (true, Some(unit)) => self.auth_hint.replace(
                &format!("systemctl --user enable --now {unit}"),
                &format!("launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ferdousbhai.{unit}.plist"),
            ),
            _ => self.auth_hint.to_string(),
        }
    }
}

pub fn find_app(token: &str) -> Option<&'static AppSpec> {
    let norm = token.trim().to_ascii_lowercase();
    APPS.iter().find(|spec| spec.id == norm || spec.cli == norm || spec.aliases.contains(&norm.as_str()))
}

/// Resolve a comma- or space-separated list of app names/numbers/aliases (plus `all`/`ready`/`none`).
/// Numbers and `all` refer to `offered`, the apps listed for this computer in the order shown.
pub fn parse_app_selection(raw: &str, offered: &[&'static AppSpec], ready_ids: &[String]) -> Result<Vec<&'static AppSpec>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("skip") {
        return Ok(Vec::new());
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(offered.to_vec());
    }
    if trimmed.eq_ignore_ascii_case("ready") {
        return Ok(offered.iter().copied().filter(|a| ready_ids.iter().any(|r| r == a.id)).collect());
    }
    let available = || offered.iter().map(|a| a.id).collect::<Vec<_>>().join(", ");
    let mut picked = Vec::new();
    let mut seen = BTreeSet::new();
    for part in trimmed.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        let spec = if let Ok(num) = part.parse::<usize>() {
            num.checked_sub(1)
                .and_then(|idx| offered.get(idx).copied())
                .ok_or_else(|| format!("Unknown app number \"{part}\": pick numbers from 1 to {} or app names.", offered.len()))?
        } else {
            // "sms" is Apple's Messages on a Mac and an Android phone's texts elsewhere: whichever is offered here.
            let here = |spec: &&'static AppSpec| offered.iter().any(|a| a.id == spec.id);
            let spec = find_app(part)
                .filter(here)
                .or_else(|| offered.iter().copied().find(|a| a.event_names.contains(&part.to_ascii_lowercase().as_str())))
                .or_else(|| find_app(part))
                .ok_or_else(|| format!("Unknown app \"{part}\". Available apps: {}.", available()))?;
            if !offered.iter().any(|a| a.id == spec.id) {
                return Err(format!("\"{part}\" isn't available on this computer. Available apps: {}.", available()));
            }
            spec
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
        "android-sms" | "imessage" => BTreeMap::from([("sms".into(), v(&["smscli", "watch", "--include-mine"]))]),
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

fn icloud_mail_actions() -> Value {
    json!({
        "archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "archive"],
        "undo_archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "inbox"],
        "trash": ["icloud", "mail", "delete", "{id}", "--yes"]
    })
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
                    "actions": icloud_mail_actions(),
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
                        "undo_spam": ["gwscli", "gmail", "unmark_thread_spam", "--threadId", "{id}"],
                        "trash": ["gwscli", "gmail", "trash_thread", "--threadId", "{id}"],
                        "undo_trash": ["gwscli", "gmail", "untrash_thread", "--threadId", "{id}"]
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
                    "block": ["cloudmail", "screener", "block", "{from}"],
                    "undo_block": ["cloudmail", "screener", "approve", "{from}"]
                },
                "auto": { "archive": 0.90 },
                "dryRun": true
            }),
        )]),
        "github" => BTreeMap::from([
            (
                "github".into(),
                json!({
                    "command": ["gh", "api", "notifications?all=true&is_done=false"],
                    "every": "5m",
                    "actions": {
                        "archive": ["gh", "api", "-X", "DELETE", "notifications/threads/{id}"]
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
        "apple-mail" => BTreeMap::from([(
            "apple-mail".into(),
            json!({
                "command": ["icloud", "mail", "list", "--unread", "--quiet"],
                "every": "5m",
                "actions": icloud_mail_actions(),
                "auto": { "archive": 0.90 },
                "dryRun": true
            }),
        )]),
        "apple-reminders" => BTreeMap::from([(
            "apple-reminders".into(),
            json!({
                "command": ["icloud", "reminders", "list", "--quiet"],
                "every": "5m",
                "openUrl": "x-apple-reminderkit://REMCDReminder/{id}",
                "actions": {
                    "archive": ["icloud", "reminders", "edit", "{id}", "--done"],
                    "undo_archive": ["icloud", "reminders", "edit", "{id}", "--undone"]
                },
                "dryRun": true
            }),
        )]),
        "apple-calendar" => BTreeMap::from([(
            "apple-calendar".into(),
            json!({
                "command": ["icloud", "calendar", "list", "--range", "today", "--quiet"],
                "every": "15m",
                "openUrl": "ical://ekevent/{id}"
            }),
        )]),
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

pub fn build_install_plan(missing: &[&AppSpec], macos: bool) -> InstallPlan {
    let mut messages_pkgs: Vec<&str> = Vec::new();
    let mut omarchy_pkgs: Vec<&str> = Vec::new();
    let mut brew_casks: Vec<&str> = Vec::new();
    let mut brew_formulae: Vec<&str> = Vec::new();
    let mut want_ghost = false;
    let mut want_icloud = false;
    let mut want_cloudmail = false;
    let mut want_gwscli = false;
    let mut apps = Vec::new();

    for spec in missing {
        apps.push(spec.id.to_string());
        match spec.install {
            InstallKind::Cloudmail if macos => brew_casks.push("ferdousbhai/tap/cloudmail"),
            InstallKind::OmarchyPkg("hey-cli") if macos => brew_casks.push("basecamp/tap/hey"),
            InstallKind::OmarchyPkg("github-cli") if macos => brew_formulae.push("gh"),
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
            InstallKind::GhostMac => want_ghost = true,
        }
    }

    let mut parts: Vec<String> = Vec::new();
    let mut needs_sudo = false;

    if !messages_pkgs.is_empty() && macos {
        parts.push(format!(
            "curl -fsSL https://github.com/ferdousbhai/messages-for-omarchy/releases/latest/download/install-macos.sh | bash -s -- {}",
            messages_pkgs.join(" ")
        ));
    } else if !messages_pkgs.is_empty() {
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
    if want_ghost {
        parts.push("curl -fsSL https://ferdousbhai.com/ghost/install.sh | bash".to_string());
    }
    if !brew_formulae.is_empty() {
        parts.push(format!("brew install {}", brew_formulae.join(" ")));
    }
    if !brew_casks.is_empty() {
        parts.push(format!("brew install --cask {}", brew_casks.join(" ")));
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
    #[cfg(target_os = "macos")]
    let launcher = which("open", env).or_else(|| {
        let fallback = PathBuf::from("/usr/bin/open");
        fallback.is_file().then_some(fallback)
    });
    #[cfg(not(target_os = "macos"))]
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
            "toggleHint": "Pass --no-reminders or --reminders to `for-you setup` (stored at forYou.reminders in config.json).",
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
    let plugin_dir = base_dir(env, Base::Config, home).join("omarchy/plugins/ferdousbhai.for-you");
    let skill_path = home.join(".agents/skills/for-you/SKILL.md");
    json!({
        "barPlugin": {
            "installed": plugin_dir.join("manifest.json").is_file(),
            "path": plugin_dir.display().to_string(),
        },
        "agentSkill": {
            "installed": skill_path.is_file(),
            "path": skill_path.display().to_string(),
            "installCommand": "for-you skill install",
        }
    })
}

impl AppStatus {
    pub fn to_json(&self, env: &Env, macos: bool) -> Value {
        let one = build_install_plan(&[self.spec], macos);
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
            "needsSudo": one.needs_sudo,
            "authCommand": self.spec.sign_in(macos),
            "terminalAuthCommand": wrap_terminal_command(&self.spec.sign_in(macos), env),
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

/// `iphone` picks smscli's iPhone or Android accounts.
fn probe_messages_doctor(cli: &str, iphone: Option<bool>, env: &Env) -> (bool, Option<bool>, String) {
    let Some((code, stdout, _)) = run_quick(&[cli, "doctor", "--json"], env) else {
        return (false, None, "check timed out".to_string());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&stdout) else {
        return (false, None, if code == 0 { "not linked".into() } else { "check failed".into() });
    };
    let accounts = parsed["data"]["accounts"].as_array().map(Vec::as_slice).unwrap_or_default();
    let linked = accounts
        .iter()
        .filter(|a| a["linked"] == Value::Bool(true) && iphone.is_none_or(|want| a["iphone"].as_bool().unwrap_or(false) == want))
        .count();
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
        "whatsapp" | "telegram" | "signal" => probe_messages_doctor(spec.cli, None, env),
        "android-sms" => probe_messages_doctor(spec.cli, Some(false), env),
        "imessage" => probe_messages_doctor(spec.cli, Some(true), env),
        "icloud" => match run_quick(&["icloud", "auth", "status", "--json"], env) {
            Some((_, stdout, _)) => match serde_json::from_str::<Value>(&stdout) {
                Ok(v) if v["data"]["mode"].as_str() == Some("macos_local") => (false, None, "macOS uses native Apple adapters".to_string()),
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
        "apple-mail" => match run_quick(&["icloud", "mail", "list", "--unread", "--limit", "1", "--quiet"], env) {
            Some((0, _, _)) => (true, None, "Apple Mail ready".to_string()),
            Some(_) => (false, None, "needs Mail access".to_string()),
            None => (false, None, "check timed out".to_string()),
        },
        "apple-reminders" => match run_quick(&["icloud", "reminders", "list", "--quiet"], env) {
            Some((0, _, _)) => (true, None, "Reminders ready".to_string()),
            Some(_) => (false, None, "needs Reminders permission".to_string()),
            None => (false, None, "check timed out".to_string()),
        },
        "apple-calendar" => match run_quick(&["icloud", "calendar", "list", "--range", "today", "--quiet"], env) {
            Some((0, _, _)) => (true, None, "Apple Calendar ready".to_string()),
            Some(_) => (false, None, "needs Calendar access".to_string()),
            None => (false, None, "check timed out".to_string()),
        },
        _ => (false, None, "unknown".to_string()),
    };

    AppStatus { spec, installed: true, authenticated, sync_running, configured, detail }
}

/// True when `icloud` on `PATH` is the macOS local helper (`mode == "macos_local"`),
/// avoiding false-positive macOS adapter rows when Linux `icloud-for-omarchy` is installed.
fn has_macos_icloud_cli(env: &Env) -> bool {
    if which("icloud", env).is_none() {
        return false;
    }
    run_quick(&["icloud", "auth", "status", "--json"], env)
        .and_then(|(_, stdout, _)| serde_json::from_str::<Value>(&stdout).ok())
        .is_some_and(|v| v["data"]["mode"].as_str() == Some("macos_local"))
}

pub fn is_macos_host(env: &Env) -> bool {
    cfg!(target_os = "macos") || has_macos_icloud_cli(env)
}

/// Probe relevant companion apps in parallel (<400 ms typical).
/// macOS-only native Apple adapters are always shown on macOS, and are also probed on non-macOS
/// hosts when the macOS `icloud` helper (`mode: "macos_local"`) is on `PATH` or already wired in `config.json`.
pub fn probe_apps(env: &Env, home: &Path) -> Vec<AppStatus> {
    let cfg_path = config::config_path(env, home);
    let configured_events: BTreeSet<String> = config::read_events(&cfg_path).unwrap_or_default().into_keys().collect();
    let configured_sources: BTreeSet<String> = config::read_sources(&cfg_path).unwrap_or_default().into_keys().collect();
    let macos = is_macos_host(env);
    let active_specs: Vec<&'static AppSpec> = APPS
        .iter()
        .filter(|spec| {
            let configured =
                spec.event_names.iter().any(|n| configured_events.contains(*n)) || spec.source_names.iter().any(|n| configured_sources.contains(*n));
            if spec.id == "icloud" && macos {
                return configured;
            }
            !spec.macos_only || macos || configured
        })
        .collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> =
            active_specs.into_iter().map(|spec| scope.spawn(|| probe_one_app(spec, env, &configured_events, &configured_sources))).collect();
        handles.into_iter().map(|h| h.join().expect("app probe thread")).collect()
    })
}

// ── Local decision model (`omarchy-local-ai` delegation + legacy cleanup) ──

fn legacy_decision_dir(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Data, home).join("for-you").join("decision")
}

fn legacy_decision_unit_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("systemd").join("user").join("for-you-decision.service")
}

pub fn gemini_key_path(env: &Env, home: &Path) -> PathBuf {
    base_dir(env, Base::Config, home).join("for-you").join("gemini-api-key")
}

/// Actionable error shown when a user asks for local model management without `omarchy-local-ai`.
pub fn missing_omarchy_local_ai_error() -> String {
    format!(
        "Local decision models are managed by `{OMARCHY_LOCAL_AI_CMD}`, which is not installed on this machine. \
         Use cloud Gemini Decision 2 instead (`for-you setup --decision google --yes`, zero download), \
         install `omarchy-local-ai` and run `{OMARCHY_MODELS_USE_CMD}`, or point `LLAMA_DECISION_BASE_URL` at a running llama-server."
    )
}

/// Snapshot of the `omarchy-local-ai` engine and any registered `kind == "decision"` recipe.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OmarchyDecisionState {
    pub engine_installed: bool,
    pub recipe: Option<String>,
    pub unit: Option<String>,
    pub endpoint: Option<String>,
    pub port: Option<u16>,
}

pub fn probe_omarchy_decision(env: &Env, home: &Path) -> OmarchyDecisionState {
    let engine_installed = which(OMARCHY_LOCAL_AI_CMD, env).is_some();
    let mut state = OmarchyDecisionState { engine_installed, ..Default::default() };
    let mut text = String::new();
    let Ok(file) = std::fs::File::open(home.join(".local/state/omarchy/agent-local/status.json")) else {
        return state;
    };
    if file.take(4 << 20).read_to_string(&mut text).is_err() {
        return state;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return state;
    };
    let Some(models) = parsed["models"].as_object() else {
        return state;
    };
    let picked = models
        .get(DECISION_MODEL_RECIPE)
        .filter(|entry| entry["kind"].as_str() == Some("decision"))
        .map(|entry| (DECISION_MODEL_RECIPE, entry))
        .or_else(|| {
            models
                .iter()
                .find(|(_, entry)| entry["kind"].as_str() == Some("decision") && entry["unit"].as_str() == Some("active"))
                .map(|(k, v)| (k.as_str(), v))
        })
        .or_else(|| models.iter().find(|(_, entry)| entry["kind"].as_str() == Some("decision")).map(|(k, v)| (k.as_str(), v)));
    if let Some((rid, entry)) = picked {
        state.recipe = Some(rid.to_string());
        state.unit = entry["unit"].as_str().map(str::to_string);
        state.endpoint = entry["endpoint"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        state.port = entry["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0);
    }
    state
}

/// Snapshot of local decision-model availability (`omarchy-local-ai` or custom `llama-server`) and Google key presence.
#[derive(Clone, Debug)]
pub struct DecisionProbe {
    pub omarchy_local_ai_installed: bool,
    pub omarchy_model_installed: bool,
    pub omarchy_model_active: bool,
    pub omarchy_recipe: Option<String>,
    pub omarchy_endpoint: Option<String>,
    pub legacy_service_present: bool,
    pub local_reachable: bool,
    pub local_models: Vec<String>,
    pub google_key_present: bool,
    pub configured_model: Option<String>,
}

impl DecisionProbe {
    pub fn to_json(&self) -> Value {
        json!({
            "omarchyLocalAiInstalled": self.omarchy_local_ai_installed,
            "omarchyModelInstalled": self.omarchy_model_installed,
            "omarchyModelActive": self.omarchy_model_active,
            "omarchyRecipe": self.omarchy_recipe,
            "omarchyEndpoint": self.omarchy_endpoint,
            "omarchyUseCommand": OMARCHY_MODELS_USE_CMD,
            "legacyServicePresent": self.legacy_service_present,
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
    #[cfg(target_os = "macos")]
    {
        if unit == "for-youd.service" {
            return run_quick(&["launchctl", "list", "com.ferdousbhai.for-youd"], env).is_some_and(|(code, _, _)| code == 0);
        }
        false
    }
    #[cfg(not(target_os = "macos"))]
    {
        run_quick(&["systemctl", "--user", "is-active", "--quiet", unit], env).is_some_and(|(code, _, _)| code == 0)
    }
}

pub fn probe_decision(env: &Env, home: &Path) -> DecisionProbe {
    let omarchy = probe_omarchy_decision(env, home);
    let listed = decision_client::list_decision_models(env, home, &[]);
    let local_models: Vec<String> = listed.iter().filter(|m| m.local).map(|m| format!("{}/{}", m.provider, m.model)).collect();
    let cfg_decision = config::load_config(&Overrides::default(), env, home).ok().and_then(|c| c.decision_model);
    let omarchy_model_installed = omarchy.recipe.is_some() && !matches!(omarchy.unit.as_deref(), Some("installing" | "removing"));
    let omarchy_model_active = omarchy.unit.as_deref() == Some("active");
    let legacy_service_present = legacy_decision_unit_path(env, home).is_file() || legacy_decision_dir(env, home).is_dir();
    DecisionProbe {
        omarchy_local_ai_installed: omarchy.engine_installed,
        omarchy_model_installed,
        omarchy_model_active,
        omarchy_recipe: omarchy.recipe,
        omarchy_endpoint: omarchy.endpoint,
        legacy_service_present,
        local_reachable: !local_models.is_empty(),
        local_models,
        google_key_present: decision_client::resolve_google_api_key(env, home).is_some(),
        configured_model: cfg_decision,
    }
}

fn run_omarchy_local_ai(args: &[&str], env: &Env, interactive: bool) -> Result<String, String> {
    let engine_bin = which(OMARCHY_LOCAL_AI_CMD, env).ok_or_else(missing_omarchy_local_ai_error)?;
    // On Omarchy interactive terminals where podman is not yet installed, use `omarchy models use ...`
    // so Omarchy's wrapper can install `podman`/`crun` before invoking `omarchy-local-ai`.
    let use_wrapper = interactive && args.first() == Some(&"use") && which("podman", env).is_none() && which("omarchy", env).is_some();
    let mut cmd = if use_wrapper {
        let mut c = Command::new(which("omarchy", env).unwrap());
        c.arg("models").args(args);
        c
    } else {
        let mut c = Command::new(engine_bin);
        c.args(args);
        c
    };
    cmd.env_clear().envs(env.iter());
    if interactive {
        cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let status = cmd.status().map_err(|e| format!("Failed to run `{OMARCHY_LOCAL_AI_CMD} {}`: {e}", args.join(" ")))?;
        if status.success() {
            Ok(String::new())
        } else {
            Err(format!("`{OMARCHY_LOCAL_AI_CMD} {}` exited with status {}.", args.join(" "), status.code().unwrap_or(1)))
        }
    } else {
        cmd.stdin(Stdio::null());
        let output = cmd.output().map_err(|e| format!("Failed to run `{OMARCHY_LOCAL_AI_CMD} {}`: {e}", args.join(" ")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            Ok(if !stdout.is_empty() { stdout } else { stderr })
        } else {
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Err(if detail.is_empty() {
                format!("`{OMARCHY_LOCAL_AI_CMD} {}` exited with status {}.", args.join(" "), output.status.code().unwrap_or(1))
            } else {
                format!("`{OMARCHY_LOCAL_AI_CMD} {}` failed: {detail}", args.join(" "))
            })
        }
    }
}

/// Outcome of `setup_omarchy_decision`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDecisionSetup {
    pub action: &'static str,
    pub managed_by: &'static str,
    pub recipe: String,
    pub endpoint: Option<String>,
    pub port: Option<u16>,
}

/// Ensure the local `ghost-decision-0.8b` model is running via `omarchy-local-ai`
/// (or reuse an already-reachable local decision server, e.g. `LLAMA_DECISION_BASE_URL`).
pub fn setup_omarchy_decision(env: &Env, home: &Path, interactive: bool) -> Result<LocalDecisionSetup, String> {
    let initial = probe_decision(env, home);
    if initial.local_reachable {
        let managed_by = if initial.omarchy_model_active { "omarchy-local-ai" } else { "llama-server" };
        let omarchy = probe_omarchy_decision(env, home);
        return Ok(LocalDecisionSetup {
            action: "already_running",
            managed_by,
            recipe: omarchy.recipe.unwrap_or_else(|| DECISION_MODEL_RECIPE.to_string()),
            endpoint: omarchy.endpoint,
            port: omarchy.port,
        });
    }
    if !initial.omarchy_local_ai_installed {
        return Err(missing_omarchy_local_ai_error());
    }
    // Hand off cleanly if an older standalone unit is still active so we don't run two CPU servers.
    if let Some(systemctl) = which("systemctl", env) {
        for legacy_unit in ["for-you-decision.service", "ghost-decision.service"] {
            if systemd_unit_active(legacy_unit, env) {
                let _ = Command::new(&systemctl).args(["--user", "disable", "--now", legacy_unit]).env_clear().envs(env.iter()).output();
            }
        }
    }
    let recipe = initial.omarchy_recipe.unwrap_or_else(|| DECISION_MODEL_RECIPE.to_string());
    let action = if initial.omarchy_model_installed {
        run_omarchy_local_ai(&["start", &recipe], env, interactive)?;
        "started"
    } else {
        run_omarchy_local_ai(&["use", &recipe], env, interactive)?;
        "installed"
    };
    let after = probe_omarchy_decision(env, home);
    Ok(LocalDecisionSetup {
        action,
        managed_by: "omarchy-local-ai",
        recipe: after.recipe.unwrap_or(recipe),
        endpoint: after.endpoint,
        port: after.port,
    })
}

/// Update `ghost-decision-0.8b` through `omarchy-local-ai update`.
pub fn update_decision_model(env: &Env, home: &Path, interactive: bool) -> Result<(String, String), String> {
    if which(OMARCHY_LOCAL_AI_CMD, env).is_none() {
        return Err(missing_omarchy_local_ai_error());
    }
    let omarchy = probe_omarchy_decision(env, home);
    let recipe = omarchy.recipe.ok_or_else(|| {
        format!(
            "Local decision model `{DECISION_MODEL_RECIPE}` is not set up in `{OMARCHY_LOCAL_AI_CMD}` yet. \
             Run `for-you setup --decision local --yes` (or `{OMARCHY_MODELS_USE_CMD}`) first."
        )
    })?;
    let detail = run_omarchy_local_ai(&["update", &recipe], env, interactive)?;
    Ok((recipe, detail))
}

/// Reversible removal: removes `ghost-decision-0.8b` via `omarchy-local-ai remove` (if installed),
/// cleans up any legacy standalone `for-you-decision.service` / `$XDG_DATA_HOME/for-you/decision/` files,
/// and resets `decisionModel` if it was pinned to `llama.cpp/*`.
pub fn remove_local_decision(env: &Env, home: &Path) -> Result<bool, String> {
    let mut removed_anything = false;
    let omarchy = probe_omarchy_decision(env, home);
    if omarchy.engine_installed
        && let Some(recipe) = omarchy.recipe
    {
        run_omarchy_local_ai(&["remove", &recipe], env, false)?;
        removed_anything = true;
    }

    let unit = legacy_decision_unit_path(env, home);
    let data = legacy_decision_dir(env, home);
    if let Some(systemctl) = which("systemctl", env) {
        for legacy_unit in ["for-you-decision.service", "ghost-decision.service"] {
            if systemd_unit_active(legacy_unit, env) {
                let _ = Command::new(&systemctl).args(["--user", "disable", "--now", legacy_unit]).env_clear().envs(env.iter()).output();
                removed_anything = true;
            }
        }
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

/// Atomically store a Google Gemini API key at `$XDG_CONFIG_HOME/for-you/gemini-api-key` (mode 0600).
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

/// Ensure `for-youd` is running via systemd (Linux) or launchd (macOS). Returns true if started or already active.
pub fn ensure_for_youd_running(env: &Env) -> bool {
    if systemd_unit_active("for-youd.service", env) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        let Some(launchctl) = which("launchctl", env) else { return false };
        let home = crate::env::home(env);
        let plist = home.join("Library/LaunchAgents/com.ferdousbhai.for-youd.plist");
        if !plist.is_file() {
            return false;
        }
        let uid = unsafe { libc::getuid() };
        Command::new(launchctl)
            .args(["bootstrap", &format!("gui/{uid}"), &plist.to_string_lossy()])
            .env_clear()
            .envs(env.iter())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Some(systemctl) = which("systemctl", env) else { return false };
        Command::new(systemctl)
            .args(["--user", "enable", "--now", "for-youd.service"])
            .env_clear()
            .envs(env.iter())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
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

        let only_wa = build_install_plan(&[wa], false);
        assert_eq!(only_wa.command.as_deref(), Some("curl -fsSL https://ferdousbhai.com/messages/install.sh | sudo bash -s -- wacli"));
        assert!(only_wa.needs_sudo);

        let mixed = build_install_plan(&[wa, tg, icloud, hey, gh], false);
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

        let only_gmail = build_install_plan(&[gmail], false);
        assert!(!only_gmail.needs_sudo);
        assert!(only_gmail.command.as_deref().unwrap().contains("dl.google.com/workspace-cli/install.sh"));

        let empty = build_install_plan(&[], false);
        assert_eq!(empty.command, None);
        assert!(!empty.needs_sudo);
    }

    #[test]
    fn parse_app_selection_accepts_names_aliases_numbers_and_keywords() {
        let offered: Vec<&AppSpec> = APPS.iter().collect();
        let ready = vec!["whatsapp".to_string(), "github".to_string()];
        assert_eq!(parse_app_selection("1, 9, wacli", &offered, &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(), ["whatsapp", "github"]);
        assert_eq!(parse_app_selection("ready", &offered, &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(), ["whatsapp", "github"]);
        assert_eq!(parse_app_selection("none", &offered, &ready).unwrap().len(), 0);
        assert_eq!(parse_app_selection("sms", &offered, &ready).unwrap()[0].id, "imessage");
        let linux: Vec<&AppSpec> = APPS.iter().filter(|a| !a.macos_only).collect();
        assert_eq!(parse_app_selection("SMS", &linux, &ready).unwrap()[0].id, "android-sms");
        assert!(parse_app_selection("imessage", &linux, &ready).unwrap_err().contains("isn't available"));
        assert_eq!(parse_app_selection("all", &offered, &ready).unwrap().len(), APPS.len());
        assert_eq!(
            parse_app_selection("gwscli,cmail,gh", &offered, &ready).unwrap().iter().map(|a| a.id).collect::<Vec<_>>(),
            ["gmail", "cloudmail", "github"]
        );
        assert!(parse_app_selection("99", &offered, &ready).is_err());
        assert!(parse_app_selection("slack", &offered, &ready).is_err());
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
        let github = sources.get("github").expect("github source");
        assert_eq!(github.command, vec!["gh", "api", "notifications?all=true&is_done=false"]);
        assert_eq!(
            github.actions.get("archive").map(Vec::as_slice),
            Some(["gh", "api", "-X", "DELETE", "notifications/threads/{id}"].map(String::from).as_slice())
        );
        let gmail = sources.get("gmail").expect("gmail source");
        assert_eq!(
            gmail.actions.get("undo_spam").map(Vec::as_slice),
            Some(["gwscli", "gmail", "unmark_thread_spam", "--threadId", "{id}"].map(String::from).as_slice())
        );
        assert_eq!(
            gmail.actions.get("undo_trash").map(Vec::as_slice),
            Some(["gwscli", "gmail", "untrash_thread", "--threadId", "{id}"].map(String::from).as_slice())
        );
        let cloudmail = sources.get("cloudmail").expect("cloudmail source");
        assert_eq!(
            cloudmail.actions.get("undo_block").map(Vec::as_slice),
            Some(["cloudmail", "screener", "approve", "{from}"].map(String::from).as_slice())
        );
        std::fs::remove_dir_all(dir).unwrap();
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
    fn omarchy_local_ai_delegation_installs_starts_updates_removes_and_guides_when_absent() {
        let dir = std::env::temp_dir().join(format!("for-you-setup-omarchy-{}", crate::random::uuid()));
        let bin = dir.join("bin");
        let empty_bin = dir.join("empty-bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&empty_bin).unwrap();

        // 1. Without `omarchy-local-ai` on PATH (and no reachable local server), setup guides cleanly to cloud Google.
        let no_engine_env = Env::from([
            ("PATH".into(), empty_bin.to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), dir.join("cfg").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
        ]);
        let probe_absent = probe_decision(&no_engine_env, &dir);
        assert!(!probe_absent.omarchy_local_ai_installed);
        assert!(!probe_absent.omarchy_model_installed);
        assert!(!probe_absent.local_reachable);
        let err = setup_omarchy_decision(&no_engine_env, &dir, false).unwrap_err();
        assert!(err.contains("omarchy-local-ai") && err.contains("--decision google") && err.contains("LLAMA_DECISION_BASE_URL"), "{err}");
        let update_err = update_decision_model(&no_engine_env, &dir, false).unwrap_err();
        assert!(update_err.contains("omarchy-local-ai") && update_err.contains("--decision google"), "{update_err}");

        // 2. Stand-in `omarchy-local-ai` script records invoked subcommands and updates scratch status.json.
        let calls_log = dir.join("omarchy-calls.log");
        let state_dir = dir.join(".local/state/omarchy/agent-local");
        let fake_engine = bin.join("omarchy-local-ai");
        let script = format!(
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "{log}"
/bin/mkdir -p "{state}"
case "$1" in
  use|start)
    printf '%s\n' '{{"models":{{"ghost-decision-0.8b":{{"recipe":"ghost-decision-0.8b","kind":"decision","unit":"active","port":11439,"endpoint":"http://127.0.0.1:11439/v1","ctx":8192,"name":"Ghost Decision 0.8B"}}}}}}' > "{state}/status.json"
    ;;
  update)
    printf 'Updated ghost-decision-0.8b\n'
    ;;
  remove)
    printf '{{"models":{{}}}}\n' > "{state}/status.json"
    ;;
esac
"#,
            log = calls_log.display(),
            state = state_dir.display(),
        );
        std::fs::write(&fake_engine, script).unwrap();
        std::fs::set_permissions(&fake_engine, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = Env::from([
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("XDG_CONFIG_HOME".into(), dir.join("cfg").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
        ]);

        // Install delegates to `omarchy-local-ai use ghost-decision-0.8b`.
        let installed = setup_omarchy_decision(&env, &dir, false).unwrap();
        assert_eq!(installed.action, "installed");
        assert_eq!(installed.managed_by, "omarchy-local-ai");
        assert_eq!(installed.recipe, DECISION_MODEL_RECIPE);
        assert_eq!(installed.endpoint.as_deref(), Some("http://127.0.0.1:11439/v1"));
        assert_eq!(installed.port, Some(11439));

        // Update delegates to `omarchy-local-ai update ghost-decision-0.8b`.
        let (updated_recipe, detail) = update_decision_model(&env, &dir, false).unwrap();
        assert_eq!(updated_recipe, DECISION_MODEL_RECIPE);
        assert!(detail.contains("Updated ghost-decision-0.8b"), "{detail}");

        // If stopped (`unit: "inactive"`), setup delegates to `omarchy-local-ai start ghost-decision-0.8b`.
        std::fs::write(
            state_dir.join("status.json"),
            r#"{"models":{"ghost-decision-0.8b":{"recipe":"ghost-decision-0.8b","kind":"decision","unit":"inactive","port":11439,"endpoint":"http://127.0.0.1:11439/v1"}}}"#,
        )
        .unwrap();
        let started = setup_omarchy_decision(&env, &dir, false).unwrap();
        assert_eq!(started.action, "started");

        // Remove delegates to `omarchy-local-ai remove ghost-decision-0.8b` AND cleans legacy standalone unit + data dir.
        let legacy_unit = legacy_decision_unit_path(&env, &dir);
        let legacy_data = legacy_decision_dir(&env, &dir);
        std::fs::create_dir_all(legacy_unit.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&legacy_data).unwrap();
        std::fs::write(&legacy_unit, "[Unit]\nDescription=legacy\n").unwrap();
        std::fs::write(legacy_data.join("old.gguf"), b"legacy").unwrap();
        // Keep systemctl off PATH during remove test so host user systemd is untouched.
        let mut isolated_remove_env = env.clone();
        isolated_remove_env.insert("PATH".into(), bin.to_string_lossy().into_owned());
        assert!(remove_local_decision(&isolated_remove_env, &dir).unwrap());
        assert!(!legacy_unit.exists());
        assert!(!legacy_data.exists());

        let logged = std::fs::read_to_string(&calls_log).unwrap();
        let calls: Vec<&str> = logged.lines().collect();
        assert_eq!(calls, vec!["use ghost-decision-0.8b", "update ghost-decision-0.8b", "start ghost-decision-0.8b", "remove ghost-decision-0.8b",]);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn macos_adapters_probe_install_plan_config_and_launchd_plist() {
        // 1. Selection & batched macOS install plan (zero sudo, one Ghost install, unified `icloud` CLI).
        let picked = parse_app_selection("imessage, apple-mail, apple-reminders, apple-calendar", &APPS.iter().collect::<Vec<_>>(), &[]).unwrap();
        assert_eq!(picked.iter().map(|a| a.id).collect::<Vec<_>>(), ["imessage", "apple-mail", "apple-reminders", "apple-calendar"]);
        assert!(picked[1..].iter().all(|a| a.cli == "icloud"));
        assert_eq!(find_app("icloud").map(|a| a.id), Some("icloud"));
        assert_eq!(find_app("messages").map(|a| a.id), Some("imessage"));
        assert_eq!(find_app("sms").map(|a| a.id), Some("imessage"));
        assert_eq!(find_app("smscli").map(|a| a.id), Some("android-sms"));
        assert_eq!(find_app("apple-tasks").map(|a| a.id), Some("apple-reminders"));
        assert_eq!(find_app("reminders-app").map(|a| a.id), Some("apple-reminders"));
        assert_eq!(find_app("ical").map(|a| a.id), Some("apple-calendar"));
        assert_eq!(find_app("mail-app").map(|a| a.id), Some("apple-mail"));
        for removed in ["ghost-apple", "imsg", "remindctl", "memo", "intents-mcp"] {
            assert!(find_app(removed).is_none(), "removed CLI {removed} must not resolve");
            assert!(APPS.iter().all(|a| a.cli != removed), "APPS must not depend on {removed}");
        }
        assert_eq!(default_events_for("imessage"), default_events_for("android-sms"));
        assert!(default_sources_for("imessage").is_empty());
        let mail_src = default_sources_for("apple-mail");
        assert_eq!(mail_src["apple-mail"]["command"], json!(["icloud", "mail", "list", "--unread", "--quiet"]));
        assert_eq!(mail_src["apple-mail"]["actions"]["archive"], json!(["icloud", "mail", "edit", "{id}", "--mailbox", "archive"]));
        assert_eq!(mail_src["apple-mail"]["actions"]["undo_archive"], json!(["icloud", "mail", "edit", "{id}", "--mailbox", "inbox"]));
        assert_eq!(mail_src["apple-mail"]["actions"]["trash"], json!(["icloud", "mail", "delete", "{id}", "--yes"]));
        assert_eq!(default_sources_for("icloud")["icloud-mail"]["actions"], mail_src["apple-mail"]["actions"]);
        let rem_src = default_sources_for("apple-reminders");
        assert_eq!(rem_src["apple-reminders"]["command"], json!(["icloud", "reminders", "list", "--quiet"]));
        assert_eq!(rem_src["apple-reminders"]["actions"]["archive"], json!(["icloud", "reminders", "edit", "{id}", "--done"]));
        assert_eq!(rem_src["apple-reminders"]["actions"]["undo_archive"], json!(["icloud", "reminders", "edit", "{id}", "--undone"]));
        assert!(rem_src["apple-reminders"]["actions"].get("trash").is_none());
        let cal_src = default_sources_for("apple-calendar");
        assert_eq!(cal_src["apple-calendar"]["command"], json!(["icloud", "calendar", "list", "--range", "today", "--quiet"]));

        let plan = build_install_plan(&picked, true);
        assert!(!plan.needs_sudo);
        assert_eq!(
            plan.command.as_deref(),
            Some(
                "curl -fsSL https://github.com/ferdousbhai/messages-for-omarchy/releases/latest/download/install-macos.sh | bash -s -- smscli && curl -fsSL https://ferdousbhai.com/ghost/install.sh | bash"
            )
        );
        assert_eq!(
            find_app("wacli").unwrap().sign_in(true),
            "wacli auth && launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ferdousbhai.wacli-sync.plist"
        );
        assert_eq!(find_app("wacli").unwrap().sign_in(false), "wacli auth && systemctl --user enable --now wacli-sync");
        let mac_mail: Vec<&AppSpec> = ["hey", "cloudmail", "github"].iter().map(|id| find_app(id).unwrap()).collect();
        let mac_plan = build_install_plan(&mac_mail, true);
        assert!(!mac_plan.needs_sudo);
        assert_eq!(mac_plan.command.as_deref(), Some("brew install gh && brew install --cask basecamp/tap/hey ferdousbhai/tap/cloudmail"));

        // 2. Probing a single unified `icloud` stub (`mode: "macos_local"`) on a scratch PATH reports ready vs TCC-denied accurately.
        let dir = std::env::temp_dir().join(format!("for-you-macos-probe-{}", crate::random::uuid()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let write_stub = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_stub(
            "icloud",
            "case \"$1\" in\n  auth) printf '{\"ok\":true,\"data\":{\"signed_in\":true,\"mode\":\"macos_local\"}}\\n' ;;\n  *) printf '[]\\n' ;;\nesac",
        );

        let accounts = |list: &str| format!("printf '{{\"ok\":true,\"data\":{{\"sync_running\":true,\"accounts\":[{list}]}}}}\\n'");
        write_stub("smscli", &accounts(r#"{"linked":true,"iphone":true}"#));

        let env = Env::from([
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("XDG_CONFIG_HOME".into(), dir.join("cfg").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
        ]);
        let statuses = probe_apps(&env, &dir);
        assert!(statuses.iter().any(|s| s.spec.id == "android-sms" && !s.authenticated), "an iPhone is no Android phone");
        assert!(statuses.iter().all(|s| s.spec.id != "icloud"), "macOS icloud must not surface Linux icloud adapter: {statuses:?}");
        for id in ["imessage", "apple-mail", "apple-reminders", "apple-calendar"] {
            let st = statuses.iter().find(|s| s.spec.id == id).unwrap_or_else(|| panic!("missing {id}"));
            assert!(st.installed && st.authenticated, "expected {id} ready, got {st:?}");
        }
        // The chats are offered as on Linux, and numbers and `all` follow the list as shown.
        let mut stubs_only = env.clone();
        stubs_only.insert("PATH".into(), bin.to_string_lossy().into_owned());
        let statuses = probe_apps(&stubs_only, &dir);
        for id in ["whatsapp", "telegram", "signal", "android-sms"] {
            assert!(statuses.iter().any(|s| s.spec.id == id), "macOS must offer {id}");
        }
        let offered: Vec<&AppSpec> = statuses.iter().map(|s| s.spec).collect();
        for (i, spec) in offered.iter().enumerate() {
            assert_eq!(parse_app_selection(&(i + 1).to_string(), &offered, &[]).unwrap()[0].id, spec.id);
        }
        assert_eq!(parse_app_selection("all", &offered, &[]).unwrap().len(), offered.len());
        assert!(parse_app_selection("icloud", &offered, &[]).unwrap_err().contains("isn't available on this computer"));
        assert_eq!(find_app("icloud").map(|a| a.auth_hint), Some("icloud auth sign-in"));
        assert_eq!(find_app("icloud").map(|a| a.auth_argv), Some(&["icloud", "auth", "sign-in"][..]));

        // Denied FDA/TCC exits status 1 with JSON error on stderr and empty stdout.
        write_stub(
            "icloud",
            "case \"$1\" in\n  auth) printf '{\"ok\":true,\"data\":{\"signed_in\":true,\"mode\":\"macos_local\"}}\\n' ;;\n  reminders) printf '{\"ok\":false,\"error\":{\"code\":\"tcc_denied\",\"message\":\"permission denied\"}}\\n' >&2; exit 1 ;;\n  *) printf '[]\\n' ;;\nesac",
        );
        write_stub("smscli", &accounts(r#"{"linked":true,"iphone":false}"#));
        let denied = probe_apps(&env, &dir);
        assert!(denied.iter().any(|s| s.spec.id == "android-sms" && s.authenticated));
        let msg_st = denied.iter().find(|s| s.spec.id == "imessage").unwrap();
        assert!(msg_st.installed && !msg_st.authenticated);
        let rem_st = denied.iter().find(|s| s.spec.id == "apple-reminders").unwrap();
        assert!(rem_st.installed && !rem_st.authenticated);
        let mail_st = denied.iter().find(|s| s.spec.id == "apple-mail").unwrap();
        assert!(mail_st.installed && mail_st.authenticated);
        let cal_st = denied.iter().find(|s| s.spec.id == "apple-calendar").unwrap();
        assert!(cal_st.installed && cal_st.authenticated);

        // On Linux, a Linux `icloud` CLI (no `mode: "macos_local"`) must NOT surface macOS-only adapters.
        #[cfg(not(target_os = "macos"))]
        {
            write_stub(
                "icloud",
                "case \"$1\" in\n  auth) printf '{\"ok\":true,\"data\":{\"signed_in\":true,\"apple_id\":\"owner@example.com\"}}\\n' ;;\n  *) printf '[]\\n' ;;\nesac",
            );
            let linux_statuses = probe_apps(&env, &dir);
            assert!(linux_statuses.iter().any(|s| s.spec.id == "icloud" && s.authenticated));
            for id in ["imessage", "apple-mail", "apple-reminders", "apple-calendar"] {
                assert!(linux_statuses.iter().all(|s| s.spec.id != id), "Linux icloud must not show macOS-only {id}");
            }
        }

        // 3. Validate contrib/launchd/com.ferdousbhai.for-youd.plist contains required LaunchAgent keys.
        let plist_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/launchd/com.ferdousbhai.for-youd.plist");
        let plist = std::fs::read_to_string(&plist_path).expect("launchd plist exists");
        for needle in [
            "<string>com.ferdousbhai.for-youd</string>",
            "for-youd",
            "<string>7719</string>",
            "<key>RunAtLoad</key>",
            "<key>KeepAlive</key>",
            "<key>Umask</key>",
        ] {
            assert!(plist.contains(needle), "launchd plist missing {needle}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_packaging_and_installer_pin_match_package_version() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let version = crate::VERSION;

        // 1. plugin/manifest.json stays in version parity with Cargo.toml.
        let manifest: Value = serde_json::from_str(&std::fs::read_to_string(root.join("plugin/manifest.json")).expect("plugin/manifest.json"))
            .expect("valid manifest json");
        assert_eq!(manifest["version"].as_str(), Some(version), "plugin/manifest.json version mismatch");

        // 2. contrib/homebrew/for-you.rb template matches version and release asset structure.
        let formula = std::fs::read_to_string(root.join("contrib/homebrew/for-you.rb")).expect("contrib/homebrew/for-you.rb exists");
        for needle in [
            "class ForYou < Formula",
            &format!("version \"{version}\""),
            "for-you-#{version}-aarch64-apple-darwin.tar.gz",
            "for-you-#{version}-aarch64-unknown-linux-gnu.tar.gz",
            "for-you-#{version}-x86_64-unknown-linux-gnu.tar.gz",
            "__SHA256_AARCH64_APPLE_DARWIN__",
            "__SHA256_AARCH64_UNKNOWN_LINUX_GNU__",
            "__SHA256_X86_64_UNKNOWN_LINUX_GNU__",
            "bin.install \"for-you\", \"for-youd\"",
            "com.ferdousbhai.for-youd.plist",
            "\"--port\", \"7719\"",
            "for-you --version",
            "for-youd --version",
        ] {
            assert!(formula.contains(needle), "contrib/homebrew/for-you.rb missing {needle}");
        }

        let has_shell_pipe = |text: &str| {
            text.split('|').skip(1).any(|after| {
                let mut words = after.split_whitespace();
                let first = words.next();
                let cmd = if first == Some("sudo") { words.next() } else { first };
                matches!(cmd.map(|w| w.trim_matches(|c| c == '"' || c == '\'' || c == '`')), Some("sh" | "bash" | "zsh"))
            })
        };

        // 3. install.sh avoids GNU-only `install -D` and unpinned shell pipes.
        let install_sh_path = root.join("install.sh");
        let install_sh = std::fs::read_to_string(&install_sh_path).expect("install.sh exists");
        assert!(!install_sh.contains("install -D"), "install.sh must not use GNU-only install -D (breaks macOS BSD install)");
        assert!(!has_shell_pipe(&install_sh), "install.sh must not advertise unpinned shell pipes");

        // 4. README.md pins exact v<VERSION>/install.sh URL + SHA-256 and has no unpinned shell pipes.
        let readme = std::fs::read_to_string(root.join("README.md")).expect("README.md exists");
        assert!(!has_shell_pipe(&readme), "README.md must not use unpinned | bash or | sh pipes");
        let expected_url = format!("https://github.com/ferdousbhai/for-you/releases/download/v{version}/install.sh");
        assert!(readme.contains(&expected_url), "README.md missing pinned installer URL {expected_url}");

        let sha_output = Command::new("sha256sum")
            .arg(&install_sh_path)
            .output()
            .or_else(|_| Command::new("shasum").args(["-a", "256"]).arg(&install_sh_path).output())
            .expect("sha256sum or shasum available");
        assert!(sha_output.status.success(), "sha256 check command failed");
        let stdout = String::from_utf8(sha_output.stdout).expect("utf8 sha256 output");
        let digest = stdout.split_whitespace().next().expect("sha256 digest present");
        assert_eq!(digest.len(), 64, "unexpected sha256 digest: {digest}");
        assert!(readme.contains(digest), "README.md install.sh SHA-256 pin is out of date; expected {digest}");
    }
}
