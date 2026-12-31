//! Acceptance gates.
//!
//! Gates run one after another with `sh -c`, each in its own process group
//! with its own timeout. The first failing gate stops the sequence.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::GateSpec;
use crate::process::{exit_code, terminate_group};

/// Bytes of gate output kept for feedback (half from the start, half from the end).
pub const OUTPUT_LIMIT: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateResult {
    pub name: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// Truncated stderr, or stdout when the gate wrote nothing to stderr.
    pub output: String,
}

impl GateResult {
    pub fn passed(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

/// Keeps the first and last `limit / 2` bytes of a stream.
#[derive(Debug)]
pub struct BoundedCapture {
    limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

impl BoundedCapture {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    pub fn push(&mut self, mut bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        let head_room = (self.limit / 2).saturating_sub(self.head.len());
        if head_room > 0 {
            let take = head_room.min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        let tail_limit = self.limit - self.limit / 2;
        self.tail.extend(bytes);
        while self.tail.len() > tail_limit {
            self.tail.pop_front();
        }
    }

    pub fn render(&self) -> String {
        let kept = self.head.len() + self.tail.len();
        let mut bytes = self.head.clone();
        if self.total > kept {
            let notice = format!("\n[... {} bytes truncated ...]\n", self.total - kept);
            bytes.extend_from_slice(notice.as_bytes());
        }
        bytes.extend(self.tail.iter());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

async fn capture<R: AsyncRead + Unpin>(mut reader: R) -> BoundedCapture {
    let mut capture = BoundedCapture::new(OUTPUT_LIMIT);
    let mut stderr = tokio::io::stderr();
    let mut buffer = vec![0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = &buffer[..n];
                let _ = stderr.write_all(chunk).await;
                capture.push(chunk);
            }
        }
    }
    let _ = stderr.flush().await;
    capture
}

/// Resolves once cancellation is requested; never resolves if the sender is gone.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Run a single shell command in its own process group.
pub async fn run_gate(
    gate: &GateSpec,
    candidate: &Path,
    cwd: &Path,
    kill_grace: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> GateResult {
    let started = Instant::now();
    let finish = |exit_code: Option<i32>, timed_out: bool, output: String| GateResult {
        name: gate.name.clone(),
        exit_code,
        timed_out,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        output,
    };
    let mut command = tokio::process::Command::new("sh");
    for key in crate::harness::GIT_REDIRECT_VARS {
        command.env_remove(key);
    }
    let spawned = command
        .arg("-c")
        .arg(&gate.command)
        .current_dir(cwd)
        .env("AWRAP_CANDIDATE", candidate)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => return finish(None, false, format!("cannot start gate: {err}")),
    };
    let Some(pgid) = child.id() else {
        return finish(None, false, "gate exited before it could be tracked".into());
    };
    let stdout = child.stdout.take().map(|out| tokio::spawn(capture(out)));
    let stderr = child.stderr.take().map(|err| tokio::spawn(capture(err)));

    let mut timed_out = false;
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        _ = tokio::time::sleep(gate.timeout) => {
            timed_out = true;
            terminate_group(&mut child, pgid, kill_grace).await
        }
        _ = cancelled(cancel) => {
            terminate_group(&mut child, pgid, kill_grace).await
        }
    };
    // Grandchildren of a finished gate may still hold the pipes.
    if !timed_out {
        let _ = terminate_group(&mut child, pgid, kill_grace).await;
    }

    let mut output = String::new();
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    let stdout = match stdout {
        Some(task) => tokio::time::timeout_at(drain_deadline, task)
            .await
            .ok()
            .and_then(Result::ok),
        None => None,
    };
    let stderr = match stderr {
        Some(task) => tokio::time::timeout_at(drain_deadline, task)
            .await
            .ok()
            .and_then(Result::ok),
        None => None,
    };
    if let Some(capture) = stderr.as_ref().filter(|c| !c.is_empty()) {
        output = capture.render();
    } else if let Some(capture) = stdout.as_ref() {
        output = capture.render();
    }
    if timed_out {
        output.push_str(&format!(
            "\n[gate timed out after {}]",
            crate::config::format_duration(gate.timeout)
        ));
    }
    finish(status.and_then(exit_code), timed_out, output)
}

/// Run gates in order, stopping at the first failure or on cancellation.
pub async fn run_gates(
    gates: &[GateSpec],
    candidate: &Path,
    cwd: &Path,
    kill_grace: Duration,
    mut cancel: watch::Receiver<bool>,
) -> Vec<GateResult> {
    let mut results = Vec::with_capacity(gates.len());
    for gate in gates {
        if *cancel.borrow() {
            break;
        }
        eprintln!("awrap: running gate `{}`", gate.name);
        let result = run_gate(gate, candidate, cwd, kill_grace, &mut cancel).await;
        let passed = result.passed();
        results.push(result);
        if !passed {
            break;
        }
    }
    results
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_head_and_tail() {
        let mut capture = BoundedCapture::new(8);
        capture.push(b"abcdefghij");
        capture.push(b"klmnop");
        let text = capture.render();
        assert!(text.starts_with("abcd"));
        assert!(text.ends_with("mnop"));
        assert!(text.contains("8 bytes truncated"));

        let mut small = BoundedCapture::new(8);
        small.push(b"abc");
        assert_eq!(small.render(), "abc");
    }

    fn gate(name: &str, command: &str, timeout_ms: u64) -> GateSpec {
        GateSpec {
            name: name.into(),
            command: command.into(),
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    #[tokio::test]
    async fn gates_stop_at_first_failure() {
        let (_tx, rx) = watch::channel(false);
        let gates = vec![
            gate("ok", "test \"$AWRAP_CANDIDATE\" = /some/candidate", 5000),
            gate("bad", "echo boom >&2; exit 3", 5000),
            gate("never", "true", 5000),
        ];
        let cwd = std::env::current_dir().unwrap();
        let results = run_gates(
            &gates,
            Path::new("/some/candidate"),
            &cwd,
            Duration::from_millis(100),
            rx,
        )
        .await;
        assert_eq!(results.len(), 2);
        assert!(results[0].passed());
        assert_eq!(results[1].exit_code, Some(3));
        assert_eq!(results[1].output.trim(), "boom");
    }

    #[tokio::test]
    async fn gate_timeout_kills_group() {
        let (_tx, rx) = watch::channel(false);
        let gates = vec![gate("slow", "sleep 30 & sleep 30", 200)];
        let cwd = std::env::current_dir().unwrap();
        let started = std::time::Instant::now();
        let results = run_gates(&gates, Path::new("c"), &cwd, Duration::from_millis(100), rx).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(results[0].timed_out);
        assert!(!results[0].passed());
        assert!(results[0].output.contains("timed out"));
    }

    #[tokio::test]
    async fn stdout_used_when_stderr_empty() {
        let (_tx, rx) = watch::channel(false);
        let gates = vec![gate("out", "echo only-stdout; exit 1", 5000)];
        let cwd = std::env::current_dir().unwrap();
        let results = run_gates(&gates, Path::new("c"), &cwd, Duration::from_millis(100), rx).await;
        assert_eq!(results[0].output.trim(), "only-stdout");
    }
}
