//! Selected ports from larpalpatin/LarpCeption (03f47e32d, a52133514)
//! and larpcity, GPL-3.0-or-later. All image checks and detours live in
//! the runner's rage_opt module. No allocation or logging across the ABI.

pub mod lookup;
pub mod sync;

#[cfg(test)]
fn six(work: impl Fn(usize) + Sync) {
    let start = std::sync::Barrier::new(6);
    std::thread::scope(|s| {
        for i in 0..6 {
            let (b, f) = (&start, &work);
            s.spawn(move || {
                b.wait();
                f(i)
            });
        }
    });
}

#[cfg(test)]
fn measure(name: &str, mut work: impl FnMut(bool)) {
    let mut times = [Vec::new(), Vec::new()];
    for round in 0..=if cfg!(debug_assertions) { 1 } else { 7 } {
        for i in [round % 2, 1 - round % 2] {
            let now = std::time::Instant::now();
            work(i == 1);
            if round != 0 {
                times[i].push(now.elapsed().as_micros())
            }
        }
    }
    for row in &mut times {
        row.sort_unstable()
    }
    eprintln!("{name} 6T us =0 {:?} =1 {:?}", times[0], times[1]);
}
