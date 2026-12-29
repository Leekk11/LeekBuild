//! A bounded front for the submission's refresh index. Keys remain owned
//! by Gathered; removal revokes every cached vector index before swap_remove.

pub(super) struct RefreshIndex {
    pub(super) map: super::FastMap<usize, usize>,
    recent: [[Option<(usize, usize)>; 2]; 16],
    on: bool,
}

pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::perf_flags::env_default_on(
        "LARP_OPT_REFRESH_BATCH_L1", "submission-local refresh index L1",
    ))
}

impl Default for RefreshIndex {
    fn default() -> Self { Self::new(enabled()) }
}

impl RefreshIndex {
    pub(super) fn new(on: bool) -> Self {
        Self { map: Default::default(), recent: [[None; 2]; 16], on }
    }

    #[inline]
    pub(super) fn entry(&mut self, key: usize, make: impl FnOnce() -> usize) -> usize {
        if self.on {
            let slot = (key >> 6).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (usize::BITS - 4);
            let set = &mut self.recent[slot];
            if let Some((known, at)) = set[0] && known == key { return at }
            if let Some((known, at)) = set[1] && known == key {
                set.swap(0, 1);
                return at;
            }
            let at = *self.map.entry(key).or_insert_with(make);
            *set = [Some((key, at)), set[0]];
            return at;
        }
        *self.map.entry(key).or_insert_with(make)
    }

    pub(super) fn invalidate(&mut self) {
        if self.on { self.recent.fill([None; 2]); }
    }

    pub(super) fn clear(&mut self) {
        self.invalidate();
        super::Reuse::reuse(&mut self.map);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v11_refresh_l1_switch_is_independent() {
        crate::perf_flags::check_default_on(
            "host::refresh_index::tests::v11_refresh_l1_switch_is_independent",
            ["LARP_OPT_REFRESH_BATCH_L1"], || [enabled()],
        );
    }

    #[test]
    fn v11_refresh_l1_revokes_swap_removal_flush_and_pointer_reuse() {
        for on in [false, true] {
            let mut index = RefreshIndex::new(on);
            let mut items = Vec::new();
            for turn in 0..16_384 {
                let key = (turn / 8 % 97 + 1) * 64;
                let at = index.entry(key, || { items.push(key); items.len() - 1 });
                assert_eq!(items[at], key);
                if turn % 19 == 0 {
                    index.invalidate();
                    let at = index.map.remove(&key).unwrap();
                    items.swap_remove(at);
                    if let Some(&moved) = items.get(at) { index.map.insert(moved, at); }
                }
                if turn % 1024 == 0 { index.clear(); items.clear(); }
                for (i, key) in items.iter().enumerate() { assert_eq!(index.map[key], i); }
            }
            assert_eq!(index.recent.len() * index.recent[0].len(), 32);
        }
    }
}
