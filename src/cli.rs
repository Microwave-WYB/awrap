//! Command-line interface.
//!
//! [`resolve`] validates parsed flags into a [`ValidatedConfig`]; after that
//! the combination of options is known to be legal.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use crate::config::{
    Budget, ConfigError, DeliveryMode, Effort, GateSpec, HarnessConfig, HarnessKind, IsolateKind,
    Isolation, ModeKind, OutputTarget, ValidatedConfig, parse_duration,
};

pub const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_secs(3600);
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(3);
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Parser)]
#[command(
    name = "awrap",
    version,
    about = "Run a coding agent as a Unix filter: prompt in, gated artifact out."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a harness until its output passes every gate.
    Run(Box<RunArgs>),
}

#[derive(Debug, Default, Args)]
pub struct RunArgs {
    /// Prompt text.
    #[arg(long, conflicts_with = "prompt_file")]
    pub prompt: Option<String>,
    /// File holding the prompt, or `-` for stdin. Without --prompt or
    /// --prompt-file, a piped stdin is read as the prompt.
    #[arg(long, value_name = "PATH")]
    pub prompt_file: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub harness: Option<HarnessKind>,
    /// Script for the fixture harness (also AWRAP_FIXTURE_SCRIPT).
    #[arg(long, value_name = "PATH")]
    pub fixture_script: Option<PathBuf>,
    /// Command line for the cmd harness. Consumes the remaining arguments.
    #[arg(long, num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
    pub harness_cmd: Option<Vec<String>>,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long, value_enum)]
    pub effort: Option<Effort>,
    /// content: the agent writes the artifact to $AWRAP_OUT; patch: the
    /// artifact is a git diff of the agent's edits.
    #[arg(long, value_enum)]
    pub mode: Option<ModeKind>,
    /// Patch mode only: edit a temporary git worktree (default) or the tree in place.
    #[arg(long, value_enum)]
    pub isolate: Option<IsolateKind>,
    /// Acceptance gate: a name and a shell command run with `sh -c`.
    /// Repeatable; gates run in order.
    #[arg(long = "gate", num_args = 2, value_names = ["NAME", "CMD"])]
    pub gates: Vec<String>,
    /// Timeout for each gate (default 60s).
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub gate_timeout: Option<Duration>,
    /// After this, steer the agent to wrap up and mark feedback with [SOFT BUDGET].
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub soft_timeout: Option<Duration>,
    /// Kill the harness after this long (default 1h).
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub hard_timeout: Option<Duration>,
    /// Maximum number of gated turns (default 3).
    #[arg(long, value_name = "N")]
    pub max_attempts: Option<NonZeroU32>,
    /// Skip the run (exit 0, no output) unless this command succeeds.
    #[arg(long, value_name = "CMD")]
    pub skip_unless: Option<String>,
    /// Output path, or `-` for stdout (default).
    #[arg(long, value_name = "PATH")]
    pub out: Option<String>,
    /// Write a JSON trace of the run here, on success and failure.
    #[arg(long, value_name = "PATH")]
    pub trace: Option<PathBuf>,
    /// Copy the raw harness event stream (JSON lines) to this file.
    #[arg(long, value_name = "PATH")]
    pub events: Option<PathBuf>,
    /// Native session directory for harnesses that support one (pi).
    #[arg(long, value_name = "PATH")]
    pub session_dir: Option<PathBuf>,
    /// Directory for temporary run state (default <repo>/.tmp).
    #[arg(long, value_name = "PATH")]
    pub work_dir: Option<PathBuf>,
    /// Grace period between SIGTERM and SIGKILL (default 3s).
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub kill_grace: Option<Duration>,
}

/// The prompt on awrap's own stdin, read only when it is needed.
#[derive(Debug)]
pub enum StdinPrompt {
    /// stdin is a terminal; nothing is read.
    Terminal,
    Read(std::io::Result<String>),
}

/// Read the whole of stdin unless it is a terminal.
pub fn read_process_stdin() -> StdinPrompt {
    use std::io::{IsTerminal, Read};
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return StdinPrompt::Terminal;
    }
    let mut text = String::new();
    StdinPrompt::Read(stdin.read_to_string(&mut text).map(|_| text))
}

/// For callers that never read a prompt from stdin.
pub fn no_stdin() -> StdinPrompt {
    StdinPrompt::Terminal
}

fn stdin_prompt(stdin: &dyn Fn() -> StdinPrompt, missing: &str) -> Result<String, ConfigError> {
    match stdin() {
        StdinPrompt::Read(result) => result.map_err(|source| ConfigError::Read {
            path: PathBuf::from("-"),
            source,
        }),
        StdinPrompt::Terminal => Err(ConfigError::Invalid(missing.into())),
    }
}

fn read_prompt(args: &RunArgs, stdin: &dyn Fn() -> StdinPrompt) -> Result<String, ConfigError> {
    let prompt = match (&args.prompt, &args.prompt_file) {
        (Some(text), _) => text.clone(),
        (None, Some(path)) if path == Path::new("-") => {
            stdin_prompt(stdin, "--prompt-file - needs the prompt piped to stdin")?
        }
        (None, Some(path)) => {
            std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
                path: path.clone(),
                source,
            })?
        }
        (None, None) => stdin_prompt(
            stdin,
            "no prompt given (use --prompt, --prompt-file, or pipe it to stdin)",
        )?,
    };
    if prompt.trim().is_empty() {
        return Err(ConfigError::Invalid("prompt is empty".into()));
    }
    Ok(prompt)
}

fn build_gates(raw: &[String], timeout: Duration) -> Result<Vec<GateSpec>, ConfigError> {
    if timeout.is_zero() {
        return Err(ConfigError::Invalid("gate timeout must be positive".into()));
    }
    let mut gates: Vec<GateSpec> = Vec::with_capacity(raw.len() / 2);
    for pair in raw.chunks_exact(2) {
        let (name, command) = (&pair[0], &pair[1]);
        if name.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "gate {} has an empty name",
                gates.len() + 1
            )));
        }
        if command.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "gate `{name}` has an empty command"
            )));
        }
        if gates.iter().any(|g| &g.name == name) {
            return Err(ConfigError::Invalid(format!(
                "duplicate gate name `{name}`"
            )));
        }
        gates.push(GateSpec {
            name: name.clone(),
            command: command.clone(),
            timeout,
        });
    }
    Ok(gates)
}

fn resolve_harness(
    args: &RunArgs,
    env_fixture_script: Option<PathBuf>,
) -> Result<HarnessConfig, ConfigError> {
    let kind = match args.harness {
        Some(kind) => kind,
        None if args.harness_cmd.is_some() => HarnessKind::Cmd,
        None if args.fixture_script.is_some() => HarnessKind::Fixture,
        None => {
            return Err(ConfigError::Invalid(
                "no harness given (use --harness fixture|pi|agy|cmd)".into(),
            ));
        }
    };
    if args.harness_cmd.is_some() && kind != HarnessKind::Cmd {
        return Err(ConfigError::Invalid(
            "--harness-cmd requires --harness cmd".into(),
        ));
    }
    if args.fixture_script.is_some() && kind != HarnessKind::Fixture {
        return Err(ConfigError::Invalid(
            "--fixture-script requires --harness fixture".into(),
        ));
    }
    Ok(match kind {
        HarnessKind::Fixture => {
            let script = args
                .fixture_script
                .clone()
                .or(env_fixture_script)
                .ok_or_else(|| {
                    ConfigError::Invalid(
                        "fixture harness needs --fixture-script or AWRAP_FIXTURE_SCRIPT".into(),
                    )
                })?;
            HarnessConfig::Fixture { script }
        }
        HarnessKind::Pi => HarnessConfig::Pi,
        HarnessKind::Agy => HarnessConfig::Agy,
        HarnessKind::Cmd => {
            let mut argv = args.harness_cmd.clone().unwrap_or_default().into_iter();
            let program = argv
                .next()
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| ConfigError::Invalid("cmd harness needs --harness-cmd".into()))?;
            HarnessConfig::Cmd {
                program,
                args: argv.collect(),
            }
        }
    })
}

/// Validate parsed flags.
///
/// `env_fixture_script` is the value of `AWRAP_FIXTURE_SCRIPT` and `stdin`
/// supplies the prompt for `--prompt-file -` or when no prompt flag is
/// given; both are passed in so resolution stays independent of the
/// process environment.
pub fn resolve(
    args: RunArgs,
    env_fixture_script: Option<PathBuf>,
    stdin: &dyn Fn() -> StdinPrompt,
) -> Result<ValidatedConfig, ConfigError> {
    let harness = resolve_harness(&args, env_fixture_script)?;
    let mode = match args.mode.unwrap_or(ModeKind::Content) {
        ModeKind::Content => {
            if args.isolate.is_some() {
                return Err(ConfigError::Invalid(
                    "--isolate only applies to --mode patch".into(),
                ));
            }
            DeliveryMode::Content
        }
        ModeKind::Patch => DeliveryMode::Patch {
            isolation: match args.isolate.unwrap_or(IsolateKind::Worktree) {
                IsolateKind::Worktree => Isolation::Worktree,
                IsolateKind::None => Isolation::InPlace,
            },
        },
    };
    let gates = build_gates(
        &args.gates,
        args.gate_timeout.unwrap_or(DEFAULT_GATE_TIMEOUT),
    )?;
    let max_attempts = args
        .max_attempts
        .or(NonZeroU32::new(DEFAULT_MAX_ATTEMPTS))
        .ok_or_else(|| ConfigError::Invalid("max attempts must be positive".into()))?;
    let budget = Budget::new(
        args.soft_timeout,
        args.hard_timeout.unwrap_or(DEFAULT_HARD_TIMEOUT),
        max_attempts,
    )?;
    let output = match args.out.as_deref() {
        None | Some("-") => OutputTarget::Stdout,
        Some(path) if path.trim().is_empty() => {
            return Err(ConfigError::Invalid("--out path is empty".into()));
        }
        Some(path) => OutputTarget::File(PathBuf::from(path)),
    };
    if args
        .skip_unless
        .as_deref()
        .is_some_and(|c| c.trim().is_empty())
    {
        return Err(ConfigError::Invalid(
            "--skip-unless command is empty".into(),
        ));
    }
    // Read the prompt last: it may consume stdin.
    let prompt = read_prompt(&args, stdin)?;
    Ok(ValidatedConfig {
        harness,
        model: args.model,
        effort: args.effort,
        mode,
        gates,
        budget,
        skip_unless: args.skip_unless,
        output,
        trace: args.trace,
        events: args.events,
        session_dir: args.session_dir,
        work_dir: args.work_dir,
        prompt,
        kill_grace: args.kill_grace.unwrap_or(DEFAULT_KILL_GRACE),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn run_args(argv: &[&str]) -> RunArgs {
        let mut full = vec!["awrap", "run"];
        full.extend_from_slice(argv);
        let Command::Run(args) = Cli::try_parse_from(full).unwrap().command;
        *args
    }

    fn res(argv: &[&str]) -> Result<ValidatedConfig, ConfigError> {
        resolve(run_args(argv), None, &no_stdin)
    }

    fn piped(text: &'static str) -> impl Fn() -> StdinPrompt {
        move || StdinPrompt::Read(Ok(text.to_string()))
    }

    #[test]
    fn full_flag_set_resolves() {
        let config = res(&[
            "--harness",
            "pi",
            "--prompt",
            "Do the thing.",
            "--model",
            "provider/model-a",
            "--effort",
            "high",
            "--mode",
            "patch",
            "--isolate",
            "none",
            "--gate",
            "schema",
            "jq -e . \"$AWRAP_CANDIDATE\"",
            "--gate-timeout",
            "20s",
            "--soft-timeout",
            "3m",
            "--hard-timeout",
            "300",
            "--max-attempts",
            "4",
            "--skip-unless",
            "test -f input.json",
            "--out",
            "out.json",
            "--trace",
            "trace.json",
            "--events",
            "events.jsonl",
            "--session-dir",
            "sessions",
            "--kill-grace",
            "500ms",
        ])
        .unwrap();
        assert_eq!(config.harness, HarnessConfig::Pi);
        assert_eq!(config.model.as_deref(), Some("provider/model-a"));
        assert_eq!(config.effort, Some(Effort::High));
        assert_eq!(
            config.mode,
            DeliveryMode::Patch {
                isolation: Isolation::InPlace
            }
        );
        assert_eq!(config.gates.len(), 1);
        assert_eq!(config.gates[0].timeout, Duration::from_secs(20));
        assert_eq!(config.budget.soft_timeout(), Some(Duration::from_secs(180)));
        assert_eq!(config.budget.hard_timeout(), Duration::from_secs(300));
        assert_eq!(config.budget.max_attempts().get(), 4);
        assert_eq!(config.skip_unless.as_deref(), Some("test -f input.json"));
        assert_eq!(config.output, OutputTarget::File("out.json".into()));
        assert_eq!(config.trace, Some(PathBuf::from("trace.json")));
        assert_eq!(config.events, Some(PathBuf::from("events.jsonl")));
        assert_eq!(config.session_dir, Some(PathBuf::from("sessions")));
        assert_eq!(config.kill_grace, Duration::from_millis(500));
        assert_eq!(config.prompt, "Do the thing.");
    }

    #[test]
    fn defaults() {
        let config = res(&["--harness", "agy", "--prompt", "x"]).unwrap();
        assert_eq!(config.mode, DeliveryMode::Content);
        assert_eq!(config.output, OutputTarget::Stdout);
        assert_eq!(config.budget.hard_timeout(), DEFAULT_HARD_TIMEOUT);
        assert_eq!(config.budget.soft_timeout(), None);
        assert_eq!(config.budget.max_attempts().get(), DEFAULT_MAX_ATTEMPTS);
        assert_eq!(config.kill_grace, DEFAULT_KILL_GRACE);
        assert!(config.gates.is_empty());
        let config = res(&["--harness", "pi", "--prompt", "x", "--mode", "patch"]).unwrap();
        assert_eq!(
            config.mode,
            DeliveryMode::Patch {
                isolation: Isolation::Worktree
            }
        );
        let config = res(&["--harness", "pi", "--prompt", "x", "--out", "-"]).unwrap();
        assert_eq!(config.output, OutputTarget::Stdout);
    }

    #[test]
    fn prompt_from_stdin() {
        let args = || run_args(&["--harness", "pi"]);
        // No prompt flag: a piped stdin is the prompt.
        let config = resolve(args(), None, &piped("from pipe\n")).unwrap();
        assert_eq!(config.prompt, "from pipe\n");
        // A blank pipe is a validation error, and so is a terminal.
        assert!(resolve(args(), None, &piped(" \n")).is_err());
        assert!(resolve(args(), None, &no_stdin).is_err());
        // `--prompt-file -` reads stdin explicitly.
        let explicit = || run_args(&["--harness", "pi", "--prompt-file", "-"]);
        let config = resolve(explicit(), None, &piped("explicit")).unwrap();
        assert_eq!(config.prompt, "explicit");
        assert!(resolve(explicit(), None, &no_stdin).is_err());
        // --prompt never touches stdin.
        let config = resolve(
            run_args(&["--harness", "pi", "--prompt", "flag"]),
            None,
            &|| panic!("stdin read"),
        )
        .unwrap();
        assert_eq!(config.prompt, "flag");
        assert!(
            Cli::try_parse_from(["awrap", "run", "--prompt", "a", "--prompt-file", "b"]).is_err()
        );
    }

    #[test]
    fn validation_errors() {
        let base = ["--harness", "pi", "--prompt", "x"];
        let with = |extra: &[&str]| {
            let mut argv = base.to_vec();
            argv.extend_from_slice(extra);
            res(&argv)
        };
        assert!(with(&[]).is_ok());
        // --isolate needs patch mode.
        assert!(with(&["--isolate", "worktree"]).is_err());
        // Soft timeout above hard timeout.
        assert!(with(&["--soft-timeout", "20s", "--hard-timeout", "10s"]).is_err());
        // Duplicate, empty-command and empty-name gates.
        assert!(with(&["--gate", "a", "true", "--gate", "a", "false"]).is_err());
        assert!(with(&["--gate", "a", " "]).is_err());
        assert!(with(&["--gate", "", "true"]).is_err());
        assert!(with(&["--gate-timeout", "0s"]).is_err());
        assert!(Cli::try_parse_from(["awrap", "run", "--gate", "only-one"]).is_err());
        // Empty --out and --skip-unless.
        assert!(with(&["--out", " "]).is_err());
        assert!(with(&["--skip-unless", ""]).is_err());
        // No harness, blank prompt.
        assert!(res(&["--prompt", "x"]).is_err());
        assert!(res(&["--harness", "pi", "--prompt", "  "]).is_err());
        assert!(Cli::try_parse_from(["awrap", "run", "--max-attempts", "0"]).is_err());
        assert!(Cli::try_parse_from(["awrap", "run", "--spec", "s.yaml"]).is_err());
    }

    #[test]
    fn fixture_script_from_flag_or_env() {
        assert!(res(&["--harness", "fixture", "--prompt", "x"]).is_err());
        let config = resolve(
            run_args(&["--harness", "fixture", "--prompt", "x"]),
            Some("env.sh".into()),
            &no_stdin,
        )
        .unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Fixture {
                script: "env.sh".into()
            }
        );
        let config = res(&["--fixture-script", "f.sh", "--prompt", "x"]).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Fixture {
                script: "f.sh".into()
            }
        );
        assert!(
            res(&[
                "--harness",
                "pi",
                "--fixture-script",
                "f.sh",
                "--prompt",
                "x"
            ])
            .is_err()
        );
    }

    #[test]
    fn gate_commands_are_kept_whole() {
        let config = res(&[
            "--harness",
            "pi",
            "--prompt",
            "x",
            "--gate",
            "test",
            "CI=true true",
            "--gate",
            "unit",
            "RUST_LOG=debug cargo test",
        ])
        .unwrap();
        assert_eq!(config.gates[0].name, "test");
        assert_eq!(config.gates[0].command, "CI=true true");
        assert_eq!(config.gates[1].name, "unit");
        assert_eq!(config.gates[1].command, "RUST_LOG=debug cargo test");
        assert_eq!(config.gates[1].timeout, DEFAULT_GATE_TIMEOUT);
    }

    #[test]
    fn harness_cmd_consumes_rest_and_infers_kind() {
        let config = res(&["--prompt", "x", "--harness-cmd", "agent", "--flag", "-v"]).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Cmd {
                program: "agent".into(),
                args: vec!["--flag".into(), "-v".into()]
            }
        );
        assert!(res(&["--harness", "pi", "--prompt", "x", "--harness-cmd", "a"]).is_err());
        assert!(res(&["--harness", "cmd", "--prompt", "x"]).is_err());
    }

    #[test]
    fn only_run_exists() {
        for removed in ["submit", "status", "internal"] {
            assert!(
                Cli::try_parse_from(["awrap", removed]).is_err(),
                "{removed}"
            );
        }
    }
}
