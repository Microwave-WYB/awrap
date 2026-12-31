//! Harness adapters.
//!
//! An adapter turns a [`HarnessConfig`] and a [`LaunchContext`] into a
//! [`LaunchPlan`]: the program, argv, environment and stdin to start. Plans
//! are plain data so they can be checked without starting anything.

pub mod agy;
pub mod cmd;
pub mod fixture;
pub mod pi;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde_json::json;
use thiserror::Error;

use crate::config::{DeliveryMode, Effort, HarnessConfig};

/// Host environment values adapters may read, captured once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostEnv {
    pub home: Option<PathBuf>,
    pub pi_agent_dir: Option<PathBuf>,
    pub path: Option<OsString>,
}

impl HostEnv {
    pub fn from_process() -> Self {
        let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        Self {
            home: non_empty("HOME").map(PathBuf::from),
            pi_agent_dir: non_empty("PI_CODING_AGENT_DIR").map(PathBuf::from),
            path: non_empty("PATH"),
        }
    }
}

/// Everything an adapter needs to know about the run.
#[derive(Debug, Clone)]
pub struct LaunchContext<'a> {
    /// The running awrap binary, used for `awrap submit` and the MCP server.
    pub exe: &'a Path,
    pub socket: &'a Path,
    pub token: &'a str,
    pub mode: DeliveryMode,
    pub prompt: &'a str,
    pub prompt_file: &'a Path,
    pub mcp_config: &'a Path,
    /// Private directory for this run; removed when the run ends.
    pub run_dir: &'a Path,
    /// Directory holding only an `awrap` symlink; prepended to `PATH`.
    pub bin_dir: &'a Path,
    pub hard_timeout: std::time::Duration,
    pub cwd: &'a Path,
    pub model: Option<&'a str>,
    pub effort: Option<Effort>,
    pub host: &'a HostEnv,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
    /// Written to the child's stdin, which is then closed. `None` means
    /// stdin is `/dev/null`.
    pub stdin: Option<Vec<u8>>,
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
}

#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot prepare harness files: {0}")]
    Io(#[from] std::io::Error),
}

/// Environment every harness receives.
pub fn base_env(ctx: &LaunchContext<'_>) -> Vec<(OsString, OsString)> {
    let mut path = OsString::from(ctx.bin_dir.as_os_str());
    if let Some(host_path) = &ctx.host.path {
        path.push(":");
        path.push(host_path);
    }
    vec![
        ("AWRAP_SOCKET".into(), ctx.socket.into()),
        ("AWRAP_TOKEN".into(), ctx.token.into()),
        ("AWRAP_MODE".into(), ctx.mode.name().into()),
        ("AWRAP_PROMPT_FILE".into(), ctx.prompt_file.into()),
        ("AWRAP_MCP_CONFIG".into(), ctx.mcp_config.into()),
        ("AWRAP_BIN".into(), ctx.exe.into()),
        ("PATH".into(), path),
    ]
}

/// Git variables that would redirect git commands to another repository.
pub const GIT_REDIRECT_VARS: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"];

/// Variables removed from every harness environment.
pub fn base_env_remove() -> Vec<OsString> {
    GIT_REDIRECT_VARS.iter().map(OsString::from).collect()
}

/// The `awrap internal mcp-server` launch entry shared by MCP config files.
/// The token travels in `env`, not in argv, so `ps` does not show it.
pub fn mcp_server_entry(
    exe: &Path,
    socket: &Path,
    token: &str,
    mode: DeliveryMode,
) -> serde_json::Value {
    json!({
        "command": exe.to_string_lossy(),
        "args": [
            "internal",
            "mcp-server",
            "--socket",
            socket.to_string_lossy(),
            "--mode",
            mode.name(),
        ],
        "env": {
            "AWRAP_SOCKET": socket.to_string_lossy(),
            "AWRAP_TOKEN": token,
        },
    })
}

/// A standard `mcpServers` config file with the awrap server.
pub fn mcp_config_json(
    exe: &Path,
    socket: &Path,
    token: &str,
    mode: DeliveryMode,
) -> serde_json::Value {
    json!({ "mcpServers": { "awrap": mcp_server_entry(exe, socket, token, mode) } })
}

/// Instructions that tell the agent how to submit.
pub fn protocol_instructions(mode: DeliveryMode, mcp: bool) -> String {
    let tool = |name: &str| {
        if mcp {
            format!("the `{name}` tool of the `awrap` MCP server, or ")
        } else {
            String::new()
        }
    };
    let submit_how = match mode {
        DeliveryMode::Content => format!(
            "Your job is to produce one artifact and submit it with {}a shell command: `awrap submit --file <path>`, `awrap submit --content <text>`, or `<command> | awrap submit --stdin`. The submitted text is the whole artifact.",
            if mcp {
                "the `submit` tool of the `awrap` MCP server (argument `content` with the full artifact, or `path` to a file), or "
            } else {
                ""
            }
        ),
        DeliveryMode::Patch { .. } => format!(
            "Your job is to change the files in the current working directory. When the change is complete, submit it with {}the shell command `awrap submit` (optionally `--summary <text>`). awrap exports your changes as a patch.",
            if mcp {
                "the `submit` tool of the `awrap` MCP server (optional `summary`), or "
            } else {
                ""
            }
        ),
    };
    format!(
        "You are running under awrap.\n{submit_how}\nEvery submission runs the acceptance gates. A rejection names the failing gate and shows its exit code and output; fix the problem and submit again. Check remaining time and attempts with {}`awrap status`. When a response contains [SOFT BUDGET], stop exploring and submit your best candidate. Once a submission is ACCEPTED, stop working and exit.",
        tool("budget_status")
    )
}

/// Build the launch plan for `harness`. May create files inside `ctx.run_dir`.
pub fn plan(harness: &HarnessConfig, ctx: &LaunchContext<'_>) -> Result<LaunchPlan, HarnessError> {
    match harness {
        HarnessConfig::Fixture { script } => Ok(fixture::plan(script, ctx)),
        HarnessConfig::Pi => {
            let agent_dir = pi::prepare_agent_dir(ctx)?;
            Ok(pi::plan(ctx, &agent_dir))
        }
        HarnessConfig::Agy => agy::plan(ctx),
        HarnessConfig::Cmd { program, args } => Ok(cmd::plan(program, args, ctx)),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::config::Isolation;

    pub struct Fixture {
        pub exe: PathBuf,
        pub socket: PathBuf,
        pub prompt_file: PathBuf,
        pub mcp_config: PathBuf,
        pub run_dir: PathBuf,
        pub bin_dir: PathBuf,
        pub cwd: PathBuf,
        pub host: HostEnv,
    }

    impl Fixture {
        pub fn new(run_dir: PathBuf, host: HostEnv) -> Self {
            Self {
                exe: PathBuf::from("/opt/awrap/bin/awrap"),
                socket: run_dir.join("submit.sock"),
                prompt_file: run_dir.join("prompt.md"),
                mcp_config: run_dir.join("mcp.json"),
                cwd: PathBuf::from("/work/project"),
                bin_dir: run_dir.join("bin"),
                run_dir,
                host,
            }
        }

        pub fn ctx(&self, patch: bool) -> LaunchContext<'_> {
            LaunchContext {
                exe: &self.exe,
                socket: &self.socket,
                token: "0123456789abcdef0123456789abcdef",
                mode: if patch {
                    DeliveryMode::Patch {
                        isolation: Isolation::Worktree,
                    }
                } else {
                    DeliveryMode::Content
                },
                prompt: "Write a poem.",
                prompt_file: &self.prompt_file,
                mcp_config: &self.mcp_config,
                run_dir: &self.run_dir,
                bin_dir: &self.bin_dir,
                hard_timeout: std::time::Duration::from_secs(300),
                cwd: &self.cwd,
                model: Some("provider/model"),
                effort: Some(Effort::High),
                host: &self.host,
            }
        }
    }

    pub fn args(plan: &LaunchPlan) -> Vec<String> {
        plan.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn base_env_prefixes_path_and_sets_protocol_vars() {
        let host = HostEnv {
            path: Some("/usr/bin".into()),
            ..HostEnv::default()
        };
        let fixture = Fixture::new("/run/x".into(), host);
        let env = base_env(&fixture.ctx(false));
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("PATH").as_deref(), Some("/run/x/bin:/usr/bin"));
        assert_eq!(get("AWRAP_MODE").as_deref(), Some("content"));
        assert_eq!(get("AWRAP_SOCKET").as_deref(), Some("/run/x/submit.sock"));
        assert_eq!(
            get("AWRAP_TOKEN").as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn mcp_config_launches_internal_server() {
        let value = mcp_config_json(
            Path::new("/bin/awrap"),
            Path::new("/s.sock"),
            "tok",
            DeliveryMode::Content,
        );
        let entry = &value["mcpServers"]["awrap"];
        assert_eq!(entry["command"], "/bin/awrap");
        assert_eq!(
            entry["args"],
            json!([
                "internal",
                "mcp-server",
                "--socket",
                "/s.sock",
                "--mode",
                "content"
            ])
        );
        assert_eq!(entry["env"]["AWRAP_TOKEN"], "tok");
        assert!(!entry.to_string().contains("--token"));
    }

    #[test]
    fn instructions_cover_both_modes() {
        let content = protocol_instructions(DeliveryMode::Content, true);
        assert!(content.contains("awrap submit --file"));
        assert!(content.contains("`budget_status` tool"));
        let patch = protocol_instructions(
            DeliveryMode::Patch {
                isolation: crate::config::Isolation::Worktree,
            },
            false,
        );
        assert!(patch.contains("awrap submit"));
        assert!(!patch.contains("MCP"));
    }
}
