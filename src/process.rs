//! Child processes: a command in its own process group whose output is handed
//! on as it arrives and whose whole group ends on abort or at its timeout (an
//! owner's `!command`, a hook, the model's `bash`), and a short-lived binary
//! whose output is collected (`tailscale`, `curl`). ghostd signals only a
//! group it spawned.
use crate::abort::Abort;
use crate::env::Env;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long a command gets to exit after SIGTERM before the group is killed.
pub(crate) const KILL_GRACE: Duration = Duration::from_secs(3);
/// The stderr kept for an error message.
const STDERR_TAIL_BYTES: usize = 8_192;
/// How long output may keep arriving after the process itself exits.
const PIPE_DRAIN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcessExit {
    pub code: Option<i32>,
    /// The signal that ended it, by number.
    pub signal: Option<i32>,
    /// The last bytes of stderr; empty when stderr was merged into stdout.
    pub stderr: String,
    /// The process could not start (not installed, not executable).
    pub spawn_error: Option<String>,
    /// Ended for outliving `ProcessOptions::timeout`.
    pub timed_out: bool,
}

pub struct ProcessOptions<'a> {
    pub argv: &'a [&'a str],
    pub cwd: &'a Path,
    pub env: &'a Env,
    pub abort: &'a Abort,
    /// How long it may run before its group is ended as on abort; None, as long as it likes.
    pub timeout: Option<Duration>,
    /// Written to the process's stdin, which is then closed; None, stdin is /dev/null.
    pub stdin: Option<&'a str>,
    /// Hand stderr to `on_output` too, in arrival order with stdout.
    pub merge_stderr: bool,
    /// Also call `on_output` with an empty chunk about every 50 ms while the
    /// process is quiet, so a caller can act on time passing.
    pub tick: bool,
}

/// A signal's name as a shell user knows it.
#[cfg(test)]
pub fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        libc::SIGABRT => "SIGABRT".into(),
        other => format!("signal {other}"),
    }
}

fn signal_group(pid: u32, signal: i32) {
    if pid <= 1 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: a plain syscall on a group ghostd spawned while the leader PID is pinned; ESRCH is fine.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

/// Non-reaping check for whether `pid` has exited (`WEXITED | WNOHANG | WNOWAIT`), keeping the
/// zombie un-reaped until all process-group signaling finishes so the kernel cannot reuse `pid`.
fn leader_exited_no_reap(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: zeroed `siginfo_t` passed to POSIX `waitid` on a child we spawned.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(libc::P_PID, pid, &raw mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) == 0 && info.si_pid() == pid as i32
    }
}

fn pump(mut source: impl Read + Send + 'static, tag: bool, sender: mpsc::SyncSender<(bool, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        while let Ok(read) = source.read(&mut buffer) {
            if read == 0 || sender.send((tag, buffer[..read].to_vec())).is_err() {
                break;
            }
        }
    });
}

/// Decodes a byte stream as UTF-8, holding back a character split across chunks.
#[derive(Default)]
struct Utf8Stream(Vec<u8>);

impl Utf8Stream {
    fn push(&mut self, chunk: &[u8]) -> String {
        self.0.extend_from_slice(chunk);
        let mut text = String::new();
        let mut pos = 0;
        while pos < self.0.len() {
            match std::str::from_utf8(&self.0[pos..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    pos = self.0.len();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        text.push_str(std::str::from_utf8(&self.0[pos..pos + valid]).expect("valid_up_to"));
                        pos += valid;
                    }
                    match error.error_len() {
                        Some(bad) => {
                            text.push('\u{fffd}');
                            pos += bad;
                        }
                        // An incomplete character at the end waits for its rest.
                        None => break,
                    }
                }
            }
        }
        self.0.drain(..pos);
        text
    }

    fn finish(&mut self) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&self.0).into_owned();
        self.0.clear();
        text
    }
}

/// Run `argv` in its own process group until it exits, or `abort` or the
/// timeout ends the group (SIGTERM, then SIGKILL). `on_output` gets stdout as it arrives. A
/// detached descendant that keeps the pipes open does not hold the call: it
/// ends with the command, not with its grandchildren.
pub fn run_process(options: ProcessOptions<'_>, mut on_output: impl FnMut(&str)) -> ProcessExit {
    let Some((command, args)) = options.argv.split_first() else {
        return ProcessExit { spawn_error: Some("empty command".into()), ..Default::default() };
    };
    let mut spawning = Command::new(command);
    spawning
        .args(args)
        .current_dir(options.cwd)
        .env_clear()
        .envs(options.env)
        .stdin(if options.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .process_group(0);
    // Merged, stdout and stderr are one pipe, so what the process wrote first
    // is read first; two pipes would be read in whichever order they woke.
    let merged = if options.merge_stderr {
        match std::io::pipe().and_then(|(reader, writer)| Ok((reader, writer.try_clone()?, writer))) {
            Ok((reader, stdout, stderr)) => {
                spawning.stdout(stdout).stderr(stderr);
                Some(reader)
            }
            Err(error) => return ProcessExit { spawn_error: Some(error.to_string()), ..Default::default() },
        }
    } else {
        spawning.stdout(Stdio::piped()).stderr(Stdio::piped());
        None
    };
    let spawned = spawning.spawn();
    // The builder holds this side's copies of the pipe's write end; the pipe ends only once they are closed.
    drop(spawning);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return ProcessExit { spawn_error: Some(error.to_string()), ..Default::default() },
    };
    let pid = child.id();
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), options.stdin) {
        let input = input.to_string();
        // A process may exit without reading its stdin; its exit still decides.
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    let (sender, receiver) = mpsc::sync_channel(64);
    match merged {
        Some(reader) => pump(reader, false, sender),
        None => {
            pump(child.stdout.take().expect("piped stdout"), false, sender.clone());
            pump(child.stderr.take().expect("piped stderr"), true, sender);
        }
    }
    let terminate = options.abort.on_abort(move || signal_group(pid, libc::SIGTERM));
    let deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let mut timed_out = false;

    let (mut out, mut err) = (Utf8Stream::default(), Utf8Stream::default());
    let mut stderr = String::new();
    let mut take = |(from_stderr, chunk): (bool, Vec<u8>), on_output: &mut dyn FnMut(&str)| {
        if from_stderr && !options.merge_stderr {
            stderr.push_str(&err.push(&chunk));
            if stderr.len() > STDERR_TAIL_BYTES {
                let mut cut = stderr.len() - STDERR_TAIL_BYTES;
                while !stderr.is_char_boundary(cut) {
                    cut += 1;
                }
                stderr.drain(..cut);
            }
        } else {
            let text = if from_stderr { err.push(&chunk) } else { out.push(&chunk) };
            if !text.is_empty() {
                on_output(&text);
            }
        }
    };
    let mut killed_at: Option<Instant> = None;
    let mut sigkill_sent = false;
    let mut exited: Option<Instant> = None;
    let mut pipes_open = true;
    loop {
        if exited.is_none() && leader_exited_no_reap(pid) {
            exited = Some(Instant::now());
        }
        if exited.is_none() && !timed_out && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            timed_out = true;
            signal_group(pid, libc::SIGTERM);
        }
        let stopping = timed_out || options.abort.is_aborted();
        if let Some(at) = exited {
            if !pipes_open || at.elapsed() >= PIPE_DRAIN || stopping {
                break;
            }
        } else if stopping {
            match killed_at {
                None => killed_at = Some(Instant::now() + KILL_GRACE),
                Some(grace) if !sigkill_sent && Instant::now() >= grace => {
                    sigkill_sent = true;
                    signal_group(pid, libc::SIGKILL);
                }
                Some(_) => {}
            }
        }
        if !pipes_open {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let mut wait = Duration::from_millis(if exited.is_some() { 10 } else { 50 });
        if let Some(deadline) = deadline.filter(|_| !timed_out) {
            wait = wait.min(deadline.saturating_duration_since(Instant::now()));
        }
        match receiver.recv_timeout(wait) {
            Ok(chunk) => take(chunk, &mut on_output),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                pipes_open = false;
                if exited.is_none() {
                    if leader_exited_no_reap(pid) {
                        break;
                    }
                    // Both pipes closed; only the exit is left to wait for.
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if options.tick {
                    on_output("");
                }
            }
        }
    }
    // Cancellation kills surviving members of the group while leader `pid` is still pinned (un-reaped).
    if timed_out || options.abort.is_aborted() {
        signal_group(pid, libc::SIGKILL);
    } else {
        while let Ok(chunk) = receiver.try_recv() {
            take(chunk, &mut on_output);
        }
        let tail_out = out.finish();
        if !tail_out.is_empty() {
            on_output(&tail_out);
        }
        let tail_err = err.finish();
        if !tail_err.is_empty() {
            if options.merge_stderr {
                on_output(&tail_err);
            } else {
                stderr.push_str(&tail_err);
            }
        }
    }
    drop(terminate);
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => return ProcessExit { spawn_error: Some(error.to_string()), ..Default::default() },
    };
    ProcessExit { code: status.code(), signal: status.signal(), stderr, spawn_error: None, timed_out }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CommandResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// Why a short-lived binary gave no result.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub enum CommandFailure {
    /// The binary is not installed.
    Missing,
    Other(String),
}

#[cfg(test)]
impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("the command is not installed"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

/// Run one binary to its end and collect its output, bounded by `timeout`.
/// A non-zero exit is a result; a missing binary is `Missing`.
#[cfg(test)]
pub fn run_command(binary: &str, args: &[&str], env: &Env, timeout: Duration) -> Result<CommandResult, CommandFailure> {
    if !binary.contains('/') && crate::env::which(binary, env).is_none() {
        return Err(CommandFailure::Missing);
    }
    let mut argv = vec![binary];
    argv.extend_from_slice(args);
    let mut stdout = String::new();
    let exit = run_process(
        ProcessOptions {
            argv: &argv,
            cwd: Path::new("/"),
            env,
            abort: &Abort::new(),
            timeout: Some(timeout),
            stdin: None,
            merge_stderr: false,
            tick: false,
        },
        |chunk| stdout.push_str(chunk),
    );
    if let Some(error) = exit.spawn_error {
        return Err(CommandFailure::Other(error));
    }
    if exit.timed_out && exit.code.is_none() {
        return Err(CommandFailure::Other(format!("{binary} did not answer in {} s", timeout.as_secs())));
    }
    Ok(CommandResult { stdout, stderr: exit.stderr, code: exit.code.unwrap_or(1) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        crate::env::current()
    }

    fn bash(script: &str, abort: &Abort, stdin: Option<&str>, merge: bool) -> (ProcessExit, String) {
        let mut out = String::new();
        let exit = run_process(
            ProcessOptions {
                argv: &["bash", "-c", script],
                cwd: Path::new("/"),
                env: &env(),
                abort,
                timeout: None,
                stdin,
                merge_stderr: merge,
                tick: false,
            },
            |chunk| out.push_str(chunk),
        );
        (exit, out)
    }

    #[test]
    fn collects_stdout_stderr_and_the_exit_code() {
        let (exit, out) = bash("echo out; echo err >&2; exit 3", &Abort::new(), None, false);
        assert_eq!((exit.code, exit.stderr.as_str(), out.as_str()), (Some(3), "err\n", "out\n"));
        let (exit, out) = bash("cat", &Abort::new(), Some("héllo"), false);
        assert_eq!((exit.code, out.as_str()), (Some(0), "héllo"));
        let (exit, out) = bash("echo a; echo b >&2", &Abort::new(), None, true);
        assert_eq!((exit.stderr.as_str(), out.as_str()), ("", "a\nb\n"));
    }

    #[test]
    fn merged_output_is_in_the_order_it_was_written() {
        let (exit, out) = bash("for i in $(seq 200); do echo o$i; echo e$i >&2; done", &Abort::new(), None, true);
        let written: String = (1..=200).map(|i| format!("o{i}\ne{i}\n")).collect();
        assert_eq!((exit.code, out), (Some(0), written));
    }

    #[test]
    fn a_missing_command_is_a_spawn_error() {
        let exit = run_process(
            ProcessOptions {
                argv: &["/nonexistent/ghost-test"],
                cwd: Path::new("/"),
                env: &env(),
                abort: &Abort::new(),
                timeout: None,
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |_| {},
        );
        assert!(exit.spawn_error.is_some());
        assert_eq!(run_command("ghost-no-such-binary", &[], &env(), Duration::from_secs(1)), Err(CommandFailure::Missing));
    }

    #[test]
    fn a_timeout_ends_the_group_and_is_told_apart_from_a_stop() {
        let timed = |script: &str, timeout: Duration, abort: &Abort| {
            run_process(
                ProcessOptions {
                    argv: &["bash", "-c", script],
                    cwd: Path::new("/"),
                    env: &env(),
                    abort,
                    timeout: Some(timeout),
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |_| {},
            )
        };
        let started = Instant::now();
        let late = timed("sleep 30", Duration::from_millis(100), &Abort::new());
        assert_eq!((late.code, late.signal, late.timed_out), (None, Some(libc::SIGTERM), true));
        assert!(started.elapsed() < KILL_GRACE);
        // In time, and stopped before its time, are neither of them a timeout.
        let early = timed("exit 3", Duration::from_secs(30), &Abort::new());
        assert_eq!((early.code, early.timed_out), (Some(3), false));
        let stopped = Abort::new();
        stopped.abort();
        assert!(!timed("sleep 30", Duration::from_secs(30), &stopped).timed_out);

        let failure = run_command("sleep", &["30"], &env(), Duration::from_millis(100)).unwrap_err();
        assert!(matches!(failure, CommandFailure::Other(message) if message.starts_with("sleep did not answer in ")));
        let ok = run_command("bash", &["-c", "echo hi; exit 2"], &env(), Duration::from_secs(5)).unwrap();
        assert_eq!((ok.stdout.as_str(), ok.code), ("hi\n", 2));
    }

    // ── Processes ───────────────────────────────────────────────────────

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-process-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self, name: &str) -> String {
            self.0.join(name).display().to_string()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The pid a test's own child wrote, once it is there whole. An empty or
    /// half-written file is no pid, never pid 0.
    fn read_pid(path: &str) -> Option<i32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok().filter(|pid| *pid > 0)
    }

    /// SIGKILL to a process this test's own command started; one already gone is fine.
    fn kill_captured(path: &str) {
        if let Some(pid) = read_pid(path) {
            // SAFETY: a plain syscall on a pid this test's child recorded; ESRCH is success.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }

    /// A zombie has exited and holds nothing: only a process that can still run is alive.
    fn alive(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat.rfind(')').and_then(|end| stat[end + 1..].split_whitespace().next()).is_some_and(|state| state != "Z"))
    }

    /// Poll for what has no signal to wait on: another process's files and exit.
    fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = check() {
                return found;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn closes_inherited_pipes_and_takes_no_descendant_output_after_settlement() {
        let scratch = Scratch::new();
        let (gate, pid_file, outcome) = (scratch.path("write-late"), scratch.path("descendant.pid"), scratch.path("outcome"));
        // A detached descendant keeps the command's stdout and writes to it once
        // the gate opens, until a write fails: the reader letting go of the pipe.
        let descendant = format!(
            "trap '' PIPE; while [ ! -e '{gate}' ]; do sleep 0.01; done; deadline=$((SECONDS + 5)); \
             while echo late 2>/dev/null; do if [ \"$SECONDS\" -ge \"$deadline\" ]; then echo open > '{outcome}.tmp'; mv '{outcome}.tmp' '{outcome}'; exit; fi; sleep 0.02; done; \
             echo closed > '{outcome}.tmp'; mv '{outcome}.tmp' '{outcome}'"
        );
        let script = format!("setsid bash -c \"$DESCENDANT\" < /dev/null & echo $! > '{pid_file}.tmp'; mv '{pid_file}.tmp' '{pid_file}'; echo early");
        let mut env = env();
        env.insert("DESCENDANT".into(), descendant);
        let mut output = String::new();
        let started = Instant::now();
        let exit = run_process(
            ProcessOptions {
                argv: &["bash", "-c", &script],
                cwd: &scratch.0,
                env: &env,
                abort: &Abort::new(),
                timeout: None,
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |chunk| output.push_str(chunk),
        );
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // It ends with the command, after the drain it allows and no longer.
            assert_eq!((exit.code, output.as_str()), (Some(0), "early\n"));
            assert!(started.elapsed() >= PIPE_DRAIN && started.elapsed() < PIPE_DRAIN + Duration::from_secs(10));
            std::fs::write(&gate, "ready").unwrap();
            wait_for("the pipe's outcome", || std::path::Path::new(&outcome).exists().then_some(()));
            assert_eq!(std::fs::read_to_string(&outcome).unwrap().trim(), "closed");
        }));
        kill_captured(&pid_file);
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn kills_the_stopped_leaders_surviving_process_group_with_inherited_and_ignored_pipes() {
        for redirect in ["", "< /dev/null > /dev/null 2>&1"] {
            let scratch = Scratch::new();
            let (ready, pid_file) = (scratch.path("ready"), scratch.path("descendant.pid"));
            // The descendant is deaf to SIGTERM; the leader, which is not, says ready once the descendant is.
            let descendant = format!("trap '' TERM; echo ready > '{ready}'; while :; do sleep 1; done");
            let script = format!(
                "bash -c \"$DESCENDANT\" {redirect} & echo $! > '{pid_file}.tmp'; mv '{pid_file}.tmp' '{pid_file}'; \
                 while [ ! -e '{ready}' ]; do sleep 0.01; done; echo ready; while :; do sleep 1; done"
            );
            let mut env = env();
            env.insert("DESCENDANT".into(), descendant);
            let abort = Abort::new();
            let stopper = abort.clone();
            let exit = run_process(
                ProcessOptions {
                    argv: &["bash", "-c", &script],
                    cwd: &scratch.0,
                    env: &env,
                    abort: &abort,
                    timeout: None,
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |_| stopper.abort(),
            );
            let pid = read_pid(&pid_file);
            let checked = std::panic::catch_unwind(|| {
                assert_eq!((exit.code, exit.signal), (None, Some(libc::SIGTERM)), "{redirect}");
                let pid = pid.expect("the descendant's pid");
                wait_for("the descendant to end", || (!alive(pid)).then_some(()));
            });
            kill_captured(&pid_file);
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
        }
    }

    #[test]
    fn delivers_newline_free_stdout_while_the_child_is_still_running() {
        let scratch = Scratch::new();
        let gate = scratch.path("received");
        // It finishes only once its first, unterminated, output has been handed on.
        let script = format!("printf 'start🐈'; while [ ! -e '{gate}' ]; do sleep 0.005; done; printf finish");
        let mut output = String::new();
        let exit = run_process(
            ProcessOptions {
                argv: &["bash", "-c", &script],
                cwd: &scratch.0,
                env: &env(),
                abort: &Abort::new(),
                timeout: None,
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |chunk| {
                output.push_str(chunk);
                if output.contains("start🐈") {
                    std::fs::write(&gate, "ready").unwrap();
                }
            },
        );
        assert_eq!((exit.code, output.as_str()), (Some(0), "start🐈finish"));
    }

    #[test]
    fn a_character_split_across_chunks_arrives_whole() {
        let mut stream = Utf8Stream::default();
        let cat = "🐈".as_bytes();
        assert_eq!(stream.push(&[b'a', cat[0], cat[1]]), "a");
        assert_eq!(stream.push(&cat[2..3]), "");
        assert_eq!(stream.push(&[cat[3], b'b']), "🐈b");
        // Bytes that are no character at all are replaced, not held for ever; an incomplete character after one still waits.
        assert_eq!(stream.push(&[0xff, b'c']), "\u{fffd}c");
        assert_eq!(stream.push(&[0xff, cat[0], cat[1]]), "\u{fffd}");
        assert_eq!(stream.push(&cat[2..]), "🐈");
        assert_eq!(stream.push(&cat[..2]), "");
        assert_eq!(stream.finish(), "\u{fffd}");
    }

    #[test]
    fn an_empty_command_and_the_stderr_tail() {
        let exit = run_process(
            ProcessOptions {
                argv: &[],
                cwd: Path::new("/"),
                env: &env(),
                abort: &Abort::new(),
                timeout: None,
                stdin: None,
                merge_stderr: false,
                tick: false,
            },
            |_| {},
        );
        assert_eq!(exit, ProcessExit { spawn_error: Some("empty command".into()), ..Default::default() });
        // Only the last of a long stderr is kept, for an error message.
        let (exit, out) = bash("head -c 20000 /dev/zero | tr '\\0' e >&2; echo END >&2", &Abort::new(), None, false);
        assert_eq!((exit.stderr.len(), out.as_str()), (STDERR_TAIL_BYTES, ""));
        assert!(exit.stderr.ends_with("eEND\n"));
        // A command that never reads its stdin still ends by its exit.
        let (exit, _) = bash("exit 5", &Abort::new(), Some(&"x".repeat(1 << 20)), false);
        assert_eq!(exit.code, Some(5));
        assert_eq!((signal_name(libc::SIGTERM), signal_name(64)), ("SIGTERM".to_string(), "signal 64".to_string()));
    }
}
