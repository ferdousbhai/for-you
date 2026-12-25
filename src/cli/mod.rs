//! The `for-you` CLI: direct verbs for For you triage, decision classification, setup, and agent integration.
mod args;
mod common;
mod decide;
mod for_you;
mod output;
mod setup;

use crate::client::{Client, ClientError};
use crate::env::Env;
use args::{ParsedArgs, parse_args};
use output::{CommandDoc, Rendered, render_command_help, render_exit_codes, render_usage};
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

const EXIT_CODES: &[(i32, &str)] = &[
    (EXIT_SUCCESS, "Success."),
    (EXIT_FAILURE, "General failure."),
    (EXIT_USAGE, "Invalid command or flags."),
    (EXIT_UNREACHABLE, "Cannot reach for-youd."),
    (EXIT_UNAUTHORIZED, "Unauthorized (invalid or missing API token)."),
    (EXIT_NOT_FOUND, "Requested item or resource not found."),
];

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
    Command { doc: CommandDoc { verb, usage, summary, example }, boolean, value, run }
}

fn commands() -> Vec<Command> {
    let none: &[&str] = &[];
    let fy_bool: &[&str] = &["refresh", "undo"];
    let fy_val: &[&str] = &["hours", "source", "from", "snippet", "kind", "id", "url"];
    vec![
        command(
            "list",
            "list [--refresh] [--json] [-q]",
            "List curated For you items (default when called with no verb).",
            "for-you --refresh",
            fy_bool,
            fy_val,
            for_you::list_command,
        ),
        command(
            "add",
            "add <title> [--source <name>] [--from <who>] [--snippet <text>] [--url <https://...>] [--kind <kind>] [--id <id>]",
            "Post an item into For you.",
            "for-you add \"CI green\" --source ci",
            fy_bool,
            fy_val,
            for_you::add_command,
        ),
        command(
            "open",
            "open <id>",
            "Open a For you item in its local app, browser, or editor.",
            "for-you open reminder:Work:1234",
            fy_bool,
            fy_val,
            for_you::open_command,
        ),
        command(
            "done",
            "done <id> [--undo] [--json] [-q]",
            "Mark a For you item handled (ticks Reminders or clears by fingerprint).",
            "for-you done reminder:Work:1234",
            fy_bool,
            fy_val,
            for_you::done_command,
        ),
        command(
            "act",
            "act <id> <archive|spam|trash|block> [--json] [-q]",
            "Execute a configured source action on an item.",
            "for-you act source:mail:42 archive",
            fy_bool,
            fy_val,
            for_you::act_command,
        ),
        command(
            "undo",
            "undo <action-id> [--json] [-q]",
            "Undo a logged action and protect the sender on source actions.",
            "for-you undo act-12345678",
            fy_bool,
            fy_val,
            for_you::undo_command,
        ),
        command("log", "log [--json] [-q]", "Show the recent reversible action ledger.", "for-you log", fy_bool, fy_val, for_you::log_command),
        command(
            "dismiss",
            "dismiss <id> [--undo] [--json] [-q]",
            "Hide an item until its content changes.",
            "for-you dismiss source:mail:42",
            fy_bool,
            fy_val,
            for_you::dismiss_command,
        ),
        command(
            "snooze",
            "snooze <id> [--hours <n>] [--undo] [--json] [-q]",
            "Snooze an item for 1–720 hours (default 24).",
            "for-you snooze source:mail:42 --hours 48",
            fy_bool,
            fy_val,
            for_you::snooze_command,
        ),
        command("inbox", "inbox [--json] [-q]", "List raw waiting event-watcher arrivals.", "for-you inbox", none, none, inbox_command),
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
            "decide",
            "decide [model [local|<provider>/<model>|list] | audit [--teacher] [--teacher-model <m>] [--export <file.jsonl>] [--overrides-only] [--sample <n>] [--source <name>] [--redact] [--clear]] [--batch] [--spec <file>] [--question <text>] [--json] [-q]",
            "Classify items with the decision model, inspect/switch models, or audit & export overrides/teacher labels for retraining.",
            "for-you decide audit --teacher --export overrides.jsonl",
            &["batch", "bool", "teacher", "clear", "redact", "overrides-only"],
            &["spec", "question", "choice", "score", "true", "false", "state", "teacher-model", "sample", "source", "export"],
            decide::decide_command,
        ),
        command(
            "setup",
            "setup [--status|--plan] [--decision local|google|none|remove] [--apps <list>] [--reminders|--no-reminders] [--disconnect <list>] [--import-ghost] [--update-decision] [--remove-decision] [--yes] [--json] [-q]",
            "Guided or one-command setup for the decision model (local 0.8B via omarchy-local-ai or cloud Gemini Decision 2), optional app CLIs, and local reminders.",
            "for-you setup --apps whatsapp,icloud,github --decision local --yes",
            &[
                "status",
                "plan",
                "yes",
                "force",
                "no-install",
                "no-auth",
                "reminders",
                "no-reminders",
                "remove-decision",
                "import-ghost",
                "update-decision",
            ],
            &["decision", "apps", "disconnect", "gemini-key-file"],
            setup::setup_command,
        ),
        command(
            "skill",
            "skill [install] [--json] [-q]",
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
        command("help", "help [command|exit-codes]", "Show command help or exit codes.", "for-you help decide", none, none, help_command),
    ]
}

fn inbox_command(ctx: &mut Context) -> Result<i32, CliError> {
    let body = ctx.request("GET", "/api/inbox", None)?;
    let items = body["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let watching = body["watching"].as_array().map(Vec::as_slice).unwrap_or_default();
    let dropped = body["dropped"].as_u64().unwrap_or(0);
    ctx.emit(&body, || {
        if items.is_empty() {
            let human = if watching.is_empty() {
                "Nothing waiting in inbox (no event watchers configured; run `for-you setup`).\n".to_string()
            } else {
                "Nothing waiting in inbox.\n".to_string()
            };
            return Rendered::Both { human, quiet: String::new() };
        }
        let mut lines: Vec<String> = items
            .iter()
            .map(|item| {
                let src = item["source"].as_str().unwrap_or("");
                let from = item["from"].as_str().unwrap_or("");
                let line = item["line"].as_str().unwrap_or("");
                if from.is_empty() { format!("[{src}] {line}") } else { format!("[{src}] {from}: {line}") }
            })
            .collect();
        let quiet = format!("{}\n", lines.join("\n"));
        if dropped > 0 {
            lines.push(format!("({dropped} older items dropped)"));
        }
        Rendered::Both { human: format!("{}\n", lines.join("\n")), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn context_command(ctx: &mut Context) -> Result<i32, CliError> {
    let prompt = ctx.parsed.positionals.join(" ");
    let mark_reviewed = ctx.parsed.boolean("mark-reviewed");
    let body = ctx.request("POST", "/api/context", Some(&json!({ "prompt": prompt, "markReviewed": mark_reviewed })))?;
    let text = body["block"].as_str().map(|s| format!("{s}\n")).unwrap_or_default();
    ctx.emit(&body, || Rendered::Both { human: text.clone(), quiet: text });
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

fn skill_command(ctx: &mut Context) -> Result<i32, CliError> {
    match ctx.parsed.positionals.first().map(String::as_str) {
        None | Some("install") => {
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
        Some(other) => Err(CliError::usage(format!("for-you skill does not know \"{other}\"; use `for-you skill install`."))),
    }
}

fn status_command(ctx: &mut Context) -> Result<i32, CliError> {
    let body = ctx.request("GET", "/api/status", None)?;
    let ver = body["version"].as_str().unwrap_or("");
    let fy = body["forYou"].as_u64().unwrap_or(0);
    let inbox = body["inbox"].as_u64().unwrap_or(0);
    let dm = &body["decisionModel"];
    let dm_text = if let Some(obj) = dm.as_object() {
        let name = obj.get("name").and_then(Value::as_str).or_else(|| obj.get("chosen").and_then(Value::as_str)).unwrap_or("active");
        let place = obj.get("where").and_then(Value::as_str).unwrap_or("local");
        format!("{name} ({place})")
    } else {
        "none".to_string()
    };
    ctx.emit(&body, || Rendered::Both {
        human: format!("for-youd {ver} · decision model: {dm_text} · For you: {fy} · inbox: {inbox}\n"),
        quiet: format!("{fy}\n"),
    });
    Ok(EXIT_SUCCESS)
}

fn help_command(ctx: &mut Context) -> Result<i32, CliError> {
    let cmds = commands();
    let text = match ctx.parsed.positionals.first().map(String::as_str) {
        None => render_usage(&cmds.iter().map(|c| &c.doc).collect::<Vec<_>>()),
        Some("exit-codes") => render_exit_codes(EXIT_CODES),
        Some(topic) => {
            let cmd = cmds.iter().find(|c| c.doc.verb == topic).ok_or_else(|| CliError::usage(format!("Unknown command: {topic}")))?;
            render_command_help(&cmd.doc)
        }
    };
    ctx.out(&text);
    Ok(EXIT_SUCCESS)
}

pub fn main(args: &[String], runtime: &mut Runtime<'_>) -> i32 {
    let cmds = commands();
    let first = args.first().map(String::as_str);
    if matches!(first, Some("-v" | "--version")) && args.len() == 1 {
        let _ = writeln!(runtime.stdout, "{}", crate::VERSION);
        return EXIT_SUCCESS;
    }
    if matches!(first, Some("-h" | "--help")) {
        let text = render_usage(&cmds.iter().map(|c| &c.doc).collect::<Vec<_>>());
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
                let _ = writeln!(runtime.stderr, "Unknown command '{word}'. Run `for-you help` for commands.");
                return EXIT_USAGE;
            }
        },
    };

    let parsed = match parse_args(rest, cmd.boolean, cmd.value) {
        Ok(p) => p,
        Err(err) => {
            let _ = writeln!(runtime.stderr, "{}", err.message);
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

        // 2. Plan mode selects google/gemini-decision-2 + batched selective install for gmail & whatsapp.
        let (code_p, plan, err_p) = run_cli(&["setup", "--decision", "google", "--apps", "gmail,whatsapp", "--no-reminders", "--plan", "--json"]);
        assert_eq!(code_p, EXIT_SUCCESS, "stderr: {err_p}");
        assert_eq!(plan["decisionModel"], "google/gemini-decision-2");
        assert_eq!(plan["remindersEnabled"], Value::Bool(false));
        let cmd = plan["oneCommandInstall"].as_str().unwrap();
        assert!(cmd.contains("wacli") && cmd.contains("workspace-cli") && !cmd.contains("tgcli"));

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
}
