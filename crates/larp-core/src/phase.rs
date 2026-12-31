//! Render-phase scheduling hint, adapted from recompdev/tequila Classic
//! (GPL-3.0-or-later). A count also covers nested or overlapping scopes.

use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// A scheduling hint only. Workers always check their awake word and queues.
#[inline]
pub fn in_run_phases() -> bool {
    ACTIVE.load(Ordering::Relaxed) != 0
}

#[must_use]
pub struct RunPhasesGuard(());

pub fn enter_run_phases() -> RunPhasesGuard {
    ACTIVE.fetch_add(1, Ordering::Relaxed);
    RunPhasesGuard(())
}

impl Drop for RunPhasesGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_observe_render_until_the_last_guard_exits() {
        assert!(!in_run_phases());
        let outer = enter_run_phases();
        std::thread::spawn(|| {
            assert!(in_run_phases());
            let _inner = enter_run_phases();
            assert!(in_run_phases());
        })
        .join()
        .unwrap();
        assert!(in_run_phases());
        drop(outer);
        assert!(!in_run_phases());
    }
}
