//! Foreground cancellation is scoped to the launcher's starter PID. A stale stop file
//! from an earlier run must never cancel a newer launch. Helpers belong to a Windows
//! job, so a closed starter cannot strand workers or leave a second cache writer.
use std::fs::File;
use std::os::windows::{fs::OpenOptionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

use super::{CREATE_NO_WINDOW, follow};

#[derive(Debug)]
pub(super) struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Native operation cancelled")
    }
}
impl std::error::Error for Cancelled {}

pub(super) struct Stop {
    path: PathBuf,
    pid: u32,
}

impl Stop {
    pub(super) fn for_pid(folder: &Path, pid: u32) -> Self {
        Self { path: folder.join("prepare.stop"), pid }
    }

    pub(super) fn local(folder: &Path) -> Self {
        Self::for_pid(folder, std::process::id())
    }

    pub(super) fn requested(&self) -> bool {
        std::fs::read_to_string(&self.path).is_ok_and(|text| text.trim().parse::<u32>() == Ok(self.pid))
    }

    pub(super) fn check(&self) -> Result<()> {
        if self.requested() {
            return Err(Cancelled.into());
        }
        Ok(())
    }

    /// The starter alone owns this file. Its children check the same PID but never remove the signal.
    pub(super) fn acknowledge(&self) {
        if self.requested() {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// The compiler first gets time to flush its resumable results, then the job is closed.
    pub(super) fn worker(&self, cmd: &mut Command, stage: &str, grace: Duration) -> Result<()> {
        self.check()?;
        let mut child = cmd.stdin(Stdio::null()).creation_flags(CREATE_NO_WINDOW).spawn()
            .with_context(|| format!("starting {stage}"))?;
        let bound = follow::Bound::new(&child).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        }).with_context(|| format!("supervising {stage}"))?;
        let mut stopped = None;
        loop {
            if let Some(status) = child.try_wait()? {
                self.check()?;
                ensure!(status.success(), "{stage} failed ({status})");
                return Ok(());
            }
            if self.requested() && stopped.get_or_insert_with(Instant::now).elapsed() >= grace {
                bound.end();
                let _ = child.wait();
                return Err(Cancelled.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Besides protecting the .part files this serializes the gap between spawning
/// the generated program and it taking the title's shared save lock.
pub(super) fn exclusive(folder: &Path) -> Result<File> {
    let lock = folder.join("prepare.lock");
    match File::options().write(true).create(true).truncate(false).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(&lock) {
        Err(e) if e.raw_os_error() == Some(32) => bail!("a Native session is already active in {}", folder.display()),
        result => result.with_context(|| format!("locking {} for Native preparation", folder.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Scratch;
    use super::*;

    #[test]
    fn stop_is_pid_scoped_and_one_writer_owns_the_outputs() {
        let at = Scratch::new("cancel");
        let stop = Stop::local(&at.0);
        let lock = exclusive(&at.0).unwrap();
        assert!(exclusive(&at.0).is_err());
        for contents in ["", "no", "0", "0 1"] {
            std::fs::write(&stop.path, contents).unwrap();
            stop.check().unwrap();
            stop.acknowledge();
            assert!(stop.path.is_file());
        }
        std::fs::write(&stop.path, format!("{}\r\n", std::process::id())).unwrap();
        let error = stop.worker(&mut Command::new("must not run"), "worker", Duration::ZERO).unwrap_err();
        assert!(error.is::<Cancelled>());
        stop.acknowledge();
        assert!(!stop.path.exists());
        drop(lock);
        assert!(!at.0.join("prepare.lock").exists());
    }

    #[test]
    fn a_running_worker_is_stopped_and_an_ordinary_error_is_reported() {
        let at = Scratch::new("stop-worker");
        let stop = Stop::local(&at.0);
        let path = stop.path.clone();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(path, std::process::id().to_string()).unwrap();
        });
        let mut worker = Command::new("ping.exe");
        worker.args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null());
        let start = Instant::now();
        let result = stop.worker(&mut worker, "stand-in", Duration::ZERO);
        other.join().unwrap();
        assert!(result.unwrap_err().is::<Cancelled>() && start.elapsed() < Duration::from_secs(10));
        stop.acknowledge();
        let result = stop.worker(Command::new("cmd.exe").args(["/d", "/c", "exit", "7"]), "stand-in", Duration::ZERO);
        assert!(result.unwrap_err().to_string().contains("stand-in"));
    }
}
