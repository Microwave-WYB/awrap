//! Validated run configuration.
//!
//! Everything in this module is plain data. Raw CLI flags are
//! turned into a [`ValidatedConfig`] by [`crate::cli`]; once a value of these
//! types exists, the combination it describes is known to be legal.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;

use crate::mcp::McpSpec;

/// Reasoning effort requested from the harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// Whether `agy acp` accepts this `thought_level` value.
    pub fn is_supported_by_agy(self) -> bool {
        matches!(
            self,
            Effort::Low | Effort::Medium | Effort::High | Effort::Xhigh
        )
    }
}

/// Harness names accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    Fixture,
    Pi,
    Codex,
    Agy,
    Acp,
    Cmd,
}

/// Delivery mode names accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ModeKind {
    Content,
    Patch,
}

/// Isolation names accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum IsolateKind {
    Worktree,
    None,
}

/// A fully resolved harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessConfig {
    /// A POSIX shell script speaking the pi RPC protocol. Used for
    /// deterministic tests.
    Fixture {
        script: PathBuf,
    },
    Pi {
        extra_args: Vec<String>,
    },
    Codex {
        extra_args: Vec<String>,
    },
    Agy {
        extra_args: Vec<String>,
    },
    /// Any Agent Client Protocol (ACP) stdio server command.
    Acp {
        program: String,
        args: Vec<String>,
    },
    /// Any external command; the first element is the program.
    Cmd {
        program: String,
        args: Vec<String>,
    },
}

impl HarnessConfig {
    pub fn name(&self) -> &'static str {
        match self {
            HarnessConfig::Fixture { .. } => "fixture",
            HarnessConfig::Pi { .. } => "pi",
            HarnessConfig::Codex { .. } => "codex",
            HarnessConfig::Agy { .. } => "agy",
            HarnessConfig::Acp { .. } => "acp",
            HarnessConfig::Cmd { .. } => "cmd",
        }
    }
}

/// Where the agent edits files in patch mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// A detached `git worktree` that is removed when the run ends.
    Worktree,
    /// The current working tree, edited in place.
    InPlace,
}

/// What the agent produces and what gets delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// The agent writes the artifact to `$AWRAP_OUT`.
    Content,
    /// The agent edits a git working tree; the artifact is the diff.
    Patch { isolation: Isolation },
}

impl DeliveryMode {
    pub fn name(self) -> &'static str {
        match self {
            DeliveryMode::Content => "content",
            DeliveryMode::Patch { .. } => "patch",
        }
    }
}

/// Where the accepted artifact goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    Stdout,
    /// Written atomically (temporary file in the same directory, then rename).
    File(PathBuf),
}

/// Time and attempt limits. `soft_timeout <= hard_timeout` always holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    soft_timeout: Option<Duration>,
    hard_timeout: Duration,
    max_attempts: NonZeroU32,
}

impl Budget {
    pub fn new(
        soft_timeout: Option<Duration>,
        hard_timeout: Duration,
        max_attempts: NonZeroU32,
    ) -> Result<Self, ConfigError> {
        if hard_timeout.is_zero() {
            return Err(ConfigError::Invalid("hard timeout must be positive".into()));
        }
        if let Some(soft) = soft_timeout {
            if soft > hard_timeout {
                return Err(ConfigError::Invalid(format!(
                    "soft timeout ({}) exceeds hard timeout ({})",
                    format_duration(soft),
                    format_duration(hard_timeout)
                )));
            }
        }
        Ok(Self {
            soft_timeout,
            hard_timeout,
            max_attempts,
        })
    }

    pub fn soft_timeout(&self) -> Option<Duration> {
        self.soft_timeout
    }

    pub fn hard_timeout(&self) -> Duration {
        self.hard_timeout
    }

    pub fn max_attempts(&self) -> NonZeroU32 {
        self.max_attempts
    }
}

/// One acceptance gate: a shell command run with `sh -c`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateSpec {
    pub name: String,
    pub command: String,
    pub timeout: Duration,
}

/// A run configuration whose fields are known to be consistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedConfig {
    pub harness: HarnessConfig,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: DeliveryMode,
    pub gates: Vec<GateSpec>,
    pub budget: Budget,
    pub skip_unless: Option<String>,
    pub output: OutputTarget,
    pub trace: Option<PathBuf>,
    /// Raw harness event stream (JSON lines), copied verbatim.
    pub events: Option<PathBuf>,
    /// Native session directory passed to harnesses that support one.
    pub session_dir: Option<PathBuf>,
    /// Optional MCP servers config loaded from `--mcp-config`.
    pub mcp: Option<McpSpec>,
    pub work_dir: Option<PathBuf>,
    pub prompt: String,
    /// How long a process group gets between SIGTERM and SIGKILL, and how
    /// long an accepted harness gets to exit on its own.
    pub kill_grace: Duration,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Parse a human duration such as `500ms`, `30s`, `5m`, `1h`, or a bare
/// number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    if digits.is_empty() {
        return Err(format!("invalid duration `{text}`: expected e.g. 30s"));
    }
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("invalid duration `{text}`: number out of range"))?;
    let millis_per_unit: u64 = match unit.trim() {
        "ms" => 1,
        "" | "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        other => {
            return Err(format!(
                "invalid duration `{text}`: unknown unit `{other}` (use ms, s, m, h)"
            ));
        }
    };
    value
        .checked_mul(millis_per_unit)
        .map(Duration::from_millis)
        .ok_or_else(|| format!("invalid duration `{text}`: out of range"))
}

/// Format a duration compactly for messages (`1.5s`, `250ms`, `3m0s`).
pub fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if millis < 60_000 {
        let secs = duration.as_secs_f64();
        if millis % 1_000 == 0 {
            format!("{}s", millis / 1_000)
        } else {
            format!("{secs:.1}s")
        }
    } else {
        let total = duration.as_secs();
        format!("{}m{}s", total / 60, total % 60)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Ok(Duration::from_secs(3600)));
        assert_eq!(parse_duration("45"), Ok(Duration::from_secs(45)));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("1.5s").is_err());
        assert!(parse_duration("10d").is_err());
        assert!(parse_duration("s").is_err());
    }

    #[test]
    fn budget_rejects_soft_above_hard() {
        let three = NonZeroU32::new(3).unwrap();
        assert!(Budget::new(Some(Duration::from_secs(10)), Duration::from_secs(5), three).is_err());
        assert!(Budget::new(None, Duration::ZERO, three).is_err());
        let budget =
            Budget::new(Some(Duration::from_secs(5)), Duration::from_secs(5), three).unwrap();
        assert_eq!(budget.soft_timeout(), Some(Duration::from_secs(5)));
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(Duration::from_secs(5)), "5s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
        assert_eq!(format_duration(Duration::from_secs(185)), "3m5s");
    }
}
