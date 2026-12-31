//! Asynchronous paging for committed, read-only textures.
//! Adapted from iPixzl/larp, a0267cf.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

// Committed read-only textures can be created before paging completes.
// Submitted lists wait on the GPU. A descriptor rewritten in place may
// already be visible to an earlier list, so its writer waits on the CPU.
// Placed resources stay under their heap's existing residency policy.

struct PagingFence {
    fence: ID3D12Fence,
    value: u64,
}

// Keep the graphics, compute and copy queues inline, with room to spill
// if a caller introduces additional queues.
type Waited = smallvec::SmallVec<[usize; 3]>;
type Retired = smallvec::SmallVec<[ID3D12Resource; 4]>;

/// Keep the resource alive until its fence signals. Record a wait only
/// once per queue, even across concurrent command list submissions.
struct Pending {
    resource: ID3D12Resource,
    fence: ID3D12Fence,
    value: u64,
    waited: Waited,
    /// When it was enqueued.
    at: std::time::Instant,
}

struct Paging {
    /// Fences whose last signal came, for the next enqueue (one fence per
    /// enqueue in flight: the paging queue need not signal them in order).
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
    probe: usize,
}

// VODKA owns one device for the lifetime of the process.
static DEVICE: OnceLock<Option<ID3D12Device3>> = OnceLock::new();
static PRIORITY_DEVICE: OnceLock<Option<ID3D12Device1>> = OnceLock::new();
static PAGING: Mutex<Paging> = Mutex::new(Paging {
    free: Vec::new(),
    pending: Vec::new(),
    probe: 0,
});

/// Entries in [`Paging::pending`]: 0 lets [`gate`] and [`settle`] go by
/// without the lock.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Textures made resident asynchronously, enqueues refused, CPU waits in
/// [`settle`], queue waits put by [`gate`].
static ASYNC_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Run totals only. Gate time includes any CPU fallback. Never add it
/// to CPU fence waits, which also include waits outside gate in settle.
static TIMING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const T_CPU_WAIT_US: usize = 0;
const T_GATE_US: usize = 1;
const T_GATE_BUSY: usize = 2;
const T_PEAK_PENDING: usize = 3;

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A resource created with CREATE_NOT_RESIDENT must be enqueued before
/// publication. Older drivers keep the resident creation path.
pub(crate) fn texture_heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    let paging = DEVICE.get_or_init(|| {
        if !crate::perf_flags::async_resident() {
            return None;
        }
        device
            .cast::<ID3D12Device3>()
            .map_err(|err| {
                tracing::info!(%err, "ID3D12Device3 unavailable, using synchronous texture residency");
            })
            .ok()
    });
    if paging.is_some() {
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
    } else {
        D3D12_HEAP_FLAG_NONE
    }
}

// Between submissions a burst of textures can finish paging without a
// gate or descriptor write to prune the queue. On a free-list miss look
// for one reusable fence, without scanning a growing backlog each time.
fn take_fence() -> Option<PagingFence> {
    let mut p = paging();
    if let Some(free) = p.free.pop() {
        return Some(free);
    }
    let Paging { pending, probe, .. } = &mut *p;
    let done = take_completed(pending, probe, |e| {
        // SAFETY: the pending entry owns this fence through the query.
        (e.value, unsafe { e.fence.GetCompletedValue() })
    })?;
    PENDING.store(pending.len() as u64, Ordering::Release);
    drop(p);
    // Release the old resource outside PAGING. The next enqueue starts
    // with a fresh set of queue waits even when the fence is reused.
    Some(PagingFence { fence: done.fence, value: done.value })
}

fn take_completed<T>(pending: &mut Vec<T>, probe: &mut usize, values: impl Fn(&T) -> (u64, u64)) -> Option<T> {
    // Advance twice on misses so one new entry per enqueue cannot keep
    // the cursor following the newest, still unfinished operation.
    for _ in 0..pending.len().min(2) {
        if *probe >= pending.len() {
            *probe = 0;
        }
        let i = *probe;
        *probe += 1;
        let (requested, completed) = values(&pending[i]);
        if completed != u64::MAX && completed >= requested {
            return Some(pending.swap_remove(i));
        }
    }
    None
}

/// Hands `resource`, created not resident ([`texture_heap_flag`]), to the
/// paging queue. `false` where that was refused: the caller lets it go and
/// creates it resident, as before.
pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Some(Some(paging_device)) = DEVICE.get() else {
        return false;
    };
    // Creation and enqueue can enter the driver. Keep them out of the lock
    // used by queue submission. The caller has yet to publish the texture.
    let mut f = match take_fence() {
        Some(f) => f,
        // SAFETY: a plain creation.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { fence, value: 0 },
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    let value = f.value + 1;
    // SAFETY: a live pageable of the device and a fence of ours, used by
    // this enqueue alone; the paging queue signals `value` once it is resident.
    let asked = unsafe { paging_device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], &f.fence, value) };
    let mut p = paging();
    if let Err(e) = asked {
        p.free.push(f);
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(error = %e, "residency: EnqueueMakeResident refused; that texture made resident at its creation (said once)");
        }
        return false;
    }
    f.value = value;
    p.pending.push(Pending {
        resource: resource.clone(),
        fence: f.fence,
        value,
        waited: Waited::new(),
        at: std::time::Instant::now(),
    });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    TIMING[T_PEAK_PENDING].fetch_max(p.pending.len() as u64, Ordering::Relaxed);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// Logs the paging waits not yet done: how many, the oldest's age, and with
/// `each` every one (the fence's value against the one wanted, the queues
/// told to wait, the texture's size). Never waits for the lock: it is
/// called by a card wait that ran past its bound.
pub(crate) fn log_pending(why: &str, each: bool) {
    let Ok(p) = PAGING.try_lock() else {
        tracing::info!(why, "residency: paging waits not read (their lock is held)");
        return;
    };
    let oldest_ms = p.pending.iter().map(|e| e.at.elapsed().as_millis() as u64).max().unwrap_or(0);
    let c = async_counts();
    tracing::info!(
        why,
        pending = p.pending.len(),
        oldest_ms,
        enqueued = c[0],
        refused = c[1],
        cpu_waits = c[2],
        queue_waits = c[3],
        "residency: paging waits not yet done"
    );
    if each {
        for e in p.pending.iter().take(32) {
            // SAFETY: plain queries of live objects.
            let (done, desc) = unsafe { (e.fence.GetCompletedValue(), e.resource.GetDesc()) };
            tracing::info!(
                why,
                age_ms = e.at.elapsed().as_millis() as u64,
                completed = done,
                wanted = e.value,
                queues_waiting = e.waited.len(),
                width = desc.Width,
                height = desc.Height,
                format = desc.Format.0,
                "residency: a paging wait not yet done"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Probe {
    Gate,
    View(usize),
    OnlyView(usize),
}

// Each newly committed texture is enqueued once before publication. Its
// strong reference in Pending prevents address reuse until retirement.
#[inline]
fn collect_completed<T>(
    pending: &mut Vec<T>, probe: Probe, key: impl Fn(&T) -> usize, mut done: impl FnMut(&T) -> bool, mut retire: impl FnMut(T),
) -> Option<usize> {
    if let Probe::OnlyView(target) = probe {
        // Check the address first so unrelated slots make no driver calls.
        // gate() still prunes the entire queue before each batch and
        // take_fence() still reuses completions between submissions.
        let i = pending.iter().position(|e| key(e) == target)?;
        if !done(&pending[i]) {
            return Some(i);
        }
        retire(pending.swap_remove(i));
        return None;
    }

    // Keep the original poll and retirement order. A surviving match
    // stays in the visited prefix, outside all subsequent swap_removes.
    let mut waiting = None;
    let mut i = 0;
    while i < pending.len() {
        if done(&pending[i]) {
            retire(pending.swap_remove(i));
        } else {
            if let Probe::View(target) = probe && key(&pending[i]) == target {
                waiting = Some(i);
            }
            i += 1;
        }
    }
    waiting
}

/// Recycle completed fences and locate the view's wait in the same pass.
#[inline]
fn prune(p: &mut Paging, retired: &mut Retired, probe: Probe) -> Option<usize> {
    let Paging { pending, free, .. } = p;
    let before = pending.len();
    let waiting = collect_completed(
        pending, probe, |e| e.resource.as_raw() as usize,
        // SAFETY: a plain query (`u64::MAX` once the device is removed).
        |e| unsafe { e.fence.GetCompletedValue() >= e.value },
        |e| {
            retired.push(e.resource);
            free.push(PagingFence { fence: e.fence, value: e.value });
        },
    );
    if before != pending.len() {
        PENDING.store(pending.len() as u64, Ordering::Release);
    }
    waiting
}

/// Submit a host command list batch behind pending texture paging work.
///
/// # Safety
/// The lists must be closed, valid for this queue, and their resources
/// kept alive until the GPU completes the batch.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    gate(queue);
    // SAFETY: the caller meets ExecuteCommandLists' requirements.
    unsafe { queue.ExecuteCommandLists(lists) };
}

// A failed queue wait must remain retryable and keep the fence alive until
// the CPU fallback runs outside the paging lock.
fn wait_once<F: Clone, E>(
    waited: &mut Waited, key: usize, fence: &F, value: u64,
    fallback: &mut Vec<(F, u64)>, submit: impl FnOnce() -> Result<(), E>,
) -> Result<bool, E> {
    if waited.contains(&key) {
        return Ok(false);
    }
    if let Err(error) = submit() {
        fallback.push((fence.clone(), value));
        return Err(error);
    }
    waited.push(key);
    Ok(true)
}

fn gate(queue: &ID3D12CommandQueue) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let started = std::time::Instant::now();
    TIMING[T_GATE_BUSY].fetch_add(1, Ordering::Relaxed);
    let mut retired = Retired::new(); // Release COM references outside the paging lock.
    let key = queue.as_raw() as usize;
    let mut p = paging();
    let _ = prune(&mut p, &mut retired, Probe::Gate);
    let mut fallback = Vec::new();
    for e in &mut p.pending {
        let submit = || {
            // SAFETY: our queue and a fence of ours.
            unsafe { queue.Wait(&e.fence, e.value) }
        };
        match wait_once(&mut e.waited, key, &e.fence, e.value, &mut fallback, submit) {
            Ok(true) => {
                ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
            }
            Ok(false) => {}
            Err(err) => {
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %err, "residency: a queue could not be told to wait for a texture's residency (said once)");
                }
            }
        }
    }
    drop(p);
    for (fence, value) in fallback {
        wait_for(&fence, value);
    }
    record_elapsed(&TIMING, T_GATE_US, started.elapsed(), crate::host::note_hitch_us);
}

thread_local! {
    static IDLE_VIEWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn with_view_scope(behind: bool, (started, finished): (u64, u64), make: impl FnOnce()) {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IDLE_VIEWS.set(self.0);
        }
    }
    let _restore = Restore(IDLE_VIEWS.replace(!behind && started == finished));
    make();
}

/// Called only under the submission lock, before STARTED advances. If all
/// earlier title lists finished, no list can read these slots until the next
/// submit goes through gate(). Keep pending resources and GPU waits intact,
/// including the CPU fallback on a failed queue wait. Other writers can
/// still run concurrently and must make their own residency checks.
pub(crate) fn make_waiting(behind: bool) {
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| crate::draw::opt_flag("LARP_RESIDENCY_IDLE_GPU_WAIT")) {
        with_view_scope(behind, crate::host::submissions(), crate::descriptor::make_waiting);
    } else {
        crate::descriptor::make_waiting();
    }
}

/// Before a view of `resource` is written where a list already sent may
/// read it: waits (on this thread) until the resource is resident, if its
/// residency is still pending.
pub(crate) fn settle(resource: &ID3D12Resource) {
    if PENDING.load(Ordering::Acquire) == 0 || IDLE_VIEWS.get() {
        return;
    }
    static TARGETED: OnceLock<bool> = OnceLock::new();
    let targeted = *TARGETED.get_or_init(|| crate::draw::opt_flag("LARP_RESIDENCY_TARGETED_SETTLE"));
    let mut retired = Retired::new();
    let key = resource.as_raw() as usize;
    let probe = if targeted { Probe::OnlyView(key) } else { Probe::View(key) };
    let wait = {
        let mut p = paging();
        prune(&mut p, &mut retired, probe).map(|i| {
            let e = &p.pending[i];
            (e.fence.clone(), e.value)
        })
    };
    if let Some((fence, value)) = wait {
        ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        let _zone = larp_tracy::zone!("residency: a view waits for its texture");
        wait_for(&fence, value);
    }
}

fn wait_for(fence: &ID3D12Fence, value: u64) {
    let started = std::time::Instant::now();
    wait_for_untimed(fence, value);
    record_elapsed(&TIMING, T_CPU_WAIT_US, started.elapsed(), crate::host::note_hitch_us);
}

fn record_elapsed(timing: &[AtomicU64; 4], slot: usize, elapsed: std::time::Duration, note: impl FnOnce(usize, u64)) {
    let us = elapsed.as_micros() as u64;
    timing[slot].fetch_add(us, Ordering::Relaxed);
    if slot == T_CPU_WAIT_US {
        note(crate::host::HITCH_RESIDENCY, us);
    }
}

fn wait_for_untimed(fence: &ID3D12Fence, value: u64) {
    // SAFETY: a null event waits synchronously. On failure, poll until
    // completion or device removal (GetCompletedValue returns u64::MAX).
    unsafe {
        if fence
            .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
            .is_err()
        {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
}

/// For the line of `crate::made`: textures made resident asynchronously,
/// enqueues refused, views that waited, queue waits.
pub(crate) fn async_counts() -> [u64; 4] {
    ASYNC_COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

/// Instrumentation for the line of `crate::made`: microseconds the CPU
/// blocked on residency, microseconds inside [`gate`], [`gate`] calls that
/// found paging pending, and the most textures pending at once.
pub(crate) fn timing_counts() -> [u64; 4] {
    TIMING.each_ref().map(|c| c.load(Ordering::Relaxed))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    High,
    Normal,
    Low,
}

impl Priority {
    #[inline]
    fn to_d3d12(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Priority::High => D3D12_RESIDENCY_PRIORITY_HIGH,
            Priority::Normal => D3D12_RESIDENCY_PRIORITY_NORMAL,
            Priority::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }
}

#[inline]
pub(crate) fn can_apply_priority(enabled: bool) -> bool {
    enabled
}

/// Tag a pageable D3D12 object (resource or heap) with a WDDM residency
/// priority when `LARP_RESIDENCY_TIERS` is active. Best-effort: returns
/// `false` on unsupported adapters or driver refusal and never panics.
pub(crate) fn set_priority(device: &ID3D12Device, object: &impl Interface, priority: Priority) -> bool {
    if !can_apply_priority(crate::cardmem::residency_tiers_enabled()) {
        return false;
    }
    apply_priority(device, object, priority)
}

/// Common D3D12 call. The caller selects its policy (allocation tiers or
/// cold alias targets) and verifies that this object owns its allocation.
pub(crate) fn apply_priority(device: &ID3D12Device, object: &impl Interface, priority: Priority) -> bool {
    let Some(dev1) = PRIORITY_DEVICE
        .get_or_init(|| device.cast::<ID3D12Device1>().ok())
        .as_ref()
    else {
        return false;
    };
    let Ok(pageable) = object.cast::<ID3D12Pageable>() else {
        return false;
    };
    let objects = [Some(pageable)];
    let priorities = [priority.to_d3d12()];
    // SAFETY: `dev1` is a live ID3D12Device1 and `objects`/`priorities` both
    // have length 1, with `pageable` cast from a live D3D12 object on this device.
    match unsafe { dev1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) } {
        Ok(()) => {
            crate::cardmem::note_residency_tagged(1);
            true
        }
        Err(err) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(%err, "failed to set WDDM residency priority");
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_idle_submission_views_can_use_the_gpu_wait() {
        assert!(!IDLE_VIEWS.get());
        with_view_scope(false, (5, 5), || {
            assert!(IDLE_VIEWS.get());
            with_view_scope(true, (5, 5), || assert!(!IDLE_VIEWS.get()));
            with_view_scope(false, (6, 5), || assert!(!IDLE_VIEWS.get()));
            assert!(IDLE_VIEWS.get());
            assert!(!std::thread::spawn(|| IDLE_VIEWS.get()).join().unwrap());
        });
        assert!(!IDLE_VIEWS.get());
        let result = std::panic::catch_unwind(|| with_view_scope(false, (0, 0), || {
            assert!(IDLE_VIEWS.get());
            panic!("aborted view creation");
        }));
        assert!(result.is_err());
        assert!(!IDLE_VIEWS.get());
    }

    #[test]
    fn targeted_settle_queries_only_the_requested_texture() {
        let mut pending: Vec<_> = (0..256).collect();
        let mut queries = Vec::new();
        let mut retired = Vec::new();
        let mut probe = |key| collect_completed(
            &mut pending, Probe::OnlyView(key), |&k| k,
            |&k| { queries.push(k); k % 2 == 0 },
            |k| retired.push(k),
        );
        assert_eq!(probe(256), None);
        assert_eq!(probe(255), Some(255));
        assert_eq!(probe(22), None);
        assert_eq!(probe(255), Some(22));
        assert_eq!(queries, [255, 22, 255]);
        assert_eq!(retired, [22]);
        let wait = collect_completed(&mut pending, Probe::Gate, |_| unreachable!(), |&k| k % 2 == 0, |k| retired.push(k));
        assert_eq!(wait, None);
        assert_eq!(retired.len(), 128);
        assert!(pending.iter().all(|k| k % 2 != 0));
    }

    #[test]
    fn full_probe_matches_prune_then_find_for_every_completion_order() {
        for mask in 0u32..256 {
            let done = |&key: &usize| mask & (1u32 << key) != 0;
            let mut reference: Vec<_> = (0..8).collect();
            let mut removed = Vec::new();
            let mut i = 0;
            while i < reference.len() {
                if done(&reference[i]) {
                    removed.push(reference.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            for key in 0..=8 {
                let mut pending: Vec<_> = (0..8).collect();
                let mut retired = Vec::new();
                let wait = collect_completed(&mut pending, Probe::View(key), |&k| k, done, |k| retired.push(k));
                assert_eq!(wait, reference.iter().position(|&k| k == key));
                assert_eq!(pending, reference);
                assert_eq!(retired, removed);
            }
        }
    }

    #[test]
    fn paging_burst_reuses_only_completed_fences_between_prunes() {
        let mut probe = 0;
        let mut pending = vec![(4, 3), (5, u64::MAX), (9, 9)];
        assert_eq!(take_completed(&mut pending, &mut probe, |e| *e), None);
        pending.push((7, 6));
        assert_eq!(take_completed(&mut pending, &mut probe, |e| *e), Some((9, 9)));
        assert_eq!(pending, [(4, 3), (5, u64::MAX), (7, 6)]);

        // A regular gate can shrink the queue between allocations.
        pending.clear();
        assert_eq!(take_completed(&mut pending, &mut probe, |e| *e), None);
        for value in 1..=64 {
            pending.push((value, value));
            assert_eq!(take_completed(&mut pending, &mut probe, |e| *e), Some((value, value)));
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn failed_queue_wait_keeps_fallback_and_only_deduplicates_success() {
        let mut waited = Waited::new();
        let mut fallback = Vec::new();
        let mut submit = |key, result| wait_once(&mut waited, key, &42, 7, &mut fallback, || result);
        assert_eq!(submit(1, Err(-1)), Err(-1));
        assert_eq!(submit(1, Ok(())), Ok(true));
        assert_eq!(submit(1, Err(-2)), Ok(false));
        assert_eq!(submit(2, Ok(())), Ok(true));
        assert_eq!(waited.as_slice(), [1, 2]);
        assert_eq!(fallback, [(42, 7)]);
    }

    #[test]
    fn normal_queues_fit_inline_and_extra_queues_are_still_waited() {
        let mut waited = Waited::new();
        let mut fallback = Vec::new();
        for key in 0..4 {
            assert_eq!(wait_once(&mut waited, key, &42, 7, &mut fallback, || Ok::<_, ()>(())), Ok(true));
            assert_eq!(waited.spilled(), key >= 3);
            assert_eq!(wait_once(&mut waited, key, &42, 7, &mut fallback, || Err(())), Ok(false));
        }
        assert!(fallback.is_empty());
    }

    #[test]
    fn inclusive_gate_never_double_charges_the_fallback_to_a_hitch() {
        use std::time::Duration;
        let timing = [const { AtomicU64::new(0) }; 4];
        let mut charges = Vec::new();
        let mut note = |slot, us| charges.push((slot, us));
        record_elapsed(&timing, T_CPU_WAIT_US, Duration::from_micros(5000), &mut note);
        record_elapsed(&timing, T_GATE_US, Duration::from_micros(5200), &mut note);
        record_elapsed(&timing, T_CPU_WAIT_US, Duration::from_micros(300), &mut note);
        assert_eq!(timing[T_GATE_US].load(Ordering::Relaxed), 5200);
        assert_eq!(timing[T_CPU_WAIT_US].load(Ordering::Relaxed), 5300);
        assert_eq!(charges, [(crate::host::HITCH_RESIDENCY, 5000), (crate::host::HITCH_RESIDENCY, 300)]);
    }

    #[test]
    fn priority_maps_to_d3d12_constants() {
        let high = Priority::High.to_d3d12();
        let normal = Priority::Normal.to_d3d12();
        let low = Priority::Low.to_d3d12();

        assert_eq!(high, D3D12_RESIDENCY_PRIORITY_HIGH);
        assert_eq!(normal, D3D12_RESIDENCY_PRIORITY_NORMAL);
        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW);
        assert_ne!(high, normal);
        assert_ne!(normal, low);
        assert_ne!(high, low);
    }

    #[test]
    fn residency_priority_gate_respects_enabled_flag() {
        assert!(!can_apply_priority(false));
        assert!(can_apply_priority(true));
    }
}
