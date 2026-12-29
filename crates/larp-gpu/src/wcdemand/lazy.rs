//! Opt-in for the title's long-lived coherent heaps only. Unlike the WC
//! allocator there is no suballocation lifetime contract here. Never give
//! bytes back on a suballocation free. Kernel copies must call prepare:
//! they cannot depend on a user-mode exception being delivered.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_ADDRESS, ERROR_INVALID_PARAMETER, EXCEPTION_ACCESS_VIOLATION, NTSTATUS, SetLastError,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, MEM_RESET, MEMORY_BASIC_INFORMATION, PAGE_READWRITE,
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_READONLY, PAGE_WRITECOPY,
    VirtualAlloc, VirtualFree, VirtualQuery,
};

const BLOCK: usize = 64 << 10;
const MAX: usize = 16 << 30;
const EDITING: usize = 1 << (usize::BITS - 1);

// Fixed metadata: a VEH cannot wait on a heap allocator or a mutex held
// by the interrupted thread. Each bit marks a block handed to Windows
// (including subsequent explicit decommits, which must stay decommitted).
struct Heap {
    base: AtomicUsize,
    len: AtomicUsize,
    pins: AtomicUsize,
    native: [AtomicU64; MAX / BLOCK / 64],
    // Serialize the first native commit per block. A late second commit
    // must not change protection set after the first one completed.
    committing: [AtomicU64; MAX / BLOCK / 64],
    check_pages: AtomicBool,
}

static HEAPS: [Heap; 8] = [const {
    Heap {
        base: AtomicUsize::new(0),
        len: AtomicUsize::new(0),
        pins: AtomicUsize::new(0),
        native: [const { AtomicU64::new(0) }; MAX / BLOCK / 64],
        committing: [const { AtomicU64::new(0) }; MAX / BLOCK / 64],
        check_pages: AtomicBool::new(false),
    }
}; 8];
static EDIT: Mutex<()> = Mutex::new(());
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("LARP_XMEM_LAZY_COMMIT").as_deref() == Ok("1") && !crate::runs_under_wine())
}

pub fn eligible(size: usize, kind: u32, flags: u64, protect: u32) -> bool {
    (64 << 20..=MAX).contains(&size)
        && size.is_multiple_of(BLOCK)
        && (kind, flags, protect) == (0x2000_3000, 0x183, 0x22004)
}

/// Publish only after installing the VEH. False means commit eagerly.
/// # Safety
/// Caller exclusively owns a fresh, aligned RW reservation of this size
/// and routes its release through virtual_free.
pub unsafe fn register(base: usize, len: usize) -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    if base == 0 || !base.is_multiple_of(BLOCK) || len == 0 || len > MAX || !len.is_multiple_of(BLOCK)
        || base.checked_add(len).is_none()
    {
        return false;
    }
    // SAFETY: process-lifetime function, no dynamically freed VEH data.
    if !*INSTALLED.get_or_init(|| unsafe { !AddVectoredExceptionHandler(1, Some(fault)).is_null() }) {
        return false;
    }
    let _edit = EDIT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(heap) = HEAPS.iter().find(|h| h.base.load(SeqCst) == 0) else {
        return false;
    };
    for word in &heap.native[..(len / BLOCK).div_ceil(64)] {
        word.store(0, Relaxed);
    }
    heap.check_pages.store(false, Relaxed);
    heap.len.store(len, Relaxed);
    heap.base.store(base, SeqCst);
    ACTIVE.fetch_add(1, Release);
    true
}

impl Heap {
    // Keep the heap visible during a partial decommit. Other first touches
    // must retry, never fall through to an unhandled AV or an unprepared I/O.
    // Only the editor closes the gate, after preparing any partial edges.
    fn with<T>(&self, base: usize, f: impl FnOnce(usize) -> T) -> Option<T> {
        while self.pins.fetch_add(1, SeqCst) & EDITING != 0 {
            self.pins.fetch_sub(1, SeqCst);
            while self.pins.load(Acquire) & EDITING != 0 {
                std::hint::spin_loop();
            }
        }
        let result = (self.base.load(SeqCst) == base).then(|| f(self.len.load(Relaxed)));
        self.pins.fetch_sub(1, SeqCst);
        result
    }

    fn bit(&self, block: usize) -> (&AtomicU64, u64) {
        (&self.native[block / 64], 1 << (block % 64))
    }

    fn materialize(&self, base: usize, block: usize) -> bool {
        let (word, mask) = self.bit(block);
        if word.load(Acquire) & mask != 0 {
            return true;
        }
        let busy = &self.committing[block / 64];
        while busy.fetch_or(mask, Acquire) & mask != 0 {
            while busy.load(Relaxed) & mask != 0 {
                std::hint::spin_loop();
            }
        }
        // SAFETY: pinned reservation. No heap calls or title accesses
        // while owning the bit. A failed commit is retryable.
        let at = (base + block * BLOCK) as *const _;
        let ok = word.load(Acquire) & mask != 0
            || !unsafe { VirtualAlloc(at, BLOCK, MEM_COMMIT, PAGE_READWRITE) }.is_null();
        if ok {
            word.fetch_or(mask, Release);
        }
        busy.fetch_and(!mask, Release);
        ok
    }
}

fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only inspects the address.
    (unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } != 0).then_some(info)
}

unsafe extern "system" fn fault(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows provides the exception record for this dispatch.
    let r = unsafe { &*(*info).ExceptionRecord };
    if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 || r.ExceptionInformation[0] > 1 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let at = r.ExceptionInformation[1];
    for heap in &HEAPS {
        let base = heap.base.load(SeqCst);
        if base == 0 || at.wrapping_sub(base) >= heap.len.load(Relaxed) {
            continue;
        }
        let handled = heap.with(base, |len| {
            if at - base >= len {
                return false;
            }
            let block = (at - base) / BLOCK;
            let (word, mask) = heap.bit(block);
            if word.load(Acquire) & mask != 0 {
                // A concurrent first touch may have completed. Never make
                // a read-only, guard or explicitly decommitted page RW.
                return query(at).is_some_and(|m| m.State == MEM_COMMIT && m.Protect == PAGE_READWRITE);
            }
            heap.materialize(base, block)
        });
        if handled == Some(true) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Materialize only intersecting blocks, including straddling copies.
/// Unrelated buffers stay subject to the original API's validation.
#[inline]
pub fn prepare(at: usize, len: usize) -> bool {
    if ACTIVE.load(Acquire) == 0 || len == 0 {
        return true;
    }
    prepare_range(at, len, Access::Kernel)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Kernel,
    Protect,
    Recommit,
    Read,
    Write,
}

impl Access {
    // Kernel APIs validate protection themselves. A user-mode copy must
    // reject inaccessible pages before constructing a Rust slice.
    fn allows(self, protect: u32) -> bool {
        let readable = PAGE_READONLY | PAGE_EXECUTE_READ;
        let writable = PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        match self {
            Self::Read => protect & PAGE_GUARD == 0 && protect & (readable | writable) != 0,
            Self::Write => protect & PAGE_GUARD == 0 && protect & writable != 0,
            _ => true,
        }
    }
}

/// As for prepare, but verify native protection for a direct user-mode copy.
/// The caller still owns the buffer's lifetime and synchronization.
#[inline]
pub fn prepare_read(at: usize, len: usize) -> bool {
    ACTIVE.load(Acquire) == 0 || len == 0 || prepare_range(at, len, Access::Read)
}

#[inline]
pub fn prepare_write(at: usize, len: usize) -> bool {
    ACTIVE.load(Acquire) == 0 || len == 0 || prepare_range(at, len, Access::Write)
}

pub fn before_protect(at: usize, len: usize) -> bool {
    ACTIVE.load(Acquire) == 0 || len == 0 || prepare_range(at, len, Access::Protect)
}

/// Back untouched blocks before an explicit reset or commit at a fixed
/// address. A commit may legitimately be filling a previously decommitted
/// hole. Its protection and the exact pages to recommit are the OS's job.
pub fn before_alloc(at: usize, len: usize, kind: u32) -> bool {
    if at == 0 || len == 0 || ACTIVE.load(Acquire) == 0 || kind & MEM_RESERVE != 0 {
        return true;
    }
    match kind {
        MEM_RESET => prepare_range(at, len, Access::Kernel),
        k if k & MEM_COMMIT != 0 => prepare_range(at, len, Access::Recommit),
        _ => true,
    }
}

fn prepare_range(at: usize, len: usize, access: Access) -> bool {
    let Some(end) = at.checked_add(len) else {
        // SAFETY: thread-local last error, as for an invalid API argument.
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return false;
    };
    for heap in &HEAPS {
        let base = heap.base.load(SeqCst);
        if base == 0 || end <= base || at >= base + heap.len.load(Relaxed) {
            continue;
        }
        let ready = heap.with(base, |size| {
            let first = at.saturating_sub(base) / BLOCK;
            let last = (end - base).min(size).div_ceil(BLOCK);
            if !(first..last).all(|block| heap.materialize(base, block)) {
                return Some(false); // Preserve the VirtualAlloc error.
            }
            if matches!(access, Access::Protect | Access::Recommit) {
                // A failed native call may cause extra checks, never a
                // false permission to dereference a protected page.
                heap.check_pages.store(true, Release);
            }
            if access != Access::Recommit && heap.check_pages.load(Acquire) {
                // A native bit covers 64 KiB. A decommit may remove just
                // one 4 KiB page. Never recreate the hole for an I/O call.
                let mut pos = at.max(base);
                while pos < end.min(base + size) {
                    let region = query(pos)?;
                    if region.State != MEM_COMMIT || !access.allows(region.Protect) || region.RegionSize == 0 {
                        return None;
                    }
                    pos = region.BaseAddress as usize + region.RegionSize;
                }
            }
            Some(true)
        });
        match ready.flatten() {
            Some(true) => {}
            Some(false) => return false,
            None => {
                // SAFETY: report a missing page before calling the kernel.
                unsafe { SetLastError(ERROR_INVALID_ADDRESS) };
                return false;
            }
        }
    }
    true
}

/// Return only the still-logically-committed part of a host reservation.
pub fn logical_size(base: usize, at: usize, bytes: usize) -> Option<usize> {
    reserved_run(base, at, bytes).and_then(|(lazy, size)| lazy.then_some(size))
}

/// A single OS reserve run can span both explicit holes and untouched
/// blocks. Split at a change in either direction for XMemVirtualQuery.
pub fn reserved_run(base: usize, at: usize, bytes: usize) -> Option<(bool, usize)> {
    if base == 0 || at < base || bytes == 0 {
        return None;
    }
    let heap = HEAPS.iter().find(|h| h.base.load(SeqCst) == base)?;
    heap.with(base, |len| {
        if at - base >= len {
            return None;
        }
        let mut end = at;
        let limit = at.saturating_add(bytes).min(base + len);
        let untouched = |p| {
            let (word, mask) = heap.bit((p - base) / BLOCK);
            word.load(Acquire) & mask == 0
        };
        let lazy = untouched(at);
        while end < limit && untouched(end) == lazy {
            end = (end + 1).next_multiple_of(BLOCK).min(limit);
        }
        Some((lazy, end - at))
    })?
}

/// # Safety
/// Same ownership and argument requirements as VirtualFree.
pub unsafe fn virtual_free(at: usize, size: usize, kind: u32) -> i32 {
    // SAFETY: original title call.
    let free = || unsafe { VirtualFree(at as *mut _, size, kind) };
    if ACTIVE.load(Acquire) == 0 || !matches!(kind, MEM_RELEASE | MEM_DECOMMIT) {
        return free();
    }
    let _edit = EDIT.lock().unwrap_or_else(|e| e.into_inner());
    for heap in &HEAPS {
        let base = heap.base.load(SeqCst);
        let len = heap.len.load(Relaxed);
        if base == 0 || at.wrapping_sub(base) >= len {
            continue;
        }
        let end = if size == 0 { base + len } else { at.saturating_add(size) };
        if end > base + len || (size == 0 && at != base) || (kind == MEM_RELEASE && size != 0) {
            // Do not let page rounding turn an invalid interior address
            // into a release that bypasses unpublication of the heap.
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return 0;
        }
        // Before decommitting a partial block give its surviving edges
        // real backing. A later fault must not resurrect the hole.
        if kind == MEM_DECOMMIT {
            for edge in [at, end] {
                if !edge.is_multiple_of(BLOCK) && !heap.materialize(base, (edge - base) / BLOCK) {
                    return 0;
                }
            }
        }
        // No allocator, logging, or title memory access with the gate closed.
        // Wait for any first touch that could race the native decommit.
        heap.pins.fetch_or(EDITING, SeqCst);
        while heap.pins.load(SeqCst) != EDITING {
            std::hint::spin_loop();
        }
        let ok = free();
        if ok != 0 && kind == MEM_RELEASE {
            heap.base.store(0, SeqCst);
            ACTIVE.fetch_sub(1, Release);
        } else if ok != 0 {
            for block in (at - base) / BLOCK..(end - base).div_ceil(BLOCK) {
                let (word, mask) = heap.bit(block);
                word.fetch_or(mask, Relaxed);
            }
            heap.check_pages.store(true, Relaxed);
        }
        heap.pins.fetch_and(!EDITING, SeqCst);
        return ok;
    }
    free()
}

/// Return reserved, committed and saved bytes for the registered coherent heaps.
/// The values are sampled together so the card-memory summary can publish one
/// consistent set of gauges without a second walk over the heaps.
#[inline]
fn saved_commit(reserved: u64, committed: u64) -> u64 {
    reserved.saturating_sub(committed)
}

pub(crate) fn summary() -> (u64, u64, u64) {
    if !enabled() {
        return (0, 0, 0);
    }
    let mut reserved = 0;
    let mut committed = 0;
    for heap in &HEAPS {
        let base = heap.base.load(SeqCst);
        if base == 0 {
            continue;
        }
        heap.with(base, |len| {
            reserved += len;
            if !heap.check_pages.load(Acquire) {
                committed += heap.native[..(len / BLOCK).div_ceil(64)].iter()
                    .map(|w| w.load(Relaxed).count_ones() as usize * BLOCK).sum::<usize>();
                return;
            }
            // Unusual explicit decommits can split a block into 4 KiB pages.
            let mut at = base;
            while at < base + len {
                let Some(m) = query(at) else { break };
                let bytes = m.RegionSize.min(base + len - at);
                if m.State == MEM_COMMIT {
                    committed += bytes;
                }
                at += bytes;
            }
        });
    }
    let r = reserved as u64;
    let c = committed as u64;
    (r, c, saved_commit(r, c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, VirtualProtect};

    #[test]
    fn eligible_matches_only_aligned_coherent_heaps() {
        assert!(eligible(64 << 20, 0x2000_3000, 0x183, 0x22004));
        assert!(eligible(256 << 20, 0x2000_3000, 0x183, 0x22004));
        assert!(!eligible((64 << 20) - BLOCK, 0x2000_3000, 0x183, 0x22004));
        assert!(!eligible((64 << 20) + 4096, 0x2000_3000, 0x183, 0x22004));
        assert!(!eligible(64 << 20, 0x2000_1000, 0x183, 0x22004));
        assert!(!eligible(64 << 20, 0x2000_3000, 0x184, 0x22004));
        assert!(!eligible(64 << 20, 0x2000_3000, 0x183, 0x04));
    }

    #[test]
    fn saved_commit_is_saturating() {
        assert_eq!(saved_commit(128 << 20, 64 << 20), 64 << 20);
        assert_eq!(saved_commit(64 << 20, 128 << 20), 0);
    }

    #[test]
    fn lazy_heap_faults_on_demand_prepares_and_respects_decommit_and_release() {
        let len = 4 * BLOCK;
        // SAFETY: private aligned reservation owned solely by this test.
        let base = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        assert!(unsafe { register(base, len) });
        assert_eq!(logical_size(base, base, len), Some(len));

        // 1. Fault-on-write materializes only block 0.
        // SAFETY: VEH commits block 0 on first touch.
        unsafe { (base as *mut u32).write_volatile(0x1122_3344) };
        assert_eq!(unsafe { (base as *const u32).read_volatile() }, 0x1122_3344);
        assert_eq!(logical_size(base, base, len), None);
        assert_eq!(logical_size(base, base + BLOCK, len - BLOCK), Some(3 * BLOCK));

        // 2. prepare() materializes block 2 without touching block 1.
        assert!(prepare(base + 2 * BLOCK + 128, 512));
        assert_eq!(logical_size(base, base + BLOCK, len - BLOCK), Some(BLOCK));
        assert_eq!(logical_size(base, base + 2 * BLOCK, 2 * BLOCK), None);
        assert_eq!(logical_size(base, base + 3 * BLOCK, BLOCK), Some(BLOCK));

        // 3. Explicit decommit on block 1 keeps block 0/2 intact and releases cleanly.
        assert_ne!(unsafe { virtual_free(base + BLOCK, BLOCK, MEM_DECOMMIT) }, 0);
        assert_eq!(unsafe { (base as *const u32).read_volatile() }, 0x1122_3344);
        assert_ne!(unsafe { virtual_free(base, 0, MEM_RELEASE) }, 0);
        assert_eq!(logical_size(base, base, len), None);
    }

    #[test]
    fn partial_decommit_preserves_edges_and_rejects_io_across_holes() {
        let len = 4 * BLOCK;
        // SAFETY: this test owns the whole reservation until release.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE) as usize;
            assert_ne!(base, 0);
            assert!(register(base, len));
            let gap = base + BLOCK - 4096;
            assert_ne!(virtual_free(gap + 1, BLOCK + 4096, MEM_DECOMMIT), 0);
            let crossing = prepare(gap - 1, 2);
            let hole = query(gap).unwrap().State;
            let left = prepare(base, BLOCK - 4096);
            let right = prepare(base + 2 * BLOCK + 4096, 1);
            let untouched = logical_size(base, base + 3 * BLOCK, BLOCK);
            assert_ne!(virtual_free(base, 0, MEM_RELEASE), 0);
            assert!(!crossing);
            assert_eq!(hole, MEM_RESERVE);
            assert!(left && right);
            assert_eq!(untouched, Some(BLOCK));
        }
    }

    #[test]
    fn decommit_splits_reserved_runs_and_explicit_recommit_restores_only_requested_pages() {
        // SAFETY: isolated reservation, with all release paths routed through the tracker.
        unsafe {
            let len = 4 * BLOCK;
            let ptr = VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_READWRITE);
            let base = ptr as usize;
            assert!(register(base, len));
            assert!(!prepare(base, usize::MAX));
            assert!(prepare(base, 0));
            assert_ne!(virtual_free(base + BLOCK, BLOCK, MEM_DECOMMIT), 0);
            assert_eq!(reserved_run(base, base, len), Some((true, BLOCK)));
            assert_eq!(reserved_run(base, base + BLOCK, len), Some((false, BLOCK)));
            assert_eq!(reserved_run(base, base + 2 * BLOCK, len), Some((true, 2 * BLOCK)));
            assert!(!before_alloc(base + BLOCK, 1, MEM_RESET));
            assert!(before_alloc(base + BLOCK, 4096, MEM_COMMIT));
            let page = (base + BLOCK) as *const _;
            assert!(!VirtualAlloc(page, 4096, MEM_COMMIT, PAGE_READWRITE).is_null());
            assert!(prepare(base + BLOCK, 4096));
            assert!(!prepare(base + BLOCK, 4097));
            assert!(before_alloc(base, 1, MEM_RESET));
            assert!(!VirtualAlloc(ptr, 4096, MEM_RESET, PAGE_READWRITE).is_null());
            let mut old = 0;
            assert_ne!(VirtualProtect(ptr, 4096, PAGE_READONLY, &mut old), 0);
            assert!(prepare(base, 1));
            assert_eq!(query(base).unwrap().Protect, PAGE_READONLY);
            assert_ne!(virtual_free(base, 0, MEM_DECOMMIT), 0);
            assert!(!prepare(base, 1));
            assert_eq!(logical_size(base, base, len), None);
            assert_ne!(virtual_free(base, 0, MEM_RELEASE), 0);
            assert_eq!(reserved_run(base, base, len), None);
        }
    }

    #[test]
    fn native_protections_reject_direct_writes_and_survive_invalid_release() {
        // SAFETY: isolated reservation. Never dereference an inaccessible page.
        unsafe {
            let ptr = VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE, PAGE_READWRITE);
            let base = ptr as usize;
            assert!(register(base, 2 * BLOCK));
            assert_eq!(virtual_free(base + 1, 0, MEM_RELEASE), 0);
            assert_eq!(virtual_free(base, BLOCK, MEM_RELEASE), 0);
            assert_eq!(logical_size(base, base, 2 * BLOCK), Some(2 * BLOCK));
            let mut old = 0;
            for (protection, can_read, can_write) in [
                (PAGE_READONLY, true, false), (PAGE_NOACCESS, false, false),
                (PAGE_READWRITE | PAGE_GUARD, false, false), (PAGE_READWRITE, true, true),
            ] {
                assert!(before_protect(base, 4096));
                assert_ne!(VirtualProtect(ptr, 4096, protection, &mut old), 0);
                assert_eq!(prepare_read(base, 4097), can_read);
                assert_eq!(prepare_write(base, 4097), can_write);
                assert!(prepare_write(base + 4096, 1));
                assert_eq!(query(base).unwrap().Protect, protection);
            }
            assert_ne!(virtual_free(base, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn concurrent_veh_and_io_first_touches_preserve_write_watch_and_neighbours() {
        use windows_sys::Win32::System::Memory::GetWriteWatch;
        const MEM_WRITE_WATCH: u32 = 0x20_0000; // as in the XMem allocator
        // SAFETY: one disjoint byte per thread. No API decommits or changes
        // protection until every thread has joined.
        unsafe {
            let ptr = VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE);
            let base = ptr as usize;
            assert!(register(base, 2 * BLOCK));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for i in 0..4 {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        let at = base + 4096 * i;
                        if i % 2 == 0 {
                            assert!(prepare_write(at, 1));
                        }
                        (at as *mut u8).write_volatile(i as u8 + 10);
                    });
                }
            });
            let mut pages = [std::ptr::null_mut(); 32];
            let mut count = pages.len();
            let mut granularity = 0;
            assert_eq!(GetWriteWatch(0, ptr, 2 * BLOCK, pages.as_mut_ptr(), &mut count, &mut granularity), 0);
            for i in 0..4 {
                assert!(pages[..count].contains(&ptr.byte_add(4096 * i)));
                assert_eq!((base as *const u8).add(4096 * i).read_volatile(), i as u8 + 10);
            }
            assert_eq!(query(base + BLOCK).unwrap().State, MEM_RESERVE);
            assert_ne!(virtual_free(base, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn partial_free_never_hides_a_pinned_heap_from_a_disjoint_first_touch() {
        // SAFETY: the pin prevents decommit until the reader has been started.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE, PAGE_READWRITE) } as usize;
        assert!(unsafe { register(base, 2 * BLOCK) });
        let heap = HEAPS.iter().find(|h| h.base.load(SeqCst) == base).unwrap();
        std::thread::scope(|scope| {
            let (free, read) = heap.with(base, |_| {
                let free = scope.spawn(move || unsafe { virtual_free(base, BLOCK, MEM_DECOMMIT) });
                while heap.pins.load(SeqCst) & EDITING == 0 {
                    std::thread::yield_now();
                }
                assert_eq!(heap.base.load(SeqCst), base);
                let read = scope.spawn(move || prepare(base + BLOCK, 1));
                (free, read)
            }).unwrap();
            assert_ne!(free.join().unwrap(), 0);
            assert!(read.join().unwrap());
        });
        assert_eq!(query(base).unwrap().State, MEM_RESERVE);
        assert_eq!(query(base + BLOCK).unwrap().State, MEM_COMMIT);
        assert_ne!(unsafe { virtual_free(base, 0, MEM_RELEASE) }, 0);
    }
}
