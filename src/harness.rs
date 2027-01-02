//! Harness drivers.
//!
//! [`plan`] turns a [`HarnessConfig`] into a [`LaunchPlan`] (program, argv,
//! environment; plain data) and a [`Codec`]. A codec speaks the harness's
//! wire protocol without doing any I/O: the runner feeds it stdout lines and
//! high-level requests, and it answers with [`Output`] values (bytes to
//! write, session details, turn ends, progress lines for stderr).

pub mod acp;
pub mod cmd;
pub mod codex;
pub mod fixture;
pub mod pi;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::config::{DeliveryMode, Effort, HarnessConfig};
use crate::mcp::McpConfig;
use crate::state::Caps;

/// Git variables that would redirect git commands to another repository.
pub const GIT_REDIRECT_VARS: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// Characters of tool arguments shown in progress lines.
pub const TOOL_SUMMARY_CHARS: usize = 200;
/// Characters of assistant text shown in progress lines.
pub const TEXT_SUMMARY_CHARS: usize = 400;

/// Host environment values drivers may read, captured once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostEnv {
    /// Overrides the `pi` executable (`AWRAP_PI_BIN`).
    pub pi_bin: Option<OsString>,
    /// Overrides the `codex` executable (`AWRAP_CODEX_BIN`).
    pub codex_bin: Option<OsString>,
    /// Overrides the `agy` executable (`AWRAP_AGY_BIN`).
    pub agy_bin: Option<OsString>,
}

impl HostEnv {
    pub fn from_process() -> Self {
        let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        Self {
            pi_bin: non_empty("AWRAP_PI_BIN"),
            codex_bin: non_empty("AWRAP_CODEX_BIN"),
            agy_bin: non_empty("AWRAP_AGY_BIN"),
        }
    }
}

/// Everything a driver needs to know about the run.
#[derive(Debug, Clone)]
pub struct LaunchContext<'a> {
    pub mode: DeliveryMode,
    /// Content mode: where the agent writes the artifact (`$AWRAP_OUT`).
    pub out: Option<&'a Path>,
    /// Absolute directory the harness starts in.
    pub cwd: &'a Path,
    pub model: Option<&'a str>,
    pub effort: Option<Effort>,
    /// Absolute native session directory, if requested.
    pub session_dir: Option<&'a Path>,
    /// Temporary `--agent-dir` created for `pi` only when `--mcp-config` is set.
    pub pi_agent_dir: Option<&'a Path>,
    /// Validated MCP servers config, if `--mcp-config` was passed.
    pub mcp: Option<&'a McpConfig>,
    /// Absolute path to `--mcp-config`, passed as `AWRAP_MCP_CONFIG` to `fixture`.
    pub mcp_config_path: Option<&'a Path>,
    /// Run hard timeout in seconds, propagated to harnesses that configure MCP timeouts.
    pub hard_timeout_secs: u64,
    pub host: &'a HostEnv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
    pub cwd: PathBuf,
}

impl LaunchPlan {
    pub fn env_value(&self, key: &str) -> Option<&OsStr> {
        self.env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
    }

    pub fn args_lossy(&self) -> Vec<String> {
        self.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }
}

/// The harness's native session, as far as it reported one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: Option<String>,
    pub file: Option<String>,
}

/// What a codec asks the runner to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// Write these bytes to the harness's stdin.
    Send(Vec<u8>),
    /// Close the harness's stdin.
    CloseInput,
    /// The harness reported its native session.
    Session(SessionInfo),
    /// The current turn ended; `error` is a harness-reported failure.
    TurnEnded { error: Option<String> },
    /// The harness cannot be driven any further.
    Fatal(String),
    /// A one-line progress summary for stderr.
    Log(String),
}

/// A wire protocol driver. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Codec {
    /// `pi --mode rpc` and the fixture harness.
    Pi(pi::PiCodec),
    /// `codex app-server` stdio JSON-RPC.
    Codex(codex::CodexCodec),
    /// `agy acp` and generic ACP stdio harnesses.
    Acp(acp::AcpCodec),
    /// A command that gets the prompt on stdin and runs one turn.
    OneShot,
}

impl Codec {
    pub fn caps(&self) -> Caps {
        match self {
            Codec::Pi(_) | Codec::Codex(_) => Caps {
                continuable: true,
                steerable: true,
            },
            Codec::Acp(_) => Caps {
                continuable: true,
                steerable: false,
            },
            Codec::OneShot => Caps {
                continuable: false,
                steerable: false,
            },
        }
    }

    /// Whether stdout carries protocol messages (otherwise it is forwarded
    /// to stderr).
    pub fn reads_stdout(&self) -> bool {
        !matches!(self, Codec::OneShot)
    }

    /// Start the session and the first turn.
    pub fn start(&mut self, prompt: &str) -> Vec<Output> {
        match self {
            Codec::Pi(codec) => codec.start(prompt),
            Codec::Codex(codec) => codec.start(prompt),
            Codec::Acp(codec) => codec.start(prompt),
            Codec::OneShot => vec![Output::Send(prompt.as_bytes().to_vec()), Output::CloseInput],
        }
    }

    /// Handle one line of harness stdout (without the newline).
    pub fn on_line(&mut self, line: &[u8]) -> Vec<Output> {
        match self {
            Codec::Pi(codec) => codec.on_line(line),
            Codec::Codex(codec) => codec.on_line(line),
            Codec::Acp(codec) => codec.on_line(line),
            Codec::OneShot => vec![],
        }
    }

    /// Start a new turn in the same session.
    pub fn prompt(&mut self, text: &str) -> Vec<Output> {
        match self {
            Codec::Pi(codec) => codec.prompt(text),
            Codec::Codex(codec) => codec.prompt(text),
            Codec::Acp(codec) => codec.prompt(text),
            Codec::OneShot => vec![],
        }
    }

    /// Inject a message into the running turn, if the protocol allows it.
    pub fn steer(&mut self, text: &str) -> Vec<Output> {
        match self {
            Codec::Pi(codec) => codec.steer(text),
            Codec::Codex(codec) => codec.steer(text),
            Codec::Acp(_) | Codec::OneShot => vec![],
        }
    }

    /// End the session politely; the runner closes stdin afterwards.
    pub fn close(&mut self) -> Vec<Output> {
        match self {
            Codec::Pi(_) | Codec::OneShot => vec![],
            Codec::Codex(codec) => codec.close(),
            Codec::Acp(codec) => codec.close(),
        }
    }
}

/// Collapse whitespace runs to one space and cut to `limit` characters,
/// ending with `…` when something was cut.
pub fn short(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// A compact, single-line rendering of tool arguments.
pub fn summarize_args(args: &serde_json::Value) -> String {
    let text = match args {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) if map.len() == 1 => match map.values().next() {
            Some(serde_json::Value::String(s)) => s.clone(),
            _ => args.to_string(),
        },
        other => other.to_string(),
    };
    short(&text, TOOL_SUMMARY_CHARS)
}

/// One `[tool]` progress line.
pub fn tool_line(name: &str, args: &serde_json::Value) -> String {
    let summary = summarize_args(args);
    if summary.is_empty() {
        format!("[tool] {}", short(name, TOOL_SUMMARY_CHARS))
    } else {
        format!("[tool] {} {summary}", short(name, TOOL_SUMMARY_CHARS))
    }
}

/// One `[text]` progress line, or nothing for blank text.
pub fn text_line(text: &str) -> Option<String> {
    let summary = short(text, TEXT_SUMMARY_CHARS);
    (!summary.is_empty()).then(|| format!("[text] {summary}"))
}

/// Environment every harness receives.
pub fn base_env(ctx: &LaunchContext<'_>) -> Vec<(OsString, OsString)> {
    let mut env = vec![("AWRAP_MODE".into(), ctx.mode.name().into())];
    if let Some(out) = ctx.out {
        env.push(("AWRAP_OUT".into(), out.into()));
    }
    env
}

/// Variables removed from every harness environment.
pub fn base_env_remove() -> Vec<OsString> {
    GIT_REDIRECT_VARS.iter().map(OsString::from).collect()
}

/// Instructions appended to the user's prompt.
pub fn instructions(mode: DeliveryMode, out: Option<&Path>, continuable: bool) -> String {
    let task = match (mode, out) {
        (DeliveryMode::Content, Some(out)) => format!(
            "Write the final artifact to the file at $AWRAP_OUT ({}). The whole file content is the artifact.",
            out.display()
        ),
        _ => "Make your changes to the files in the current working directory. awrap exports them as a patch against the starting snapshot.".to_string(),
    };
    let after = if continuable {
        "When you end your turn, awrap runs the acceptance gates. If a gate fails, awrap sends you its output in this session; fix the problem and end your turn again. When a message contains [SOFT BUDGET], stop exploring and finish your best candidate."
    } else {
        "When you exit, awrap runs the acceptance gates on the result."
    };
    format!("---\nYou are running under awrap. {task}\n{after}")
}

/// The full first prompt: the user's prompt plus awrap's instructions.
pub fn initial_prompt(
    prompt: &str,
    mode: DeliveryMode,
    out: Option<&Path>,
    continuable: bool,
) -> String {
    format!(
        "{}\n\n{}",
        prompt.trim_end(),
        instructions(mode, out, continuable)
    )
}

/// The reminder at the end of each repair message.
pub fn retry_hint(mode: DeliveryMode, out: Option<&Path>) -> String {
    match (mode, out) {
        (DeliveryMode::Content, Some(out)) => format!(
            "Fix the problem, write the corrected artifact to $AWRAP_OUT ({}), and end your turn.",
            out.display()
        ),
        _ => "Fix the problem in the working directory and end your turn.".to_string(),
    }
}

/// Build the launch plan and codec for `harness`.
pub fn plan(harness: &HarnessConfig, ctx: &LaunchContext<'_>) -> (LaunchPlan, Codec) {
    let mcp_servers = ctx
        .mcp
        .map(McpConfig::to_acp_json)
        .unwrap_or_else(|| json!([]));
    match harness {
        HarnessConfig::Fixture { script } => (
            fixture::plan(script, ctx),
            Codec::Pi(pi::PiCodec::new("fixture")),
        ),
        HarnessConfig::Pi { extra_args } => {
            (pi::plan(extra_args, ctx), Codec::Pi(pi::PiCodec::new("pi")))
        }
        HarnessConfig::Codex { extra_args } => {
            let codex_mcp = ctx
                .mcp
                .map(|m| m.to_codex_config_json(ctx.hard_timeout_secs))
                .unwrap_or(serde_json::Value::Null);
            (
                codex::plan(extra_args, ctx),
                Codec::Codex(codex::CodexCodec::new(
                    ctx.cwd, ctx.model, ctx.effort, codex_mcp,
                )),
            )
        }
        HarnessConfig::Agy { extra_args } => (
            acp::plan_agy(extra_args, ctx),
            Codec::Acp(acp::AcpCodec::new(
                "agy",
                ctx.cwd,
                ctx.model,
                ctx.effort,
                mcp_servers,
            )),
        ),
        HarnessConfig::Acp { program, args } => (
            acp::plan_cmd(program, args, ctx),
            Codec::Acp(acp::AcpCodec::new(
                "acp",
                ctx.cwd,
                ctx.model,
                ctx.effort,
                mcp_servers,
            )),
        ),
        HarnessConfig::Cmd { program, args } => (cmd::plan(program, args, ctx), Codec::OneShot),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::config::Isolation;

    pub struct Fixture {
        pub out: PathBuf,
        pub cwd: PathBuf,
        pub session_dir: PathBuf,
        pub host: HostEnv,
    }

    impl Fixture {
        pub fn new(host: HostEnv) -> Self {
            Self {
                out: PathBuf::from("/work/.tmp/awrap-x/candidate"),
                cwd: PathBuf::from("/work/project"),
                session_dir: PathBuf::from("/work/sessions"),
                host,
            }
        }

        pub fn ctx(&self, patch: bool) -> LaunchContext<'_> {
            LaunchContext {
                mode: if patch {
                    DeliveryMode::Patch {
                        isolation: Isolation::Worktree,
                    }
                } else {
                    DeliveryMode::Content
                },
                out: (!patch).then_some(self.out.as_path()),
                cwd: &self.cwd,
                model: Some("provider/model"),
                effort: Some(Effort::High),
                session_dir: Some(&self.session_dir),
                pi_agent_dir: None,
                mcp: None,
                mcp_config_path: None,
                hard_timeout_secs: 3600,
                host: &self.host,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn short_collapses_and_truncates() {
        assert_eq!(short("  a\n\tb   c ", 10), "a b c");
        assert_eq!(short("abcdefghij", 10), "abcdefghij");
        assert_eq!(short("abcdefghijk", 10), "abcdefghi…");
        assert_eq!(short("ééééé", 3), "éé…");
    }

    #[test]
    fn tool_and_text_lines() {
        assert_eq!(
            tool_line("bash", &json!({"command": "ls -la\n  src"})),
            "[tool] bash ls -la src"
        );
        assert_eq!(
            tool_line("edit", &json!({"path": "a.rs", "old": "x"})),
            "[tool] edit {\"old\":\"x\",\"path\":\"a.rs\"}"
        );
        assert_eq!(tool_line("ls", &json!(null)), "[tool] ls");
        let long = "x".repeat(500);
        let line = tool_line("bash", &json!({ "command": long }));
        assert_eq!(
            line.chars().count(),
            "[tool] bash ".len() + TOOL_SUMMARY_CHARS
        );
        assert!(line.ends_with('…'));
        assert_eq!(text_line(" \n "), None);
        assert_eq!(
            text_line("Done.\n\nAll good.").unwrap(),
            "[text] Done. All good."
        );
    }

    #[test]
    fn base_env_sets_out_only_in_content_mode() {
        let fixture = Fixture::new(HostEnv::default());
        let env = base_env(&fixture.ctx(false));
        assert!(env.contains(&("AWRAP_OUT".into(), "/work/.tmp/awrap-x/candidate".into())));
        assert!(env.contains(&("AWRAP_MODE".into(), "content".into())));
        let env = base_env(&fixture.ctx(true));
        assert!(!env.iter().any(|(k, _)| k == "AWRAP_OUT"));
        assert!(env.contains(&("AWRAP_MODE".into(), "patch".into())));
    }

    #[test]
    fn prompt_names_the_output_path() {
        let text = initial_prompt(
            "Write a haiku.\n",
            DeliveryMode::Content,
            Some(Path::new("/r/candidate")),
            true,
        );
        assert!(text.starts_with("Write a haiku.\n\n---\n"));
        assert!(text.contains("$AWRAP_OUT (/r/candidate)"));
        assert!(text.contains("[SOFT BUDGET]"));
        let patch = initial_prompt(
            "Fix it.",
            DeliveryMode::Patch {
                isolation: crate::config::Isolation::Worktree,
            },
            None,
            false,
        );
        assert!(patch.contains("patch"));
        assert!(!patch.contains("AWRAP_OUT"));
        assert!(patch.contains("When you exit"));
    }
}
