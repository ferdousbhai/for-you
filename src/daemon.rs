//! `for-youd`: always-on local attention + decision triage daemon.
use crate::config::{DaemonConfig, Overrides, load_config};
use crate::env::Env;
use crate::host::{ForYouHost, ForYouHostOptions};
use crate::log::{Level, Logger, stderr_is_journal};
use crate::server::{ServerOptions, start_server};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

pub const USAGE: &str = "for-youd — local-first decision-model triage daemon

Usage:
  for-youd [options]
  for-youd api-token [--quiet]

Options:
  -p, --port <port>        TCP port to bind on 127.0.0.1 (default 7719)
      --home <dir>         Data directory (default ~/.local/share/for-you)
      --config <file>      Config file (default ~/.config/for-you/config.json)
      --log-level <level>  info | warn | error (default info)
  -h, --help               Show this message
  -v, --version            Show the version

Environment:
  FOR_YOU_PORT, FOR_YOU_HOME, FOR_YOU_CONFIG, FOR_YOU_API_TOKEN_FILE,
  XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_STATE_HOME, XDG_RUNTIME_DIR,
  XDG_DOCUMENTS_DIR
";

#[derive(Debug)]
struct ParsedArgs {
    overrides: Overrides,
    log_level: Level,
    help: bool,
    version: bool,
}

fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs { overrides: Overrides::default(), log_level: Level::Info, help: false, version: false };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value =
            |name: &str| inline.clone().or_else(|| rest.next().cloned()).ok_or_else(|| format!("Option '{name} <value>' argument missing"));
        match name {
            "-h" | "--help" => parsed.help = true,
            "-v" | "--version" => parsed.version = true,
            "-p" | "--port" => {
                let raw = value(name)?;
                parsed.overrides.port = Some(raw.parse::<u16>().map_err(|_| format!("Invalid port: {raw}"))?);
            }
            "--home" => parsed.overrides.home = Some(value(name)?),
            "--config" => parsed.overrides.config_path = Some(PathBuf::from(value(name)?)),
            "--log-level" => {
                let raw = value(name)?;
                parsed.log_level = Level::parse(&raw).ok_or_else(|| format!("Invalid log level: {raw}"))?;
            }
            other => return Err(format!("Unknown option '{other}'")),
        }
    }
    Ok(parsed)
}

fn daemon_env(config: &DaemonConfig, mut env: Env) -> Env {
    env.insert("FOR_YOU_PORT".into(), config.port.to_string());
    env.insert("FOR_YOU_CONFIG".into(), config.config_path.to_string_lossy().into_owned());
    env.insert("FOR_YOU_HOME".into(), config.home.to_string_lossy().into_owned());
    env
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signal: libc::c_int) {
    let byte = signal as u8;
    unsafe {
        libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
        libc::signal(signal, libc::SIG_DFL);
    }
}

struct ShutdownSignal {
    pipe: Option<libc::c_int>,
}

impl ShutdownSignal {
    fn install() -> Self {
        let mut ends = [0 as libc::c_int; 2];
        unsafe {
            if libc::pipe(ends.as_mut_ptr()) != 0 {
                return Self { pipe: None };
            }
            for fd in ends {
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
            let flags = libc::fcntl(ends[1], libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(ends[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            SIGNAL_PIPE.store(ends[1], Ordering::Relaxed);
            libc::signal(libc::SIGINT, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
        Self { pipe: Some(ends[0]) }
    }

    fn wait(&self) -> &'static str {
        let Some(pipe) = self.pipe else { return "none" };
        let mut byte = 0u8;
        loop {
            let read = unsafe { libc::read(pipe, (&raw mut byte).cast(), 1) };
            if read == 1 {
                break;
            }
            if read < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return "none";
        }
        if i32::from(byte) == libc::SIGINT { "SIGINT" } else { "SIGTERM" }
    }
}

pub fn main(args: &[String], process_env: Env, home: &Path) -> i32 {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprint!("{message}\n\n{USAGE}");
            return 2;
        }
    };
    if parsed.help {
        print!("{USAGE}");
        return 0;
    }
    if parsed.version {
        println!("{}", crate::VERSION);
        return 0;
    }
    let logger = Logger::stderr(parsed.log_level, stderr_is_journal(process_env.get("JOURNAL_STREAM").map(String::as_str)));
    let mut config = match load_config(&parsed.overrides, &process_env, home) {
        Ok(config) => config,
        Err(error) => {
            logger.error("configuration is invalid", json!({ "error": error }));
            return 1;
        }
    };
    if let Err(err) = crate::private_file::ensure_private_dir(&config.home) {
        logger.error("cannot create data dir", json!({ "home": config.home.display().to_string(), "error": err.to_string() }));
        return 1;
    }
    if let Err(error) = crate::sqlite::refuse_unconverted(&config.home) {
        logger.error("refusing to start", json!({ "error": error }));
        return 1;
    }
    if let Err(error) = crate::cli::refresh_installed_skill(home) {
        logger.warn("cannot update the agent skill", json!({ "error": error.to_string() }));
    }
    if config.port == 0 {
        match std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr()) {
            Ok(address) => config.port = address.port(),
            Err(error) => {
                logger.error("could not bind", json!({ "port": 0, "error": error.to_string() }));
                return 1;
            }
        }
    }
    let env = daemon_env(&config, process_env);
    let opened = ForYouHost::open(ForYouHostOptions {
        home_dir: config.home.clone(),
        config_path: config.config_path.clone(),
        owner_home: home.to_path_buf(),
        env: env.clone(),
        logger: logger.clone(),
        decision_model: config.decision_model.clone(),
    })
    .and_then(|host| Ok((host, crate::inbox::Inbox::open(crate::inbox::path(&config.home))?)));
    let (host, inbox) = match opened {
        Ok((host, inbox)) => (host, Arc::new(inbox)),
        Err(error) => {
            logger.error("cannot read state", json!({ "home": config.home.display().to_string(), "error": error.to_string() }));
            return 1;
        }
    };

    let watching = crate::abort::Abort::new();
    host.attach_inbox(inbox.clone());

    let polled_host = host.clone();
    let pollers = crate::sources_poll::Pollers {
        for_you: host.for_you_store(),
        inbox: Some(inbox.clone()),
        env: env.clone(),
        home: home.to_path_buf(),
        changed: Arc::new(move || polled_host.notify_sources_changed()),
        logger: logger.child(json!({ "part": "sources" })),
    };
    let poll_control = crate::sources_poll::watch_with_store(pollers, host.config_store(), watching.clone());
    host.attach_poll_control(poll_control.clone());

    let told = host.clone();
    let event_polls = poll_control.clone();
    let watchers = crate::inbox::Watchers {
        inbox,
        env: env.clone(),
        home: home.to_path_buf(),
        on_event: Arc::new(move |sig| {
            if let Some(outbound) = sig.outbound {
                told.notify_outbound_activity(outbound);
            }
            if sig.inbox_changed {
                told.notify_inbox_changed();
            }
            if sig.activity {
                event_polls.notify_event(&sig.source, sig.app.as_deref(), sig.subcommand.as_deref());
            }
        }),
        logger: logger.child(json!({ "part": "inbox" })),
    };
    let inbox_watcher = crate::inbox::watch_with_store(watchers, host.config_store(), watching.clone());

    let reminders_host = host.clone();
    crate::sources_poll::watch_reminders_dir(
        crate::xdg::documents_dir(&env, home),
        Arc::new(move || reminders_host.notify_reminders_changed()),
        watching.clone(),
    );

    if let Some(runtime_dir) = env.get("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(PathBuf::from) {
        let msg_host = host.clone();
        crate::sources_poll::watch_messages_dir(runtime_dir, Arc::new(move || msg_host.reconcile_messages_state()), watching.clone());
    }

    let shutdown = ShutdownSignal::install();
    let listening = match start_server(ServerOptions { host: host.clone(), logger: logger.clone(), port: config.port, env, home: home.to_path_buf() })
    {
        Ok(l) => l,
        Err(error) => {
            logger.error("could not bind", json!({ "port": config.port, "error": error }));
            watching.abort();
            poll_control.join();
            let _ = inbox_watcher.join();
            host.shutdown();
            return 1;
        }
    };
    logger.info(
        "listening",
        json!({
            "url": format!("http://127.0.0.1:{}", listening.port),
            "home": config.home.to_string_lossy(),
            "config": config.config_path.to_string_lossy(),
            "version": crate::VERSION,
        }),
    );

    let signal = shutdown.wait();
    logger.info("shutting down", json!({ "signal": signal }));
    listening.close();
    watching.abort();
    poll_control.join();
    let _ = inbox_watcher.join();
    host.shutdown();
    logger.info("stopped", serde_json::Value::Null);
    let _ = std::io::stderr().flush();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_start_on_old_state_or_state_it_cannot_read() {
        let dir = std::env::temp_dir().join(format!("for-you-daemon-{}", crate::random::uuid()));
        let home = dir.join("data");
        std::fs::create_dir_all(&home).unwrap();
        let env = Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let args: Vec<String> = ["--port", "0", "--home", &home.to_string_lossy()].map(str::to_string).to_vec();
        std::fs::write(home.join("waits.json"), "{}").unwrap();
        let said = crate::sqlite::refuse_unconverted(&home).unwrap_err();
        assert!(said.contains("waits.json") && said.contains("e267f21"), "{said}");
        assert_eq!(main(&args, env.clone(), &dir), 1);
        assert!(!home.join("state.sqlite").exists() && home.join("waits.json").exists());
        // Converted, or never old: no objection. A database that is not one is refused too, and left alone.
        std::fs::write(home.join("state.sqlite"), "not a database, and long enough to be read as one".repeat(20)).unwrap();
        assert!(crate::sqlite::refuse_unconverted(&home).is_ok());
        assert_eq!(main(&args, env, &dir), 1);
        assert!(std::fs::read_to_string(home.join("state.sqlite")).unwrap().starts_with("not a database"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
