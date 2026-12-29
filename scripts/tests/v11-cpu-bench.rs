//! Optimized CPU-only harness. Includes the production algorithms verbatim.
//! No D3D12 work or game; times describe these workloads, never frame FPS.
use std::hint::black_box;
use std::sync::{Arc, Barrier, OnceLock};
use std::time::{Duration, Instant};

mod descriptor { pub mod stage { include!(concat!(env!("V11_BENCH_WORK"), "/key.rs")); } }
include!(concat!(env!("V11_BENCH_WORK"), "/support.rs"));
mod host { pub(crate) type FastMap<K, V> = crate::FastMap<K, V>; }
mod perf_flags {
    pub(crate) fn env_default_on(name: &str, _: &str) -> bool {
        !std::env::var(name).ok().as_deref().map(str::trim).is_some_and(|v|
            ["0", "off", "false", "no"].iter().any(|s| v.eq_ignore_ascii_case(s)))
    }
}
#[path = "../../crates/larp-gpu/src/draw/host_views.rs"]
mod host_views;
#[path = "../../crates/larp-gpu/src/resource/read_registry.rs"]
mod read_registry;
#[path = "../../crates/larp-gpu/src/host/refresh_index.rs"]
mod refresh_index;
include!(concat!(env!("V11_BENCH_WORK"), "/touch.rs"));

fn frame_count(kind: &str) -> usize {
    match kind {
        "registry" => 32,
        "arc_borrow_surrogate" | "host_views" => 64,
        _ => 256,
    }
}

fn view(i: usize, raw: bool) -> host_views::HostViewKey {
    if raw {
        host_views::HostViewKey::Raw { heap: 0x1000, resource: 0x2000, offset: i as u64 * 256, len: 256, write_shadow: true }
    } else {
        host_views::HostViewKey::View { heap: 0x1000, resource: 0x10000 + i * 64, desc: Some([i as u32; 10]) }
    }
}

fn sample(kind: &str, threads: usize, draws: usize, on: bool) -> (Duration, u64) {
    let frames = frame_count(kind);
    let registry = Arc::new(read_registry::ReadRegistry::new(
        (0..256u64).map(|i| (i * 65536, [i; 8])).collect::<std::collections::BTreeMap<_, _>>(), on,
    ));
    // Arc-only surrogate for the refcount portion of hosted/typed_view_key.
    // Actual cold/warm ID3D12Resource identity is separately checked on WARP.
    let made = Arc::new((0..256).map(|i| {
        let cell = OnceLock::new();
        cell.set((Arc::new([7u64; 8]), (i % 16 == 0).then(|| Arc::new([11u64; 8])))).unwrap();
        cell
    }).collect::<Vec<_>>());
    let gate = Arc::new(Barrier::new(threads + 1));
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for lane in 0..threads {
            let (gate, registry, made) = (gate.clone(), registry.clone(), made.clone());
            let first = draws * lane / threads;
            let last = draws * (lane + 1) / threads;
            workers.push(scope.spawn(move || {
                let mut views = host_views::HostViews::new(on);
                let keys: Vec<_> = (first..last).map(|d| std::array::from_fn::<_, 8, _>(|j|
                    if j < 6 { view((d / 8 % 24) * 6 + j, false) } else { view(d * 2 + j - 6, true) }
                )).collect();
                let mut refresh = refresh_index::RefreshIndex::new(on);
                let mut items = Vec::new();
                gate.wait(); // All allocations and source keys ready.
                gate.wait(); // Start measured work.
                let mut sum = 0u64;
                for _ in 0..frames {
                    match kind {
                        "registry" => for d in first..last {
                            for j in 0..8 {
                                let key = black_box(((d / 8 + j * 17) % 256) as u64 * 65536);
                                let table = registry.read();
                                let desc = table.get(&key).unwrap();
                                sum = sum.wrapping_add(black_box(desc[0] ^ desc[7] ^ key));
                            }
                        },
                        "arc_borrow_surrogate" => for d in first..last {
                            for j in 0..8 {
                                // Two shared scene textures, six material textures;
                                // only 1/16 have a lazy depth twin.
                                let i = if j < 2 { j } else { (d / 8 % 24) * 6 + j };
                                let tuple = black_box(made[i].get().unwrap());
                                if on { sum += black_box(tuple.0[0]); } else {
                                    let (host, twin) = (tuple.0.clone(), tuple.1.clone());
                                    sum += black_box(host[0]);
                                    black_box(&twin);
                                }
                            }
                        },
                        "host_views" => {
                            views.clear();
                            for key in keys.iter().flatten() {
                                let slot = match views.slot(black_box(key)) {
                                    Some(slot) => slot,
                                    None => {
                                        let slot = views.len() as u32;
                                        views.insert(*key, slot);
                                        slot
                                    }
                                };
                                sum += black_box(slot as u64);
                            }
                        },
                        "refresh_index" => {
                            refresh.clear(); items.clear();
                            for d in first..last {
                                for j in 0..8 {
                                    let key = if j < 4 { 0x10000 + j * 1024 } else { 0x80000 + (d / 8 % 128) * 512 + j * 64 };
                                    let at = refresh.entry(black_box(key), || { items.push(key); items.len() - 1 });
                                    sum = sum.wrapping_add(black_box(items[at]) as u64);
                                }
                                if d % 256 == 255 { refresh.clear(); items.clear(); }
                            }
                        },
                        "touch_ranges" => {
                            let mut ranges: Vec<_> = (0..32).map(|_| TouchRanges::One((0, 1))).collect();
                            for d in first..last {
                                let resource = d / 4 % 32;
                                let from = (d / 128 % 16) * 4096 + d % 4 * 256;
                                ranges[resource].push_with(black_box((from, from + 256)), on);
                            }
                            for r in &mut ranges {
                                r.join();
                                sum += r.iter().map(|&(a, b)| (b - a) as u64).sum::<u64>();
                            }
                        },
                        _ => unreachable!(),
                    }
                }
                gate.wait();
                sum
            }));
        }
        gate.wait();
        let start = Instant::now();
        gate.wait();
        gate.wait();
        let elapsed = start.elapsed();
        let sum = workers.into_iter().map(|w| w.join().unwrap()).fold(0u64, u64::wrapping_add);
        (elapsed, black_box(sum))
    })
}

fn main() {
    println!("workload,threads,draws_per_frame,frames,sample,control_us,candidate_us");
    for kind in ["registry", "arc_borrow_surrogate", "host_views", "refresh_index", "touch_ranges"] {
        for threads in [1, 6] {
            for draws in [8192, 16384] {
                let frames = frame_count(kind);
                let mut checksum = None;
                for run in 0..9 {
                    let mut pair = [Duration::ZERO; 2];
                    for on in if run % 2 == 0 { [false, true] } else { [true, false] } {
                        let (time, sum) = sample(kind, threads, draws, on);
                        if let Some(expected) = checksum { assert_eq!(sum, expected, "{kind}, {threads}, {draws}"); }
                        checksum = Some(sum);
                        pair[usize::from(on)] = time;
                    }
                    if run >= 2 {
                        println!("{kind},{threads},{draws},{frames},{},{:.3},{:.3}", run - 1, pair[0].as_secs_f64()*1e6, pair[1].as_secs_f64()*1e6);
                    }
                }
            }
        }
    }
}
