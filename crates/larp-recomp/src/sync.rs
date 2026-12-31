//! TTAS, queue dequeue and residency marking, adapted from
//! larpalpatin/LarpCeption sync.rs (GPL-3.0-or-later).
use std::sync::atomic::{
    AtomicPtr, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release, SeqCst},
};

const UNLOCKED_STATE: u64 = 0xffff_ffff_0000_0000;
type InitTlsTidFn = unsafe extern "win64" fn() -> u32;
type CritSectionWaitFn = unsafe extern "win64" fn(*mut u8, u32, u64) -> u8;
static TLS_INDEX: AtomicU32 = AtomicU32::new(u32::MAX);
static INIT: AtomicUsize = AtomicUsize::new(0);
static WAIT: AtomicUsize = AtomicUsize::new(0);
static MANAGER: AtomicUsize = AtomicUsize::new(0);

/// # Safety
/// Called once before any guest threads start, with verified retail helpers
/// and the actual loader TLS index. All addresses remain live until exit.
pub unsafe fn bind_lock(index: u32, init: usize, wait: usize) {
    TLS_INDEX.store(index, Relaxed);
    INIT.store(init, Relaxed);
    WAIT.store(wait, Relaxed);
}

/// # Safety
/// As for bind_lock, with the verified pointer slot for the residency manager.
pub unsafe fn bind_streaming(slot: usize) {
    MANAGER.store(slot, Relaxed);
}

/// # Safety
/// Only callable on title threads after bind_lock, with a live recursive lock.
pub unsafe extern "win64" fn critical_section_lock(lock: *mut u8) {
    let slots: *const *mut u8;
    // SAFETY: the title uses static TLS. The loader redirects guest loads
    // of gs:[58h], but our host code must select the module slot itself.
    unsafe {
        core::arch::asm!("mov {}, gs:[0x58]",out(reg) slots,options(nostack,readonly,preserves_flags));
        let tls = *slots.add(TLS_INDEX.load(Relaxed) as usize);
        critical_section_lock_inner(
            lock,
            tls.add(0x1454).cast(),
            std::mem::transmute::<usize, InitTlsTidFn>(INIT.load(Relaxed)),
            std::mem::transmute::<usize, CritSectionWaitFn>(WAIT.load(Relaxed)),
        );
    }
}
#[inline(always)]
unsafe fn critical_section_lock_inner(
    lock: *mut u8,
    tid_slot: *mut u32,
    init_tid: InitTlsTidFn,
    slow_wait: CritSectionWaitFn,
) {
    // SAFETY: caller ensures `lock` and `tid_slot` are valid for the title.
    let mut spin_budget = unsafe { (lock.add(0x1c) as *const u32).read() };
    let state_atomic = unsafe { &*(lock as *const AtomicU64) };
    let mut state = state_atomic.load(Relaxed);

    let mut tid = unsafe { tid_slot.read() };
    if tid == u32::MAX {
        tid = unsafe { init_tid() };
        unsafe { tid_slot.write(tid) };
    }

    // Reentrant fast path: current thread already owns the lock.
    if (state >> 32) as u32 == tid {
        let depth = unsafe { lock.add(0x10) as *mut u32 };
        unsafe { depth.write(depth.read().wrapping_add(1)) };
        return;
    }

    let desired = ((tid as u64) << 32) | 1;

    // TTAS spin loop: test with a shared-cache-line read before issuing LOCK CMPXCHG,
    // and execute inline `PAUSE` instead of calling out-of-line `+0x4f4b620`.
    // A one-PAUSE poll regressed short critical sections on the 5500.
    // Back off on failed attempts only. Keep the original total PAUSE
    // budget and take the wait helper as soon as the budget runs out.
    let mut pause = 8;
    if spin_budget != 0 {
        loop {
            if state == UNLOCKED_STATE
                && state_atomic
                    .compare_exchange_weak(UNLOCKED_STATE, desired, Acquire, Relaxed)
                    .is_ok()
            {
                unsafe { (lock.add(0x10) as *mut u32).write(1) };
                return;
            }
            let n = pause.min(spin_budget);
            for _ in 0..n {
                core::hint::spin_loop();
            }
            spin_budget -= n;
            pause = (pause * 2).min(32);
            if spin_budget == 0 {
                break;
            }
            state = state_atomic.load(Relaxed);
        }
        state = state_atomic.load(Relaxed);
    }

    // Contended fallback: CAS when unlocked, otherwise yield to the title's wait helper.
    loop {
        if state == UNLOCKED_STATE {
            match state_atomic.compare_exchange(UNLOCKED_STATE, desired, Acquire, Relaxed) {
                Ok(_) => {
                    unsafe { (lock.add(0x10) as *mut u32).write(1) };
                    return;
                }
                Err(actual) => {
                    state = actual;
                    continue;
                }
            }
        }
        if unsafe { slow_wait(lock, tid, state) } != 0 {
            return;
        }
        state = state_atomic.load(Relaxed);
    }
}
const MPMC_RING_STRIDE: usize = 0x6008;
const MPMC_RING_MASK: u32 = 0x7ff; // 2048 slots
const MPMC_RING_CAP: u32 = 0x800;

/// Lock-free multi-priority Vyukov MPMC queue popper.
///
/// Layout of `pool` (`*const u8`):
/// - `[pool + 0x08]`: `*mut u8` base pointer to array of priority rings
/// - `[pool + 0x18]`: `i32` highest priority index (inclusive; `< 0` means none)
///
/// Layout of each ring (`0x6008` bytes):
/// - `[ring + 0x00]`: `AtomicU32` enqueue head
/// - `[ring + 0x04]`: `AtomicU32` dequeue tail
/// - `[ring + 0x08..0x2008]`: `[AtomicU32; 2048]` per-slot sequence numbers
/// - `[ring + 0x2008..0x6008]`: `[u64; 2048]` per-slot payloads
///
/// # Safety
/// The pool and all its priority rings follow this layout and remain live
/// throughout a pop. The producer publishes the payload before its sequence.
pub unsafe extern "win64" fn mpmc_priority_pop(pool: *const u8) -> usize {
    // SAFETY: `pool` is a valid RAGE priority queue array passed by the title.
    unsafe {
        let top_prio = (pool.add(0x18) as *const i32).read();
        if top_prio < 0 {
            return 0;
        }
        let mut prio = top_prio as isize;
        let rings = &*pool.add(8).cast::<AtomicPtr<u8>>();

        while prio >= 0 {
            let ring = rings.load(Acquire).add((prio as usize) * MPMC_RING_STRIDE);
            let head = (&*(ring as *const AtomicU32)).load(Relaxed);
            let tail_atomic = &*(ring.add(0x04) as *const AtomicU32);
            let tail = tail_atomic.load(Relaxed);

            // Fast empty check (inlined `+0x4d9da50`).
            if head != tail {
                // Both helpers reload the ring in the original function.
                let ring = rings.load(Acquire).add((prio as usize) * MPMC_RING_STRIDE);
                let tail_atomic = &*ring.add(4).cast::<AtomicU32>();
                let mut tail = tail_atomic.load(Relaxed);
                // Vyukov bounded MPMC dequeue (inlined `+0x4d9da60`).
                loop {
                    let slot_idx = (tail & MPMC_RING_MASK) as usize;
                    let seq_atomic = &*(ring.add(0x08 + slot_idx * 4) as *const AtomicU32);
                    let seq = seq_atomic.load(Acquire);
                    let diff = seq.wrapping_sub(tail.wrapping_add(1)) as i32;
                    if diff == 0 {
                        match tail_atomic.compare_exchange_weak(
                            tail,
                            tail.wrapping_add(1),
                            Relaxed,
                            Relaxed,
                        ) {
                            Ok(_) => {
                                let val = (ring.add(0x2008 + slot_idx * 8) as *const usize).read();
                                seq_atomic.store(tail.wrapping_add(MPMC_RING_CAP), Release);
                                if val != 0 {
                                    return val;
                                }
                                break;
                            }
                            Err(actual) => {
                                tail = actual;
                            }
                        }
                    } else if diff > 0 {
                        // Another consumer advanced `tail`; reload and retry.
                        tail = tail_atomic.load(Relaxed);
                    } else {
                        // Queue is empty (`diff < 0`); try next lower priority.
                        break;
                    }
                }
            }
            prio -= 1;
        }
        0
    }
}
// Preserve x86 StoreLoad ordering on a redundant mark. Confirm the
// observation after the fence in case a clear raced the first load.
#[inline]
fn mark(slot: &AtomicU32, mask: u32) {
    if slot.load(Acquire) & mask != 0 {
        std::sync::atomic::fence(SeqCst);
        if slot.load(Acquire) & mask != 0 {
            return;
        }
    }
    slot.fetch_or(mask, SeqCst);
}

fn unpack(base: u32, packed: u32) -> u32 {
    let low = packed & 0x003f_ffff;
    base.wrapping_add(if low == 0x003f_ffff { u32::MAX } else { low }) & 0x0fff_ffff
}

/// # Safety
/// After bind_streaming, manager and its 503 bitsets are live and cover
/// this packed resource ID. Only the title's residency bit is modified.
pub unsafe extern "win64" fn mark_streaming_bit(base: u32, packed: u32) {
    unsafe {
        let mgr = (&*(MANAGER.load(Relaxed) as *const AtomicPtr<u8>)).load(Acquire);
        mark_streaming_bit_raw_inner(mgr, unpack(base, packed));
    }
}
#[inline(always)]
unsafe fn mark_streaming_bit_raw_inner(mgr: *const u8, id: u32) {
    let idx = id & 0x0fff_ffff;
    // SAFETY: `mgr` points to the title's initialized streaming residency table.
    unsafe {
        if idx == 0x0fff_ffff {
            let base = (mgr.add(0x7678) as *const *const u8).read();
            let slot = &*(base.add(0x10_4948) as *const AtomicU32);
            mark(slot, 0x4000);
            return;
        }

        // Exact magic-multiply division by 503 (`0x1f7`): `ceil(2^37 / 503) = 0x104949cd`.
        let prod = (idx as u64).wrapping_mul(0x1049_49cd);
        let q = (prod >> 37) as u32;
        let word_idx = (prod >> 42) as usize;
        let rem = idx.wrapping_sub(q.wrapping_mul(503)) as usize;
        let bit_mask = 1u32 << (q & 31);

        let table_ptr = (mgr.add(rem * 160 + 0x58) as *const *const AtomicU32).read();
        let slot = &*table_ptr.add(word_idx);
        // Test-before-LOCK OR: avoids exclusive cache-line RFOs when already marked.
        mark(slot, bit_mask);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_id_wrap_and_sentinel() {
        assert_eq!(unpack(0, 0xffff_ffff), 0xfff_ffff);
        assert_eq!(unpack(123, 0x003f_ffff), 122);
        assert_eq!(unpack(u32::MAX, 0x8000_0002), 1);
    }

    #[test]
    fn six_consumers_pop_every_payload_once_across_wrap() {
        let mut ring = vec![0u64; MPMC_RING_STRIDE / 8];
        let r = ring.as_mut_ptr().cast::<u8>();
        let start = u32::MAX - 1000;
        // SAFETY: word-aligned, full ring. No producer mutates this fixture.
        unsafe {
            r.cast::<u32>().write(start.wrapping_add(MPMC_RING_CAP));
            r.add(4).cast::<u32>().write(start);
            for i in 0..MPMC_RING_CAP {
                let seq = start.wrapping_add(i);
                let idx = (seq & MPMC_RING_MASK) as usize;
                r.add(8 + idx * 4).cast::<u32>().write(seq.wrapping_add(1));
                r.add(0x2008 + idx * 8)
                    .cast::<usize>()
                    .write(i as usize + 1);
            }
        }
        let pool = [0usize, r as usize, 0, 0];
        let counts = Vec::from_iter((0..MPMC_RING_CAP).map(|_| AtomicU32::new(0)));
        crate::six(|_| {
            loop {
                let item = unsafe { mpmc_priority_pop(pool.as_ptr().cast()) };
                if item == 0 {
                    break;
                }
                assert_eq!(counts[item - 1].fetch_add(1, Relaxed), 0);
            }
        });
        assert!(counts.iter().all(|c| c.load(Relaxed) == 1));
    }

    unsafe extern "win64" fn retry(_: *mut u8, _: u32, _: u64) -> u8 {
        std::hint::spin_loop();
        0
    }

    #[inline(never)]
    fn empty(ring: *const u8) -> bool {
        unsafe {
            (&*ring.cast::<AtomicU32>()).load(Relaxed)
                == (&*ring.add(4).cast::<AtomicU32>()).load(Relaxed)
        }
    }

    #[test]
    fn six_thread_empty_priority_scan() {
        let storage = vec![0u64; MPMC_RING_STRIDE]; // eight rings
        let pool = [0usize, storage.as_ptr() as usize, 0, 7];
        crate::measure("mpmc_empty", |on| {
            crate::six(|_| {
                for _ in 0..if cfg!(debug_assertions) { 1000 } else { 200000 } {
                    let pool = std::hint::black_box(&pool);
                    if on {
                        assert_eq!(unsafe { mpmc_priority_pop(pool.as_ptr().cast()) }, 0);
                    } else {
                        for i in (0..=pool[3]).rev() {
                            assert!(empty((pool[1] + i * MPMC_RING_STRIDE) as *const u8));
                        }
                    }
                }
            })
        });
    }

    #[test]
    fn six_thread_contention() {
        let mut storage = [0u64; 5];
        storage[0] = UNLOCKED_STATE;
        storage[3] = 64 << 32;
        let addr = storage.as_mut_ptr() as usize;
        let sum = AtomicU32::new(0);
        let bits = AtomicU32::new(0);
        let n = if cfg!(debug_assertions) { 2000 } else { 30000 };
        for id in 0..4 {
            crate::measure(
                ["critical", "streaming", "cas_add", "critical_work"][id],
                |on| {
                    sum.store(0, Relaxed);
                    bits.store(0, Relaxed);
                    crate::six(|thread| {
                        let mut tid = thread as u32 + 1;
                        let lock = addr as *mut u8;
                        for _ in 0..n {
                            match id {
                                0 | 3 => {
                                    // The control issues LOCK CMPXCHG on every spin.
                                    let state = unsafe { &*lock.cast::<AtomicU64>() };
                                    if on {
                                        unsafe {
                                            critical_section_lock_inner(
                                                lock,
                                                &mut tid,
                                                fake_init_tid,
                                                retry,
                                            )
                                        }
                                    } else {
                                        while state
                                            .compare_exchange(
                                                UNLOCKED_STATE,
                                                (u64::from(tid) << 32) | 1,
                                                Acquire,
                                                Relaxed,
                                            )
                                            .is_err()
                                        {
                                            std::hint::spin_loop();
                                        }
                                        unsafe { lock.add(16).cast::<u32>().write(1) };
                                    }
                                    if id == 3 {
                                        // Hold for dependent integer work to model a busier owner.
                                        let mut x = tid;
                                        for _ in 0..96 {
                                            x = std::hint::black_box(
                                                x.wrapping_mul(31).wrapping_add(17),
                                            );
                                        }
                                    }
                                    sum.store(sum.load(Relaxed) + 1, Relaxed);
                                    unsafe { lock.add(16).cast::<u32>().write(0) };
                                    state.store(UNLOCKED_STATE, Release);
                                }
                                1 => {
                                    if on {
                                        mark(&bits, 1 << thread)
                                    } else {
                                        bits.fetch_or(1 << thread, SeqCst);
                                    }
                                }
                                _ => {
                                    if on {
                                        sum.fetch_add(1 << 26, SeqCst);
                                    } else {
                                        let mut v = sum.load(Relaxed);
                                        while let Err(actual) = sum.compare_exchange(
                                            v,
                                            v.wrapping_add(1 << 26),
                                            SeqCst,
                                            Relaxed,
                                        ) {
                                            v = actual
                                        }
                                    }
                                }
                            }
                        }
                    });
                    match id {
                        0 | 3 => assert_eq!(sum.load(Relaxed), 6 * n),
                        1 => assert_eq!(bits.load(Relaxed), 63),
                        _ => assert_eq!(sum.load(Relaxed), (6 * n) << 26),
                    }
                },
            );
        }
    }

    static INIT_CALLS: AtomicU32 = AtomicU32::new(0);
    static WAIT_CALLS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "win64" fn fake_init_tid() -> u32 {
        INIT_CALLS.fetch_add(1, Relaxed);
        0x42
    }

    unsafe extern "win64" fn fake_slow_wait(lock: *mut u8, tid: u32, _state: u64) -> u8 {
        WAIT_CALLS.fetch_add(1, Relaxed);
        // Simulate acquiring the lock inside the OS wait helper.
        unsafe {
            (&*(lock as *const AtomicU64)).store(((tid as u64) << 32) | 1, Release);
            (lock.add(0x10) as *mut u32).write(1);
        }
        1
    }

    #[test]
    fn critical_section_lock_covers_lazy_tid_reentrant_ttas_and_slow_wait() {
        INIT_CALLS.store(0, Relaxed);
        WAIT_CALLS.store(0, Relaxed);

        let mut lock_words = [0u64; 5];
        let lock = lock_words.as_mut_ptr() as *mut u8;
        let mut tid_slot: u32 = u32::MAX;
        unsafe {
            (lock as *mut u64).write(UNLOCKED_STATE);
            (lock.add(0x1c) as *mut u32).write(4);

            // First acquire: initializes lazy TID and acquires via TTAS CAS.
            critical_section_lock_inner(lock, &mut tid_slot, fake_init_tid, fake_slow_wait);
            assert_eq!(tid_slot, 0x42);
            assert_eq!(INIT_CALLS.load(Relaxed), 1);
            assert_eq!(WAIT_CALLS.load(Relaxed), 0);
            assert_eq!((lock as *const u64).read(), (0x42u64 << 32) | 1);
            assert_eq!((lock.add(0x10) as *const u32).read(), 1);

            // Reentrant acquire: increments recursion depth without CAS or wait.
            critical_section_lock_inner(lock, &mut tid_slot, fake_init_tid, fake_slow_wait);
            assert_eq!((lock.add(0x10) as *const u32).read(), 2);
            assert_eq!(WAIT_CALLS.load(Relaxed), 0);

            // Held by another thread (TID 0x99): exhausts spin budget and calls slow_wait.
            (lock as *mut u64).write((0x99u64 << 32) | 1);
            (lock.add(0x10) as *mut u32).write(1);
            critical_section_lock_inner(lock, &mut tid_slot, fake_init_tid, fake_slow_wait);
            assert_eq!(WAIT_CALLS.load(Relaxed), 1);
            assert_eq!((lock as *const u64).read(), (0x42u64 << 32) | 1);
            assert_eq!((lock.add(0x10) as *const u32).read(), 1);
        }
    }

    #[test]
    fn mpmc_priority_pop_pops_highest_nonempty_priority_and_updates_seq() {
        let mut storage = vec![0u64; 2 * MPMC_RING_STRIDE / 8];
        let rings = storage.as_mut_ptr().cast::<u8>();
        // Ring 0 has one ready item at slot 0: head=1, tail=0, seq[0]=1, val[0]=0x1234_5678.
        // Ring 1 is empty: head=5, tail=5.
        unsafe {
            let r0 = rings;
            (r0 as *mut u32).write(1); // head
            (r0.add(0x04) as *mut u32).write(0); // tail
            (r0.add(0x08) as *mut u32).write(1); // seq[0] = tail + 1
            (r0.add(0x2008) as *mut usize).write(0x1234_5678);

            let r1 = rings.add(MPMC_RING_STRIDE);
            (r1 as *mut u32).write(5);
            (r1.add(0x04) as *mut u32).write(5);

            let mut pool_words = [0u64; 4];
            let pool = pool_words.as_mut_ptr() as *mut u8;
            (pool.add(0x08) as *mut *mut u8).write(rings);
            (pool.add(0x18) as *mut i32).write(1);

            let got = mpmc_priority_pop(pool);
            assert_eq!(got, 0x1234_5678);
            assert_eq!((r0.add(0x04) as *const u32).read(), 1);
            assert_eq!((r0.add(0x08) as *const u32).read(), MPMC_RING_CAP);

            // Second pop finds both rings empty.
            assert_eq!(mpmc_priority_pop(pool), 0);
        }
    }

    #[test]
    fn mark_streaming_bit_matches_magic_mod_503_and_sentinel() {
        let mut manager = vec![0u64; 0x10000 / 8];
        let mgr = manager.as_mut_ptr().cast::<u8>();
        let mut bitset = vec![0u32; 4096];
        let mut sentinel = vec![0u64; 0x10_5000 / 8];
        let sentinel_buf = sentinel.as_mut_ptr().cast::<u8>();

        // Pick idx = 503 * 37 + 19 = 18630 -> q = 37, rem = 19, word = 1, bit = 5.
        let idx: u32 = 503 * 37 + 19;
        unsafe {
            (mgr.add(19 * 160 + 0x58) as *mut *mut u32).write(bitset.as_mut_ptr());
            (mgr.add(0x7678) as *mut *mut u8).write(sentinel_buf);

            mark_streaming_bit_raw_inner(mgr, idx);
            assert_eq!(bitset[1], 1u32 << 5);

            // Calling again hits the read-only fast path and keeps bit set.
            mark_streaming_bit_raw_inner(mgr, idx);
            assert_eq!(bitset[1], 1u32 << 5);

            // Sentinel id 0x0fff_ffff sets bit 0x4000 at [base + 0x104948].
            mark_streaming_bit_raw_inner(mgr, 0xffff_ffff);
            assert_eq!((sentinel_buf.add(0x10_4948) as *const u32).read(), 0x4000);
        }
    }
}
