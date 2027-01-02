//! The runner: sets up the run, starts the harness, and executes the effects
//! returned by [`crate::state::transition`] from a single event loop.
//!
//! Tasks around the loop own one resource each and talk to it through
//! channels: a writer owns the harness's stdin, a reader owns its stdout
//! (and the `--events` copy), and each check runs in its own task.

use std::collections::VecDeque;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdout;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use crate::config::{DeliveryMode, GateSpec, HarnessConfig, Isolation, ValidatedConfig};
use crate::delivery::{self, PatchBase, Trace, random_hex};
use crate::gate::{GateResult, run_gates};
use crate::harness::{self, Codec, HostEnv, LaunchContext, Output, SessionInfo};
use crate::mcp;
use crate::process::{OutputDrain, become_subreaper, exit_code, reap_orphans, terminate_group};
use crate::state::{
    AttemptRecord, CheckOutcome, Effect, Event, Sig, State, StopCause, Termination, transition,
};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// What the trace needs from a run besides the configuration.
#[derive(Debug, Default)]
struct Report {
    attempts: Vec<AttemptRecord>,
    harness_exit_code: Option<i32>,
    soft_budget_reached: bool,
    soft_steer_sent: bool,
    session: SessionInfo,
}

/// SIGINT, SIGTERM and SIGHUP, captured for the whole run.
struct Signals {
    int: Signal,
    term: Signal,
    hup: Signal,
}

impl Signals {
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    /// Wait for the next signal.
    async fn recv(&mut self) -> Sig {
        loop {
            let received = tokio::select! {
                s = self.int.recv() => s.map(|()| Sig::Int),
                s = self.term.recv() => s.map(|()| Sig::Term),
                s = self.hup.recv() => s.map(|()| Sig::Hup),
            };
            if let Some(sig) = received {
                return sig;
            }
        }
    }

    /// A signal that already arrived, without waiting.
    async fn pending(&mut self) -> Option<Sig> {
        tokio::select! {
            biased;
            sig = self.recv() => Some(sig),
            () = std::future::ready(()) => None,
        }
    }
}

/// Run to completion and return the stop cause. Writes the trace if asked.
pub async fn run(config: ValidatedConfig) -> StopCause {
    let started = Instant::now();
    let hard_deadline = started + config.budget.hard_timeout();
    let mut signals = match Signals::install() {
        Ok(signals) => signals,
        Err(err) => {
            eprintln!("awrap: cannot install signal handlers: {err}");
            return StopCause::ExecError;
        }
    };
    if let Err(err) = become_subreaper() {
        eprintln!("awrap: cannot become a child subreaper: {err}");
    }
    let run_id = match random_hex(6) {
        Ok(id) => id,
        Err(err) => {
            eprintln!("awrap: cannot read /dev/urandom: {err}");
            return StopCause::ExecError;
        }
    };
    let mut report = Report::default();
    let cause = match std::env::current_dir() {
        Ok(cwd) => {
            execute(
                &config,
                &run_id,
                &cwd,
                started,
                hard_deadline,
                &mut report,
                &mut signals,
            )
            .await
        }
        Err(err) => {
            eprintln!("awrap: cannot read the current directory: {err}");
            StopCause::ExecError
        }
    };
    reap_orphans(config.kill_grace).await;
    eprintln!(
        "awrap: run {run_id} finished: {} (exit {})",
        cause.describe(),
        cause.exit_code()
    );
    if let Some(path) = &config.trace {
        let trace = Trace {
            run_id,
            harness: config.harness.name().to_string(),
            model: config.model.clone(),
            mode: config.mode.name().to_string(),
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            stop_cause: cause,
            exit_code: cause.exit_code(),
            soft_budget_reached: report.soft_budget_reached,
            soft_steer_sent: report.soft_steer_sent,
            session_id: report.session.id,
            session_file: report.session.file,
            harness_exit_code: report.harness_exit_code,
            attempts: report.attempts,
        };
        if let Err(err) = delivery::write_trace(path, &trace) {
            eprintln!("awrap: cannot write trace {}: {err}", path.display());
        }
    }
    cause
}

async fn execute(
    config: &ValidatedConfig,
    run_id: &str,
    cwd: &Path,
    started: Instant,
    hard_deadline: Instant,
    report: &mut Report,
    signals: &mut Signals,
) -> StopCause {
    if let Some(condition) = &config.skip_unless {
        match condition_holds(condition, cwd, hard_deadline, signals).await {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("awrap: skip-unless condition failed; skipping the run");
                return StopCause::Skipped;
            }
            Err(Failure(cause, message)) => {
                eprintln!("awrap: {message}");
                return cause;
            }
        }
    }
    let workspace = match Workspace::create(config, cwd, run_id) {
        Ok(workspace) => workspace,
        Err(Failure(cause, message)) => {
            eprintln!("awrap: {message}");
            return cause;
        }
    };
    let cause = if Instant::now() >= hard_deadline {
        eprintln!("awrap: hard timeout reached");
        StopCause::HardTimeout
    } else {
        match signals.pending().await {
            Some(sig) => StopCause::Signal { signal: sig },
            None => {
                match run_harness(
                    config,
                    cwd,
                    &workspace,
                    started,
                    hard_deadline,
                    report,
                    signals,
                )
                .await
                {
                    Ok(cause) => cause,
                    Err(Failure(cause, message)) => {
                        eprintln!("awrap: {message}");
                        cause
                    }
                }
            }
        }
    };
    workspace.cleanup();
    cause
}

/// A failure outside the state machine: the stop cause and a message.
struct Failure(StopCause, String);

fn exec_error(message: impl Into<String>) -> Failure {
    Failure(StopCause::ExecError, message.into())
}

/// Run `sh -c condition`; its stdout goes to stderr. A signal or deadline stops it.
async fn condition_holds(
    condition: &str,
    cwd: &Path,
    deadline: Instant,
    signals: &mut Signals,
) -> Result<bool, Failure> {
    let mut command = tokio::process::Command::new("sh");
    for key in harness::GIT_REDIRECT_VARS {
        command.env_remove(key);
    }
    let mut child = command
        .arg("-c")
        .arg(condition)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .process_group(0)
        .spawn()
        .map_err(|e| exec_error(format!("cannot run skip-unless command: {e}")))?;
    let pgid = child.id();
    let outcome = tokio::select! {
        status = child.wait() => {
            return status
                .map(|s| s.success())
                .map_err(|e| exec_error(format!("skip-unless command failed: {e}")));
        }
        _ = sleep_until(deadline) => Failure(
            StopCause::HardTimeout,
            "hard timeout reached while running the skip-unless command".into(),
        ),
        sig = signals.recv() => Failure(
            StopCause::Signal { signal: sig },
            "interrupted while running the skip-unless command".into(),
        ),
    };
    if let Some(pgid) = pgid {
        let _ = terminate_group(&mut child, pgid, Duration::from_millis(500)).await;
    }
    Err(outcome)
}

/// Patch mode: where the agent edits, what its changes are measured against,
/// and where in the tree the harness starts.
#[derive(Debug, Clone)]
struct PatchSetup {
    repo: PathBuf,
    /// The tree whose diff is the candidate.
    tree: PathBuf,
    /// Commit (worktree isolation) or tree object (in place) the run started from.
    base: PatchBase,
    /// Paths relative to `tree` excluded from snapshot and patch export.
    excludes: Vec<PathBuf>,
    /// The harness working directory relative to the tree root.
    subdir: PathBuf,
}

/// What the agent writes and the checks read.
#[derive(Debug, Clone)]
enum Target {
    /// Content mode: the staging file behind `$AWRAP_OUT`.
    Content {
        staging: PathBuf,
    },
    Patch(PatchSetup),
}

/// Files and directories that live for one run.
struct Workspace {
    run_dir: PathBuf,
    /// Where the harness starts.
    harness_cwd: PathBuf,
    target: Target,
    /// Isolated patch mode: (repository, worktree) to remove at the end.
    worktree: Option<(PathBuf, PathBuf)>,
}

impl Workspace {
    fn create(config: &ValidatedConfig, cwd: &Path, run_id: &str) -> Result<Self, Failure> {
        let repo = delivery::repo_root(cwd);
        if matches!(config.mode, DeliveryMode::Patch { .. }) && repo.is_none() {
            return Err(Failure(
                StopCause::ValidationError,
                "--mode patch needs to run inside a git repository".into(),
            ));
        }
        let base = match (&config.work_dir, &repo) {
            (Some(dir), _) => absolutize(cwd, dir),
            (None, Some(repo)) => repo.join(".tmp"),
            (None, None) => match private_runtime_dir() {
                Some(runtime) => runtime.join("awrap"),
                None => cwd.join(".tmp"),
            },
        };
        std::fs::create_dir_all(&base)
            .map_err(|e| exec_error(format!("cannot create {}: {e}", base.display())))?;
        let run_dir = base.join(format!("awrap-{run_id}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&run_dir)
            .map_err(|e| exec_error(format!("cannot create {}: {e}", run_dir.display())))?;

        let mut workspace = Workspace {
            target: Target::Content {
                staging: run_dir.join("candidate"),
            },
            run_dir,
            harness_cwd: cwd.to_path_buf(),
            worktree: None,
        };
        if let Err(failure) = workspace.populate(config, cwd, repo) {
            workspace.cleanup();
            return Err(failure);
        }
        Ok(workspace)
    }

    fn populate(
        &mut self,
        config: &ValidatedConfig,
        cwd: &Path,
        repo: Option<PathBuf>,
    ) -> Result<(), Failure> {
        let (DeliveryMode::Patch { isolation }, Some(repo)) = (config.mode, repo) else {
            return Ok(());
        };
        let subdir = std::fs::canonicalize(cwd)
            .ok()
            .and_then(|c| c.strip_prefix(&repo).ok().map(Path::to_path_buf))
            .unwrap_or_default();
        let setup = match isolation {
            Isolation::Worktree => {
                let base = delivery::head_rev(&repo).map_err(exec_error)?;
                let worktree = self.run_dir.join("wt");
                delivery::add_worktree(&repo, &worktree, &base).map_err(exec_error)?;
                self.worktree = Some((repo.clone(), worktree.clone()));
                let start = worktree.join(&subdir);
                self.harness_cwd = if start.is_dir() {
                    start
                } else {
                    worktree.clone()
                };
                PatchSetup {
                    repo,
                    tree: worktree,
                    base: PatchBase::Commit(base),
                    excludes: Vec::new(),
                    subdir,
                }
            }
            Isolation::InPlace => {
                delivery::head_rev(&repo).map_err(exec_error)?;
                let mut excludes = Vec::new();
                for candidate in [
                    Some(self.run_dir.clone()),
                    config.events.as_deref().map(|p| absolutize(cwd, p)),
                    config.session_dir.as_deref().map(|p| absolutize(cwd, p)),
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(rel) = relative_to_repo(&repo, &candidate)
                        && !rel.as_os_str().is_empty()
                        && !excludes.contains(&rel)
                    {
                        excludes.push(rel);
                    }
                }
                let base =
                    delivery::snapshot_tree(&repo, &self.run_dir.join("base-index"), &excludes)
                        .map_err(exec_error)?;
                PatchSetup {
                    tree: repo.clone(),
                    repo,
                    base: PatchBase::Tree(base),
                    excludes,
                    subdir,
                }
            }
        };
        self.target = Target::Patch(setup);
        Ok(())
    }

    fn staging(&self) -> Option<&Path> {
        match &self.target {
            Target::Content { staging } => Some(staging),
            Target::Patch(_) => None,
        }
    }

    fn cleanup(&self) {
        if let Some((repo, worktree)) = &self.worktree {
            if let Err(message) = delivery::remove_worktree(repo, worktree) {
                eprintln!("awrap: {message}");
            }
        }
        if let Err(err) = std::fs::remove_dir_all(&self.run_dir) {
            eprintln!("awrap: cannot remove {}: {err}", self.run_dir.display());
        }
        if let Target::Patch(patch) = &self.target {
            // Drop records of verify worktrees whose directories are gone.
            let _ = delivery::git(&patch.repo, &["worktree", "prune"]);
        }
    }
}

fn absolutize(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Convert `path` to a path relative to `repo`, even when `path` (or its
/// parent directories) does not exist yet.
fn relative_to_repo(repo: &Path, path: &Path) -> Option<PathBuf> {
    let canon_repo = std::fs::canonicalize(repo).ok()?;
    let resolved = if path.exists() {
        std::fs::canonicalize(path).ok()?
    } else {
        let mut tail = Vec::new();
        let mut cur = path;
        loop {
            if cur.exists() {
                let mut base = std::fs::canonicalize(cur).ok()?;
                for component in tail.into_iter().rev() {
                    base.push(component);
                }
                break base;
            }
            let name = cur.file_name()?;
            tail.push(name.to_os_string());
            cur = cur.parent()?;
            if cur.as_os_str().is_empty() {
                cur = Path::new(".");
            }
        }
    };
    resolved
        .strip_prefix(&canon_repo)
        .ok()
        .map(Path::to_path_buf)
}

/// `$XDG_RUNTIME_DIR` when it is set, a directory, and private (mode 0700).
fn private_runtime_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())?);
    let meta = std::fs::metadata(&dir).ok()?;
    (meta.is_dir() && meta.mode() & 0o077 == 0).then_some(dir)
}

/// What a check task needs; cloned into each task.
#[derive(Clone)]
struct CheckContext {
    run_dir: PathBuf,
    target: Target,
    content_gate_cwd: PathBuf,
    gates: Vec<GateSpec>,
    kill_grace: Duration,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("background task failed: {e}"))?
}

fn apply_failure(message: String) -> GateResult {
    GateResult {
        name: "git-apply".into(),
        exit_code: Some(1),
        timed_out: false,
        duration_ms: 0,
        output: message,
    }
}

/// Content mode: snapshot `$AWRAP_OUT` (so later writes cannot change what
/// was checked) and run the gates on the snapshot.
async fn check_content(
    ctx: &CheckContext,
    staging: &Path,
    attempt: u32,
    cancel: watch::Receiver<bool>,
) -> CheckOutcome {
    match tokio::fs::metadata(staging).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return CheckOutcome::NoCandidate(format!(
                "The output file $AWRAP_OUT ({}) does not exist. Write the final artifact to it.",
                staging.display()
            ));
        }
        Err(err) => {
            return CheckOutcome::NoCandidate(format!(
                "Cannot read the output file $AWRAP_OUT ({}): {err}",
                staging.display()
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return CheckOutcome::NoCandidate(format!(
                "The output $AWRAP_OUT ({}) is not a regular file.",
                staging.display()
            ));
        }
        Ok(_) => {}
    }
    let candidate = ctx.run_dir.join(format!("attempt-{attempt}"));
    if let Err(err) = tokio::fs::copy(staging, &candidate).await {
        return CheckOutcome::Error(format!("cannot snapshot the output file: {err}"));
    }
    eprintln!("awrap: checking attempt {attempt}");
    let gates = run_gates(
        &ctx.gates,
        &candidate,
        &ctx.content_gate_cwd,
        ctx.kill_grace,
        cancel,
    )
    .await;
    CheckOutcome::Checked { candidate, gates }
}

/// Patch mode: export the changes as a patch, apply it to a clean verify
/// worktree of the base, and run the gates there.
async fn check_patch(
    ctx: &CheckContext,
    patch: &PatchSetup,
    attempt: u32,
    cancel: watch::Receiver<bool>,
) -> CheckOutcome {
    let candidate = ctx.run_dir.join(format!("attempt-{attempt}.patch"));
    let index = ctx.run_dir.join(format!("index-{attempt}"));
    let exported = {
        let patch = patch.clone();
        blocking(move || {
            delivery::export_patch(&patch.tree, patch.base.rev(), &index, &patch.excludes)
        })
        .await
    };
    let bytes = match exported {
        Ok(bytes) if bytes.is_empty() => {
            return CheckOutcome::NoCandidate(
                "There are no changes relative to the starting point. Edit the files in your working directory."
                    .into(),
            );
        }
        Ok(bytes) => bytes,
        Err(message) => {
            return CheckOutcome::Error(format!("cannot export patch: {message}"));
        }
    };
    if let Err(err) = tokio::fs::write(&candidate, bytes).await {
        return CheckOutcome::Error(format!("cannot store the candidate patch: {err}"));
    }

    let verify = ctx.run_dir.join(format!("verify-{attempt}"));
    let prepared = {
        let (repo, verify, base, candidate) = (
            patch.repo.clone(),
            verify.clone(),
            patch.base.clone(),
            candidate.clone(),
        );
        blocking(move || delivery::prepare_verify_tree(&repo, &verify, &base, &candidate)).await
    };
    let outcome = match prepared {
        Err(message) => CheckOutcome::Error(format!("cannot build the verify tree: {message}")),
        Ok(Err(message)) => CheckOutcome::Checked {
            candidate,
            gates: vec![apply_failure(message)],
        },
        Ok(Ok(())) => {
            let start = verify.join(&patch.subdir);
            let cwd = if start.is_dir() {
                start
            } else {
                verify.clone()
            };
            eprintln!("awrap: checking attempt {attempt} in a clean verify tree");
            let gates = run_gates(&ctx.gates, &candidate, &cwd, ctx.kill_grace, cancel).await;
            CheckOutcome::Checked { candidate, gates }
        }
    };
    let repo = patch.repo.clone();
    if let Err(message) = blocking(move || delivery::remove_worktree(&repo, &verify)).await {
        eprintln!("awrap: {message}");
    }
    outcome
}

async fn check_attempt(
    ctx: CheckContext,
    attempt: u32,
    cancel: watch::Receiver<bool>,
) -> CheckOutcome {
    match &ctx.target {
        Target::Content { staging } => check_content(&ctx, staging, attempt, cancel).await,
        Target::Patch(patch) => check_patch(&ctx, patch, attempt, cancel).await,
    }
}

fn log_outcome(attempt: u32, outcome: &CheckOutcome) {
    match outcome {
        CheckOutcome::NoCandidate(message) => {
            eprintln!(
                "awrap: attempt {attempt}: nothing to check: {}",
                harness::short(message, 200)
            );
        }
        CheckOutcome::Checked { gates, .. } => match gates.iter().find(|g| !g.passed()) {
            None => eprintln!("awrap: attempt {attempt}: all gates passed"),
            Some(gate) => eprintln!(
                "awrap: attempt {attempt}: gate `{}` {}",
                gate.name,
                if gate.timed_out {
                    "timed out".to_string()
                } else {
                    format!(
                        "failed with exit code {}",
                        gate.exit_code
                            .map_or_else(|| "none".to_string(), |c| c.to_string())
                    )
                }
            ),
        },
        CheckOutcome::Error(message) => eprintln!("awrap: attempt {attempt}: {message}"),
    }
}

/// A message from the stdout reader.
enum StdoutMsg {
    Line(Vec<u8>),
    Eof,
}

/// Read harness stdout. Protocol harnesses: copy each raw line to the
/// events file and hand it to the loop. Others: forward to stderr.
async fn read_stdout(
    stdout: ChildStdout,
    parse: bool,
    mut events: Option<tokio::fs::File>,
    lines: mpsc::UnboundedSender<StdoutMsg>,
) {
    let mut reader = BufReader::new(stdout);
    let mut stderr = tokio::io::stderr();
    loop {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) if !parse => {
                let _ = stderr.write_all(&line).await;
                let _ = stderr.flush().await;
            }
            Ok(_) => {
                if let Some(file) = events.as_mut() {
                    let mut raw = line.clone();
                    if raw.last() != Some(&b'\n') {
                        raw.push(b'\n');
                    }
                    let _ = file.write_all(&raw).await;
                }
                while matches!(line.last(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                let _ = lines.send(StdoutMsg::Line(line));
            }
        }
    }
    if let Some(file) = events.as_mut() {
        let _ = file.flush().await;
    }
    let _ = lines.send(StdoutMsg::Eof);
}

/// Own the harness's stdin: write each message, close on channel close.
async fn write_stdin(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(bytes) = rx.recv().await {
        if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    let _ = stdin.shutdown().await;
}

/// Carry out codec outputs; protocol-level events go to `queue`.
fn apply_outputs(
    outputs: Vec<Output>,
    stdin: &mut Option<mpsc::UnboundedSender<Vec<u8>>>,
    session: &mut SessionInfo,
    queue: &mut VecDeque<Event>,
) {
    for output in outputs {
        match output {
            Output::Send(bytes) => {
                if let Some(tx) = stdin.as_ref() {
                    let _ = tx.send(bytes);
                }
            }
            Output::CloseInput => *stdin = None,
            Output::Session(info) => {
                if info.id.is_some() {
                    session.id = info.id;
                }
                if info.file.is_some() {
                    session.file = info.file;
                }
            }
            Output::TurnEnded { error } => {
                if let Some(error) = &error {
                    eprintln!(
                        "awrap: turn ended with error: {}",
                        harness::short(error, 400)
                    );
                }
                queue.push_back(Event::TurnEnded { error });
            }
            Output::Fatal(message) => {
                eprintln!("awrap: {message}");
                queue.push_back(Event::ProtocolFailed(message));
            }
            Output::Log(line) => eprintln!("{line}"),
        }
    }
}

async fn run_harness(
    config: &ValidatedConfig,
    cwd: &Path,
    workspace: &Workspace,
    started: Instant,
    hard_deadline: Instant,
    report: &mut Report,
    signals: &mut Signals,
) -> Result<StopCause, Failure> {
    let host = HostEnv::from_process();
    let session_dir = config.session_dir.as_deref().map(|d| absolutize(cwd, d));
    let pi_agent_dir = match (&config.harness, &config.mcp) {
        (HarnessConfig::Pi { .. }, Some(mcp)) => Some(
            mcp::prepare_pi_agent_dir(
                &workspace.run_dir,
                mcp::default_pi_agent_dir().as_deref(),
                &mcp.config,
                config.budget.hard_timeout().as_secs(),
            )
            .map_err(exec_error)?,
        ),
        _ => None,
    };
    let mcp_config_path = config.mcp.as_ref().map(|m| absolutize(cwd, &m.path));
    let effective_harness = match &config.harness {
        HarnessConfig::Fixture { script } => HarnessConfig::Fixture {
            script: absolutize(cwd, script),
        },
        other => other.clone(),
    };
    let ctx = LaunchContext {
        mode: config.mode,
        out: workspace.staging(),
        cwd: &workspace.harness_cwd,
        model: config.model.as_deref(),
        effort: config.effort,
        session_dir: session_dir.as_deref(),
        pi_agent_dir: pi_agent_dir.as_deref(),
        mcp: config.mcp.as_ref().map(|m| &m.config),
        mcp_config_path: mcp_config_path.as_deref(),
        hard_timeout_secs: config.budget.hard_timeout().as_secs(),
        host: &host,
    };
    let (plan, mut codec): (_, Codec) = harness::plan(&effective_harness, &ctx);
    let caps = codec.caps();
    let prompt = harness::initial_prompt(
        &config.prompt,
        config.mode,
        workspace.staging(),
        caps.continuable,
    );
    let events = match &config.events {
        Some(path) => Some(tokio::fs::File::from_std(
            std::fs::File::create(path).map_err(|e| {
                exec_error(format!("cannot create events file {}: {e}", path.display()))
            })?,
        )),
        None => None,
    };
    // Best-effort check: under a current-thread runtime synchronous git calls
    // may have kept the signal driver from turning; the event loop still catches it.
    if let Some(sig) = signals.pending().await {
        return Ok(StopCause::Signal { signal: sig });
    }

    let mut command = tokio::process::Command::new(&plan.program);
    command
        .args(&plan.args)
        .envs(plan.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&plan.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    for key in &plan.env_remove {
        command.env_remove(key);
    }
    let mut child = command.spawn().map_err(|e| {
        exec_error(format!(
            "cannot start harness `{}` ({}): {e}",
            config.harness.name(),
            plan.program.to_string_lossy()
        ))
    })?;
    let pgid = child.id();
    eprintln!(
        "awrap: started harness `{}` (pid {})",
        config.harness.name(),
        pgid.map_or_else(|| "?".to_string(), |p| p.to_string())
    );
    let mut drain = OutputDrain::default();
    if let Some(stderr) = child.stderr.take() {
        drain.forward(stderr);
    }
    let (lines_tx, mut lines_rx) = mpsc::unbounded_channel::<StdoutMsg>();
    let reader = child
        .stdout
        .take()
        .map(|stdout| tokio::spawn(read_stdout(stdout, codec.reads_stdout(), events, lines_tx)));
    let mut stdout_eof = reader.is_none();
    let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer = child
        .stdin
        .take()
        .map(|stdin| tokio::spawn(write_stdin(stdin, stdin_rx)));
    let mut stdin = Some(stdin_tx);

    let (check_tx, mut check_rx) = mpsc::channel::<(u32, CheckOutcome)>(4);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let check_ctx = CheckContext {
        run_dir: workspace.run_dir.clone(),
        target: workspace.target.clone(),
        content_gate_cwd: workspace.harness_cwd.clone(),
        gates: config.gates.clone(),
        kill_grace: config.kill_grace,
    };
    let mut check_tasks: Vec<JoinHandle<()>> = Vec::new();
    let mut state = State::new(
        caps,
        config.budget.max_attempts(),
        harness::retry_hint(config.mode, workspace.staging()),
    );
    let mut soft_deadline = config.budget.soft_timeout().map(|soft| started + soft);
    let mut harness_running = true;
    // Exit status held back until stdout is drained, so a final
    // `agent_settled` written just before exiting is not lost.
    let mut pending_exit: Option<(Option<i32>, Instant)> = None;
    let mut queue: VecDeque<Event> = VecDeque::new();
    apply_outputs(
        codec.start(&prompt),
        &mut stdin,
        &mut report.session,
        &mut queue,
    );

    let termination: Termination = 'run: loop {
        if queue.is_empty() {
            let event = tokio::select! {
                msg = lines_rx.recv(), if !stdout_eof => match msg {
                    Some(StdoutMsg::Line(line)) => {
                        let outputs = codec.on_line(&line);
                        apply_outputs(outputs, &mut stdin, &mut report.session, &mut queue);
                        None
                    }
                    Some(StdoutMsg::Eof) | None => {
                        stdout_eof = true;
                        pending_exit.take().map(|(code, _)| Event::HarnessExited { code })
                    }
                },
                status = child.wait(), if harness_running => {
                    harness_running = false;
                    let code = status.ok().and_then(exit_code);
                    eprintln!(
                        "awrap: harness exited{}",
                        code.map_or_else(String::new, |c| format!(" with code {c}"))
                    );
                    if stdout_eof {
                        Some(Event::HarnessExited { code })
                    } else {
                        pending_exit = Some((code, Instant::now() + DRAIN_TIMEOUT));
                        None
                    }
                }
                _ = sleep_until(pending_exit.map_or(hard_deadline, |(_, at)| at)), if pending_exit.is_some() => {
                    pending_exit.take().map(|(code, _)| Event::HarnessExited { code })
                }
                Some((attempt, outcome)) = check_rx.recv() => {
                    log_outcome(attempt, &outcome);
                    Some(Event::Checked { outcome, elapsed: started.elapsed() })
                }
                _ = sleep_until(soft_deadline.unwrap_or(hard_deadline)), if soft_deadline.is_some() => {
                    soft_deadline = None;
                    eprintln!("awrap: soft timeout reached");
                    Some(Event::SoftTimeout)
                }
                _ = sleep_until(hard_deadline) => {
                    eprintln!("awrap: hard timeout reached");
                    Some(Event::HardTimeout)
                }
                sig = signals.recv() => {
                    eprintln!("awrap: received {}", sig.name());
                    Some(Event::Signal(sig))
                }
            };
            queue.extend(event);
        }
        while let Some(event) = queue.pop_front() {
            let (next, effects) = transition(state, event);
            state = next;
            for effect in effects {
                match effect {
                    Effect::Check { attempt } => {
                        let ctx = check_ctx.clone();
                        let results = check_tx.clone();
                        let cancel = cancel_rx.clone();
                        check_tasks.push(tokio::spawn(async move {
                            let outcome = check_attempt(ctx, attempt, cancel).await;
                            let _ = results.send((attempt, outcome)).await;
                        }));
                    }
                    Effect::SendPrompt(text) => {
                        eprintln!("awrap: sending gate feedback to the agent");
                        let outputs = codec.prompt(&text);
                        apply_outputs(outputs, &mut stdin, &mut report.session, &mut queue);
                    }
                    Effect::Steer(text) => {
                        let outputs = codec.steer(&text);
                        apply_outputs(outputs, &mut stdin, &mut report.session, &mut queue);
                    }
                    Effect::Stop(termination) => break 'run termination,
                }
            }
        }
    };

    // Shut down: stop gates, end the session, stop the harness group.
    let _ = cancel_tx.send(true);
    let mut ignored = VecDeque::new();
    let close_outputs = codec.close();
    let had_close = !close_outputs.is_empty();
    apply_outputs(close_outputs, &mut stdin, &mut report.session, &mut ignored);
    drop(stdin);
    let mut writer = writer;
    if had_close && let Some(task) = writer.take() {
        let abort = task.abort_handle();
        if tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .is_err()
        {
            abort.abort();
        }
    }
    let accepted = matches!(termination, Termination::Accepted { .. });
    let mut killed_status = None;
    if harness_running && accepted {
        // Give an accepted harness the grace period to exit on its own.
        if let Ok(status) = tokio::time::timeout(config.kill_grace, child.wait()).await {
            harness_running = false;
            killed_status = status.ok().and_then(exit_code);
        }
    }
    if let Some(pgid) = pgid {
        let status = terminate_group(&mut child, pgid, config.kill_grace).await;
        if harness_running {
            killed_status = status.and_then(exit_code);
        }
    }
    for task in [reader, writer].into_iter().flatten() {
        let abort = task.abort_handle();
        if tokio::time::timeout(DRAIN_TIMEOUT, task).await.is_err() {
            abort.abort();
        }
    }
    drain.finish(DRAIN_TIMEOUT).await;
    let task_deadline = Instant::now() + config.kill_grace + DRAIN_TIMEOUT;
    for task in check_tasks {
        let abort = task.abort_handle();
        if tokio::time::timeout_at(task_deadline, task).await.is_err() {
            abort.abort();
        }
    }
    reap_orphans(config.kill_grace).await;

    report.attempts = state.attempts().to_vec();
    report.harness_exit_code = state.harness_exit_code().or(killed_status);
    report.soft_budget_reached = state.soft_budget_reached();
    report.soft_steer_sent = state.soft_steer_sent();

    Ok(match termination {
        Termination::Accepted { candidate, attempt } => {
            match delivery::deliver(&config.output, &candidate) {
                Ok(()) => {
                    eprintln!("awrap: delivered attempt {attempt}");
                    StopCause::Accepted
                }
                Err(err) => {
                    eprintln!("awrap: cannot deliver the accepted artifact: {err}");
                    StopCause::ExecError
                }
            }
        }
        failed => failed.stop_cause(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn relative_to_repo_handles_existing_missing_and_outside() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("unit-runner-rel-{}", std::process::id()));
        let repo = root.join("repo");
        let existing = repo.join("existing-dir");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&existing).unwrap();

        assert_eq!(
            relative_to_repo(&repo, &existing),
            Some(PathBuf::from("existing-dir"))
        );
        assert_eq!(
            relative_to_repo(&repo, &repo.join("new-events.jsonl")),
            Some(PathBuf::from("new-events.jsonl"))
        );
        assert_eq!(
            relative_to_repo(&repo, &repo.join("logs/sub/events.jsonl")),
            Some(PathBuf::from("logs/sub/events.jsonl"))
        );
        assert_eq!(relative_to_repo(&repo, &root.join("outside.jsonl")), None);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
