//! Command-line interface and `--spec` file loading.
//!
//! [`resolve`] merges CLI flags over a [`Spec`] and validates the result into a
//! [`ValidatedConfig`]. CLI flags always win over spec fields.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand};
use serde::Deserialize;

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
    /// Run a harness until a submission passes every gate.
    Run(Box<RunArgs>),
    /// Submit a candidate to the enclosing `awrap run` (used by the agent).
    Submit(SubmitArgs),
    /// Print the remaining budget of the enclosing `awrap run`.
    Status,
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        command: InternalCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum InternalCommand {
    /// Serve the `submit` and `budget_status` MCP tools over stdio. The token
    /// is read from `AWRAP_TOKEN`.
    McpServer {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long, value_enum)]
        mode: ModeKind,
    },
}

#[derive(Debug, Default, Args)]
pub struct RunArgs {
    /// Spec file (.yaml, .yml, .toml, or .md with YAML frontmatter).
    #[arg(long, value_name = "FILE")]
    pub spec: Option<PathBuf>,
    /// Prompt text.
    #[arg(long, conflicts_with = "prompt_file")]
    pub prompt: Option<String>,
    /// File holding the prompt.
    #[arg(long, value_name = "PATH")]
    pub prompt_file: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub harness: Option<HarnessKind>,
    /// Replay script for the fixture harness (also AWRAP_FIXTURE_SCRIPT).
    #[arg(long, value_name = "PATH")]
    pub fixture_script: Option<PathBuf>,
    /// Command line for the cmd harness. Consumes the remaining arguments.
    #[arg(long, num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
    pub harness_cmd: Option<Vec<String>>,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long, value_enum)]
    pub effort: Option<Effort>,
    /// content: the agent submits the artifact; patch: the artifact is a git diff.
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
    /// After this, responses carry a [SOFT BUDGET] wrap-up notice.
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub soft_timeout: Option<Duration>,
    /// Kill the harness after this long (default 1h).
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub hard_timeout: Option<Duration>,
    /// Maximum number of gated submissions (default 3).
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
    /// Directory for temporary run state (default <repo>/.tmp).
    #[arg(long, value_name = "PATH")]
    pub work_dir: Option<PathBuf>,
    /// Grace period between SIGTERM and SIGKILL (default 3s).
    #[arg(long, value_parser = parse_duration, value_name = "DUR")]
    pub kill_grace: Option<Duration>,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("source").args(["content", "file", "stdin"]).multiple(false)))]
pub struct SubmitArgs {
    /// Artifact text.
    #[arg(long)]
    pub content: Option<String>,
    /// File holding the artifact.
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,
    /// Read the artifact from stdin.
    #[arg(long)]
    pub stdin: bool,
    /// Patch mode: short description of the change.
    #[arg(long)]
    pub summary: Option<String>,
}

/// A duration in a spec file: a string such as `"30s"` or a number of seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecDuration(pub Duration);

impl<'de> Deserialize<'de> for SpecDuration {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Seconds(u64),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Seconds(secs) => Ok(SpecDuration(Duration::from_secs(secs))),
            Raw::Text(text) => parse_duration(&text)
                .map(SpecDuration)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Contents of a `--spec` file. Unknown keys (such as `image`, `volumes` or
/// `network`) are rejected: awrap does not manage infrastructure.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub harness: Option<HarnessKind>,
    pub harness_cmd: Option<Vec<String>>,
    pub fixture_script: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: Option<ModeKind>,
    pub isolate: Option<IsolateKind>,
    pub skip_unless: Option<String>,
    pub gate_timeout: Option<SpecDuration>,
    pub kill_grace: Option<SpecDuration>,
    pub budget: Option<SpecBudget>,
    #[serde(default)]
    pub gates: Vec<SpecGate>,
    pub output: Option<SpecOutput>,
    pub work_dir: Option<PathBuf>,
    pub prompt: Option<String>,
    pub prompt_file: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecBudget {
    pub soft_timeout: Option<SpecDuration>,
    pub hard_timeout: Option<SpecDuration>,
    pub max_attempts: Option<NonZeroU32>,
}

/// A gate in a spec: a plain shell command, or `{ name, cmd, timeout }`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum SpecGate {
    Command(String),
    Detailed(SpecGateEntry),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecGateEntry {
    pub name: Option<String>,
    pub cmd: String,
    pub timeout: Option<SpecDuration>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecOutput {
    pub path: Option<String>,
    pub trace: Option<PathBuf>,
}

/// Read and parse a spec file, choosing the format by extension.
pub fn load_spec(path: &Path) -> Result<Spec, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let spec_error = |message: String| ConfigError::Spec {
        path: path.to_path_buf(),
        message,
    };
    match extension.as_deref() {
        Some("yaml" | "yml") => parse_yaml(&text).map_err(spec_error),
        Some("toml") => toml::from_str(&text).map_err(|e| spec_error(e.to_string())),
        Some("md" | "markdown") => parse_markdown(&text).map_err(spec_error),
        _ => Err(spec_error(
            "unsupported extension (use .yaml, .yml, .toml or .md)".into(),
        )),
    }
}

pub fn parse_yaml(text: &str) -> Result<Spec, String> {
    if text.trim().is_empty() {
        return Ok(Spec::default());
    }
    serde_yaml_ng::from_str(text).map_err(|e| e.to_string())
}

/// Parse Markdown with YAML frontmatter; the body becomes the prompt.
pub fn parse_markdown(text: &str) -> Result<Spec, String> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or("markdown spec must start with a `---` frontmatter line")?;
    let mut frontmatter_len = None;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            frontmatter_len = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (end, body_start) = frontmatter_len.ok_or("unterminated frontmatter (missing `---`)")?;
    let mut spec = parse_yaml(&rest[..end])?;
    let body = rest[body_start..].trim_start_matches(['\n', '\r']);
    if !body.trim().is_empty() {
        if spec.prompt.is_some() || spec.prompt_file.is_some() {
            return Err("prompt given both in frontmatter and in the body".into());
        }
        spec.prompt = Some(body.to_string());
    }
    Ok(spec)
}

fn build_gates(
    raw: Vec<(Option<String>, String, Option<Duration>)>,
    default_timeout: Duration,
) -> Result<Vec<GateSpec>, ConfigError> {
    let mut gates: Vec<GateSpec> = Vec::with_capacity(raw.len());
    for (index, (name, command, timeout)) in raw.into_iter().enumerate() {
        let name = name.unwrap_or_else(|| format!("gate-{}", index + 1));
        if name.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "gate {} has an empty name",
                index + 1
            )));
        }
        if command.trim().is_empty() {
            return Err(ConfigError::Invalid(format!(
                "gate `{name}` has an empty command"
            )));
        }
        if gates.iter().any(|g| g.name == name) {
            return Err(ConfigError::Invalid(format!(
                "duplicate gate name `{name}`"
            )));
        }
        let timeout = timeout.unwrap_or(default_timeout);
        if timeout.is_zero() {
            return Err(ConfigError::Invalid(format!(
                "gate `{name}` timeout must be positive"
            )));
        }
        gates.push(GateSpec {
            name,
            command,
            timeout,
        });
    }
    Ok(gates)
}

fn read_prompt_file(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Merge CLI flags over a spec and validate the result.
///
/// When the CLI picks a harness or mode, spec fields that only apply to a
/// different harness or mode are ignored. `env_fixture_script` is the value
/// of `AWRAP_FIXTURE_SCRIPT`, passed in so resolution stays independent of
/// the process environment.
pub fn resolve(
    args: RunArgs,
    spec: Spec,
    env_fixture_script: Option<PathBuf>,
) -> Result<ValidatedConfig, ConfigError> {
    let kind = match args.harness.or(spec.harness) {
        Some(kind) => kind,
        None if args.harness_cmd.is_some() || spec.harness_cmd.is_some() => HarnessKind::Cmd,
        None if args.fixture_script.is_some() || spec.fixture_script.is_some() => {
            HarnessKind::Fixture
        }
        None => {
            return Err(ConfigError::Invalid(
                "no harness given (use --harness fixture|pi|agy|cmd)".into(),
            ));
        }
    };
    let cli_overrides_harness = args.harness.is_some();
    let spec_cmd = spec
        .harness_cmd
        .filter(|_| !cli_overrides_harness || kind == HarnessKind::Cmd);
    let spec_fixture = spec
        .fixture_script
        .filter(|_| !cli_overrides_harness || kind == HarnessKind::Fixture);
    let harness_cmd = args.harness_cmd.or(spec_cmd);
    let fixture_script = args.fixture_script.or(spec_fixture);
    if harness_cmd.is_some() && kind != HarnessKind::Cmd {
        return Err(ConfigError::Invalid(
            "harness_cmd requires harness cmd".into(),
        ));
    }
    if fixture_script.is_some() && kind != HarnessKind::Fixture {
        return Err(ConfigError::Invalid(
            "fixture_script requires harness fixture".into(),
        ));
    }
    let harness = match kind {
        HarnessKind::Fixture => {
            let script = fixture_script.or(env_fixture_script).ok_or_else(|| {
                ConfigError::Invalid(
                    "fixture harness needs --fixture-script or AWRAP_FIXTURE_SCRIPT".into(),
                )
            })?;
            HarnessConfig::Fixture { script }
        }
        HarnessKind::Pi => HarnessConfig::Pi,
        HarnessKind::Agy => HarnessConfig::Agy,
        HarnessKind::Cmd => {
            let mut argv = harness_cmd.unwrap_or_default().into_iter();
            let program = argv
                .next()
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| ConfigError::Invalid("cmd harness needs --harness-cmd".into()))?;
            HarnessConfig::Cmd {
                program,
                args: argv.collect(),
            }
        }
    };

    let mode_kind = args.mode.or(spec.mode).unwrap_or(ModeKind::Content);
    let spec_isolate = spec
        .isolate
        .filter(|_| args.mode.is_none() || mode_kind == ModeKind::Patch);
    let isolate = args.isolate.or(spec_isolate);
    let mode = match mode_kind {
        ModeKind::Content => {
            if isolate.is_some() {
                return Err(ConfigError::Invalid(
                    "--isolate only applies to --mode patch".into(),
                ));
            }
            DeliveryMode::Content
        }
        ModeKind::Patch => DeliveryMode::Patch {
            isolation: match isolate.unwrap_or(IsolateKind::Worktree) {
                IsolateKind::Worktree => Isolation::Worktree,
                IsolateKind::None => Isolation::InPlace,
            },
        },
    };

    let prompt = match (args.prompt, args.prompt_file) {
        (Some(text), _) => text,
        (None, Some(path)) => read_prompt_file(&path)?,
        (None, None) => match (spec.prompt, spec.prompt_file) {
            (Some(_), Some(_)) => {
                return Err(ConfigError::Invalid(
                    "spec sets both prompt and prompt_file".into(),
                ));
            }
            (Some(text), None) => text,
            (None, Some(path)) => read_prompt_file(&path)?,
            (None, None) => {
                return Err(ConfigError::Invalid(
                    "no prompt given (use --prompt, --prompt-file or a spec)".into(),
                ));
            }
        },
    };
    if prompt.trim().is_empty() {
        return Err(ConfigError::Invalid("prompt is empty".into()));
    }

    let gate_timeout = args
        .gate_timeout
        .or(spec.gate_timeout.map(|d| d.0))
        .unwrap_or(DEFAULT_GATE_TIMEOUT);
    let raw_gates = if args.gates.is_empty() {
        spec.gates
            .into_iter()
            .map(|gate| match gate {
                SpecGate::Command(command) => (None, command, None),
                SpecGate::Detailed(entry) => (entry.name, entry.cmd, entry.timeout.map(|d| d.0)),
            })
            .collect()
    } else {
        args.gates
            .chunks_exact(2)
            .map(|pair| (Some(pair[0].clone()), pair[1].clone(), None))
            .collect()
    };
    let gates = build_gates(raw_gates, gate_timeout)?;

    let spec_budget = spec.budget.unwrap_or_default();
    let max_attempts = args
        .max_attempts
        .or(spec_budget.max_attempts)
        .or(NonZeroU32::new(DEFAULT_MAX_ATTEMPTS))
        .ok_or_else(|| ConfigError::Invalid("max attempts must be positive".into()))?;
    let budget = Budget::new(
        args.soft_timeout.or(spec_budget.soft_timeout.map(|d| d.0)),
        args.hard_timeout
            .or(spec_budget.hard_timeout.map(|d| d.0))
            .unwrap_or(DEFAULT_HARD_TIMEOUT),
        max_attempts,
    )?;

    let spec_output = spec.output.unwrap_or_default();
    let output = match args.out.or(spec_output.path) {
        None => OutputTarget::Stdout,
        Some(path) if path == "-" => OutputTarget::Stdout,
        Some(path) if path.trim().is_empty() => {
            return Err(ConfigError::Invalid("--out path is empty".into()));
        }
        Some(path) => OutputTarget::File(PathBuf::from(path)),
    };

    let skip_unless = args.skip_unless.or(spec.skip_unless);
    if skip_unless.as_deref().is_some_and(|c| c.trim().is_empty()) {
        return Err(ConfigError::Invalid(
            "--skip-unless command is empty".into(),
        ));
    }

    Ok(ValidatedConfig {
        harness,
        model: args.model.or(spec.model),
        effort: args.effort.or(spec.effort),
        mode,
        gates,
        budget,
        skip_unless,
        output,
        trace: args.trace.or(spec_output.trace),
        work_dir: args.work_dir.or(spec.work_dir),
        prompt,
        kill_grace: args
            .kill_grace
            .or(spec.kill_grace.map(|d| d.0))
            .unwrap_or(DEFAULT_KILL_GRACE),
    })
}

/// Load the spec named by `args.spec` (if any) and resolve the configuration.
pub fn load_config(
    args: RunArgs,
    env_fixture_script: Option<PathBuf>,
) -> Result<ValidatedConfig, ConfigError> {
    let spec = match &args.spec {
        Some(path) => load_spec(path)?,
        None => Spec::default(),
    };
    resolve(args, spec, env_fixture_script)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn run_args(argv: &[&str]) -> RunArgs {
        let mut full = vec!["awrap", "run"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().command {
            Command::Run(args) => *args,
            other => panic!("unexpected command {other:?}"),
        }
    }

    const YAML_SPEC: &str = r#"
harness: pi
model: provider/model-a
effort: high
mode: patch
isolate: none
skip_unless: "test -f input.json"
gate_timeout: 20s
budget:
  soft_timeout: 180s
  hard_timeout: 300
  max_attempts: 4
gates:
  - name: schema
    cmd: "jq -e . \"$AWRAP_CANDIDATE\""
    timeout: 10s
  - "CI=true make lint"
output:
  path: out.json
  trace: trace.json
prompt: |
  Do the thing.
"#;

    #[test]
    fn yaml_spec_resolves() {
        let spec = parse_yaml(YAML_SPEC).unwrap();
        let config = resolve(RunArgs::default(), spec, None).unwrap();
        assert_eq!(config.harness, HarnessConfig::Pi);
        assert_eq!(config.model.as_deref(), Some("provider/model-a"));
        assert_eq!(config.effort, Some(Effort::High));
        assert_eq!(
            config.mode,
            DeliveryMode::Patch {
                isolation: Isolation::InPlace
            }
        );
        assert_eq!(config.budget.soft_timeout(), Some(Duration::from_secs(180)));
        assert_eq!(config.budget.hard_timeout(), Duration::from_secs(300));
        assert_eq!(config.budget.max_attempts().get(), 4);
        assert_eq!(config.gates.len(), 2);
        assert_eq!(config.gates[0].name, "schema");
        assert_eq!(config.gates[0].timeout, Duration::from_secs(10));
        assert_eq!(config.gates[1].name, "gate-2");
        assert_eq!(config.gates[1].command, "CI=true make lint");
        assert_eq!(config.gates[1].timeout, Duration::from_secs(20));
        assert_eq!(config.output, OutputTarget::File("out.json".into()));
        assert_eq!(config.trace, Some(PathBuf::from("trace.json")));
        assert_eq!(config.prompt, "Do the thing.\n");
    }

    #[test]
    fn toml_spec_resolves() {
        let text = r#"
harness = "agy"
prompt = "Write a haiku."
gates = ["test -s \"$AWRAP_CANDIDATE\""]

[budget]
hard_timeout = "10m"
max_attempts = 2
"#;
        let spec: Spec = toml::from_str(text).unwrap();
        let config = resolve(RunArgs::default(), spec, None).unwrap();
        assert_eq!(config.harness, HarnessConfig::Agy);
        assert_eq!(config.mode, DeliveryMode::Content);
        assert_eq!(config.budget.hard_timeout(), Duration::from_secs(600));
        assert_eq!(config.gates[0].name, "gate-1");
        assert_eq!(config.output, OutputTarget::Stdout);
    }

    #[test]
    fn markdown_frontmatter_body_is_prompt() {
        let text = "---\nharness: cmd\nharness_cmd: [\"my-agent\", \"--fast\"]\n---\n\n# Task\n\nSummarize the input.\n";
        let spec = parse_markdown(text).unwrap();
        let config = resolve(RunArgs::default(), spec, None).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Cmd {
                program: "my-agent".into(),
                args: vec!["--fast".into()]
            }
        );
        assert_eq!(config.prompt, "# Task\n\nSummarize the input.\n");
    }

    #[test]
    fn markdown_rejects_double_prompt_and_missing_frontmatter() {
        assert!(parse_markdown("---\nprompt: a\n---\nbody\n").is_err());
        assert!(parse_markdown("no frontmatter").is_err());
        assert!(parse_markdown("---\nharness: pi\n").is_err());
    }

    #[test]
    fn spec_rejects_infrastructure_fields() {
        for field in ["image: ubuntu", "volumes: [a]", "network: host"] {
            let text = format!("harness: pi\nprompt: x\n{field}\n");
            let err = parse_yaml(&text).unwrap_err();
            assert!(err.contains("unknown field"), "{field}: {err}");
        }
        let err = toml::from_str::<Spec>("image = \"debian\"").unwrap_err();
        assert!(err.to_string().contains("unknown field"));
        assert!(parse_yaml("budget:\n  cpus: 4\n").is_err());
    }

    #[test]
    fn cli_overrides_spec() {
        let spec = parse_yaml(YAML_SPEC).unwrap();
        let args = run_args(&[
            "--harness",
            "fixture",
            "--fixture-script",
            "replay.sh",
            "--model",
            "other/model",
            "--mode",
            "content",
            "--gate",
            "check",
            "true",
            "--max-attempts",
            "7",
            "--soft-timeout",
            "1s",
            "--out",
            "-",
            "--prompt",
            "override",
        ]);
        // The spec's `isolate: none` belongs to patch mode and is ignored.
        let config = resolve(args, spec, None).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Fixture {
                script: "replay.sh".into()
            }
        );
        assert_eq!(config.model.as_deref(), Some("other/model"));
        assert_eq!(config.effort, Some(Effort::High));
        assert_eq!(config.mode, DeliveryMode::Content);
        assert_eq!(config.gates.len(), 1);
        assert_eq!(config.gates[0].name, "check");
        assert_eq!(config.gates[0].command, "true");
        assert_eq!(config.budget.max_attempts().get(), 7);
        assert_eq!(config.budget.soft_timeout(), Some(Duration::from_secs(1)));
        assert_eq!(config.budget.hard_timeout(), Duration::from_secs(300));
        assert_eq!(config.output, OutputTarget::Stdout);
        assert_eq!(config.prompt, "override");
    }

    #[test]
    fn cli_harness_ignores_spec_fields_of_other_harnesses() {
        let spec = parse_yaml("harness: cmd\nharness_cmd: [agent]\nprompt: x\n").unwrap();
        let config = resolve(run_args(&["--harness", "pi"]), spec, None).unwrap();
        assert_eq!(config.harness, HarnessConfig::Pi);

        let spec = parse_yaml("fixture_script: f.sh\nprompt: x\n").unwrap();
        let config = resolve(run_args(&["--harness", "agy"]), spec, None).unwrap();
        assert_eq!(config.harness, HarnessConfig::Agy);

        // A spec that contradicts itself is still an error.
        let spec = parse_yaml("harness: pi\nharness_cmd: [agent]\nprompt: x\n").unwrap();
        assert!(resolve(RunArgs::default(), spec, None).is_err());
    }

    #[test]
    fn validation_errors() {
        let base = || run_args(&["--harness", "pi", "--prompt", "x"]);
        assert!(resolve(base(), Spec::default(), None).is_ok());

        let mut args = base();
        args.isolate = Some(IsolateKind::Worktree);
        assert!(resolve(args, Spec::default(), None).is_err());

        let mut args = base();
        args.soft_timeout = Some(Duration::from_secs(20));
        args.hard_timeout = Some(Duration::from_secs(10));
        assert!(resolve(args, Spec::default(), None).is_err());

        let args = run_args(&[
            "--harness",
            "pi",
            "--prompt",
            "x",
            "--gate",
            "a",
            "true",
            "--gate",
            "a",
            "false",
        ]);
        assert!(resolve(args, Spec::default(), None).is_err());

        let args = run_args(&["--harness", "pi", "--prompt", "x", "--gate", "a", " "]);
        assert!(resolve(args, Spec::default(), None).is_err());
        let args = run_args(&["--harness", "pi", "--prompt", "x", "--gate", "", "true"]);
        assert!(resolve(args, Spec::default(), None).is_err());
        assert!(Cli::try_parse_from(["awrap", "run", "--gate", "only-one"]).is_err());

        let args = run_args(&["--prompt", "x"]);
        assert!(resolve(args, Spec::default(), None).is_err());

        let args = run_args(&["--harness", "fixture", "--prompt", "x"]);
        assert!(resolve(args, Spec::default(), None).is_err());
        let args = run_args(&["--harness", "fixture", "--prompt", "x"]);
        let config = resolve(args, Spec::default(), Some("env.sh".into())).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Fixture {
                script: "env.sh".into()
            }
        );

        let args = run_args(&["--harness", "pi", "--prompt", "  "]);
        assert!(resolve(args, Spec::default(), None).is_err());
        let args = run_args(&["--harness", "pi"]);
        assert!(resolve(args, Spec::default(), None).is_err());
    }

    #[test]
    fn gate_commands_are_kept_whole() {
        let args = run_args(&[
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
        ]);
        let config = resolve(args, Spec::default(), None).unwrap();
        assert_eq!(config.gates[0].name, "test");
        assert_eq!(config.gates[0].command, "CI=true true");
        assert_eq!(config.gates[1].name, "unit");
        assert_eq!(config.gates[1].command, "RUST_LOG=debug cargo test");

        let spec = parse_yaml(
            "harness: pi\nprompt: x\ngates: [\"CI=true true\", \"RUST_LOG=debug cargo test\"]\n",
        )
        .unwrap();
        let config = resolve(RunArgs::default(), spec, None).unwrap();
        assert_eq!(config.gates[0].name, "gate-1");
        assert_eq!(config.gates[0].command, "CI=true true");
        assert_eq!(config.gates[1].name, "gate-2");
        assert_eq!(config.gates[1].command, "RUST_LOG=debug cargo test");
    }

    #[test]
    fn harness_cmd_consumes_rest_and_infers_kind() {
        let args = run_args(&["--prompt", "x", "--harness-cmd", "agent", "--flag", "-v"]);
        let config = resolve(args, Spec::default(), None).unwrap();
        assert_eq!(
            config.harness,
            HarnessConfig::Cmd {
                program: "agent".into(),
                args: vec!["--flag".into(), "-v".into()]
            }
        );
        let args = run_args(&["--harness", "pi", "--prompt", "x", "--harness-cmd", "a"]);
        assert!(resolve(args, Spec::default(), None).is_err());
    }

    #[test]
    fn submit_sources_are_exclusive() {
        assert!(Cli::try_parse_from(["awrap", "submit", "--content", "a", "--stdin"]).is_err());
        assert!(Cli::try_parse_from(["awrap", "submit"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "awrap",
                "internal",
                "mcp-server",
                "--socket",
                "s",
                "--mode",
                "patch"
            ])
            .is_ok()
        );
    }
}
