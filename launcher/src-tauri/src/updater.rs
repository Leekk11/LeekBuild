//! Self-hosted OTA updater pinned strictly to `https://leekbuild.site`.
//!
//! Checks `https://leekbuild.site/updates/latest.json`, verifies the archive's
//! SHA-256 digest and `LEEK-BUILD-ID:` stamp, stages files next to the running
//! launcher, and restarts into the updated build.
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Mutex, MutexGuard, TryLockError},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use zip::ZipArchive;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const UPDATE_MANIFEST_URL: &str = "https://leekbuild.site/updates/latest.json";
const ALLOWED_ORIGIN: &str = "https://leekbuild.site/";
const MAX_RELEASE_MEMBER: u64 = 128 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const STAMP_PREFIXES: &[&[u8]] = &[b"LEEK-BUILD-ID:"];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_name: String,
    pub release_url: String,
    pub notes: String,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub checksums_url: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub stage: String,
    pub message: String,
    pub bytes: u64,
    pub total: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteManifest {
    version: String,
    #[serde(default)]
    release_name: String,
    #[serde(default)]
    release_url: String,
    #[serde(default)]
    notes: String,
    asset_url: String,
    #[serde(default)]
    asset_size: Option<u64>,
    sha256: String,
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn is_allowed_asset_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with(ALLOWED_ORIGIN)
        && trimmed.len() > ALLOWED_ORIGIN.len()
        && !trimmed.contains('@')
        && !trimmed.chars().any(char::is_whitespace)
}

fn is_valid_sha256(hex: &str) -> bool {
    let s = hex.trim();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn http_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(timeout)
        .user_agent(format!("LeekBuild-Launcher/{CURRENT_VERSION}"))
        .build()
        .context("Creating HTTP client for leekbuild.site")
}

fn fetch_manifest() -> Result<RemoteManifest> {
    let client = http_client(Duration::from_secs(10))?;
    let resp = client
        .get(UPDATE_MANIFEST_URL)
        .send()
        .context("Connecting to leekbuild.site")?;
    let status = resp.status();
    ensure!(status.is_success(), "leekbuild.site returned HTTP {status}");
    let body = resp.text().context("Reading update manifest")?;
    let manifest: RemoteManifest =
        serde_json::from_str(&body).context("Parsing updates/latest.json")?;
    ensure!(
        parse_semver(&manifest.version).is_some(),
        "Invalid version in update manifest"
    );
    ensure!(
        is_allowed_asset_url(&manifest.asset_url),
        "Update asset URL must belong to https://leekbuild.site/"
    );
    ensure!(
        is_valid_sha256(&manifest.sha256),
        "Invalid SHA-256 digest in update manifest"
    );
    Ok(manifest)
}

fn build_stamp(exe: &[u8]) -> Result<&[u8]> {
    ensure!(exe.starts_with(b"MZ"), "Not a Windows executable");
    let mut stamp = None;
    for prefix in STAMP_PREFIXES {
        let first = prefix[0];
        for (offset, _) in exe.iter().enumerate().filter(|(_, b)| **b == first) {
            let Some(id) = exe[offset..]
                .strip_prefix(*prefix)
                .and_then(|tail| tail.get(..28))
            else {
                continue;
            };
            if id[..12].iter().all(u8::is_ascii_hexdigit)
                && id[12] == b'-'
                && id[13..27].iter().all(u8::is_ascii_digit)
                && id[27] == b';'
            {
                ensure!(
                    stamp.is_none_or(|prev| prev == id),
                    "Conflicting build IDs"
                );
                stamp = Some(id);
            }
        }
    }
    stamp.context("Missing build ID")
}

/// Read the release stamp without executing the configured runtime.
/// Only recognizes native `LEEK-BUILD-ID:` stamps.
pub(crate) fn installed_build_id(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_RELEASE_MEMBER {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RELEASE_MEMBER + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    let stamp = build_stamp(&bytes).ok()?;
    Some(std::str::from_utf8(stamp).ok()?.trim_end_matches(';').to_owned())
}

struct CloseGate(Mutex<bool>);

impl CloseGate {
    fn busy(&self) -> bool {
        matches!(self.0.try_lock(), Err(TryLockError::WouldBlock))
    }

    fn begin_close(&self) -> bool {
        match self.0.try_lock() {
            Ok(mut closing) => {
                *closing = true;
                true
            }
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Poisoned(_)) => true,
        }
    }

    fn begin_install(&self) -> Result<MutexGuard<'_, bool>> {
        let closing = self
            .0
            .try_lock()
            .map_err(|_| anyhow!("Another file operation is in progress"))?;
        ensure!(!*closing, "Leek Build is closing");
        Ok(closing)
    }
}

static CLOSE_GATE: CloseGate = CloseGate(Mutex::new(false));

pub(crate) fn begin_file_transaction() -> Result<MutexGuard<'static, bool>> {
    CLOSE_GATE.begin_install()
}

pub fn busy() -> bool {
    CLOSE_GATE.busy()
}

pub fn begin_close() -> bool {
    CLOSE_GATE.begin_close()
}

/// Remove the `.old` launcher executable left behind by a Windows self-update.
pub fn cleanup_old_launcher() {
    let Ok(exe) = std::env::current_exe() else { return };
    let old = exe.with_extension("exe.old");
    if old.is_file() {
        let _ = fs::remove_file(&old);
    }
}

fn manifest_to_info(manifest: RemoteManifest) -> UpdateInfo {
    let latest = manifest.version.trim().trim_start_matches(['v', 'V']).to_owned();
    let update_available = is_newer(&latest, CURRENT_VERSION);
    let release_name = if manifest.release_name.trim().is_empty() {
        format!("Leek Build v{latest}")
    } else {
        manifest.release_name
    };
    let release_url = if manifest.release_url.starts_with(ALLOWED_ORIGIN) {
        manifest.release_url
    } else {
        "https://leekbuild.site/#changes".to_owned()
    };
    UpdateInfo {
        current_version: CURRENT_VERSION.to_owned(),
        latest_version: latest,
        update_available,
        release_name,
        release_url,
        notes: manifest.notes,
        asset_url: Some(manifest.asset_url),
        asset_size: manifest.asset_size,
        checksums_url: Some(manifest.sha256.to_ascii_lowercase()),
        source: "leekbuild.site".to_owned(),
    }
}

pub fn check() -> Result<UpdateInfo> {
    let manifest = fetch_manifest()?;
    Ok(manifest_to_info(manifest))
}

pub fn previous_releases() -> Result<Vec<UpdateInfo>> {
    Ok(Vec::new())
}

fn emit_progress(app: &AppHandle, stage: &str, message: impl Into<String>, bytes: u64, total: Option<u64>) {
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            stage: stage.to_owned(),
            message: message.into(),
            bytes,
            total,
        },
    );
}

fn safe_rel_path(name: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!("Unsafe archive path: {name}"),
        }
    }
    ensure!(!out.as_os_str().is_empty(), "Empty archive path");
    Ok(out)
}

fn find_extracted_root(staging: &Path) -> Result<PathBuf> {
    if staging.join("leek_build.exe").is_file() || staging.join("leek_build-launcher.exe").is_file() {
        return Ok(staging.to_owned());
    }
    for entry in fs::read_dir(staging)? {
        let path = entry?.path();
        if path.is_dir()
            && (path.join("leek_build.exe").is_file()
                || path.join("leek_build-launcher.exe").is_file())
        {
            return Ok(path);
        }
    }
    bail!("Archive does not contain leek_build.exe or leek_build-launcher.exe")
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if from.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

pub fn install_and_restart(
    app: &AppHandle,
    _base: &Path,
    _core_exe: &Path,
    _version: Option<&str>,
) -> Result<UpdateInfo> {
    let _guard = begin_file_transaction()?;
    emit_progress(app, "checking", "Checking leekbuild.site…", 0, None);
    let manifest = fetch_manifest()?;
    let info = manifest_to_info(manifest.clone());
    ensure!(
        info.update_available,
        "Leek Build v{CURRENT_VERSION} is already up to date."
    );

    let current_exe = std::env::current_exe().context("Locating running launcher")?;
    let install_dir = current_exe
        .parent()
        .context("Locating launcher directory")?
        .to_owned();

    let staging = tempfile::tempdir_in(&install_dir)
        .context("Creating staging directory next to launcher")?;
    let zip_path = staging.path().join("update.zip");

    emit_progress(
        app,
        "downloading",
        format!("Downloading Leek Build v{}…", info.latest_version),
        0,
        manifest.asset_size,
    );

    let client = http_client(Duration::from_secs(180))?;
    let mut resp = client
        .get(&manifest.asset_url)
        .send()
        .with_context(|| format!("Downloading {}", manifest.asset_url))?;
    ensure!(
        resp.status().is_success(),
        "Download failed with HTTP {}",
        resp.status()
    );
    let total = resp.content_length().or(manifest.asset_size);

    let mut out = File::create(&zip_path).context("Creating temporary archive")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_emit: u64 = 0;
    loop {
        let n = resp.read(&mut buf).context("Reading update archive")?;
        if n == 0 {
            break;
        }
        downloaded = downloaded.saturating_add(n as u64);
        ensure!(downloaded <= MAX_ARCHIVE_BYTES, "Update archive exceeds 256 MiB limit");
        out.write_all(&buf[..n]).context("Writing update archive")?;
        hasher.update(&buf[..n]);
        if downloaded - last_emit >= 256 * 1024 {
            last_emit = downloaded;
            emit_progress(
                app,
                "downloading",
                format!("Downloading Leek Build v{}…", info.latest_version),
                downloaded,
                total,
            );
        }
    }
    out.flush()?;
    drop(out);

    emit_progress(app, "verifying", "Verifying SHA-256…", downloaded, total);
    let actual_hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    ensure!(
        actual_hex.eq_ignore_ascii_case(manifest.sha256.trim()),
        "SHA-256 mismatch for update archive. Expected {}, received {actual_hex}",
        manifest.sha256.trim()
    );

    emit_progress(app, "extracting", "Extracting files…", downloaded, total);
    let extract_dir = staging.path().join("extracted");
    fs::create_dir_all(&extract_dir)?;
    let mut archive = ZipArchive::new(File::open(&zip_path)?)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let rel = safe_rel_path(entry.name())?;
        let dest = extract_dir.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = File::create(&dest)?;
            std::io::copy(&mut entry, &mut file)?;
        }
    }

    let root = find_extracted_root(&extract_dir)?;
    let new_core = root.join("leek_build.exe");
    let new_launcher = root.join("leek_build-launcher.exe");
    if new_core.is_file() {
        ensure!(
            installed_build_id(&new_core).is_some(),
            "Downloaded leek_build.exe is missing a valid LEEK-BUILD-ID stamp"
        );
    }

    emit_progress(
        app,
        "installing",
        format!("Installing Leek Build v{}…", info.latest_version),
        downloaded,
        total,
    );

    // 1. Update shader-replace & shader-replace-nomesh if bundled
    for folder in ["shader-replace", "shader-replace-nomesh"] {
        let new_shaders = root.join(folder);
        if new_shaders.is_dir() {
            let dst_shaders = install_dir.join(folder);
            let old_shaders = staging.path().join(format!("{folder}.old"));
            if dst_shaders.is_dir() {
                fs::rename(&dst_shaders, &old_shaders)
                    .with_context(|| format!("Backing up {folder}"))?;
            }
            if let Err(err) = copy_dir_recursive(&new_shaders, &dst_shaders) {
                if old_shaders.is_dir() {
                    let _ = fs::remove_dir_all(&dst_shaders);
                    let _ = fs::rename(&old_shaders, &dst_shaders);
                }
                return Err(err.context(format!("Installing {folder}")));
            }
        }
    }

    // 2. Update Native PC renderer & D3D12 runtime folders (merging into existing
    //    `native/` so player-built `render.pack` / `render.pipelines` stay intact)
    for folder in ["native", "D3D12"] {
        let src_dir = root.join(folder);
        if src_dir.is_dir() {
            copy_dir_recursive(&src_dir, &install_dir.join(folder))
                .with_context(|| format!("Updating {folder}"))?;
        }
    }

    // 3. Update core executables, SDL3.dll & docs
    if new_core.is_file() {
        fs::copy(&new_core, install_dir.join("leek_build.exe"))
            .context("Updating leek_build.exe")?;
    }
    for extra in ["leek_build_nomesh.exe", "SDL3.dll", "ATTRIBUTION.md", "LICENSE"] {
        let src_file = root.join(extra);
        if src_file.is_file() {
            let _ = fs::copy(&src_file, install_dir.join(extra));
        }
    }

    // 4. Self-replace running launcher and restart
    if new_launcher.is_file() {
        let old_launcher = current_exe.with_extension("exe.old");
        if old_launcher.is_file() {
            let _ = fs::remove_file(&old_launcher);
        }
        fs::rename(&current_exe, &old_launcher)
            .context("Moving current launcher aside for update")?;
        if let Err(err) = fs::copy(&new_launcher, &current_exe) {
            let _ = fs::rename(&old_launcher, &current_exe);
            return Err(anyhow::Error::new(err).context("Writing new leek_build-launcher.exe"));
        }
    }

    emit_progress(
        app,
        "restarting",
        format!("Installed v{} - restarting Leek Build...", info.latest_version),
        downloaded,
        total,
    );
    crate::instance::restart(app, &current_exe)?;
    app.exit(0);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_leek_build_stamps() {
        let leek = b"MZ...LEEK-BUILD-ID:123456789abc-20261224170000;";
        let legacy = b"MZ...VODKA-BUILD-ID:123456789abc-20261224170000;";
        assert_eq!(build_stamp(leek).unwrap(), b"123456789abc-20261224170000;");
        assert!(build_stamp(legacy).is_err());
        assert!(build_stamp(b"MZ...LEEK-BUILD-ID:dev;").is_err());
    }

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(is_newer("v1.1.0", "1.0.9"));
        assert!(is_newer("2.0.0", "1.9.9"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("0.9.9", "1.0.0"));
        assert!(!is_newer("invalid", "1.0.0"));
    }

    #[test]
    fn asset_url_must_be_leekbuild_site_https() {
        assert!(is_allowed_asset_url("https://leekbuild.site/releases/leek-build-1.0.1-win64.zip"));
        assert!(!is_allowed_asset_url("http://leekbuild.site/releases/a.zip"));
        assert!(!is_allowed_asset_url("https://example.com/releases/a.zip"));
        assert!(!is_allowed_asset_url("https://leekbuild.site@evil.com/a.zip"));
    }
}
