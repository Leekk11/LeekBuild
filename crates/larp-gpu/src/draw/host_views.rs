//! Descriptor identity belongs to a recording, whose holds pin every key.
//! All mutation stays here so rollback and slot return also revoke the L1.

use std::ops::Deref;

/// What a view made at a slot of a host list's own points at, on the host.
/// A descriptor is a function of that alone, so a slot that shows it serves
/// every later entry that resolves to the same thing, for as long as the
/// host list keeps its slots: whatever the title wrote, moved or let go in
/// between. The epochs of the title's side decide which host buffer and
/// offset a record means now. They do not decide what a slot shows.
///
/// `resource` is what the list holds for the view until it has run
/// ([`State::held`]), so nothing else is at that address while an entry
/// stands: the slice's allocation for a view into a slab the CPU maps (many
/// slices share one buffer), else the resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HostViewKey {
    Raw { heap: usize, resource: usize, offset: u64, len: u64, write_shadow: bool },
    View { heap: usize, resource: usize, desc: Option<[u32; 10]> },
}

impl HostViewKey {
    pub(super) fn heap(&self) -> usize {
        match *self { Self::Raw { heap, .. } | Self::View { heap, .. } => heap }
    }

    fn set(&self) -> usize {
        // Only a placement hint. A hit compares every field, including the
        // entire typed description and the raw view's shadow obligation.
        let (heap, resource, extra) = match *self {
            Self::Raw { heap, resource, offset, .. } => (heap, resource, offset),
            Self::View { heap, resource, .. } => (heap, resource, 0),
        };
        let h = ((heap >> 4) ^ (resource >> 4) ^ extra as usize).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h >> (usize::BITS - 5)
    }
}

pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::perf_flags::env_default_on(
        "LARP_OPT_HOST_VIEW_L1", "recording-local host descriptor L1",
    ))
}

type Entry = Option<(HostViewKey, u32)>;

pub(super) struct HostViews {
    map: crate::host::FastMap<HostViewKey, u32>,
    recent: Box<[[Entry; 2]; 32]>,
    on: bool,
}

impl Default for HostViews {
    fn default() -> Self { Self::new(enabled()) }
}

impl HostViews {
    pub(super) fn new(on: bool) -> Self {
        Self { map: Default::default(), recent: Box::new([[None; 2]; 32]), on }
    }

    #[inline]
    pub(super) fn slot(&mut self, key: &HostViewKey) -> Option<u32> {
        // Unique raw slices already hash cheaply and can evict all material
        // textures between two draws. Reserve the L1 for typed identities.
        if self.on && matches!(key, HostViewKey::View { .. }) {
            let set = &mut self.recent[key.set()];
            if let Some((known, slot)) = &set[0] && known == key { return Some(*slot) }
            if let Some((known, slot)) = &set[1] && known == key {
                let slot = *slot;
                set.swap(0, 1);
                return Some(slot);
            }
            let slot = *self.map.get(key)?;
            *set = [Some((*key, slot)), set[0]];
            return Some(slot);
        }
        self.map.get(key).copied()
    }

    pub(super) fn insert(&mut self, key: HostViewKey, slot: u32) -> Option<u32> {
        let old = self.map.insert(key, slot);
        if self.on && matches!(key, HostViewKey::View { .. }) {
            let set = &mut self.recent[key.set()];
            // An overwrite must not leave the previous slot in either way.
            let other = set.iter().copied().flatten().find(|(known, _)| *known != key);
            *set = [Some((key, slot)), other];
        }
        old
    }

    pub(super) fn clear(&mut self) {
        if self.on { self.recent.fill([None; 2]); }
        self.map.clear();
    }

    pub(super) fn retain(&mut self, keep: impl FnMut(&HostViewKey, &mut u32) -> bool) {
        if self.on { self.recent.fill([None; 2]); }
        self.map.retain(keep);
    }
}

impl Deref for HostViews {
    type Target = crate::host::FastMap<HostViewKey, u32>;
    fn deref(&self) -> &Self::Target { &self.map }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v11_host_l1_switch_is_independent() {
        crate::perf_flags::check_default_on(
            "draw::host_views::tests::v11_host_l1_switch_is_independent",
            ["LARP_OPT_HOST_VIEW_L1"], || [enabled()],
        );
    }

    fn key(i: usize) -> HostViewKey {
        if i % 3 == 0 {
            HostViewKey::View { heap: 0x1000, resource: 0x2000 + i * 64, desc: Some([i as u32; 10]) }
        } else {
            HostViewKey::Raw { heap: 0x1000, resource: 0x2000, offset: i as u64 * 256, len: 64, write_shadow: i % 2 == 0 }
        }
    }

    #[test]
    fn v11_host_l1_matches_map_across_six_recorders_and_16k_draws() {
        std::thread::scope(|scope| {
            for lane in 0..6 {
                scope.spawn(move || {
                    let mut a = HostViews::new(false);
                    let mut b = HostViews::new(true);
                    for draw in 0..16_384 {
                        let k = key((draw / 8 + lane * 11) % 192);
                        assert_eq!(a.slot(&k), b.slot(&k));
                        assert_eq!(a.insert(k, draw as u32), b.insert(k, draw as u32));
                        assert_eq!(a.slot(&k), b.slot(&k));
                        if draw % 251 == 0 {
                            a.retain(|_, slot| *slot % 2 == 0);
                            b.retain(|_, slot| *slot % 2 == 0);
                        }
                        if draw % 2048 == 0 { a.clear(); b.clear(); }
                    }
                    assert_eq!(a.map, b.map);
                    assert_eq!(b.recent.len() * b.recent[0].len(), 64);
                });
            }
        });
    }

    #[test]
    fn v11_host_l1_compares_full_key_and_revokes_returned_slots() {
        let mut cache = HostViews::new(true);
        let raw = key(1);
        cache.insert(raw, 7);
        assert_eq!(cache.slot(&raw), Some(7));
        let HostViewKey::Raw { heap, resource, offset, len, write_shadow } = raw else { unreachable!() };
        for k in [
            HostViewKey::Raw { heap: heap + 1, resource, offset, len, write_shadow },
            HostViewKey::Raw { heap, resource: resource + 1, offset, len, write_shadow },
            HostViewKey::Raw { heap, resource, offset: offset + 1, len, write_shadow },
            HostViewKey::Raw { heap, resource, offset, len: len + 1, write_shadow },
            HostViewKey::Raw { heap, resource, offset, len, write_shadow: !write_shadow },
        ] { assert_eq!(cache.slot(&k), None); }
        let typed = key(0);
        cache.insert(typed, 8);
        assert_eq!(cache.slot(&typed), Some(8));
        for word in 0..10 {
            let mut desc = [0; 10];
            desc[word] = 1;
            assert_eq!(cache.slot(&HostViewKey::View { heap: 0x1000, resource: 0x2000, desc: Some(desc) }), None);
        }
        assert_eq!(cache.slot(&HostViewKey::View { heap: 0x1000, resource: 0x2000, desc: None }), None);
        cache.insert(typed, 18);
        assert_eq!(cache.slot(&typed), Some(18));
        cache.insert(raw, 9);
        assert_eq!(cache.slot(&raw), Some(9));
        cache.retain(|_, slot| *slot != 9);
        assert_eq!(cache.slot(&raw), None);
        cache.clear();
        assert_eq!(cache.slot(&typed), None);
        cache.insert(raw, 21);
        assert_eq!(cache.slot(&raw), Some(21));
    }
}
