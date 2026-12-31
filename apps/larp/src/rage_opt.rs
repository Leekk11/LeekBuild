//! Retail 1.0.2.1 CPU work from larpalpatin/LarpCeption and larpcity
//! (GPL-3.0-or-later). Install before the V13 hooks and spawn_main. Match original
//! BLAKE3, mapped code fingerprints and exact displaced instructions.
//! Never derive an expected signature from the live bytes being patched.

mod cas;
mod pso;
mod tanf;

use larp_recomp::{lookup, sync};
use std::sync::atomic::{AtomicUsize, Ordering};

pub use pso::begin_frame;

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

fn enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}
fn on(key: &str) -> bool {
    let v = std::env::var_os(key);
    enabled(v.as_ref().map(|x| x.to_str().unwrap_or_default()))
}

#[derive(Clone, Copy)]
struct Site {
    rva: usize,
    entry: &'static [u8],
    // Also check the body and inlined callees. For the lock the hash
    // starts after the separate loader-specific TLS instruction.
    body: (usize, usize, &'static str),
}

const PSO: Site = Site {
    rva: 0xb5a5d0,
    entry: &[
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec,
        0x58,
    ],
    body: (
        0xb5a5d0,
        0xb5adb4,
        "b656c5f806d5c72dc5af70fba4ac6c5824d2287410730473d99ff915ed0c8b7f",
    ),
};
const SCAN: Site = Site {
    rva: 0x4da9ec0,
    entry: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xce],
    body: (
        0x4da9ec0,
        0x4da9f41,
        "c33ede82c98a33d58b76bac2e10b0b4723ccc402202578db4e159015e235ac71",
    ),
};
const LOCK: Site = Site {
    rva: 0x4b40,
    entry: &[
        0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x69, 0x1c,
        0x48, 0x8b, 0x19,
    ],
    body: (
        0x4b5b,
        0x4c09,
        "bda8df84b0c6952f472fc7d2998696434d4b669db41efdfbd0165308f373aa9c",
    ),
};
const POP: Site = Site {
    rva: 0x4d9d9f0,
    entry: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48, 0x63, 0x79, 0x18, 0x48, 0x85, 0xff,
    ],
    body: (
        0x4d9d9f0,
        0x4d9daa1,
        "5fd5946abf7dbcfac8fa8852f32a30c7d95d1f8e935c24c7063a1118203da160",
    ),
};
const MARK: Site = Site {
    rva: 0x4d9ed60,
    entry: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x89, 0xd6, 0x89, 0xcf, 0xe8, 0x30, 0x00, 0x00,
        0x00,
    ],
    body: (
        0x4d9ed60,
        0x4d9ee4d,
        "272f819ec12a27ae39abf6bab6c5350e909a8d4263cbcc596f74cb13014ff2d5",
    ),
};
const LOOKUP: Site = Site {
    rva: 0x1d7580,
    entry: &[
        0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x66, 0x85, 0xd2,
    ],
    body: (
        0x1d7580,
        0x1d75de,
        "770e6ec8d67f839dfb1905483d1a011d4e77673dc392eb389eb0c5008d843734",
    ),
};

const LOOKUP_HELPERS: (usize, usize, &str) = (
    0x4f42210,
    0x4f4227e,
    "2a4a04b362814e518e3b20c141539ae86e6a28b7252b4d3278c3561eb58bb28a",
);
const DIV_BODY: (usize, usize, &str) = (
    0x4d9f200,
    0x4d9f3d7,
    "4cc88223bb552b902695794430bb343f9438b350ea890e8ee07615388c5b305b",
);
const DIV_RVA: usize = 0x04d9_f2c9;
const DIV_BYTES: &[u8] = &[
    0xe8, 0xf2, 0x00, 0x00, 0x00, 0x89, 0xc1, 0x49, 0xb8, 0x27, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x00, 0x4c, 0x89, 0xf0, 0x31, 0xd2, 0xc1, 0xe9, 0x03, 0x4c, 0x89, 0x44, 0x24, 0x20, 0xc7, 0x44,
    0x24, 0x28, 0x88, 0x16, 0x00, 0x00, 0x48, 0xc7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x00, 0x00, 0x48,
    0xf7, 0xf1,
];
const SETUP: usize = 0x04e8_aa10;
const CALLBACK: usize = 0x04da_9f50;
const INIT: usize = 0x010d_65a0;
const WAIT: usize = 0x00a7_c330;
const HELPERS: &[(usize, &[u8])] = &[
    (
        SETUP,
        &[
            0x48, 0x8d, 0x41, 0x40, 0x4c, 0x8d, 0x91, 0xc0, 0x39, 0x00, 0x00,
        ],
    ),
    (
        CALLBACK,
        &[0x48, 0x89, 0xd0, 0x48, 0x2b, 0x05, 0x5e, 0x52, 0x83, 0x02],
    ),
    (INIT, &[0x48, 0xff, 0x25, 0x11, 0xcf, 0x6b, 0x05]),
    (WAIT, &[0xe9, 0x0b, 0x00, 0x00, 0x00]),
];

struct Image {
    base: usize,
    len: usize,
}
impl Image {
    // SAFETY: constructed only for the mapped retail image or a test buffer.
    // No references are kept over a code write.
    fn bytes(&self, rva: usize, n: usize) -> Option<&[u8]> {
        if rva.checked_add(n)? > self.len {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts((self.base + rva) as *const u8, n) })
    }
    fn matches(&self, rva: usize, old: &[u8]) -> bool {
        self.bytes(rva, old.len()) == Some(old)
    }
    fn body(&self, (start, end, sum): (usize, usize, &str)) -> bool {
        self.bytes(start, end - start)
            .is_some_and(|b| blake3::hash(b).to_hex().as_str() == sum)
    }
    fn check(&self, site: Site) -> bool {
        self.matches(site.rva, site.entry) && self.body(site.body)
    }
    fn replace(&self, site: Site, entry: usize, ready: bool) -> bool {
        if !ready || !self.check(site) {
            skipped(site.rva);
            return false;
        }
        // SAFETY: verified whole instructions and matching Win64 ABI.
        report(site.rva, unsafe {
            larp_loader::replace(self.base + site.rva, site.entry, entry)
        })
    }
    fn patch(&self, rva: usize, old: &[u8], new: &[u8]) -> bool {
        if !self.matches(rva, old) {
            skipped(rva);
            return false;
        }
        // SAFETY: whole checked instructions in the unstarted image.
        report(rva, unsafe {
            larp_loader::patch(self.base + rva, old, new)
        })
    }
}
fn skipped(rva: usize) {
    tracing::warn!(
        rva = format_args!("{rva:#x}"),
        "RAGE CPU patch skipped (bytes or prerequisite mismatch)"
    );
}
fn report(rva: usize, result: Result<(), larp_loader::DetourError>) -> bool {
    match &result {
        Ok(()) => tracing::debug!(rva = format_args!("{rva:#x}"), "RAGE CPU patch installed"),
        Err(e) => tracing::warn!(
            rva = format_args!("{rva:#x}"),
            "RAGE CPU patch skipped: {e}"
        ),
    }
    result.is_ok()
}

fn div_replacement() -> Vec<u8> {
    // R14 comes from R9, with no u32 narrowing. Shift RAX before the
    // stores, keeping XOR EDX,EDX. No consumer of the original remainder.
    let mut out = DIV_BYTES.to_vec();
    cas::fill_nops(&mut out[..7]); // call + mov ecx,eax
    out[0x11..0x19].copy_from_slice(&[0x4c, 0x89, 0xf0, 0x48, 0xc1, 0xe8, 2, 0x90]); // mov rax,r14; shr rax,2
    out[0x2f..].copy_from_slice(&[0x31, 0xd2, 0x90]); // xor edx,edx; nop
    out
}

static BASE: AtomicUsize = AtomicUsize::new(0);

fn verified(hash: &str, base: usize, len: usize) -> bool {
    hash == RETAIL && base != 0 && base.checked_add(len).is_some() && len >= 0x09dd_6f42
}

#[derive(Default)]
struct Installed {
    pso: bool,
    cas: usize,
    div4: bool,
    scan: bool,
    lookup: bool,
    critical: bool,
    mpmc: bool,
    streaming: bool,
    fast_tanf: bool,
}

impl Installed {
    fn summary(&self) -> (usize, String) {
        let patches = [
            ("pso", self.pso),
            ("cas", self.cas == cas::SITES.len()),
            ("div4", self.div4),
            ("scan", self.scan),
            ("lookup", self.lookup),
            ("critical", self.critical),
            ("mpmc", self.mpmc),
            ("streaming", self.streaming),
            ("fast_tanf", self.fast_tanf),
        ];
        let skipped: Vec<_> = patches
            .iter()
            .filter_map(|&(name, ok)| (!ok).then_some(name))
            .collect();
        (
            patches.len() - skipped.len(),
            if skipped.is_empty() {
                "none".into()
            } else {
                skipped.join(",")
            },
        )
    }
}

/// # Safety
/// The original hash identifies this complete mapped image. Called once,
/// after TLS redirection and previous hooks, before any title thread runs.
pub unsafe fn install(
    hash: &str,
    loaded: &larp_loader::LoadedImage,
    resolver: &dyn larp_loader::ImportResolver,
) {
    let image = Image {
        base: loaded.base(),
        len: loaded.info().size_of_image as usize,
    };
    install_checked(hash, image, || {
        // SAFETY: the verified, bound image is still single-owner.
        unsafe { tanf::install(loaded, resolver) }
    });
}

fn install_checked(hash: &str, image: Image, install_tanf: impl FnOnce() -> bool) {
    let mut done = Installed::default();
    if verified(hash, image.base, image.len) {
        install_verified(image, &mut done);
        done.fast_tanf = on("LARP_FAST_TANF") && install_tanf();
    } else {
        tracing::warn!("RAGE CPU patches skipped (unverified image)");
    }
    let (count, skipped) = done.summary();
    tracing::info!(
        "rage_opt: {count}/9 installed, skipped={skipped}, CAS={}/{}, fast_tanf={}",
        done.cas,
        cas::SITES.len(),
        done.fast_tanf
    );
}

fn install_verified(image: Image, done: &mut Installed) {
    let base = image.base;
    BASE.store(base, Ordering::Release);
    if on("LARP_PSO_CACHE") {
        done.pso = pso::install(&image);
    }
    if on("LARP_CAS_TO_LOCK_ADD") {
        done.cas = cas::install(&image);
    }
    if on("LARP_DIV4_PATCH") {
        if image.body(DIV_BODY) && image.matches(0x061e_d650, &32u32.to_le_bytes()) {
            done.div4 = image.patch(DIV_RVA, DIV_BYTES, &div_replacement());
        } else {
            skipped(DIV_RVA)
        }
    }
    let avx2 = is_x86_feature_detected!("avx2");
    if on("LARP_FAST_SCAN_4DA9EC0") {
        done.scan = image.replace(
            SCAN,
            hook_scan_4da9ec0 as *const () as usize,
            avx2 && HELPERS[..2].iter().all(|&(p, b)| image.matches(p, b)),
        );
    }
    if !on("LARP_RECOMP") {
        return;
    }
    if on("LARP_RECOMP_LOOKUP") {
        done.lookup = image.replace(
            LOOKUP,
            lookup::shader_param as *const () as usize,
            avx2 && image.body(LOOKUP_HELPERS),
        );
    }
    if !on("LARP_RECOMP_SYNC") {
        return;
    }
    if on("LARP_RECOMP_CRITICAL") {
        let tls = LOCK.rva + LOCK.entry.len();
        if let Some(idx) = larp_loader::title_tls_index()
            && let Some(load) = larp_loader::title_rax_load(base + tls)
            && image.matches(tls, &load)
            && HELPERS[2..].iter().all(|&(p, b)| image.matches(p, b))
        {
            // SAFETY: verified helper entries and actual title TLS slot.
            unsafe { sync::bind_lock(idx, base + INIT, base + WAIT) };
            done.critical = image.replace(
                LOCK,
                sync::critical_section_lock as *const () as usize,
                true,
            );
        } else {
            skipped(LOCK.rva)
        }
    }
    if on("LARP_RECOMP_MPMC") {
        done.mpmc = image.replace(POP, sync::mpmc_priority_pop as *const () as usize, true);
    }
    if on("LARP_RECOMP_STREAMING") {
        // SAFETY: retail manager slot, checked again by the code fingerprint.
        unsafe { sync::bind_streaming(base + 0x0764_b240) };
        done.streaming = image.replace(MARK, sync::mark_streaming_bit as *const () as usize, true);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_sparse_qwords_avx2(gctx: *mut u8, cb: unsafe extern "system" fn(*mut u8, usize)) {
    use std::arch::x86_64::*;
    // Exact byte range `[0xdb40 .. 0x12180)` = 17,984 bytes = 2,248 qwords.
    // 17,984 = 140 * 128 + 64 (140 full 128B chunks + 2 final 32B chunks).
    let mut ptr = unsafe { gctx.add(0xdb40) as *mut usize };
    let end128 = unsafe { gctx.add(0xdb40 + 140 * 128) as *mut usize };
    while ptr < end128 {
        let v0 = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(ptr.add(4) as *const __m256i) };
        let v2 = unsafe { _mm256_loadu_si256(ptr.add(8) as *const __m256i) };
        let v3 = unsafe { _mm256_loadu_si256(ptr.add(12) as *const __m256i) };
        let any = _mm256_or_si256(_mm256_or_si256(v0, v1), _mm256_or_si256(v2, v3));
        if _mm256_testz_si256(any, any) == 0 {
            for k in 0..16usize {
                let slot = unsafe { ptr.add(k) };
                let val = unsafe { slot.read() };
                if val != 0 {
                    unsafe {
                        cb(gctx, val);
                        slot.write(0);
                    }
                }
            }
        }
        ptr = unsafe { ptr.add(16) };
    }
    // Final 64 bytes = 8 qwords (`0x12140..0x12180`).
    let v0 = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
    let v1 = unsafe { _mm256_loadu_si256(ptr.add(4) as *const __m256i) };
    let any = _mm256_or_si256(v0, v1);
    if _mm256_testz_si256(any, any) == 0 {
        for k in 0..8usize {
            let slot = unsafe { ptr.add(k) };
            let val = unsafe { slot.read() };
            if val != 0 {
                unsafe {
                    cb(gctx, val);
                    slot.write(0);
                }
            }
        }
    }
}

unsafe extern "system" fn hook_scan_4da9ec0(gctx: *mut u8) {
    let base = BASE.load(Ordering::Acquire);
    let setup: unsafe extern "system" fn(*mut u8) = unsafe { std::mem::transmute(base + SETUP) };
    let cb: unsafe extern "system" fn(*mut u8, usize) =
        unsafe { std::mem::transmute(base + CALLBACK) };
    unsafe {
        setup(gctx);
        #[cfg(target_arch = "x86_64")]
        scan_sparse_qwords_avx2(gctx, cb);
    }
}

#[cfg(test)]
mod tests;
