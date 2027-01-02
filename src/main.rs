#![deny(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use awrap::cli::{self, Cli, Command};
use awrap::runner;
use awrap::state::StopCause;

fn main() -> ExitCode {
    let Command::Run(args) = Cli::parse().command;
    let env_fixture = std::env::var_os("AWRAP_FIXTURE_SCRIPT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let config = match cli::resolve(*args, env_fixture, &cli::read_process_stdin) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("awrap: {err}");
            return exit(StopCause::ValidationError);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("awrap: cannot start the async runtime: {err}");
            return exit(StopCause::ExecError);
        }
    };
    exit(runtime.block_on(runner::run(config)))
}

fn exit(cause: StopCause) -> ExitCode {
    ExitCode::from(u8::try_from(cause.exit_code()).unwrap_or(1))
}
