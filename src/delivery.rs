//! Delivering artifacts: atomic file writes, stdout, git worktrees and patches,
//! and the run trace.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Serialize;

use crate::config::OutputTarget;
use crate::protocol::random_hex;
use crate::state::{AttemptRecord, StopCause};

/// Write `bytes` to `path` atomically: a new temporary file in the same
/// directory, `fsync`, then `rename` over the target. The temporary file is
/// removed on any failure, so the target is either untouched or complete.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "output path has no file name")
    })?;
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let tmp = dir.join(format!(
        ".{}.awrap-{}.tmp",
        file_name.to_string_lossy(),
        random_hex(6)?
    ));
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        // Persist the rename itself; not every filesystem supports this.
        if let Ok(dir) = fs::File::open(&dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Copy the accepted candidate to its destination.
pub fn deliver(target: &OutputTarget, candidate: &Path) -> io::Result<()> {
    let bytes = fs::read(candidate)?;
    match target {
        OutputTarget::Stdout => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(&bytes)?;
            stdout.flush()
        }
        OutputTarget::File(path) => atomic_write(path, &bytes),
    }
}

/// Run git and return stdout, or an error carrying git's stderr.
pub fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Top-level directory of the git repository containing `dir`.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    let out = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let text = String::from_utf8(out).ok()?;
    let trimmed = text.trim_end_matches(['\n', '\r']);
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Create a detached worktree of `HEAD` at `worktree`.
pub fn add_worktree(repo: &Path, worktree: &Path) -> Result<(), String> {
    let path = worktree.to_string_lossy();
    git(
        repo,
        &["worktree", "add", "--quiet", "--detach", &path, "HEAD"],
    )
    .map(|_| ())
}

/// Remove a worktree created by [`add_worktree`], tolerating partial state.
pub fn remove_worktree(repo: &Path, worktree: &Path) -> Result<(), String> {
    let path = worktree.to_string_lossy();
    let removed = git(repo, &["worktree", "remove", "--force", &path]).map(|_| ());
    if worktree.exists() {
        let _ = fs::remove_dir_all(worktree);
    }
    let _ = git(repo, &["worktree", "prune"]);
    removed
}

/// The working tree's changes against `HEAD`, new untracked (non-ignored)
/// files included, as a binary-safe patch. `exclude` (relative to `tree`)
/// is left out, for a run directory that sits inside the tree.
pub fn export_patch(tree: &Path, exclude: Option<&Path>) -> Result<Vec<u8>, String> {
    let exclude = exclude.map(|p| format!(":(exclude){}", p.to_string_lossy()));
    let mut add = vec!["add", "--intent-to-add", "--", "."];
    let mut diff = vec![
        "diff",
        "HEAD",
        "--binary",
        "--no-color",
        "--no-ext-diff",
        "--",
        ".",
    ];
    if let Some(pattern) = exclude.as_deref() {
        add.push(pattern);
        diff.push(pattern);
    }
    git(tree, &add)?;
    git(tree, &diff)
}

/// Structured record of one run, written with `--trace`.
#[derive(Debug, Clone, Serialize)]
pub struct Trace {
    pub run_id: String,
    pub harness: String,
    pub model: Option<String>,
    pub mode: String,
    pub duration_ms: u64,
    pub stop_cause: StopCause,
    pub exit_code: i32,
    pub soft_budget_reached: bool,
    pub harness_exit_code: Option<i32>,
    pub attempts: Vec<AttemptRecord>,
}

pub fn write_trace(path: &Path, trace: &Trace) -> io::Result<()> {
    let mut json = serde_json::to_vec_pretty(trace).map_err(io::Error::other)?;
    json.push(b'\n');
    atomic_write(path, &json)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".tmp")
            .join(format!("unit-delivery-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let dir = scratch("replace");
        let target = dir.join("out.txt");
        fs::write(&target, "old").unwrap();
        atomic_write(&target, b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn atomic_write_failure_keeps_target() {
        let dir = scratch("fail");
        let target = dir.join("missing-dir").join("out.txt");
        assert!(atomic_write(&target, b"x").is_err());
        assert!(!target.exists());
        // A directory in the way of the rename: the old target stays.
        let blocked = dir.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("keep"), "keep").unwrap();
        assert!(atomic_write(&blocked, b"x").is_err());
        assert_eq!(fs::read_to_string(blocked.join("keep")).unwrap(), "keep");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
