//! Delivering artifacts: atomic file writes, stdout, git worktrees and patches,
//! and the run trace.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Serialize;

use crate::config::OutputTarget;
use crate::state::{AttemptRecord, StopCause};

/// `bytes` random bytes from `/dev/urandom`, hex encoded.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buffer = vec![0u8; bytes];
    fs::File::open("/dev/urandom")?.read_exact(&mut buffer)?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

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

/// Run git in `dir` and return stdout, or an error carrying git's stderr.
///
/// Inherited `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` are removed so
/// git operates on `dir` even when awrap runs from a git hook. `index`
/// selects a private index file.
pub fn git_with_index(dir: &Path, index: Option<&Path>, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(dir).args(args).stdin(Stdio::null());
    for key in crate::harness::GIT_REDIRECT_VARS {
        command.env_remove(key);
    }
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command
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

pub fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_with_index(dir, None, args)
}

fn git_line(dir: &Path, index: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let out = git_with_index(dir, index, args)?;
    let text =
        String::from_utf8(out).map_err(|_| format!("git {} printed non-UTF-8", args.join(" ")))?;
    let line = text.trim_end_matches(['\n', '\r']).to_string();
    if line.is_empty() {
        Err(format!("git {} printed nothing", args.join(" ")))
    } else {
        Ok(line)
    }
}

/// Top-level directory of the git repository containing `dir`.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    git_line(dir, None, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(PathBuf::from)
}

/// The commit `HEAD` points at.
pub fn head_rev(repo: &Path) -> Result<String, String> {
    git_line(repo, None, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|e| format!("patch mode needs a commit to start from: {e}"))
}

/// Create a detached worktree of `rev` at `worktree`.
pub fn add_worktree(repo: &Path, worktree: &Path, rev: &str) -> Result<(), String> {
    let path = worktree.to_string_lossy();
    git(
        repo,
        &["worktree", "add", "--quiet", "--detach", &path, rev],
    )
    .map(|_| ())
}

/// Remove a worktree, tolerating partial state.
pub fn remove_worktree(repo: &Path, worktree: &Path) -> Result<(), String> {
    let path = worktree.to_string_lossy();
    let removed = git(repo, &["worktree", "remove", "--force", &path]).map(|_| ());
    if worktree.exists() {
        let _ = fs::remove_dir_all(worktree);
    }
    let _ = git(repo, &["worktree", "prune"]);
    removed
}

fn exclude_patterns(excludes: &[PathBuf]) -> Vec<String> {
    excludes
        .iter()
        .map(|p| format!(":(exclude){}", p.to_string_lossy()))
        .collect()
}

/// What a patch is measured against: a commit (worktree isolation) or a tree
/// object snapshot (in-place isolation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchBase {
    Commit(String),
    Tree(String),
}

impl PatchBase {
    pub fn rev(&self) -> &str {
        match self {
            PatchBase::Commit(rev) | PatchBase::Tree(rev) => rev,
        }
    }
}

/// Record the current state of `repo`'s working tree, untracked
/// (non-ignored) files included, as a tree object. Uses the private index
/// `index`, seeded from the real one, so the repository's own index is never
/// written.
pub fn snapshot_tree(repo: &Path, index: &Path, excludes: &[PathBuf]) -> Result<String, String> {
    let real = PathBuf::from(git_line(repo, None, &["rev-parse", "--git-path", "index"])?);
    let real = if real.is_absolute() {
        real
    } else {
        repo.join(real)
    };
    if real.is_file() {
        fs::copy(&real, index).map_err(|e| format!("cannot copy the git index: {e}"))?;
    }
    let patterns = exclude_patterns(excludes);
    let mut add = vec!["add", "--all", "--", "."];
    for pattern in &patterns {
        add.push(pattern.as_str());
    }
    git_with_index(repo, Some(index), &add)?;
    git_line(repo, Some(index), &["write-tree"])
}

/// The changes in `tree` relative to `base` (a commit or tree), new
/// untracked (non-ignored) files included, as a binary-safe patch. Uses the
/// private index `index`, rebuilt from `base`, so commits the agent made
/// stay in the patch and no real index is touched. `excludes` (relative to
/// `tree`) are left out.
pub fn export_patch(
    tree: &Path,
    base: &str,
    index: &Path,
    excludes: &[PathBuf],
) -> Result<Vec<u8>, String> {
    let _ = fs::remove_file(index);
    git_with_index(tree, Some(index), &["read-tree", base])?;
    let patterns = exclude_patterns(excludes);
    let mut add = vec!["add", "--intent-to-add", "--", "."];
    let mut diff = vec![
        "diff",
        base,
        "--binary",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
        "--submodule=short",
        "--",
        ".",
    ];
    for pattern in &patterns {
        add.push(pattern.as_str());
        diff.push(pattern.as_str());
    }
    git_with_index(tree, Some(index), &add)?;
    git_with_index(tree, Some(index), &diff)
}

/// Create a clean detached worktree at `verify` holding `base` and apply
/// `patch` to it. For [`PatchBase::Commit`], `HEAD` in `verify` points at the
/// base commit so `git diff HEAD` inside gates matches the patch base. The
/// outer error means the verify tree could not be built; the inner one means
/// the patch did not apply.
pub fn prepare_verify_tree(
    repo: &Path,
    verify: &Path,
    base: &PatchBase,
    patch: &Path,
) -> Result<Result<(), String>, String> {
    let path = verify.to_string_lossy();
    match base {
        PatchBase::Commit(rev) => {
            git(
                repo,
                &["worktree", "add", "--quiet", "--detach", &path, rev],
            )?;
        }
        PatchBase::Tree(rev) => {
            git(
                repo,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "--detach",
                    "--no-checkout",
                    &path,
                    "HEAD",
                ],
            )?;
            git(verify, &["read-tree", "--reset", "-u", rev])?;
        }
    }
    let patch = patch.to_string_lossy();
    Ok(git(
        verify,
        &["apply", "--binary", "--whitespace=nowarn", &patch],
    )
    .map(|_| ()))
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
    /// Whether awrap steered a running turn when the soft timeout hit.
    pub soft_steer_sent: bool,
    /// Native session of the harness, when it reported one.
    pub session_id: Option<String>,
    pub session_file: Option<String>,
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
