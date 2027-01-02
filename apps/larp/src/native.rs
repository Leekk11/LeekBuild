//! Leek Build's optional Native renderer. The Classic starter stays alive while the
//! generated program (including any restarts) runs. The launcher reads stage updates
//! from stderr. Preparation never enters Classic's mod loader or either gameplay path.
//!
//! Adapted from Darner and recompdev's v1.0.0 integration (GPL-3.0-or-later).

mod card;
mod control;
mod follow;
mod list;
mod making;
mod modpacks;
mod parts;
mod preflight;
mod prepare;
mod programs;
mod rr;
mod saves;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use control::{Cancelled, Stop};
pub(crate) use list::run as pipeline_list;
pub(crate) use saves::alone as alone_with_the_saves;

const ENGINE: &str = "LARP_ENGINE";
const GAME: &str = "game_scarlett_master.exe";
const PROGRAM: &str = "leek_build.exe";
pub(crate) const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const TITLE: &str = "7952987A";
const PROGRAMS: u64 = 512 << 20;
const SPARE: u64 = 4 << 30;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BEGINS: &str = "everything is in place; the game begins";
const START: Duration = Duration::from_secs(90);
const WATCHED: Duration = Duration::from_secs(10);
const CHOSEN: &str = "native: classic chosen by the player";

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum Engine {
    Classic,
    Native,
}

fn selected(cli: Option<Engine>, env: Option<&str>) -> Engine {
    cli.unwrap_or_else(|| {
        if env.is_some_and(|s| s.trim().eq_ignore_ascii_case("native")) {
            Engine::Native
        } else {
            Engine::Classic
        }
    })
}

pub(crate) fn requested(cli: Option<Engine>) -> bool {
    selected(cli, std::env::var(ENGINE).ok().as_deref()) == Engine::Native
}

pub(crate) struct Run<'a> {
    pub(crate) game: &'a Path,
    pub(crate) series_s: bool,
    pub(crate) stream_budget: Option<u64>,
    pub(crate) card_budget: Option<u64>,
    pub(crate) arguments: &'a [String],
}

pub(crate) enum Start {
    Over(i32),
    Classic,
}

#[derive(Clone, Copy)]
enum Action {
    Play,
    Prepare { jobs: Option<usize>, rebuild: bool },
}

pub(crate) fn start(run: &Run, cli: Option<Engine>) -> Result<Start> {
    // A Classic process that is resuming itself must not change engines midway through a restart.
    if !requested(cli) || std::env::var_os("LARP_RELAUNCHED_FROM").is_some() {
        if let Some(root) = std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(Path::parent)
        {
            prepare::stop_later(&root.join("native"))?;
        }
        return Ok(Start::Classic);
    }
    launch(run, Action::Play)
}

pub(crate) fn prepare_shaders(
    paths: &[PathBuf],
    console: crate::Console,
    jobs: Option<usize>,
    rebuild: bool,
) -> Result<()> {
    let config = larp_core::Config::load()?;
    let game = resolve_game_exe(paths, config.game_dir.as_deref())?;
    let run = Run {
        game: &game,
        series_s: matches!(console, crate::Console::SeriesS),
        stream_budget: None,
        card_budget: None,
        arguments: &[],
    };
    match launch(&run, Action::Prepare { jobs, rebuild })? {
        Start::Over(0) => Ok(()),
        _ => bail!("Native shader preparation did not finish"),
    }
}

fn resolve_game_exe(paths: &[PathBuf], fallback_dir: Option<&Path>) -> Result<PathBuf> {
    match paths {
        [path] if path.is_file() => Ok(path.clone()),
        [path] => Ok(path.join(GAME)),
        [] => Ok(fallback_dir
            .context("no game folder given and LARP_GAME_DIR is not set")?
            .join(GAME)),
        _ => bail!("Native preparation takes one game folder or executable"),
    }
}

fn launch(run: &Run, action: Action) -> Result<Start> {
    let starter = std::env::current_exe()?;
    let beside = starter.parent().context("the folder of leek_build.exe")?;
    let folder = beside.join("native");
    let stop = Stop::local(&folder);
    let result = choose(run, action, beside, &folder, &stop);
    stop.acknowledge();
    match result {
        Err(e) if e.is::<Cancelled>() => {
            eprintln!("native: cancelled");
            Ok(Start::Over(0))
        }
        Err(e) => {
            eprintln!("native: error {e:#}");
            Err(e.context(
                "Leek Build Native could not start. Check the installation or select Classic",
            ))
        }
        other => other,
    }
}

fn choose(run: &Run, action: Action, beside: &Path, folder: &Path, stop: &Stop) -> Result<Start> {
    stop.check()?;
    parts::check(folder)?;
    let mut config = larp_core::Config::load()?;
    // The Native process changes working directory. Resolve the paths relative to the starter once.
    let game = std::path::absolute(run.game)?;
    config.cache_dir = std::path::absolute(&config.cache_dir)?;
    config.data_dir = std::path::absolute(&config.data_dir)?;
    for path in [folder, &config.data_dir, &config.cache_dir] {
        larp_core::ensure_outside_repo(path)?;
    }
    let title = game.parent().context("the game's folder")?;
    let run = Run {
        game: &game,
        ..*run
    };
    let _lock = control::exclusive(folder)?;
    prepare::stop_later(folder)?;
    ensure!(
        !runs(&folder.join(PROGRAM)),
        "the Native game is still running. Close it before starting another session"
    );
    verify_game(&game)?;
    stop.check()?;
    let settings = config.data_dir.join(TITLE).join("settings.ini");
    let menu = settings.with_file_name("menu_style.ini");
    let jobs = match action {
        Action::Prepare { jobs: Some(n), .. } if n > 0 => Some(n),
        _ => std::env::var("LARP_PRELOAD_JOBS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| kept(&menu, "preload_workers"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0),
    };
    let threads = jobs.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(4, usize::from)
            .saturating_sub(2)
    });
    let threads = larp_pack::worker_limit(threads);
    let options = card::options(
        &settings_text(&settings),
        std::env::var("LARP_CVV").ok().as_deref(),
        std::env::var("LARP_ADAPTER").ok().as_deref(),
    );
    let own = std::env::var_os("LARP_LOG_FILE")
        .filter(|name| !name.is_empty())
        .map(std::path::absolute)
        .transpose()?;
    let logs = Logs {
        log: log_beside(
            own.as_deref()
                .unwrap_or(&settings.with_file_name("logs").join("leek_build.log")),
        ),
        said_here: own.is_none(),
    };
    let mods = mods_dir()?;
    let native = Native {
        run: &run,
        title,
        beside,
        folder,
        logs: &logs,
        config: &config,
        threads,
        options,
        mods,
    };
    native.go(action, stop)
}

fn verify_game(game: &Path) -> Result<()> {
    let file = std::fs::File::open(game).with_context(|| format!("reading {}", game.display()))?;
    let build = blake3::Hasher::new()
        .update_reader(file)?
        .finalize()
        .to_hex();
    ensure!(
        build.as_str() == BUILD,
        "unsupported retail game. Expected BLAKE3 {BUILD}, found {build}"
    );
    ensure!(
        game.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(GAME)),
        "Native requires the original filename {GAME}"
    );
    Ok(())
}

fn progress(stage: &str, done: u64, total: u64) {
    eprintln!("native: progress {stage} {done} {total}");
}

/// What a file of `key = value` lines says of a key. The last line counts, as for whoever else reads these files.
fn kept(file: &Path, key: &str) -> Option<String> {
    let text = std::fs::read(file).ok()?;
    let text = String::from_utf8_lossy(&text);
    let lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| line.split_once('='));
    lines
        .filter(|(k, _)| k.trim() == key)
        .last()
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn settings_text(path: &Path) -> String {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return String::new(),
        Err(e) => {
            tracing::warn!("could not read {}: {e}", path.display());
            return String::new();
        }
    };
    let wide = |read: fn([u8; 2]) -> u16| {
        String::from_utf16_lossy(
            &bytes[2..]
                .as_chunks()
                .0
                .iter()
                .map(|&pair| read(pair))
                .collect::<Vec<_>>(),
        )
    };
    match bytes[..] {
        [0xff, 0xfe, ..] => wide(u16::from_le_bytes),
        [0xfe, 0xff, ..] => wide(u16::from_be_bytes),
        _ => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Where the native program writes its log.
struct Logs {
    log: PathBuf,
    /// It goes on this process' own output as well. Not where that has a log file: whoever named it, as the launcher does, reads the one beside it.
    said_here: bool,
}

/// The native program's log for a start whose own is `log`. (The launcher's `native.rs` looks for it by this name.)
fn log_beside(log: &Path) -> PathBuf {
    log.with_file_name(format!(
        "{}-native.log",
        log.file_stem().unwrap_or_default().to_string_lossy()
    ))
}

struct Native<'a> {
    run: &'a Run<'a>,
    /// The game's folder.
    title: &'a Path,
    /// That of `leek_build.exe`, and `native` in it.
    beside: &'a Path,
    folder: &'a Path,
    logs: &'a Logs,
    config: &'a larp_core::Config,
    threads: usize,
    options: card::Options,
    mods: Option<PathBuf>,
}

// Resolve relative paths in the starter's working directory once. The maker,
// shader overlays and game must agree even after the child changes directory.
fn mods_dir() -> std::io::Result<Option<PathBuf>> {
    std::env::var_os("LARP_MODS_DIR")
        .filter(|p| !p.is_empty())
        .map(std::path::absolute)
        .transpose()
}

// Match Native's render/unlock.rs. A switch is not a relative DLL path.
fn unlocker_path(value: &str) -> Option<&Path> {
    let value = value.trim();
    match value.to_ascii_lowercase().as_str() {
        "" | "auto" | "0" | "1" | "false" | "true" | "off" | "on" => None,
        _ => Some(Path::new(value)),
    }
}

// The standalone FasterMP host looks for the original game file in the
// command line or LARP_GAME_EXE. Native's own exe is a different file.
// Follow the loader's first-copy-wins order, including its working directory.
fn configure_fastermp(
    child: &mut Command,
    game: &Path,
    root: &Path,
    native: &Path,
    log: &Path,
    named: Option<&Path>,
    disabled: bool,
) -> std::io::Result<()> {
    child.env_remove("LEEK_FMP_PAIR");
    if disabled {
        return Ok(());
    }
    let dirs: Vec<_> = named
        .into_iter()
        .map(Path::to_owned)
        .chain([root.join("mods"), native.join("mods")])
        .collect();
    if dirs.iter().any(|d| larp_modman::is_all_off(d)) {
        return Ok(());
    }
    let first = |file: &str| dirs.iter().find(|dir| dir.join(file).is_file());
    match (first("sixm_host.dll"), first("sixm.dll")) {
        (None, None) => {}
        (Some(host), Some(client)) if host == client => {
            let folder = std::path::absolute(host)?;
            child
                .env("LARP_GAME_EXE", std::path::absolute(game)?)
                .env("LARP_MODS", &folder)
                .env("LEEK_FMP_PAIR", &folder)
                .env("SIXM_CLIENT_DLL", folder.join("sixm.dll"))
                .env(
                    "SIXM_HOST_LOG",
                    std::path::absolute(log)?.with_file_name("sixm-host.log"),
                );
            println!(
                "native         FasterMP: passing original game path and mods folder to Native"
            );
        }
        _ => println!(
            "native         FasterMP: put sixm_host.dll and sixm.dll together in one active mods folder; check for older copies"
        ),
    }
    Ok(())
}

impl Native<'_> {
    fn go(&self, action: Action, stop: &Stop) -> Result<Start> {
        let standalone = matches!(action, Action::Prepare { .. });
        let rebuild = matches!(action, Action::Prepare { rebuild: true, .. });
        let (game, folder, config) = (self.run.game, self.folder, self.config);
        room_for(folder, PROGRAMS, "the Native program")?;
        parts::probe_runtime(self.beside)?;
        let preflight::Selected {
            luid,
            description: card,
            upload,
        } = preflight::ask(self.options, stop)?;
        eprintln!("native: {card}, LUID {luid:016x}, {upload}");
        let kind = preflight::kind(&card);
        let made_for = format!("{BUILD} {kind}");
        let by = made_by(kind)?;
        let source = making::Source {
            build: &made_for,
            by: &by,
        };
        let logs = self.logs.log.parent().context("the log's folder")?;
        larp_core::ensure_outside_repo(logs)?;
        std::fs::create_dir_all(logs).with_context(|| format!("creating {}", logs.display()))?;
        let log = self.logs.log.with_file_name(format!(
            "{}-pipelines.log",
            self.logs
                .log
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
        ));
        let program = folder.join(PROGRAM);
        let job = prepare::Job {
            program: program.clone(),
            threads: self.threads,
            log: Some(log),
            cache: programs::directory(&config.cache_dir, &card),
            card,
            steady: prepare::steady_light(
                &settings_text(&config.data_dir.join(TITLE).join("settings.ini")),
                std::env::var("LARP_STEADY_INDIRECT_LIGHT").ok().as_deref(),
            ),
        };
        let artifacts = job.artifacts();
        if artifacts != folder {
            larp_core::ensure_outside_repo(&artifacts)?;
            std::fs::create_dir_all(&artifacts)?;
        }
        let folder = artifacts.as_path();
        let prepare_mode = prepare::PrepareMode::from_env();
        let missing = rebuild || !making::missing(folder, &source, &making::STEPS).is_empty();
        let list = list::lists_in(&job.cache.join("pipelines"));
        let compile = rebuild
            || missing
            || !list::has_record(&folder.join(making::LIST))
            || !job.is_ready(prepare_mode);
        if compile {
            job.check_room()?;
        }
        if missing {
            let mut other = Command::new(std::env::current_exe()?);
            other
                .arg("native-make")
                .args([game, folder])
                .args([
                    source.build,
                    source.by,
                    if rebuild { "rebuild" } else { "update" },
                ])
                .env("LARP_PRELOAD_JOBS", self.threads.to_string())
                .env_remove(CLASSICS_SWITCH)
                .env_remove("LARP_LOG_FILE");
            stop.worker(&mut other, "Native shader conversion", Duration::ZERO)?;
            ensure!(
                making::missing(folder, &source, &making::STEPS).is_empty(),
                "render.pack is incomplete after conversion"
            );
        }
        stop.check()?;
        room_for(folder, PROGRAMS, "the Native program")?;
        make_list(folder, game, &list, rebuild)?;
        let system =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
                .join("System32");
        parts::cpp_runtime(self.folder, self.title, &system)?;
        stop.check()?;
        self.make_program(&program, stop)?;
        stop.check()?;
        if compile || !job.is_ready(prepare_mode) {
            job.check_room()?;
            let mut other = job.command("native-prepare")?;
            self.around(&mut other, luid);
            job.apply_paths(&mut other);
            other
                .env(prepare::PREPARE_MODE_ENV, prepare_mode.as_str())
                .arg(std::process::id().to_string())
                .arg(if rebuild { "rebuild" } else { "update" });
            stop.worker(
                &mut other,
                "Native pipeline compilation",
                Duration::from_secs(15),
            )?;
        }
        stop.check()?;
        let overlays = modpacks::prepare(
            self.beside,
            folder,
            self.mods.as_deref(),
            preflight::kind(&job.card),
        );
        stop.check()?;
        if standalone {
            eprintln!("native: shader preparation finished");
            return Ok(Start::Over(0));
        }
        self.play(&program, &job, prepare_mode, luid, &overlays, stop)
    }

    fn make_program(&self, program: &Path, stop: &Stop) -> Result<()> {
        let name = program_name(program, env!("LEEK_BUILD_ID"));
        let mut maker = Command::new(self.folder.join(parts::MAKER));
        configure_fastermp(
            &mut maker,
            self.run.game,
            self.beside,
            self.folder,
            &self.logs.log,
            self.mods.as_deref(),
            larp_modman::env_off(),
        )?;
        maker
            .arg("pc-program")
            .args([self.run.game, program])
            .arg(&name);
        stop.worker(&mut maker, "creating native/leek_build.exe", Duration::ZERO)?;
        ensure!(
            program.is_file(),
            "the Native maker did not produce {}",
            program.display()
        );
        Ok(())
    }

    /// Where everything is, for whatever runs the game's program: the same folders as this process has, by whichever way it found them.
    fn around(&self, run: &mut Command, luid: u64) {
        run.current_dir(self.folder)
            .env(card::ADAPTER_LUID, format!("{luid:016x}"))
            .env("LARP_GAME_DIR", self.title)
            .env("LARP_DATA_DIR", &self.config.data_dir)
            .env("LARP_CACHE_DIR", &self.config.cache_dir)
            .env_remove("LARP_LOG_FILE")
            // A stale developer override must never bypass the verified pack or its list.
            .env("LARP_PC_RENDER_PACK", self.folder.join("render.pack"))
            .env_remove("LARP_PC_RENDER_COMPILE")
            .env_remove("LARP_PC_RENDER_AGAIN")
            .env_remove("LEEK_SHARED");
        // Desktop shortcuts and command-line launches may supply relative paths. Resolve them
        // before changing the child working directory, even for optional models and bindings.
        if let Some(mods) = &self.mods {
            run.env("LARP_MODS_DIR", mods);
        }
        for key in [
            "LARP_MNK_BINDINGS",
            "LARP_SDL_PATH",
            "LARP_DLSS_PATH",
            "LARP_FSR_PATH",
            "LARP_XESS_PATH",
            "LARP_STREAMLINE_DIR",
            "LARP_DLSS_INT8_DIR",
        ] {
            if let Some(path) = std::env::var_os(key).filter(|value| !value.is_empty())
                && let Ok(path) = std::path::absolute(path)
            {
                run.env(key, path);
            }
        }
        if let Ok(value) = std::env::var("LARP_MFG_UNLOCKER")
            && let Some(path) = unlocker_path(&value)
            && let Ok(path) = std::path::absolute(path)
        {
            run.env("LARP_MFG_UNLOCKER", path);
        }
        // (What the launcher names anyway; for a start without it.)
        let unset =
            |variable: &str| std::env::var_os(variable).is_none_or(|value| value.is_empty());
        for (variable, name) in [
            ("LARP_DLSS_PATH", "dlss"),
            ("LARP_FSR_PATH", "fsr"),
            ("LARP_XESS_PATH", "xess"),
            ("LARP_STREAMLINE_DIR", "streamline"),
        ] {
            let models = self.beside.join(name);
            if unset(variable) && models.is_dir() {
                run.env(variable, models);
            }
        }
        // One file of keys for both engines: the one beside `leek_build.exe`, where there is one.
        let keys = self.beside.join("bindings.ini");
        if unset("LARP_MNK_BINDINGS") && keys.is_file() {
            run.env("LARP_MNK_BINDINGS", keys);
        }
        rr::forward(
            run,
            unset("LARP_DLSS_RR_PRESET"),
            std::env::var("LARP_RR_PRESET").ok().as_deref(),
        );
        // What `leek_build run` takes on its command line, where the environment says nothing. (Series X is what the program takes for itself.)
        let given = [
            (
                "LARP_CONSOLE",
                Some(
                    if self.run.series_s {
                        "series-s"
                    } else {
                        "series-x"
                    }
                    .to_owned(),
                ),
            ),
            (
                "LARP_STREAM_BUDGET_MB",
                self.run.stream_budget.map(|mb| mb.to_string()),
            ),
            (
                "LARP_CARD_BUDGET_MB",
                self.run.card_budget.map(|mb| mb.to_string()),
            ),
        ];
        for (variable, value) in given {
            if let Some(value) = value.filter(|_| unset(variable)) {
                run.env(variable, value);
            }
        }
    }

    fn play(
        &self,
        program: &Path,
        job: &prepare::Job,
        prepare_mode: prepare::PrepareMode,
        luid: u64,
        overlays: &str,
        stop: &Stop,
    ) -> Result<Start> {
        let mut run = Command::new(program);
        self.around(&mut run, luid);
        job.apply_paths(&mut run);
        if prepare_mode != prepare::PrepareMode::Full
            && !job.is_done()
            && std::env::var_os("LARP_PC_RENDER_PREPARE").is_none()
        {
            // Fast/Balanced already compiled critical compute pipelines; skip leek_native's
            // own blocking pre-play wait screen so the game starts immediately, and let
            // `native-later` finish remaining graphics pipelines after play.
            run.env("LARP_PC_RENDER_PREPARE", "0");
        }
        run.env("LEEK_MOD_OVERLAYS", overlays);
        configure_fastermp(
            &mut run,
            self.run.game,
            self.beside,
            self.folder,
            &self.logs.log,
            self.mods.as_deref(),
            larp_modman::env_off(),
        )?;
        run.args(self.run.arguments).env_remove(ENGINE);
        let log = self.logs.log.clone();
        forget_logs(&log);
        run.env("LARP_LOG_FILE", &log).stdin(Stdio::null());
        if !self.logs.said_here {
            run.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let tether = follow::Tether::new()?;
        tether.tie(&mut run);
        stop.check()?;
        let mut running = run
            .spawn()
            .with_context(|| format!("starting {}", program.display()))?;
        eprintln!("native: running {}", running.id());
        println!(
            "native         {} (log {})",
            program.display(),
            log.display()
        );
        let code = match watch(&mut running, &log, stop)? {
            Watched::Runs => tether.follow(running, program, stop)?,
            Watched::Over => 0,
        };
        stop.check()?;
        if tether.wants_classic() {
            eprintln!("{CHOSEN}");
            return Ok(Start::Classic);
        }
        // Refresh the list after a session with newly seen pipelines. Never compile in parallel with gameplay.
        if code == 0 && !job.is_done() {
            let mut other = job.command("native-later")?;
            self.around(&mut other, luid);
            job.apply_paths(&mut other);
            follow::keep_our_output();
            if let Err(e) = prepare::spawn_later(self.folder, other) {
                eprintln!("native: pipeline updates deferred until next start ({e})");
            }
        }
        println!("title exited with {code}");
        Ok(Start::Over(code))
    }
}

/// The logs of the last session's further starts (`x-again2.log`) go with the first one's, which this session writes anew.
fn forget_logs(log: &Path) {
    let first = format!(
        "{}-again",
        log.file_stem().unwrap_or_default().to_string_lossy()
    );
    for old in log
        .parent()
        .and_then(|logs| std::fs::read_dir(logs).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = old.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_prefix(&*first)?.strip_suffix(".log"));
        if number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            let _ = std::fs::remove_file(old.path());
        }
    }
}

enum Watched {
    /// It has begun.
    Runs,
    /// It ended in good order before: another one runs already, and is in front now.
    Over,
}

/// Waits until the game has begun. `Err`: it ended before.
fn watch(game: &mut std::process::Child, log: &Path, stop: &Stop) -> Result<Watched> {
    let started = Instant::now();
    let mut begun = None::<Instant>;
    while begun.map_or(started.elapsed() < START, |begun| begun.elapsed() < WATCHED) {
        stop.check()?;
        if let Some(ended) = game.try_wait()? {
            if ended.success() {
                // (One that has begun may have begun anew already.)
                return Ok(if begun.is_some() || has_begun(log) {
                    Watched::Runs
                } else {
                    Watched::Over
                });
            }
            let why = std::fs::read_to_string(log)
                .ok()
                .and_then(|log| cannot(&log))
                .unwrap_or_else(|| ended.to_string());
            bail!(
                "the game ended while starting: {why} (its log: {})",
                log.display()
            );
        }
        if begun.is_none() && has_begun(log) {
            begun = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(Watched::Runs)
}

fn has_begun(log: &Path) -> bool {
    std::fs::read_to_string(log).is_ok_and(|text| text.contains(BEGINS))
}

/// Why the program's log says that the game cannot start.
fn cannot(log: &str) -> Option<String> {
    log.lines().rev().find_map(|line| {
        Some(
            line.split_once("the game cannot start: ")?
                .1
                .trim()
                .to_owned(),
        )
    })
}

fn make_list(folder: &Path, game: &Path, from: &[PathBuf], rebuild: bool) -> Result<()> {
    if let Some(what) = making::list(folder, game, from, Some(list::STARTER_LIST), rebuild)? {
        eprintln!("native: made {} ({what})", making::LIST);
    }
    ensure!(
        list::has_record(&folder.join(making::LIST)),
        "render.pipelines is missing or incomplete"
    );
    Ok(())
}

const MADE_BY: &str = "made by: ";
const CLASSICS_SWITCH: &str = "LARP_PROMOTE_BINDINGS";

fn made_by(card: &str) -> Result<String> {
    use std::os::windows::process::CommandExt;
    let output = Command::new(std::env::current_exe()?)
        .args(["native-by", card])
        .env_remove("LARP_LOG_FILE")
        .env_remove(CLASSICS_SWITCH)
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    read_by(&String::from_utf8_lossy(&output.stdout)).with_context(|| {
        format!(
            "identifying the Native shader maker ({})",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })
}

fn read_by(said: &str) -> Option<String> {
    let by = said
        .lines()
        .find_map(|line| line.strip_prefix(MADE_BY))?
        .trim();
    (by.len() == 16 && by.bytes().all(|b| b.is_ascii_hexdigit())).then(|| by.to_owned())
}

/// Whether the program is running: Windows lets nobody write a file that is.
fn runs(program: &Path) -> bool {
    const SHARING_VIOLATION: i32 = 32;
    std::fs::OpenOptions::new()
        .write(true)
        .open(program)
        .is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
}

/// Internal commands use separate address spaces for probing, translation and driver compilation.
pub(crate) fn helper() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    let what = args.next()?;
    let what = what.to_str().filter(|name| name.starts_with("native-"))?;
    let args: Vec<PathBuf> = args.map(PathBuf::from).collect();
    let came = match (what, &args[..]) {
        ("native-card", []) => {
            println!("{}", preflight::look());
            Ok(0)
        }
        ("native-by", [card]) => programs::by(&card.to_string_lossy()).map(|by| {
            println!("{MADE_BY}{by}");
            0
        }),
        ("native-make", [game, folder, build, by, mode]) => (|| {
            larp_core::ensure_outside_repo(folder)?;
            verify_game(game)?;
            let build = build.to_string_lossy();
            let by = by.to_string_lossy();
            let kind = build
                .strip_prefix(BUILD)
                .and_then(|s| s.strip_prefix(' '))
                .context("unexpected Native build")?;
            ensure!(
                programs::by(kind)? == by,
                "Native shader maker changed during preparation"
            );
            let source = making::Source {
                build: &build,
                by: &by,
            };
            making::build(
                game,
                folder,
                &source,
                &making::STEPS,
                mode == Path::new("rebuild"),
            )?;
            Ok(0)
        })(),
        ("native-prepare", [args @ .., pid, mode]) => prepare::Job::read(args).and_then(|job| {
            let stop = Stop::for_pid(
                job.program.parent().context("missing Native folder")?,
                pid.to_string_lossy().parse()?,
            );
            job.before_play(
                &stop,
                mode == Path::new("rebuild"),
                prepare::PrepareMode::from_env(),
            )
        }),
        ("native-later", job) => prepare::Job::read(job).and_then(|job| job.behind_the_game()),
        _ => return None,
    };
    Some(came.unwrap_or_else(|why| {
        if !why.is::<Cancelled>() {
            eprintln!("native: error {why:#}");
        }
        1
    }))
}

/// The command line of this start. Usually its own; but the native program, asked by the player for the classic version, starts `leek_build.exe` with
/// nothing but the game's own arguments (`native/`'s `system::ending`). `None`: a start that still waits for that game takes it from here.
pub(crate) fn arguments() -> Option<Vec<OsString>> {
    let own: Vec<OsString> = std::env::args_os().collect();
    if std::env::var_os(follow::CLASSIC).is_none() {
        return Some(own);
    }
    // SAFETY: the process' first thread, before any other.
    unsafe { std::env::remove_var(follow::CLASSIC) };
    if follow::somebody_waits() {
        return None;
    }
    let game = PathBuf::from(std::env::var_os("LARP_GAME_DIR").unwrap_or_default()).join(GAME);
    Some(classic_arguments(own, game))
}

fn classic_arguments(own: Vec<OsString>, game: PathBuf) -> Vec<OsString> {
    let mut own = own.into_iter();
    let program = own.next().unwrap_or_else(|| PROGRAM.into());
    [
        program,
        "run".into(),
        game.into(),
        "--execute".into(),
        "--engine".into(),
        "classic".into(),
        "--".into(),
    ]
    .into_iter()
    .chain(own)
    .collect()
}

/// Reads an existing `.pcdata` `Kept::name` string from `program` if it is readable and carries a valid
/// `<build_id> <16-hex>` stamp. Missing, quarantined, or legacy unstamped programs return `None` so a fresh
/// per-install stamp is generated rather than sharing one global PE hash across every user.
fn read_stamped_program_name(program: &Path, build_id: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(program).ok()?;
    let read_at = |file: &mut std::fs::File, at: u64, buf: &mut [u8]| -> std::io::Result<()> {
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(buf)
    };
    let mut dos = [0u8; 0x40];
    read_at(&mut file, 0, &mut dos).ok()?;
    let pe = u64::from(u32::from_le_bytes(dos[0x3c..].try_into().ok()?));
    if !dos.starts_with(b"MZ") || pe < 0x40 {
        return None;
    }
    let mut coff = [0u8; 24];
    read_at(&mut file, pe, &mut coff).ok()?;
    if !coff.starts_with(b"PE\0\0") {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([coff[6], coff[7]])).min(96);
    let opt_size = u64::from(u16::from_le_bytes([coff[20], coff[21]]));
    let mut sections = vec![0u8; count * 40];
    read_at(&mut file, pe + 24 + opt_size, &mut sections).ok()?;
    let pcdata = sections
        .chunks_exact(40)
        .find(|s| s.starts_with(b".pcdata\0"))?;
    let pcdata_rva = u32::from_le_bytes(pcdata[12..16].try_into().ok()?);
    let pcdata_raw_size = u32::from_le_bytes(pcdata[16..20].try_into().ok()?);
    let pcdata_raw_offset = u32::from_le_bytes(pcdata[20..24].try_into().ok()?);

    let mut kept = [0u8; 72];
    read_at(&mut file, u64::from(pcdata_raw_offset), &mut kept).ok()?;
    if !kept.starts_with(b"HUSTLER2") {
        return None;
    }
    let name_rva = u32::from_le_bytes(kept[64..68].try_into().ok()?);
    let delta = name_rva.checked_sub(pcdata_rva)?;
    if delta >= pcdata_raw_size {
        return None;
    }
    let max_len = u64::from(pcdata_raw_size - delta).min(256);
    file.seek(SeekFrom::Start(
        u64::from(pcdata_raw_offset) + u64::from(delta),
    ))
    .ok()?;
    let mut raw = Vec::new();
    file.take(max_len).read_to_end(&mut raw).ok()?;
    let end = raw.iter().position(|&b| b == 0)?;
    let name = std::str::from_utf8(&raw[..end]).ok()?;
    let stamp = name.strip_prefix(build_id)?.strip_prefix(' ')?;
    let valid = stamp.len() == 16
        && stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then(|| name.to_owned())
}

fn fresh_program_name(build_id: &str, program: &Path) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = blake3::Hasher::new();
    hasher.update(build_id.as_bytes());
    hasher.update(program.to_string_lossy().as_bytes());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.update(&now.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let local = 0u8;
    hasher.update(&(&raw const local as usize).to_le_bytes());
    let digest = hasher.finalize();
    let stamp: String = digest.as_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{build_id} {stamp}")
}

/// Returns the `.pcdata` version label for `program`: reuses an existing readable `<build_id> <16-hex>` stamp
/// so `leek-native pc-program` avoids rewriting `native\leek_build.exe` across launches, or creates a fresh
/// per-install stamp if missing, older, unstamped, or quarantined/unreadable.
fn program_name(program: &Path, build_id: &str) -> String {
    read_stamped_program_name(program, build_id)
        .unwrap_or_else(|| fresh_program_name(build_id, program))
}

/// Whole or not at all: under another name first, then in the place of what is there.
fn put(to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut part = to.as_os_str().to_owned();
    part.push(format!(".{}.part", std::process::id()));
    std::fs::write(&part, bytes)
        .and_then(|()| std::fs::rename(&part, to))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })
}

/// The bytes free for this user on the disk of a folder that is there.
fn free(folder: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // SAFETY: a path with its end, and a number to write to; the other two are not asked for.
    let known = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (known != 0).then_some(bytes)
}

/// What is left alone of a disk: it is the saves', and the native program leaves as much (`stays` in its `system/saves.rs`). `asked`:
/// `LARP_KEEP_MIN_FREE_MB`, which counts from 2048 on.
fn spare(asked: Option<&str>) -> u64 {
    let asked = asked
        .and_then(|v| v.trim().parse::<u64>().ok())
        .and_then(|mb| mb.checked_mul(1 << 20));
    asked.filter(|&bytes| bytes >= 2 << 30).unwrap_or(SPARE)
}

/// Whether so many bytes can be written there, with [`spare`] left.
fn room_for(folder: &Path, bytes: u64, what: &str) -> Result<()> {
    let needs = bytes.saturating_add(spare(
        std::env::var("LARP_KEEP_MIN_FREE_MB").ok().as_deref(),
    ));
    match free(folder) {
        Some(free) if free < needs => {
            bail!(
                "making {what} needs {} free on the disk of {}, only {} available",
                gigabytes(needs),
                folder.display(),
                gigabytes(free)
            )
        }
        Some(_) => Ok(()),
        None => bail!("cannot determine free disk space in {}", folder.display()),
    }
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1_u64 << 30) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of a test's own, gone with it.
    pub(super) struct Scratch(pub(super) PathBuf);

    impl Scratch {
        pub(super) fn new(name: &str) -> Scratch {
            let at =
                std::env::temp_dir().join(format!("leek-native-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&at);
            std::fs::create_dir_all(&at).unwrap();
            Scratch(at)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn standalone_preparation_accepts_the_game_its_folder_or_config_without_a_play_action() {
        let folder = Scratch::new("prepare-native");
        let game = folder.0.join(GAME);
        std::fs::write(&game, []).unwrap();
        assert_eq!(
            resolve_game_exe(std::slice::from_ref(&game), None).unwrap(),
            game
        );
        assert_eq!(
            resolve_game_exe(std::slice::from_ref(&folder.0), None).unwrap(),
            game
        );
        assert_eq!(resolve_game_exe(&[], Some(&folder.0)).unwrap(), game);
        assert!(resolve_game_exe(&[], None).is_err());
        assert!(resolve_game_exe(&[game.clone(), game], None).is_err());
    }

    #[test]
    fn old_scripts_default_to_classic_and_cli_explicitly_overrides_the_environment() {
        use Engine::*;
        for value in [None, Some(""), Some("auto"), Some("classic"), Some("other")] {
            assert_eq!(selected(None, value), Classic);
        }
        assert_eq!(selected(None, Some(" NATIVE ")), Native);
        assert_eq!(selected(Some(Classic), Some("native")), Classic);
        assert_eq!(selected(Some(Native), Some("classic")), Native);
    }

    #[test]
    fn the_wrong_retail_build_and_a_missing_game_are_rejected_before_any_worker_starts() {
        let at = Scratch::new("wrong-retail");
        let game = at.0.join(GAME);
        assert!(verify_game(&game).is_err());
        std::fs::write(&game, b"wrong game").unwrap();
        let error = verify_game(&game).unwrap_err().to_string();
        assert!(error.contains(BUILD) && error.contains("BLAKE3"));
        assert_eq!(std::fs::read(game).unwrap(), b"wrong game");
        assert_eq!(larp_game::identify(BUILD).unwrap().title_id, 0x7952_987A);
    }

    #[test]
    fn the_disk_reserve_never_falls_below_two_gib() {
        for text in [
            None,
            Some("0"),
            Some("junk"),
            Some("2047"),
            Some("18446744073709551615"),
        ] {
            assert_eq!(spare(text), SPARE);
        }
        assert_eq!(spare(Some("2048")), 2 << 30);
        assert_eq!(spare(Some("8192")), 8 << 30);
    }

    #[test]
    fn a_key_is_read_as_the_menu_writes_it() {
        let at = Scratch::new("kept");
        let file = at.0.join("menu_style.ini");
        assert_eq!(kept(&file, "engine"), None);
        std::fs::write(
            &file,
            "\u{feff}engine = classic\r\nengines = x\r\nempty =\r\nengine=native\r\n",
        )
        .unwrap();
        assert_eq!(
            (
                kept(&file, "engine").as_deref(),
                kept(&file, "empty"),
                kept(&file, "none")
            ),
            (Some("native"), None, None)
        );
    }

    #[test]
    fn preflight_reads_the_profile_without_changing_it() {
        let at = Scratch::new("card-options");
        let file = at.0.join("settings.ini");
        assert_eq!(settings_text(&file), "");
        assert!(!file.exists());
        let text = "\u{feff}adapter = #2\r\nnvapi_cvv = on ; opt in\r\n";
        for bytes in [
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ] {
            std::fs::write(&file, &bytes).unwrap();
            assert_eq!(
                card::options(&settings_text(&file), None, None),
                card::Options {
                    cvv: true,
                    adapter: Some(2)
                }
            );
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
    }

    #[test]
    fn fastermp_uses_the_first_active_pair_only() {
        let at = Scratch::new("fmp-order");
        let native = at.0.join("native");
        let root_mods = at.0.join("mods");
        let inner = native.join("mods");
        let custom = native.join("more mods");
        let game = at.0.join("game files").join(GAME);
        for dir in [&root_mods, &inner, &custom] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pair = |named: Option<&Path>, disabled| {
            let mut child = Command::new("unused");
            configure_fastermp(
                &mut child,
                &game,
                &at.0,
                &native,
                &at.0.join("native.log"),
                named,
                disabled,
            )
            .unwrap();
            let env = |name| {
                child
                    .get_envs()
                    .find(|(k, _)| *k == std::ffi::OsStr::new(name))
                    .and_then(|(_, v)| v.map(PathBuf::from))
            };
            let mods = env("LARP_MODS");
            assert_eq!(env("LEEK_FMP_PAIR"), mods);
            assert_eq!(
                env("SIXM_CLIENT_DLL"),
                mods.as_ref().map(|d| d.join("sixm.dll"))
            );
            assert_eq!(
                env("SIXM_HOST_LOG"),
                mods.as_ref().map(|_| at.0.join("sixm-host.log"))
            );
            assert_eq!(env("LARP_GAME_EXE"), mods.as_ref().map(|_| game.clone()));
            mods
        };
        assert_eq!(pair(None, false), None);
        for file in ["sixm_host.dll", "sixm.dll"] {
            std::fs::write(inner.join(file), []).unwrap();
        }
        assert_eq!(pair(None, false), Some(inner.clone()));
        std::fs::write(root_mods.join("sixm_host.dll"), []).unwrap();
        assert_eq!(pair(None, false), None);
        std::fs::write(root_mods.join("sixm.dll"), []).unwrap();
        assert_eq!(pair(None, false), Some(root_mods));
        for file in ["sixm_host.dll", "sixm.dll"] {
            std::fs::write(custom.join(file), []).unwrap();
        }
        assert_eq!(pair(Some(&custom), false), Some(custom));
        assert_eq!(pair(None, true), None);
        std::fs::write(inner.join(larp_modman::OFF_MARKER), []).unwrap();
        assert_eq!(pair(None, false), None);
    }

    #[test]
    fn fastermp_child_receives_both_paths() {
        const MARKER: &str = "LEEK_TEST_FMP_ROOT";
        if let Some(at) = std::env::var_os(MARKER).map(PathBuf::from) {
            assert_eq!(
                std::env::var_os("LARP_GAME_EXE").unwrap(),
                at.join("Joc cu spații").join(GAME).as_os_str()
            );
            assert_eq!(
                std::env::var_os("LARP_MODS").unwrap(),
                at.join("mods").as_os_str()
            );
            assert_eq!(
                std::env::var_os("SIXM_CLIENT_DLL").unwrap(),
                at.join("mods").join("sixm.dll").as_os_str()
            );
            assert_eq!(
                std::env::var_os("SIXM_HOST_LOG").unwrap(),
                at.join("logs").join("sixm-host.log").as_os_str()
            );
            assert_eq!(
                std::env::var_os("LEEK_FMP_PAIR").unwrap(),
                at.join("mods").as_os_str()
            );
            assert_eq!(std::env::current_dir().unwrap(), at.join("native"));
            println!("FMP child paths OK");
            return;
        }
        let at = Scratch::new("fmp child");
        let native = at.0.join("native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::create_dir_all(at.0.join("mods")).unwrap();
        for file in ["sixm_host.dll", "sixm.dll"] {
            std::fs::write(at.0.join("mods").join(file), []).unwrap();
        }
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "native::tests::fastermp_child_receives_both_paths",
                "--nocapture",
            ])
            .env(MARKER, &at.0)
            .current_dir(&native);
        configure_fastermp(
            &mut child,
            &at.0.join("Joc cu spații").join(GAME),
            &at.0,
            &native,
            &at.0.join("logs").join("leek_build-native.log"),
            None,
            false,
        )
        .unwrap();
        let output = child.output().unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("FMP child paths OK"),
            "{output:?}"
        );
    }

    #[test]
    fn relative_mod_and_runtime_paths_follow_the_starters_working_directory() {
        const MARKER: &str = "LEEK_TEST_RELATIVE_PATHS";
        const EXTRA: &str = "мои моды";
        let Some(at) = std::env::var_os(MARKER).map(PathBuf::from) else {
            // Set the working directory and environment only in a private test process.
            let at = Scratch::new("relative paths");
            let extra = at.0.join(EXTRA);
            std::fs::create_dir_all(&extra).unwrap();
            for file in ["sixm_host.dll", "sixm.dll"] {
                std::fs::write(extra.join(file), []).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "native::tests::relative_mod_and_runtime_paths_follow_the_starters_working_directory", "--nocapture"])
                .current_dir(&at.0)
                .env(MARKER, &at.0)
                .env("LARP_MODS_DIR", EXTRA)
                .env("LARP_MNK_BINDINGS", "input/keys.ini")
                .env("LARP_SDL_PATH", "input")
                .env("LARP_DLSS_INT8_DIR", "models")
                .env("LARP_MFG_UNLOCKER", "tools/fg.dll")
                .output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("Relative paths OK"),
                "{output:?}"
            );
            return;
        };
        let root = at.join("installation");
        let folder = root.join("native");
        let title = at.join("game");
        let config = larp_core::Config {
            game_dir: None,
            cache_dir: at.join("cache"),
            data_dir: at.join("data"),
        };
        let run = Run {
            game: &title.join(GAME),
            series_s: false,
            stream_budget: None,
            card_budget: None,
            arguments: &[],
        };
        let logs = Logs {
            log: at.join("leek_build-native.log"),
            said_here: false,
        };
        let native = Native {
            run: &run,
            title: &title,
            beside: &root,
            folder: &folder,
            logs: &logs,
            config: &config,
            threads: 1,
            options: card::Options::default(),
            mods: mods_dir().unwrap(),
        };
        let mut command = Command::new("unused");
        native.around(&mut command, 0);
        configure_fastermp(
            &mut command,
            run.game,
            &root,
            &folder,
            &logs.log,
            native.mods.as_deref(),
            false,
        )
        .unwrap();
        let of = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, v)| v.map(PathBuf::from))
        };
        assert_eq!(command.get_current_dir(), Some(folder.as_path()));
        for key in ["LARP_MODS_DIR", "LARP_MODS", "LEEK_FMP_PAIR"] {
            assert_eq!(of(key), Some(at.join(EXTRA)), "{key}");
        }
        assert_eq!(of("SIXM_CLIENT_DLL"), Some(at.join(EXTRA).join("sixm.dll")));
        assert_eq!(of("LARP_MNK_BINDINGS"), Some(at.join("input/keys.ini")));
        assert_eq!(of("LARP_SDL_PATH"), Some(at.join("input")));
        assert_eq!(of("LARP_DLSS_INT8_DIR"), Some(at.join("models")));
        assert_eq!(of("LARP_MFG_UNLOCKER"), Some(at.join("tools/fg.dll")));
        for switch in ["", " auto ", "0", "1", "False", "TRUE", "off", "on"] {
            assert_eq!(unlocker_path(switch), None);
        }
        println!("Relative paths OK");
    }

    #[test]
    fn the_games_program_gets_the_folders_and_what_the_command_line_said() {
        let at = Scratch::new("around");
        std::fs::create_dir_all(at.0.join("dlss")).unwrap();
        let config = larp_core::Config {
            game_dir: None,
            cache_dir: at.0.join("cache"),
            data_dir: at.0.join("data"),
        };
        let run = Run {
            game: &at.0.join("game").join(GAME),
            series_s: true,
            stream_budget: Some(3000),
            card_budget: None,
            arguments: &[],
        };
        let (title, folder) = (at.0.join("game"), at.0.join("native"));
        let logs = Logs {
            log: log_beside(&at.0.join("leek_build.log")),
            said_here: false,
        };
        assert_eq!(logs.log, at.0.join("leek_build-native.log"));
        let native = Native {
            run: &run,
            title: &title,
            beside: &at.0,
            folder: &folder,
            logs: &logs,
            config: &config,
            threads: 1,
            options: card::Options::default(),
            mods: None,
        };
        let mut command = Command::new("x");
        native.around(&mut command, 0xfedc_ba98_0000_0012);
        let of = |name: &str| {
            command
                .get_envs()
                .find(|(k, _)| *k == name)
                .and_then(|(_, v)| Some(PathBuf::from(v?)))
        };
        assert_eq!(
            (
                of("LARP_GAME_DIR"),
                of("LARP_DATA_DIR"),
                of("LARP_CACHE_DIR")
            ),
            (
                Some(title.clone()),
                Some(at.0.join("data")),
                Some(at.0.join("cache"))
            )
        );
        assert_eq!(command.get_current_dir(), Some(&*folder));
        assert_eq!(of(card::ADAPTER_LUID), Some("fedcba9800000012".into()));
        assert_eq!(of("LARP_PC_RENDER_SHARED"), None);
        assert_eq!(of("LARP_PC_RENDER_PACK"), Some(folder.join("render.pack")));
        if [
            "LARP_DLSS_PATH",
            "LARP_FSR_PATH",
            "LARP_CONSOLE",
            "LARP_STREAM_BUDGET_MB",
        ]
        .iter()
        .all(|name| std::env::var_os(name).is_none())
        {
            assert_eq!(
                (of("LARP_DLSS_PATH"), of("LARP_FSR_PATH")),
                (Some(at.0.join("dlss")), None)
            );
            assert_eq!(
                (
                    of("LARP_CONSOLE"),
                    of("LARP_STREAM_BUDGET_MB"),
                    of("LARP_CARD_BUDGET_MB")
                ),
                (Some("series-s".into()), Some("3000".into()), None)
            );
        }
    }

    #[test]
    fn the_maker_is_one_word_or_nothing() {
        assert_eq!(
            read_by("INFO something\r\nmade by: 0123456789abcdef\r\n").as_deref(),
            Some("0123456789abcdef")
        );
        assert_eq!(
            [
                read_by(""),
                read_by("made by: \n"),
                read_by("made by: 0123 56789abcdef")
            ],
            [None, None, None]
        );
        {
            let [one, other] = ["nvidia-32", "amd-64"].map(|card| programs::by(card).unwrap());
            assert_eq!(read_by(&format!("{MADE_BY}{one}")).as_ref(), Some(&one));
            assert!(
                one != other
                    && one == programs::by("nvidia-32").unwrap()
                    && programs::by("").is_err()
            );
        }
    }

    #[test]
    fn a_classic_start_asked_for_in_the_game_is_a_run() {
        let own = ["leek_build.exe", "-skipToIIS"]
            .map(OsString::from)
            .to_vec();
        assert_eq!(
            classic_arguments(own, "g.exe".into()),
            [
                "leek_build.exe",
                "run",
                "g.exe",
                "--execute",
                "--engine",
                "classic",
                "--",
                "-skipToIIS"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn a_program_runs_only_while_it_does() {
        let at = Scratch::new("runs");
        let program = at.0.join("wait.exe");
        assert!(!runs(&program));
        let system =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/ping.exe");
        std::fs::copy(system, &program).unwrap();
        assert!(!runs(&program));
        let mut child = Command::new(&program)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(runs(&program));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_game_that_ends_while_starting_says_why() {
        let at = Scratch::new("watch");
        let stop = Stop::local(&at.0);
        let log = at.0.join("game.log");
        std::fs::write(
            &log,
            "INFO one\nERROR leek_pc::start: the game cannot start: there is no card\nINFO gone\n",
        )
        .unwrap();
        let ends = |code: &str| {
            Command::new("cmd")
                .args(["/c", "exit", code])
                .spawn()
                .unwrap()
        };
        let why = watch(&mut ends("1"), &log, &stop)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            why.starts_with("the game ended while starting: there is no card (its log: "),
            "{why}"
        );
        assert!(matches!(
            watch(&mut ends("0"), &log, &stop).unwrap(),
            Watched::Over
        ));
        assert!(
            watch(&mut ends("3"), &at.0.join("none.log"), &stop)
                .map(|_| ())
                .unwrap_err()
                .to_string()
                .contains('3')
        );
        std::fs::write(&log, format!("INFO {BEGINS}\n")).unwrap();
        assert!(matches!(
            watch(&mut ends("0"), &log, &stop).unwrap(),
            Watched::Runs
        ));
    }

    #[test]
    fn logs_of_further_starts_do_not_pile_up() {
        let at = Scratch::new("logs");
        for name in [
            "n.log",
            "n-again2.log",
            "n-again13.log",
            "n-again.log",
            "n-againx.log",
            "other-again2.log",
        ] {
            std::fs::write(at.0.join(name), b"").unwrap();
        }
        forget_logs(&at.0.join("n.log"));
        let mut left: Vec<_> = std::fs::read_dir(&at.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["n-again.log", "n-againx.log", "n.log", "other-again2.log"]
        );
    }

    #[test]
    fn program_name_rotates_when_missing_or_unstamped_and_stays_stable_when_present() {
        let at = Scratch::new("program-name");
        let exe = at.0.join("leek_build.exe");
        let a = program_name(&exe, "0.7.2-test");
        let b = program_name(&exe, "0.7.2-test");
        assert!(a.starts_with("0.7.2-test "));
        assert_eq!(a.len(), "0.7.2-test ".len() + 16);
        assert_ne!(a, b);

        // Build a synthetic minimal PE with `.pcdata` carrying either a legacy unstamped label or `a`.
        let make_pe = |label: &str| {
            let mut pe = vec![0u8; 0x400];
            pe[0..2].copy_from_slice(b"MZ");
            pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            pe[0x80..0x84].copy_from_slice(b"PE\0\0");
            pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
            pe[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes());
            let sec = 0x80 + 24 + 0xF0;
            pe[sec..sec + 8].copy_from_slice(b".pcdata\0");
            pe[sec + 8..sec + 12].copy_from_slice(&0x100u32.to_le_bytes());
            pe[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
            pe[sec + 16..sec + 20].copy_from_slice(&0x100u32.to_le_bytes());
            pe[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
            pe[0x200..0x208].copy_from_slice(b"HUSTLER2");
            let name_rva = 0x1000u32 + 72;
            pe[0x200 + 64..0x200 + 68].copy_from_slice(&name_rva.to_le_bytes());
            let bytes = label.as_bytes();
            pe[0x248..0x248 + bytes.len()].copy_from_slice(bytes);
            pe
        };

        std::fs::write(&exe, make_pe("0.7.2-test")).unwrap();
        assert_ne!(program_name(&exe, "0.7.2-test"), "0.7.2-test");

        std::fs::write(&exe, make_pe(&a)).unwrap();
        assert_eq!(program_name(&exe, "0.7.2-test"), a);
        assert_ne!(program_name(&exe, "0.7.3-test"), a);
    }
}
