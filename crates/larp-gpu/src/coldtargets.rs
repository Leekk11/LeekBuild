//! Soft eviction of inactive, independently committed alias-pool render targets.
//!
//! Adapted from recompdev/tequila (GPL-3.0-or-later), Classic coldtargets.rs
//! (recompdev, f06278d2) and Native render/textures.rs (Farel Rizky,
//! 882d21a18675dee2d9bfc352ae93077b6f6f1846, Prosecco v6.5.0).
//!
//! This backend lends references into Hosted::made for the lifetime of the
//! title object. Even after a fence, a bindless shader may index a persistent
//! descriptor without naming the texture in a new list. Give WDDM a LOW
//! residency hint instead of unmapping a live resource with Evict. Addresses,
//! views and residency guarantees survive. The OS decides what to page out,
//! so hinted bytes must never be subtracted from VRAM or commit accounting.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::residency::{Priority, apply_priority};
use crate::resource::HostTexture;

const SMALL_CARD: u64 = 10 << 30;
const LOW_COMMIT: u64 = 3 << 30;
const LEAST: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Auto,
    On,
}

impl Mode {
    fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("off").trim().to_ascii_lowercase().as_str() {
            "1" | "on" | "true" | "yes" => Self::On,
            "auto" => Self::Auto,
            _ => Self::Off,
        }
    }

    /// Sample commit headroom on every sweep, including on large cards.
    fn rest(self, dedicated: u64, free_commit: Option<u64>) -> Option<u64> {
        let small = dedicated != 0 && dedicated < SMALL_CARD;
        let short = free_commit.is_some_and(|free| free < LOW_COMMIT);
        match self {
            Self::Off => None,
            Self::Auto if !small && !short => None,
            _ => Some(if small { 600 } else { 1800 }),
        }
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = Mode::parse(std::env::var("LARP_COLD_TARGETS").ok().as_deref());
        tracing::info!(?mode, "LARP_COLD_TARGETS alias-pool residency hints");
        mode
    })
}

// Count only presents classified as world frames. A long menu must not
// retire the world's targets. Zero is reserved for untracked textures.
static WORLD: AtomicU64 = AtomicU64::new(1);

pub(crate) fn world_frame() {
    WORLD.fetch_add(1, Relaxed);
}

#[derive(Default)]
pub(crate) struct Stamp(AtomicU64);

impl Stamp {
    /// Recording only writes the stamp on the first use per world frame.
    /// Late recorders cannot overwrite a newer frame with an older one.
    #[inline]
    pub(crate) fn touch(&self) {
        let last = self.0.load(Relaxed);
        if last != 0 {
            let now = WORLD.load(Relaxed);
            if last < now {
                self.0.fetch_max(now, Relaxed);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Lowered {
    last: u64,
    at: u64,
    rest: u64,
}

/// Kept for this precise host copy. Reusing an address cannot transfer a pin
/// to an unrelated object. Only the background trim worker changes this state.
#[derive(Default)]
struct ColdMeta {
    lowered: Option<Lowered>,
    returns: u32,
    pinned: bool,
}

impl ColdMeta {
    fn due(&self, now: u64, last: u64, rest: u64) -> bool {
        !self.pinned
            && self.lowered.is_none()
            && last != 0
            && now.saturating_sub(last) >= rest << self.returns.min(1)
    }

    fn lower(&mut self, now: u64, last: u64, rest: u64, apply: impl FnOnce() -> bool) {
        if apply() {
            self.lowered = Some(Lowered {
                last,
                at: now,
                rest,
            });
        } else {
            // A refused target must not block smaller candidates on every sweep.
            self.pinned = true;
        }
    }

    /// A quick return pins immediately. One distant return doubles the next
    /// rest window and a second return pins for the remaining lifetime.
    fn restore(&mut self, last: u64, apply: impl FnOnce() -> bool) {
        let Some(low) = self.lowered else { return };
        if last != low.last && apply() {
            self.lowered = None;
            self.returns += 1;
            self.pinned = self.returns >= 2 || last.saturating_sub(low.at) < 2 * low.rest;
        }
    }
}

struct Member {
    copy: Weak<HostTexture>,
    object: usize,
    address: usize,
    placement: u64,
    bytes: u64,
    meta: ColdMeta,
}

static MEMBERS: Mutex<Vec<Member>> = Mutex::new(Vec::new());

fn eligible(committed: bool, flags: u32, bytes: u64) -> bool {
    // A depth + UAV pair has a lazy twin. Shared heaps have other targets
    // in the same allocation, and read-only textures use their own policy.
    committed && flags & 3 != 0 && flags & 6 != 6 && (LEAST..u64::MAX).contains(&bytes)
}

pub(crate) fn made(
    object: usize,
    at: usize,
    committed: bool,
    flags: u32,
    bytes: u64,
    copy: &Arc<HostTexture>,
) {
    if at == 0 || !eligible(committed, flags, bytes) || copy.fed() || mode() == Mode::Off {
        return;
    }
    let Some(placement) = crate::poolheap::member_placement(at, object) else {
        return;
    };
    copy.cold.0.store(WORLD.load(Relaxed), Relaxed);
    MEMBERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Member {
            copy: Arc::downgrade(copy),
            object,
            address: at,
            placement,
            bytes,
            meta: ColdMeta::default(),
        });
}

/// Once per second on the existing Bind trim worker. Keep all driver calls
/// off recording/submission threads and outside the registry and layout locks.
/// One new hint per pass. Restore touched targets even after pressure clears.
pub(crate) fn tick() {
    static PREVIOUS: AtomicU64 = AtomicU64::new(0);
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    let Some(host) = crate::host::host() else {
        return;
    };
    let (started, finished) = crate::host::submissions();
    let settled = finished >= PREVIOUS.swap(started, Relaxed);
    let rest = (settled && crate::draw::world_drawn_for().is_some())
        .then(|| {
            mode.rest(
                host.adapter_memory(),
                crate::host::available_commit_headroom(),
            )
        })
        .flatten();
    let now = WORLD.load(Relaxed);
    let mut all = std::mem::take(&mut *MEMBERS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut largest: Option<(usize, u64, u64)> = None;
    let mut kept = 0;
    all.retain_mut(|member| {
        let Some(copy) = member.copy.upgrade() else {
            return false;
        };
        let last = copy.cold.0.load(Relaxed);
        member.meta.restore(last, || {
            apply_priority(&host.device, &copy.texture, Priority::Normal)
        });
        if member.meta.pinned || (copy.fed() && member.meta.lowered.is_none()) {
            return false;
        }
        if let Some(rest) = rest
            && member.meta.due(now, last, rest)
            && largest.is_none_or(|(_, _, bytes)| member.bytes > bytes)
            && copy.in_no_layout()
            && crate::poolheap::member_placement(member.address, member.object)
                == Some(member.placement)
        {
            largest = Some((kept, last, member.bytes));
        }
        kept += 1;
        true
    });
    if let (Some((index, last, bytes)), Some(rest)) = (largest, rest)
        && let Some(copy) = all[index].copy.upgrade()
        && !copy.fed()
        && copy.in_no_layout()
        && copy.cold.0.load(Relaxed) == last
    {
        let member = &mut all[index];
        member.meta.lower(now, last, rest, || {
            apply_priority(&host.device, &copy.texture, Priority::Low)
        });
        // A use racing the driver call requests an immediate restoration.
        member.meta.restore(copy.cold.0.load(Relaxed), || {
            apply_priority(&host.device, &copy.texture, Priority::Normal)
        });
        if member.meta.lowered.is_some() {
            tracing::debug!(
                bytes,
                rested_frames = now - last,
                "alias target given low residency priority"
            );
        }
    }
    let mut members = MEMBERS.lock().unwrap_or_else(|e| e.into_inner());
    all.append(&mut members);
    *members = all;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_resamples_commit_and_treats_unknown_sizes_conservatively() {
        assert_eq!(Mode::parse(None), Mode::Off);
        let auto = Mode::parse(Some(" Auto "));
        assert_eq!(auto, Mode::Auto);
        assert_eq!(auto.rest(0, None), None);
        assert_eq!(auto.rest(SMALL_CARD - 1, None), Some(600));
        assert_eq!(auto.rest(SMALL_CARD, Some(LOW_COMMIT)), None);
        assert_eq!(auto.rest(12 << 30, Some(LOW_COMMIT - 1)), Some(1800));
        assert_eq!(auto.rest(12 << 30, Some(759 << 20)), Some(1800));
        assert_eq!(auto.rest(12 << 30, Some(4 << 30)), None);
        assert_eq!(Mode::parse(Some("1")).rest(12 << 30, None), Some(1800));
        for off in ["0", "false", "invalid"] {
            assert_eq!(Mode::parse(Some(off)).rest(8 << 30, Some(0)), None);
        }
    }

    #[test]
    fn only_individual_targets_without_lazy_twins_qualify() {
        for flags in 0..8 {
            assert_eq!(eligible(true, flags, LEAST), matches!(flags, 1 | 2 | 3 | 5));
            assert!(!eligible(false, flags, LEAST));
            assert!(!eligible(true, flags, LEAST - 1));
            assert!(!eligible(true, flags, u64::MAX));
        }
    }

    #[test]
    fn first_quick_return_pins_and_failed_restores_are_retried() {
        for rest in [600, 1800] {
            let mut m = ColdMeta::default();
            let now = 10 + rest;
            assert!(!m.due(now - 1, 10, rest));
            assert!(m.due(now, 10, rest));
            assert!(!m.due(now, now + 1, rest));
            m.lower(now, 10, rest, || true);
            m.restore(10, || panic!("still at rest"));
            assert!(!m.due(u64::MAX, 10, rest));
            m.restore(now, || false);
            assert!(m.lowered.is_some());
            assert_eq!(m.returns, 0);
            m.restore(now, || true);
            m.restore(now, || panic!("already restored"));
            assert!(m.lowered.is_none() && m.pinned);
            assert_eq!(m.returns, 1);
            assert!(!m.due(u64::MAX, now, rest));
        }
    }

    #[test]
    fn distant_returns_back_off_then_pin() {
        let mut m = ColdMeta::default();
        m.lower(700, 100, 600, || true);
        m.restore(1900, || true);
        assert!(!m.due(3099, 1900, 600));
        assert!(m.due(3100, 1900, 600));
        m.lower(3100, 1900, 600, || true);
        m.restore(9000, || true);
        assert_eq!(m.returns, 2);
        assert!(!m.due(u64::MAX, 9000, 600));
    }

    #[test]
    fn failed_hint_does_not_schedule_an_unpaired_restore() {
        let mut m = ColdMeta::default();
        m.lower(700, 100, 600, || false);
        assert!(m.lowered.is_none());
        m.restore(900, || panic!("never lowered"));
        assert!(!m.due(u64::MAX, 900, 600));
    }
}
