//! Serial thread priorities and soft placement, adapted from recompdev/tequila
//! Classic (4d901129) and larp-more-better v0.6.3, GPL-3.0-or-later.
//! Only the tick and frame-token hooks identify the two serial roles. CPU
//! sets stay optional. Neither role changes a hard affinity mask.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Prio,
    HybridAuto,
}

fn parse_mode(raw: Option<&str>) -> Mode {
    match raw
        .unwrap_or("off")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "auto" | "hybrid" | "hybrid-auto" | "hybrid_auto" | "1" | "on" | "true" | "yes" => {
            Mode::HybridAuto
        }
        "prio" | "priority" => Mode::Prio,
        _ => Mode::Off,
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(std::env::var("LARP_SMT_POLICY").ok().as_deref()))
}

#[derive(Default, Debug)]
struct Topology {
    // Windows CPU set IDs, which need not equal logical processor indices.
    performance: Vec<(u32, u8)>,
    efficiency: Vec<u32>,
    group: u16,
}

/// Parse variable-length SYSTEM_CPU_SET_INFORMATION records. Restrict both
/// tiers to the process mask, skipping parked and other processes' sets.
/// Treat ambiguous or partial topology as unavailable.
#[cfg(any(windows, test))]
fn classify(mut data: &[u8], group: u16, allowed: u64) -> Option<Topology> {
    let mut rows: Vec<(u32, u8, u8, bool)> = Vec::new();
    let mut seen = 0u64;
    while !data.is_empty() {
        let len = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let row = data.get(..len)?;
        let kind = u32::from_le_bytes(row.get(4..8)?.try_into().ok()?);
        data = &data[len..];
        if kind != 0 {
            continue;
        }
        if len < 32 {
            return None;
        }
        if u16::from_le_bytes(row[12..14].try_into().ok()?) != group {
            continue;
        }
        let id = u32::from_le_bytes(row[8..12].try_into().ok()?);
        let lp = row[14];
        let mask = 1u64.checked_shl(u32::from(lp))?;
        if id == 0 || seen & mask != 0 || rows.iter().any(|&(other, ..)| other == id) {
            return None;
        }
        seen |= mask;
        let flags = row[19]; // parked/allocated/allocated-to-us/realtime
        let eligible = flags & 9 == 0 && flags & 6 != 2 && mask & allowed != 0;
        rows.push((id, lp, row[18], eligible));
    }
    let fastest = rows.iter().map(|&(_, _, class, _)| class).max()?;
    let mut topology = Topology {
        group,
        ..Topology::default()
    };
    for (id, lp, class, eligible) in rows {
        if !eligible {
            continue;
        }
        if class == fastest {
            topology.performance.push((id, lp));
        } else {
            topology.efficiency.push(id);
        }
    }
    if topology.efficiency.is_empty() || topology.performance.is_empty() {
        return None;
    }
    Some(topology)
}

fn topology() -> &'static Topology {
    static SETS: OnceLock<Topology> = OnceLock::new();
    SETS.get_or_init(|| {
        #[cfg(windows)]
        if let Some(sets) = win::discover() {
            return sets;
        }
        Topology::default()
    })
}

/// Available independently of LARP_SMT_POLICY for driver worker placement.
/// Empty on homogeneous systems or when soft placement isn't supported.
pub fn efficiency_cpu_sets() -> &'static [u32] {
    &topology().efficiency
}

pub fn init() {
    let requested = mode();
    let soft = requested == Mode::HybridAuto && !topology().performance.is_empty();
    tracing::info!(
        ?requested,
        soft,
        "thread policy: LARP_SMT_POLICY (serial tick and render)"
    );
}

pub fn enter_critical_tick_thread() {
    #[cfg(windows)]
    win::enter(0);
}

pub fn enter_critical_render_thread() {
    #[cfg(windows)]
    win::enter(1);
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::{ptr, sync::Mutex, thread::ThreadId};
    use windows_sys::Win32::{
        Foundation::{DuplicateHandle, HANDLE},
        System::{
            LibraryLoader::{GetModuleHandleA, GetProcAddress},
            SystemInformation::GROUP_AFFINITY,
            Threading::{
                GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask,
                GetProcessGroupAffinity, GetThreadGroupAffinity, GetThreadPriority,
                SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_QUERY_INFORMATION,
                THREAD_SET_INFORMATION,
            },
        },
    };

    type Query = unsafe extern "system" fn(HANDLE, *mut u32, u32, *mut u32) -> i32;
    type Select = unsafe extern "system" fn(HANDLE, *const u32, u32) -> i32;
    type SystemSets = unsafe extern "system" fn(*mut u64, u32, *mut u32, HANDLE, u32) -> i32;
    struct Api {
        process: Query,
        thread: Query,
        select: Select,
        system: SystemSets,
    }

    // Resolve the optional APIs together. Older systems still get priority hints.
    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let dll = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
            if dll.is_null() {
                return None;
            }
            let proc = |name: &std::ffi::CStr| GetProcAddress(dll, name.as_ptr().cast());
            Some(Api {
                process: std::mem::transmute::<_, Query>(proc(c"GetProcessDefaultCpuSets")?),
                thread: std::mem::transmute::<_, Query>(proc(c"GetThreadSelectedCpuSets")?),
                select: std::mem::transmute::<_, Select>(proc(c"SetThreadSelectedCpuSets")?),
                system: std::mem::transmute::<_, SystemSets>(proc(c"GetSystemCpuSetInformation")?),
            })
        })
        .as_ref()
    }

    fn selected(query: Query, handle: HANDLE) -> Option<Vec<u32>> {
        let mut ids = [0u32; 64];
        let mut count = 0;
        if unsafe { query(handle, ids.as_mut_ptr(), 64, &mut count) } == 0 {
            return None;
        }
        Some(ids.get(..count as usize)?.to_vec())
    }

    pub(super) fn discover() -> Option<Topology> {
        let api = api()?;
        // SAFETY: Win32 pseudo-handle for this process, valid output buffers.
        unsafe {
            let process = GetCurrentProcess();
            let (mut allowed, mut system) = (0, 0);
            let (mut group, mut groups) = (0, 1);
            if GetProcessGroupAffinity(process, &mut groups, &mut group) == 0
                || groups != 1
                || GetProcessAffinityMask(process, &mut allowed, &mut system) == 0
                || !selected(api.process, process)?.is_empty()
            {
                return None;
            }
            let mut needed = 0;
            (api.system)(ptr::null_mut(), 0, &mut needed, process, 0);
            if needed == 0 {
                return None;
            }
            let mut words = vec![0u64; (needed as usize).div_ceil(8)];
            let mut written = 0;
            if (api.system)(words.as_mut_ptr(), needed, &mut written, process, 0) == 0
                || written > needed
            {
                return None;
            }
            classify(
                std::slice::from_raw_parts(words.as_ptr().cast(), written as usize),
                group,
                allowed as u64,
            )
        }
    }

    fn soft_place(thread: HANDLE, sets: &Topology) -> Option<Vec<u32>> {
        if sets.performance.is_empty() {
            return None;
        }
        let api = api()?;
        let mut affinity = GROUP_AFFINITY::default();
        // Do not overwrite an explicit CPU selection or fight the title's existing mask.
        if !selected(api.thread, thread)?.is_empty()
            || unsafe { GetThreadGroupAffinity(thread, &mut affinity) } == 0
            || affinity.Group != sets.group
        {
            return None;
        }
        let mut ids: Vec<_> = sets
            .performance
            .iter()
            .filter_map(|&(id, lp)| ((affinity.Mask as u64) & (1u64 << lp) != 0).then_some(id))
            .collect();
        ids.sort_unstable();
        if ids.len() < 2 || unsafe { (api.select)(thread, ids.as_ptr(), ids.len() as u32) } == 0 {
            return None;
        }
        Some(ids)
    }

    // A duplicated handle survives role migration and can never refer to a
    // recycled thread ID. A combined tick/render driver owns a single lease.
    struct Owner {
        handle: OwnedHandle,
        id: ThreadId,
        prior: Option<i32>,
        sets: Option<Vec<u32>>,
    }

    impl Owner {
        fn claim(id: ThreadId, mode: Mode) -> Option<Self> {
            let mut handle = ptr::null_mut();
            // SAFETY: current process/thread, transfer the new handle exactly once.
            unsafe {
                let process = GetCurrentProcess();
                let access = THREAD_QUERY_INFORMATION | THREAD_SET_INFORMATION;
                if DuplicateHandle(
                    process,
                    GetCurrentThread(),
                    process,
                    &mut handle,
                    access,
                    0,
                    0,
                ) == 0
                {
                    return None;
                }
                let owned = OwnedHandle::from_raw_handle(handle);
                let priority = GetThreadPriority(handle);
                // Failure returns i32::MAX. Respect existing higher priorities too.
                let prior = (priority < THREAD_PRIORITY_ABOVE_NORMAL
                    && SetThreadPriority(handle, THREAD_PRIORITY_ABOVE_NORMAL) != 0)
                    .then_some(priority);
                let sets = if mode == Mode::HybridAuto {
                    soft_place(handle, topology())
                } else {
                    None
                };
                Some(Self {
                    handle: owned,
                    id,
                    prior,
                    sets,
                })
            }
        }
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            let thread = self.handle.as_raw_handle();
            // Only undo values we set. The thread may already have terminated.
            if let Some(ids) = &self.sets
                && let Some(api) = api()
                && let Some(mut current) = selected(api.thread, thread)
            {
                current.sort_unstable();
                if &current == ids {
                    unsafe {
                        (api.select)(thread, ptr::null(), 0);
                    }
                }
            }
            if let Some(prior) = self.prior
                && unsafe { GetThreadPriority(thread) } == THREAD_PRIORITY_ABOVE_NORMAL
            {
                unsafe {
                    SetThreadPriority(thread, prior);
                }
            }
        }
    }

    #[derive(Default)]
    struct Roles {
        current: [Option<ThreadId>; 2],
        owners: Vec<Owner>,
    }

    impl Roles {
        fn enter(&mut self, role: usize, mode: Mode) {
            let id = std::thread::current().id();
            if self.current[role] == Some(id) {
                return;
            }
            self.current[role] = Some(id);
            self.owners.retain(|o| self.current.contains(&Some(o.id)));
            if !self.owners.iter().any(|o| o.id == id)
                && let Some(owner) = Owner::claim(id, mode)
            {
                self.owners.push(owner);
            }
        }
    }

    pub(super) fn enter(role: usize) {
        static ROLES: Mutex<Roles> = Mutex::new(Roles {
            current: [None; 2],
            owners: Vec::new(),
        });
        let policy = mode();
        if policy != Mode::Off {
            ROLES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .enter(role, policy);
        }
    }

    #[test]
    fn combined_driver_uses_one_lease_and_restores_priority_when_both_roles_move() {
        // Isolate the priority changes from the harness worker.
        std::thread::spawn(|| {
            let thread = unsafe { GetCurrentThread() };
            assert_ne!(unsafe { SetThreadPriority(thread, 0) }, 0);
            let mut roles = Roles::default();
            roles.enter(0, Mode::Prio);
            roles.enter(1, Mode::Prio);
            assert_eq!(roles.owners.len(), 1);
            assert_eq!(
                unsafe { GetThreadPriority(thread) },
                THREAD_PRIORITY_ABOVE_NORMAL
            );
            std::thread::scope(|s| {
                s.spawn(|| {
                    roles.enter(0, Mode::Prio);
                })
                .join()
                .unwrap();
            });
            assert_eq!(roles.owners.len(), 2);
            assert_eq!(
                unsafe { GetThreadPriority(thread) },
                THREAD_PRIORITY_ABOVE_NORMAL
            );
            std::thread::scope(|s| {
                s.spawn(|| {
                    roles.enter(1, Mode::Prio);
                })
                .join()
                .unwrap();
            });
            assert_eq!(unsafe { GetThreadPriority(thread) }, 0);
        })
        .join()
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_auto_is_default_and_unknown_values_are_off() {
        assert_eq!(parse_mode(None), Mode::Off);
        for value in [Some(" Hybrid-Auto "), Some("on"), Some("1")] {
            assert_eq!(parse_mode(value), Mode::HybridAuto);
        }
        assert_eq!(parse_mode(Some("prio")), Mode::Prio);
        for value in ["0", "OFF", "", "typo"] {
            assert_eq!(parse_mode(Some(value)), Mode::Off);
        }
    }

    fn record(lp: u8, class: u8, flags: u8) -> [u8; 32] {
        let mut row = [0; 32];
        row[0] = 32;
        row[8..12].copy_from_slice(&(256 + u32::from(lp)).to_le_bytes());
        row[14] = lp;
        row[15] = lp / 2;
        row[18] = class;
        row[19] = flags;
        row
    }

    #[test]
    fn homogeneous_six_core_smt_never_selects_cpu_sets() {
        let data: Vec<_> = (0..12).flat_map(|i| record(i, 0, 0)).collect();
        assert!(classify(&data, 0, 0xfff).is_none());
    }

    #[test]
    fn hybrid_keeps_only_eligible_cpu_ids_in_the_process_group() {
        let mut foreign = record(0, 3, 0);
        foreign[12] = 1;
        let data = [
            foreign,
            record(0, 2, 0),
            record(1, 2, 0),
            record(2, 2, 0),
            record(3, 1, 0),
            record(4, 1, 1),
            record(5, 1, 2),
            record(6, 1, 6),
            record(7, 1, 8),
        ]
        .concat();
        let sets = classify(&data, 0, 0xfb).unwrap();
        assert_eq!(sets.group, 0);
        assert_eq!(sets.performance, [(256, 0), (257, 1)]);
        assert_eq!(sets.efficiency, [259, 262]);
        assert!(classify(&data, 0, 3).is_none());
    }

    #[test]
    fn malformed_or_duplicate_records_decline_placement() {
        let data = [record(0, 1, 0), record(1, 0, 0)].concat();
        for len in 0..data.len() {
            assert!(classify(&data[..len], 0, !0).is_none());
        }
        for (at, byte) in [
            (0, 0),
            (0, 7),
            (32, 33),
            (32 + 8, 0),
            (32 + 14, 0),
            (32 + 14, 64),
        ] {
            let mut bad = data.clone();
            bad[at] = byte;
            assert!(classify(&bad, 0, !0).is_none());
        }
    }
}
