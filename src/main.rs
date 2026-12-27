use clap::Parser;
use recpart::cli::{run, to_json, Cli};
use recpart::error::{ErrorCode, RecpartError};
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(usage) => return usage_error(usage),
    };
    let json = cli.json;

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => report(&err, json),
    }
}

fn report(err: &RecpartError, json: bool) -> ExitCode {
    if json {
        eprintln!("{}", to_json(&err.payload()));
    } else {
        eprintln!("recpart: {} [{}]\n  Expected: {}\n  Found: {}\n  Next: {}", err.code, err.component, err.expectation, err.observed, err.remediation);
    }
    ExitCode::from(err.code.exit_status())
}

/// What clap returns instead of a command: help or the version (status 0), or
/// a wrong command line, which has recpart's own code and, with `--json`, its
/// error payload.
fn usage_error(usage: clap::Error) -> ExitCode {
    // Nothing was parsed, so `--json` is looked for in the arguments.
    if usage.use_stderr() && std::env::args_os().any(|arg| arg == "--json") {
        let err = RecpartError::new(
            ErrorCode::InvalidArguments,
            "cli",
            "a command line recpart understands",
            usage.to_string().trim_end(),
            "See 'recpart <command> --help'.",
        );
        return report(&err, true);
    }
    // A closed pipe leaves nobody to tell.
    let _ = usage.print();
    if usage.use_stderr() {
        ExitCode::from(ErrorCode::InvalidArguments.exit_status())
    } else {
        ExitCode::SUCCESS
    }
}
