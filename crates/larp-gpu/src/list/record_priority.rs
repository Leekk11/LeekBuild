//! Recording priority switch adapted from larpcity via codyrainy1/LarpCeption
//! 60e30c777 (GPL-3.0-or-later). This runner replays list resets on helpers.
//! The existing phase guard in HLE limits priority changes to title recording,
//! respects the title cap and restores the priority even for serial phases.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Legacy,
    Off,
    On,
    Alternate,
}

impl Mode {
    fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None => Self::Legacy,
            Some(v) if v == "1" || v.eq_ignore_ascii_case("on") => Self::On,
            Some(v) if v.eq_ignore_ascii_case("ab") => Self::Alternate,
            Some(_) => Self::Off,
        }
    }

    fn enabled(self, phase: &AtomicBool) -> Option<bool> {
        match self {
            Self::Legacy => None,
            Self::Off => Some(false),
            Self::On => Some(true),
            Self::Alternate => Some(phase.load(Ordering::Relaxed)),
        }
    }
}

static MODE: OnceLock<Mode> = OnceLock::new();
static RAISE: AtomicBool = AtomicBool::new(true);

/// A missing switch delegates to the original opt-in. An explicit off
/// overrides it. The first call at phase hook installation starts AB raised.
pub fn enabled() -> Option<bool> {
    if !cfg!(windows) {
        return None;
    }
    let mode = MODE.get_or_init(|| {
        let raw = std::env::var_os("LARP_OPT_RECORD_PRIORITY");
        Mode::parse(raw.as_ref().map(|value| value.to_str().unwrap_or_default()))
    });
    mode.enabled(&RAISE)
}

/// Only subsequent phase entries see the new setting. A phase in progress
/// keeps its own restore guard across the reporting boundary.
pub(crate) fn report() {
    if MODE.get() == Some(&Mode::Alternate) {
        let requested = RAISE.fetch_xor(true, Ordering::Relaxed);
        tracing::info!(
            requested,
            "LARP_OPT_RECORD_PRIORITY=ab, previous recording interval"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn record_priority_ab_meter_toggles_only_after_hook_setup() {
        let thread = std::thread::current();
        if crate::descriptor::stage::run_isolated_with(thread.name().unwrap(), |cmd| {
            cmd.env("LARP_OPT_RECORD_PRIORITY", "ab");
        }) {
            return;
        }
        report();
        assert_eq!(enabled(), Some(true));
        report();
        assert_eq!(enabled(), Some(false));
        report();
        assert_eq!(enabled(), Some(true));
    }

    #[test]
    fn record_priority_opt_in_and_ab_follow_reporting_phase() {
        let phase = AtomicBool::new(true);
        for expected in [true, false, true] {
            assert_eq!(Mode::parse(None).enabled(&phase), None);
            for off in ["0", " OFF ", " false ", "No", "", "2", "unknown"] {
                assert_eq!(Mode::parse(Some(off)).enabled(&phase), Some(false));
            }
            for on in ["1", " On "] {
                assert_eq!(Mode::parse(Some(on)).enabled(&phase), Some(true));
            }
            assert_eq!(Mode::parse(Some(" AB ")).enabled(&phase), Some(expected));
            phase.fetch_xor(true, Ordering::Relaxed);
        }
    }
}
