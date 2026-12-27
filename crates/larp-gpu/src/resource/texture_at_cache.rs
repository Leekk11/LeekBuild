//! Bounded per-thread lookup adapted from Bud-Open (LarpCity #1279,
//! 1b3a83d589b9) via ka1qux/clancy-larp 072268e50d1a. Enabled by default in
//! Leek Build to eliminate global texture table lock contention; disable with
//! `LARP_TEXTURE_AT_CACHE=0` / `off`.
//!
//! Weak entries and the raw handoff pin are adapted from recompdev/tequila
//! 49973e7 (GPL-3.0). A live allocation can already be evicted, so both
//! fast and slow answers must pass the entry's eviction check.

use std::cell::RefCell;
use std::sync::{Arc, OnceLock, Weak};

use super::{Placed, This};
use crate::host::FastMap;

#[cfg(test)]
fn requested(raw: Option<&str>) -> bool {
    crate::perf_flags::default_on_flag(raw)
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::perf_flags::env_default_on("LARP_TEXTURE_AT_CACHE", "per-thread placed texture lookup cache"))
}

type Entries = FastMap<(u64, [u32; 14]), Weak<Placed>>;
const LIMIT: usize = 16_384;
// Last entry before the table doubles from 16K to 32K buckets on x64.
// clear() retains that allocation for the lifetime of the thread.
const COMPACT_LIMIT: usize = 14_336;

fn limit_for(installed: Option<u64>) -> usize {
    if installed.is_some_and(|bytes| bytes <= crate::pager::KEEP_INSTALLED) {
        COMPACT_LIMIT
    } else {
        LIMIT
    }
}

thread_local! {
    static LOCAL: RefCell<Entries> = RefCell::new(Entries::default());
    static PIN: RefCell<Option<Arc<Placed>>> = const { RefCell::new(None) };
}

fn resolve(
    address: u64,
    key: &[u32; 14],
    table: impl FnOnce(u64, &[u32; 14]) -> Option<Arc<Placed>>,
) -> Option<Arc<Placed>> {
    let hit = LOCAL.try_with(|map| map.borrow().get(&(address, *key)).and_then(Weak::upgrade)).ok().flatten();
    if let Some(entry) = hit.filter(|entry| entry.live()) {
        return Some(entry);
    }
    // No TLS borrow across creation, callbacks or final drops.
    let found = table(address, key)?;
    let _ = LOCAL.try_with(|map| {
        let mut map = map.borrow_mut();
        if map.len() >= COMPACT_LIMIT && map.len() >= limit_for(crate::pager::installed_memory()) {
            map.clear();
        }
        map.insert((address, *key), Arc::downgrade(&found));
    });
    Some(found)
}

pub(super) fn lookup(
    address: u64,
    key: &[u32; 14],
    table: impl Fn(u64, &[u32; 14]) -> Option<Arc<Placed>>,
) -> Option<This> {
    loop {
        let found = if enabled() { resolve(address, key, &table)? } else { table(address, key)? };
        // Unmap can take the reservation while its creator runs.
        if !found.live() {
            continue;
        }
        return pin(found);
    }
}

pub(super) fn pin(found: Arc<Placed>) -> Option<This> {
    let this = found.get()?;
    // Even with lookup caching off the borrowed pointer needs an owner.
    // During TLS teardown we cannot return a safe raw answer.
    let previous = PIN.try_with(|pin| pin.replace(Some(found))).ok()?;
    drop(previous);
    Some(this)
}

pub(super) fn handed_off(this: This) {
    let previous = PIN.try_with(|pin| {
        let mut pin = pin.borrow_mut();
        if pin.as_ref().and_then(|p| p.get()) == Some(this) { pin.take() } else { None }
    });
    drop(previous);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::placed_desc_key;

    #[test]
    fn default_on_with_kill_switches() {
        for off in [
            Some("0"),
            Some("off"),
            Some("OFF"),
            Some("false"),
            Some("no"),
        ] {
            assert!(!requested(off), "{off:?}");
        }
        for on in [None, Some(""), Some(" 1 "), Some("ON"), Some("True")] {
            assert!(requested(on), "{on:?}");
        }
    }

    #[test]
    fn canonical_hits_retry_failures_and_distinguish_address_and_description() {
        std::thread::spawn(|| {
            let first = Arc::new(Placed::default());
            let other = Arc::new(Placed::default());
            let mut desc = [3; 14];
            let key = placed_desc_key(&desc);
            assert!(resolve(7, &key, |_, _| None).is_none());
            let found = resolve(7, &key, |_, _| Some(first.clone())).unwrap();
            assert!(Arc::ptr_eq(&found, &first));
            desc[1] = 8;
            desc[13] = 9;
            let hit = resolve(7, &placed_desc_key(&desc), |_, _| unreachable!()).unwrap();
            assert!(Arc::ptr_eq(&hit, &first));
            let second = resolve(8, &key, |_, _| Some(other.clone())).unwrap();
            assert!(Arc::ptr_eq(&second, &other));
            desc[2] += 1;
            let changed = resolve(7, &placed_desc_key(&desc), |_, _| Some(other.clone())).unwrap();
            assert!(Arc::ptr_eq(&changed, &other));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn weak_hit_misses_after_eviction_even_with_a_fence_or_thread_pin() {
        let key = [0; 14];
        let old = resolve(9, &key, |_, _| Some(Arc::default())).unwrap();
        let weak = Arc::downgrade(&old);
        old.evicted.store(true, std::sync::atomic::Ordering::Release);
        let new = resolve(9, &key, |_, _| Some(Arc::default())).unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        drop(old);
        assert!(weak.upgrade().is_none());
        drop(new);
        assert!(resolve(9, &key, |_, _| None).is_none());
    }

    #[test]
    fn compact_limit_only_on_hosts_up_to_16_gib() {
        assert_eq!(limit_for(Some(16 << 30)), 14_336);
        assert_eq!(limit_for(Some((16 << 30) + 1)), 16_384);
        assert_eq!(limit_for(None), 16_384);
    }

    #[test]
    fn misses_allow_nested_lookup_and_remain_bounded() {
        std::thread::spawn(|| {
            let limit = limit_for(crate::pager::installed_memory());
            let key = [0; 14];
            let id = Arc::new(Placed::default());
            let nested = resolve(1, &key, |_, _| resolve(2, &key, |_, _| Some(id.clone())));
            assert!(Arc::ptr_eq(&nested.unwrap(), &id));
            for addr in 3..=limit as u64 {
                assert!(resolve(addr, &key, |_, _| Some(id.clone())).is_some());
            }
            LOCAL.with(|map| assert_eq!(map.borrow().len(), limit));
            for addr in 1..=limit as u64 {
                assert!(resolve(addr, &key, |_, _| unreachable!()).is_some());
            }
            assert!(resolve(0, &key, |_, _| Some(id.clone())).is_some());
            LOCAL.with(|map| assert_eq!(map.borrow().len(), 1));
            assert!(resolve(1, &key, |_, _| None).is_none());
        })
        .join()
        .unwrap();
    }
}
