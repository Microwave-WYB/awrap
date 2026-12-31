//! End-to-end tests that run the real `awrap` binary with the fixture harness.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// A scratch directory under `<crate>/.tmp`, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn script(&self, body: &str) -> PathBuf {
        let path = self.path("fixture.sh");
        fs::write(&path, format!("set -u\n{body}\n")).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    elapsed: Duration,
}

impl Outcome {
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

fn awrap(scratch: &Scratch, script: &Path, extra: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_awrap"));
    command
        .arg("run")
        .arg("--harness")
        .arg("fixture")
        .arg("--fixture-script")
        .arg(script)
        .arg("--prompt")
        .arg("Produce the artifact.")
        .arg("--kill-grace")
        .arg("300ms")
        .args(extra)
        .env("FIXTURE_OUT", &scratch.dir)
        .env_remove("AWRAP_SOCKET")
        .env_remove("AWRAP_TOKEN")
        .current_dir(&scratch.dir);
    command
}

fn run(mut command: Command, timeout: Duration) -> Outcome {
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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

const TIMEOUT: Duration = Duration::from_secs(60);

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// A process is gone when its /proc entry is missing or it is a zombie.
fn process_gone(pid: &str) -> bool {
    match fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state == "Z" || state == "X"),
    }
}

#[test]
fn mcp_submit_delivers_to_clean_stdout() {
    let scratch = Scratch::new("mcp");
    let script = scratch.script(
        r#"grep -q mcp-server "$AWRAP_MCP_CONFIG" || exit 9
echo "fixture: speaking MCP"
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"submit","arguments":{"content":"hello from mcp\n"}}}' \
  | "$AWRAP_BIN" internal mcp-server --socket "$AWRAP_SOCKET" --mode content > "$FIXTURE_OUT/mcp.log"
grep -q ACCEPTED "$FIXTURE_OUT/mcp.log" || exit 8"#,
    );
    let log = scratch.path("fixture.log");
    let mut command = awrap(
        &scratch,
        &script,
        &["--gate", "nonempty", "test -s \"$AWRAP_CANDIDATE\""],
    );
    command.env("AWRAP_FIXTURE_LOG", &log);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "hello from mcp\n");
    assert!(outcome.stderr.contains("fixture: speaking MCP"));

    let mcp_log = fs::read_to_string(scratch.path("mcp.log")).unwrap();
    let replies: Vec<Value> = mcp_log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 3, "{mcp_log}");
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "awrap");
    let tools: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["submit", "budget_status"]);
    assert_eq!(replies[2]["result"]["isError"], false);
    assert!(fs::read_to_string(&log).unwrap().starts_with("launch: sh "));
}

#[test]
fn cli_submit_delivers_to_clean_stdout() {
    let scratch = Scratch::new("cli");
    let script = scratch.script(
        r#"echo "fixture says hi"
echo "fixture stderr" >&2
test "$(cat "$AWRAP_PROMPT_FILE")" = "Produce the artifact." || exit 9
awrap submit --content "hello cli""#,
    );
    let outcome = run(awrap(&scratch, &script, &[]), TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "hello cli");
    assert!(outcome.stderr.contains("fixture says hi"));
    assert!(outcome.stderr.contains("fixture stderr"));
    assert!(outcome.stderr.contains("ACCEPTED"));
}

#[test]
fn gate_failure_feedback_drives_retry() {
    let scratch = Scratch::new("retry");
    let script = scratch.script(
        r#"if awrap submit --content broken 2> "$FIXTURE_OUT/feedback.txt"; then exit 7; fi
grep -q "candidate must contain: fixed" "$FIXTURE_OUT/feedback.txt" || exit 6
awrap submit --content "fixed version""#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "needs-fixed",
                "grep -q fixed \"$AWRAP_CANDIDATE\" || { echo 'candidate must contain: fixed' >&2; exit 1; }",
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "fixed version");
    let feedback = fs::read_to_string(scratch.path("feedback.txt")).unwrap();
    assert!(feedback.contains("REJECTED: attempt 1 gate `needs-fixed` failed with exit code 1"));
    assert!(feedback.contains("Attempts remaining: 2"));

    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "accepted");
    assert_eq!(trace["exit_code"], 0);
    assert_eq!(trace["harness"], "fixture");
    assert_eq!(trace["mode"], "content");
    let attempts = trace["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["accepted"], false);
    assert_eq!(attempts[0]["gates"][0]["name"], "needs-fixed");
    assert_eq!(attempts[0]["gates"][0]["exit_code"], 1);
    assert!(
        attempts[0]["gates"][0]["output"]
            .as_str()
            .unwrap()
            .contains("candidate must contain: fixed")
    );
    assert_eq!(attempts[1]["accepted"], true);
    assert_eq!(attempts[1]["gates"][0]["exit_code"], 0);
}

#[test]
fn exhausted_attempts_exit_3_with_no_output() {
    let scratch = Scratch::new("exhausted");
    let script = scratch.script(
        r#"awrap submit --content one || true
awrap submit --content two || true
sleep 30"#,
    );
    let out = scratch.path("out.txt");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "never",
                "false",
                "--max-attempts",
                "2",
                "--out",
                out.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(3));
    assert!(outcome.stdout.is_empty());
    assert!(!out.exists());
    assert!(outcome.elapsed < Duration::from_secs(20));
}

#[test]
fn exit_without_submission_is_exit_4() {
    let scratch = Scratch::new("nosubmit");
    let script = scratch.script("echo 'all done, honest'\nexit 0");
    let out = scratch.path("out.txt");
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--out",
                out.to_str().unwrap(),
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(4));
    assert!(outcome.stdout.is_empty());
    assert!(!out.exists());
    let trace = read_json(&trace);
    assert_eq!(trace["stop_cause"]["kind"], "no_submission");
    assert_eq!(trace["harness_exit_code"], 0);
    assert_eq!(trace["exit_code"], 4);
}

#[test]
fn soft_budget_notice_after_soft_timeout() {
    let scratch = Scratch::new("soft");
    let script = scratch.script(
        r#"awrap status > "$FIXTURE_OUT/early.txt"
sleep 2.5
awrap submit --content x 2> "$FIXTURE_OUT/feedback.txt"
awrap status > "$FIXTURE_OUT/status.txt"
exit 0"#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "never",
                "false",
                "--max-attempts",
                "5",
                "--soft-timeout",
                "2s",
                "--hard-timeout",
                "30s",
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(4));
    let early = fs::read_to_string(scratch.path("early.txt")).unwrap();
    assert!(
        early.contains("attempts: 0 used, 5 remaining of 5"),
        "{early}"
    );
    assert!(!early.contains("[SOFT BUDGET]"), "{early}");
    let feedback = fs::read_to_string(scratch.path("feedback.txt")).unwrap();
    assert!(feedback.contains("REJECTED"), "{feedback}");
    assert!(feedback.contains("[SOFT BUDGET]"), "{feedback}");
    let status = fs::read_to_string(scratch.path("status.txt")).unwrap();
    assert!(status.contains("[SOFT BUDGET]"), "{status}");
    assert!(
        status.contains("attempts: 1 used, 4 remaining of 5"),
        "{status}"
    );
    assert_eq!(read_json(&trace)["soft_budget_reached"], true);
}

#[test]
fn hard_timeout_kills_child_and_grandchild() {
    let scratch = Scratch::new("hard");
    let script = scratch.script(
        r#"sleep 300 &
echo $! > "$FIXTURE_OUT/grandchild.pid"
echo $$ > "$FIXTURE_OUT/child.pid"
sleep 300"#,
    );
    let outcome = run(awrap(&scratch, &script, &["--hard-timeout", "1s"]), TIMEOUT);
    assert_eq!(outcome.code, Some(124));
    assert!(outcome.stdout.is_empty());
    assert!(
        outcome.elapsed < Duration::from_secs(15),
        "{:?}",
        outcome.elapsed
    );
    let child = fs::read_to_string(scratch.path("child.pid")).unwrap();
    let grandchild = fs::read_to_string(scratch.path("grandchild.pid")).unwrap();
    assert!(process_gone(&child), "child {child} still running");
    assert!(
        process_gone(&grandchild),
        "grandchild {grandchild} still running"
    );
}

#[test]
fn out_file_is_replaced_atomically_and_kept_on_failure() {
    let scratch = Scratch::new("atomic");
    let out_dir = scratch.path("outdir");
    fs::create_dir_all(&out_dir).unwrap();
    let out = out_dir.join("result.txt");
    fs::write(&out, "old").unwrap();

    let script = scratch.script("awrap submit --content 'new content'");
    let outcome = run(
        awrap(&scratch, &script, &["--out", out.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert!(outcome.stdout.is_empty());
    assert_eq!(fs::read_to_string(&out).unwrap(), "new content");
    let entries: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["result.txt"]);

    let script = scratch.script("exit 0");
    let outcome = run(
        awrap(&scratch, &script, &["--out", out.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(4));
    assert_eq!(fs::read_to_string(&out).unwrap(), "new content");
}

fn git(dir: &Path, args: &[&str]) -> String {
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

#[test]
fn patch_mode_exports_clean_patch_from_isolated_worktree() {
    let scratch = Scratch::new("patch");
    let repo = scratch.path("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);

    let script = scratch.script(
        r#"pwd > "$FIXTURE_OUT/harness-cwd.txt"
printf 'two\n' >> a.txt
printf 'new\n' > b.txt
awrap submit --summary "add b""#,
    );
    let mut command = awrap(
        &scratch,
        &script,
        &[
            "--mode",
            "patch",
            "--gate",
            "has-new-file",
            "grep -q 'b.txt' \"$AWRAP_CANDIDATE\" && test -f b.txt && pwd | grep -q '/verify-'",
        ],
    );
    command.current_dir(&repo);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("+two"), "{patch}");
    assert!(patch.contains("b.txt"), "{patch}");

    let harness_cwd = fs::read_to_string(scratch.path("harness-cwd.txt")).unwrap();
    assert!(harness_cwd.trim().ends_with("/wt"), "{harness_cwd}");

    // The main tree is untouched and the worktree is gone.
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
    let leftovers = fs::read_dir(repo.join(".tmp"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0);

    let patch_file = scratch.path("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    git(&repo, &["apply", "--check", patch_file.to_str().unwrap()]);
}

fn init_repo(scratch: &Scratch) -> PathBuf {
    let repo = scratch.path("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    repo
}

#[test]
fn patch_mode_in_place_leaves_index_and_unrelated_files_alone() {
    let scratch = Scratch::new("inplace");
    let repo = init_repo(&scratch);
    fs::write(repo.join("notes.txt"), "private notes\n").unwrap();
    let status_before = git(&repo, &["status", "--porcelain"]);
    let stage_before = git(&repo, &["ls-files", "--stage"]);
    assert_eq!(status_before, "?? notes.txt\n");

    let script = scratch.script("printf 'two\\n' >> a.txt\nawrap submit");
    let mut command = awrap(
        &scratch,
        &script,
        &[
            "--mode",
            "patch",
            "--isolate",
            "none",
            "--gate",
            "a",
            "true",
        ],
    );
    command.current_dir(&repo);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("+two"), "{patch}");
    assert!(!patch.contains("notes.txt"), "{patch}");
    assert!(!patch.contains(".tmp"), "{patch}");
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "one\ntwo\n"
    );

    // Only the agent's edit shows up; the index is exactly as before.
    assert_eq!(
        git(&repo, &["status", "--porcelain"]),
        " M a.txt\n?? notes.txt\n"
    );
    assert_eq!(git(&repo, &["ls-files", "--stage"]), stage_before);
    assert_eq!(git(&repo, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    git(&repo, &["stash"]);
}

#[test]
fn patch_mode_keeps_changes_the_agent_committed() {
    let scratch = Scratch::new("commit");
    let repo = init_repo(&scratch);
    let script = scratch.script(
        r#"printf 'two\n' >> a.txt
git -c user.name=agent -c user.email=agent@example.com commit --quiet -am step1
printf 'new\n' > b.txt
awrap submit"#,
    );
    let mut command = awrap(
        &scratch,
        &script,
        &[
            "--mode",
            "patch",
            "--gate",
            "both",
            "grep -q two a.txt && test -f b.txt",
        ],
    );
    command.current_dir(&repo);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("+two"), "{patch}");
    assert!(patch.contains("b.txt"), "{patch}");
    let patch_file = scratch.path("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    git(&repo, &["apply", "--check", patch_file.to_str().unwrap()]);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn sigterm_in_patch_mode_cleans_up_and_exits_143() {
    let scratch = Scratch::new("sigterm");
    let repo = init_repo(&scratch);
    let script = scratch.script(
        r#"touch "$FIXTURE_OUT/started"
sleep 300"#,
    );
    let mut command = awrap(&scratch, &script, &["--mode", "patch"]);
    command
        .current_dir(&repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    while !scratch.path("started").exists() {
        assert!(started.elapsed() < TIMEOUT, "fixture never started");
        thread::sleep(Duration::from_millis(20));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(143));
    assert!(stdout.is_empty());
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    let worktrees = repo.join(".git").join("worktrees");
    assert!(
        !worktrees.exists() || fs::read_dir(&worktrees).unwrap().count() == 0,
        "stale .git/worktrees entries"
    );
    let leftovers = fs::read_dir(repo.join(".tmp"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn detached_descendants_are_killed() {
    let scratch = Scratch::new("setsid");
    let script = scratch.script(
        r#"setsid sh -c 'echo $$ > "$FIXTURE_OUT/detached.pid"; exec sleep 300' > /dev/null 2>&1 < /dev/null &
while [ ! -s "$FIXTURE_OUT/detached.pid" ]; do sleep 0.05; done
awrap submit --content done"#,
    );
    let outcome = run(awrap(&scratch, &script, &[]), TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "done");
    let pid = fs::read_to_string(scratch.path("detached.pid")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !process_gone(&pid) {
        assert!(Instant::now() < deadline, "detached process {pid} survived");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mcp_rejection_feedback_drives_fix() {
    let scratch = Scratch::new("mcp-retry");
    let script = scratch.script(
        r#"session() {
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"0"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"submit\",\"arguments\":{\"content\":\"$1\"}}}" \
    | awrap internal mcp-server --socket "$AWRAP_SOCKET" --mode content
}
session broken > "$FIXTURE_OUT/first.log"
grep -q '"isError":true' "$FIXTURE_OUT/first.log" || exit 7
grep -q 'candidate must contain: fixed' "$FIXTURE_OUT/first.log" || exit 6
session "fixed version" > "$FIXTURE_OUT/second.log"
grep -q '"isError":false' "$FIXTURE_OUT/second.log" || exit 5"#,
    );
    let trace = scratch.path("trace.json");
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &[
                "--gate",
                "needs-fixed",
                "grep -q fixed \"$AWRAP_CANDIDATE\" || { echo 'candidate must contain: fixed' >&2; exit 1; }",
                "--trace",
                trace.to_str().unwrap(),
            ],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "fixed version");
    let first = fs::read_to_string(scratch.path("first.log")).unwrap();
    assert!(first.contains("REJECTED: attempt 1"), "{first}");
    let trace = read_json(&trace);
    assert_eq!(trace["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(trace["soft_budget_reached"], false);
}

#[test]
fn skip_unless_controls_whether_harness_runs() {
    let scratch = Scratch::new("skip");
    let script = scratch.script(
        r#"touch "$FIXTURE_OUT/ran"
awrap submit --content ran"#,
    );
    let outcome = run(
        awrap(
            &scratch,
            &script,
            &["--skip-unless", "echo checking; false"],
        ),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert!(outcome.stdout.is_empty());
    assert!(!scratch.path("ran").exists());
    assert!(outcome.stderr.contains("checking"));

    let outcome = run(
        awrap(&scratch, &script, &["--skip-unless", "true"]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stdout_text(), "ran");
    assert!(scratch.path("ran").exists());
}

#[test]
fn validation_errors_exit_2() {
    let scratch = Scratch::new("validation");
    let script = scratch.script("exit 0");
    let outcome = run(
        awrap(&scratch, &script, &["--isolate", "worktree"]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stdout.is_empty());

    let spec = scratch.path("spec.yaml");
    fs::write(&spec, "harness: fixture\nimage: debian\n").unwrap();
    let outcome = run(
        awrap(&scratch, &script, &["--spec", spec.to_str().unwrap()]),
        TIMEOUT,
    );
    assert_eq!(outcome.code, Some(2));
    assert!(outcome.stderr.contains("unknown field"));
}

#[test]
fn submit_outside_a_run_fails() {
    let output = Command::new(env!("CARGO_BIN_EXE_awrap"))
        .args(["submit", "--content", "x"])
        .env_remove("AWRAP_SOCKET")
        .env_remove("AWRAP_TOKEN")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("AWRAP_SOCKET"));
}
