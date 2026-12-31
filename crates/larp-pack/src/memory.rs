//! Limit both archive readers and the translator, including explicit --threads/--jobs requests.
//! The driver pipeline compiler has a separate budget in the Native runtime.
use std::io;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
// Keep room for Windows, the launcher and the already collected containers.
const RESERVE: u64 = 2 * GIB;
const PER_WORKER: u64 = 384 * MIB;

#[derive(Clone, Copy)]
struct Snapshot {
    physical: u64,
    free: u64,
    commit: u64,
}

#[cfg(windows)]
fn snapshot() -> Option<Snapshot> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: the buffer is writable and has the specified size. Failure uses the conservative default.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(Snapshot {
        physical: status.ullTotalPhys,
        free: status.ullAvailPhys,
        commit: status.ullAvailPageFile,
    })
}

#[cfg(not(windows))]
fn snapshot() -> Option<Snapshot> {
    None
}

fn limited(requested: usize, memory: Option<Snapshot>) -> usize {
    let Some(m) = memory else { return requested.clamp(1, 2) };
    let limit = if m.physical <= 8 * GIB { 2 } else if m.physical <= 16 * GIB { 8 } else { 32 };
    let headroom = m.free.min(m.commit).saturating_sub(RESERVE);
    requested.clamp(1, limit).min((headroom / PER_WORKER).max(1) as usize)
}

/// The maximum usable count for this pass. Recheck after reading the shader archive.
pub fn worker_limit(requested: usize) -> usize {
    limited(requested, snapshot())
}

fn enough(memory: Option<Snapshot>) -> io::Result<()> {
    if memory.is_some_and(|m| m.commit < GIB || m.free < PER_WORKER) {
        return Err(io::Error::other("Leek Build needs more available memory to prepare Native shaders. Close other applications and retry."));
    }
    Ok(())
}

/// Stop at a resumable boundary under severe commit or working-set pressure.
pub fn check() -> io::Result<()> {
    enough(snapshot())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_for_16_gib_hosts_and_oversized_requests() {
        let free = Snapshot { physical: 16 * GIB, free: 12 * GIB, commit: 20 * GIB };
        assert_eq!(limited(usize::MAX, Some(free)), 8);
        assert_eq!(limited(2, Some(free)), 2);
        assert_eq!(limited(0, Some(free)), 1);
        assert_eq!(limited(32, Some(Snapshot { physical: 8 * GIB, ..free })), 2);
        assert_eq!(limited(16, Some(Snapshot { physical: 32 * GIB, ..free })), 16);
        assert_eq!(limited(16, None), 2);
        for m in [Snapshot { free: RESERVE + PER_WORKER, ..free }, Snapshot { commit: RESERVE + PER_WORKER, ..free }] {
            assert_eq!(limited(16, Some(m)), 1);
            assert!(enough(Some(m)).is_ok());
        }
        for m in [Snapshot { free: 0, ..free }, Snapshot { commit: GIB - 1, ..free }] {
            assert!(enough(Some(m)).is_err());
        }
    }
}
