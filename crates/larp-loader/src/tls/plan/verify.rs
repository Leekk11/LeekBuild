//! Optional local PE fixture. Only read files and transform private byte vectors.

use super::*;
use iced_x86::{Mnemonic, Register};
use larp_pe::layout::read_u64;

#[test]
fn retail_tls_dry_run() {
    let Some(path) = std::env::var_os("GAMEFILE") else {
        return;
    };
    let mut image = crate::prepare(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(image.original_hash.to_hex().as_str(), RETAIL);
    let file = |rva| image.info.rva_to_file_offset(rva).unwrap() as usize;
    let dir = file(image.info.tls.as_ref().unwrap().directory_rva);
    let index = read_u64(&image.bytes, dir + 16).unwrap() - image.info.image_base;
    assert_eq!(index, u64::from(INDEX));
    let text = image
        .info
        .sections
        .iter()
        .find(|s| s.name == ".text")
        .unwrap();
    let start = text.rva;
    let original = &image.bytes[file(start)..file(start) + text.virtual_size as usize];
    let base = image.info.image_base as usize;
    let thunks = base - 0x10000;
    let at = base + start as usize;
    let slot = 18;
    let rows = exception_table(&image).unwrap();
    assert_eq!(rows.len(), 299257 * 12);
    let mut code = original.to_vec();
    assert!(verified_target(&image, start, &code, INDEX + 4, slot).is_none());
    code[(INIT - start) as usize + 11] ^= 1;
    assert!(verified_target(&image, start, &code, INDEX, slot).is_none());
    code.copy_from_slice(original);
    let begin = std::time::Instant::now();
    let plan = Plan::build(&image, start, original, INDEX, slot, true).unwrap();
    let elapsed = begin.elapsed();
    let remaining = plan.apply(&mut code, start, at, thunks).unwrap();
    eprintln!(
        "TLS dry-run {:?}, edits={}, loads={}, elided={}, remaining={}, time={elapsed:?}",
        plan.stats,
        plan.edits.len(),
        plan.loads.len(),
        plan.loads.len() - remaining,
        remaining
    );
    assert!(plan.eager);
    assert_eq!(plan.stats.functions, rows.len() / 12);
    assert_eq!(plan.stats.decoder_errors, 0);
    assert_eq!(plan.loads.len(), 53246);
    assert_eq!(plan.loads.len() - remaining, 11173);
    assert_eq!(plan.stats.calls, 33370);
    assert_eq!(plan.stats.candidate_loads, 48917);
    assert_eq!(plan.stats.native_guards, 9450);
    assert_eq!(plan.stats.data_ranges, 10);
    assert_eq!(plan.edits.len(), 11015);
    assert_eq!(plan.stats.guards_skipped, 1551);
    assert_eq!(plan.stats.slide_inlined, 172);
    assert_eq!(plan.stats.cmp_je_nopped, 636);
    // Exact sorted extents independently checked against the 44 CAS sites,
    // the complete V12/V13 fingerprints, and the packaged bridge below.
    let mut spans = blake3::Hasher::new();
    for e in &plan.edits {
        spans.update(&e.rva.to_le_bytes());
        spans.update(&e.end().to_le_bytes());
    }
    assert_eq!(
        spans.finalize().to_hex().as_str(),
        "919e794fdf3478c345d72f33a5ffe1379f87aefadbfa43f073cc40b544ce5bcd"
    );
    let offset = |rva: u32| (rva - start) as usize;
    let lock = offset(0x4b52);
    assert_eq!(
        code[lock..lock + 9],
        rax_load(at + lock, slot, thunks).unwrap()
    );
    let sub = offset(0x37521bc);
    assert_eq!(code[sub..sub + 4], [0x48, 0x83, 0xec, 0x48]);

    // Walk every changed instruction, check the enclosing RUNTIME_FUNCTION,
    // and compare the rest byte-for-byte with the mandatory redirect alone.
    let mut control = original.to_vec();
    let legacy = Plan::build(&image, start, original, INDEX, slot, false).unwrap();
    assert!(!legacy.eager && legacy.edits.is_empty());
    assert_eq!(legacy.loads, plan.loads);
    assert_eq!(
        legacy.apply(&mut control, start, at, thunks).unwrap(),
        53246
    );
    for &(rva, reg) in &legacy.loads {
        let o = offset(rva);
        assert_eq!(
            control[o..o + 9],
            rax_load(at + o, slot, thunks + usize::from(reg) * THUNK_SIZE).unwrap()
        );
    }
    let mut prev = 0;
    let mut rows = rows.chunks_exact(12);
    let mut row = rows.next().unwrap();
    for edit in &plan.edits {
        while read_u32(row, 4).unwrap() <= edit.rva {
            row = rows.next().unwrap();
        }
        assert!(
            prologue_end(&image, row).unwrap() <= edit.rva
                && edit.end() <= read_u32(row, 4).unwrap()
        );
        let (a, b) = (offset(edit.rva), offset(edit.end()));
        assert!(control[prev..a] == code[prev..a]);
        for bytes in [&original[a..b], &code[a..b]] {
            for ins in Decoder::with_ip(64, bytes, u64::from(edit.rva), DecoderOptions::NONE) {
                assert!(!ins.is_invalid(), "{:x}", ins.ip());
                assert_ne!(ins.op0_register().full_register(), Register::RSP);
                assert_eq!(
                    ins.stack_pointer_increment(),
                    if ins.mnemonic() == Mnemonic::Call {
                        -8
                    } else {
                        0
                    }
                );
            }
        }
        prev = b;
    }
    assert!(control[prev..] == code[prev..]);
    check_bridge(&plan);

    // Simulate a pre-existing edit outside the initializer in a private
    // copy. A valid file hash must not bless different mapped code.
    control.copy_from_slice(original);
    // Use the padding immediately before the final import jump. This
    // single-byte change is disjoint from every existing patch site.
    let padding = control.len() - 7;
    assert_eq!(control[padding], 0xcc);
    control[padding] = 0x90;
    assert!(verified_target(&image, start, &control, INDEX, slot).is_some());
    let changed = Plan::build(&image, start, &control, INDEX, slot, true).unwrap();
    assert!(!changed.eager && changed.edits.is_empty());
    assert_eq!(changed.loads, legacy.loads);

    // Corrupt directory length and overlapping entries must disable planning.
    let table = data_directory_offset(&image.bytes, dir::EXCEPTION).unwrap();
    let at = file(read_u32(&image.bytes, table).unwrap());
    image.bytes[at + 12..at + 16].fill(0);
    assert!(exception_table(&image).is_none());
    image.bytes[table + 4..table + 8].copy_from_slice(&1u32.to_le_bytes());
    assert!(exception_table(&image).is_none());
}

/// A raw 4-byte window can be part of an opcode, an unrelated RIP displacement,
/// or a debug record. Decode the packaged mod and check actual operand fields.
fn check_bridge(plan: &Plan) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dist/LeekBuild/mods/GTA6Bridge.dll");
    if !path.exists() {
        return;
    }
    let dll = std::fs::read(path).unwrap();
    let bridge = larp_pe::ImageInfo::parse(&dll).unwrap();
    let overlaps = |addr: u32| {
        let j = plan.edits.partition_point(|edit| edit.end() <= addr);
        plan.edits.get(j).is_some_and(|e| addr >= e.rva)
            || (0x0679_4710..0x0679_4718).contains(&addr)
    };
    let mut decoded = 0;
    for s in &bridge.sections {
        let at = s.file_offset as usize;
        let data = &dll[at..at + s.virtual_size.min(s.file_size) as usize];
        if s.characteristics & super::super::SCN_MEM_EXECUTE != 0 {
            let mut d = Decoder::with_ip(64, data, u64::from(s.rva), DecoderOptions::NONE);
            while d.can_decode() {
                let pos = d.position();
                let op = d.decode();
                assert!(!op.is_invalid());
                decoded += 1;
                let c = d.get_constant_offsets(&op);
                if c.displacement_size() >= 4
                    && overlaps(read_u32(data, pos + c.displacement_offset()).unwrap())
                {
                    assert!(
                        op.is_ip_rel_memory_operand()
                            && op.ip_rel_memory_address() < u64::from(bridge.size_of_image),
                        "inspect bridge memory operand at {:x}",
                        op.ip()
                    );
                }
                if c.immediate_size() >= 4
                    && overlaps(read_u32(data, pos + c.immediate_offset()).unwrap())
                {
                    assert!(
                        matches!(
                            op.flow_control(),
                            FlowControl::Call
                                | FlowControl::ConditionalBranch
                                | FlowControl::UnconditionalBranch
                        ) && op.near_branch_target() < u64::from(bridge.size_of_image),
                        "inspect bridge immediate at {:x}",
                        op.ip()
                    );
                }
            }
        } else if matches!(s.name.as_str(), ".data" | ".rdata" | ".tls") {
            for (offset, bytes) in data.windows(4).enumerate() {
                if overlaps(read_u32(bytes, 0).unwrap()) {
                    // Last three bytes of an eight-byte identifier followed
                    // by the first byte of the adjacent 32-bit enable flag.
                    assert_eq!(at + offset, 0x24bb1, "inspect bridge data");
                    assert_eq!(
                        &dll[0x24bac..0x24bb8],
                        &[0xc0, 0x58, 0xc8, 0xef, 0x0e, 0x94, 0xa5, 0x74, 1, 0, 0, 0]
                    );
                }
            }
        }
    }
    assert!(decoded > 0);
    eprintln!(
        "Bridge static check: {} bytes, {decoded} instructions, zero patch references",
        dll.len()
    );
}
