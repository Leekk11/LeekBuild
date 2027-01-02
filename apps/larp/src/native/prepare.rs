//! Driver preparation runs the generated executable in compile-only mode from
//! its final path so Windows can reuse driver caches. The progress and cancellation
//! page has the same ABI as Native's render/prepare.rs. A failed driver process is
//! retried with the recorded bad pipeline excluded. After play a low-priority helper
//! can refresh newly observed pipelines. Adapted from Darner (GPL-3.0-or-later).

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

use super::Stop;

/// Says for which card, driver, runtime and programs everything was made.
const DONE: &str = "prepared.txt";
/// Partial preparation markers for `balanced` (compute + 25% graphics) and `fast` (compute only).
/// Never replaces `DONE`, so `native-later` still finishes remaining pipelines after play.
const DONE_BALANCED: &str = "prepared-balanced.txt";
const DONE_FAST: &str = "prepared-fast.txt";
/// Selects how much Native pipeline compilation runs before the game starts (`full`, `balanced`, `fast`).
pub(super) const PREPARE_MODE_ENV: &str = "LARP_NATIVE_PREPARE_MODE";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PrepareMode {
    #[default]
    Full,
    Balanced,
    Fast,
}

impl PrepareMode {
    pub(super) fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "fast" => Self::Fast,
            "balanced" => Self::Balanced,
            _ => Self::Full,
        }
    }

    pub(super) fn from_env() -> Self {
        Self::parse(std::env::var(PREPARE_MODE_ENV).ok().as_deref())
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Balanced => "balanced",
            Self::Fast => "fast",
        }
    }

    const fn partial_marker(self) -> Option<&'static str> {
        match self {
            Self::Full => None,
            Self::Balanced => Some(DONE_BALANCED),
            Self::Fast => Some(DONE_FAST),
        }
    }
}
/// Held open by the process that makes the rest behind the game, and the file that asks it to stop.
const LOCK: &str = "preparing.lock";
const STOP: &str = "preparing.stop";
/// The pipelines this driver's compiler crashes on, in the cache: a line that says for which card and driver, and one for each.
const BROKEN: &str = "pipelines/pc/broken.txt";
/// The lists of the engine's pipelines in the cache: what the native program saw it create, and the classic version.
const LISTS: [&str; 2] = [
    "pipelines/pc/created.bin",
    "pipelines/created-pipelines.bin",
];
/// What they grow by in a session that met something new here and there; the program itself sees to that much (some 600 bytes a pipeline).
pub(super) const LITTLE: u64 = 512 << 10;
/// What it takes on the cache's disk.
const ROOM: u64 = 3 << 30;
/// Ended normally, and something is still missing.
const NOT_ALL: i32 = 3;
/// How long the compiler has to end what it has begun; and until the first number comes, how long nothing may be heard (`native/`'s `prepare.rs`).
const PATIENCE: Duration = Duration::from_secs(12);
const SILENT: Duration = Duration::from_secs(120);
const LOOK: Duration = Duration::from_millis(200);

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IDLE_PRIORITY_CLASS: u32 = 0x40;

/// Match renewed::light_stays. Compile-only startup skips the interactive
/// settings loader, so freeze the chosen value in the job and its cache key.
pub(super) fn steady_light(text: &str, env: Option<&str>) -> bool {
    let fallback = steady_leaves_asked(env);
    if text.contains('\0') {
        return fallback;
    }
    for line in text.trim_start_matches('\u{feff}').lines().rev() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "steady_indirect_light" {
            continue;
        }
        match value
            .split([';', '#'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "default" => return fallback,
            "on" => return true,
            "off" => return false,
            v => {
                if let Ok(n) = v.parse::<f64>() {
                    if n.abs() < 1e-4 {
                        return false;
                    }
                    if (n - 1.0).abs() < 1e-4 {
                        return true;
                    }
                }
            }
        }
    }
    fallback
}

/// Whether `LARP_STEADY_LEAVES` asks for the steady light's build for leaves, as
/// `leek_pc::render::renewed::leaves_asked` reads it.
fn steady_leaves_asked(said: Option<&str>) -> bool {
    said.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// What the pipelines are made for.
fn name(card: &str, folder: &Path, steady: bool) -> String {
    name_with(
        card,
        folder,
        steady,
        steady_leaves_asked(std::env::var("LARP_STEADY_LEAVES").ok().as_deref()),
    )
}

/// [`name`]; `leaves`: with the build for leaves. Without it the name is what it was before there was one.
fn name_with(card: &str, folder: &Path, steady: bool, leaves: bool) -> String {
    let file = |path: PathBuf| {
        let is = std::fs::metadata(path).ok();
        let time = is
            .as_ref()
            .and_then(|m| {
                m.modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
            })
            .map_or(0, |t| t.as_nanos());
        format!("{} {time}", is.map_or(0, |m| m.len()))
    };
    let data = super::programs::directory(folder, card);
    let mut of = [
        card,
        &folder.to_string_lossy(),
        &file(data.join("render.pack")),
        &file(data.join("render.pipelines")),
        &file(folder.join("D3D12/D3D12Core.dll")),
        if steady { "steady=1" } else { "steady=0" },
    ]
    .join("\n");
    if leaves {
        of.push_str("\nleaves=1");
    }
    blake3::hash(of.as_bytes()).to_hex().to_string()
}

/// One round of compiling.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Job {
    pub(super) program: PathBuf,
    /// A bounded worker count. The wire value for exactly one worker is "one".
    pub(super) threads: usize,
    pub(super) log: Option<PathBuf>,
    /// The card and its driver ([`super::card`]).
    pub(super) card: String,
    pub(super) cache: PathBuf,
    pub(super) steady: bool,
}

impl Job {
    fn compile_threads(&self) -> String {
        // The native ABI reserves the numeral 1 for auto. Never let a low-memory cap of
        // one worker silently turn into all cores.
        match larp_pack::worker_limit(self.threads) {
            0 | 1 => "one".into(),
            n => n.to_string(),
        }
    }

    fn folder(&self) -> &Path {
        self.program.parent().unwrap_or(Path::new("."))
    }

    /// `leek_build <what>` with this job. The other half is [`Self::read`].
    pub(super) fn command(&self, what: &str) -> Result<Command> {
        let mut other = Command::new(std::env::current_exe()?);
        other
            .arg(what)
            .arg(&self.program)
            .arg(self.threads.to_string())
            .arg(self.log.as_deref().unwrap_or(Path::new("-")))
            .arg(&self.card)
            .arg(&self.cache)
            .arg(self.steady.to_string());
        Ok(other)
    }

    pub(super) fn read(given: &[PathBuf]) -> Result<Job> {
        let [program, threads, log, card, cache, steady] = given else {
            bail!("not such a job: {given:?}")
        };
        Ok(Job {
            program: program.clone(),
            threads: threads
                .to_string_lossy()
                .parse()
                .context("the number of threads")?,
            log: (log != Path::new("-")).then(|| log.clone()),
            card: card.to_string_lossy().into_owned(),
            cache: cache.clone(),
            steady: steady
                .to_string_lossy()
                .parse()
                .context("steady indirect light")?,
        })
    }

    pub(super) fn artifacts(&self) -> PathBuf {
        super::programs::directory(self.folder(), &self.card)
    }

    /// Keep the helper and play process on the preflight-selected pack.
    /// A helper can be delayed until after gameplay has finished.
    pub(super) fn apply_paths(&self, command: &mut Command) {
        command.env("LARP_PC_RENDER_PACK", self.artifacts().join("render.pack"))
            .env("LARP_CACHE_DIR", &self.cache);
    }

    fn list_paths(&self) -> impl Iterator<Item = PathBuf> {
        [self.artifacts().join(super::making::LIST)]
            .into_iter()
            .chain(LISTS.map(|list| self.cache.join(list)))
    }

    fn lists(&self) -> impl Iterator<Item = u64> {
        self.list_paths().map(|list| std::fs::metadata(list).map_or(0, |m| m.len()))
    }

    pub(super) fn has_list(&self) -> bool {
        self.list_paths().any(|path| super::list::has_record(&path))
    }

    fn fingerprint(&self) -> String {
        format!(
            "{} {}",
            name(&self.card, self.folder(), self.steady),
            self.lists().sum::<u64>()
        )
    }

    fn marker_valid(&self, filename: &str) -> bool {
        let note = std::fs::read_to_string(self.artifacts().join(filename)).unwrap_or_default();
        let known = note
            .trim()
            .split_once(' ')
            .filter(|(of, _)| *of == name(&self.card, self.folder(), self.steady))
            .and_then(|(_, bytes)| bytes.parse::<u64>().ok());
        known.is_some_and(|bytes| self.lists().sum::<u64>() <= bytes.saturating_add(LITTLE))
            && std::fs::metadata(self.cache.join("pipelines/pc/pipelines.list"))
                .is_ok_and(|list| list.len() > 0)
    }

    /// (Somebody may have emptied the cache since. The game's program looks closer by itself.)
    pub(super) fn is_done(&self) -> bool {
        self.marker_valid(DONE)
    }

    /// Whether the requested startup preparation target is already satisfied.
    /// `is_done()` remains strict so `native-later` still finishes remaining pipelines after play.
    pub(super) fn is_ready(&self, mode: PrepareMode) -> bool {
        match mode {
            PrepareMode::Full => self.is_done(),
            PrepareMode::Balanced => self.is_done() || self.marker_valid(DONE_BALANCED),
            PrepareMode::Fast => {
                self.is_done()
                    || self.marker_valid(DONE_BALANCED)
                    || self.marker_valid(DONE_FAST)
            }
        }
    }

    pub(super) fn check_room(&self) -> Result<()> {
        larp_core::ensure_outside_repo(&self.cache)?;
        std::fs::create_dir_all(&self.cache)
            .with_context(|| format!("creating {}", self.cache.display()))?;
        super::room_for(&self.cache, ROOM, "Native driver pipelines")
    }

    pub(super) fn before_play(&self, stop: &Stop, rebuild: bool, mode: PrepareMode) -> Result<i32> {
        stop.check()?;
        self.check_room()?;
        if rebuild {
            let _ = std::fs::remove_file(self.artifacts().join(DONE_FAST));
            let _ = std::fs::remove_file(self.artifacts().join(DONE_BALANCED));
        }
        let (first, last, reached) = (
            !self.has_list(),
            std::cell::Cell::new(Far::default()),
            std::cell::Cell::new(false),
        );
        let whole = self.compile(0, rebuild, &|far| {
            let previous = last.replace(far);
            if previous != far {
                let (done, total) = far.progress_for(mode);
                super::progress("pipelines", done.into(), total.into());
            }
            if stop.requested() {
                return false;
            }
            if mode != PrepareMode::Full && far.target_reached(mode) {
                reached.set(true);
                return false;
            }
            true
        })?;
        stop.check()?;
        if whole || first && last.get().all_made() {
            Ok(0)
        } else if mode != PrepareMode::Full && (reached.get() || last.get().target_reached(mode)) {
            if let Some(marker) = mode.partial_marker() {
                super::put(&self.artifacts().join(marker), self.fingerprint().as_bytes())?;
            }
            let fin = last.get();
            let (_, total) = fin.progress_for(mode);
            if total > 0 {
                super::progress("pipelines", total.into(), total.into());
            }
            eprintln!(
                "native: {} pipeline preparation ready ({}/{} compiled; remaining graphics pipelines will finish in the background)",
                mode.as_str(),
                fin.made,
                fin.missing
            );
            Ok(0)
        } else {
            bail!("Native pipeline preparation did not finish. Retry to resume.")
        }
    }

    /// `leek_build native-later`.
    pub(super) fn behind_the_game(&self) -> Result<i32> {
        // A delayed or directly invoked helper may never claim an idle cache on its own.
        check_background_lock(self.folder())?;
        let stop = self.folder().join(STOP);
        // Do not clear a stop request that arrived between spawning this helper and its first check.
        // The game may start itself again: it is closed when nothing has run for a while.
        let mut closed = None::<Instant>;
        while closed.is_none_or(|since| since.elapsed() < Duration::from_secs(10)) {
            if stop.exists() {
                return Ok(0);
            }
            closed = if super::runs(&self.program) {
                None
            } else {
                closed.or_else(|| Some(Instant::now()))
            };
            std::thread::sleep(Duration::from_secs(1));
        }
        // (`LARP_GAME_DIR`: as the game's program was given it.)
        let game =
            PathBuf::from(std::env::var_os("LARP_GAME_DIR").unwrap_or_default()).join(super::GAME);
        if stop.exists() || self.folder().join("prepare.lock").exists() {
            return Ok(0);
        }
        self.check_room()?;
        super::room_for(self.folder(), super::PROGRAMS, "the Native pipeline list")?;
        super::make_list(
            &self.artifacts(),
            &game,
            &super::list::lists_in(&self.cache.join("pipelines")),
            false,
        )?;
        if !self.has_list() || stop.exists() {
            return Ok(NOT_ALL);
        }
        Ok(
            if self.compile(IDLE_PRIORITY_CLASS, false, &|_| !stop.exists())? {
                0
            } else {
                NOT_ALL
            },
        )
    }

    /// Has everything compiled that is missing; whether nothing is, afterwards, which is written down then.
    fn compile(&self, priority: u32, rebuild: bool, look: &dyn Fn(Far) -> bool) -> Result<bool> {
        let mut other = Command::new(&self.program);
        self.apply_paths(&mut other);
        larp_core::ensure_outside_repo(self.folder())?;
        other
            .current_dir(self.folder())
            .env(
                "LARP_STEADY_INDIRECT_LIGHT",
                if self.steady { "1" } else { "0" },
            )
            .env("LARP_PC_RENDER_COMPILE", self.compile_threads());
        if rebuild {
            other.env("LARP_PC_RENDER_AGAIN", "clear");
        } else {
            other.env_remove("LARP_PC_RENDER_AGAIN");
        }
        match &self.log {
            Some(log) => other.env("LARP_LOG_FILE", log),
            None => other.env_remove("LARP_LOG_FILE"),
        };
        other
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | priority);
        let of = self.fingerprint();
        let (crashes, came) = with_sheet(other, look);
        if crashes > 0 {
            for line in
                broken(&std::fs::read_to_string(self.cache.join(BROKEN)).unwrap_or_default())
            {
                println!("{line}");
            }
        }
        let whole = came?;
        if whole {
            super::put(&self.artifacts().join(DONE), of.as_bytes())?;
        }
        Ok(whole)
    }
}

/// What there is to say of the list of pipelines the driver's compiler crashes on.
fn broken(list: &str) -> Vec<String> {
    const TOLD: usize = 40;
    let all: Vec<&str> = list.lines().skip(1).collect();
    if all.is_empty() {
        return vec![
            "native         no single pipeline was found that the driver's compiler crashes on"
                .to_owned(),
        ];
    }
    let first = format!(
        "native         {} pipelines are left out, because this driver's compiler crashes on them:",
        all.len()
    );
    [first]
        .into_iter()
        .chain(
            all.iter()
                .take(TOLD)
                .map(|line| format!("native         left out: {line}")),
        )
        .collect()
}

/// The file, open for nobody else until it is dropped.
fn held(file: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(file)
}

/// Acquire the background lock while the starter still owns prepare.lock. Windows
/// duplicates the file as the worker's unused stdin during CreateProcess. There is
/// no unlocked interval, even if the next launch runs before the worker's first instruction.
pub(super) fn spawn_later(folder: &Path, mut other: Command) -> std::io::Result<Child> {
    // Only clear stale requests before making this worker visible to a new session.
    match std::fs::remove_file(folder.join(STOP)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let lock = held(&folder.join(LOCK))?;
    other
        .stdin(lock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("LARP_LOG_FILE")
        .creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS)
        .spawn()
}

fn check_background_lock(folder: &Path) -> Result<()> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    // The lock itself cannot be reopened for canonicalization while held.
    let expected = std::fs::canonicalize(folder)?.join(LOCK);
    let mut path = vec![0u16; 32768];
    // SAFETY: stdin is borrowed for the call, and the buffer holds the specified number of wide characters.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            std::io::stdin().as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            0,
        )
    } as usize;
    if len == 0
        || len >= path.len()
        || PathBuf::from(std::ffi::OsString::from_wide(&path[..len])) != expected
    {
        bail!("Native background preparation requires the starter's lock");
    }
    Ok(())
}

fn preparing(lock: &Path) -> bool {
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    File::open(lock).is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
}

/// Do not let a new session race a background compiler for the same driver cache.
pub(super) fn stop_later(folder: &Path) -> Result<()> {
    let (lock, stop) = (folder.join(LOCK), folder.join(STOP));
    if !preparing(&lock) {
        return Ok(());
    }
    eprintln!("native: stopping background pipeline preparation");
    std::fs::write(&stop, b"")
        .with_context(|| format!("requesting a stop in {}", folder.display()))?;
    let began = Instant::now();
    while preparing(&lock) {
        if began.elapsed() >= PATIENCE + Duration::from_secs(5) {
            bail!(
                "background Native preparation did not stop. Wait for it to finish before starting again"
            );
        }
        std::thread::sleep(LOOK);
    }
    let _ = std::fs::remove_file(&stop);
    Ok(())
}

// ---- What the two processes tell each other ----------------------------------------------------------------------------------------------

/// How far it is: how many pipelines were looked at, how many are missing and made, and the same two by what they cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Far {
    looked: u32,
    missing: u32,
    made: u32,
    work: u32,
    done: u32,
    /// Work required before play, how much of it is done, and how many compute pipelines remain.
    early: u32,
    early_done: u32,
    first: u32,
}

impl Far {
    /// It has looked, and all it found missing is done.
    fn all_made(self) -> bool {
        self.looked > 0 && self.made == self.missing
    }

    /// Work target for `Balanced`: all compute pipelines plus the first 25% of graphics work.
    fn balanced_target(self) -> u32 {
        let rest = self.work.saturating_sub(self.early);
        self.early.saturating_add(rest.div_ceil(4)).min(self.work)
    }

    /// Whether the requested startup mode's threshold has been reached.
    /// Requires `missing > 0` (matching Darner's `Far::enough`) so we never stop mid-scan;
    /// when zero pipelines are missing the compiler sets `whole = 1` and exits on its own.
    fn target_reached(self, mode: PrepareMode) -> bool {
        match mode {
            PrepareMode::Full => false,
            PrepareMode::Fast => self.missing > 0 && self.first == 0,
            PrepareMode::Balanced => {
                self.missing > 0
                    && self.first == 0
                    && (self.work == 0 || self.done >= self.balanced_target())
            }
        }
    }

    fn progress_for(self, mode: PrepareMode) -> (u32, u32) {
        match mode {
            PrepareMode::Full => {
                if self.work != 0 {
                    (self.done, self.work)
                } else {
                    (self.made, self.missing)
                }
            }
            PrepareMode::Fast => {
                if self.early > 0 {
                    (self.early_done.min(self.early), self.early)
                } else if self.missing > 0 && self.first == 0 {
                    (1, 1)
                } else if self.work != 0 {
                    (self.done, self.work)
                } else {
                    (self.made, self.missing)
                }
            }
            PrepareMode::Balanced => {
                let target = self.balanced_target();
                if target > 0 {
                    (self.done.min(target), target)
                } else if self.missing > 0 && self.first == 0 {
                    (1, 1)
                } else {
                    (self.made, self.missing)
                }
            }
        }
    }
}

/// The page as `native/`'s `render/prepare.rs` has it: both have to be the same.
#[repr(C)]
struct Sheet {
    /// `[looked, missing, made, work, done, early, first]`.
    far: [AtomicU32; 7],
    stop: AtomicU32,
    whole: AtomicU32,
    /// The names of the driver's files, which the game's program asks for itself.
    len: AtomicU32,
    text: [AtomicU8; (16 << 10) - 4],
    /// Compute work finished so far (`Far::early_done`), kept at the tail of `text` to preserve the cross-process `Sheet` ABI.
    early_done: AtomicU32,
    /// So many pipelines were found that the driver's compiler crashes on, by all processes that had this page.
    listed: AtomicU32,
    /// What each thread compiles, for the next process when this one crashes: only they read it.
    _hand: [AtomicU64; 1920],
}
/// (`native/` has the same number and offsets.)
const _: () = assert!(
    std::mem::offset_of!(Sheet, stop) == 28
        && std::mem::offset_of!(Sheet, whole) == 32
        && std::mem::offset_of!(Sheet, len) == 36
        && std::mem::offset_of!(Sheet, text) == 40
        && std::mem::offset_of!(Sheet, early_done) == 40 + (16 << 10) - 4
        && std::mem::offset_of!(Sheet, listed) == 40 + (16 << 10)
        && size_of::<Sheet>() == 31_792
);

/// Where the program looks for the page's handle and that of the process that started it.
const SHARED: &str = "LEEK_SHARED";

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: ours, once.
        unsafe { CloseHandle(self.0) };
    }
}

struct Shared {
    memory: Handle,
    at: *const Sheet,
}

impl Shared {
    fn new() -> Result<Shared> {
        let inherited = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };
        // SAFETY: a plain creation: memory without a file or a name, all noughts.
        let memory = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &inherited,
                PAGE_READWRITE,
                0,
                size_of::<Sheet>() as u32,
                std::ptr::null(),
            )
        };
        if memory.is_null() {
            return Err(std::io::Error::last_os_error()).context("memory for two processes");
        }
        let memory = Handle(memory);
        // SAFETY: a view of all of it.
        let at = unsafe {
            MapViewOfFile(
                memory.0,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                size_of::<Sheet>(),
            )
        }
        .Value;
        if at.is_null() {
            return Err(std::io::Error::last_os_error()).context("memory for two processes");
        }
        Ok(Shared {
            memory,
            at: at.cast(),
        })
    }

    fn sheet(&self) -> &Sheet {
        // SAFETY: a view as large as a sheet, there as long as this; it is all atomics, for which any bytes will do.
        unsafe { &*self.at }
    }

    fn far(&self) -> Far {
        let [looked, missing, made, work, done, early, first] =
            std::array::from_fn(|i| self.sheet().far[i].load(Ordering::Acquire));
        let early_done = self.sheet().early_done.load(Ordering::Acquire);
        Far {
            looked,
            missing,
            made,
            work,
            done,
            early,
            early_done,
            first,
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: the view made in `new`, once.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.at.cast_mut().cast(),
            })
        };
    }
}

/// The processes that compile, one after another: when one crashes, the next goes on, and how far they are counts for all of them together.
#[derive(Default)]
struct Runs {
    crashes: u32,
    /// So many of them one after another that made nothing and found nothing out.
    idle: u32,
    listed: u32,
    /// What those that crashed had made, and the same by what it costs.
    made: u32,
    done: u32,
    /// Of that, what comes before everything else.
    early: u32,
    early_done: u32,
    shown: Far,
}

impl Runs {
    /// With more crashes than this it is the driver or the PC, and not some pipelines.
    const MOST: u32 = 30;
    const IDLE: u32 = 3;

    /// How far all of them are, when this one is so far. `over`: it has ended, and not because somebody wanted that.
    fn far(&mut self, now: Far, over: bool) -> Far {
        let Far {
            looked,
            missing,
            made,
            work,
            done,
            early,
            early_done,
            first,
        } = now;
        // (While another one looks for what is missing, it stays as it was.)
        if self.crashes == 0 || missing > 0 || over && looked > 0 {
            self.shown = Far {
                looked,
                missing: self.made + missing,
                made: self.made + made,
                work: self.done + work,
                done: self.done + done,
                early: self.early + early,
                early_done: self.early_done + early_done,
                first,
            };
        }
        self.shown
    }

    /// One crashed that was so far; `listed` pipelines were found to be the cause by now. Whether to start another.
    fn again(&mut self, now: Far, listed: u32) -> bool {
        self.crashes += 1;
        self.idle = if now.made > 0 || listed > self.listed {
            0
        } else {
            self.idle + 1
        };
        (self.listed, self.made, self.done) = (listed, self.made + now.made, self.done + now.done);
        let completed_early = now.early_done.max(now.done.min(now.early)).min(now.early);
        self.early += completed_early;
        self.early_done += completed_early;
        self.crashes < Self::MOST && self.idle < Self::IDLE
    }
}

/// Whether a process that ended so crashed: Windows ended it for an error (0xc...). One that was ended from outside, or ended itself, has another code;
/// a console that was closed and a session that ends have these three.
fn crashed(ended: ExitStatus) -> bool {
    const FROM_OUTSIDE: [u32; 3] = [0xc000_013a, 0xc000_0142, 0xc000_026b];
    ended
        .code()
        .is_some_and(|code| code as u32 >> 30 == 3 && !FROM_OUTSIDE.contains(&(code as u32)))
}

/// Runs the process that compiles to its end, and another one when it crashes ([`Runs`]). `look` hears what is new and says whether to go on (it is asked
/// again and again). How often it crashed, and whether nothing is missing then.
fn with_sheet(other: Command, look: &dyn Fn(Far) -> bool) -> (u32, Result<bool>) {
    let mut runs = Runs::default();
    let came = run(other, look, &mut runs);
    (runs.crashes, came)
}

fn run(mut other: Command, look: &dyn Fn(Far) -> bool, runs: &mut Runs) -> Result<bool> {
    let shared = Shared::new()?;
    // SAFETY: a handle of this process that says no more than whether it still runs; one started from here on can have it.
    let own = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 1, std::process::id()) });
    if own.0.is_null() {
        return Err(std::io::Error::last_os_error()).context("a handle of this process");
    }
    other.env(
        SHARED,
        format!("{},{}", shared.memory.0 as usize, own.0 as usize),
    );
    let mut start = move || {
        let child = other
            .spawn()
            .context("starting the Native pipeline compiler");
        // A restarted compiler must keep the previously discovered crash exclusions and completed work.
        other.env_remove("LARP_PC_RENDER_AGAIN");
        child
    };
    let mut other = start()?;
    let (mut last, mut heard, mut stopped, mut hung) =
        (None, Instant::now(), None::<Instant>, false);
    let ended = loop {
        if let Some(ended) = other.try_wait()? {
            if stopped.is_some() || hung || !crashed(ended) {
                break ended;
            }
            let far = shared.far();
            if !look(runs.far(far, false)) {
                return Ok(false);
            }
            if !runs.again(far, shared.sheet().listed.load(Ordering::Acquire)) {
                look(runs.shown);
                bail!(
                    "the program that makes the pipelines crashed {} times, now with {ended}; it is not started again",
                    runs.crashes
                );
            }
            println!(
                "native         the program that makes the pipelines crashed ({ended}) when it had made {} of {}; it goes on",
                far.made, far.missing
            );
            shared
                .sheet()
                .far
                .iter()
                .for_each(|n| n.store(0, Ordering::Release));
            shared.sheet().early_done.store(0, Ordering::Release);
            (last, heard) = (None, Instant::now());
            other = start()?;
        }
        let far = shared.far();
        if last != Some(far) {
            (last, heard) = (Some(far), Instant::now());
        }
        if !look(runs.far(far, false)) && stopped.is_none() {
            shared.sheet().stop.store(1, Ordering::Release);
            stopped = Some(Instant::now());
        }
        hung |= far.missing == 0 && heard.elapsed() > SILENT;
        if hung || stopped.is_some_and(|since| since.elapsed() > PATIENCE) {
            let _ = other.kill();
        }
        std::thread::sleep(LOOK);
    };
    look(runs.far(shared.far(), stopped.is_none()));
    if hung {
        bail!(
            "nothing was heard of the program that makes the pipelines for {} s",
            SILENT.as_secs()
        );
    }
    if !ended.success() && stopped.is_none() {
        bail!("the program that makes the pipelines ended with {ended}");
    }
    Ok(shared.sheet().whole.load(Ordering::Acquire) != 0)
}

#[cfg(test)]
mod tests {
    use super::super::tests::Scratch;
    use super::*;
    use std::cell::RefCell;

    fn job(at: &Path) -> Job {
        Job {
            program: at.join("native/leek_build.exe"),
            threads: 9,
            log: None,
            card: "card one".into(),
            cache: at.join("cache"),
            steady: false,
        }
    }

    #[test]
    fn a_single_worker_is_never_interpreted_as_an_automatic_request() {
        let mut job = job(Path::new("fixture"));
        job.threads = 1;
        assert_eq!(job.compile_threads(), "one");
        job.threads = usize::MAX;
        let value = job.compile_threads();
        assert!(value == "one" || (2..=32).contains(&value.parse::<usize>().unwrap()));
    }

    #[test]
    fn the_shared_page_matches_the_native_compiler() {
        use std::mem::offset_of;

        assert_eq!(offset_of!(Sheet, far), 0);
        assert_eq!(offset_of!(Sheet, stop), 28);
        assert_eq!(offset_of!(Sheet, whole), 32);
        assert_eq!(offset_of!(Sheet, len), 36);
        assert_eq!(offset_of!(Sheet, text), 40);
        assert_eq!(offset_of!(Sheet, early_done), 40 + (16 << 10) - 4);
        assert_eq!(offset_of!(Sheet, listed), 40 + (16 << 10));
        assert_eq!(offset_of!(Sheet, _hand), 48 + (16 << 10));
    }

    #[test]
    fn prepare_mode_thresholds_and_progress_never_stop_mid_scan() {
        assert_eq!(PrepareMode::parse(None), PrepareMode::Full);
        assert_eq!(PrepareMode::parse(Some("fast")), PrepareMode::Fast);
        assert_eq!(PrepareMode::parse(Some(" BALANCED ")), PrepareMode::Balanced);
        assert_eq!(PrepareMode::parse(Some("unknown")), PrepareMode::Full);

        // Scanning phase (`missing == 0`) must never trigger early stop.
        let scanning = Far {
            looked: 500,
            missing: 0,
            first: 0,
            ..Far::default()
        };
        assert!(!scanning.target_reached(PrepareMode::Fast));
        assert!(!scanning.target_reached(PrepareMode::Balanced));

        // Compute still running (`first > 0`).
        let computing = Far {
            looked: 5000,
            missing: 1000,
            made: 20,
            work: 10_000,
            done: 1_200,
            early: 2_000,
            early_done: 1_000,
            first: 15,
        };
        assert!(!computing.target_reached(PrepareMode::Fast));
        assert!(!computing.target_reached(PrepareMode::Balanced));
        assert_eq!(computing.progress_for(PrepareMode::Fast), (1_000, 2_000));
        assert_eq!(computing.progress_for(PrepareMode::Balanced), (1_200, 4_000));
        assert_eq!(computing.progress_for(PrepareMode::Full), (1_200, 10_000));

        // Compute finished (`first == 0`), graphics still compiling: Fast ready, Balanced not yet.
        let compute_done = Far {
            first: 0,
            early_done: 2_000,
            done: 2_200,
            ..computing
        };
        assert!(compute_done.target_reached(PrepareMode::Fast));
        assert!(!compute_done.target_reached(PrepareMode::Balanced));
        assert!(!compute_done.target_reached(PrepareMode::Full));
        assert_eq!(compute_done.progress_for(PrepareMode::Fast), (2_000, 2_000));

        // Compute + 25% of graphics finished: Balanced ready too.
        let balanced_done = Far {
            done: 4_000,
            ..compute_done
        };
        assert!(balanced_done.target_reached(PrepareMode::Balanced));
        assert_eq!(balanced_done.progress_for(PrepareMode::Balanced), (4_000, 4_000));
    }

    #[test]
    fn partial_markers_satisfy_fast_and_balanced_without_claiming_full_done() {
        let at = Scratch::new("partial-markers");
        let (job, folder) = (job(&at.0), at.0.join("native"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(at.0.join("cache/pipelines/pc")).unwrap();
        std::fs::write(at.0.join("cache/pipelines/pc/pipelines.list"), b"x").unwrap();
        assert!(!job.is_ready(PrepareMode::Fast));

        let fp = job.fingerprint();
        std::fs::write(folder.join(DONE_FAST), &fp).unwrap();
        assert!(job.is_ready(PrepareMode::Fast));
        assert!(!job.is_ready(PrepareMode::Balanced));
        assert!(!job.is_ready(PrepareMode::Full));
        assert!(!job.is_done(), "native-later must still run after fast startup");

        std::fs::write(folder.join(DONE_BALANCED), &fp).unwrap();
        assert!(job.is_ready(PrepareMode::Fast));
        assert!(job.is_ready(PrepareMode::Balanced));
        assert!(!job.is_done());

        std::fs::write(folder.join(DONE), &fp).unwrap();
        assert!(job.is_done());
        assert!(job.is_ready(PrepareMode::Full));
    }

    #[test]
    fn a_job_comes_through_the_command_line() {
        for log in [None, Some(PathBuf::from("C:/logs/a b.log"))] {
            let job = Job {
                log,
                ..job(Path::new("C:/games"))
            };
            let given: Vec<_> = job
                .command("native-later")
                .unwrap()
                .get_args()
                .skip(1)
                .map(PathBuf::from)
                .collect();
            assert_eq!(Job::read(&given).unwrap(), job);
        }
        assert!(Job::read(&[]).is_err());
    }

    #[test]
    fn nomesh_artifacts_are_disjoint_from_hardware_even_for_the_same_adapter() {
        let at = Scratch::new("nomesh");
        let hardware = Job { card: "RTX, driver 1, programs for nvidia-32+half".into(), ..job(&at.0) };
        let forced = Job { card: format!("{}+without-mesh", hardware.card), ..hardware.clone() };
        assert_eq!(hardware.artifacts(), hardware.folder());
        assert_eq!(forced.artifacts(), hardware.folder().join("nomesh"));
        assert_ne!(hardware.fingerprint(), forced.fingerprint());
        assert_ne!(hardware.list_paths().next(), forced.list_paths().next());
        let mut command = Command::new(&forced.program);
        forced.apply_paths(&mut command);
        let pack = command.get_envs().find(|(k, _)| *k == "LARP_PC_RENDER_PACK").unwrap().1.unwrap();
        assert_eq!(Path::new(pack), forced.artifacts().join("render.pack"));
    }

    #[test]
    fn done_is_for_this_card_and_these_files_and_an_empty_cache_is_not() {
        let at = Scratch::new("done");
        let (job, folder) = (job(&at.0), at.0.join("native"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(at.0.join("cache/pipelines/pc")).unwrap();
        assert!(!job.has_list());
        std::fs::write(at.0.join("cache").join(LISTS[0]), b"VICPSOS1").unwrap();
        assert!(!job.has_list());
        std::fs::write(at.0.join("cache").join(LISTS[0]), b"VICPSOS1 and more").unwrap();
        assert!(!job.has_list());
        let valid = b"VICPSOS1\x0b\0\0\0\x01\x05abcdefgh\0";
        std::fs::write(at.0.join("cache").join(LISTS[0]), valid).unwrap();
        assert!(job.has_list());
        std::fs::write(
            folder.join(DONE),
            format!("{} 17", name("card one", &folder, job.steady)),
        )
        .unwrap();
        assert!(!job.is_done());
        std::fs::write(at.0.join("cache/pipelines/pc/pipelines.list"), b"x").unwrap();
        assert!(job.is_done());
        // A session that met a few more changes nothing; the first one, which met them all, does.
        std::fs::write(at.0.join("cache").join(LISTS[0]), vec![0; 100 << 10]).unwrap();
        assert!(job.is_done());
        std::fs::write(at.0.join("cache").join(LISTS[0]), vec![0; 1 << 20]).unwrap();
        assert!(!job.is_done());
        std::fs::write(at.0.join("cache").join(LISTS[0]), b"VICPSOS1 and more").unwrap();
        assert!(
            !Job {
                card: "card two".into(),
                ..job
            }
            .is_done()
        );
        let before = name("card", &folder, false);
        assert_eq!(before, name("card", &folder, false));
        assert_ne!(before, name("card, driver 2", &folder, false));
        std::fs::write(folder.join("render.pack"), b"x").unwrap();
        assert_ne!(before, name("card", &folder, false));
    }

    #[test]
    fn steady_light_matches_play_even_without_the_interactive_settings_loader() {
        assert!(!steady_light("", None));
        assert!(steady_light("", Some("yes")));
        assert!(!steady_light(
            "steady_indirect_light = off ; disabled",
            Some("on")
        ));
        assert!(steady_light(
            "steady_indirect_light = 1.0\nsteady_indirect_light = bad",
            None
        ));
        assert!(!steady_light(
            "steady_indirect_light = on\nsteady_indirect_light = default",
            None
        ));
        let at = Scratch::new("steady");
        assert_ne!(name("card", &at.0, true), name("card", &at.0, false));
    }

    #[test]
    fn steadier_leaves_are_part_of_what_the_pipelines_are_made_for() {
        assert!(!steady_leaves_asked(None));
        assert!(
            !["", "0", "off", "false", "2"]
                .iter()
                .any(|said| steady_leaves_asked(Some(said)))
        );
        assert!(
            ["1", " On ", "true", "yes"]
                .iter()
                .all(|said| steady_leaves_asked(Some(said)))
        );
        let at = Scratch::new("leaves");
        let [off, on] = [false, true].map(|leaves| name_with("card", &at.0, true, leaves));
        assert_ne!(off, on);
        // Nobody who did not ask for them prepares anew.
        let file = |name: &str| {
            let is = std::fs::metadata(at.0.join(name)).ok();
            format!("{} 0", is.map_or(0, |m| m.len()))
        };
        let before = [
            "card",
            &at.0.to_string_lossy(),
            &file("render.pack"),
            &file("render.pipelines"),
            &file("D3D12/D3D12Core.dll"),
            "steady=1",
        ]
        .join("\n");
        assert_eq!(off, blake3::hash(before.as_bytes()).to_hex().to_string());
    }

    /// The other process of the test below: this test program once more, which does what the game's does with the page.
    #[test]
    fn stands_in_for_the_program_that_compiles() {
        let Ok(how) = std::env::var("LEEK_TEST_COMPILES") else {
            return;
        };
        if let Some(marks) = how.strip_prefix("crashes ") {
            let (_, folder) = marks.split_once(' ').unwrap();
            let first = std::fs::read_dir(folder).unwrap().count() == 0;
            assert_eq!(
                std::env::var("LARP_PC_RENDER_AGAIN").ok().as_deref(),
                first.then_some("clear")
            );
        }
        let handle = std::env::var(SHARED)
            .unwrap()
            .split_once(',')
            .unwrap()
            .0
            .parse::<usize>()
            .unwrap();
        // SAFETY: the handle this process inherited, and a view of all of it.
        let sheet = unsafe {
            &*MapViewOfFile(
                handle as HANDLE,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                size_of::<Sheet>(),
            )
            .Value
            .cast::<Sheet>()
        };
        for made in 0..=4 {
            sheet
                .early_done
                .store((made * 10).min(20), Ordering::Release);
            [100, 4, made, 40, made * 10, 20, 2u32.saturating_sub(made)]
                .iter()
                .zip(&sheet.far)
                .for_each(|(n, to)| to.store(*n, Ordering::Release));
            std::thread::sleep(Duration::from_millis(500));
            if sheet.stop.load(Ordering::Acquire) != 0 {
                return;
            }
        }
        assert_ne!(how, "fails");
        if let Some(marks) = how.strip_prefix("crashes ") {
            // So many times, and each finds one pipeline out.
            let (times, folder) = marks.split_once(' ').unwrap();
            let before = std::fs::read_dir(folder).unwrap().count();
            if before < times.parse().unwrap() {
                std::fs::write(Path::new(folder).join(before.to_string()), b"").unwrap();
                sheet.listed.fetch_add(1, Ordering::Release);
                std::process::exit(0xc000_0005_u32 as i32);
            }
        }
        sheet.whole.store(1, Ordering::Release);
    }

    #[test]
    fn a_start_without_a_list_is_through_when_all_it_found_is_made() {
        let far = |looked, missing, made| Far {
            looked,
            missing,
            made,
            ..Far::default()
        };
        assert!(far(9, 9, 9).all_made() && far(9, 0, 0).all_made());
        // Broken off, or ended before it had looked.
        assert!(!far(9, 9, 8).all_made() && !far(0, 0, 0).all_made());
    }

    #[test]
    fn the_other_process_says_how_far_it_is_and_stops_when_asked() {
        let other = |how: &str| {
            let mut other = Command::new(std::env::current_exe().unwrap());
            other
                .args([
                    "--exact",
                    "native::prepare::tests::stands_in_for_the_program_that_compiles",
                ])
                .env("LEEK_TEST_COMPILES", how);
            other.stdout(Stdio::null()).stderr(Stdio::null());
            if how.starts_with("crashes ") {
                other.env("LARP_PC_RENDER_AGAIN", "clear");
            }
            other
        };
        let heard = RefCell::new(Vec::new());
        assert!(
            with_sheet(other("all"), &|far| (heard.borrow_mut().push(far), true).1)
                .1
                .unwrap()
        );
        assert_eq!(
            heard.borrow().last(),
            Some(&Far {
                looked: 100,
                missing: 4,
                made: 4,
                work: 40,
                done: 40,
                early: 20,
                early_done: 20,
                first: 0
            })
        );
        assert!(
            heard
                .borrow()
                .iter()
                .any(|far| far.made == 1 && far.first == 1)
        );
        assert!(!with_sheet(other("all"), &|far| far.made < 1).1.unwrap());
        let (crashes, came) = with_sheet(other("fails"), &|_| true);
        assert!(crashes == 0 && came.is_err());
        // One that crashes is started again, and all of them count together; not when it was to stop.
        let at = Scratch::new("crashes");
        std::fs::create_dir_all(&at.0).unwrap();
        let how = format!("crashes 2 {}", at.0.display());
        heard.borrow_mut().clear();
        let (crashes, came) =
            with_sheet(other(&how), &|far| (heard.borrow_mut().push(far), true).1);
        assert_eq!((crashes, came.unwrap()), (2, true));
        assert_eq!(
            heard.borrow().last(),
            Some(&Far {
                looked: 100,
                missing: 12,
                made: 12,
                work: 120,
                done: 120,
                early: 60,
                early_done: 60,
                first: 0
            })
        );
        assert!(
            heard.borrow().is_sorted_by_key(|far| far.done),
            "it never goes back"
        );
    }

    #[test]
    fn crashes_are_told_from_other_ends_and_have_a_limit() {
        use std::os::windows::process::ExitStatusExt;
        let ended = |code: u32| crashed(ExitStatus::from_raw(code));
        assert!(
            [0xc000_0005, 0xc000_0409, 0xc000_00fd]
                .into_iter()
                .all(ended)
        );
        // By us or the player, a console that was closed, the end of the session, an error of its own.
        assert!(
            ![0, 1, 101, 0x4001_0004, 0xc000_013a, 0xc000_026b]
                .into_iter()
                .any(ended)
        );
        let made = |made| Far {
            looked: 9,
            missing: 9,
            made,
            ..Far::default()
        };
        // Nothing comes of it: a few times.
        let mut runs = Runs::default();
        assert_eq!(
            [made(5), made(0), made(0), made(0)].map(|far| runs.again(far, 0)),
            [true, true, true, false]
        );
        // One pipeline after another is found, or something is made each time: longer, but not for ever.
        let mut runs = Runs::default();
        assert_eq!(
            (1..100).take_while(|n| runs.again(made(0), n / 2)).count(),
            29
        );
        let mut runs = Runs::default();
        assert_eq!((1..100).take_while(|_| runs.again(made(1), 0)).count(), 29);
    }

    #[test]
    fn the_pipelines_a_driver_crashes_on_are_named() {
        assert_eq!(
            broken("for a card\n05 compute 07\n"),
            [
                "native         1 pipelines are left out, because this driver's compiler crashes on them:",
                "native         left out: 05 compute 07",
            ]
        );
        assert!(broken("").len() == 1 && broken(&"x\n".repeat(100)).len() == 41);
    }

    #[test]
    fn the_next_start_has_the_one_in_the_background_stop() {
        let at = Scratch::new("later");
        let folder = at.0.clone();
        stop_later(&folder).unwrap();
        let lock = held(&folder.join(LOCK)).unwrap();
        assert!(preparing(&folder.join(LOCK)));
        let stop = folder.join(STOP);
        let other = std::thread::spawn(move || {
            while !stop.exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(lock);
        });
        stop_later(&folder).unwrap();
        other.join().unwrap();
        assert!(!preparing(&folder.join(LOCK)) && !folder.join(STOP).exists());
    }

    #[test]
    fn a_slow_background_worker_cannot_miss_an_immediate_restart() {
        const MARKER: &str = "LEEK_TEST_BACKGROUND";
        if let Some(at) = std::env::var_os(MARKER) {
            let job = job(Path::new(&at));
            let folder = job.folder();
            // Do not begin the worker until the next start has already requested its stop.
            let began = Instant::now();
            while !folder.join(STOP).exists() {
                assert!(began.elapsed() < PATIENCE);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(check_background_lock(Path::new(&at)).is_err());
            assert_eq!(job.behind_the_game().unwrap(), 0);
            std::fs::write(folder.join("stopped"), []).unwrap();
            return;
        }
        let at = Scratch::new("background handoff");
        let folder = at.0.join("native");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(STOP), b"stale").unwrap();
        let mut other = Command::new(std::env::current_exe().unwrap());
        other
            .args([
                "--exact",
                "native::prepare::tests::a_slow_background_worker_cannot_miss_an_immediate_restart",
            ])
            .env(MARKER, &at.0);
        let mut child = spawn_later(&folder, other).unwrap();
        assert!(preparing(&folder.join(LOCK)) && !folder.join(STOP).exists());
        stop_later(&folder).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(folder.join("stopped").is_file() && !folder.join(STOP).exists());
        assert!(spawn_later(&folder, Command::new(folder.join("missing.exe"))).is_err());
        assert!(!preparing(&folder.join(LOCK)));
    }
}
