//! Retail math import. Adapted from REA, LarpCeption 35bfab6aa.
//! Require the original import, its mapped thunk and the current host binding.

use larp_loader::{ImportResolver, LoadedImage, Provenance, Resolution};
use larp_pe::{ImportModule, ImportSymbol};

#[cfg(test)]
mod tests;

const DLL: &str = "api-ms-win-crt-math-l1-1-0.dll";
const IAT: u32 = 0x0679_4710;
const THUNK: usize = 0x05f4_0840;
const JMP: [u8; 6] = [0xff, 0x25, 0xca, 0x3e, 0x85, 0];

/// The PE parser preserves both normal and delay imports before preparation.
/// Reject aliases of the slot, duplicate symbols, ordinals and prior hooks.
fn verified_slot(
    imports: &[ImportModule],
    delay: &[ImportModule],
    thunk: &[u8],
    resolver: &dyn ImportResolver,
    bound: usize,
) -> bool {
    if thunk != JMP || bound == 0 {
        return false;
    }
    let mut found = None;
    for (modules, deferred) in [(imports, false), (delay, true)] {
        for m in modules {
            for e in &m.entries {
                let named = matches!(&e.symbol, ImportSymbol::Name {name, ..} if name == "tanf");
                // Reject even a malformed, unaligned pointer that aliases
                // part of the slot. Other imports must be disjoint.
                if !named && e.iat_slot_rva.abs_diff(IAT) >= size_of::<usize>() as u32 {
                    continue;
                }
                if deferred
                    || !named
                    || e.iat_slot_rva != IAT
                    || !m.dll.eq_ignore_ascii_case(DLL)
                    || found.is_some()
                {
                    return false;
                }
                found = Some(&e.symbol);
            }
        }
    }
    let Some(symbol) = found else { return false };
    let expected = Resolution::Found {
        address: bound,
        provenance: Provenance::Host,
    };
    resolver.resolve(DLL, symbol) == expected
        && resolver.resolve("ucrtbase.dll", symbol) == expected
}

/// # Safety
/// The verified image has been bound. No title thread is running yet.
pub(super) unsafe fn install(loaded: &LoadedImage, resolver: &dyn ImportResolver) -> bool {
    let info = loaded.info();
    let image = super::Image {
        base: loaded.base(),
        len: info.size_of_image as usize,
    };
    let Some(thunk) = image.bytes(THUNK, JMP.len()) else {
        return false;
    };
    // SAFETY: the retail IAT is mapped and readable. The loader checks the
    // slot's bounds, alignment and section before touching it.
    let Ok(bound) = (unsafe { loaded.read_pointer(IAT) }) else {
        return false;
    };
    if !verified_slot(&info.imports, &info.delay_imports, thunk, resolver, bound) {
        super::skipped(IAT as usize);
        return false;
    }
    // SAFETY: still pre-entry. Only this validated, single f32 C ABI slot.
    if let Err(error) = unsafe { loaded.write_pointer(IAT, selected() as *const () as usize) } {
        tracing::warn!(%error, "tanf IAT write failed");
        return false;
    }
    true
}

/// Choose the host math entry once, never on the title's hot path. The
/// shader translator and its floating-point rules are independent of this.
fn selected() -> unsafe extern "C" fn(f32) -> f32 {
    if std::is_x86_feature_detected!("fma") && std::is_x86_feature_detected!("sse4.1") {
        fast_tanf_fma
    } else {
        fast_tanf
    }
}

extern "C" fn fast_tanf(x: f32) -> f32 {
    evaluate::<false>(x)
}

/// # Safety
/// Only installed on a host that supports both FMA and SSE4.1.
#[target_feature(enable = "sse4.1,fma")]
unsafe extern "C" fn fast_tanf_fma(x: f32) -> f32 {
    evaluate::<true>(x)
}

/// Reduce by the nearest multiple of pi/2 using Cody-Waite, then evaluate
/// a [7/6] minimax rational in f64. The high part has 33 significant bits,
/// so its product with the at-most-20-bit integer quadrant is exact.
#[inline(always)]
fn evaluate<const FMA: bool>(x: f32) -> f32 {
    let magnitude = x.to_bits() & 0x7fff_ffff;
    if magnitude <= 0x3980_0000 {
        // 2^-12, tan(x) rounds to x, including -0
        return x;
    }
    let x = f64::from(x);
    if magnitude > 1_048_576f32.to_bits() {
        // also infinities and NaNs
        return x.tan() as f32;
    }
    if magnitude <= std::f32::consts::FRAC_PI_4.to_bits() {
        let (num, den) = rational::<FMA>(x);
        return (num / den) as f32;
    }
    const HI: f64 = 1.570_796_326_734_125_6;
    const LO: f64 = 6.077_100_506_506_192e-11;
    let scaled = x * std::f64::consts::FRAC_2_PI;
    let k = if FMA {
        scaled.round_ties_even()
    } else {
        f64::from((scaled + 0.5f64.copysign(x)) as i32)
    };
    let r = (x - k * HI) - k * LO;
    let (num, den) = rational::<FMA>(r);
    // Select tan(r) or -cot(r) before a single division. A parity branch
    // is hard to predict for unrelated angles. Both operands stay in f64.
    let odd = 0u64.wrapping_sub((k as i32 & 1) as u64);
    let top = f64::from_bits((num.to_bits() & !odd) | ((-den).to_bits() & odd));
    let bottom = f64::from_bits((den.to_bits() & !odd) | (num.to_bits() & odd));
    (top / bottom) as f32
}

/// Relative-error Remez fit for tan(sqrt(z))/sqrt(z) on [0, (pi/4)^2].
/// Solve P3(z) = (1 +/- error) * Q3(z) * f(z) at eight alternating
/// extrema in extended precision, then scale P3's leading term to -1.
/// The two constant terms round to adjacent doubles. Keep both.
#[inline(always)]
fn rational<const FMA: bool>(r: f64) -> (f64, f64) {
    let z = r * r;
    let step = |a: f64, b: f64| if FMA { a.mul_add(z, b) } else { a * z + b };
    let p = step(374.940_568_638_523 - z, -17_141.867_217_307_94);
    let q = step(-27.853_850_482_995_98, 3_119.453_849_598_8);
    let num = r * step(p, 133_624.910_615_982_72);
    let den = step(step(q, -61_683.504_089_301_794), 133_624.910_615_982_7);
    (num, den)
}
