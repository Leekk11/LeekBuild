//! Native PC renderer integration, adapted from recompdev/tequila v1.0.0 (GPL-3.0-or-later).
//! Only the core builds or replaces Native assets. The launcher checks their
//! headers, follows the game by handle and coordinates cancellation with the core.

use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{config::Config, process::Kind};

const SHIPPED: [&str; 3] = [
    "native/leek_native.dll",
    "native/leek-native.exe",
    "native/D3D12/D3D12Core.dll",
];
const PROGRAM: &str = "leek_build.exe";
const STOP: &str = "prepare.stop";
const LATER_STOP: &str = "preparing.stop";
#[cfg(windows)]
const LATER_LOCK: &str = "preparing.lock";
const PREPARE_GRACE: Duration = Duration::from_secs(30);

pub(crate) fn selected(config: &Config, kind: Kind) -> bool {
    kind != Kind::Profile && config.launch.engine == "native"
}

/// The generated game and the starter have the same filename. Never launch the
/// generated image directly, even if the DLL beside it has been removed.
pub(crate) fn is_generated(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|s| s.eq_ignore_ascii_case(PROGRAM))
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|s| s.eq_ignore_ascii_case("native"))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    missing: Vec<&'static str>,
    pack: bool,
    pipelines: bool,
    prepared: bool,
    prepared_balanced: bool,
    prepared_fast: bool,
    preparing: bool,
}

fn missing_files(root: &Path) -> Vec<&'static str> {
    SHIPPED
        .into_iter()
        .filter(|name| !root.join(name).is_file())
        .collect()
}

pub(crate) fn check(root: &Path) -> Result<()> {
    ensure!(cfg!(windows), "Native requires Windows.");
    let missing = missing_files(root);
    ensure!(
        missing.is_empty(),
        "Missing Native files: {}",
        missing.join(", ")
    );
    Ok(())
}

/// A status probe must stay cheap on large packs. Reject empty and truncated
/// indexes without reading the payload or mapping hundreds of MiB into Tauri.
fn has_index(path: &Path, magic: &[u8; 8], minimum: impl FnOnce(u64) -> u64) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0; 12];
    if file.read_exact(&mut header).is_err() || !header.starts_with(magic) {
        return false;
    }
    let size = u32::from_le_bytes(header[8..].try_into().unwrap());
    size > 0
        && file
            .metadata()
            .is_ok_and(|m| m.len() >= minimum(size.into()))
}

/// Presence only. The core checks the exact retail, driver and recipe
/// fingerprints before it reuses any work, including prepared.txt.
pub(crate) fn status(root: &Path, cache: &Path) -> Status {
    let folder = root.join("native");
    // render.pack has a 16-byte header and a 56-byte index entry per program.
    let pack = has_index(&folder.join("render.pack"), b"HUSTLER2", |count| {
        16 + 56 * count + 1
    });
    // The list starts with a magic followed by length-prefixed pipeline records.
    let pipelines = has_index(&folder.join("render.pipelines"), b"VICPSOS1", |first| {
        12 + first
    });
    let nonempty = |path: PathBuf| path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
    let ready_base = pack
        && pipelines
        && cache.is_absolute()
        && nonempty(cache.join("pipelines/pc/pipelines.list"));
    let prepared = ready_base && nonempty(folder.join("prepared.txt"));
    let prepared_balanced =
        prepared || (ready_base && nonempty(folder.join("prepared-balanced.txt")));
    let prepared_fast =
        prepared_balanced || (ready_base && nonempty(folder.join("prepared-fast.txt")));
    Status {
        missing: missing_files(root),
        pack,
        pipelines,
        prepared,
        prepared_balanced,
        prepared_fast,
        preparing: preparing(&folder),
    }
}

/// The worker keeps an exclusive open. A leftover lock file is harmless.
#[cfg(windows)]
fn preparing(folder: &Path) -> bool {
    use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;
    File::open(folder.join(LATER_LOCK))
        .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32))
}

#[cfg(not(windows))]
fn preparing(_: &Path) -> bool {
    false
}

pub(crate) fn stop_background(root: &Path) -> Result<()> {
    let folder = root.join("native");
    if !preparing(&folder) {
        return Ok(());
    }
    let stop = folder.join(LATER_STOP);
    crate::settings::atomic_write(&stop, b"")?;
    let until = Instant::now() + PREPARE_GRACE;
    while preparing(&folder) {
        ensure!(
            Instant::now() < until,
            "Native shaders are still being prepared in the background."
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = fs::remove_file(stop);
    Ok(())
}

#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Running(u32),
    Progress(&'static str, u64, u64),
    Classic,
    Cancelled,
}

/// The starter emits the actionable failure first, then anyhow prints a generic
/// context line. Preserve driver and hardware guidance in the launcher notice.
pub(crate) fn record_error(error: &mut Option<String>, line: &str) {
    if let Some(detail) = line
        .strip_prefix("native: error ")
        .filter(|s| !s.is_empty())
    {
        *error = Some(detail.to_owned());
    } else if error.is_none()
        && let Some(fallback) = line.strip_prefix("Error: ")
    {
        *error = Some(fallback.to_owned());
    }
}

/// Only exact records on the starter's stderr describe this session.
pub(crate) fn event(line: &crate::process::Line) -> Option<Event> {
    if line.source != "stderr" {
        return None;
    }
    let text = line.text.strip_prefix("native: ")?;
    match text {
        "classic chosen by the player" => Some(Event::Classic),
        "cancelled" => Some(Event::Cancelled),
        _ => {
            if let Some(pid) = text.strip_prefix("running ") {
                return pid.parse().ok().filter(|&id| id != 0).map(Event::Running);
            }
            let mut fields = text.strip_prefix("progress ")?.split_ascii_whitespace();
            let stage = match fields.next()? {
                "pack" => "pack",
                "pipelines" => "pipelines",
                _ => return None,
            };
            let done = fields.next()?.parse().ok()?;
            let total = fields.next()?.parse().ok()?;
            (fields.next().is_none() && done <= total)
                .then_some(Event::Progress(stage, done, total))
        }
    }
}

pub(crate) struct Session {
    folder: PathBuf,
    starter: u32,
    stop_at: Option<Instant>,
    #[cfg(windows)]
    game: Option<win::Game>,
}

impl Session {
    pub(crate) fn new(root: &Path, starter: u32) -> Self {
        Self {
            folder: root.join("native"),
            starter,
            stop_at: None,
            #[cfg(windows)]
            game: None,
        }
    }

    /// Refresh the retained handle after every in-game restart. Never use a
    /// process name or an unverified PID to terminate a process.
    #[cfg(windows)]
    pub(crate) fn track(&mut self, pid: u32) -> bool {
        self.game = win::Game::open(pid, &self.folder.join(PROGRAM));
        self.game.is_some()
    }

    #[cfg(not(windows))]
    pub(crate) fn track(&mut self, _: u32) -> bool {
        false
    }

    /// A PID-scoped marker asks the starter to unwind its helpers. When a game
    /// is live, the starter exits first to trigger Native's graceful save path.
    pub(crate) fn request_stop(&mut self) -> Result<bool> {
        if self.stop_at.is_none() {
            crate::settings::atomic_write(
                &self.folder.join(STOP),
                self.starter.to_string().as_bytes(),
            )
            .context("Requesting Native shutdown")?;
            self.stop_at = Some(Instant::now());
        }
        Ok(self.stop_at.is_some_and(|at| at.elapsed() >= PREPARE_GRACE))
    }

    /// Called after the starter exits, before releasing the installation lease.
    pub(crate) fn wait_for_game(&self) -> Result<()> {
        #[cfg(windows)]
        if let Some(game) = &self.game {
            game.wait(self.stop_at.is_some())?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.stop_at.is_some() {
            let stop = self.folder.join(STOP);
            if fs::read_to_string(&stop).is_ok_and(|id| id.trim() == self.starter.to_string()) {
                let _ = fs::remove_file(stop);
            }
        }
    }
}

#[cfg(windows)]
mod win {
    use anyhow::{Result, bail};
    use std::{
        ffi::OsString,
        os::windows::ffi::OsStringExt,
        path::{Path, PathBuf},
    };
    use windows::{
        Win32::{
            Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW,
                TerminateProcess, WaitForSingleObject,
            },
        },
        core::PWSTR,
    };

    pub(super) struct Game(HANDLE);

    impl Game {
        pub(super) fn open(pid: u32, expected: &Path) -> Option<Self> {
            // SAFETY: one owned process handle; the supplied buffer lives for
            // the whole query. Identity is checked on that exact same handle.
            let (game, path) = unsafe {
                let game = Self(
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                        false,
                        pid,
                    )
                    .ok()?,
                );
                let mut buffer = vec![0u16; 32768];
                let mut size = buffer.len() as u32;
                QueryFullProcessImageNameW(
                    game.0,
                    PROCESS_NAME_WIN32,
                    PWSTR(buffer.as_mut_ptr()),
                    &mut size,
                )
                .ok()?;
                (
                    game,
                    PathBuf::from(OsString::from_wide(&buffer[..size as usize])),
                )
            };
            (super::is_generated(&path) && same_file::is_same_file(expected, path).unwrap_or(false))
                .then_some(game)
        }

        pub(super) fn wait(&self, stopping: bool) -> Result<()> {
            // SAFETY: this is the same checked handle opened above. The game's
            // own close sequence has up to 12 seconds to flush pending saves.
            unsafe {
                match WaitForSingleObject(self.0, 15_000) {
                    WAIT_OBJECT_0 => return Ok(()),
                    WAIT_TIMEOUT if stopping => {
                        TerminateProcess(self.0, 1)?;
                        if WaitForSingleObject(self.0, 5_000) == WAIT_OBJECT_0 {
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
            bail!("The Native game is still running. Close it first.")
        }
    }

    impl Drop for Game {
        fn drop(&mut self) {
            // SAFETY: this wrapper owns the handle returned by OpenProcess.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Line;

    #[test]
    fn native_gpu_guidance_survives_a_generic_context_in_either_order() {
        let detail = "RTX 3060 runs without Resizable BAR. Check the BIOS or choose Classic.";
        let generic = "Error: Leek Build Native could not start";
        let mut error = None;
        record_error(&mut error, generic);
        assert_eq!(error.as_deref(), Some("Leek Build Native could not start"));
        record_error(&mut error, &format!("native: error {detail}"));
        assert_eq!(error.as_deref(), Some(detail));
        record_error(&mut error, generic);
        assert_eq!(error.as_deref(), Some(detail));
    }

    #[test]
    fn only_starter_records_drive_progress_and_process_tracking() {
        let parse = |s: &str| {
            event(&Line {
                source: "stderr",
                text: s.into(),
            })
        };
        assert_eq!(parse("native: running 72"), Some(Event::Running(72)));
        assert_eq!(
            parse("native: classic chosen by the player"),
            Some(Event::Classic)
        );
        assert_eq!(parse("native: cancelled"), Some(Event::Cancelled));
        assert_eq!(
            parse("native: progress pack 3 11"),
            Some(Event::Progress("pack", 3, 11))
        );
        assert_eq!(
            parse("native: progress pipelines 6 6"),
            Some(Event::Progress("pipelines", 6, 6))
        );
        for text in [
            "native: running 0",
            "native: running 1 x",
            "native: progress pack 9 3",
            "native: progress other 2 4",
            "log: native: cancelled",
            "native: progress pack 3 5 x",
        ] {
            assert_eq!(parse(text), None);
        }
        assert_eq!(
            event(&Line {
                source: "stdout",
                text: "native: running 42".into()
            }),
            None
        );
    }

    #[test]
    fn status_needs_a_pack_a_pipeline_record_and_this_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let folder = root.join("native");
        let cache = root.join("cache");
        assert_eq!(status(root, &cache).missing, SHIPPED);
        assert!(!folder.exists());
        fs::create_dir_all(folder.join("D3D12")).unwrap();
        for file in SHIPPED {
            fs::write(root.join(file), b"fixture").unwrap();
        }
        let mut pack = vec![0; 80];
        pack[..8].copy_from_slice(b"HUSTLER2");
        pack[8] = 1;
        let mut list = vec![0; 23];
        list[..8].copy_from_slice(b"VICPSOS1");
        list[8] = 11;
        list[12] = 1;
        list[13] = 5;
        fs::write(folder.join("render.pack"), &pack[..32]).unwrap();
        fs::write(folder.join("render.pipelines"), &list[..13]).unwrap();
        let partial = status(root, &cache);
        assert!(partial.missing.is_empty());
        assert!(!partial.pack && !partial.pipelines && !partial.prepared);
        fs::write(folder.join("render.pack"), pack).unwrap();
        fs::write(folder.join("render.pipelines"), list).unwrap();
        fs::write(folder.join("prepared.txt"), "fixture").unwrap();
        assert!(!status(root, &cache).prepared);
        fs::create_dir_all(cache.join("pipelines/pc")).unwrap();
        fs::write(cache.join("pipelines/pc/pipelines.list"), b"fixture").unwrap();
        assert!(status(root, &cache).prepared);
        assert!(!status(root, &root.join("other-cache")).prepared);
    }

    #[test]
    fn stop_signal_is_pid_scoped_and_does_not_remove_another_request() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("native");
        fs::create_dir(&folder).unwrap();
        let path = folder.join(STOP);
        let mut session = Session::new(tmp.path(), 412);
        assert!(!session.request_stop().unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "412");
        fs::write(&path, "413").unwrap();
        drop(session);
        assert_eq!(fs::read_to_string(&path).unwrap(), "413");
        let mut session = Session::new(tmp.path(), 414);
        assert!(!session.request_stop().unwrap());
        drop(session);
        assert!(!path.exists());
    }

    #[test]
    #[cfg(windows)]
    fn background_stop_waits_for_unlock_and_ignores_a_stale_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("native");
        fs::create_dir(&folder).unwrap();
        let lock = File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(folder.join(LATER_LOCK))
            .unwrap();
        let stop = folder.join(LATER_STOP);
        assert!(preparing(&folder));
        std::thread::scope(|scope| {
            let signal = &stop;
            scope.spawn(move || {
                let started = Instant::now();
                while !signal.exists() && started.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(signal.is_file());
                drop(lock);
            });
            stop_background(tmp.path()).unwrap();
        });
        assert!(!preparing(&folder));
        assert!(!stop.exists());
        assert!(folder.join(LATER_LOCK).exists());
        stop_background(tmp.path()).unwrap();
        assert!(!stop.exists());
    }
}
