use super::*;
use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic};
use std::path::Path;

fn decode(code: &[u8]) -> Vec<Instruction> {
    let items: Vec<_> = Decoder::new(64, code, DecoderOptions::NONE)
        .into_iter()
        .collect();
    assert!(items.iter().all(|i| !i.is_invalid()));
    items
}

const ENTRIES: [Site; 6] = [PSO, SCAN, LOCK, POP, MARK, LOOKUP];

#[test]
fn summary_counts_only_completed_groups() {
    let mut installed = Installed::default();
    assert_eq!(
        installed.summary(),
        (0, "pso,cas,div4,scan,lookup,critical,mpmc,streaming,fast_tanf".into())
    );
    installed = Installed {
        pso: true,
        cas: cas::SITES.len() - 1,
        div4: true,
        scan: true,
        lookup: true,
        critical: true,
        mpmc: true,
        streaming: true,
        fast_tanf: false,
    };
    assert_eq!(installed.summary(), (7, "cas,fast_tanf".into()));
    installed.cas += 1;
    assert_eq!(installed.summary(), (8, "fast_tanf".into()));
    installed.fast_tanf = true;
    assert_eq!(installed.summary(), (9, "none".into()));
}

#[test]
fn unknown_build_short_image_and_independent_off_words() {
    assert!(enabled(None));
    for value in ["1", " On ", "yes", "TRUE"] {
        assert!(enabled(Some(value)));
    }
    for value in [" 0 ", "OFF", "False", " no", "", "typo"] {
        assert!(!enabled(Some(value)));
    }
    let len = 0xb070000;
    assert!(verified(RETAIL, 1, len));
    for i in 0..RETAIL.len() {
        let mut bad = RETAIL.to_owned();
        bad.replace_range(i..i + 1, "z");
        assert!(!verified(&bad, 1, len));
    }
    assert!(!verified(RETAIL, usize::MAX, len));
    assert!(!verified(RETAIL, 0, len));
    let mut bytes = [0x55u8; 32];
    let base = bytes.as_mut_ptr() as usize;
    // Negative controls return before any memory read.
    for hash in [RETAIL, "b99f876b74d4a77f"] {
        let image = Image {
            base,
            len: bytes.len(),
        };
        install_checked(hash, image, || panic!("unverified image reached IAT patch"));
    }
    assert_eq!(bytes, [0x55; 32]);
    assert_eq!(
        larp_game::identify(RETAIL).unwrap().label,
        "Series X 1.0.2.1"
    );
}

#[test]
fn verifies_every_displaced_byte_and_whole_instructions() {
    for bytes in ENTRIES
        .iter()
        .map(|s| s.entry)
        .chain(HELPERS.iter().map(|s| s.1))
        .chain([DIV_BYTES])
    {
        decode(bytes);
        check_bytes(bytes);
    }
}
fn check_bytes(expected: &[u8]) {
    let mut copy = expected.to_vec();
    let image = Image {
        base: copy.as_mut_ptr() as usize,
        len: copy.len(),
    };
    assert!(image.matches(0, expected));
    assert!(!image.matches(1, expected));
    assert!(image.bytes(usize::MAX, 1).is_none());
    for i in 0..copy.len() {
        copy[i] ^= 1;
        assert!(!image.matches(0, expected));
        copy[i] ^= 1;
    }
}

#[test]
fn cas_preserves_operand_address_width_and_delta() {
    assert_eq!(cas::SITES.len(), 44);
    let mut counts = [0; 2];
    for &s in cas::SITES {
        let (old, new) = cas::code(s);
        assert_eq!(old.len(), new.len());
        check_bytes(&old);
        let before = decode(&old);
        let after = decode(&new);
        assert_eq!(
            before.iter().map(|i| i.mnemonic()).collect::<Vec<_>>(),
            [
                Mnemonic::Lea,
                Mnemonic::Mov,
                Mnemonic::Cmpxchg,
                Mnemonic::Cmp,
                Mnemonic::Mov,
                Mnemonic::Jne
            ]
        );
        assert_eq!(before[5].near_branch_target(), 0);
        let atom = &before[2];
        assert!(atom.has_lock_prefix());
        let locked: Vec<_> = after.iter().filter(|i| i.has_lock_prefix()).collect();
        assert_eq!(locked.len(), 1);
        let op = locked[0];
        assert_eq!(op.memory_base(), atom.memory_base());
        assert_eq!(op.memory_displacement64(), 0);
        assert_eq!(op.memory_size(), atom.memory_size());
        let add = op.mnemonic() == Mnemonic::Add;
        counts[usize::from(!add)] += 1;
        if !add {
            assert_eq!(op.mnemonic(), Mnemonic::Xadd);
            assert_eq!(op.op1_register(), iced_x86::Register::EAX);
        }
        assert_eq!(after[0].immediate32(), before[0].memory_displacement32());
    }
    assert_eq!(counts, [42, 2]);
}

#[test]
fn divide_uses_full_width_and_replaces_all_sites_together() {
    let bytes = div_replacement();
    assert_eq!(bytes.len(), DIV_BYTES.len());
    let items = decode(&bytes);
    assert!(
        !items
            .iter()
            .any(|i| matches!(i.mnemonic(), Mnemonic::Div | Mnemonic::Call))
    );
    let shift = items
        .iter()
        .find(|i| i.mnemonic() == Mnemonic::Shr)
        .unwrap();
    assert_eq!(shift.op0_register(), iced_x86::Register::RAX);
    assert_eq!(shift.immediate8(), 2);
    for size in [0, 1, 3, 4, 127, 128, 1u64 << 32, u64::MAX] {
        assert_eq!((size >> shift.immediate8()) as u32, (size / 4) as u32);
    }
}

#[test]
fn sparse_scan_matches_order_clear_and_callback_mutations() {
    if !is_x86_feature_detected!("avx2") {
        return;
    }
    unsafe extern "system" fn visit(ctx: *mut u8, value: usize) {
        let out = ctx.cast::<usize>();
        unsafe {
            let i = out.read() + 1;
            out.add(i).write(value);
            out.write(i);
            if value == 17 {
                out.add(0xdb40 / 8 + 3).write(23)
            }
        }
    }
    let mut ctx = vec![0usize; 0x12180 / 8 + 1];
    let start = 0xdb40 / 8;
    let end = 0x12180 / 8;
    ctx[start - 1] = 1;
    ctx[end] = 2;
    for (i, k) in [0, 7, 15, 16, 407, 408, 2239, 2240, 2247]
        .iter()
        .enumerate()
    {
        ctx[start + k] = 17 + i
    }
    unsafe { scan_sparse_qwords_avx2(ctx.as_mut_ptr().cast(), visit) };
    assert_eq!(&ctx[..11], &[10, 17, 23, 18, 19, 20, 21, 22, 23, 24, 25]);
    assert!(ctx[start..end].iter().all(|&x| x == 0));
    assert_eq!((ctx[start - 1], ctx[end]), (1, 2));
}

fn ranges() -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<_> = ENTRIES
        .iter()
        .map(|s| s.rva..s.rva + s.entry.len())
        .collect();
    ranges.push(DIV_RVA..DIV_RVA + DIV_BYTES.len());
    for &s in cas::SITES {
        ranges.push(s.0..s.0 + cas::code(s).0.len())
    }
    ranges.sort_by_key(|r| r.start);
    assert!(ranges.windows(2).all(|p| p[0].end <= p[1].start));
    ranges
}

// Include every byte covered by a V13 code fingerprint, even outside the
// displaced instructions. run_phases itself is an existing hook.
fn combined_sites() -> Vec<std::ops::Range<usize>> {
    use crate::hooks::{SYSDEP_WAIT_BODY, SYSDEP_WAKE_BODY};
    let mut all = ranges();
    all.extend([
        SYSDEP_WAKE_BODY.0..SYSDEP_WAKE_BODY.1,
        SYSDEP_WAIT_BODY.0..SYSDEP_WAIT_BODY.1,
        crate::at_speed::CHECK,
        crate::shared_pages::CHECK,
    ]);
    all.sort_by_key(|r| r.start);
    assert_eq!(all.len(), 55);
    assert!(all.windows(2).all(|p| p[0].end <= p[1].start));
    // The native and expanded pools share this single existing entry.
    // Tick and render likewise reuse V12 detours. Never count them twice.
    let hooks = larp_game::hooks::hooks(RETAIL).unwrap();
    let phase = hooks.subrender.unwrap().run_phases;
    let tick = hooks.ingame_tick.unwrap();
    let render = hooks.post_frame_token.unwrap();
    for old in [
        phase..phase + crate::subrender::RUN_PHASES_ENTRY.len(),
        tick.rva..tick.rva + tick.entry.len(),
        render.rva..render.rva + render.entry.len(),
    ] {
        assert!(all.iter().all(|r| r.end <= old.start || old.end <= r.start));
    }
    all
}

// Scan production RVA literals conservatively (including a 31-byte
// backwards margin for sites that start before a displacement). Runtime
// fingerprints additionally catch generated and pattern-based writes.
#[test]
fn no_overlap_with_existing_hook_sites() {
    let sites = combined_sites();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut refs = 0;
    for dir in [
        "apps/larp/src",
        "crates/larp-game/src",
        "crates/larp-hle/src",
        "crates/larp-loader/src",
    ] {
        for item in walkdir::WalkDir::new(root.join(dir)) {
            let item = item.unwrap();
            let p = item.path();
            if p.extension().is_none_or(|v| v != "rs")
                || p.starts_with(root.join("apps/larp/src/rage_opt"))
                || p.ends_with("rage_opt.rs")
            {
                continue;
            }
            for line in std::fs::read_to_string(p).unwrap().lines() {
                let code = line.split("//").next().unwrap().trim();
                for suffix in code.split("0x").skip(1) {
                    let digits: String = suffix
                        .chars()
                        .take_while(|c| c.is_ascii_hexdigit() || *c == '_')
                        .filter(|c| *c != '_')
                        .collect();
                    let Ok(addr) = usize::from_str_radix(&digits, 16) else {
                        continue;
                    };
                    if (p.ends_with("apps/larp/src/hooks.rs")
                        && ["const SYSDEP_WAKE:", "const SYSDEP_WAIT:", "const SYSDEP_WORKER_CODE:"]
                            .iter()
                            .any(|prefix| code.starts_with(prefix)))
                        || (p.ends_with("apps/larp/src/at_speed.rs")
                            && code.starts_with("const MAY:"))
                        || (p.ends_with("apps/larp/src/shared_pages.rs")
                            && ["pub(crate) const CHECK:", "const START:", "const END:"]
                                .iter()
                                .any(|prefix| code.starts_with(prefix)))
                    {
                        continue;
                    }
                    if addr == LOCK.rva
                        && ((p.ends_with("larp-game/src/hooks.rs")
                            && (code.starts_with("lock_fn:")
                                || code.starts_with("lock: Function")
                                || code.starts_with("lock_mutex:")))
                            || (p.ends_with("larp-hle/src/native_actions.rs")
                                && code.starts_with("const LOCK_FN:")))
                    {
                        // Ordinary callers, verified before installation, no detours.
                        refs += 1;
                        continue;
                    }
                    if let Some(r) = sites
                        .iter()
                        .find(|r| addr < r.end && addr.saturating_add(32) > r.start)
                    {
                        panic!("{p:?} {code} overlaps {r:x?}");
                    }
                }
            }
        }
    }
    assert_eq!(refs, 4);
}

#[test]
#[ignore = "optional local retail PE, read as data only"]
fn retail_fixture_matches_all_51_sites() {
    let file = std::fs::read(std::env::var_os("GAMEFILE").unwrap()).unwrap();
    assert_eq!(blake3::hash(&file).to_hex().as_str(), RETAIL);
    let pe = larp_pe::ImageInfo::parse(&file).unwrap();
    let mut mapped = vec![0; pe.size_of_image as usize];
    for section in &pe.sections {
        let n = section.file_size as usize;
        let rva = section.rva as usize;
        let at = section.file_offset as usize;
        mapped[rva..rva + n].copy_from_slice(&file[at..at + n]);
    }
    let image = Image {
        base: mapped.as_mut_ptr() as usize,
        len: mapped.len(),
    };
    for s in ENTRIES {
        assert!(image.check(s), "{:x}", s.rva)
    }
    assert!(image.matches(0x4b52, &[0x65, 0x48, 0x8b, 4, 0x25, 0x58, 0, 0, 0]));
    assert!(image.body(LOOKUP_HELPERS) && image.body(DIV_BODY));
    assert!(image.matches(0x061e_d650, &32u32.to_le_bytes()));
    assert!(image.matches(DIV_RVA, DIV_BYTES));
    for &(p, b) in HELPERS {
        assert!(image.matches(p, b), "{p:x}")
    }
    for &s in cas::SITES {
        assert!(image.matches(s.0, &cas::code(s).0), "{:x}", s.0)
    }
    let spans = ranges();
    assert_eq!(spans.len(), 51);
    // Verify that no other direct branch in the enclosing function
    // enters a displaced instruction. The back-edge of a CAS loop
    // targets the first byte, which is deliberately kept addressable.
    let pdata = pe.sections.iter().find(|s| s.name == ".pdata").unwrap();
    let functions = image
        .bytes(pdata.rva as usize, pdata.virtual_size as usize)
        .unwrap();
    for span in spans {
        let (start, end) = functions
            .chunks_exact(12)
            .map(|row| {
                (
                    u32::from_le_bytes(row[..4].try_into().unwrap()) as usize,
                    u32::from_le_bytes(row[4..8].try_into().unwrap()) as usize,
                )
            })
            .find(|&(a, b)| a <= span.start && b >= span.end)
            .unwrap();
        let mut boundary = false;
        for ins in Decoder::with_ip(64, &mapped[start..end], start as u64, DecoderOptions::NONE) {
            assert!(!ins.is_invalid(), "{:x}", ins.ip());
            boundary |= ins.ip() as usize == span.start;
            let target = ins.near_branch_target() as usize;
            assert!(
                target <= span.start || target >= span.end,
                "{:x} -> {target:x}",
                ins.ip()
            );
        }
        assert!(boundary, "{span:x?}");
    }
    // A changed final byte in a helper or any hashed function must veto it.
    for &(p, bytes) in HELPERS {
        mapped[p + bytes.len() - 1] ^= 1;
        assert!(!image.matches(p, bytes));
    }
    for site in ENTRIES {
        mapped[site.body.1 - 1] ^= 1;
        assert!(!image.check(site));
    }
}

#[test]
#[ignore = "optional packaged mod, read as data only"]
fn bridge_references_are_calls_not_patches() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/LeekBuild/mods/GTA6Bridge.dll");
    let dll = std::fs::read(path).unwrap();
    let mut spans = combined_sites();
    let phase = larp_game::hooks::hooks(RETAIL).unwrap().subrender.unwrap().run_phases;
    spans.push(phase..phase + crate::subrender::PHASE_PREFIX);
    let mut calls = 0;
    for (i, b) in dll.windows(4).enumerate() {
        let addr = u32::from_le_bytes(b.try_into().unwrap()) as usize;
        if !spans.iter().any(|r| r.contains(&addr)) {
            continue;
        }
        // lea rax,[rbx+4B40h]; mov rdi,r9; call rax
        if addr == LOCK.rva
            && dll[i - 3..i] == [0x48, 0x8d, 0x83]
            && dll[i + 4..i + 9] == [0x49, 0x89, 0xcf, 0xff, 0xd0]
        {
            calls += 1;
            continue;
        }
        // A four-byte window straddles MOV RCX,R10 and CALL rel32.
        if addr == 0x0555_e8d1
            && dll[i - 2..i + 6] == [0x4c, 0x89, 0xd1, 0xe8, 0x55, 0x05, 0xff, 0xff]
        {
            continue;
        }
        panic!("inspect possible bridge RVA {addr:x} at file offset {i:x}");
    }
    assert_eq!(calls, 1);
}
