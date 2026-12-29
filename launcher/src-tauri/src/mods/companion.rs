//! Companion discovery is read-only. Only a saved entry can reach the process launcher.
use super::*;
use std::process::Command;

pub(super) const BRIDGE: &str = "GTA6Bridge.dll";
const INVALID_LAUNCHER: &str = "Choose a local .bat, .cmd or .exe file or a folder containing one.";
const MISSING: &str = "This companion is no longer listed. Refresh and try again.";
const OCCUPIED: &str = "A different mod already uses this name. The existing file was kept.";
const CHANGED: &str = "The installed bridge has changed. Refresh and check the mods folder.";

fn checked_file(path: &Path) -> Result<&str> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| safe_name(s))
        .context("Invalid mod file name.")?;
    ensure!(
        check_dir(path.parent().context(INVALID_LAUNCHER)?)?
            && metadata(path)?.is_some_and(|m| m.is_file()),
        "The selected mod file is missing or unsafe."
    );
    Ok(name)
}

fn priority(name: &str) -> Option<(bool, usize, String)> {
    let lower = name.to_ascii_lowercase();
    let order = ["bat", "exe", "cmd"]
        .iter()
        .position(|ext| ext_is(name, ext))?;
    if !safe_name(name)
        || matches!(
            lower.as_str(),
            "leek_build.exe"
                | "leek_build_nomesh.exe"
                | "leek_build-launcher.exe"
                | crate::config::GAME_EXE
        )
    {
        return None;
    }
    Some((lower.contains("lite"), order, lower))
}

fn check_launcher(path: &Path) -> Result<&Path> {
    let name = checked_file(path)?;
    ensure!(priority(name).is_some(), INVALID_LAUNCHER);
    crate::config::validate_runner_target(path)?;
    path.parent().context(INVALID_LAUNCHER)
}

// Only direct, regular children. Sort ties by filename so a refresh cannot
// select a different tool simply because read_dir returned a different order.
fn find_file<K: Ord>(dir: &Path, rank: impl Fn(&str) -> Option<K>) -> Result<Option<PathBuf>> {
    let mut best: Option<(K, PathBuf)> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if safe_name(&name)
            && let Some(key) = rank(&name)
            && best.as_ref().is_none_or(|prev| key < prev.0)
            && metadata(&entry.path()).is_ok_and(|m| m.is_some_and(|m| m.is_file()))
        {
            best = Some((key, entry.path()));
        }
    }
    Ok(best.map(|(_, path)| path))
}

fn detect_bridge(dir: &Path) -> Result<Option<PathBuf>> {
    find_file(dir, |name| {
        let lower = name.to_ascii_lowercase();
        let order = if name.eq_ignore_ascii_case(BRIDGE) {
            0
        } else if name.eq_ignore_ascii_case(PROXY) {
            1
        } else if ext_is(name, "dll") && lower.contains("bridge") {
            2
        } else {
            return None;
        };
        Some((order, lower))
    })
}

pub fn inspect_companion(path: &Path) -> Result<CompanionMod> {
    ensure!(
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(safe_name),
        INVALID_LAUNCHER
    );
    let parent = path.parent().context(INVALID_LAUNCHER)?;
    // A folder directly below a drive root is allowed. Never enumerate the root itself.
    if parent.parent().is_none() {
        ensure!(check_dir(path)?, INVALID_LAUNCHER);
    } else {
        ensure!(check_dir(parent)?, INVALID_LAUNCHER);
    }
    let launcher_path = if metadata(path)?.is_some_and(|m| m.is_dir()) {
        ensure!(check_dir(path)?, INVALID_LAUNCHER);
        find_file(path, priority)?.context(INVALID_LAUNCHER)?
    } else {
        path.to_owned()
    };
    let dir = check_launcher(&launcher_path)?;
    let name = launcher_path
        .file_stem()
        .and_then(|s| s.to_str())
        .context(INVALID_LAUNCHER)?
        .to_owned();
    let id = format!(
        "{:x}",
        Sha256::digest(launcher_path.to_string_lossy().to_lowercase().as_bytes())
    );
    Ok(CompanionMod {
        id,
        name,
        bridge_source: detect_bridge(dir)?,
        launcher_path,
        auto_launch: false,
        bridge_installed_name: None,
        bridge_dir: None,
        bridge_sha256: None,
    })
}

fn index(config: &Config, id: &str) -> Result<usize> {
    config
        .companion_mods
        .iter()
        .position(|item| item.id == id)
        .context(MISSING)
}

pub fn companion_folder<'a>(config: &'a Config, id: &str) -> Result<&'a Path> {
    let path = &config.companion_mods[index(config, id)?].launcher_path;
    let dir = path.parent().context(INVALID_LAUNCHER)?;
    ensure!(check_dir(dir)?, "The companion folder is missing.");
    Ok(dir)
}

#[cfg(windows)]
fn batch_command(path: &Path) -> Result<Command> {
    use std::os::windows::process::CommandExt;
    let mut system = [0; 260];
    // SAFETY: GetSystemDirectoryW writes at most the supplied buffer length.
    let len = unsafe {
        windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut system))
    } as usize;
    ensure!(
        len > 0 && len < system.len(),
        "Cannot locate the Windows command processor."
    );
    let mut cmd = Command::new(PathBuf::from(String::from_utf16(&system[..len])?).join("cmd.exe"));
    // Keep paths out of the command text. /S strips the outer pair of quotes,
    // /D disables AutoRun and /V:OFF preserves literal '!' in filenames.
    cmd.env("LEEK_COMPANION_FILE", path)
        .args(["/D", "/V:OFF", "/S", "/C"])
        .raw_arg("\"\"%LEEK_COMPANION_FILE%\"\"");
    Ok(cmd)
}

pub(super) fn companion_command(item: &CompanionMod) -> Result<Command> {
    let path = &item.launcher_path;
    let dir = check_launcher(path)?;
    let mut command = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        Command::new(path)
    } else {
        #[cfg(windows)]
        {
            batch_command(path)?
        }
        #[cfg(not(windows))]
        bail!("Batch companions require Windows.")
    };
    command.current_dir(dir);
    Ok(command)
}

pub fn launch_companion(item: &CompanionMod) -> Result<()> {
    let child = companion_command(item)?
        .spawn()
        .context("Could not start the companion.")?;
    #[cfg(windows)]
    drop(child); // Closing the handle does not wait for or terminate the process.
    #[cfg(not(windows))]
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(())
}

fn fingerprint(path: &Path) -> Result<String> {
    checked_file(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn owns(item: &CompanionMod, path: &Path, hash: &str) -> bool {
    item.bridge_installed_name.as_deref() == Some(BRIDGE)
        && item.bridge_dir.as_deref() == path.parent()
        && item.bridge_sha256.as_deref() == Some(hash)
}

pub(super) fn statuses(
    config: &Config,
    folders: &[ModFolder],
    mods: &[ModEntry],
) -> Vec<CompanionStatus> {
    if config.companion_mods.is_empty() {
        return Vec::new();
    }
    let default = folders.iter().find(|dir| dir.default);
    let bridge = mods.iter().find(|m| {
        m.name.eq_ignore_ascii_case(BRIDGE)
            && !m.conflict
            && default.is_some_and(|dir| dir.path == m.folder)
    });
    let digest = bridge.and_then(|m| fingerprint(&m.path).ok());
    let exclusive = env::var("LARP_MODS_DIR_ONLY").is_ok_and(|v| v.trim() == "1")
        && folders.iter().any(|dir| !dir.default);
    config
        .companion_mods
        .iter()
        .map(|saved| {
            let mut entry = saved.clone();
            entry.bridge_source = check_launcher(&entry.launcher_path)
                .and_then(detect_bridge)
                .ok()
                .flatten();
            let bridge_owned = bridge
                .zip(digest.as_deref())
                .is_some_and(|(m, hash)| owns(saved, &m.path, hash));
            let bridge_installed = bridge_owned
                || digest.as_ref().is_some_and(|hash| {
                    entry
                        .bridge_source
                        .as_ref()
                        .is_some_and(|p| fingerprint(p).as_ref().ok() == Some(hash))
                });
            let bridge_inactive = bridge.is_some_and(|m| !m.enabled || m.shadowed || exclusive);
            CompanionStatus {
                entry,
                bridge_installed,
                bridge_owned,
                bridge_inactive,
            }
        })
        .collect()
}

pub(super) fn root_xinput(dir: &Path) -> Result<bool> {
    let path = dir.join(PROXY);
    let Some(meta) = metadata(&path)? else {
        return Ok(false);
    };
    if !meta.is_file() {
        return Ok(false);
    }
    // Even an outdated VISE manifest must not turn its proxy into a trainer.
    Ok(!read_optional(&path, 16 * 1024 * 1024)?.is_some_and(|bytes| has_vise_signature(&bytes)))
}

fn destination(config: &Config, name: &str) -> Result<PathBuf> {
    let dir = open_target(config, "default")?;
    ensure!(
        !scan(&dir, None)?
            .iter()
            .any(|file| file.name.eq_ignore_ascii_case(name) && (file.conflict || !file.enabled)),
        OCCUPIED
    );
    Ok(dir.join(name))
}

pub fn move_root_xinput(config: &Config) -> Result<()> {
    let dir = runner(config)?;
    ensure!(root_xinput(dir)?, "No movable XInput bridge was found.");
    let source = dir.join(PROXY);
    let target = destination(config, BRIDGE)?;
    if metadata(&target)?.is_some() {
        // Adding the companion first may already have copied these exact bytes.
        ensure!(fingerprint(&source)? == fingerprint(&target)?, OCCUPIED);
        fs::remove_file(source)?;
        return Ok(());
    }
    move_file(&source, &target)
}

fn stage_mod(source: &Path, dir: &Path) -> Result<tempfile::NamedTempFile> {
    checked_file(source)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    io::copy(&mut fs::File::open(source)?, &mut staged)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

pub fn add_native(config: &Config, source: &Path) -> Result<String> {
    let name = checked_file(source)?;
    ensure!(
        native_kind(name).is_some(),
        "Choose a .dll or .asi mod file."
    );
    let name = if name.eq_ignore_ascii_case(PROXY) {
        BRIDGE
    } else {
        name
    };
    let target = destination(config, name)?;
    ensure!(metadata(&target)?.is_none(), OCCUPIED);
    stage_mod(source, target.parent().context(CHANGED)?)?.persist_noclobber(&target)?;
    Ok(name.to_owned())
}

// Stage the DLL and keep the previous bytes outside the loader's search path
// until the config save succeeds. Never replace a concurrently created file.
fn commit_bridge_change(
    base: &Path,
    config: &Config,
    target: &Path,
    previous: Option<&str>,
    replacement: Option<(tempfile::NamedTempFile, &str)>,
) -> Result<()> {
    let backup = tempfile::tempdir_in(target.parent().context(CHANGED)?)?;
    let old = backup.path().join("original");
    if let Some(hash) = previous {
        ensure!(fingerprint(target)? == hash, CHANGED);
        move_file(target, &old)?;
    }
    let mut written = None;
    let result = (|| -> Result<()> {
        if let Some(hash) = previous {
            ensure!(fingerprint(&old)? == hash, CHANGED);
        }
        if let Some((file, hash)) = replacement {
            file.persist_noclobber(target)?;
            written = Some(hash);
        }
        config.save(base)
    })();
    if let Err(error) = result {
        let rollback = (|| -> Result<()> {
            if let Some(hash) = written {
                ensure!(fingerprint(target)? == hash, CHANGED);
                fs::remove_file(target)?;
            }
            if previous.is_some() {
                move_file(&old, target)?;
            }
            Ok(())
        })();
        if let Err(restore) = rollback {
            let folder = backup.keep();
            bail!(
                "{error:#}. Recovery folder: {} ({restore:#})",
                folder.display()
            );
        }
        return Err(error);
    }
    Ok(())
}

pub fn add_companion(base: &Path, config: &mut Config, path: &Path, install: bool) -> Result<()> {
    let item = inspect_companion(path)?;
    ensure!(
        !config.companion_mods.iter().any(|other| other.id == item.id
            || same_file::is_same_file(&other.launcher_path, &item.launcher_path).unwrap_or(false)),
        "This companion has already been added."
    );
    let id = item.id.clone();
    let install = install && item.bridge_source.is_some();
    config.companion_mods.push(item);
    if install {
        install_bridge(base, config, &id)
    } else {
        config.save(base)
    }
}

pub fn toggle_companion(
    base: &Path,
    config: &mut Config,
    id: &str,
    auto_launch: bool,
) -> Result<()> {
    let i = index(config, id)?;
    if auto_launch {
        check_launcher(&config.companion_mods[i].launcher_path)?;
    }
    config.companion_mods[i].auto_launch = auto_launch;
    config.save(base)
}

pub fn install_bridge(base: &Path, config: &mut Config, id: &str) -> Result<()> {
    let i = index(config, id)?;
    let item = &config.companion_mods[i];
    // Re-discover the source. A path saved in an old config is never a copy instruction.
    let source = detect_bridge(check_launcher(&item.launcher_path)?)?
        .context("No bridge was found beside the companion.")?;
    let target = destination(config, BRIDGE)?;
    let dir = target.parent().context(CHANGED)?;
    let staged = stage_mod(&source, dir)?;
    let hash = fingerprint(staged.path())?;
    let previous = metadata(&target)?
        .map(|_| fingerprint(&target))
        .transpose()?;
    if let Some(existing) = &previous {
        if existing == &hash {
            // A matching manual install is usable, but does not belong to us.
            return config.save(base);
        }
        ensure!(owns(item, &target, existing), OCCUPIED);
    }
    let item = &mut config.companion_mods[i];
    item.bridge_source = Some(source);
    item.bridge_installed_name = Some(BRIDGE.to_owned());
    item.bridge_dir = Some(dir.to_owned());
    item.bridge_sha256 = Some(hash.clone());
    commit_bridge_change(
        base,
        config,
        &target,
        previous.as_deref(),
        Some((staged, &hash)),
    )
}

pub fn remove_companion(
    base: &Path,
    config: &mut Config,
    id: &str,
    remove_bridge: bool,
) -> Result<()> {
    let i = index(config, id)?;
    let entry = config.companion_mods.remove(i);
    if !remove_bridge {
        return config.save(base);
    }
    let dir = runner(config)?.join("mods");
    let file = scan(&dir, None)?
        .into_iter()
        .find(|m| !m.conflict && m.name.eq_ignore_ascii_case(BRIDGE))
        .context(CHANGED)?;
    let hash = fingerprint(&file.path)?;
    ensure!(owns(&entry, &file.path, &hash), CHANGED);
    commit_bridge_change(base, config, &file.path, Some(&hash), None)
}
