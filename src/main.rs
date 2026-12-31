#![deny(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use awrap::cli::{self, Cli, Command, InternalCommand};
use awrap::state::StopCause;
use awrap::{client, mcp_server, runner};

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => {
            let env_fixture = std::env::var_os("AWRAP_FIXTURE_SCRIPT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let config = match cli::load_config(*args, env_fixture) {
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
        Command::Submit(args) => client::submit(args),
        Command::Status => client::status(),
        Command::Internal {
            command: InternalCommand::McpServer { socket, mode },
        } => {
            let Some(token) = std::env::var("AWRAP_TOKEN").ok().filter(|t| !t.is_empty()) else {
                eprintln!("awrap mcp-server: AWRAP_TOKEN is not set");
                return ExitCode::from(2);
            };
            let cwd = std::env::current_dir().unwrap_or_default();
            let server = mcp_server::McpServer::new(socket, token, mode, cwd);
            let stdin = std::io::stdin().lock();
            let stdout = std::io::stdout().lock();
            match server.serve(stdin, stdout) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("awrap mcp-server: {err}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

fn exit(cause: StopCause) -> ExitCode {
    ExitCode::from(u8::try_from(cause.exit_code()).unwrap_or(1))
}
