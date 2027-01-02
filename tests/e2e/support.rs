//! Helpers shared by the end-to-end tests.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

pub const TIMEOUT: Duration = Duration::from_secs(60);

/// Shell functions every fixture script starts with. They speak the pi RPC
/// protocol: `await <type>` waits for the next command of that type (and
/// answers `get_state` on the way), leaving the raw line in `$line`.
pub const PRELUDE: &str = r#"set -u
SESSION_ID=fx-session
SESSION_FILE="$FIXTURE_OUT/session.jsonl"
emit() { printf '%s\n' "$1"; }
await() {
  while IFS= read -r line; do
    case "$line" in
      *'"type":"get_state"'*)
        emit '{"id":"awrap-0","type":"response","command":"get_state","success":true,"data":{"sessionId":"'"$SESSION_ID"'","sessionFile":"'"$SESSION_FILE"'","model":{"provider":"fixture","id":"scripted"}}}' ;;
      *"\"type\":\"$1\""*) return 0 ;;
    esac
  done
  return 1
}
turn_start() { emit '{"type":"agent_start"}'; }
settle() { emit '{"type":"agent_settled","aborted":false}'; }
"#;

/// A scratch directory under `<crate>/.tmp`, removed on drop.
pub struct Scratch {
    pub dir: PathBuf,
}

impl Scratch {
    pub fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// A fixture script: the prelude followed by `body`.
    pub fn script(&self, body: &str) -> PathBuf {
        let path = self.path("fixture.sh");
        fs::write(&path, format!("{PRELUDE}{body}\n")).unwrap();
        path
    }

    /// An executable file.
    pub fn executable(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub struct Outcome {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub elapsed: Duration,
}

impl Outcome {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// `awrap run` with test defaults, running in the scratch directory.
pub fn awrap_raw(scratch: &Scratch) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_awrap"));
    command
        .arg("run")
        .arg("--kill-grace")
        .arg("300ms")
        .env("FIXTURE_OUT", &scratch.dir)
        .env_remove("AWRAP_FIXTURE_SCRIPT")
        .env_remove("AWRAP_PI_BIN")
        .env_remove("AWRAP_CODEX_BIN")
        .env_remove("AWRAP_AGY_BIN")
        .current_dir(&scratch.dir);
    command
}

/// `awrap run` with the fixture harness and no prompt.
pub fn awrap_fixture(scratch: &Scratch, script: &Path) -> Command {
    let mut command = awrap_raw(scratch);
    command
        .arg("--harness")
        .arg("fixture")
        .arg("--fixture-script")
        .arg(script);
    command
}

/// `awrap run` with the fixture harness, a prompt, and `extra` flags.
pub fn awrap(scratch: &Scratch, script: &Path, extra: &[&str]) -> Command {
    let mut command = awrap_fixture(scratch, script);
    command
        .arg("--prompt")
        .arg("Produce the artifact.")
        .args(extra);
    command
}

/// Run to completion with stdin from /dev/null.
pub fn run(command: Command, timeout: Duration) -> Outcome {
    run_with_stdin(command, None, timeout)
}

/// Run to completion, feeding `input` to stdin when given.
pub fn run_with_stdin(mut command: Command, input: Option<&[u8]>, timeout: Duration) -> Outcome {
    let started = Instant::now();
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        stdin.write_all(input).unwrap();
    }
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        buf
    });
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("awrap did not finish within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let elapsed = started.elapsed();
    let outcome = Outcome {
        code: status.code(),
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
        elapsed,
    };
    eprintln!("--- awrap stderr ---\n{}", outcome.stderr);
    outcome
}

pub fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// A process is gone when its /proc entry is missing or it is a zombie.
pub fn process_gone(pid: &str) -> bool {
    match fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
    }
}

/// Wait up to five seconds for a process to disappear.
pub fn assert_gone(what: &str, pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !process_gone(pid) {
        assert!(Instant::now() < deadline, "{what} {pid} survived");
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=awrap-test",
            "-c",
            "user.email=awrap-test@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn init_repo(scratch: &Scratch) -> PathBuf {
    let repo = scratch.path("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    repo
}

pub fn dir_entries(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}
