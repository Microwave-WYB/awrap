//! Process groups: spawning, signalling, termination and output draining.
//!
//! Every child awrap starts leads its own process group, so one `killpg`
//! reaches the child and anything it spawned that stayed in the group.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Send `signal` to process group `pgid`. Signal 0 only checks existence.
#[allow(unsafe_code)]
pub fn signal_group(pgid: u32, signal: i32) -> io::Result<()> {
    let pgid = libc::pid_t::try_from(pgid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pgid out of range"))?;
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to signal process group 0 or 1",
        ));
    }
    // SAFETY: killpg has no memory-safety preconditions; it takes two
    // integers and reports failure through its return value and errno.
    let rc = unsafe { libc::killpg(pgid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether any process (including zombies) is left in group `pgid`.
pub fn group_exists(pgid: u32) -> bool {
    match signal_group(pgid, 0) {
        Ok(()) => true,
        Err(err) => err.raw_os_error() == Some(libc::EPERM),
    }
}

/// Stop a whole process group: SIGTERM, poll every 50 ms for up to `grace`,
/// then SIGKILL, then reap the leader.
pub async fn terminate_group(child: &mut Child, pgid: u32, grace: Duration) -> Option<ExitStatus> {
    let mut status = child.try_wait().ok().flatten();
    if !group_exists(pgid) {
        return match status {
            Some(status) => Some(status),
            None => child.wait().await.ok(),
        };
    }
    let _ = signal_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + grace;
    loop {
        if status.is_none() {
            status = child.try_wait().ok().flatten();
        }
        if status.is_some() && !group_exists(pgid) {
            return status;
        }
        if Instant::now() >= deadline {
            break;
        }
        sleep(POLL_INTERVAL).await;
    }
    let _ = signal_group(pgid, libc::SIGKILL);
    match status {
        Some(status) => Some(status),
        None => child.wait().await.ok(),
    }
}

/// Make awrap the reaper of orphaned descendants, so processes that left the
/// harness process group (for example with `setsid`) are re-parented to awrap
/// and can be found by [`reap_orphans`]. Linux only; a no-op elsewhere.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn become_subreaper() -> io::Result<()> {
    let (on, unused): (libc::c_ulong, libc::c_ulong) = (1, 0);
    // SAFETY: PR_SET_CHILD_SUBREAPER takes integer arguments only and
    // reports failure through the return value and errno.
    let rc = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, on, unused, unused, unused) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
pub fn become_subreaper() -> io::Result<()> {
    Ok(())
}

/// Fields of `/proc/<pid>/stat` after the command name.
struct ProcStat {
    state: char,
    ppid: u32,
    pgid: u32,
}

fn read_stat(pid: u32) -> Option<ProcStat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = text.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    let pgid = fields.next()?.parse().ok()?;
    Some(ProcStat { state, ppid, pgid })
}

/// Live (non-zombie) children of this process with their process groups.
fn live_children() -> Vec<(u32, u32)> {
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != me)
        .filter_map(|pid| read_stat(pid).map(|stat| (pid, stat)))
        .filter(|(_, stat)| stat.ppid == me && stat.state != 'Z' && stat.state != 'X')
        .map(|(pid, stat)| (pid, stat.pgid))
        .collect()
}

/// Terminate every remaining child of awrap (orphaned descendants re-parented
/// by [`become_subreaper`]): SIGTERM to each one's process group, poll for up
/// to `grace`, then SIGKILL. Call after the harness and gates are reaped.
pub async fn reap_orphans(grace: Duration) {
    let own_group = read_stat(std::process::id()).map(|s| s.pgid);
    let deadline = Instant::now() + grace;
    let hard_stop = deadline + Duration::from_secs(1);
    let mut terminated = std::collections::HashSet::new();
    loop {
        let children: Vec<(u32, u32)> = live_children()
            .into_iter()
            .filter(|(_, pgid)| Some(*pgid) != own_group && *pgid > 1)
            .collect();
        if children.is_empty() {
            return;
        }
        let now = Instant::now();
        if now >= hard_stop {
            return;
        }
        for (_, pgid) in &children {
            if now >= deadline {
                let _ = signal_group(*pgid, libc::SIGKILL);
            } else if terminated.insert(*pgid) {
                let _ = signal_group(*pgid, libc::SIGTERM);
            }
        }
        sleep(POLL_INTERVAL).await;
    }
}

/// Exit code of a status, or 128 + signal number when killed by a signal.
pub fn exit_code(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.code().or_else(|| status.signal().map(|s| 128 + s))
}

/// Copies child output to awrap's stderr until EOF.
///
/// A process that escaped the group can keep a pipe open forever, so
/// [`OutputDrain::finish`] waits at most a bounded time.
#[derive(Debug, Default)]
pub struct OutputDrain {
    tasks: Vec<JoinHandle<()>>,
}

impl OutputDrain {
    pub fn forward<R>(&mut self, reader: R)
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        self.tasks.push(tokio::spawn(async move {
            let mut reader = reader;
            let mut stderr = tokio::io::stderr();
            let _ = tokio::io::copy(&mut reader, &mut stderr).await;
            let _ = stderr.flush().await;
        }));
    }

    pub async fn finish(self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        for task in self.tasks {
            let abort = task.abort_handle();
            if tokio::time::timeout_at(deadline, task).await.is_err() {
                abort.abort();
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn refuses_low_groups() {
        assert!(signal_group(0, 0).is_err());
        assert!(signal_group(1, 0).is_err());
    }

    #[tokio::test]
    async fn terminate_kills_term_ignoring_group() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' TERM; sleep 30 & sleep 30")
            .process_group(0)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap();
        sleep(Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        let status = terminate_group(&mut child, pgid, Duration::from_millis(200)).await;
        assert!(status.is_some());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn exit_code_maps_signals() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(exit_code(ExitStatus::from_raw(0)), Some(0));
        assert_eq!(exit_code(ExitStatus::from_raw(3 << 8)), Some(3));
        assert_eq!(exit_code(ExitStatus::from_raw(9)), Some(137));
    }
}
