use std::env;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let environment: foryou::env::Env = env::vars().collect();
    let home = environment.get("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut runtime = foryou::cli::Runtime {
        env: &environment,
        home: &home,
        stdin: &mut stdin,
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin_is_tty: io::stdin().is_terminal(),
        stdout_is_tty: io::stdout().is_terminal(),
        stderr_is_tty: io::stderr().is_terminal(),
        timeout: None,
    };
    let code = foryou::cli::main(&args, &mut runtime);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
