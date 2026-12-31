//! The Native runtime ships as individual files. A missing or incompatible part is a
//! recoverable installation error. No builds or game files are downloaded here.
//! Agility and C++ checks adapted from Darner's native/parts.rs (GPL-3.0-or-later).
use std::path::Path;
use anyhow::{Context, Result, bail, ensure};

/// The program that makes the game's.
pub(super) const MAKER: &str = "leek-native.exe";
const LIBRARY: &str = "leek_native.dll";
/// The version of Direct3D's runtime the game's program asks Windows for (`native/`'s `system::program`): with a file of another, Windows makes no
/// device.
const DIRECT3D: u32 = 620;

pub(super) fn check(folder: &Path) -> Result<()> {
    for name in [LIBRARY, MAKER, "D3D12/D3D12Core.dll"] {
        let path = folder.join(name);
        ensure!(path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0),
                "missing or empty Native component {}. Install the complete Leek Build Native runtime or select Classic", path.display());
    }
    let path = folder.join("D3D12/D3D12Core.dll");
    let core = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(version(&core) == Some(DIRECT3D), "{} must be Microsoft Agility SDK 1.{DIRECT3D}", path.display());
    Ok(())
}

/// The card probe runs under the starter's own SDK exports. Only supply a missing
/// runtime. Never replace another SDK that the user has already installed for Classic.
pub(super) fn probe_runtime(beside: &Path) -> Result<()> {
    let dir = beside.join("D3D12");
    let dll = dir.join("D3D12Core.dll");
    match std::fs::read(&dll) {
        Ok(bytes) if version(&bytes) == Some(DIRECT3D) => return Ok(()),
        Ok(_) => bail!("{} must be Microsoft Agility SDK 1.{DIRECT3D} for adapter detection", dll.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dll.display())),
    }
    std::fs::create_dir_all(&dir)?;
    let native = beside.join("native/D3D12/D3D12Core.dll");
    let data = std::fs::read(&native)?;
    ensure!(version(&data) == Some(DIRECT3D), "{} has the wrong Agility SDK", native.display());
    super::put(&dll, &data).with_context(|| format!("installing {} for the adapter probe", dll.display()))
}

/// The Agility SDK's version of a `D3D12Core.dll` (its file version is `1.<sdk>.<patch>.0`), from its `VS_FIXEDFILEINFO`.
fn version(dll: &[u8]) -> Option<u32> {
    let at = memchr::memmem::find(dll, &0xFEEF_04BD_u32.to_le_bytes())?;
    let most = u32::from_le_bytes(dll.get(at + 8..at + 12)?.try_into().ok()?);
    let (major, minor) = (most >> 16, most & 0xffff);
    (major == 1 && minor >= 600).then_some(minor)
}

/// Microsoft's C++ runtime, which the game's program asks Windows for by name.
const CPP: [&str; 3] = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"];

/// Where Windows (`system`) lacks a file of that runtime, the copy that came with the game (`game`: its folder) goes beside the game's program.
/// Those put there.
pub(super) fn cpp_runtime(folder: &Path, game: &Path, system: &Path) -> Result<Vec<&'static str>> {
    let mut put = Vec::new();
    for name in CPP {
        let to = folder.join(name);
        if system.join(name).is_file() || to.is_file() {
            continue;
        }
        let bytes = std::fs::read(game.join(name))
            .with_context(|| format!("neither Windows nor the game's folder has {name}; Microsoft's Visual C++ Redistributable (x64) brings it"))?;
        super::put(&to, &bytes).with_context(|| format!("writing {}", to.display()))?;
        put.push(name);
    }
    Ok(put)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::Scratch;

    #[test]
    fn required_files_and_agility_version_are_checked_before_preparation() {
        let at = Scratch::new("parts");
        let native = at.0.join("native");
        std::fs::create_dir_all(native.join("D3D12")).unwrap();
        for name in [LIBRARY, MAKER, "D3D12/D3D12Core.dll"] {
            assert!(check(&native).unwrap_err().to_string().contains(name.split('/').next_back().unwrap()));
            std::fs::write(native.join(name), b"x").unwrap();
        }
        assert!(check(&native).is_err());
        let core = [0xFEEF_04BD_u32, 0, (1 << 16) | DIRECT3D].map(u32::to_le_bytes).concat();
        std::fs::write(native.join("D3D12/D3D12Core.dll"), &core).unwrap();
        check(&native).unwrap();
        probe_runtime(&at.0).unwrap();
        let path = at.0.join("D3D12/D3D12Core.dll");
        assert_eq!(std::fs::read(&path).unwrap(), core);
        std::fs::write(&path, b"another SDK").unwrap();
        assert!(probe_runtime(&at.0).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"another SDK");
    }
}
