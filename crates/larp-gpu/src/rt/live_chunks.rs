//! Incremental, list-aware BLAS tables. Adapted from REA's 4 MiB buckets
//! (LarpCeption a52133514). Keep the index under MAP and the immutable
//! chunks in Live, so stale-table trimming drops every obsolete owner.

use super::{
    Arc, Awaited, BOTTOMS, BTreeMap, Interface, Live, LiveCache, LiveGpu, NONE, Ordering, Pins,
    Settlement, Versions, bottom, map_read, publish_live,
};
use std::sync::RwLock;

const MASK: u64 = (1 << 22) - 1;

#[derive(Default)]
pub(super) struct Structures {
    pub(super) entries: BTreeMap<u64, Versions>,
    // Bucket start -> generation of the last change. A bucket disappears
    // with its final entry, even during a long stretch with no TLAS builds.
    revisions: BTreeMap<u64, u64>,
    serial: u64,
}

impl std::ops::Deref for Structures {
    type Target = BTreeMap<u64, Versions>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl Structures {
    /// All mutations occur under MAP.write, before publishing BOTTOMS.
    /// A submission or compaction can publish many changed buckets at once.
    pub(super) fn dirty(&mut self, name: u64) {
        if crate::cpu_opts::rt_live_chunked() {
            self.mark(name);
        }
    }

    fn mark(&mut self, name: u64) {
        // Never reuse an erased key's counter on re-insertion. A standalone
        // per-map serial also separates changes within one submission.
        self.serial = self.serial.wrapping_add(1);
        self.revisions.insert(name & !MASK, self.serial);
    }

    pub(super) fn remove(&mut self, name: &u64) -> Option<Versions> {
        let removed = self.entries.remove(name)?;
        let base = *name & !MASK;
        if self.revisions.contains_key(&base) {
            if self.entries.range(base..=(base | MASK)).next().is_none() {
                self.revisions.remove(&base);
            } else {
                // Rollback can remove the final pending writer immediately
                // before removal, leaving no generation to inspect here.
                self.mark(base);
            }
        }
        Some(removed)
    }
}

struct LiveChunk {
    scope: Option<u64>,
    table: Vec<u64>,
    offsets: Vec<u32>,
    pins: Arc<Pins>,
    // Local indexes. The first entry's predecessor depends on earlier chunks.
    awaited: Vec<Awaited>,
}

impl LiveChunk {
    fn build(map: &Structures, base: u64, list: u64, old: Option<&Self>) -> Self {
        let mut scope = None;
        // Rebuilds usually preserve occupancy. Seed only from lengths, never
        // from retained capacities or old owners. Bound speculation to 256
        // entries per array and retain geometric growth for larger buckets.
        let hint = |n: usize| {
            if n == 0 {
                0
            } else {
                n.min(256).next_power_of_two()
            }
        };
        let cap = old.map_or(0, |c| hint(c.offsets.len()));
        let mut table = Vec::with_capacity(2 * cap);
        let mut offsets = Vec::with_capacity(cap);
        let mut pins = Pins {
            ranges: Vec::with_capacity(old.map_or(0, |c| hint(c.pins.ranges.len()))),
            leases: Vec::with_capacity(old.map_or(0, |c| hint(c.pins.leases.len()))),
            spans: Vec::with_capacity(old.map_or(0, |c| hint(c.pins.spans.len()))),
            ..Default::default()
        };
        let mut others = crate::host::FastSet::default();
        let mut awaited = Vec::new();
        // Inclusive upper bound also handles the very last address bucket.
        for (&name, versions) in map.entries.range(base..=(base | MASK)) {
            if scope.is_none() && !versions.pending.is_empty() {
                let submitted = versions.submitted.as_ref().and_then(|g| bottom(g));
                if versions.pending.iter().any(|g| bottom(g) != submitted) {
                    scope = Some(list);
                }
            }
            let Some((g, pending)) = versions.for_instances(list).filter(|(g, _)| !g.top) else {
                continue;
            };
            if pending {
                debug_assert_eq!(scope, Some(list));
                awaited.push(Awaited {
                    entry: offsets.len(),
                    title: name,
                    build: g.build,
                    previous: table.iter().rev().nth(1).copied().unwrap_or(0),
                });
            }
            table.extend([name, g.gpu]);
            offsets.push(g.range.as_ref().map_or(NONE, |r| r.at as u32));
            // Most 4 MiB buckets share one arena resource. Avoid allocating
            // the set at all in that case. Compare before taking a COM ref.
            if pins.buffers.is_empty()
                || (pins.buffers[0] != g.resource && others.insert(g.resource.as_raw() as usize))
            {
                pins.buffers.push(g.resource.clone());
            }
            if let Some(r) = &g.range {
                pins.ranges.push(r.clone());
            }
            if let Some(l) = &g.lease {
                pins.leases.push(l.clone());
            }
            if let Some(s) = &g.span {
                pins.spans.push(s.clone());
            }
        }
        // A stream-out can leave a single live BLAS in a formerly dense
        // bucket. Do not keep an oversized reservation until its next edit.
        fn trim<T>(v: &mut Vec<T>) {
            if v.capacity() > v.len() * 2 && (v.is_empty() || v.capacity() > 4) {
                v.shrink_to_fit();
            }
        }
        if cap != 0 {
            trim(&mut table);
            trim(&mut offsets);
            trim(&mut pins.ranges);
            trim(&mut pins.leases);
            trim(&mut pins.spans);
        }
        Self {
            scope,
            table,
            offsets,
            pins: Arc::new(pins),
            awaited,
        }
    }
}

/// Refers to immutable bytes without retaining any previous snapshot.
pub(super) struct ChunkRef {
    base: u64,
    generation: u64,
    start: usize,
    unmoved: bool,
    data: Arc<LiveChunk>,
}

/// Walk sorted bucket IDs and the preceding snapshot in lockstep. Only
/// changed buckets and incompatible list scopes visit individual structures.
fn snapshot(map: Option<&Structures>, list: u64, mut old: &[ChunkRef]) -> Vec<ChunkRef> {
    let Some(map) = map else { return Vec::new() };
    let mut chunks = Vec::with_capacity(map.revisions.len());
    let mut start = 0;
    for (&base, &generation) in &map.revisions {
        while old.first().is_some_and(|c| c.base < base) {
            old = &old[1..];
        }
        let same_base = old.first().filter(|c| c.base == base);
        let previous = same_base
            .filter(|c| c.generation == generation && c.data.scope.is_none_or(|id| id == list));
        let data = previous.map_or_else(
            || {
                Arc::new(LiveChunk::build(
                    map,
                    base,
                    list,
                    same_base.map(|c| c.data.as_ref()),
                ))
            },
            |c| c.data.clone(),
        );
        let unmoved = previous.is_some_and(|c| c.start == start);
        let count = data.offsets.len();
        chunks.push(ChunkRef {
            base,
            generation,
            start,
            unmoved,
            data,
        });
        start += count;
    }
    chunks
}

/// A GPU list pins the exact slice, independently of the CPU's cache.
/// Reuse requires exclusive ownership of *both* the snapshot and the slice,
/// identical layout, and no entries that settle() could have overwritten.
/// A fresh slice must be populated in full even when many chunks are clean.
fn upload_live_chunks(
    chunks: &[ChunkRef],
    entries: usize,
    old: Option<&mut Arc<Live>>,
    reserve: impl FnOnce(usize) -> Option<LiveGpu>,
) -> Option<Arc<LiveGpu>> {
    let recycled = old
        .and_then(Arc::get_mut)
        .filter(|l| l.entries as usize == entries && l.pending.is_none())
        .and_then(|l| l.gpu.take())
        .and_then(|gpu| Arc::try_unwrap(gpu).ok());
    let delta = recycled.is_some();
    let mut gpu = recycled.or_else(|| reserve(entries))?;
    if entries == 0 {
        gpu.write(0, &[], &[]);
    } else {
        for c in chunks {
            if !c.data.offsets.is_empty() && !(delta && c.unmoved) {
                gpu.write(c.start, &c.data.table, &c.data.offsets);
            }
        }
    }
    Some(Arc::new(gpu))
}

fn assemble(
    chunks: Vec<ChunkRef>,
    old: Option<&mut Arc<Live>>,
    reserve: impl FnOnce(usize) -> Option<LiveGpu>,
) -> Arc<Live> {
    let entries = chunks.last().map_or(0, |c| c.start + c.data.offsets.len());
    let gpu = upload_live_chunks(&chunks, entries, old, reserve);
    let flatten = gpu.is_none() || cfg!(feature = "diagnostics");
    let mut table = Vec::with_capacity(if flatten { entries * 2 } else { 0 });
    let mut offsets = Vec::with_capacity(if flatten { entries } else { 0 });
    let mut holds = Vec::with_capacity(chunks.len());
    let mut awaited = Vec::new();
    let mut last = 0;
    let mut list = None;
    for c in &chunks {
        list = list.or(c.data.scope);
        if c.data.offsets.is_empty() {
            continue;
        }
        holds.push(c.data.pins.clone());
        for a in &c.data.awaited {
            awaited.push(Awaited {
                entry: c.start + a.entry,
                previous: if a.entry == 0 { last } else { a.previous },
                title: a.title,
                build: a.build,
            });
        }
        last = c.data.table[c.data.table.len() - 2];
        if flatten {
            table.extend_from_slice(&c.data.table);
            offsets.extend_from_slice(&c.data.offsets);
        }
    }
    Arc::new(Live {
        list,
        table,
        offsets,
        entries: entries as u32,
        gpu,
        holds: Arc::new(holds),
        chunks,
        pending: Settlement::new(awaited),
    })
}

impl LiveCache<Live> {
    /// Prefer this list's old table, otherwise reuse unscoped chunks from a
    /// peer. Remove only a stale entry likely to donate its upload slice.
    /// Refcounts here are hints. Exclusivity is checked again at upload.
    fn previous(&mut self, at: u64, list: u64) -> Option<Arc<Live>> {
        let stale = self.at != at;
        let candidate = |l: &Arc<Live>| {
            stale
                && l.pending.is_none()
                && Arc::strong_count(l) == 1
                && l.gpu.as_ref().is_some_and(|g| Arc::strong_count(g) == 1)
        };
        if let Some(live) = &self.shared {
            return if candidate(live) {
                self.shared.take()
            } else {
                Some(live.clone())
            };
        }
        let i = self
            .scoped
            .iter()
            .position(|e| e.as_ref().is_some_and(|(id, _)| *id == list))
            .or_else(|| self.scoped.iter().position(Option::is_some))?;
        let (_, live) = self.scoped[i].as_ref()?;
        if candidate(live) {
            self.scoped[i].take().map(|(_, live)| live)
        } else {
            Some(live.clone())
        }
    }
}

pub(super) fn chunked(
    list: u64,
    cache: &RwLock<LiveCache<Live>>,
    reserve: impl FnOnce(usize) -> Option<LiveGpu>,
) -> Arc<Live> {
    let current = BOTTOMS.load(Ordering::Acquire);
    if let Some(live) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(current, list)
    {
        return live;
    }
    let (at, chunks, mut previous) = {
        let guard = map_read();
        let at = BOTTOMS.load(Ordering::Acquire);
        let previous = {
            let mut cache = cache.write().unwrap_or_else(|e| e.into_inner());
            if let Some(live) = cache.get(at, list) {
                return live;
            }
            cache.previous(at, list)
        };
        let old = previous.as_ref().map_or(&[][..], |l| l.chunks.as_slice());
        (at, snapshot(guard.as_ref(), list, old), previous)
    };
    // No MAP or cache lock during allocation, upload, or old owner drops.
    let live = assemble(chunks, previous.as_mut(), reserve);
    publish_live(cache, list, at, live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::cpu_overhaul_tests::{structure, warp_buffer_of, warp_device};
    use crate::rt::{LiveSlab, Range, flat_snapshot, live_table_layout, take_stale_tables};
    use std::sync::atomic::AtomicU64;

    const PAD: u64 = 0x5555_5555_5555_5555;

    // A private CPU mapping with a nonzero slice offset and sentinel padding.
    // The test keeps its storage alive until after every GPU/snapshot handle.
    fn reserve(words: &mut [u64], entries: usize) -> Option<LiveGpu> {
        let (offset, total) = live_table_layout(entries * 2, entries);
        assert!(size_of_val(words) >= total as usize + 32);
        words.fill(PAD);
        let slab = Arc::new(LiveSlab {
            resource: None,
            data: words.as_mut_ptr().cast(),
            gpu: 0x1000,
            cap: size_of_val(words) as u64,
            bytes: None,
        });
        Some(LiveGpu {
            slab,
            table_gpu: 0x1010,
            offsets_gpu: 0x1010 + offset,
            entries,
        })
    }

    fn check_words(words: &[u64], table: &[u64], offsets: &[u32]) {
        let (at, total) = live_table_layout(table.len(), offsets.len());
        let i = 2 + (at / 8) as usize;
        assert_eq!(&words[..2], &[PAD; 2]);
        assert_eq!(words[2 + (total / 8) as usize], PAD);
        if table.is_empty() {
            assert_eq!(&words[2..4], &[0, 0]);
            assert_eq!(&words[i..i + 2], &[0, 0]);
        } else {
            assert_eq!(&words[2..2 + table.len()], table);
            for (j, &offset) in offsets.iter().enumerate() {
                assert_eq!((words[i + j / 2] >> (32 * (j % 2))) as u32, offset);
            }
        }
    }

    fn row(base: u64, start: usize, gpu: u64, unmoved: bool) -> ChunkRef {
        ChunkRef {
            base,
            generation: 1,
            start,
            unmoved,
            data: Arc::new(LiveChunk {
                scope: None,
                table: vec![base, gpu],
                offsets: vec![gpu as u32],
                pins: Arc::new(Pins::default()),
                awaited: Vec::new(),
            }),
        }
    }

    #[test]
    fn delta_upload_requires_exclusive_slice_and_unpatched_table() {
        let mut a = [PAD; 128];
        let mut b = [PAD; 128];
        let rows = |gpu| vec![row(1, 0, 100, true), row(MASK + 1, 1, gpu, false)];
        let mut old = assemble(rows(200), None, |n| reserve(&mut a, n));
        check_words(&a, &[1, 100, MASK + 1, 200], &[100, 200]);
        // Mark the untouched region in the private fixture. A full rewrite
        // would erase it. A newly allocated slice must ignore this marker.
        a[3] = PAD;
        let mut old = assemble(rows(300), Some(&mut old), |_| panic!("exclusive slice"));
        check_words(&a, &[1, PAD, MASK + 1, 300], &[100, 300]);
        let pin = old.gpu.as_ref().unwrap().clone();
        let frozen = a;
        let mut old = assemble(rows(400), Some(&mut old), |n| reserve(&mut b, n));
        assert_eq!(a, frozen, "a recording still owns the old GPU slice");
        check_words(&b, &[1, 100, MASK + 1, 400], &[100, 400]);
        drop(pin);
        let reader = old.clone();
        let frozen = b;
        let mut old = assemble(rows(500), Some(&mut old), |n| reserve(&mut a, n));
        assert_eq!(b, frozen, "a CPU reader can still record a list");
        check_words(&a, &[1, 100, MASK + 1, 500], &[100, 500]);
        drop(reader);
        Arc::get_mut(&mut old).unwrap().pending = Settlement::new(vec![Awaited {
            entry: 0,
            title: 1,
            build: 5,
            previous: 0,
        }]);
        let mut old = assemble(rows(600), Some(&mut old), |n| reserve(&mut b, n));
        check_words(&b, &[1, 100, MASK + 1, 600], &[100, 600]);
        let empty = assemble(Vec::new(), Some(&mut old), |n| reserve(&mut a, n));
        assert_eq!(empty.entries, 0);
        check_words(&a, &[], &[]);
    }

    #[test]
    fn stale_snapshot_and_late_publish_order_survive_generation_wrap() {
        let mut cache = LiveCache::new();
        cache.at = u64::MAX - 1;
        cache.put(u64::MAX, None, Arc::new(1));
        cache.put(0, None, Arc::new(2));
        cache.put(u64::MAX, None, Arc::new(3));
        assert_eq!(cache.get(0, 8).as_deref(), Some(&2));
        let cache = RwLock::new(cache);
        let prev = AtomicU64::new(u64::MAX);
        assert!(take_stale_tables(&cache, 1, &prev).is_none());
        assert!(take_stale_tables(&cache, 2, &prev).is_some());
    }

    fn check_snapshot(actual: &Live, expected: &Live) {
        assert_eq!(actual.list, expected.list);
        assert_eq!(actual.entries, expected.entries);
        assert_eq!(actual.table, expected.table);
        assert_eq!(actual.offsets, expected.offsets);
        let awaited = |l: &Live| {
            l.awaited()
                .iter()
                .map(|a| (a.entry, a.title, a.build, a.previous))
                .collect::<Vec<_>>()
        };
        assert_eq!(awaited(actual), awaited(expected));
        let ranges = |l: &Live| {
            l.holds
                .iter()
                .flat_map(|p| p.ranges.iter().map(Arc::as_ptr))
                .collect::<Vec<_>>()
        };
        assert_eq!(ranges(actual), ranges(expected));
        let resources = |l: &Live| {
            l.holds
                .iter()
                .flat_map(|p| p.buffers.iter().map(|r| r.as_raw()))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(resources(actual), resources(expected));
    }

    #[test]
    fn recordings_invalidate_the_right_list_and_bucket_through_reset_and_replay() {
        use crate::rt::{Recordings, gone, live_with, map};
        let _serial = crate::host::SUBMISSION_TEST.lock().unwrap();
        let Some(device) = warp_device() else {
            eprintln!("no WARP device: BLAS recording lifecycle check skipped");
            return;
        };
        let resource = warp_buffer_of(&device, 256).expect("WARP buffer");
        let cache = RwLock::new(LiveCache::new());
        let record = |name, list, gpu, top| {
            let mut recording = Recordings::default();
            let data = structure(&resource, gpu, top);
            recording.put(map().get_or_insert_with(Default::default), name, list, data);
            recording
        };
        let check = || {
            for list in [11, 12, 13, 14] {
                let read = || {
                    if crate::cpu_opts::rt_live_chunked() {
                        chunked(list, &cache, |_| None)
                    } else {
                        live_with(list, &cache, |_, _| None)
                    }
                };
                let actual = read();
                assert!(Arc::ptr_eq(&actual, &read()));
                check_snapshot(&actual, &flat_snapshot(list, map_read().as_ref()));
            }
        };
        let base = 0x7a5e_cc00_0000;
        let near = base + 256;
        let far = base + MASK + 1;
        let first = record(base, 11, 0x2000, false);
        let other = record(far, 12, 0x3000, false);
        check();
        // A foreign pending TLAS hides the first BLAS until cancellation.
        let top = record(base, 12, 0x4000, true);
        check();
        drop(top);
        check();
        let cancelled = record(near, 13, 0x5000, false);
        check();
        drop(cancelled);
        check();
        first.submit();
        other.submit();
        check();
        // The newer writer masks this pending replacement on its own list.
        // Cancelling the older one first must restore cross-list sharing.
        let hidden = record(base, 13, 0x7000, false);
        let masking = record(base, 13, 0x2000, false);
        check();
        drop(hidden);
        check();
        drop(masking);
        check();
        let replacement = record(base, 12, 0x6000, false);
        check();
        replacement.submit();
        first.submit(); // Replay of a superseded allocation cannot resurrect it.
        check();
        for name in [base, far] {
            let old = gone(map().as_mut().unwrap(), name);
            drop(old);
            check();
        }
    }

    #[test]
    fn one_change_in_30000_entries_clones_only_the_dirty_buckets_range_pins() {
        let _serial = crate::host::SUBMISSION_TEST.lock().unwrap();
        let Some(device) = warp_device() else {
            eprintln!("no WARP device: large BLAS ownership check skipped");
            return;
        };
        assert!(crate::rt::ranges().is_none());
        let resource = warp_buffer_of(&device, 256).expect("WARP buffer");
        // Sharing this fixture's range makes the number of per-entry
        // ownership operations observable without instrumenting the hot path.
        let range = Arc::new(Range {
            at: 64,
            len: 48,
            triangles: 1,
            array: false,
            span: None,
        });
        const PER_BUCKET: usize = 250;
        const BUCKETS: usize = 120;
        let mut map = Structures::default();
        let put = |map: &mut Structures, name, gpu| {
            let mut s = structure(&resource, gpu, false);
            s.range = Some(range.clone());
            let v = map.entries.entry(name).or_insert_with(Versions::new);
            let g = v.record_on(s, true, 1);
            v.submit(&g, false).unwrap();
            map.mark(name);
        };
        for i in 1..=BUCKETS as u64 {
            for j in 0..PER_BUCKET as u64 {
                let name = i * (MASK + 1) + j * 256;
                put(&mut map, name, name);
            }
        }
        let old = snapshot(Some(&map), 1, &[]);
        put(&mut map, 37 * (MASK + 1) + 512, 0x18000);
        let count = Arc::strong_count(&range);
        let refreshed = assemble(snapshot(Some(&map), 1, &old), None, |_| None);
        assert_eq!(Arc::strong_count(&range) - count, PER_BUCKET);
        assert_eq!(
            refreshed.chunks.iter().filter(|c| c.unmoved).count(),
            BUCKETS - 1
        );
        let count = Arc::strong_count(&range);
        let full = flat_snapshot(1, Some(&map));
        assert_eq!(Arc::strong_count(&range) - count, PER_BUCKET * BUCKETS);
        check_snapshot(&refreshed, &full);

        // Change every bucket together, then evict all but the final BLAS
        // in one. Old tables stay pinned while new storage shrinks.
        for i in 1..=BUCKETS as u64 {
            put(&mut map, i * (MASK + 1), i * 256);
        }
        let dense = assemble(snapshot(Some(&map), 1, &refreshed.chunks), None, |_| None);
        assert!(dense.chunks.iter().all(|c| !c.unmoved));
        check_snapshot(&dense, &flat_snapshot(1, Some(&map)));
        for j in 0..PER_BUCKET as u64 - 1 {
            map.remove(&(MASK + 1 + j * 256)).unwrap();
        }
        let sparse = assemble(snapshot(Some(&map), 1, &dense.chunks), None, |_| None);
        check_snapshot(&sparse, &flat_snapshot(1, Some(&map)));
        let one = &sparse.chunks[0].data;
        assert_eq!(one.offsets.len(), 1);
        assert!(one.table.capacity() <= 4 && one.offsets.capacity() <= 4);
        assert!(one.pins.ranges.capacity() <= 4);
        assert_eq!(dense.chunks[0].data.offsets.len(), PER_BUCKET);
        check_snapshot(&refreshed, &full);
    }

    #[test]
    fn incremental_blas_matches_flat_walk_and_upload_across_1024_mutations() {
        let _serial = crate::host::SUBMISSION_TEST.lock().unwrap();
        let Some(device) = warp_device() else {
            eprintln!("no WARP device: incremental BLAS resource check skipped");
            return;
        };
        assert!(crate::rt::ranges().is_none());
        let resources = [(); 2].map(|_| warp_buffer_of(&device, 256).expect("WARP buffer"));
        let mut map = Structures {
            serial: u64::MAX - 2,
            ..Default::default()
        };
        let mut memory = [[PAD; 1024]; 2];
        let mut slot = 0;
        let mut old: Option<Arc<Live>> = None;
        let mut seed = 0xc2ab_b853_5161_918du64;
        let mut reuse = 0;
        for i in 0..1024 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let list = (seed >> 32) % 3;
            let name = match (seed >> 48) % 64 {
                0 => u64::MAX,
                1 => MASK,
                2 => MASK + 1,
                n => (n / 4) * (MASK + 1) + 256 * (1 + n % 4),
            };
            let action = seed % 8;
            if action == 0 {
                map.remove(&name);
            } else {
                let version = map.entries.entry(name).or_insert_with(Versions::new);
                if action <= 2
                    && let Some(pending) = version.pending.last().cloned()
                {
                    if action == 1 {
                        version.take_pending(&pending);
                    } else {
                        version.submit(&pending, false).unwrap();
                    }
                } else {
                    let top = (seed >> 24).is_multiple_of(5);
                    let mut s =
                        structure(&resources[(seed >> 63) as usize], 0x10000 + i * 256, top);
                    if !top && seed & 8 != 0 {
                        s.range = Some(Arc::new(Range {
                            at: 64 * i,
                            len: 48,
                            triangles: 1,
                            array: false,
                            span: None,
                        }));
                    }
                    let g = version.record_on(s, true, (seed >> 35) % 3);
                    if action >= 5 {
                        version.submit(&g, false).unwrap();
                    }
                }
                if version.latest().is_none() {
                    map.remove(&name);
                } else {
                    map.mark(name);
                }
            }
            let expect = flat_snapshot(list, Some(&map));
            let prior = old.as_ref().map_or(&[][..], |l| l.chunks.as_slice());
            let fallback = assemble(snapshot(Some(&map), list, prior), None, |_| None);
            check_snapshot(&fallback, &expect);
            let chunks = snapshot(Some(&map), list, prior);
            reuse += chunks.iter().filter(|c| c.unmoved).count();
            old = Some(assemble(chunks, old.as_mut(), |n| {
                slot ^= 1;
                reserve(&mut memory[slot], n)
            }));
            check_words(&memory[slot], &expect.table, &expect.offsets);
        }
        assert!(reuse > 1_000);
        assert!(map.serial < 1_024, "bucket generations crossed u64::MAX");
        while let Some(name) = map.keys().next().copied() {
            map.remove(&name);
        }
        assert!(map.revisions.is_empty());
        assert!(snapshot(Some(&map), 0, &old.unwrap().chunks).is_empty());
        eprintln!("1024 BLAS mutations, {reuse} unmoved clean buckets reused");
    }
}
