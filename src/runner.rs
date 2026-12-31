//! The runner: sets up the run, starts the harness, and executes the effects
//! returned by [`crate::state::transition`] from a single event loop.

use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use crate::config::{DeliveryMode, GateSpec, HarnessConfig, Isolation, ValidatedConfig};
use crate::delivery::{self, Trace};
use crate::gate::{GateResult, run_gates};
use crate::harness::{self, HarnessError, HostEnv, LaunchContext, fixture};
use crate::process::{OutputDrain, become_subreaper, exit_code, reap_orphans, terminate_group};
use crate::protocol::{
    Envelope, MAX_REQUEST_BYTES, Request, Response, Submission, generate_token, random_hex,
    tokens_equal,
};
use crate::state::{
    AttemptRecord, CheckOutcome, ConnId, Effect, Event, Sig, State, StopCause, Termination,
    transition,
};

/// Unix socket paths must fit in `sun_path` (108 bytes on Linux).
const MAX_SOCKET_PATH: usize = 96;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// What the trace needs from a run besides the configuration.
#[derive(Debug, Default)]
struct Report {
    attempts: Vec<AttemptRecord>,
    harness_exit_code: Option<i32>,
    soft_budget_reached: bool,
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
    let started = std::time::Instant::now();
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
        Ok(cwd) => execute(&config, &run_id, &cwd, &mut report, &mut signals).await,
        Err(err) => {
            eprintln!("awrap: cannot read the current directory: {err}");
            StopCause::ExecError
        }
    };
    reap_orphans(config.kill_grace).await;
    eprintln!(
        "awrap: run {run_id} finished: {} (exit {})",
        describe(cause),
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
            harness_exit_code: report.harness_exit_code,
            attempts: report.attempts,
        };
        if let Err(err) = delivery::write_trace(path, &trace) {
            eprintln!("awrap: cannot write trace {}: {err}", path.display());
        }
    }
    cause
}

fn describe(cause: StopCause) -> String {
    match cause {
        StopCause::Accepted => "accepted".into(),
        StopCause::Skipped => "skipped".into(),
        StopCause::ValidationError => "validation error".into(),
        StopCause::AttemptsExhausted => "attempts exhausted".into(),
        StopCause::NoSubmission { harness_exit_code } => match harness_exit_code {
            Some(code) => {
                format!("harness exited with code {code} without an accepted submission")
            }
            None => "harness exited without an accepted submission".into(),
        },
        StopCause::HardTimeout => "hard timeout".into(),
        StopCause::Signal { signal } => format!(
            "interrupted by SIG{}",
            match signal {
                Sig::Int => "INT",
                Sig::Term => "TERM",
                Sig::Hup => "HUP",
            }
        ),
        StopCause::ExecError => "execution error".into(),
    }
}

async fn execute(
    config: &ValidatedConfig,
    run_id: &str,
    cwd: &Path,
    report: &mut Report,
    signals: &mut Signals,
) -> StopCause {
    if let Some(condition) = &config.skip_unless {
        match condition_holds(condition, cwd, config.budget.hard_timeout(), signals).await {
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
    let cause = match signals.pending().await {
        Some(sig) => StopCause::Signal { signal: sig },
        None => match run_harness(config, &workspace, report, signals).await {
            Ok(cause) => cause,
            Err(Failure(cause, message)) => {
                eprintln!("awrap: {message}");
                cause
            }
        },
    };
    workspace.cleanup();
    cause
}

/// A failure outside the state machine: the stop cause and a message.
struct Failure(StopCause, String);

fn exec_error(message: impl Into<String>) -> Failure {
    Failure(StopCause::ExecError, message.into())
}

/// Run `sh -c condition`; its stdout goes to stderr. A signal stops it.
async fn condition_holds(
    condition: &str,
    cwd: &Path,
    timeout: Duration,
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
        _ = tokio::time::sleep(timeout) => exec_error("skip-unless command timed out"),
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
    base: String,
    /// The run directory relative to `tree`, when it sits inside it.
    exclude: Option<PathBuf>,
    /// The harness working directory relative to the tree root.
    subdir: PathBuf,
}

/// Files and directories that live for one run.
struct Workspace {
    run_dir: PathBuf,
    bin_dir: PathBuf,
    socket: PathBuf,
    socket_outside_run_dir: bool,
    /// Where the harness starts.
    harness_cwd: PathBuf,
    patch: Option<PatchSetup>,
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
        let (socket, socket_outside_run_dir) = socket_path(&run_dir, run_id);

        let mut workspace = Workspace {
            bin_dir: run_dir.join("bin"),
            run_dir: run_dir.clone(),
            socket,
            socket_outside_run_dir,
            harness_cwd: cwd.to_path_buf(),
            patch: None,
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
        let exe = std::env::current_exe()
            .map_err(|e| exec_error(format!("cannot locate the awrap binary: {e}")))?;
        std::fs::create_dir(&self.bin_dir)
            .and_then(|()| std::os::unix::fs::symlink(&exe, self.bin_dir.join("awrap")))
            .map_err(|e| exec_error(format!("cannot create {}: {e}", self.bin_dir.display())))?;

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
                    base,
                    exclude: None,
                    subdir,
                }
            }
            Isolation::InPlace => {
                delivery::head_rev(&repo).map_err(exec_error)?;
                let exclude = std::fs::canonicalize(&self.run_dir)
                    .ok()
                    .and_then(|d| d.strip_prefix(&repo).ok().map(Path::to_path_buf));
                let base = delivery::snapshot_tree(
                    &repo,
                    &self.run_dir.join("base-index"),
                    exclude.as_deref(),
                )
                .map_err(exec_error)?;
                PatchSetup {
                    tree: repo.clone(),
                    repo,
                    base,
                    exclude,
                    subdir,
                }
            }
        };
        self.patch = Some(setup);
        Ok(())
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
        if let Some(patch) = &self.patch {
            // Drop records of verify worktrees whose directories are gone.
            let _ = delivery::git(&patch.repo, &["worktree", "prune"]);
        }
        if self.socket_outside_run_dir {
            let _ = std::fs::remove_file(&self.socket);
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

/// `$XDG_RUNTIME_DIR` when it is set, a directory, and private (mode 0700).
fn private_runtime_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())?);
    let meta = std::fs::metadata(&dir).ok()?;
    (meta.is_dir() && meta.mode() & 0o077 == 0).then_some(dir)
}

/// A short socket path: `$XDG_RUNTIME_DIR/awrap-<id>.sock` when that
/// directory is private, else `<run_dir>/submit.sock`, else `/tmp`. Some
/// filesystems (FUSE, 9p) cannot hold sockets, which is why the runtime
/// directory comes first. The flag says whether it is outside the run dir.
fn socket_path(run_dir: &Path, run_id: &str) -> (PathBuf, bool) {
    let name = format!("awrap-{run_id}.sock");
    if let Some(runtime) = private_runtime_dir() {
        let candidate = runtime.join(&name);
        if candidate.as_os_str().len() < MAX_SOCKET_PATH {
            return (candidate, true);
        }
    }
    let local = run_dir.join("submit.sock");
    if local.as_os_str().len() < MAX_SOCKET_PATH {
        return (local, false);
    }
    (PathBuf::from("/tmp").join(name), true)
}

/// A request from a client connection, with the channel for its reply.
struct Inbound {
    request: Request,
    reply: oneshot::Sender<Response>,
}

async fn accept_loop(listener: UnixListener, token: String, inbound: mpsc::Sender<Inbound>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve_connection(stream, token.clone(), inbound.clone()));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn serve_connection(stream: UnixStream, token: String, inbound: mpsc::Sender<Inbound>) {
    let (read, mut write) = stream.into_split();
    // One byte past the limit tells an oversized request from a full one.
    let limit = u64::try_from(MAX_REQUEST_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut reader = BufReader::new(read.take(limit));
    let mut line = Vec::new();
    let response = match reader.read_until(b'\n', &mut line).await {
        Err(err) => Response::Invalid {
            message: format!("cannot read request: {err}"),
        },
        Ok(_) if line.len() > MAX_REQUEST_BYTES => Response::Invalid {
            message: format!(
                "request exceeds {} MiB; submit large artifacts with `awrap submit --file`",
                MAX_REQUEST_BYTES / (1024 * 1024)
            ),
        },
        Ok(_) => match serde_json::from_slice::<Envelope>(&line) {
            Err(err) => Response::Invalid {
                message: format!("malformed request: {err}"),
            },
            Ok(envelope) if !tokens_equal(&envelope.token, &token) => Response::Unauthorized,
            Ok(envelope) => {
                let (reply, receive) = oneshot::channel();
                let sent = inbound
                    .send(Inbound {
                        request: envelope.request,
                        reply,
                    })
                    .await;
                match (sent, receive.await) {
                    (Ok(()), Ok(response)) => response,
                    _ => Response::Closed {
                        message: "the run is shutting down".into(),
                    },
                }
            }
        },
    };
    if let Ok(mut bytes) = serde_json::to_vec(&response) {
        bytes.push(b'\n');
        let _ = write.write_all(&bytes).await;
        let _ = write.shutdown().await;
    }
}

/// What a check task needs; cloned into each task.
#[derive(Clone)]
struct CheckContext {
    run_dir: PathBuf,
    patch: Option<PatchSetup>,
    content_gate_cwd: PathBuf,
    gates: Vec<GateSpec>,
    kill_grace: Duration,
}

/// Store a content-mode submission as the candidate file.
async fn store_content(submission: Submission, candidate: &Path) -> Result<(), String> {
    let bytes = match (submission.content, submission.path) {
        (Some(_), Some(_)) => return Err("pass either content or path, not both".into()),
        (None, None) => {
            return Err(
                "content mode needs `content` or `path` (for example `awrap submit --file out.txt`)"
                    .into(),
            );
        }
        (Some(content), None) => content.into_bytes(),
        (None, Some(path)) => tokio::fs::read(&path)
            .await
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
    };
    tokio::fs::write(candidate, bytes)
        .await
        .map_err(|e| format!("cannot store the candidate: {e}"))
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

/// Patch mode: export the candidate patch, apply it to a clean verify
/// worktree of the base, and run the gates there.
async fn check_patch(
    ctx: &CheckContext,
    patch: PatchSetup,
    seq: u32,
    submission: Submission,
    cancel: watch::Receiver<bool>,
) -> CheckOutcome {
    if submission.content.is_some() || submission.path.is_some() {
        return CheckOutcome::Invalid(
            "patch mode submits the working tree changes; edit files and call submit without content or path"
                .into(),
        );
    }
    let candidate = ctx.run_dir.join(format!("candidate-{seq}.patch"));
    let index = ctx.run_dir.join(format!("index-{seq}"));
    let exported = {
        let patch = patch.clone();
        blocking(move || {
            delivery::export_patch(&patch.tree, &patch.base, &index, patch.exclude.as_deref())
        })
        .await
    };
    let bytes = match exported {
        Ok(bytes) if bytes.is_empty() => {
            return CheckOutcome::Invalid("there are no changes to submit".into());
        }
        Ok(bytes) => bytes,
        Err(message) => return CheckOutcome::Invalid(message),
    };
    if let Err(err) = tokio::fs::write(&candidate, bytes).await {
        return CheckOutcome::Invalid(format!("cannot store the candidate: {err}"));
    }

    let verify = ctx.run_dir.join(format!("verify-{seq}"));
    let prepared = {
        let (repo, verify, base, candidate) = (
            patch.repo.clone(),
            verify.clone(),
            patch.base.clone(),
            candidate.clone(),
        );
        blocking(move || delivery::prepare_verify_tree(&repo, &verify, &base, &candidate)).await
    };
    let gates = match prepared {
        Err(message) => {
            remove_verify(&patch.repo, &verify).await;
            return CheckOutcome::Invalid(format!("cannot build the verify tree: {message}"));
        }
        Ok(Err(message)) => vec![apply_failure(message)],
        Ok(Ok(())) => {
            let start = verify.join(&patch.subdir);
            let cwd = if start.is_dir() {
                start
            } else {
                verify.clone()
            };
            eprintln!("awrap: checking submission {seq} in a clean verify tree");
            run_gates(&ctx.gates, &candidate, &cwd, ctx.kill_grace, cancel).await
        }
    };
    remove_verify(&patch.repo, &verify).await;
    CheckOutcome::Checked { candidate, gates }
}

async fn remove_verify(repo: &Path, verify: &Path) {
    let (repo, verify) = (repo.to_path_buf(), verify.to_path_buf());
    if let Err(message) = blocking(move || delivery::remove_worktree(&repo, &verify)).await {
        eprintln!("awrap: {message}");
    }
}

async fn check_submission(
    ctx: CheckContext,
    seq: u32,
    submission: Submission,
    cancel: watch::Receiver<bool>,
) -> CheckOutcome {
    let outcome = match ctx.patch.clone() {
        Some(patch) => check_patch(&ctx, patch, seq, submission, cancel).await,
        None => {
            let candidate = ctx.run_dir.join(format!("candidate-{seq}"));
            match store_content(submission, &candidate).await {
                Err(message) => CheckOutcome::Invalid(message),
                Ok(()) => {
                    eprintln!("awrap: checking submission {seq}");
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
            }
        }
    };
    if let CheckOutcome::Invalid(message) = &outcome {
        eprintln!("awrap: invalid submission: {message}");
    }
    outcome
}

fn log_reply(response: &Response) {
    match response {
        Response::Accepted { attempt } => eprintln!("awrap: attempt {attempt} accepted"),
        Response::Rejected(r) => eprintln!(
            "awrap: attempt {} rejected by gate `{}` ({} attempts left)",
            r.attempt, r.gate, r.attempts_remaining
        ),
        _ => {}
    }
}

async fn run_harness(
    config: &ValidatedConfig,
    workspace: &Workspace,
    report: &mut Report,
    signals: &mut Signals,
) -> Result<StopCause, Failure> {
    let token = generate_token().map_err(|e| exec_error(format!("cannot create token: {e}")))?;
    let exe = std::env::current_exe()
        .map_err(|e| exec_error(format!("cannot locate the awrap binary: {e}")))?;
    let prompt_file = workspace.run_dir.join("prompt.md");
    std::fs::write(&prompt_file, &config.prompt)
        .map_err(|e| exec_error(format!("cannot write prompt file: {e}")))?;
    let mcp_config = workspace.run_dir.join("mcp.json");
    let mcp_json = harness::mcp_config_json(&exe, &workspace.socket, &token, config.mode);
    std::fs::write(&mcp_config, mcp_json.to_string())
        .map_err(|e| exec_error(format!("cannot write MCP config: {e}")))?;

    let listener = UnixListener::bind(&workspace.socket).map_err(|e| {
        exec_error(format!(
            "cannot listen on {}: {e}",
            workspace.socket.display()
        ))
    })?;
    std::fs::set_permissions(&workspace.socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| exec_error(format!("cannot restrict socket permissions: {e}")))?;

    let host = HostEnv::from_process();
    let ctx = LaunchContext {
        exe: &exe,
        socket: &workspace.socket,
        token: &token,
        mode: config.mode,
        prompt: &config.prompt,
        prompt_file: &prompt_file,
        mcp_config: &mcp_config,
        run_dir: &workspace.run_dir,
        bin_dir: &workspace.bin_dir,
        hard_timeout: config.budget.hard_timeout(),
        cwd: &workspace.harness_cwd,
        model: config.model.as_deref(),
        effort: config.effort,
        host: &host,
    };
    let plan = harness::plan(&config.harness, &ctx).map_err(|err| match err {
        HarnessError::Invalid(message) => Failure(StopCause::ValidationError, message),
        HarnessError::Io(err) => exec_error(format!("cannot prepare harness: {err}")),
    })?;
    if let HarnessConfig::Fixture { .. } = config.harness {
        if let Some(log) = std::env::var_os("AWRAP_FIXTURE_LOG").filter(|v| !v.is_empty()) {
            let _ = fixture::record_invocation(Path::new(&log), &plan);
        }
    }
    if let Some(sig) = signals.pending().await {
        return Ok(StopCause::Signal { signal: sig });
    }

    let mut command = tokio::process::Command::new(&plan.program);
    command
        .args(&plan.args)
        .envs(plan.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&plan.cwd)
        .stdin(if plan.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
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
    let started = Instant::now();
    let pgid = child.id();
    eprintln!(
        "awrap: started harness `{}` (pid {})",
        config.harness.name(),
        pgid.map_or_else(|| "?".to_string(), |p| p.to_string())
    );
    let mut drain = OutputDrain::default();
    if let Some(stdout) = child.stdout.take() {
        drain.forward(stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        drain.forward(stderr);
    }
    if let (Some(mut stdin), Some(bytes)) = (child.stdin.take(), plan.stdin.clone()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(&bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    let (inbound_tx, mut inbound_rx) = mpsc::channel::<Inbound>(16);
    let accept_task = tokio::spawn(accept_loop(listener, token.clone(), inbound_tx));
    let (check_tx, mut check_rx) = mpsc::channel::<(ConnId, CheckOutcome)>(4);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let check_ctx = CheckContext {
        run_dir: workspace.run_dir.clone(),
        patch: workspace.patch.clone(),
        content_gate_cwd: workspace.harness_cwd.clone(),
        gates: config.gates.clone(),
        kill_grace: config.kill_grace,
    };
    let mut check_tasks: Vec<JoinHandle<()>> = Vec::new();
    let mut pending: HashMap<ConnId, oneshot::Sender<Response>> = HashMap::new();
    let mut next_conn: ConnId = 0;
    let mut state = State::new(config.mode, config.budget);
    let hard_deadline = started + config.budget.hard_timeout();
    let mut accept_deadline: Option<Instant> = None;
    let mut harness_running = true;
    let mut killed_status = None;

    let termination: Termination = loop {
        let event = tokio::select! {
            Some(inbound) = inbound_rx.recv() => {
                next_conn += 1;
                pending.insert(next_conn, inbound.reply);
                match inbound.request {
                    Request::Submit(submission) => Event::Submit { conn: next_conn, submission },
                    Request::Status => Event::Status { conn: next_conn, elapsed: started.elapsed() },
                }
            }
            status = child.wait(), if harness_running => {
                harness_running = false;
                let code = status.ok().and_then(exit_code);
                eprintln!(
                    "awrap: harness exited{}",
                    code.map_or_else(String::new, |c| format!(" with code {c}"))
                );
                Event::HarnessExited { code }
            }
            Some((conn, outcome)) = check_rx.recv() => Event::Checked {
                conn,
                outcome,
                elapsed: started.elapsed(),
            },
            _ = sleep_until(hard_deadline) => {
                eprintln!("awrap: hard timeout reached");
                Event::HardTimeout
            }
            _ = sleep_until(accept_deadline.unwrap_or(hard_deadline)), if accept_deadline.is_some() => {
                Event::AcceptGraceExpired
            }
            sig = signals.recv() => Event::Signal(sig),
        };
        let (next, effects) = transition(state, event);
        state = next;
        let mut stop = None;
        for effect in effects {
            match effect {
                Effect::Reply { conn, response } => {
                    log_reply(&response);
                    if let Some(reply) = pending.remove(&conn) {
                        let _ = reply.send(response);
                    }
                }
                Effect::Check {
                    conn,
                    seq,
                    submission,
                } => {
                    let ctx = check_ctx.clone();
                    let results = check_tx.clone();
                    let cancel = cancel_rx.clone();
                    check_tasks.push(tokio::spawn(async move {
                        let outcome = check_submission(ctx, seq, submission, cancel).await;
                        let _ = results.send((conn, outcome)).await;
                    }));
                }
                Effect::StartAcceptGrace => {
                    accept_deadline = Some(Instant::now() + config.kill_grace);
                }
                Effect::Stop(termination) => stop = Some(termination),
            }
        }
        if let Some(termination) = stop {
            break termination;
        }
    };

    // Shut down: stop gates, the harness group, and the control socket.
    let _ = cancel_tx.send(true);
    accept_task.abort();
    drop(pending);
    if let Some(pgid) = pgid {
        let status = terminate_group(&mut child, pgid, config.kill_grace).await;
        if harness_running {
            killed_status = status.and_then(exit_code);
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

    let end = started.elapsed();
    report.attempts = state.attempts().to_vec();
    report.harness_exit_code = state.harness_exit_code().or(killed_status);
    report.soft_budget_reached = state.final_soft_budget_reached(end);

    Ok(match termination {
        Termination::Accepted { candidate, .. } => {
            match delivery::deliver(&config.output, &candidate) {
                Ok(()) => StopCause::Accepted,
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
    fn socket_path_stays_short() {
        let (path, _) = socket_path(Path::new("/w/.tmp/awrap-abc"), "abc");
        assert!(path.as_os_str().len() < MAX_SOCKET_PATH);
        let long_dir = PathBuf::from("/").join("x".repeat(120));
        let (path, outside) = socket_path(&long_dir, "abc");
        assert!(outside);
        assert!(path.as_os_str().len() < MAX_SOCKET_PATH);
    }
}
