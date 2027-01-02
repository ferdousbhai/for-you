//! The `for-you` CLI: direct verbs for For you triage, decision classification, setup, and agent integration.
mod args;
mod common;
mod decide;
mod for_you;
mod learn;
mod output;
mod setup;
mod wait;

use crate::client::{Client, ClientError};
use crate::env::Env;
use args::{ParsedArgs, parse_args};
use output::{CommandDoc, Rendered, render_command_help, render_usage};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_UNREACHABLE: i32 = 3;
pub const EXIT_UNAUTHORIZED: i32 = 4;
pub const EXIT_NOT_FOUND: i32 = 5;

const EMBEDDED_SKILL: &str = include_str!("../../skills/for-you/SKILL.md");

pub struct Stdin<'a> {
    pub reader: &'a mut dyn BufRead,
    pub is_tty: bool,
}

pub struct Runtime<'a> {
    pub env: &'a Env,
    pub home: &'a Path,
    pub stdin: &'a mut dyn BufRead,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub timeout: Option<Duration>,
}

#[derive(Debug)]
pub(crate) struct CliError {
    pub exit_code: i32,
    pub message: String,
}

impl CliError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self { exit_code: EXIT_USAGE, message: message.into() }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self { exit_code: EXIT_FAILURE, message: message.into() }
    }
}

impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        let exit_code = match &error {
            ClientError::Unreachable(_) => EXIT_UNREACHABLE,
            ClientError::Unauthorized { .. } => EXIT_UNAUTHORIZED,
            ClientError::Status { status: 404, .. } => EXIT_NOT_FOUND,
            ClientError::Status { status: 400, .. } => EXIT_USAGE,
            _ => EXIT_FAILURE,
        };
        Self { exit_code, message: error.to_string() }
    }
}

pub(crate) struct CliRuntime<'a> {
    pub env: &'a Env,
    pub home: &'a Path,
    pub stdin: Stdin<'a>,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdout_is_tty: bool,
}

pub(crate) struct Context<'a> {
    pub parsed: ParsedArgs,
    pub runtime: CliRuntime<'a>,
    pub timeout: Duration,
    client: Option<Client>,
}

impl<'a> Context<'a> {
    pub fn client(&mut self) -> Result<&mut Client, CliError> {
        if self.client.is_none() {
            self.client = Some(Client::discover(self.runtime.env, self.runtime.home)?);
        }
        Ok(self.client.as_mut().unwrap())
    }

    pub fn request(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, CliError> {
        let timeout = self.timeout;
        Ok(self.client()?.request(method, path, body, Some(timeout))?)
    }

    pub fn out(&mut self, text: &str) {
        let _ = self.runtime.stdout.write_all(text.as_bytes());
    }

    pub fn emit(&mut self, json_value: &Value, render: impl FnOnce() -> Rendered) {
        if self.parsed.boolean("json") {
            let text = serde_json::to_string_pretty(json_value).unwrap_or_else(|_| json_value.to_string());
            self.out(&format!("{text}\n"));
            return;
        }
        let quiet = self.parsed.boolean("quiet");
        match render() {
            Rendered::Both { human, quiet: q } => self.out(if quiet { &q } else { &human }),
            Rendered::Secondary(msg) => {
                if !quiet {
                    self.out(&msg);
                }
            }
        }
    }
}

type Run = fn(&mut Context) -> Result<i32, CliError>;

struct Command {
    doc: CommandDoc,
    boolean: &'static [&'static str],
    value: &'static [&'static str],
    hidden: bool,
    run: Run,
}

fn command(
    verb: &'static str,
    usage: &'static str,
    summary: &'static str,
    example: &'static str,
    boolean: &'static [&'static str],
    value: &'static [&'static str],
    run: Run,
) -> Command {
    Command { doc: CommandDoc { verb, usage, summary, example }, boolean, value, hidden: false, run }
}

fn hidden_command(
    verb: &'static str,
    usage: &'static str,
    summary: &'static str,
    example: &'static str,
    boolean: &'static [&'static str],
    value: &'static [&'static str],
    run: Run,
) -> Command {
    Command { doc: CommandDoc { verb, usage, summary, example }, boolean, value, hidden: true, run }
}

fn commands() -> Vec<Command> {
    let none: &[&str] = &[];
    vec![
        command(
            "list",
            "list [--refresh] [--limit <n>] [--json] [-q]",
            "List curated For you items (default; cap 20 in text).",
            "for-you --refresh --limit 20",
            &["refresh"],
            &["limit"],
            for_you::list_command,
        ),
        command(
            "add",
            "add <title> [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>] [--kind <kind>] [--id <id>]",
            "Post an item into For you.",
            "for-you add \"CI green\" --source ci",
            none,
            &["source", "from", "snippet", "kind", "id", "url"],
            for_you::add_command,
        ),
        command(
            "open",
            "open <id>",
            "Open a For you item in its local app, browser, or editor.",
            "for-you open reminder:Work:1234",
            none,
            none,
            for_you::open_command,
        ),
        command(
            "done",
            "done <id> [--undo] [--json] [-q]",
            "Mark a For you item handled (ticks Reminders or clears by fingerprint).",
            "for-you done reminder:Work:1234",
            &["undo"],
            none,
            for_you::done_command,
        ),
        command(
            "act",
            "act <id> <archive|spam|trash|block|handle|urgent|not_urgent> [--json] [-q]",
            "Execute a configured source action or record urgency/handled status.",
            "for-you act source:mail:42 archive",
            none,
            none,
            for_you::act_command,
        ),
        command(
            "undo",
            "undo <action-id> [--json] [-q]",
            "Undo a logged action and protect the sender on source actions.",
            "for-you undo act-12345678",
            none,
            none,
            for_you::undo_command,
        ),
        command(
            "dismiss",
            "dismiss <id> [--undo] [--json] [-q]",
            "Hide an item until its content changes.",
            "for-you dismiss source:mail:42",
            &["undo"],
            none,
            for_you::dismiss_command,
        ),
        command(
            "snooze",
            "snooze <id> [--hours <n>] [--undo] [--json] [-q]",
            "Snooze an item for 1–720 hours (default 24).",
            "for-you snooze source:mail:42 --hours 48",
            &["undo"],
            &["hours"],
            for_you::snooze_command,
        ),
        hidden_command(
            "inbox",
            "inbox [--limit <n>] [--json] [-q]",
            "List raw waiting event-watcher arrivals (internal bar widget bridge).",
            "for-you inbox --json",
            none,
            &["limit"],
            inbox_command,
        ),
        command(
            "context",
            "context <prompt...> [--mark-reviewed] [--json] [-q]",
            "Return curated <for-you> or <inbox> context for an agent turn.",
            "for-you context \"What is urgent today?\"",
            &["mark-reviewed"],
            none,
            context_command,
        ),
        command(
            "wake",
            "wake [--source <name>] [--app <app>] [--subcommand <sub>] [--json] [-q]",
            "Wake matching snapshot pollers immediately.",
            "for-you wake --app cloudmail --subcommand archive",
            none,
            &["source", "app", "subcommand"],
            wake_command,
        ),
        command(
            "wait",
            "wait <add <when> (--do <prompt> [--agent <name>] [--model <name>] | -- <cmd...>) [--source <csv>] [--match <csv>] [--cwd <dir>] [--confidence <0.5-1>] [--expires <days>] [--repeat] [--include-existing] [--id <id>] | remove <id> [--undo] | test <id>> [--json] [-q]",
            "Wait for an incoming condition X via the decision model, then run Y.",
            "for-you wait add \"Shopify approved payouts\" --match shopify --expires 60 --do \"Wire SHOPIFY_CATALOG_ID\"",
            &["repeat", "include-existing", "undo"],
            &["do", "agent", "model", "cwd", "source", "match", "confidence", "expires", "id"],
            wait::wait_command,
        ),
        command(
            "decide",
            "decide [model [local|<provider>/<model>] | audit [--teacher] [--teacher-model <m>] [--export <file.jsonl>] [--overrides-only] [--sample <n>] [--clear]] [--batch] [--spec <file>] [--question <text>] [--json] [-q]",
            "Classify items, switch decision models, or run teacher shadow audit & export.",
            "for-you decide audit --teacher --export overrides.jsonl",
            &["batch", "bool", "teacher", "clear", "overrides-only"],
            &["spec", "question", "choice", "score", "true", "false", "state", "teacher-model", "sample", "source", "export"],
            decide::decide_command,
        ),
        command(
            "learn",
            "learn [--now] [--undo] [--key <sg_live_...>] [--force] [--json] [-q]",
            "Inspect, update, or roll back personal For you memory.",
            "for-you learn --now",
            &["now", "undo", "force"],
            &["key"],
            learn::learn_command,
        ),
        command(
            "setup",
            "setup [--status|--plan] [--decision local|google|none|update|remove] [--apps <list>] [--reminders|--no-reminders] [--disconnect <list>] [--import-ghost] [--yes] [--json] [-q]",
            "Configure decision model, optional apps, and local reminders.",
            "for-you setup --apps whatsapp,icloud,github --decision local --yes",
            &["status", "plan", "yes", "force", "no-install", "no-auth", "reminders", "no-reminders", "import-ghost"],
            &["decision", "apps", "disconnect", "gemini-key-file"],
            setup::setup_command,
        ),
        command(
            "skill",
            "skill install [--json] [-q]",
            "Install the agent skill to ~/.agents/skills/for-you/SKILL.md.",
            "for-you skill install",
            none,
            none,
            skill_command,
        ),
        command(
            "status",
            "status [--json] [-q]",
            "Check for-youd health, active decision model, and waiting counts.",
            "for-you status --json",
            none,
            none,
            status_command,
        ),
    ]
}

fn inbox_command(ctx: &mut Context) -> Result<i32, CliError> {
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage("for-you inbox takes no positional arguments. Try: for-you inbox --limit 20"));
    }
    let explicit_limit = for_you::parse_limit(ctx, "inbox")?;
    let mut body = ctx.request("GET", "/api/inbox", None)?;
    let all_items = body["items"].as_array().cloned().unwrap_or_default();
    let total = all_items.len();
    let has_watchers = body["watching"].as_bool().unwrap_or(false);
    let dropped = body["dropped"].as_u64().unwrap_or(0);
    let display_limit = explicit_limit.unwrap_or(for_you::DEFAULT_LIST_LIMIT);
    let shown = total.min(display_limit);
    let failing = failing_watchers(&body);
    if let Some(lim) = explicit_limit
        && ctx.parsed.boolean("json")
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("items".to_string(), Value::Array(all_items.iter().take(lim).cloned().collect()));
        obj.insert("total".to_string(), json!(total));
        obj.insert("truncated".to_string(), json!(total > lim));
    }
    ctx.emit(&body, || {
        if total == 0 {
            let human = if !has_watchers {
                "Nothing waiting in inbox (0; no event watchers configured). Try: for-you setup --status\n".to_string()
            } else {
                "Nothing waiting in inbox (0).\n".to_string()
            };
            return Rendered::Both { human: human + &failing, quiet: String::new() };
        }
        let mut lines: Vec<String> = all_items
            .iter()
            .take(display_limit)
            .map(|item| {
                let src = item["source"].as_str().unwrap_or("");
                let from = item["from"].as_str().unwrap_or("");
                let line = item["line"].as_str().unwrap_or("");
                if from.is_empty() { format!("[{src}] {line}") } else { format!("[{src}] {from}: {line}") }
            })
            .collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if shown < total {
            lines.push(format!("showing {shown} of {total} (pass --limit {total} for all)"));
        }
        if dropped > 0 {
            lines.push(format!("({dropped} older items dropped)"));
        }
        Rendered::Both { human: format!("{}\n{failing}", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

/// One line for each source whose watcher is down, empty when all run.
fn failing_watchers(body: &Value) -> String {
    let failing = body["failing"].as_object().into_iter().flatten();
    failing.map(|(source, why)| format!("{source} is not being watched: {}\n", why.as_str().unwrap_or("its watcher ended"))).collect()
}

fn context_command(ctx: &mut Context) -> Result<i32, CliError> {
    let prompt = ctx.parsed.positionals.join(" ");
    let mark_reviewed = ctx.parsed.boolean("mark-reviewed");
    let body = ctx.request("POST", "/api/context", Some(&json!({ "prompt": prompt, "markReviewed": mark_reviewed })))?;
    let block = body["block"].as_str().unwrap_or("").trim();
    ctx.emit(&body, || {
        if block.is_empty() {
            Rendered::Both { human: "Nothing in For you context (0 items).\n".to_string(), quiet: String::new() }
        } else {
            let text = format!("{block}\n");
            Rendered::Both { human: text.clone(), quiet: text }
        }
    });
    Ok(EXIT_SUCCESS)
}

fn wake_command(ctx: &mut Context) -> Result<i32, CliError> {
    let mut payload = serde_json::Map::new();
    for key in ["source", "app", "subcommand"] {
        if let Some(val) = ctx.parsed.string(key) {
            payload.insert(key.to_string(), Value::String(val.to_string()));
        }
    }
    let body = ctx.request("POST", "/api/wake", Some(&Value::Object(payload)))?;
    ctx.emit(&body, || Rendered::Secondary("Woke matching pollers.\n".to_string()));
    Ok(EXIT_SUCCESS)
}

/// Bring an installed skill up to this version. One that is not installed stays so.
pub fn refresh_installed_skill(home: &Path) -> std::io::Result<()> {
    let path = home.join(".agents/skills/for-you/SKILL.md");
    match std::fs::read_to_string(&path) {
        Ok(current) if current != EMBEDDED_SKILL => crate::private_file::write_text_atomic(&path, EMBEDDED_SKILL),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn skill_command(ctx: &mut Context) -> Result<i32, CliError> {
    let args: Vec<&str> = ctx.parsed.positionals.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["install"] => {
            let dest = ctx.runtime.home.join(".agents").join("skills").join("for-you").join("SKILL.md");
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| CliError::failure(format!("Cannot create {}: {e}", parent.display())))?;
            }
            crate::private_file::write_text_atomic(&dest, EMBEDDED_SKILL)
                .map_err(|e| CliError::failure(format!("Cannot write {}: {e}", dest.display())))?;

            // Link into any installed harness skill directories (Claude Code, Codex) so all
            // harnesses discover the canonical ~/.agents/skills/for-you skill automatically.
            let mut linked = Vec::new();
            #[cfg(unix)]
            for harness_dir in [".claude", ".codex"] {
                let root = ctx.runtime.home.join(harness_dir);
                if !root.is_dir() {
                    continue;
                }
                let skills_dir = root.join("skills");
                if std::fs::create_dir_all(&skills_dir).is_err() {
                    continue;
                }
                let link_path = skills_dir.join("for-you");
                let target = std::path::Path::new("../../.agents/skills/for-you");
                match std::fs::symlink_metadata(&link_path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if std::fs::read_link(&link_path).ok().as_deref() != Some(target) {
                            let _ = std::fs::remove_file(&link_path);
                            if std::os::unix::fs::symlink(target, &link_path).is_ok() {
                                linked.push(link_path.display().to_string());
                            }
                        } else {
                            linked.push(link_path.display().to_string());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound && std::os::unix::fs::symlink(target, &link_path).is_ok() => {
                        linked.push(link_path.display().to_string());
                    }
                    _ => {}
                }
            }

            let body = json!({ "ok": true, "path": dest.display().to_string(), "linked": linked });
            ctx.emit(&body, || {
                if linked.is_empty() {
                    Rendered::Secondary(format!("Installed for-you skill to {}.\n", dest.display()))
                } else {
                    Rendered::Secondary(format!("Installed for-you skill to {} (linked: {}).\n", dest.display(), linked.join(", ")))
                }
            });
            Ok(EXIT_SUCCESS)
        }
        [] => Err(CliError::usage("Missing subcommand for `for-you skill`. Try: for-you skill install")),
        [other] => Err(CliError::usage(format!("for-you skill does not know \"{other}\". Try: for-you skill install"))),
        _ => Err(CliError::usage("for-you skill install takes no extra arguments. Try: for-you skill install")),
    }
}

fn status_command(ctx: &mut Context) -> Result<i32, CliError> {
    let body = ctx.request("GET", "/api/status", None)?;
    let ver = body["version"].as_str().unwrap_or("");
    let fy = body["forYou"].as_u64().unwrap_or(0);
    let inbox = body["inbox"].as_u64().unwrap_or(0);
    let waits = body["waits"].as_u64().unwrap_or(0);
    let dm = &body["decisionModel"];
    let dm_text = if let Some(obj) = dm.as_object() {
        let name = obj.get("name").and_then(Value::as_str).or_else(|| obj.get("chosen").and_then(Value::as_str)).unwrap_or("active");
        let place = obj.get("where").and_then(Value::as_str).unwrap_or("local");
        format!("{name} ({place})")
    } else {
        "none".to_string()
    };
    ctx.emit(&body, || Rendered::Both {
        human: format!("for-youd {ver} · decision model: {dm_text} · For you: {fy} · inbox: {inbox} · waits: {waits}\n{}", failing_watchers(&body)),
        quiet: format!("{fy}\n"),
    });
    Ok(EXIT_SUCCESS)
}

fn suggest_command(word: &str, cmds: &[Command]) -> String {
    let lower = word.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "show" | "ls" | "items" | "feed" | "unread" | "check" | "triage" => Some("for-you list --json"),
        "refresh" | "sync" | "poll" | "update" => Some("for-you --refresh --json"),
        "complete" | "finish" | "resolve" | "close" | "clear" | "mark" => Some("for-you done <id>"),
        "archive" => Some("for-you act <id> archive"),
        "trash" | "delete" | "rm" | "remove" => Some("for-you act <id> trash"),
        "spam" => Some("for-you act <id> spam"),
        "block" => Some("for-you act <id> block"),
        "log" | "history" | "actions" | "ledger" => Some(
            "sqlite3 -readonly -json ~/.local/share/for-you/state.sqlite \"SELECT id, source, action, from_who, title, dry_run, undone, at FROM actions ORDER BY pos ASC LIMIT 20\"",
        ),
        "audit" => Some("for-you decide audit"),
        "train" | "memory" => Some("for-you learn"),
        "model" | "models" => Some("for-you decide model"),
        "hide" | "ignore" | "mute" => Some("for-you dismiss <id>"),
        "post" | "create" | "new" | "push" => Some("for-you add \"<title>\""),
        "config" | "connect" | "install" | "init" | "apps" => Some("for-you setup --status --json"),
        "doctor" | "health" | "ping" => Some("for-you status --json"),
        "skills" => Some("for-you skill install"),
        "watch" | "trigger" | "triggers" | "waits" | "when" | "await" => Some("for-you wait add \"<when X>\" --do \"<do Y>\""),
        "help" => Some("for-you --help"),
        _ => None,
    };
    if let Some(cmd) = mapped {
        return cmd.to_string();
    }
    if let Some((_, best)) = cmds
        .iter()
        .filter(|c| !c.hidden)
        .filter_map(|c| {
            let d = args::edit_distance(&lower, c.doc.verb);
            (d <= 2).then_some((d, c.doc.verb))
        })
        .min_by_key(|(d, _)| *d)
    {
        return format!("for-you {best}");
    }
    "for-you --help".to_string()
}

pub fn main(args: &[String], runtime: &mut Runtime<'_>) -> i32 {
    let cmds = commands();
    let first = args.first().map(String::as_str);
    if matches!(first, Some("-v" | "--version")) && args.len() == 1 {
        let _ = writeln!(runtime.stdout, "{}", crate::VERSION);
        return EXIT_SUCCESS;
    }
    if matches!(first, Some("-h" | "--help")) {
        let visible_docs: Vec<&CommandDoc> = cmds.iter().filter(|c| !c.hidden).map(|c| &c.doc).collect();
        let text = render_usage(&visible_docs);
        let _ = runtime.stdout.write_all(text.as_bytes());
        return EXIT_SUCCESS;
    }

    // Default to `list` when called with no args or only flags (e.g. `for-you`, `for-you --refresh`, `for-you --json`).
    let (cmd, rest) = match first {
        None => (&cmds[0], args),
        Some(word) if word.starts_with('-') => (&cmds[0], args),
        Some(word) => match cmds.iter().find(|c| c.doc.verb == word) {
            Some(found) => (found, &args[1..]),
            None => {
                let msg = format!("Unknown command '{word}'. Try: {}", suggest_command(word, &cmds));
                if args.iter().any(|a| a == "--json") {
                    let _ = writeln!(runtime.stdout, "{}", json!({ "error": { "message": msg } }));
                } else {
                    let _ = writeln!(runtime.stderr, "{msg}");
                }
                return EXIT_USAGE;
            }
        },
    };

    let parsed = match parse_args(rest, cmd.doc.verb, cmd.boolean, cmd.value) {
        Ok(p) => p,
        Err(err) => {
            if rest.iter().any(|a| a == "--json") {
                let _ = writeln!(runtime.stdout, "{}", json!({ "error": { "message": err.message } }));
            } else {
                let _ = writeln!(runtime.stderr, "{}", err.message);
            }
            return err.exit_code;
        }
    };
    if parsed.boolean("help") {
        let _ = runtime.stdout.write_all(render_command_help(&cmd.doc).as_bytes());
        return EXIT_SUCCESS;
    }
    if parsed.boolean("version") {
        let _ = writeln!(runtime.stdout, "{}", crate::VERSION);
        return EXIT_SUCCESS;
    }

    let mut ctx = Context {
        parsed,
        runtime: CliRuntime {
            env: runtime.env,
            home: runtime.home,
            stdin: Stdin { reader: runtime.stdin, is_tty: runtime.stdin_is_tty },
            stdout: runtime.stdout,
            stderr: runtime.stderr,
            stdout_is_tty: runtime.stdout_is_tty,
        },
        timeout: runtime.timeout.unwrap_or(crate::client::CONTROL_TIMEOUT),
        client: None,
    };
    match (cmd.run)(&mut ctx) {
        Ok(code) => code,
        Err(err) => {
            if ctx.parsed.boolean("json") {
                let _ = writeln!(ctx.runtime.stdout, "{}", json!({ "error": { "message": err.message } }));
            } else {
                let _ = writeln!(ctx.runtime.stderr, "{}", err.message);
            }
            err.exit_code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_install_writes_skill_markdown_into_owner_home() {
        let dir = std::env::temp_dir().join(format!("for-you-skill-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::create_dir_all(dir.join(".codex")).unwrap();
        let env = Env::new();
        let mut stdin = std::io::empty();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut runtime = Runtime {
            env: &env,
            home: &dir,
            stdin: &mut stdin,
            stdin_is_tty: false,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_tty: false,
            timeout: None,
        };
        let code = main(&["skill".into(), "install".into()], &mut runtime);
        assert_eq!(code, EXIT_SUCCESS, "stderr: {}", String::from_utf8_lossy(&stderr));
        let skill_file = dir.join(".agents/skills/for-you/SKILL.md");
        let body = std::fs::read_to_string(&skill_file).unwrap();
        assert!(body.contains("name: for-you"));
        assert!(body.contains("google/gemini-decision-2"));
        assert!(body.contains("for-you decide"));
        assert!(dir.join(".claude/skills/for-you/SKILL.md").is_file(), "Claude Code symlink should resolve SKILL.md");
        assert!(dir.join(".codex/skills/for-you/SKILL.md").is_file(), "Codex symlink should resolve SKILL.md");
        std::fs::write(&skill_file, "an older version").unwrap();
        refresh_installed_skill(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&skill_file).unwrap(), EMBEDDED_SKILL);
        std::fs::remove_file(&skill_file).unwrap();
        refresh_installed_skill(&dir).unwrap();
        assert!(!skill_file.exists(), "a skill that is not installed stays so");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_status_plan_and_reminders_toggle_work_for_agents_with_gemini_decision_2() {
        let dir = std::env::temp_dir().join(format!("for-you-setup-cli-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("Documents/Reminders")).unwrap();
        std::fs::create_dir_all(dir.join("empty-bin")).unwrap();
        let env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), dir.join("empty-bin").to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("FOR_YOU_PORT".into(), "1".into()),
        ]);

        let run_cli = |args: &[&str]| -> (i32, Value, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            let out_str = String::from_utf8(stdout).unwrap();
            let err_str = String::from_utf8(stderr).unwrap();
            let parsed = serde_json::from_str(&out_str).unwrap_or(Value::String(out_str));
            (code, parsed, err_str)
        };

        // 1. Self-describing agent status advertises both local 0.8B and cloud Gemini Decision 2 + all optional apps,
        // and recommends cloud Gemini Decision 2 when `omarchy-local-ai` is not installed.
        let (code, status, err) = run_cli(&["setup", "--status", "--json"]);
        assert_eq!(code, EXIT_SUCCESS, "stderr: {err}");
        assert_eq!(status["decision"]["probe"]["omarchyLocalAiInstalled"], Value::Bool(false));
        let options = status["decision"]["options"].as_array().unwrap();
        assert!(options.iter().any(|o| o["id"] == "local" && o["available"] == Value::Bool(false)));
        assert!(options.iter().any(|o| o["id"] == "google" && o["model"] == "google/gemini-decision-2" && o["recommended"] == Value::Bool(true)));
        let apps = status["apps"].as_array().unwrap();
        assert!(apps.len() >= 8);
        assert!(apps.iter().all(|a| a["optional"] == Value::Bool(true)));
        assert!(apps.iter().any(|a| a["id"] == "gmail" && a["oauthUrl"].as_str().is_some()));
        assert_eq!(status["localFiles"]["reminders"]["enabled"], Value::Bool(true));
        assert_eq!(status["localFiles"]["notes"]["autoScanned"], Value::Bool(false));
        assert!(!status["agentGuide"].as_array().unwrap().is_empty());

        // 1b. Default `--plan --json` without `omarchy-local-ai` recommends cloud google/gemini-decision-2,
        // and explicit `--decision local --yes` guides clearly to `--decision google` or `omarchy-local-ai`.
        let (code_def, default_plan, err_def) = run_cli(&["setup", "--apps", "none", "--plan", "--json"]);
        assert_eq!(code_def, EXIT_SUCCESS, "stderr: {err_def}");
        assert_eq!(default_plan["decisionModel"], "google/gemini-decision-2");
        let (code_loc, loc_err, _) = run_cli(&["setup", "--decision", "local", "--apps", "none", "--yes", "--json"]);
        assert_ne!(code_loc, EXIT_SUCCESS);
        let msg = loc_err["error"]["message"].as_str().unwrap_or("");
        assert!(msg.contains("omarchy-local-ai") && msg.contains("--decision google"), "{msg}");

        // 2. Plan mode selects google/gemini-decision-2 + batched selective install for gmail & one more app.
        let (app, pkg) = if cfg!(target_os = "macos") { ("cloudmail", "tap/cloudmail") } else { ("whatsapp", "wacli") };
        let apps = format!("gmail,{app}");
        let (code_p, plan, err_p) = run_cli(&["setup", "--decision", "google", "--apps", &apps, "--no-reminders", "--plan", "--json"]);
        assert_eq!(code_p, EXIT_SUCCESS, "stderr: {err_p}");
        assert_eq!(plan["decisionModel"], "google/gemini-decision-2");
        assert_eq!(plan["remindersEnabled"], Value::Bool(false));
        let cmd = plan["oneCommandInstall"].as_str().unwrap();
        assert!(cmd.contains(pkg) && cmd.contains("workspace-cli") && !cmd.contains("tgcli"));

        // 3. Non-interactive `--no-reminders --apps none --decision none --yes --json` persists reminders=false cleanly.
        let (code_y, res, err_y) = run_cli(&["setup", "--decision", "none", "--apps", "none", "--no-reminders", "--yes", "--json"]);
        assert_eq!(code_y, EXIT_SUCCESS, "stderr: {err_y}");
        assert_eq!(res["remindersEnabled"], Value::Bool(false));
        assert!(!crate::config::read_for_you_config(&crate::config::config_path(&env, &dir)).unwrap().reminders);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn for_you_open_invokes_system_opener_for_native_apple_urls_https_and_documents_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-open-cli-{}", crate::random::uuid()));
        let docs = dir.join("Documents");
        let rem_dir = docs.join("Reminders");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&rem_dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let today = crate::clock::now_iso()[..10].to_string();
        let rem_file = rem_dir.join("Work.md");
        std::fs::write(&rem_file, format!("- [ ] Ship macOS port 📅 {today}\n")).unwrap();

        let opened_log = dir.join("opened.log");
        for opener in ["open", "xdg-open"] {
            let stub = bin.join(opener);
            std::fs::write(&stub, format!("#!/bin/sh\nprintf '%s %s\\n' '{opener}' \"$1\" >> '{}'\n", opened_log.display())).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned()),
            ("XDG_DOCUMENTS_DIR".into(), docs.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
        ]);

        let host = crate::host::ForYouHost::new(crate::host::ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: dir.join("config/for-you/config.json"),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            decision_model: None,
        });
        let listening = crate::server::start_server(crate::server::ServerOptions {
            host: host.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            port: 0,
            env: env.clone(),
            home: dir.clone(),
        })
        .unwrap();
        env.insert("FOR_YOU_PORT".into(), listening.port.to_string());

        let urls = [
            ("native:mail:1", "message://%3Cabc%40example.com%3E"),
            ("native:messages:2", "messages://open?chat=%2B14155551212"),
            ("native:rem:3", "x-apple-reminderkit://REMCDReminder/REM-101"),
            ("native:cal:4", "ical://ekevent/EVT-202"),
            ("native:note:5", "mobilenotes://showNote?identifier=NOTE-303"),
            ("native:web:6", "https://github.com/ferdousbhai/for-you"),
        ];
        for (id, url) in urls {
            host.post_for_you(crate::for_you::PostedItem {
                id: id.into(),
                kind: "source".into(),
                source: "macos".into(),
                title: format!("Item {id}"),
                from: "tester".into(),
                snippet: String::new(),
                at: crate::clock::now_ms(),
                url: Some(url.into()),
                open: None,
            });
        }

        let run_cli = |args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        // Find the local Markdown reminder id from `for-you --json`.
        let (list_code, list_out, list_err) = run_cli(&["--json"]);
        assert_eq!(list_code, EXIT_SUCCESS, "stderr: {list_err}");
        let feed: Value = serde_json::from_str(&list_out).unwrap();
        let rem_id = feed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["kind"] == "reminder")
            .and_then(|i| i["id"].as_str())
            .expect("reminder item present")
            .to_string();

        for (id, _) in urls {
            let (code, _, err) = run_cli(&["open", id, "--json"]);
            assert_eq!(code, EXIT_SUCCESS, "open {id} failed: {err}");
        }
        let (rem_code, _, rem_err) = run_cli(&["open", &rem_id, "--json"]);
        assert_eq!(rem_code, EXIT_SUCCESS, "open {rem_id} failed: {rem_err}");

        // Wait briefly for spawned stub scripts to flush their log lines.
        let expected_count = urls.len() + 1;
        let ready = (0..40).any(|_| {
            std::fs::read_to_string(&opened_log).map(|s| s.lines().count() >= expected_count).unwrap_or(false)
                || (std::thread::sleep(Duration::from_millis(25)), false).1
        });
        assert!(ready, "opener stub log did not collect all {expected_count} entries");

        let logged = std::fs::read_to_string(&opened_log).unwrap();
        let expected_bin = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        for (_, url) in urls {
            assert!(logged.lines().any(|l| l == format!("{expected_bin} {url}")), "missing {expected_bin} {url} in:\n{logged}");
        }
        let canonical_rem = std::fs::canonicalize(&rem_file).unwrap();
        assert!(logged.lines().any(|l| l == format!("{expected_bin} {}", canonical_rem.display())), "missing file open in:\n{logged}");

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_empathy_self_healing_errors_bounded_limits_empty_states_and_dry_run_safety() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-empathy-cli-{}", crate::random::uuid()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cfg_dir = dir.join("config/for-you");
        std::fs::create_dir_all(&cfg_dir).unwrap();

        // Bind then immediately drop a loopback TCP listener to get a guaranteed-closed port (no live daemon touched).
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned()),
            ("XDG_DOCUMENTS_DIR".into(), dir.join("Documents").to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("FOR_YOU_PORT".into(), closed_port.to_string()),
        ]);

        let run_cli = |env: &Env, args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        // 1. Service-down self-healing error: never raw "Connection refused", always actionable `Try: ...`.
        let (code, _, err) = run_cli(&env, &["status"]);
        assert_eq!(code, EXIT_UNREACHABLE);
        assert!(err.contains("for-youd is not running") && err.contains("Try:"), "stderr: {err}");
        assert!(!err.contains("Connection refused"), "must not expose raw OS error: {err}");
        let (code_j, out_j, _) = run_cli(&env, &["status", "--json"]);
        assert_eq!(code_j, EXIT_UNREACHABLE);
        let parsed_j: Value = serde_json::from_str(&out_j).unwrap();
        assert!(parsed_j["error"]["message"].as_str().unwrap().contains("Try:"));

        // 2. Self-healing unknown commands & flags (including `--json` mode).
        for (bad, want) in [
            ("show", "for-you list --json"),
            ("archive", "for-you act <id> archive"),
            ("complete", "for-you done <id>"),
            ("doctor", "for-you status --json"),
            ("stauts", "for-you status"),
        ] {
            let (c, _, e) = run_cli(&env, &[bad]);
            assert_eq!(c, EXIT_USAGE);
            assert!(e.contains("Try:") && e.contains(want), "for {bad}: {e}");
        }
        let (cj, oj, _) = run_cli(&env, &["show", "--json"]);
        assert_eq!(cj, EXIT_USAGE);
        assert!(serde_json::from_str::<Value>(&oj).unwrap()["error"]["message"].as_str().unwrap().contains("Try:"));

        let (cf, _, ef) = run_cli(&env, &["list", "--refesh"]);
        assert_eq!(cf, EXIT_USAGE);
        assert!(ef.contains("--refresh") && ef.contains("Try: for-you list --help"), "{ef}");

        let (cd, _, ed) = run_cli(&env, &["setup", "--dry-run"]);
        assert_eq!(cd, EXIT_USAGE);
        assert!(ed.contains("--plan") && ed.contains("Try: for-you setup --help"), "{ed}");

        let (clog, _, elog) = run_cli(&env, &["log"]);
        assert_eq!(clog, EXIT_USAGE);
        assert!(elog.contains("sqlite3 -readonly -json") && elog.contains("state.sqlite"), "{elog}");

        let (cz, _, ez) = run_cli(&env, &["list", "--limit", "0"]);
        assert_eq!(cz, EXIT_USAGE);
        assert!(ez.contains("--limit must be at least 1") && ez.contains("Try:"), "{ez}");

        // 3. Spin up an isolated scratch daemon to verify explicit empty states, bounded `--limit`, and dry-run/undo clarity.
        let stub = bin.join("icloud");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg_path = cfg_dir.join("config.json");
        std::fs::write(
            &cfg_path,
            json!({
                "forYou": { "reminders": false },
                "sources": {
                    "dry-mail": {
                        "command": ["icloud", "mail", "list", "--unread", "--quiet"],
                        "every": "1h",
                        "actions": {
                            "archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "archive"],
                            "undo_archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "inbox"]
                        },
                        "dryRun": true
                    },
                    "live-mail": {
                        "command": ["icloud", "mail", "list", "--unread", "--quiet"],
                        "every": "1h",
                        "actions": {
                            "archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "archive"],
                            "undo_archive": ["icloud", "mail", "edit", "{id}", "--mailbox", "inbox"]
                        },
                        "dryRun": false
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let host = crate::host::ForYouHost::new(crate::host::ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: cfg_path,
            owner_home: dir.clone(),
            env: env.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            decision_model: None,
        });
        let listening = crate::server::start_server(crate::server::ServerOptions {
            host: host.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            port: 0,
            env: env.clone(),
            home: dir.clone(),
        })
        .unwrap();
        env.insert("FOR_YOU_PORT".into(), listening.port.to_string());

        // Explicit empty states (zero silent empty stdout, zero ANSI escapes), and `--help` hides internal `inbox`.
        for (args, expected) in [(&[][..], "(0)"), (&["inbox"][..], "(0"), (&["context", "hello"][..], "(0 items)")] {
            let (c, out, err) = run_cli(&env, args);
            assert_eq!(c, EXIT_SUCCESS, "args={args:?} stderr={err}");
            assert!(out.contains(expected), "args={args:?} stdout={out:?}");
            assert!(!out.contains('\x1b'), "must not emit ANSI escapes: {out:?}");
        }
        let (c_help, out_help, _) = run_cli(&env, &["--help"]);
        assert_eq!(c_help, EXIT_SUCCESS);
        assert!(!out_help.contains("\n  inbox "), "hidden widget RPC `inbox` must not appear in --help:\n{out_help}");
        assert!(!out_help.contains("\n  log "), "removed `log` must not appear in --help:\n{out_help}");
        assert!(!out_help.contains("\n  help "), "removed `help` verb must not appear in --help:\n{out_help}");

        // Bounded default `--limit` (20) + explicit `-n 5` + JSON truncation only when `--limit` passed.
        for i in 0..25 {
            host.post_for_you(crate::for_you::PostedItem {
                id: format!("worker:item-{i:02}"),
                kind: "worker".into(),
                source: "ci".into(),
                title: format!("Build #{i:02}"),
                from: "ci".into(),
                snippet: String::new(),
                at: crate::clock::now_ms() - i as i64 * 1_000,
                url: None,
                open: None,
            });
        }
        let (c_def, out_def, _) = run_cli(&env, &[]);
        assert_eq!(c_def, EXIT_SUCCESS);
        assert!(out_def.contains("showing 20 of 25 (pass --limit 25 for all)"), "{out_def}");
        assert!(!out_def.contains('\x1b'));

        let (c_n5, out_n5, _) = run_cli(&env, &["-n", "5"]);
        assert_eq!(c_n5, EXIT_SUCCESS);
        assert!(out_n5.contains("showing 5 of 25 (pass --limit 25 for all)"), "{out_n5}");

        let (c_j5, out_j5, _) = run_cli(&env, &["--limit", "5", "--json"]);
        assert_eq!(c_j5, EXIT_SUCCESS);
        let j5: Value = serde_json::from_str(&out_j5).unwrap();
        assert_eq!(j5["items"].as_array().unwrap().len(), 5);
        assert_eq!(j5["total"], 25);
        assert_eq!(j5["truncated"], Value::Bool(true));

        let (c_jall, out_jall, _) = run_cli(&env, &["--json"]);
        assert_eq!(c_jall, EXIT_SUCCESS);
        let jall: Value = serde_json::from_str(&out_jall).unwrap();
        assert_eq!(jall["items"].as_array().unwrap().len(), 25);

        // Crystal-clear `for-you act` Undo guidance, invalid-action recovery, and bounded `for-you log --limit`.
        host.for_you_store().replace_source(
            "live-mail",
            vec![
                crate::for_you::Candidate {
                    id: "source:live-mail:1".into(),
                    kind: "source".into(),
                    source: "live-mail".into(),
                    title: "Invoice 1".into(),
                    from: "Alice <a@example.com>".into(),
                    from_address: Some("a@example.com".into()),
                    raw_id: Some("1".into()),
                    snippet: String::new(),
                    due: None,
                    at: crate::clock::now_ms(),
                    fingerprint: "fp-live-1".into(),
                    open: None,
                },
                crate::for_you::Candidate {
                    id: "source:live-mail:2".into(),
                    kind: "source".into(),
                    source: "live-mail".into(),
                    title: "Invoice 2".into(),
                    from: "Bob <b@example.com>".into(),
                    from_address: Some("b@example.com".into()),
                    raw_id: Some("2".into()),
                    snippet: String::new(),
                    due: None,
                    at: crate::clock::now_ms(),
                    fingerprint: "fp-live-2".into(),
                    open: None,
                },
            ],
        );
        let _ = host.refresh_for_you(&crate::abort::Abort::new());

        let (c_bad_act, _, e_bad_act) = run_cli(&env, &["act", "source:live-mail:1", "remove"]);
        assert_eq!(c_bad_act, EXIT_USAGE);
        assert!(
            e_bad_act.contains("Allowed: archive, spam, trash, block") && e_bad_act.contains("Try: for-you act source:live-mail:1 archive"),
            "{e_bad_act}"
        );

        let (c_live1, out_live1, err_live1) = run_cli(&env, &["act", "source:live-mail:1", "archive"]);
        assert_eq!(c_live1, EXIT_SUCCESS, "stderr: {err_live1}");
        assert!(out_live1.contains("Ran archive on source:live-mail:1") && out_live1.contains("Undo: for-you undo "), "{out_live1}");

        let (c_live2, out_live2, err_live2) = run_cli(&env, &["act", "source:live-mail:2", "archive"]);
        assert_eq!(c_live2, EXIT_SUCCESS, "stderr: {err_live2}");
        assert!(out_live2.contains("Ran archive on source:live-mail:2") && out_live2.contains("Undo: for-you undo "), "{out_live2}");

        // Action ledger is persisted directly in WAL `state.sqlite` `actions` table.
        let db = crate::sqlite::SqliteDb::open(dir.join("data/for-you/state.sqlite")).unwrap();
        let act_rows = db.lock().query("SELECT item_id, action FROM actions ORDER BY pos ASC;", &[], |r| (r.text(0), r.text(1))).unwrap();
        assert_eq!(
            act_rows,
            vec![("source:live-mail:2".to_string(), "archive".to_string()), ("source:live-mail:1".to_string(), "archive".to_string())]
        );

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removed_setup_and_skill_aliases_return_usage_errors_with_hints() {
        let dir = std::env::temp_dir().join(format!("for-you-surface-cli-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("empty-bin")).unwrap();
        let env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), dir.join("empty-bin").to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("FOR_YOU_PORT".into(), "1".into()),
        ]);

        let run_cli = |args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        // Cut duplicate/folded setup flags return usage errors with explicit Try: hints.
        let (c_rm, _, e_rm) = run_cli(&["setup", "--remove-decision"]);
        assert_eq!(c_rm, EXIT_USAGE);
        assert!(e_rm.contains("Try: for-you setup --decision remove"), "{e_rm}");

        let (c_up, _, e_up) = run_cli(&["setup", "--update-decision"]);
        assert_eq!(c_up, EXIT_USAGE);
        assert!(e_up.contains("Try: for-you setup --decision update"), "{e_up}");

        // Cut undocumented --decision CLI aliases return usage errors.
        for alias in [
            "1",
            "2",
            "3",
            "ghost-decision",
            "ghost-decision-0.8b",
            "cloud",
            "gemini",
            "gemini-2",
            "gemini-decision-2",
            "gemini-1",
            "gemini-decision-1",
            "skip",
            "keep",
            "off",
            "uninstall",
        ] {
            let (code, _, err) = run_cli(&["setup", "--decision", alias, "--plan"]);
            assert_eq!(code, EXIT_USAGE, "alias {alias} should be rejected");
            assert!(err.contains("Unknown --decision") && err.contains("Try:"), "alias {alias}: {err}");
        }

        // Canonical --decision values work in --plan --json, including update, remove, and google/gemini-decision-*.
        for (val, expected_action) in [
            ("local", "local_unavailable_use_cloud"),
            ("google", "configure_google_api_key"),
            ("google/gemini-decision-2", "configure_google_api_key"),
            ("google/gemini-decision-1", "configure_google_api_key"),
            ("none", "skip"),
            ("update", "local_unavailable_use_cloud"),
            ("remove", "remove_local"),
        ] {
            let (code, out, err) = run_cli(&["setup", "--decision", val, "--apps", "none", "--plan", "--json"]);
            assert_eq!(code, EXIT_SUCCESS, "decision={val} stderr={err}");
            let parsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed["decisionAction"], expected_action, "decision={val} out={out}");
        }

        // Live --decision remove and --decision update hit their handlers.
        let (c_rm_ok, out_rm_ok, err_rm_ok) = run_cli(&["setup", "--decision", "remove", "--json"]);
        assert_eq!(c_rm_ok, EXIT_SUCCESS, "stderr: {err_rm_ok}");
        assert_eq!(serde_json::from_str::<Value>(&out_rm_ok).unwrap()["ok"], Value::Bool(true));

        let (c_up_fail, out_up_fail, _) = run_cli(&["setup", "--decision", "update", "--json"]);
        assert_eq!(c_up_fail, EXIT_FAILURE);
        assert!(out_up_fail.contains("omarchy-local-ai"), "{out_up_fail}");

        // Bare `for-you skill` and extra args return usage errors with Try: for-you skill install.
        let (c_bare, _, e_bare) = run_cli(&["skill"]);
        assert_eq!(c_bare, EXIT_USAGE);
        assert!(e_bare.contains("Try: for-you skill install"), "{e_bare}");

        let (c_extra, _, e_extra) = run_cli(&["skill", "install", "extra"]);
        assert_eq!(c_extra, EXIT_USAGE);
        assert!(e_extra.contains("Try: for-you skill install"), "{e_extra}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_cli_round_trips_add_list_remove_undo_and_trailing_command() {
        let dir = std::env::temp_dir().join(format!("for-you-wait-cli-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("data/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("config/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("state/for-you")).unwrap();
        std::fs::create_dir_all(dir.join("runtime/for-you")).unwrap();

        let mut env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
        ]);

        let host = crate::host::ForYouHost::new(crate::host::ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: dir.join("config/for-you/config.json"),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            decision_model: None,
        });
        let listening = crate::server::start_server(crate::server::ServerOptions {
            host: host.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            port: 0,
            env: env.clone(),
            home: dir.clone(),
        })
        .unwrap();
        env.insert("FOR_YOU_PORT".into(), listening.port.to_string());

        let run_cli = |args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        let (c1, out1, err1) = run_cli(&[
            "wait",
            "add",
            "Shopify approved payouts",
            "--id",
            "shopify-payout",
            "--source",
            "hey,gmail",
            "--match",
            "shopify",
            "--agent",
            "agy",
            "--model",
            "Gemini Carbon (Low)",
            "--expires",
            "45",
            "--do",
            "Wire SHOPIFY_CATALOG_ID",
            "--json",
        ]);
        assert_eq!(c1, EXIT_SUCCESS, "stderr: {err1}");
        let w1: Value = serde_json::from_str(&out1).unwrap();
        assert_eq!(w1["wait"]["id"], "shopify-payout");
        assert_eq!(w1["wait"]["agent"], "agy");
        assert_eq!(w1["wait"]["model"], "Gemini Carbon (Low)");
        assert!(w1["wait"]["expiresAt"].as_i64().is_some_and(|exp| exp > crate::clock::now_ms()));

        let (c2, out2, err2) =
            run_cli(&["wait", "add", "PR merged", "--id", "pr-hook", "--source", "github", "--repeat", "--", "/bin/echo", "merged:{title}"]);
        assert_eq!(c2, EXIT_SUCCESS, "stderr: {err2}");
        assert!(out2.contains("Armed wait pr-hook"), "{out2}");

        let (c_list, _, err_list) = run_cli(&["wait"]);
        assert_eq!(c_list, EXIT_USAGE);
        assert!(err_list.contains("sqlite3 -readonly -json") && err_list.contains("FROM waits"), "{err_list}");

        let db = crate::sqlite::SqliteDb::open(dir.join("data/for-you/state.sqlite")).unwrap();
        let wait_ids = db.lock().query("SELECT id FROM waits ORDER BY pos ASC;", &[], |r| r.text(0)).unwrap();
        assert_eq!(wait_ids, vec!["pr-hook".to_string(), "shopify-payout".to_string()]);

        let (c_st, out_st, _) = run_cli(&["status"]);
        assert_eq!(c_st, EXIT_SUCCESS);
        assert!(out_st.contains("waits: 2"), "{out_st}");

        let (c_rm, out_rm, _) = run_cli(&["wait", "remove", "shopify-payout"]);
        assert_eq!(c_rm, EXIT_SUCCESS);
        assert!(out_rm.contains("Cancelled wait shopify-payout"), "{out_rm}");

        let (c_undo, out_undo, _) = run_cli(&["wait", "remove", "shopify-payout", "--undo"]);
        assert_eq!(c_undo, EXIT_SUCCESS);
        assert!(out_undo.contains("Re-armed wait shopify-payout"), "{out_undo}");

        let (c_bad, _, err_bad) = run_cli(&["wait", "add", "Missing action"]);
        assert_eq!(c_bad, EXIT_USAGE);
        assert!(err_bad.contains("--do"), "{err_bad}");

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn for_you_open_launches_exact_native_apps_strips_malloc_conf_focuses_hyprland_and_blocks_injection() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("for-you-open-apps-{}", crate::random::uuid()));
        let docs = dir.join("Documents");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        let launch_log = dir.join("launched.log");
        for app in ["cloudmail", "icloud", "wacli", "tgcli", "sigcli", "smscli", "gmsgcli", "imsgcli", "lastbook", "open"] {
            let stub = bin.join(app);
            std::fs::write(
                &stub,
                format!(
                    "#!/bin/sh\nprintf '%s|%s|%s|malloc=%s\\n' '{app}' \"$1\" \"$2\" \"${{MALLOC_CONF:-unset}}\" >> '{}'\n",
                    launch_log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Fake `hyprctl` strictly inside scratch PATH + scratch env (never touches real desktop compositor).
        #[cfg(target_os = "linux")]
        let hypr_log = {
            let log = dir.join("hyprctl.log");
            let hypr_stub = bin.join("hyprctl");
            std::fs::write(
                &hypr_stub,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"clients\" ]; then\n  printf '[{{\"class\":\"cloudmail\",\"address\":\"0x55a1\"}},{{\"class\":\"icloud-mail\",\"address\":\"0xdeadbeef\"}},{{\"class\":\"icloud-notes\",\"address\":\"bad;addr\"}}]\\n'\n  exit 0\nfi\nprintf '%s|%s\\n' \"$1\" \"$2\" >> '{}'\nexit 0\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&hypr_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
            log
        };

        let mut env = Env::from([
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("XDG_CONFIG_HOME".into(), dir.join("config").to_string_lossy().into_owned()),
            ("XDG_DATA_HOME".into(), dir.join("data").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), dir.join("state").to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR".into(), dir.join("runtime").to_string_lossy().into_owned()),
            ("XDG_DOCUMENTS_DIR".into(), docs.to_string_lossy().into_owned()),
            ("MALLOC_CONF".into(), "background_thread:false".into()),
            ("HYPRLAND_INSTANCE_SIGNATURE".into(), "test-instance-sig".into()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LLAMA_DECISION_BASE_URL".into(), "http://127.0.0.1:1".into()),
        ]);

        let host = crate::host::ForYouHost::new(crate::host::ForYouHostOptions {
            home_dir: dir.join("data/for-you"),
            config_path: dir.join("config/for-you/config.json"),
            owner_home: dir.clone(),
            env: env.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            decision_model: None,
        });
        let listening = crate::server::start_server(crate::server::ServerOptions {
            host: host.clone(),
            logger: crate::log::Logger::stderr(crate::log::Level::Error, false),
            port: 0,
            env: env.clone(),
            home: dir.clone(),
        })
        .unwrap();
        env.insert("FOR_YOU_PORT".into(), listening.port.to_string());

        let app_targets = [
            ("item:cm", "cloudmail", "t_9988"),
            ("item:ic-mail", "icloud", "mail:tABC123"),
            ("item:ic-cal", "icloud", "calendar:home/ev1~20990102T100000Z"),
            ("item:ic-rem", "icloud", "reminders:550E8400-E29B-41D4-A716-446655440000"),
            ("item:ic-notes", "icloud", "notes:Work/Spec.md"),
            ("item:wa", "wacli", "+1437/1555@s.whatsapp.net#3EB0"),
            ("item:tg", "tgcli", "main/u_42#991"),
            ("item:sig", "sigcli", "+1437/alice-uuid#1766564100000"),
            ("item:gmsg", "gmsgcli", "pixel/+15550142#3-2"),
            ("item:imsg", "imsgcli", "mac/+14155551212#p:0/GUID-99"),
            ("item:lb", "lastbook", "guide:first-aid"),
        ];
        for (id, app, oid) in app_targets {
            host.post_for_you(crate::for_you::PostedItem {
                id: id.into(),
                kind: "source".into(),
                source: app.into(),
                title: format!("Open {id}"),
                from: "tester".into(),
                snippet: String::new(),
                at: crate::clock::now_ms(),
                url: None,
                open: Some(crate::for_you::OpenTarget::App { app: app.into(), id: oid.into() }),
            });
        }

        // Symlink inside Documents pointing outside must be refused at open time.
        let secret = dir.join("outside.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        let escape_link = docs.join("escape.md");
        std::os::unix::fs::symlink(&secret, &escape_link).unwrap();
        host.post_for_you(crate::for_you::PostedItem {
            id: "item:escape".into(),
            kind: "worker".into(),
            source: "Reminders".into(),
            title: "Escape symlink".into(),
            from: String::new(),
            snippet: String::new(),
            at: crate::clock::now_ms(),
            url: None,
            open: Some(crate::for_you::OpenTarget::File(escape_link.to_string_lossy().into_owned())),
        });

        let run_cli = |args: &[&str]| -> (i32, String, String) {
            let mut stdin = std::io::empty();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut runtime = Runtime {
                env: &env,
                home: &dir,
                stdin: &mut stdin,
                stdin_is_tty: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_tty: false,
                timeout: None,
            };
            let code = main(&owned, &mut runtime);
            (code, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        for (id, _, _) in app_targets {
            let (code, _, err) = run_cli(&["open", id, "--json"]);
            assert_eq!(code, EXIT_SUCCESS, "open {id} failed: {err}");
        }

        // Symlink escape and missing item id fail cleanly.
        let (esc_code, _, esc_err) = run_cli(&["open", "item:escape"]);
        assert_eq!(esc_code, EXIT_FAILURE);
        assert!(esc_err.contains("outside the Documents directory"), "{esc_err}");

        let (miss_code, _, _) = run_cli(&["open", "item:does-not-exist"]);
        assert_eq!(miss_code, EXIT_NOT_FOUND);

        let expected_count = app_targets.len();
        let ready = (0..60).any(|_| {
            std::fs::read_to_string(&launch_log).map(|s| s.lines().count() >= expected_count).unwrap_or(false)
                || (std::thread::sleep(Duration::from_millis(25)), false).1
        });
        assert!(ready, "launch stub log did not collect all {expected_count} entries");

        let logged = std::fs::read_to_string(&launch_log).unwrap();
        for (_, app, oid) in app_targets {
            let want = if cfg!(target_os = "macos") && app == "imsgcli" {
                "open|messages://open?chat=%2B14155551212||malloc=unset".to_string()
            } else {
                format!("{app}|open|{oid}|malloc=unset")
            };
            assert!(logged.lines().any(|l| l == want), "missing {want} in:\n{logged}");
        }

        // On Linux, Hyprland focus ran for valid `0x...` addresses (`cloudmail`, `icloud-mail`) and skipped invalid `bad;addr`.
        #[cfg(target_os = "linux")]
        {
            let focused = std::fs::read_to_string(&hypr_log).unwrap_or_default();
            assert!(focused.contains("dispatch|hl.dsp.focus({ window = \"address:0x55a1\" })"), "{focused}");
            assert!(focused.contains("dispatch|hl.dsp.focus({ window = \"address:0xdeadbeef\" })"), "{focused}");
            assert!(!focused.contains("bad;addr"), "invalid hyprland address must never be dispatched: {focused}");
        }

        // Pure plan resolution checks: macOS `imsgcli` fallback to Apple Messages.app when `messages` GTK app is absent,
        // and strict rejection of unsafe URLs / non-allowlisted apps.
        let mac_bin = dir.join("mac-bin");
        std::fs::create_dir_all(&mac_bin).unwrap();
        let fake_open = mac_bin.join("open");
        std::fs::write(&fake_open, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mac_env = Env::from([("PATH".into(), mac_bin.to_string_lossy().into_owned())]);
        let imsg_plan = for_you::resolve_open_plan(
            &crate::for_you::OpenTarget::App { app: "imsgcli".into(), id: "mac/+14155551212#p:0/GUID-99".into() },
            &mac_env,
            &dir,
            true,
        )
        .unwrap();
        assert_eq!(imsg_plan.args, vec!["messages://open?chat=%2B14155551212".to_string()]);
        assert_eq!(imsg_plan.focus_class, None);

        for (bad_app, bad_id) in [("sh", "-c evil"), ("sh", "ok"), ("cloudmail", "--flag"), ("cloudmail", "bad\nid")] {
            assert!(
                for_you::resolve_open_plan(&crate::for_you::OpenTarget::App { app: bad_app.into(), id: bad_id.into() }, &env, &dir, false).is_err(),
                "must refuse unsafe app target {bad_app}:{bad_id}"
            );
        }

        for bad_url in ["http://example.com", "javascript:alert(1)", "file:///etc/passwd", "https://example.com/a b"] {
            assert!(
                for_you::resolve_open_plan(&crate::for_you::OpenTarget::Url(bad_url.into()), &env, &dir, false).is_err(),
                "must refuse unsafe url {bad_url}"
            );
        }

        // `POST /api/for-you` accepts validated `open` objects and ignores malicious ones.
        let mut client = crate::client::Client::local(&env, &dir).unwrap();
        let ok_post = client
            .request(
                "POST",
                "/api/for-you",
                Some(&json!({
                    "id": "api:open:ok",
                    "title": "API open target",
                    "open": { "kind": "app", "app": "cloudmail", "id": "t_api7" }
                })),
                None,
            )
            .unwrap();
        assert_eq!(ok_post["item"]["open"], json!({ "kind": "app", "app": "cloudmail", "id": "t_api7" }));

        let bad_post = client.request(
            "POST",
            "/api/for-you",
            Some(&json!({
                "id": "api:open:bad",
                "title": "Malicious open target",
                "open": { "kind": "app", "app": "sh", "id": "-c evil" }
            })),
            None,
        );
        assert!(bad_post.is_err(), "malicious open target must be rejected with 400: {bad_post:?}");

        listening.close();
        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
