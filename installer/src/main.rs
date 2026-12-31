#![windows_subsystem = "windows"]

use std::fs::{self, File};
use std::io::{self, Cursor, Write};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MB_OK: u32 = 0x0000_0000;
const MB_ICONERROR: u32 = 0x0000_0010;

const PAYLOAD_ZIP: &[u8] = include_bytes!(env!("LEEK_SETUP_PAYLOAD_ZIP"));

#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(hwnd: *mut core::ffi::c_void, text: *const u16, caption: *const u16, utype: u32) -> i32;
}

fn show_error(msg: &str) {
    let title: Vec<u16> = "Leek Build — Ошибка установки\0".encode_utf16().collect();
    let body: Vec<u16> = format!("{msg}\0").encode_utf16().collect();
    unsafe {
        MessageBoxW(core::ptr::null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn choose_install_dir() -> Result<PathBuf, String> {
    // Prefer an ASCII path (C:\LeekBuild) so DirectX Agility SDK and shader
    // paths work cleanly even when the Windows username contains Cyrillic.
    let preferred = PathBuf::from(r"C:\LeekBuild");
    if can_write_dir(&preferred) {
        return Ok(preferred);
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let fallback = PathBuf::from(local).join("LeekBuild");
        if can_write_dir(&fallback) {
            return Ok(fallback);
        }
    }
    Err("Не удалось создать папку установки (C:\\LeekBuild или %LOCALAPPDATA%\\LeekBuild).".into())
}

fn can_write_dir(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".leek_install_probe");
    if File::create(&probe).is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

fn stop_running_processes() {
    for img in ["leek_build-launcher.exe", "leek_build.exe", "leek_build_nomesh.exe", "leek-native.exe"] {
        let _ = Command::new("taskkill.exe")
            .args(["/F", "/IM", img])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    thread::sleep(Duration::from_millis(350));
}

fn safe_rel_path(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() { None } else { Some(out) }
}

fn extract_payload(dest: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(PAYLOAD_ZIP))
        .map_err(|e| format!("Повреждён встроенный архив: {e}"))?;

    // Replace shader-replace folders cleanly so no stale shaders remain across updates.
    for folder in ["shader-replace", "shader-replace-nomesh"] {
        let sr = dest.join(folder);
        if sr.exists() {
            let _ = fs::remove_dir_all(&sr);
        }
    }

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("Ошибка чтения архива: {e}"))?;
        let Some(rel) = safe_rel_path(entry.name()) else {
            continue;
        };
        let target = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("Не удалось создать {}: {e}", target.display()))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Не удалось создать {}: {e}", parent.display()))?;
        }
        let mut out = File::create(&target).map_err(|e| format!("Не удалось записать {}: {e}", target.display()))?;
        io::copy(&mut entry, &mut out).map_err(|e| format!("Ошибка распаковки {}: {e}", target.display()))?;
        out.flush().map_err(|e| format!("Ошибка записи {}: {e}", target.display()))?;
    }
    Ok(())
}

fn create_desktop_shortcut(install_dir: &Path, launcher_exe: &Path) {
    let target = launcher_exe.to_string_lossy().replace('\'', "''");
    let workdir = install_dir.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $desk = [Environment]::GetFolderPath('Desktop'); \
         $sc = $ws.CreateShortcut((Join-Path $desk 'Leek Build.lnk')); \
         $sc.TargetPath = '{target}'; \
         $sc.WorkingDirectory = '{workdir}'; \
         $sc.IconLocation = '{target},0'; \
         $sc.Description = 'Leek Build Launcher'; \
         $sc.Save()"
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

fn run() -> Result<(), String> {
    let install_dir = choose_install_dir()?;
    stop_running_processes();
    extract_payload(&install_dir)?;

    let launcher = install_dir.join("leek_build-launcher.exe");
    if !launcher.is_file() {
        return Err(format!("Не найден {} после распаковки.", launcher.display()));
    }
    create_desktop_shortcut(&install_dir, &launcher);

    Command::new(&launcher)
        .current_dir(&install_dir)
        .spawn()
        .map_err(|e| format!("Установлено в {}, но не удалось запустить лаунчер: {e}", install_dir.display()))?;
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        show_error(&err);
        std::process::exit(1);
    }
}
