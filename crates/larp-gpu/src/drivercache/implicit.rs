//! Adapted from recompdev/tequila Native render/driver.rs, b3ec223c6
//! (recompdev, GPL-3.0-or-later). Never switch off Windows' implicit cache.
//! Require a write to this adapter's backing store in a process-mapped
//! D3DSCache directory, even for an explicit disable request.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;
use windows::core::{IUnknown, Interface};

static DISABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn disabled() -> bool {
    DISABLED.load(Ordering::Acquire)
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Policy {
    Auto,
    Keep,
    Disable,
}

fn policy(raw: Option<&str>) -> Policy {
    match raw.unwrap_or("keep").trim().to_ascii_lowercase().as_str() {
        "auto" => Policy::Auto,
        "disable" => Policy::Disable,
        _ => Policy::Keep,
    }
}

fn decide(
    policy: Policy,
    native_nvidia: bool,
    automatic: impl FnOnce() -> bool,
    probe: impl FnOnce() -> Result<(), String>,
    disable: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if !native_nvidia {
        return Err("requires native NVIDIA".into());
    }
    if policy == Policy::Keep {
        return Err("requested keep".into());
    }
    // An explicit request may try an unadvertised capability, but it may
    // never bypass the live write test or a failed ShaderCacheControl.
    if policy == Policy::Auto && !automatic() {
        return Err("automatic disk and driver-managed caches not both advertised".into());
    }
    probe()?;
    disable()
}

fn control(device: &ID3D12Device, enable: bool) -> Result<(), String> {
    let how = if enable {
        D3D12_SHADER_CACHE_CONTROL_FLAG_ENABLE
    } else {
        D3D12_SHADER_CACHE_CONTROL_FLAG_DISABLE
    };
    // SAFETY: act only on the live device's driver-managed kind. No CLEAR.
    device
        .cast::<ID3D12Device9>()
        .and_then(|d| unsafe {
            d.ShaderCacheControl(D3D12_SHADER_CACHE_KIND_FLAG_IMPLICIT_DRIVER_MANAGED, how)
        })
        .map_err(|e| format!("ShaderCacheControl(enable={enable}): {e}"))
}

fn probe_device(host: &ID3D12Device, adapter: &IDXGIAdapter1) -> Result<ID3D12Device, String> {
    let mut factory: Option<ID3D12DeviceFactory> = None;
    let mut probe: Option<ID3D12Device> = None;
    let err = |e: windows::core::Error| format!("independent device: {e}");
    // SAFETY: adapter and host are live and all COM outputs are local.
    // D3D12CreateDevice would return the process singleton for this LUID.
    unsafe {
        D3D12GetInterface(&CLSID_D3D12DeviceFactory, &mut factory).map_err(err)?;
        let factory = factory.ok_or("no independent device factory")?;
        factory.InitializeFromGlobalState().map_err(err)?;
        factory
            .SetFlags(D3D12_DEVICE_FACTORY_FLAG_DISALLOW_STORING_NEW_DEVICE_AS_SINGLETON)
            .map_err(err)?;
        factory
            .CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0, &mut probe)
            .map_err(err)?;
        let probe = probe.ok_or("no independent device")?;
        if probe.GetAdapterLuid() != host.GetAdapterLuid()
            || probe.cast::<IUnknown>().map_err(err)? == host.cast::<IUnknown>().map_err(err)?
        {
            return Err("probe must be separate on the same adapter".into());
        }
        Ok(probe)
    }
}

// Only an index or payload mapped by this process identifies a store. Match
// its exact basename (including the vendor and device) across both formats.
fn store_paths(root: &Path, prefix: &str, name: &str, card: &str) -> Option<Vec<PathBuf>> {
    let (dir, file) = name.strip_prefix(prefix)?.split_once('\\')?;
    if !(1..=16).contains(&dir.len()) || !dir.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (stem, ext) = file.split_once('.')?;
    if !stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_&".contains(&b))
    {
        return None;
    }
    let (_, tail) = stem.split_once(card)?;
    if !tail.is_empty() && !tail.starts_with('&') {
        return None;
    }
    let base = root.join(dir).join(stem);
    match ext {
        "idx" | "val" => Some(vec![base.with_extension("val")]),
        "dxcache-shm" | "dxcache-wal" | "dxcache" => Some(vec![
            base.with_extension("dxcache"),
            base.with_extension("dxcache-wal"),
        ]),
        _ => None,
    }
}

fn mapped_stores(root: &Path, prefix: &str, device_id: u32) -> Vec<(PathBuf, u64)> {
    let mut paths = BTreeSet::new();
    let card = format!("_ven_10de&dev_{device_id:04x}");
    let mut at = 0;
    while let Some((end, file)) = super::scan_region(at) {
        if end <= at {
            break;
        }
        if file
            && let Some(path) = super::mapped_path(at)
            && let Some(payloads) = store_paths(root, prefix, &path.to_ascii_lowercase(), &card)
        {
            paths.extend(payloads);
        }
        at = end;
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok()?;
            meta.is_file().then_some((path, meta.len()))
        })
        .collect()
}

fn grew(before: &[(PathBuf, u64)]) -> bool {
    before
        .iter()
        .any(|(path, old)| std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > *old))
}

fn check_writes(probe: &ID3D12Device, id: u32) -> Result<(), String> {
    let root =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("no LOCALAPPDATA")?).join("D3DSCache");
    let compile = || super::compile_on(probe).map_err(|e| format!("probe PSO: {e}"));
    compile()?; // First wake: make Windows open this program's store.
    let prefix = super::final_nt_path(&root).ok_or("no D3DSCache directory")?;
    let before = mapped_stores(&root, &prefix, id);
    if before.is_empty() {
        return Err("no mapped NVIDIA D3DSCache backing store".into());
    }
    compile()?; // Another unique PSO must add data, not just create a header.
    for attempt in 0..=4 {
        if grew(&before) {
            return Ok(());
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    Err("no D3DSCache payload growth after probe".into())
}

fn isolated(
    control: impl Fn(bool) -> Result<(), String>,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    control(false)?; // Never wake a probe while NVIDIA's own cache is on.
    if let Err(reason) = check() {
        control(true)?;
        return Err(reason);
    }
    Ok(())
}

pub(crate) fn configure(
    device: &ID3D12Device,
    adapter: &IDXGIAdapter1,
    native_nvidia: bool,
    id: u32,
) {
    let policy = policy(std::env::var("LARP_DRIVER_CACHE_POLICY").ok().as_deref());
    let supported = || {
        let mut cache = D3D12_FEATURE_DATA_SHADER_CACHE::default();
        // SAFETY: matching feature struct with its exact size.
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_CACHE,
                (&raw mut cache).cast(),
                size_of_val(&cache) as u32,
            )
        }
        .is_ok()
            && cache.SupportFlags.contains(
                D3D12_SHADER_CACHE_SUPPORT_AUTOMATIC_DISK_CACHE
                    | D3D12_SHADER_CACHE_SUPPORT_DRIVER_MANAGED_CACHE,
            )
    };
    let result = decide(
        policy,
        native_nvidia,
        supported,
        || {
            let probe = probe_device(device, adapter)?;
            isolated(|on| control(&probe, on), || check_writes(&probe, id))
        },
        || control(device, false),
    );
    DISABLED.store(result.is_ok(), Ordering::Release);
    let (implicit, reason) = match &result {
        Ok(()) => ("disabled", "D3DSCache grew after independent probe"),
        Err(reason) => ("kept", reason.as_str()),
    };
    #[cfg(test)]
    eprintln!("driver cache policy {policy:?}: {implicit} ({reason})");
    tracing::info!(?policy, implicit, reason = %reason.replace(['\r', '\n'], " "), "driver cache policy");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn neither_a_missing_cache_nor_a_control_failure_disables_trimming() {
        assert_eq!(policy(None), Policy::Keep);
        assert_eq!(policy(Some(" Auto ")), Policy::Auto);
        assert_eq!(policy(Some(" DISABLE ")), Policy::Disable);
        assert_eq!(policy(Some("keep")), Policy::Keep);
        assert_eq!(policy(Some("unknown")), Policy::Keep);
        for p in [Policy::Auto, Policy::Disable] {
            assert!(decide(p, false, || panic!(), || panic!(), || panic!()).is_err());
            assert!(decide(p, true, || true, || Err("no writes".into()), || panic!()).is_err());
            assert!(decide(p, true, || true, || Ok(()), || Err("denied".into())).is_err());
            assert!(decide(p, true, || true, || Ok(()), || Ok(())).is_ok());
        }
        assert!(decide(Policy::Auto, true, || false, || panic!(), || panic!()).is_err());
        assert!(decide(Policy::Keep, true, || panic!(), || panic!(), || panic!()).is_err());
        assert!(decide(Policy::Disable, true, || panic!(), || Ok(()), || Ok(())).is_ok());
    }

    #[test]
    fn probe_controls_its_own_device_before_first_wake_and_rolls_back_on_error() {
        assert!(isolated(|_| Err("unavailable".into()), || panic!()).is_err());
        for ok in [false, true] {
            let events = RefCell::new(Vec::new());
            let result = isolated(
                |on| {
                    events
                        .borrow_mut()
                        .push(if on { "enable" } else { "disable" });
                    Ok(())
                },
                || {
                    events.borrow_mut().push("wake");
                    if ok { Ok(()) } else { Err("no data".into()) }
                },
            );
            assert_eq!(result.is_ok(), ok);
            assert_eq!(
                events.into_inner(),
                if ok {
                    vec!["disable", "wake"]
                } else {
                    vec!["disable", "wake", "enable"]
                }
            );
        }
    }

    #[test]
    fn only_payload_growth_for_the_mapped_store_and_active_device_counts() {
        let root = std::env::temp_dir().join(format!("larp-probe-test-{}", std::process::id()));
        let parse =
            |path: &str| store_paths(&root, r"\device\vol\d3dscache\", path, "_ven_10de&dev_2504");
        let dir = root.join("12af");
        let base = dir.join("p_ven_10de&dev_2504&rev_a1");
        let val = base.with_extension("val");
        assert_eq!(
            parse(r"\device\vol\d3dscache\12af\p_ven_10de&dev_2504&rev_a1.idx"),
            Some(vec![val.clone()])
        );
        assert_eq!(
            parse(r"\device\vol\d3dscache\12af\p_ven_10de&dev_2504&rev_a1.dxcache-shm"),
            Some(vec![
                base.with_extension("dxcache"),
                base.with_extension("dxcache-wal")
            ])
        );
        for path in [
            r"\device\vol\d3dscache\..\p_ven_10de&dev_2504.val",
            r"\device\vol\d3dscache\a\x\y_ven_10de&dev_2504.idx",
            r"\device\vol\d3dscache2\f\p_ven_10de&dev_2504.val",
            r"\device\vol\d3dscache\a\p_ven_10de&dev_25040.val",
            r"\device\vol\d3dscache\a\p_ven_10de&dev_9999.val",
            r"\device\vol\d3dscache\a\x.idx",
        ] {
            assert!(parse(path).is_none());
        }
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&val, [0; 16]).unwrap();
        let before = [(val.clone(), 16)];
        std::fs::write(base.with_extension("idx"), [0; 32]).unwrap();
        std::fs::write(dir.join("other_ven_10de&dev_2504.val"), [0; 32]).unwrap();
        assert!(!grew(&before));
        std::fs::write(&val, [0; 32]).unwrap();
        assert!(grew(&before));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "standalone D3D12 probe, run alone on a hardware adapter"]
    fn live_cache_decision_keeps_the_offline_device_usable() {
        let host = crate::host::offline_host().expect("hardware adapter");
        if policy(std::env::var("LARP_DRIVER_CACHE_POLICY").ok().as_deref()) == Policy::Keep {
            assert!(!disabled());
        }
        super::super::compile_on(&host.device).expect("host PSO after policy decision");
        if disabled() {
            super::super::start();
            assert!(!super::super::adaptive());
            assert!(!super::super::pressure_check_pending());
        }
    }
}
