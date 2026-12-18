use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let environment: for_you::env::Env = env::vars().collect();
    let home = environment.get("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let code = if args.first().map(String::as_str) == Some("api-token") {
        let path = for_you::token::api_token_path(&environment, &home);
        for_you::token::api_token_command(&args[1..], &path, &mut io::stdout(), &mut io::stderr())
    } else {
        for_you::daemon::main(&args, environment, &home)
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
