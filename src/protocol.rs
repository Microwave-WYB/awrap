//! Control-plane protocol between `awrap run` and its clients.
//!
//! Clients (`awrap submit`, `awrap status`, and the built-in MCP server)
//! connect to the run's Unix domain socket, write one JSON line holding an
//! [`Envelope`], and read one JSON line holding a [`Response`].

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Upper bound for one request line (a submission carries the artifact).
pub const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

pub const SOFT_BUDGET_NOTICE: &str = "[SOFT BUDGET] The soft budget is used up (time past the soft timeout or at most one attempt left). Stop exploring and submit your best candidate now.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub token: String,
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Submit(Submission),
    Status,
}

/// A submission as sent by the agent. Content mode takes exactly one of
/// `content` or `path`; patch mode takes neither and an optional `summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Accepted {
        attempt: u32,
    },
    Rejected(Rejection),
    /// The submission was malformed; no attempt was used.
    Invalid {
        message: String,
    },
    Status(BudgetStatus),
    /// The run is over or shutting down.
    Closed {
        message: String,
    },
    Unauthorized,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub attempt: u32,
    pub gate: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// Truncated gate stderr, or stdout when stderr was empty.
    pub output: String,
    pub attempts_remaining: u32,
    pub soft_budget_reached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Working,
    Checking,
    Accepted,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStatus {
    pub mode: String,
    pub phase: RunPhase,
    pub elapsed_ms: u64,
    pub soft_timeout_ms: Option<u64>,
    pub soft_remaining_ms: Option<u64>,
    pub hard_timeout_ms: u64,
    pub hard_remaining_ms: u64,
    pub attempts_used: u32,
    pub attempts_remaining: u32,
    pub max_attempts: u32,
    pub soft_budget_reached: bool,
}

fn seconds(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

impl Response {
    /// Whether the client should report success.
    pub fn is_success(&self) -> bool {
        matches!(self, Response::Accepted { .. } | Response::Status(_))
    }

    /// Human-readable text for agents and terminals.
    pub fn render(&self) -> String {
        match self {
            Response::Accepted { attempt } => format!(
                "ACCEPTED: attempt {attempt} passed every gate. The artifact will be delivered; stop working now."
            ),
            Response::Rejected(r) => {
                let status = if r.timed_out {
                    "timed out".to_string()
                } else {
                    match r.exit_code {
                        Some(code) => format!("failed with exit code {code}"),
                        None => "was killed by a signal".to_string(),
                    }
                };
                let mut text = format!(
                    "REJECTED: attempt {} gate `{}` {status}. Attempts remaining: {}.",
                    r.attempt, r.gate, r.attempts_remaining
                );
                let output = r.output.trim_end();
                if !output.is_empty() {
                    text.push_str("\n--- gate output ---\n");
                    text.push_str(output);
                    text.push_str("\n--- end gate output ---");
                }
                if r.attempts_remaining == 0 {
                    text.push_str("\nNo attempts remain; the run is over.");
                } else if r.soft_budget_reached {
                    text.push('\n');
                    text.push_str(SOFT_BUDGET_NOTICE);
                }
                text
            }
            Response::Invalid { message } => {
                format!("INVALID SUBMISSION (no attempt used): {message}")
            }
            Response::Status(s) => {
                let soft = match (s.soft_timeout_ms, s.soft_remaining_ms) {
                    (Some(total), Some(left)) => {
                        format!("{} remaining of {}", seconds(left), seconds(total))
                    }
                    _ => "not set".to_string(),
                };
                let phase = match s.phase {
                    RunPhase::Working => "working",
                    RunPhase::Checking => "checking a submission",
                    RunPhase::Accepted => "accepted",
                    RunPhase::Stopped => "stopped",
                };
                let mut text = format!(
                    "mode: {}\nphase: {phase}\nelapsed: {}\nsoft budget: {soft}\nhard budget: {} remaining of {}\nattempts: {} used, {} remaining of {}",
                    s.mode,
                    seconds(s.elapsed_ms),
                    seconds(s.hard_remaining_ms),
                    seconds(s.hard_timeout_ms),
                    s.attempts_used,
                    s.attempts_remaining,
                    s.max_attempts
                );
                if s.soft_budget_reached {
                    text.push('\n');
                    text.push_str(SOFT_BUDGET_NOTICE);
                }
                text
            }
            Response::Closed { message } => format!("CLOSED: {message}"),
            Response::Unauthorized => "UNAUTHORIZED: bad AWRAP_TOKEN".to_string(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("cannot connect to {path}: {source}")]
    Connect {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("socket I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed response: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("connection closed without a response")]
    NoResponse,
}

/// Send one request and wait for its response.
pub fn send_request(socket: &Path, token: &str, request: Request) -> Result<Response, ClientError> {
    let mut stream = UnixStream::connect(socket).map_err(|source| ClientError::Connect {
        path: socket.to_path_buf(),
        source,
    })?;
    let mut line = serde_json::to_vec(&Envelope {
        token: token.to_string(),
        request,
    })?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader.read_line(&mut response)?;
    if response.trim().is_empty() {
        return Err(ClientError::NoResponse);
    }
    Ok(serde_json::from_str(&response)?)
}

/// Compare tokens without an early exit on the first differing byte.
pub fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `bytes` random bytes from the kernel, hex encoded.
pub fn random_hex(bytes: usize) -> std::io::Result<String> {
    let mut buffer = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buffer)?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// A fresh 128-bit token.
pub fn generate_token() -> std::io::Result<String> {
    random_hex(16)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let envelope = Envelope {
            token: "t".into(),
            request: Request::Submit(Submission {
                content: Some("x".into()),
                ..Submission::default()
            }),
        };
        let json = serde_json::to_string(&envelope).unwrap();
        assert_eq!(
            json,
            r#"{"token":"t","request":{"type":"submit","content":"x"}}"#
        );
        let back: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.request, envelope.request);
        let status: Envelope =
            serde_json::from_str(r#"{"token":"t","request":{"type":"status"}}"#).unwrap();
        assert_eq!(status.request, Request::Status);
    }

    #[test]
    fn token_comparison() {
        assert!(tokens_equal("abc", "abc"));
        assert!(!tokens_equal("abc", "abd"));
        assert!(!tokens_equal("abc", "abcd"));
        let token = generate_token().unwrap();
        assert_eq!(token.len(), 32);
        assert_ne!(token, generate_token().unwrap());
    }

    #[test]
    fn rejection_rendering() {
        let mut rejection = Rejection {
            attempt: 1,
            gate: "schema".into(),
            exit_code: Some(2),
            timed_out: false,
            output: "missing field\n".into(),
            attempts_remaining: 2,
            soft_budget_reached: false,
        };
        let text = Response::Rejected(rejection.clone()).render();
        assert!(text.contains("gate `schema` failed with exit code 2"));
        assert!(text.contains("missing field"));
        assert!(text.contains("Attempts remaining: 2"));
        assert!(!text.contains("[SOFT BUDGET]"));
        rejection.soft_budget_reached = true;
        assert!(
            Response::Rejected(rejection)
                .render()
                .contains("[SOFT BUDGET]")
        );
    }
}
