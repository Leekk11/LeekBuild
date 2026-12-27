//! The FSR versions AMD's runtime offers on the card the game would use, for
//! the System page. The runtime's loader picks the newest one (FSR 4 on the
//! Radeon cards that have it, else FSR 3.1), as it does in the game
//! (`crates/larp-gpu/src/ffx.rs`, `versions`).
//!
//! The runtime is loaded only in a short-lived copy of the launcher started
//! with [`ARG`]: a driver or runtime fault ends that copy, never the
//! launcher. The copy loads only AMD's three runtime files whose SHA-256
//! match the ones the launcher installs (`runtimes::pinned_files`), held
//! open against replacement until they are loaded, each by its full path.
//! Its DLL search stays limited to System32 (`dll_search`): the runtime
//! folder, which may sit beside game mods, is never added to it. The copy
//! makes one D3D12 device, asks the loader for its versions, prints them as
//! JSON and exits without recording anything.

use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// The first argument that starts the probe copy, followed by the folder.
pub(crate) const ARG: &str = "--fsr-probe";
const LOADER: &str = "amd_fidelityfx_loader_dx12.dll";
/// The runtime package whose files the probe accepts.
const PACKAGE: &str = "fsr";
/// Device creation and a first driver load can take a few seconds.
const TIMEOUT: Duration = Duration::from_secs(20);

/// What the runtime offers on the card, newest first as it lists them.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FsrVersions {
    pub gpu: String,
    pub upscaler: Vec<String>,
    pub frame_generation: Vec<String>,
}

/// Starts the probe copy on `folder` and reads its answer.
pub(crate) fn detect(folder: &Path) -> Result<FsrVersions> {
    ensure!(folder.join(LOADER).is_file(), "No {LOADER} in {}", folder.display());
    let exe = std::env::current_exe().context("Locating the launcher")?;
    let mut child = super::command(&exe)
        .arg(ARG)
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Starting the FSR check")?;
    // Drained while the copy runs, so a chatty driver cannot fill a pipe
    // and stall it until the timeout.
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("The FSR check did not finish in {} s", TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    ensure!(status.success(), "The FSR check failed ({status}): {}", err.trim());
    parse(&out)
}

/// Reads `pipe` to its end on its own thread. The pipe closes when the copy
/// exits or is killed.
fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Opens each file of the FSR package in `folder`, refusing a missing file
/// or one whose SHA-256 is not the one the launcher installs. The handles
/// deny writing, renaming and deleting until they are dropped, so the files
/// loaded are the files checked. Returns them in package order with their
/// full paths.
fn verified_files(folder: &Path) -> Result<Vec<(PathBuf, File)>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let pinned = crate::runtimes::pinned_files(PACKAGE);
    ensure!(!pinned.is_empty(), "No FSR runtime files are pinned");
    let mut files = Vec::with_capacity(pinned.len());
    for (name, sha256, limit) in pinned {
        let path = folder.join(name);
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
            .with_context(|| format!("Opening {}", path.display()))?;
        let actual = crate::runtimes::hash(&mut file, limit).with_context(|| format!("Reading {}", path.display()))?;
        ensure!(actual.eq_ignore_ascii_case(sha256), "{name} is not the AMD FidelityFX 2.4.0 file the launcher installs");
        files.push((path, file));
    }
    Ok(files)
}

fn parse(out: &str) -> Result<FsrVersions> {
    let line = out.lines().rev().find(|line| line.trim_start().starts_with('{')).context("The FSR check printed nothing")?;
    serde_json::from_str(line).context("Reading the FSR check")
}

/// The probe copy: `args` is the runtime folder. Returns the exit code.
pub(crate) fn probe_main(args: &[std::ffi::OsString]) -> i32 {
    let Some(folder) = args.first().map(PathBuf::from) else {
        eprintln!("{ARG} needs the FSR runtime folder");
        return 2;
    };
    match probe(&folder) {
        Ok(versions) => match serde_json::to_string(&versions) {
            Ok(json) => {
                println!("{json}");
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

/// `ffxApiHeader`.
#[repr(C)]
struct Header {
    kind: u64,
    next: *mut Header,
}

/// `ffxQueryDescGetVersions`.
#[repr(C)]
struct GetVersions {
    header: Header,
    create_desc_type: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const u8,
}

type Query = unsafe extern "C" fn(context: *mut c_void, desc: *mut Header) -> u32;

const OK: u32 = 0;
const QUERY_GET_VERSIONS: u64 = 4;
const CREATE_UPSCALE: u64 = 0x0001_0000;
const CREATE_FRAMEGENERATION: u64 = 0x0002_0001;

fn probe(folder: &Path) -> Result<FsrVersions> {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12Device};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    use windows::core::{HSTRING, Interface, s};

    let folder = folder.canonicalize().with_context(|| format!("Opening {}", folder.display()))?;
    let files = verified_files(&folder)?;
    // The card the System page names. The fit is judged by the system's
    // D3D12 runtime: this copy loads no Agility SDK from beside the game.
    // Whether the game can use the card is the System page's own check.
    let (card, _) = super::checks::select_adapter(super::hardware::adapters(), |card| {
        super::dxr::host_fit((card.luid.LowPart, card.luid.HighPart), None)
    })
    .context("No graphics card found")?;

    // SAFETY: DXGI, D3D12 and the loader own every object; the query
    // structures are ours, typed as `ffx_api.h` declares them and alive
    // for each call; the strings the loader returns are its own and
    // terminated. Nothing is unloaded: the process exits after printing.
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory4>().context("Creating DXGI")?;
        let adapter = factory.EnumAdapterByLuid::<IDXGIAdapter1>(card.luid).context("Opening the graphics card")?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).context("Creating a D3D12 device")?;
        let device = device.context("Creating a D3D12 device")?;

        // The effect libraries first, then the loader: when the loader asks
        // for an effect library by name, Windows answers with the one
        // already loaded instead of searching for it. Their own imports
        // come from System32 only.
        let mut loader = None;
        for (path, _) in files.iter().rev() {
            let module = LoadLibraryExW(&HSTRING::from(path.as_os_str()), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .with_context(|| format!("Loading {}", path.display()))?;
            if path.file_name().is_some_and(|name| name.eq_ignore_ascii_case(LOADER)) {
                loader = Some(module);
            }
        }
        drop(files);
        let module = loader.context("The FSR runtime files have no loader")?;
        let query = GetProcAddress(module, s!("ffxQuery")).context("The FidelityFX loader has no ffxQuery")?;
        let query: Query = std::mem::transmute(query);
        let raw = device.as_raw();
        Ok(FsrVersions {
            gpu: card.gpu,
            upscaler: versions(query, raw, CREATE_UPSCALE),
            frame_generation: versions(query, raw, CREATE_FRAMEGENERATION),
        })
    }
}

/// # Safety
/// `query` is the loader's `ffxQuery` and `device` a live `ID3D12Device`.
unsafe fn versions(query: Query, device: *mut c_void, create_desc_type: u64) -> Vec<String> {
    let mut count = 0u64;
    let mut q = GetVersions {
        header: Header { kind: QUERY_GET_VERSIONS, next: std::ptr::null_mut() },
        create_desc_type,
        device,
        count: &mut count,
        ids: std::ptr::null_mut(),
        names: std::ptr::null_mut(),
    };
    // SAFETY: the caller's loader and device; the first call writes the count.
    if unsafe { query(std::ptr::null_mut(), &mut q.header) } != OK || count == 0 || count > 64 {
        return Vec::new();
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![std::ptr::null::<u8>(); count as usize];
    q.ids = ids.as_mut_ptr();
    q.names = names.as_mut_ptr();
    // SAFETY: arrays of `count` entries, as the first call said.
    if unsafe { query(std::ptr::null_mut(), &mut q.header) } != OK {
        return Vec::new();
    }
    names
        .iter()
        .take(count as usize)
        .filter(|name| !name.is_null())
        // SAFETY: terminated strings the loader keeps.
        .map(|&name| unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_the_last_json_line() {
        let out = "driver noise\n{\"gpu\":\"AMD Radeon RX 9060 XT\",\"upscaler\":[\"4.0.2\",\"3.1.5\"],\"frameGeneration\":[\"4.0.0\"]}\n";
        assert_eq!(
            parse(out).unwrap(),
            FsrVersions {
                gpu: "AMD Radeon RX 9060 XT".into(),
                upscaler: vec!["4.0.2".into(), "3.1.5".into()],
                frame_generation: vec!["4.0.0".into()],
            }
        );
        assert!(parse("").is_err());
    }

    #[test]
    fn a_folder_without_the_loader_is_refused_before_any_copy_starts() {
        let dir = tempfile::tempdir().unwrap();
        let error = detect(dir.path()).unwrap_err().to_string();
        assert!(error.contains(LOADER), "{error}");
    }

    #[test]
    fn only_the_files_the_launcher_installs_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let error = verified_files(dir.path()).unwrap_err().to_string();
        assert!(error.contains(LOADER), "{error}");
        for (name, _, _) in crate::runtimes::pinned_files(PACKAGE) {
            std::fs::write(dir.path().join(name), b"MZ not AMD's").unwrap();
        }
        let error = verified_files(dir.path()).unwrap_err().to_string();
        assert!(error.contains("is not the AMD FidelityFX"), "{error}");
    }

    #[test]
    fn the_package_lists_the_loader() {
        assert!(crate::runtimes::pinned_files(PACKAGE).iter().any(|(name, _, _)| *name == LOADER));
    }

    #[test]
    fn the_query_layout_matches_the_runtime_headers() {
        assert_eq!(std::mem::size_of::<Header>(), 16);
        assert_eq!(std::mem::size_of::<GetVersions>(), 56);
    }
}
