//! SysDependency job-system policy adapted from recompdev/tequila Classic
//! (4d901129, original port 69951860) and larp-more-better v0.6.3,
//! GPL-3.0-or-later, for the user-space futex that replaces the title's
//! worker events (`crate::hooks` `sysdep_futex`, `LARP_JOB_FUTEX`):
//!
//! - `LARP_PHASE_AWARE_SPIN` (default on): a sleeping worker spins 128
//!   iterations before `WaitOnAddress` in the update half and none while the
//!   render half runs (`larp_core::phase::in_run_phases`), where its core is
//!   wanted by the recording threads.
//! - `LARP_SYSDEP_EXACT_WAKE` (default on): a wake claims exactly the
//!   sleepers it needs (`ask` minus those awake), behind a Dekker fence
//!   that pairs with the sleeper's own store, so no queued job is left with
//!   every worker asleep.
//! - `LARP_SYSDEP_LINKED_RECHECK` (default on): before it sleeps, a worker
//!   looks once more at the pool its pool is linked to, so a job pushed
//!   there is not stranded until the next wake.
//! - `LARP_SYSDEP_RENDER_PARK` (opt-in): no spin in the render half even
//!   with the phase-aware spin off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering, fence};

const SYSDEP_SPIN_ITERS: u32 = 16;
const UPDATE_SPIN_ITERS: u32 = 128;
const MAX_EXACT_SLOTS: usize = 64;
const SLOT_POOL: usize = 0x08;
const POOL_QUEUES: usize = 0x08;
const POOL_TOP_PRIORITY: usize = 0x18;
const POOL_LINKED: usize = 0x30;
const QUEUE_STRIDE: usize = 0x6008;
const QUEUE_DEQUEUE: usize = 0x04;
const QUEUE_SEQS: usize = 0x08;
const QUEUE_MASK: u32 = 0x7FF;

fn parse_render_park(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        let value = value.trim();
        value == "1" || value.eq_ignore_ascii_case("on")
    })
}

pub(crate) fn parse_default_on(raw: Option<&str>) -> bool {
    !raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn render_park_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| parse_render_park(std::env::var("LARP_SYSDEP_RENDER_PARK").ok().as_deref()))
}

fn phase_aware_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| parse_default_on(std::env::var("LARP_PHASE_AWARE_SPIN").ok().as_deref()))
}

pub(crate) fn exact_wake_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| parse_default_on(std::env::var("LARP_SYSDEP_EXACT_WAKE").ok().as_deref()))
}

pub(crate) fn linked_recheck_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        parse_default_on(std::env::var("LARP_SYSDEP_LINKED_RECHECK").ok().as_deref())
    })
}

unsafe fn queue_head_published(queue: usize) -> bool {
    let dequeue =
        unsafe { &*((queue + QUEUE_DEQUEUE) as *const AtomicU32) }.load(Ordering::Acquire);
    let seq = unsafe {
        &*((queue + QUEUE_SEQS + 4 * (dequeue & QUEUE_MASK) as usize) as *const AtomicU32)
    };
    seq.load(Ordering::Acquire) == dequeue.wrapping_add(1)
}

pub(crate) unsafe fn pool_has_published_job(pool: usize) -> bool {
    if pool == 0 {
        return false;
    }
    let top = unsafe { ((pool + POOL_TOP_PRIORITY) as *const i32).read_volatile() };
    let queues = unsafe { ((pool + POOL_QUEUES) as *const usize).read_volatile() };
    if top < 0 || queues == 0 {
        return false;
    }
    (0..=top as usize)
        .rev()
        .any(|priority| unsafe { queue_head_published(queues + priority * QUEUE_STRIDE) })
}

pub(crate) unsafe fn linked_job_waiting(slot: usize) -> bool {
    fence(Ordering::SeqCst);
    let pool = unsafe { ((slot + SLOT_POOL) as *const usize).read_volatile() };
    if pool == 0 {
        return false;
    }
    let linked = unsafe { &*((pool + POOL_LINKED) as *const AtomicUsize) }.load(Ordering::Acquire);
    unsafe { pool_has_published_job(linked) }
}

fn spin_iters(phase_aware: bool, render_park: bool, in_run_phases: bool) -> u32 {
    match (phase_aware, in_run_phases) {
        (true, true) => 0,
        (true, false) => UPDATE_SPIN_ITERS,
        (false, true) if render_park => 0,
        _ => SYSDEP_SPIN_ITERS,
    }
}

#[inline]
pub(crate) fn sysdep_spin_iters() -> u32 {
    let phase_aware = phase_aware_enabled();
    let render_park = render_park_enabled();
    spin_iters(
        phase_aware,
        render_park,
        (phase_aware || render_park) && larp_core::phase::in_run_phases(),
    )
}

/// Pairs queue publication with the worker's locked XCHG at +0x221C39A,
/// followed by its final local queue check. A concurrent claim also covers
/// one unit of demand, even when another producer wins our CAS.
pub(crate) fn wake_exact<'a>(
    n: usize,
    ask: i32,
    slot: impl Fn(usize) -> &'a AtomicU32,
    mut wake: impl FnMut(usize),
) -> Option<u32> {
    if n > MAX_EXACT_SLOTS {
        return None;
    }
    fence(Ordering::SeqCst);
    let mut need = i64::from(ask).min(n as i64);
    if need <= 0 {
        return Some(0);
    }
    let mut asleep = [0u8; MAX_EXACT_SLOTS];
    let mut sleepers = 0;
    for i in 0..n {
        if slot(i).load(Ordering::SeqCst) != 0 {
            need -= 1;
            if need == 0 {
                return Some(0);
            }
        } else {
            asleep[sleepers] = i as u8;
            sleepers += 1;
        }
    }
    let mut woken = 0;
    for &i in &asleep[..sleepers] {
        if need <= 0 {
            break;
        }
        let i = usize::from(i);
        if slot(i)
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            wake(i);
            woken += 1;
        }
        need -= 1;
    }
    Some(woken)
}

/// Cache environment reads at install time, before the first wake or wait.
pub(crate) fn configured_spins() -> (u32, u32) {
    let phase_aware = phase_aware_enabled();
    let render_park = render_park_enabled();
    (
        spin_iters(phase_aware, render_park, false),
        spin_iters(phase_aware, render_park, true),
    )
}

#[cfg(test)]
pub(crate) mod sysdep_fake {
    use std::cell::UnsafeCell;

    const SLOT_POOL: usize = 0x08;
    const SLOT_AWAKE: usize = 0x10;
    const POOL_QUEUES: usize = 0x08;
    const POOL_TOP_PRIORITY: usize = 0x18;
    const POOL_LINKED: usize = 0x30;
    const QUEUE_STRIDE: usize = 0x6008;
    const QUEUE_DEQUEUE: usize = 0x04;
    const QUEUE_SEQS: usize = 0x08;
    const QUEUE_ITEMS: usize = 0x2008;
    pub(crate) const QUEUE_SLOTS: u32 = 2048;

    struct Words(Box<[UnsafeCell<u64>]>);

    impl Words {
        fn new(count: usize) -> Self {
            Self((0..count).map(|_| UnsafeCell::new(0)).collect())
        }

        fn at(&self) -> usize {
            UnsafeCell::raw_get(self.0.as_ptr()) as usize
        }
    }

    fn read_u32(at: usize) -> u32 {
        unsafe { (at as *const u32).read_volatile() }
    }

    fn write_u32(at: usize, value: u32) {
        unsafe { (at as *mut u32).write_volatile(value) }
    }

    fn write_u64(at: usize, value: u64) {
        unsafe { (at as *mut u64).write_volatile(value) }
    }

    fn seq_at(queue: usize, pos: u32) -> usize {
        queue + QUEUE_SEQS + 4 * (pos % QUEUE_SLOTS) as usize
    }

    fn item_at(queue: usize, pos: u32) -> usize {
        queue + QUEUE_ITEMS + 8 * (pos % QUEUE_SLOTS) as usize
    }

    pub(crate) struct Pool {
        words: Words,
        queues: Words,
    }

    impl Pool {
        pub(crate) fn new(top: i32) -> Self {
            let count = usize::try_from(top + 1).unwrap_or(0).max(1);
            let pool = Self {
                words: Words::new(8),
                queues: Words::new(count * QUEUE_STRIDE / 8),
            };
            for queue in 0..count {
                for i in 0..QUEUE_SLOTS {
                    write_u32(seq_at(pool.queue(queue), i), i);
                }
            }
            write_u64(pool.at() + POOL_QUEUES, pool.queues.at() as u64);
            pool.set_top(top);
            pool
        }

        pub(crate) fn at(&self) -> usize {
            self.words.at()
        }

        fn queue(&self, priority: usize) -> usize {
            self.queues.at() + priority * QUEUE_STRIDE
        }

        pub(crate) fn set_top(&self, top: i32) {
            write_u32(self.at() + POOL_TOP_PRIORITY, top as u32);
        }

        pub(crate) fn clear_queues(&self) {
            write_u64(self.at() + POOL_QUEUES, 0);
        }

        pub(crate) fn link_to(&self, other: Option<&Pool>) {
            write_u64(self.at() + POOL_LINKED, other.map_or(0, |p| p.at() as u64));
        }

        pub(crate) fn reserve(&self, priority: usize) -> u32 {
            let queue = self.queue(priority);
            let pos = read_u32(queue);
            assert_eq!(read_u32(seq_at(queue, pos)), pos);
            write_u32(queue, pos.wrapping_add(1));
            pos
        }

        pub(crate) fn publish(&self, priority: usize, pos: u32, job: u64) {
            let queue = self.queue(priority);
            write_u64(item_at(queue, pos), job);
            write_u32(seq_at(queue, pos), pos.wrapping_add(1));
        }

        pub(crate) fn push(&self, priority: usize, job: u64) {
            let pos = self.reserve(priority);
            self.publish(priority, pos, job);
        }

        pub(crate) fn pop(&self, priority: usize) -> Option<u64> {
            let queue = self.queue(priority);
            let pos = read_u32(queue + QUEUE_DEQUEUE);
            if read_u32(seq_at(queue, pos)) != pos.wrapping_add(1) {
                return None;
            }
            write_u32(queue + QUEUE_DEQUEUE, pos.wrapping_add(1));
            let job = unsafe { (item_at(queue, pos) as *const u64).read_volatile() };
            write_u32(seq_at(queue, pos), pos.wrapping_add(QUEUE_SLOTS));
            Some(job)
        }
    }

    pub(crate) struct Worker {
        words: Words,
    }

    impl Worker {
        pub(crate) fn of(pool: Option<&Pool>) -> Self {
            let worker = Self {
                words: Words::new(8),
            };
            write_u64(worker.at() + SLOT_POOL, pool.map_or(0, |p| p.at() as u64));
            worker
        }

        pub(crate) fn at(&self) -> usize {
            self.words.at()
        }

        pub(crate) fn awake(&self) -> u32 {
            read_u32(self.at() + SLOT_AWAKE)
        }

        pub(crate) fn set_awake(&self, value: u32) {
            write_u32(self.at() + SLOT_AWAKE, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    fn linked_pair(top: i32) -> (sysdep_fake::Pool, sysdep_fake::Pool, sysdep_fake::Worker) {
        let local = sysdep_fake::Pool::new(top);
        let linked = sysdep_fake::Pool::new(top);
        local.link_to(Some(&linked));
        let worker = sysdep_fake::Worker::of(Some(&local));
        (local, linked, worker)
    }

    #[test]
    fn linked_recheck_sees_a_published_linked_job_at_every_priority() {
        for priority in 0..=3usize {
            let (_local, linked, worker) = linked_pair(3);
            assert!(!unsafe { linked_job_waiting(worker.at()) });
            linked.push(priority, 0x1000 + priority as u64);
            assert!(
                unsafe { linked_job_waiting(worker.at()) },
                "priority {priority}"
            );
            assert_eq!(linked.pop(priority), Some(0x1000 + priority as u64));
            assert!(
                !unsafe { linked_job_waiting(worker.at()) },
                "priority {priority} after pop"
            );
        }
    }

    #[test]
    fn linked_recheck_ignores_a_reserved_slot_the_guest_pop_cannot_take_yet() {
        let (_local, linked, worker) = linked_pair(2);
        let pos = linked.reserve(1);
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        assert_eq!(linked.pop(1), None);
        linked.publish(1, pos, 7);
        assert!(unsafe { linked_job_waiting(worker.at()) });
        assert_eq!(linked.pop(1), Some(7));
    }

    #[test]
    fn linked_recheck_looks_only_at_the_linked_pool_while_linked() {
        let (local, linked, worker) = linked_pair(1);
        local.push(0, 1);
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        linked.push(0, 2);
        local.link_to(None);
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        local.link_to(Some(&linked));
        assert!(unsafe { linked_job_waiting(worker.at()) });
        let orphan = sysdep_fake::Worker::of(None);
        assert!(!unsafe { linked_job_waiting(orphan.at()) });
    }

    #[test]
    fn linked_recheck_follows_the_queue_across_its_ring_wrap() {
        let (_local, linked, worker) = linked_pair(0);
        for job in 0..(3 * u64::from(sysdep_fake::QUEUE_SLOTS) + 5) {
            linked.push(0, job);
            assert!(unsafe { linked_job_waiting(worker.at()) }, "job {job}");
            assert_eq!(linked.pop(0), Some(job));
            assert!(
                !unsafe { linked_job_waiting(worker.at()) },
                "job {job} after pop"
            );
        }
    }

    #[test]
    fn linked_recheck_scans_every_queue_up_to_the_pool_top_priority() {
        let (_local, linked, worker) = linked_pair(19);
        linked.push(19, 5);
        assert!(unsafe { linked_job_waiting(worker.at()) });
        assert_eq!(linked.pop(19), Some(5));
        assert!(!unsafe { linked_job_waiting(worker.at()) });
    }

    #[test]
    fn linked_recheck_declines_a_pool_without_queues() {
        let (_local, linked, worker) = linked_pair(1);
        linked.push(1, 9);
        linked.set_top(0);
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        linked.set_top(-1);
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        linked.set_top(1);
        assert!(unsafe { linked_job_waiting(worker.at()) });
        linked.clear_queues();
        assert!(!unsafe { linked_job_waiting(worker.at()) });
        assert!(!unsafe { pool_has_published_job(0) });
    }

    #[test]
    fn render_park_is_opt_in() {
        for value in [None, Some(""), Some("0"), Some("off"), Some("typo")] {
            assert!(!parse_render_park(value), "{value:?}");
        }
        for value in [Some("1"), Some("on"), Some(" ON ")] {
            assert!(parse_render_park(value), "{value:?}");
        }
    }

    #[test]
    fn phase_aware_and_exact_wake_default_on_with_zero_fallback() {
        for value in [None, Some(""), Some("1"), Some("on"), Some("typo")] {
            assert!(parse_default_on(value), "{value:?}");
        }
        for value in [Some("0"), Some(" OFF "), Some("false"), Some("no")] {
            assert!(!parse_default_on(value), "{value:?}");
        }
    }

    #[test]
    fn legacy_spin_budget_changes_only_during_render_with_render_park() {
        for active in [false, true, false] {
            assert_eq!(spin_iters(false, false, active), 16);
            assert_eq!(spin_iters(false, true, active), if active { 0 } else { 16 });
        }
    }

    #[test]
    fn phase_aware_spin_is_long_in_update_and_zero_in_render() {
        for render_park in [false, true] {
            assert_eq!(spin_iters(true, render_park, false), UPDATE_SPIN_ITERS);
            assert_eq!(spin_iters(true, render_park, true), 0);
        }
        assert!((64..=128).contains(&UPDATE_SPIN_ITERS));
    }

    fn slots(awake: &[u32]) -> Vec<AtomicU32> {
        awake.iter().map(|&a| AtomicU32::new(a)).collect()
    }

    fn woken_by(awake: &[u32], ask: i32) -> (Option<u32>, Vec<usize>, Vec<u32>) {
        let s = slots(awake);
        let mut hit = Vec::new();
        let r = wake_exact(s.len(), ask, |i| &s[i], |i| hit.push(i));
        (r, hit, s.iter().map(|a| a.load(Ordering::SeqCst)).collect())
    }

    #[test]
    fn exact_wake_claims_only_ask_minus_awake_sleepers() {
        assert_eq!(
            woken_by(&[1, 0, 0, 1, 0], 2),
            (Some(0), vec![], vec![1, 0, 0, 1, 0])
        );
        assert_eq!(
            woken_by(&[1, 0, 0, 1, 0], 4),
            (Some(2), vec![1, 2], vec![1, 1, 1, 1, 0])
        );
        assert_eq!(
            woken_by(&[1, 0, 0, 1, 0], 99),
            (Some(3), vec![1, 2, 4], vec![1; 5])
        );
        assert_eq!(woken_by(&[0, 0, 0], 0), (Some(0), vec![], vec![0, 0, 0]));
        assert_eq!(woken_by(&[0, 0, 0], -3), (Some(0), vec![], vec![0, 0, 0]));
        assert_eq!(woken_by(&[], 5), (Some(0), vec![], vec![]));
    }

    #[test]
    fn exact_wake_counts_a_slot_that_woke_after_the_scan_toward_the_ask() {
        let s = slots(&[0, 0, 0]);
        let calls = std::cell::Cell::new(0);
        let mut hit = Vec::new();
        let woken = wake_exact(
            s.len(),
            1,
            |i| {
                if calls.replace(calls.get() + 1) == s.len() {
                    s[i].store(1, Ordering::SeqCst);
                }
                &s[i]
            },
            |i| hit.push(i),
        );
        assert_eq!(woken, Some(0));
        assert!(hit.is_empty());
        assert_eq!([1u32, 0, 0], [0, 1, 2].map(|i| s[i].load(Ordering::SeqCst)));
    }

    #[test]
    fn exact_wake_declines_pools_larger_than_its_table() {
        let s = slots(&[0; MAX_EXACT_SLOTS + 1]);
        let mut calls = 0;
        assert_eq!(wake_exact(s.len(), 1, |i| &s[i], |_| calls += 1), None);
        assert_eq!(calls, 0);
        assert!(s.iter().all(|a| a.load(Ordering::SeqCst) == 0));
    }

    #[test]
    fn exact_wake_with_dekker_fence_never_loses_a_wake_under_contention() {
        const WORKERS: usize = 12;
        const BATCHES: usize = 4000;
        use std::sync::{Barrier, atomic::AtomicBool};
        let awake = [const { AtomicU32::new(1) }; WORKERS];
        let started = Barrier::new(WORKERS + 1);
        let pushed = AtomicUsize::new(0);
        let taken = AtomicUsize::new(0);
        let done = AtomicBool::new(false);
        let take = || loop {
            let t = taken.load(Ordering::Relaxed);
            if t >= pushed.load(Ordering::Acquire) {
                return false;
            }
            if taken
                .compare_exchange(t, t + 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return true;
            }
        };
        let mut overclaim = false;
        let mut woken_total = 0;
        let mut stalled = None;
        std::thread::scope(|scope| {
            let workers: Vec<_> = awake
                .iter()
                .map(|word| {
                    scope.spawn(|| {
                        // Force a cold start with every worker marked asleep.
                        word.swap(0, Ordering::SeqCst);
                        started.wait();
                        while word.load(Ordering::Acquire) == 0 && !done.load(Ordering::Acquire) {
                            std::thread::park();
                        }
                        while !done.load(Ordering::Acquire) {
                            if take() {
                                word.store(1, Ordering::SeqCst);
                                continue;
                            }
                            // Exactly the guest's XCHG then last dequeue attempt.
                            word.swap(0, Ordering::SeqCst);
                            if take() {
                                word.store(1, Ordering::SeqCst);
                                continue;
                            }
                            // A late or spurious park permit cannot take work by itself.
                            // No timeout may rescue a lost wake during a scored batch.
                            while word.load(Ordering::Acquire) == 0 && !done.load(Ordering::Acquire)
                            {
                                std::thread::park();
                            }
                        }
                    })
                })
                .collect();
            started.wait();
            for batch in 0..BATCHES {
                let k = 1 + batch % 5;
                let target = pushed.load(Ordering::Relaxed) + k;
                pushed.store(target, Ordering::Relaxed);
                let woken = wake_exact(
                    WORKERS,
                    k as i32,
                    |i| &awake[i],
                    |i| {
                        workers[i].thread().unpark();
                    },
                )
                .unwrap();
                overclaim |= woken as usize > k;
                woken_total += woken;
                // Stop publication periodically so a missed wake cannot be
                // hidden by the next batch. Only the producer owns the timeout.
                if batch % 64 == 0 || batch + 1 == BATCHES {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while taken.load(Ordering::Acquire) < target {
                        if std::time::Instant::now() >= deadline {
                            stalled = Some(batch);
                            break;
                        }
                        std::thread::yield_now();
                    }
                    if stalled.is_some() {
                        break;
                    }
                }
            }
            done.store(true, Ordering::SeqCst);
            for worker in &workers {
                worker.thread().unpark();
            }
        });
        assert_eq!(stalled, None, "work stranded with no further publication");
        assert!(!overclaim);
        assert!(woken_total > 0);
        assert_eq!(pushed.load(Ordering::Acquire), 12000);
        assert_eq!(taken.load(Ordering::Acquire), 12000);
    }
}
