//! Patch mode: the artifact is a git diff, checked in a clean verify tree.

use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::support::*;

#[test]
fn isolated_worktree_keeps_commits_and_retries_empty_turns() {
    let scratch = Scratch::new("patch");
    let repo = init_repo(&scratch);
    let script = scratch.script(
        r#"await prompt || exit 9
pwd > "$FIXTURE_OUT/harness-cwd.txt"
settle
await prompt || exit 6
printf '%s\n' "$line" > "$FIXTURE_OUT/feedback.json"
printf 'two\n' >> a.txt
git -c user.name=agent -c user.email=agent@example.com commit --quiet -am step1
printf 'new\n' > b.txt
settle
await prompt
exit 0"#,
    );
    let mut command = awrap(
        &scratch,
        &script,
        &[
            "--mode",
            "patch",
            "--gate",
            "applied",
            "grep -q two a.txt && test -f b.txt && grep -q b.txt \"$AWRAP_CANDIDATE\" && pwd | grep -q /verify-",
        ],
    );
    command.current_dir(&repo);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("+two"), "{patch}");
    assert!(patch.contains("b.txt"), "{patch}");

    let feedback = read_json(&scratch.path("feedback.json"));
    assert!(
        feedback["message"]
            .as_str()
            .unwrap()
            .contains("no changes relative to the starting point")
    );
    let harness_cwd = fs::read_to_string(scratch.path("harness-cwd.txt")).unwrap();
    assert!(harness_cwd.trim().ends_with("/wt"), "{harness_cwd}");

    // The main tree is untouched and every temporary worktree is gone.
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "one\n");
    assert_eq!(dir_entries(&repo.join(".tmp")), 0);

    let patch_file = scratch.path("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    git(&repo, &["apply", "--check", patch_file.to_str().unwrap()]);
}

#[test]
fn in_place_leaves_index_and_unrelated_files_alone() {
    let scratch = Scratch::new("inplace");
    let repo = init_repo(&scratch);
    fs::write(repo.join("notes.txt"), "private notes\n").unwrap();
    let stage_before = git(&repo, &["ls-files", "--stage"]);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "?? notes.txt\n");

    let script = scratch
        .script("await prompt || exit 9\nprintf 'two\\n' >> a.txt\nsettle\nawait prompt\nexit 0");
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
fn sigterm_cleans_up_and_exits_143() {
    let scratch = Scratch::new("sigterm");
    let repo = init_repo(&scratch);
    let script = scratch.script(
        r#"await prompt || exit 9
touch "$FIXTURE_OUT/started"
sleep 300"#,
    );
    let mut command = awrap(&scratch, &script, &["--mode", "patch"]);
    command
        .current_dir(&repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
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
    assert_eq!(
        dir_entries(&repo.join(".git").join("worktrees")),
        0,
        "stale .git/worktrees entries"
    );
    assert_eq!(dir_entries(&repo.join(".tmp")), 0);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn patch_export_ignores_diff_noprefix_config() {
    let scratch = Scratch::new("noprefix");
    let repo = init_repo(&scratch);
    let script = scratch
        .script("await prompt || exit 9\nprintf 'two\\n' >> a.txt\nsettle\nawait prompt\nexit 0");
    let mut command = awrap(&scratch, &script, &["--mode", "patch"]);
    command
        .current_dir(&repo)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "diff.noprefix")
        .env("GIT_CONFIG_VALUE_0", "true");
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("diff --git a/a.txt b/a.txt"), "{patch}");
    assert!(patch.contains("+two"), "{patch}");
}

#[test]
fn in_place_excludes_unignored_events_inside_repo() {
    let scratch = Scratch::new("inplace-events");
    let repo = init_repo(&scratch);
    let script = scratch
        .script("await prompt || exit 9\nprintf 'two\\n' >> a.txt\nsettle\nawait prompt\nexit 0");
    let mut command = awrap(
        &scratch,
        &script,
        &[
            "--mode",
            "patch",
            "--isolate",
            "none",
            "--events",
            "awrap-events.jsonl",
        ],
    );
    command.current_dir(&repo);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    let patch = outcome.stdout_text();
    assert!(patch.contains("+two"), "{patch}");
    assert!(!patch.contains("awrap-events.jsonl"), "{patch}");
    assert!(repo.join("awrap-events.jsonl").exists());
}

#[test]
fn relative_fixture_script_works_in_patch_worktree_mode() {
    let scratch = Scratch::new("rel-fixture");
    let repo = init_repo(&scratch);
    let script_path = repo.join("rel-fixture.sh");
    fs::write(
        &script_path,
        format!("{PRELUDE}await prompt || exit 9\nprintf 'rel\\n' >> a.txt\nsettle\nawait prompt\nexit 0\n"),
    )
    .unwrap();
    let mut command = awrap_raw(&scratch);
    command.current_dir(&repo).args([
        "--harness",
        "fixture",
        "--fixture-script",
        "rel-fixture.sh",
        "--mode",
        "patch",
        "--prompt",
        "edit",
        "--gate",
        "diff-head",
        "git diff HEAD | grep -q '+rel'",
    ]);
    let outcome = run(command, TIMEOUT);
    assert_eq!(outcome.code, Some(0));
    assert!(outcome.stdout_text().contains("+rel"));
}

#[test]
fn sigterm_during_gate_kills_gate_group_and_cleans_verify_worktree() {
    let scratch = Scratch::new("sigterm-gate");
    let repo = init_repo(&scratch);
    let script = scratch
        .script("await prompt || exit 9\nprintf 'two\\n' >> a.txt\nsettle\nawait prompt\nexit 0");
    let gate_cmd = format!(
        "echo $$ > \"{}/gate.pid\"; sleep 300 & echo $! > \"{}/gate-child.pid\"; wait",
        scratch.dir.display(),
        scratch.dir.display()
    );
    let mut command = awrap(
        &scratch,
        &script,
        &["--mode", "patch", "--gate", "slow", &gate_cmd],
    );
    command
        .current_dir(&repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    while !scratch.path("gate-child.pid").exists() {
        assert!(started.elapsed() < TIMEOUT, "gate never started");
        thread::sleep(Duration::from_millis(20));
    }
    let gate_pid = fs::read_to_string(scratch.path("gate.pid")).unwrap();
    let gate_child_pid = fs::read_to_string(scratch.path("gate-child.pid")).unwrap();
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
    assert_gone("gate", &gate_pid);
    assert_gone("gate child", &gate_child_pid);
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(dir_entries(&repo.join(".git").join("worktrees")), 0);
    assert_eq!(dir_entries(&repo.join(".tmp")), 0);
}
