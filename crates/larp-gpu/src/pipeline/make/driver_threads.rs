//! Driver worker placement adapted from recompdev/tequila Native driver.rs
//! and MochaMishu / LarpSandwich Native (GPL-3.0-or-later). Keep the Leek
//! compiler-pool classifier and the separate, opt-in priority override.

use std::collections::HashMap;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationThread, ThreadQuerySetWin32StartAddress,
};
use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetProcessAffinityMask, GetProcessGroupAffinity,
    GetThreadDescription, GetThreadSelectedCpuSets, SetThreadAffinityMask, SetThreadPriority,
    SetThreadSelectedCpuSets, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
    THREAD_QUERY_INFORMATION, THREAD_SET_INFORMATION,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Default,
    Efficient(&'static [u32]),
    LastTwo(usize),
}

fn placement(
    value: Option<&str>,
    sets: impl FnOnce() -> &'static [u32],
    mask: impl FnOnce() -> usize,
) -> Placement {
    match value.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "auto" => match sets() {
            [] => Placement::Default,
            ids => Placement::Efficient(ids),
        },
        "1" => {
            let allowed = mask();
            if allowed.count_ones() < 12 {
                return Placement::Default;
            }
            let highest = |x: usize| 1usize << (usize::BITS - 1 - x.leading_zeros());
            let last = highest(allowed);
            Placement::LastTwo(last | highest(allowed ^ last))
        }
        _ => Placement::Default,
    }
}

fn allowed() -> usize {
    let (mut mask, mut system) = (0, 0);
    let (mut groups, mut group) = (1, 0);
    // SAFETY: a one-group buffer. A single mask cannot identify processors
    // across groups, so avoid changing affinity in that case.
    if unsafe { GetProcessGroupAffinity(GetCurrentProcess(), &mut groups, &mut group) } == 0
        || groups != 1
        || unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut mask, &mut system) } == 0
    {
        0
    } else {
        mask
    }
}

fn module(name: &std::ffi::CStr) -> Option<std::ops::Range<usize>> {
    // SAFETY: query a currently loaded module in this process. The range is
    // only compared to thread start addresses, never dereferenced.
    unsafe {
        let handle = GetModuleHandleA(name.as_ptr().cast());
        let mut info = MODULEINFO::default();
        if handle.is_null()
            || K32GetModuleInformation(
                GetCurrentProcess(),
                handle,
                &mut info,
                size_of::<MODULEINFO>() as u32,
            ) == 0
        {
            return None;
        }
        let base = info.lpBaseOfDll as usize;
        Some(base..base.checked_add(info.SizeOfImage as usize)?)
    }
}

fn d3d_background(thread: HANDLE) -> bool {
    let mut desc = std::ptr::null_mut();
    // SAFETY: Windows returns a LocalFree-owned, terminated UTF-16 string.
    unsafe {
        if GetThreadDescription(thread, &mut desc) < 0 || desc.is_null() {
            return false;
        }
        let matched = "D3D Background Thread"
            .encode_utf16()
            .enumerate()
            .all(|(i, c)| *desc.add(i) == c);
        LocalFree(desc.cast());
        matched
    }
}

fn start_address(thread: HANDLE) -> Option<usize> {
    let mut start = 0usize;
    // SAFETY: the start-address query writes a single pointer-sized value.
    let status = unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    (status == 0 && start != 0).then_some(start)
}

fn compiler_pool() -> Vec<OwnedHandle> {
    let nvcomp = module(c"nvgpucomp64.dll");
    let nvwgf = module(c"nvwgf2umx.dll");
    let mut targets = Vec::new();
    let mut groups: HashMap<usize, Vec<OwnedHandle>> = HashMap::new();
    // SAFETY: a plain query of the calling thread.
    let me = unsafe { GetCurrentThreadId() };
    for (id, owned) in
        larp_core::process_threads::current(THREAD_QUERY_INFORMATION | THREAD_SET_INFORMATION)
    {
        if id == me {
            continue;
        }
        let thread = owned.as_raw_handle();
        if d3d_background(thread) {
            targets.push(owned);
        } else if (nvcomp.is_some() || nvwgf.is_some())
            && let Some(addr) = start_address(thread)
        {
            if nvcomp.as_ref().is_some_and(|r| r.contains(&addr)) {
                targets.push(owned);
            } else if nvwgf.as_ref().is_some_and(|r| r.contains(&addr)) {
                groups.entry(addr).or_default().push(owned);
            }
        }
    }
    // nvwgf2umx has unrelated singleton threads. Only consider a pool of
    // three or more workers sharing exactly the same entry, as in V12.
    targets.extend(groups.into_values().filter(|g| g.len() >= 3).flatten());
    targets
}

struct Policy {
    place: Placement,
    priority: Option<i32>,
}

fn policy() -> &'static Policy {
    static POLICY: OnceLock<Policy> = OnceLock::new();
    POLICY.get_or_init(|| Policy {
        place: placement(
            std::env::var("LARP_DRIVER_THREADS").ok().as_deref(),
            larp_core::thread_policy::efficiency_cpu_sets,
            allowed,
        ),
        // Lowering these threads can cause priority inversion on synchronous
        // PSO creation. Never do so merely because placement was requested.
        priority: std::env::var("LARP_THROTTLE_NV_COMPILER")
            .is_ok_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("on"))
            .then(|| {
                std::env::var("LARP_NV_COMPILER_PRIO")
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .map(|p| p.clamp(-15, 0))
                    .unwrap_or(THREAD_PRIORITY_BELOW_NORMAL)
            }),
    })
}

pub(super) fn sync(bulk: bool) {
    let policy = policy();
    if policy.place == Placement::Default && policy.priority.is_none() {
        return;
    }
    // One worker does the sweep. A second worker must never block behind it.
    static LAST: Mutex<Option<(Instant, bool, usize, usize)>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last.is_some_and(|(when, was, ..)| was == bulk && when.elapsed() < Duration::from_secs(5)) {
        return;
    }
    let priority = policy
        .priority
        .map(|p| if bulk { THREAD_PRIORITY_NORMAL } else { p });
    let (mut placed, mut adjusted) = (0usize, 0usize);
    for owned in compiler_pool() {
        let thread = owned.as_raw_handle();
        // SAFETY: live, process-local handles with set access. CPU set IDs
        // have static storage, and explicit masks respect process affinity.
        unsafe {
            placed += usize::from(match policy.place {
                Placement::Default => false,
                Placement::Efficient(ids) => {
                    let mut count = 0;
                    let mut current = [0u32; 64];
                    GetThreadSelectedCpuSets(thread, current.as_mut_ptr(), 64, &mut count) != 0
                        && (current.get(..count as usize) == Some(ids)
                            || count == 0
                                && SetThreadSelectedCpuSets(thread, ids.as_ptr(), ids.len() as u32)
                                    != 0)
                }
                Placement::LastTwo(mask) => SetThreadAffinityMask(thread, mask) != 0,
            });
            if let Some(prio) = priority {
                adjusted += usize::from(SetThreadPriority(thread, prio) != 0);
            }
        }
    }
    if (placed > 0 || adjusted > 0)
        && last.is_none_or(|(_, was, p, a)| (was, p, a) != (bulk, placed, adjusted))
    {
        tracing::info!(placed, adjusted, bulk, ?priority, placement = ?policy.place, "D3D12/NVIDIA compiler workers");
    }
    *last = Some((Instant::now(), bulk, placed, adjusted));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_one_pins_and_respects_sparse_process_masks() {
        for value in [None, Some(" AUTO ")] {
            assert_eq!(placement(value, || &[], || panic!()), Placement::Default);
            assert_eq!(
                placement(value, || &[8, 10], || panic!()),
                Placement::Efficient(&[8, 10])
            );
        }
        for value in ["0", "no", "?"] {
            assert_eq!(
                placement(Some(value), || panic!(), || panic!()),
                Placement::Default
            );
        }
        assert_eq!(
            placement(Some("1"), || panic!(), || 0x7ff),
            Placement::Default
        );
        assert_eq!(
            placement(Some("1"), || panic!(), || 0xfff),
            Placement::LastTwo(0xc00)
        );
        assert_eq!(
            placement(Some("1"), || panic!(), || 0xa3ff),
            Placement::LastTwo(0xa000)
        );
    }
}
