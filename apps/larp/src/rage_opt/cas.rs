//! Fixed retail allowlist instead of scanning for arbitrary cmpxchg loops.
//! Entries identify LEA, the memory base, the sign and the LEA destination.
//! Keep even the preceding load/NOP intact (potential alternate entry).
use super::{Image, skipped};
pub(super) const SITES: &[(usize, u8, bool, bool)] = &[
    (0x00056aba, 5, true, false),
    (0x00056ae0, 5, false, false),
    (0x00093323, 6, true, false),
    (0x000943c7, 15, true, true),
    (0x000943eb, 15, false, false),
    (0x000bfb42, 3, true, false),
    (0x000bfb66, 3, false, false),
    (0x000bfc3f, 3, true, false),
    (0x000bfc63, 3, false, false),
    (0x000bfd16, 3, true, false),
    (0x000bfd3a, 3, false, false),
    (0x00139b5b, 7, false, false),
    (0x0013e3a1, 12, true, true),
    (0x0013e3c7, 12, false, false),
    (0x001406b0, 7, false, false),
    (0x002747e5, 5, true, false),
    (0x0027480b, 5, false, false),
    (0x0248cb28, 13, true, false),
    (0x0248cb50, 13, false, false),
    (0x0248cc78, 13, true, false),
    (0x0248cca0, 13, false, false),
    (0x0248cd77, 14, true, true),
    (0x0248cd9b, 14, false, false),
    (0x0248ce95, 5, true, false),
    (0x0248cebb, 5, false, false),
    (0x0248d093, 13, true, false),
    (0x0248d0bb, 13, false, false),
    (0x0248d23c, 12, true, false),
    (0x0248d264, 12, false, false),
    (0x0248d3e3, 13, true, false),
    (0x0248d40b, 13, false, false),
    (0x0248d58c, 12, true, false),
    (0x0248d5b4, 12, false, false),
    (0x02490e46, 6, false, false),
    (0x02490e9f, 6, true, false),
    (0x024921c9, 6, true, false),
    (0x024921df, 6, false, false),
    (0x0325b229, 6, true, false),
    (0x04e33ea0, 13, true, false),
    (0x04e33ed0, 13, false, false),
    (0x0555e6b0, 14, true, false),
    (0x0555e6e0, 14, false, false),
    (0x0555e890, 12, true, false),
    (0x0555e8c0, 12, false, false),
];

// Reconstruct all six original instructions independently of mapped bytes.
pub(super) fn code((rva, reg, positive, r8): (usize, u8, bool, bool)) -> (Vec<u8>, Vec<u8>) {
    let delta: i32 = if positive { 0x4000000 } else { -0x4000000 };
    let mut old = if r8 {
        vec![0x44, 0x8d, 0x81]
    } else {
        vec![0x8d, 0x91]
    };
    old.extend(delta.to_le_bytes());
    old.extend([0x89, 0xc8, 0xf0]);
    if reg >= 8 || r8 {
        old.push(0x40 | u8::from(reg >= 8) | (u8::from(r8) << 2));
    }
    old.extend([0x0f, 0xb1]);
    let low = reg & 7;
    let src = if r8 { 0 } else { 0x10 };
    match low {
        4 => old.extend([src | 4, 0x24]),
        5 => old.extend([src | 0x45, 0]),
        _ => old.push(src | low),
    }
    old.extend([0x39, 0xc1, 0x89, 0xc1, 0x75]);
    old.push(0u8.wrapping_sub(old.len() as u8 + 1));
    // These two RSI increments exit directly through an epilogue. Preserve
    // the old EAX return value with one LOCK XADD instead of assuming void.
    let mut new = if matches!(rva, 0x0249_0e9f | 0x0249_21c9) {
        vec![0xb8, 0, 0, 0, 4, 0xf0, 0x0f, 0xc1, 0x06]
    } else {
        encode_lock_add_mem32(reg, delta)
    };
    let used = new.len();
    new.resize(old.len(), 0x90);
    fill_nops(&mut new[used..]);
    (old, new)
}

pub(super) fn install(image: &Image) -> usize {
    let patches: Vec<_> = SITES.iter().map(|&s| (s.0, code(s))).collect();
    // Preflight the complete group before writing any loop. Each single
    // replacement is independently valid even on OS protection failure.
    for (p, (old, _)) in &patches {
        if !image.matches(*p, old) {
            skipped(*p);
            return 0;
        }
    }
    patches
        .into_iter()
        .filter(|(p, (old, new))| image.patch(*p, old, new))
        .count()
}
fn encode_lock_add_mem32(base_reg: u8, delta: i32) -> Vec<u8> {
    let hi = (base_reg >> 3) & 1;
    let lo = base_reg & 7;
    let mut out = Vec::with_capacity(9);
    out.push(0xF0); // LOCK
    if hi != 0 {
        out.push(0x41); // REX.B
    }
    out.push(0x81); // ADD r/m32, imm32 (/0)
    if lo == 4 {
        // [rsp] / [r12] requires SIB 0x24
        out.push(0x04);
        out.push(0x24);
    } else if lo == 5 {
        // [rbp] / [r13] requires mod=01 disp8=0
        out.push(0x45);
        out.push(0x00);
    } else {
        out.push(lo); // mod=00, reg=0, rm=lo
    }
    out.extend_from_slice(&delta.to_le_bytes());
    out
}

pub(super) fn fill_nops(mut dst: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !dst.is_empty() {
        let take = dst.len().min(9);
        dst[..take].copy_from_slice(NOPS[take - 1]);
        dst = &mut dst[take..];
    }
}
