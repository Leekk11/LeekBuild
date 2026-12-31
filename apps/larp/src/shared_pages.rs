//! Resolution and DLSS changes rebuild the title's lists of render targets
//! sharing 64 KiB pages. Replace only its nested equality scan, leaving page
//! placement, resource lifetimes, barrier lists and their order to the title.
//! Adapted from recompdev/tequila Native (6c821b9a6, engine/shared_pages.rs)
//! and LarpSandwich Native by MochaMishu, GPL-3.0-or-later.

use std::sync::Mutex;

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const IMAGE_SIZE: usize = 0xB06_D000;

// Include the surrounding instructions that supply the counts, use r15b
// and advance to the next target, not just the loop being replaced.
pub(crate) const CHECK: std::ops::Range<usize> = 0x247_4223..0x247_42B5;
const HASH: &str = "1373676c01cbc6debea340f08290ed9cda7a9333af0e27d0090a0002aa3e1a96";
const START: usize = 0x247_423D;
const END: usize = 0x247_4288;

// Whole instructions between the two count loads and the final R15B test.
const ORIGINAL: [u8; END - START] = [
    0x31, 0xdb, 0x45, 0x31, 0xff, 0x41, 0xf6, 0xc7, 0x01, 0x75, 0x32, 0x48, 0x8b, 0x4d, 0x10, 0x48,
    0x8b, 0x3c, 0xc1, 0x4e, 0x8b, 0x2c, 0xc9, 0x4c, 0x8b, 0x24, 0xdf, 0xbf, 0x01, 0x00, 0x00, 0x00,
    0x4d, 0x3b, 0x64, 0xfd, 0xf8, 0x44, 0x89, 0xf9, 0x41, 0x0f, 0x94, 0xc7, 0x41, 0x08, 0xcf, 0x4c,
    0x39, 0xdf, 0x73, 0x09, 0x48, 0xff, 0xc7, 0x41, 0xf6, 0xc7, 0x01, 0x74, 0xe3, 0x48, 0xff, 0xc3,
    0x4c, 0x39, 0xc3, 0x73, 0x06, 0x41, 0xf6, 0xc7, 0x01, 0x74, 0xba,
];

const PAGES: usize = 1 << 16;
struct Marks {
    pages: Vec<u64>,
    bits: [u64; PAGES / 64],
}

impl Marks {
    const fn new() -> Self {
        Self {
            pages: Vec::new(),
            bits: [0; PAGES / 64],
        }
    }

    fn mark(&mut self, pages: &[u64]) -> bool {
        // Each outer target is compared with all subsequent targets. Storage
        // can be reused even within one rebuild, so compare the contents.
        if self.pages == pages {
            return true;
        }
        let additional = pages.len().saturating_sub(self.pages.len());
        if pages.iter().any(|&p| p >= PAGES as u64) || self.pages.try_reserve(additional).is_err() {
            return false;
        }
        self.bits.fill(0);
        self.pages.clear();
        self.pages.extend_from_slice(pages);
        for &p in pages {
            self.bits[p as usize / 64] |= 1 << (p % 64);
        }
        true
    }

    fn contains(&self, page: u64) -> bool {
        self.bits
            .get(page as usize / 64)
            .is_some_and(|word| word & (1 << (page % 64)) != 0)
    }
}

fn shares(a: &[u64], b: &[u64]) -> bool {
    static MARKS: Mutex<Marks> = Mutex::new(Marks::new());
    if a.len().saturating_mul(b.len()) > 64
        && let Ok(mut marks) = MARKS.lock()
        && marks.mark(a)
    {
        return b.iter().any(|&page| marks.contains(page));
    }
    // Small inputs, unknown page IDs or unavailable scratch memory. Keep
    // the full 64-bit comparison even if the pool grows in another build.
    a.iter().any(|p| b.contains(p))
}

/// # Safety
/// Each nonempty list contains the stated number of page IDs.
unsafe extern "system" fn share(a: *const u64, n: u32, b: *const u64, m: u32) -> u32 {
    if n == 0 || m == 0 {
        return 0;
    }
    // SAFETY: the title takes both counts from 32-bit byte sizes shifted by 16.
    let (a, b) = unsafe {
        (
            std::slice::from_raw_parts(a, n as usize),
            std::slice::from_raw_parts(b, m as usize),
        )
    };
    shares(a, b).into()
}

/// Called at START with indices in rax/r9, page counts in r8d/r11d and
/// page lists at [rbp+10h]. Save the live volatile registers. Five pushes
/// restore 16-byte alignment before the Win64 shadow space and inner call.
/// The caller moves the answer from volatile ecx to r15d.
#[unsafe(naked)]
unsafe extern "system" fn compare() {
    core::arch::naked_asm!(
        "push rax", "push rdx", "push r8", "push r9", "push r10",
        "mov rcx, [rbp + 0x10]",
        "mov edx, r8d",
        "mov r8, [rcx + r9*8]",
        "mov rcx, [rcx + rax*8]",
        "mov r9d, r11d",
        "sub rsp, 0x20",
        "call {share}",
        "add rsp, 0x20",
        "mov ecx, eax",
        "pop r10", "pop r9", "pop r8", "pop rdx", "pop rax", "ret",
        share = sym share,
    )
}

fn replacement() -> [u8; END - START] {
    let mut code = [0xCC; END - START];
    // mov rcx, compare / call rcx / mov r15d, ecx / jmp END.
    code[..2].copy_from_slice(&[0x48, 0xB9]);
    code[2..10].copy_from_slice(&(compare as *const () as usize).to_le_bytes());
    code[10..17].copy_from_slice(&[0xFF, 0xD1, 0x41, 0x89, 0xCF, 0xEB, (END - START - 17) as u8]);
    code
}

fn enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

fn verified(hash: &str, base: usize, len: usize) -> bool {
    hash == RETAIL && len == IMAGE_SIZE && base != 0 && base.checked_add(len).is_some()
}

fn matches(code: &[u8]) -> bool {
    code.get(START - CHECK.start..END - CHECK.start) == Some(ORIGINAL.as_slice())
        && blake3::hash(code).to_hex().as_str() == HASH
}

/// # Safety
/// The mapped image corresponds to the supplied original hash and no title
/// thread has started yet.
pub(crate) unsafe fn install(hash: &str, base: usize, len: usize) {
    if !enabled(std::env::var("LARP_SHARED_PAGES").ok().as_deref()) {
        return;
    }
    if !verified(hash, base, len) {
        tracing::warn!("shared pages: unverified image, keeping original scan");
        return;
    }
    // SAFETY: bounded .text of the unstarted image. End the borrow before patching.
    let valid = unsafe {
        matches(std::slice::from_raw_parts(
            (base + CHECK.start) as *const u8,
            CHECK.len(),
        ))
    };
    if !valid {
        tracing::warn!(
            "shared pages: unexpected code at title+{:#x}, keeping original scan",
            CHECK.start
        );
        return;
    }
    // SAFETY: the verified loop has a single entry and rejoins at END.
    // The loader compares all displaced bytes again before writing.
    match unsafe { larp_loader::patch(base + START, &ORIGINAL, &replacement()) } {
        Ok(()) => tracing::info!("shared pages: indexed render target overlap checks installed"),
        Err(why) => tracing::warn!("shared pages: keeping original scan: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions};

    #[test]
    fn empty_lists_and_word_boundaries() {
        // SAFETY: neither empty list needs backing storage.
        unsafe {
            assert_eq!(share(std::ptr::null(), 0, std::ptr::null(), 0), 0);
        }
        for p in [0, 63, 64, 65, 65535, 65536, u64::MAX] {
            let a = [p; 9];
            for n in [1, 8, 9] {
                assert!(shares(&a, &a[..n]));
                assert!(!shares(&a, &[p ^ 64; 9][..n]));
            }
        }
    }

    #[test]
    fn same_address_new_contents_and_out_of_range_ids() {
        let mut a = [1; 9];
        let b = [1; 9];
        assert!(shares(&a, &b));
        a.fill(2);
        assert!(!shares(&a, &b));
        assert!(shares(&a, &[2; 9]));
        a[0] = u64::MAX;
        assert!(shares(&a, &[u64::MAX; 9]));
        assert!(!shares(&a, &b));
        a[0] = 2;
        assert!(!shares(&a, &[u64::MAX; 9]));
        assert!(shares(&a, &[2; 9]));
    }

    #[test]
    fn both_orders_match_the_nested_scan() {
        let mut seed = 7u64;
        let mut matches = 0;
        for round in 0..4000 {
            let limit = if round % 10 == 0 { PAGES + 400 } else { 3000 };
            let mut list = |n| {
                (0..n)
                    .map(|_| {
                        seed = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        limit as u64 - 1 - (seed >> 33) % 3000
                    })
                    .collect::<Vec<_>>()
            };
            let (a, b) = (list(round % 91), list(round % 38));
            let want = a.iter().any(|p| b.contains(p));
            matches += usize::from(want);
            assert_eq!((shares(&a, &b), shares(&b, &a)), (want, want));
        }
        assert!((400..3600).contains(&matches));
    }

    #[test]
    fn jump_rejoins_at_the_original_test() {
        let code = replacement();
        assert_eq!(&code[..2], &[0x48, 0xB9]);
        assert_eq!(&code[2..10], &(compare as *const () as usize).to_le_bytes());
        assert_eq!(&code[10..16], &[0xFF, 0xD1, 0x41, 0x89, 0xCF, 0xEB]);
        assert_eq!(START + 17 + code[16] as usize, END);
        for block in [ORIGINAL.as_slice(), code.as_slice()] {
            assert!(
                Decoder::new(64, block, DecoderOptions::NONE)
                    .into_iter()
                    .all(|i| !i.is_invalid())
            );
        }
    }

    #[test]
    fn disabled_or_unverified_scan_is_kept() {
        assert!(enabled(None));
        for val in ["true", " on ", "YES", "1"] {
            assert!(enabled(Some(val)));
        }
        for val in ["false", " off ", "0", "no", "?"] {
            assert!(!enabled(Some(val)));
        }
        assert!(verified(RETAIL, 0x10000, IMAGE_SIZE));
        assert!(!verified(RETAIL, 0, IMAGE_SIZE));
        assert!(!verified(RETAIL, usize::MAX, IMAGE_SIZE));
        assert!(!verified(RETAIL, 0x10000, IMAGE_SIZE - 1));
        assert!(!verified(&RETAIL[..16], 0x10000, IMAGE_SIZE));
        assert!(!matches(&[]));
        let mut bad = [0x90; CHECK.end - CHECK.start];
        bad[START - CHECK.start..END - CHECK.start].copy_from_slice(&ORIGINAL);
        assert!(!matches(&bad));
    }

    // Exercise only our Win64 bridge, using a synthetic caller and lists. The
    // production patch takes the result in ECX and requires five registers intact.
    #[unsafe(naked)]
    unsafe extern "system" fn enter(frame: *const usize, regs: *mut [usize; 5]) -> u32 {
        core::arch::naked_asm!(
            "push rbp", "push rsi", "sub rsp, 0x28",
            "mov rbp, rcx", "mov rsi, rdx",
            "mov rax, [rsi]", "mov rdx, [rsi + 8]", "mov r8, [rsi + 16]",
            "mov r9, [rsi + 24]", "mov r10, [rsi + 32]", "mov r11d, 9",
            "call {compare}",
            "mov [rsi], rax", "mov [rsi + 8], rdx", "mov [rsi + 16], r8",
            "mov [rsi + 24], r9", "mov [rsi + 32], r10",
            "mov eax, ecx", "add rsp, 0x28", "pop rsi", "pop rbp", "ret",
            compare = sym compare,
        )
    }

    #[test]
    fn win64_bridge_uses_both_counts_and_preserves_live_registers() {
        for (page, expected) in [(5, 1), (9, 0)] {
            let mut a = [3u64; 11];
            a[10] = 5;
            let mut b = [4u64; 9];
            b[8] = page;
            let lists = [a.as_ptr(), b.as_ptr()];
            let frame = [0, 0, lists.as_ptr() as usize];
            let before = [0, 0x1234_5678_9abc_def0, a.len(), 1, 0xfedc_ba98_7654_3210];
            let mut regs = before;
            // SAFETY: the arrays stay alive through this call and the indices,
            // table offset and page counts are in bounds.
            assert_eq!(unsafe { enter(frame.as_ptr(), &mut regs) }, expected);
            assert_eq!(regs, before);
        }
    }

    #[test]
    #[ignore = "optional local retail PE, read as data only"]
    fn retail_fixture_matches_shared_page_loop_and_context() {
        let file = std::fs::read(std::env::var_os("GAMEFILE").unwrap()).unwrap();
        let pe = larp_pe::ImageInfo::parse(&file).unwrap();
        assert!(verified(
            blake3::hash(&file).to_hex().as_str(),
            0x10000,
            pe.size_of_image as usize
        ));
        let offset = |rva| pe.rva_to_file_offset(rva as u32).unwrap() as usize;
        let mut code = file[offset(CHECK.start)..offset(CHECK.end)].to_vec();
        assert!(matches(&code));
        for i in 0..code.len() {
            code[i] ^= 1;
            assert!(!matches(&code), "corrupt byte +{i:x}");
            code[i] ^= 1;
        }
        // No branch outside the removed loop can enter its interior.
        let pd = pe.sections.iter().find(|s| s.name == ".pdata").unwrap();
        let rows = &file[pd.file_offset as usize..][..pd.virtual_size as usize];
        let (start, end) = rows
            .chunks_exact(12)
            .map(|row| {
                (
                    u32::from_le_bytes(row[..4].try_into().unwrap()) as usize,
                    u32::from_le_bytes(row[4..8].try_into().unwrap()) as usize,
                )
            })
            .find(|&(a, b)| a <= CHECK.start && b >= CHECK.end)
            .unwrap();
        let body = &file[offset(start)..offset(end)];
        let mut boundaries = 0;
        for ins in Decoder::with_ip(64, body, start as u64, DecoderOptions::NONE) {
            assert!(!ins.is_invalid());
            let ip = ins.ip() as usize;
            boundaries += usize::from(ip == START || ip == END);
            if !(START..END).contains(&ip) {
                assert!(!(START + 1..END).contains(&(ins.near_branch_target() as usize)));
            }
        }
        assert_eq!(boundaries, 2);
    }
}
