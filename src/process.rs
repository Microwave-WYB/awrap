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
