//! Adapted from @marquezinii's #1296. Publish only a multiplier, in quarters
//! of the title's per-frame allowance. The streaming thread applies it to
//! the eligibility check. Neither thread needs an address in the image.

use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32};
use std::time::{Duration, Instant};

const NATIVE: u32 = 4;
const SMART_MAX: u32 = 6; // 1.5x, even at very low FPS.
// Zero until the eligibility detour has actually been placed.
static QUARTERS: AtomicU32 = AtomicU32::new(0);
static SMART: AtomicBool = AtomicBool::new(false);
// Live F10 override for smart mip streaming: 0 follow launcher/env, 1 force off, 2 force on.
static SMART_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// Live override from F10 (`None` follows launcher/env, `Some(false)` forces 1x, `Some(true)` forces smart).
pub fn set_smart_override(override_val: Option<bool>) {
    let v = match override_val {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    SMART_OVERRIDE.store(v, Release);
    if v == 1 && SMART.load(Relaxed) {
        QUARTERS.store(NATIVE, Relaxed);
    }
}

pub fn smart_status() -> String {
    if QUARTERS.load(Relaxed) == 0 {
        return "Smart mip hook inactive on this build.".into();
    }
    if !SMART.load(Relaxed) {
        return "Adaptive 4x mode is active via LARP_ADAPTIVE_MIP_LIMITS=1.".into();
    }
    match SMART_OVERRIDE.load(Acquire) {
        1 => "Smart mip streaming paused (native 1x limits).".into(),
        2 => "Smart mip streaming forced on (1.25x-1.5x with backpressure).".into(),
        _ => "Following launcher/env (on by default, 1.25x-1.5x with backpressure).".into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Smart,
    Adaptive,
}

fn mode(adaptive: Option<&str>, smart: Option<&str>) -> Option<Mode> {
    if adaptive == Some("1") {
        Some(Mode::Adaptive)
    } else {
        crate::perf_flags::default_on_flag(smart).then_some(Mode::Smart)
    }
}

pub fn configured() -> Option<Mode> {
    mode(
        std::env::var("LARP_ADAPTIVE_MIP_LIMITS").ok().as_deref(),
        std::env::var("LARP_OPT_SMART_MIP_STREAM").ok().as_deref(),
    )
}

/// Called once, before the title starts.
pub fn enable(mode: Mode) {
    SMART.store(mode == Mode::Smart, Relaxed);
    QUARTERS.store(NATIVE, Relaxed);
}

// Keep the eligibility path independent of thin shedding and the scheduler lock.
// A single waiting read blocks extra requests immediately. Remember urgent work
// and bursts (the default 12T helper threshold) even if drained between frames.
struct Reads {
    waiting: AtomicBool,
    burst: AtomicBool,
}

impl Reads {
    fn publish(&self, waiting: usize, urgent: bool) {
        self.waiting.store(waiting != 0, Release);
        if waiting >= 3 || urgent {
            self.burst.store(true, Relaxed);
        }
    }

    fn begin_frame(&self) -> bool {
        // Acknowledge a burst only after retiring the previous grant. A
        // concurrent eligibility check reads the grant after the latch.
        QUARTERS.store(NATIVE, Relaxed);
        self.burst.swap(false, Release) || self.waiting.load(Acquire)
    }

    fn blocked(&self) -> bool {
        self.waiting.load(Acquire) || self.burst.load(Acquire)
    }
}

static READS: Reads = Reads {
    waiting: AtomicBool::new(false),
    burst: AtomicBool::new(false),
};

pub(crate) fn report_reads(waiting: usize, urgent: bool) {
    if SMART.load(Relaxed) {
        READS.publish(waiting, urgent);
    }
}

pub(super) struct Sample {
    at: Instant,
    target: Duration,
    slow: bool,
}

const CRITICAL_COMMIT_BYTES: u64 = 1 << 30;
const CRITICAL_PHYSICAL_BYTES: u64 = 256 << 20;

fn critical_ram_pressure(headroom: Option<(u64, u64)>) -> bool {
    headroom.is_some_and(|(commit, physical)| {
        commit < CRITICAL_COMMIT_BYTES || physical < CRITICAL_PHYSICAL_BYTES
    })
}

fn under_pressure() -> bool {
    let headroom = crate::pipeline::headroom::sample(crate::pipeline::headroom::MAX_AGE)
        .map(|(commit, physical, _)| (commit, physical));
    pressure(crate::cardmem::pressure_level(), critical_ram_pressure(headroom))
}

fn pressure(vram_level: u32, low_ram: bool) -> bool {
    vram_level > 0 || low_ram
}

/// Cached VRAM and RAM signals only, safe on the per-texture streaming path.
pub fn live_memory_pressure() -> bool {
    pressure(crate::cardmem::pressure_level(), crate::heaps::storage_low_ram())
}

fn smart_pressure(
    recovering: bool,
    headroom: Option<(u64, u64)>,
    card: Option<crate::cardmem::Figures>,
) -> bool {
    headroom.is_none()
        || crate::heaps::storage_ram_pressure(recovering, headroom)
        || card.is_none_or(|f| f.target().saturating_sub(f.used) < f.reserve())
}

pub(super) fn frame() {
    if QUARTERS.load(Relaxed) == 0 {
        return;
    }
    let smart = SMART.load(Relaxed);
    if smart && SMART_OVERRIDE.load(Acquire) == 1 {
        QUARTERS.store(NATIVE, Relaxed);
        return;
    }
    // Sample once per frame outside the pacing lock. No memory queries,
    // allocation or mutex acquisition on the smart eligibility path.
    let room = smart.then(|| {
        let headroom = crate::pipeline::headroom::sample(Duration::ZERO)
            .map(|(commit, physical, _)| (commit, physical));
        (headroom, crate::cardmem::figures())
    });
    let mut clock = super::clock();
    let target = clock.timer.as_ref().map_or(Duration::ZERO, |c| c.interval);
    let at = Instant::now();
    let quarters = if let Some((headroom, card)) = room {
        smart_sample(
            &mut clock.mip_sample,
            at,
            target,
            READS.begin_frame() || live_memory_pressure(),
            headroom,
            card,
        )
    } else {
        sample(&mut clock.mip_sample, at, target, under_pressure())
    };
    QUARTERS.store(quarters, Relaxed);
}

fn smart_sample(
    previous: &mut Option<Sample>,
    at: Instant,
    target: Duration,
    blocked: bool,
    headroom: Option<(u64, u64)>,
    card: Option<crate::cardmem::Figures>,
) -> u32 {
    let recovering = !previous.as_ref().is_some_and(|s| s.slow);
    let pressure = blocked || smart_pressure(recovering, headroom, card);
    sample(previous, at, target, pressure).min(SMART_MAX)
}

fn sample(previous: &mut Option<Sample>, at: Instant, target: Duration, pressure: bool) -> u32 {
    let old = previous.take();
    let current = previous.insert(Sample {
        at,
        target,
        slow: false,
    });
    let Some(old) = old else { return NATIVE };
    let elapsed = at.saturating_duration_since(old.at);
    if pressure || target.is_zero() || target != old.target || elapsed >= Duration::from_millis(250)
    {
        return NATIVE;
    }
    // Nearest quarter absorbs pacing jitter and rounded periods (e.g.
    // 50,000 us at 16,667 us per frame is three frames). Floor the pacing
    // period at 60 FPS (16,667 us) so an unlocked 120 FPS cap never turns a
    // 25-30 FPS frame into a permanent 4x mip flood.
    let period = target.max(Duration::from_micros(16_667)).as_nanos();
    let quarters = ((elapsed.as_nanos() * 4 + period / 2) / period).min(16) as u32;
    if quarters <= NATIVE {
        return NATIVE;
    }
    current.slow = true;
    if old.slow { quarters } else { NATIVE }
}

/// A single eligibility decision uses the same scale for both counts.
#[derive(Clone, Copy)]
pub struct Scale(u32);

pub fn scale() -> Option<Scale> {
    let smart = SMART.load(Relaxed);
    if smart && (READS.blocked() || live_memory_pressure()) {
        return None;
    }
    let quarters = QUARTERS.load(Relaxed);
    (quarters > NATIVE && (smart || !under_pressure())).then_some(Scale(quarters))
}

impl Scale {
    /// For the title's unsigned comparison, count >= floor(limit * q / 4)
    /// iff floor((4 * count + 3) / q) >= limit. Thus even an identical
    /// rewrite is observed by the title's own load. Keep the range starting
    /// at 2^16 native so every unbounded limit (loading uses 2^20) compares
    /// exactly as before, even at or above the sentinel.
    pub fn count(self, count: u32) -> u32 {
        if count >= 1 << 16 {
            count
        } else {
            (4 * count + 3) / self.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v7_smart_is_default_and_legacy_requires_explicit_opt_in() {
        assert_eq!(mode(None, None), Some(Mode::Smart));
        assert_eq!(mode(Some("0"), Some("1")), Some(Mode::Smart));
        assert_eq!(mode(Some("true"), Some("0")), None);
        assert_eq!(mode(None, Some(" OFF ")), None);
        assert_eq!(mode(Some("1"), None), Some(Mode::Adaptive));
        assert_eq!(mode(Some("1"), Some("0")), Some(Mode::Adaptive));
    }

    #[test]
    fn v7_smart_120_cap_limits_slow_frames_and_rearms_after_pressure() {
        let target = Duration::from_micros(8_333);
        let mut previous = None;
        let mut at = Instant::now();
        let card = Some(crate::cardmem::figures_with_cap(10 << 30, 6 << 30, 0));
        let mut step = |us, blocked| {
            at += Duration::from_micros(us);
            smart_sample(&mut previous, at, target, blocked, Some((5 << 30, 875 << 20)), card)
        };
        assert_eq!(step(8_333, false), 4);
        assert_eq!(step(31_250, false), 4);
        assert_eq!(step(38_462, false), 6);
        assert_eq!(step(100_000, false), 6);
        assert_eq!(step(33_333, true), 4);
        assert_eq!(step(33_333, false), 4);
        assert_eq!(step(33_333, false), 6);
        assert_eq!(step(20_833, false), 5);
        assert_eq!(step(8_333, false), 4);
        assert_eq!(series(8_333, &[33_333, 33_333, 100_000]), [4, 8, 16]);
    }

    #[test]
    fn v7_smart_memory_backpressure_requires_known_room_and_recovery_margin() {
        let card = Some(crate::cardmem::figures_with_cap(10 << 30, 6 << 30, 0));
        let tight = Some(crate::cardmem::figures_with_cap(10 << 30, 10 << 30, 0));
        let healthy = Some((5 << 30, 875 << 20));
        assert!(!smart_pressure(true, healthy, card));
        assert!(smart_pressure(false, None, card));
        assert!(smart_pressure(false, healthy, None));
        assert!(smart_pressure(false, healthy, tight));
        assert!(smart_pressure(false, Some((1 << 30, 4 << 30)), card));
        assert!(smart_pressure(false, Some((5 << 30, 511 << 20)), card));
        for marginal in [(2 << 30, 4 << 30), (5 << 30, 600 << 20)] {
            assert!(!smart_pressure(false, Some(marginal), card));
            assert!(smart_pressure(true, Some(marginal), card));
        }
    }

    #[test]
    fn v7_smart_dstorage_backpressure_reaches_eligibility_between_frames() {
        use crate::list::update_dstorage_pressure;
        if crate::descriptor::stage::run_isolated_with(
            "frame::mip_limits::tests::v7_smart_dstorage_backpressure_reaches_eligibility_between_frames",
            |cmd| {
                cmd.env_remove("LARP_ADAPTIVE_MIP_LIMITS").env_remove("LARP_OPT_SMART_MIP_STREAM");
            },
        ) {
            return;
        }
        enable(configured().unwrap());
        QUARTERS.store(SMART_MAX, Relaxed);
        assert_eq!(scale().unwrap().count(192), 128);
        update_dstorage_pressure(1, Some(Instant::now()), false);
        assert!(scale().is_none());
        assert!(READS.begin_frame());
        update_dstorage_pressure(0, None, false);
        assert!(!READS.begin_frame());
        for (waiting, urgent) in [(3, false), (1, true)] {
            QUARTERS.store(SMART_MAX, Relaxed);
            assert!(scale().is_some());
            update_dstorage_pressure(waiting, Some(Instant::now()), urgent);
            update_dstorage_pressure(0, None, false);
            assert!(scale().is_none());
            assert!(READS.begin_frame());
            assert!(scale().is_none());
            assert!(!READS.begin_frame());
        }
    }

    fn series(target_us: u64, intervals_us: &[u64]) -> Vec<u32> {
        let target = Duration::from_micros(target_us);
        let mut at = Instant::now();
        let mut previous = None;
        assert_eq!(sample(&mut previous, at, target, false), NATIVE);
        intervals_us
            .iter()
            .map(|&us| {
                at += Duration::from_micros(us);
                sample(&mut previous, at, target, false)
            })
            .collect()
    }

    #[test]
    fn steady_caps_and_small_jitter_stay_native() {
        for us in [33_333, 25_000, 16_667] {
            assert_eq!(series(us, &[us, us, us + 500, us + 500, us - 500]), [4; 5]);
        }
        assert_eq!(series(0, &[50_000; 3]), [4; 3]);
    }

    #[test]
    fn two_slow_frames_then_track_the_rate_until_recovery_or_pause() {
        assert_eq!(
            series(
                16_667,
                &[50_000, 16_667, 50_000, 50_000, 62_500, 100_000, 16_667]
            ),
            [4, 4, 4, 12, 15, 16, 4]
        );
        assert_eq!(
            series(
                16_667,
                &[249_999, 249_999, 250_000, 50_000, 500_000, 50_000, 50_000]
            ),
            [4, 16, 4, 4, 4, 4, 12]
        );
        assert_eq!(series(25_000, &[50_000; 2]), [4, 8]);
        assert_eq!(series(33_333, &[50_000; 2]), [4, 6]);
    }

    #[test]
    fn either_memory_pressure_disables_scaling() {
        assert!(!pressure(0, false));
        assert!(pressure(0, true));
        assert!(pressure(1, false));
        assert!(pressure(2, true));
    }

    #[test]
    fn critical_ram_pressure_allows_16gb_working_set_with_healthy_commit() {
        let gib = 1u64 << 30;
        let mib = 1u64 << 20;
        // 16 GB PC during gameplay: ~875 MiB free physical RAM, 5 GiB free commit.
        assert!(!critical_ram_pressure(Some((5 * gib, 875 * mib))));
        assert!(!critical_ram_pressure(None));
        // Genuine commit or physical RAM exhaustion still forces native 1x limits.
        assert!(critical_ram_pressure(Some((512 * mib, 4 * gib))));
        assert!(critical_ram_pressure(Some((5 * gib, 128 * mib))));
    }

    #[test]
    fn title_rewrite_equal_to_the_previous_effective_limit_is_a_new_base() {
        let scale = Scale(12);
        let admitted = |count, native| scale.count(count) < native;
        assert!(!admitted(384, 128));
        assert!(admitted(384, 384));
        assert!(admitted(1151, 384));
        assert!(!admitted(1152, 384));
        assert!(!admitted(384, 128));
    }

    #[test]
    fn pressure_and_cap_changes_break_the_slow_streak() {
        let mut previous = None;
        let mut at = Instant::now();
        let mut step = |target_ms, pressure| {
            at += Duration::from_millis(50);
            sample(
                &mut previous,
                at,
                Duration::from_millis(target_ms),
                pressure,
            )
        };
        assert_eq!(step(25, false), 4);
        assert_eq!(step(25, false), 4);
        assert_eq!(step(25, false), 8);
        assert_eq!(step(25, true), 4);
        assert_eq!(step(25, false), 4);
        assert_eq!(step(25, false), 8);
        assert_eq!(step(20, false), 4);
        assert_eq!(step(20, false), 4);
        assert_eq!(step(20, false), 10);
    }

    #[test]
    fn transformed_counts_match_scaled_limits_at_each_boundary() {
        for q in 4..=16 {
            for limit in [
                0u32,
                1,
                3,
                127,
                128,
                512,
                1536,
                16383,
                1 << 16,
                1 << 20,
                u32::MAX,
            ] {
                let expected = if limit >= 1 << 16 {
                    limit
                } else {
                    limit * q / 4
                };
                for n in [
                    0,
                    expected.saturating_sub(1),
                    expected,
                    expected.saturating_add(1),
                    u32::MAX,
                ] {
                    assert_eq!(Scale(q).count(n) >= limit, n >= expected, "{q} {limit} {n}");
                }
            }
        }
    }
}
