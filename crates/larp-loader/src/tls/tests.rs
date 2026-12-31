//! Tiny Win64 functions. Decode every test body, never execute it.

use super::elide::{Edit, Target, analyze, gs_load};
use super::flow::{Graph, bit};
use super::plan::Plan;
use super::{Stats, enabled};
use iced_x86::{Decoder, DecoderOptions, Instruction, InstructionInfoFactory, Mnemonic, Register};

const START: u32 = 0x1000;
const TARGET: Target = Target {
    init: 0x3000,
    index_rva: 0x5000,
    slot: 18,
};
const GS_RCX: [u8; 9] = [0x65, 0x48, 0x8b, 0x0c, 0x25, 0x58, 0, 0, 0];
const RET_ZERO: [u8; 3] = [0x31, 0xc0, 0xc3];

#[test]
fn incomplete_mandatory_relocation_fails_before_the_index_can_change() {
    let image =
        crate::prepare(&crate::prepare::tests::image(0x1000, 0x1000, &[0xa010, 0])).unwrap();
    let mut code = GS_RCX.to_vec();
    code.extend([0x66; 16]); // invalid instruction before a second real load
    code.extend(GS_RCX);
    for on in [false, true] {
        assert!(Plan::build(&image, START, &code, 0x2100, 1, on).is_err());
        let p = Plan::build(&image, START, &GS_RCX, 0x2100, 1, on).unwrap();
        assert_eq!(p.loads, [(START, 1)]);
        assert!(p.edits.is_empty() && !p.eager);
    }
}

fn decode(bytes: &[u8]) -> Vec<Instruction> {
    Decoder::with_ip(64, bytes, START.into(), DecoderOptions::NONE)
        .into_iter()
        .collect()
}

fn init(code: &mut Vec<u8>) {
    code.push(0xe8);
    let rel = TARGET.init - START - code.len() as u32 - 4;
    code.extend(rel.to_le_bytes());
}

/// MOV EAX,[RIP+_tls_index] / MOV RCX,GS:[58h] / MOV RAX,[RCX+RAX*8]
/// CMP BYTE PTR [RAX+8],0 / JNE hot / CALL init
fn guard(code: &mut Vec<u8>) -> usize {
    let start = code.len();
    code.extend([0x8b, 0x05]);
    code.extend((TARGET.index_rva - START - code.len() as u32 - 4).to_le_bytes());
    code.extend(GS_RCX);
    code.extend([0x48, 0x8b, 0x04, 0xc1, 0x80, 0x78, 8, 0, 0x75, 5]);
    init(code);
    start
}

fn warm() -> Vec<u8> {
    let mut code = Vec::new();
    init(&mut code);
    guard(&mut code);
    code
}

fn plan(code: &[u8], slot: u32, prologue: usize, outside: &[usize]) -> Plan {
    let ins = decode(code);
    let mut p = Plan::default();
    analyze(
        &ins,
        code,
        START + prologue as u32,
        |ip| outside.contains(&((ip - START) as usize)),
        &mut InstructionInfoFactory::new(),
        Target { slot, ..TARGET },
        &mut p.stats,
        &mut p.edits,
    );
    p
}

fn apply(code: &[u8]) -> (Stats, Vec<u8>) {
    let p = plan(code, 18, 0, &[]);
    let mut result = code.to_vec();
    p.apply(&mut result, START, 0x2000, 0x3000).unwrap();
    assert!(decode(&result).iter().all(|i| !i.is_invalid()));
    (p.stats, result)
}

#[test]
fn switch_is_on_by_default_and_fails_closed_for_unknown_values() {
    assert!(enabled(None));
    assert!(enabled(Some(" on ")));
    assert!(!enabled(Some("0")));
    assert!(!enabled(Some("unknown")));
}

#[test]
fn first_check_survives_and_repeated_guard_is_completely_nopped() {
    let mut code = Vec::new();
    guard(&mut code);
    let second = guard(&mut code);
    let end = code.len();
    code.extend(RET_ZERO);
    let (stats, patched) = apply(&code);
    assert_eq!((stats.guards_skipped, stats.native_guards), (1, 1));
    assert_eq!(&patched[19..second], &code[19..second]);
    let nops = decode(&patched[second..end]);
    assert!(nops.iter().all(|op| op.mnemonic() == Mnemonic::Nop));
    assert!(nops.iter().any(|op| op.len() == 9));
    assert_eq!(&patched[end..], &RET_ZERO);
}

#[test]
fn register_guard_keeps_the_byte_test_and_cold_call() {
    let mut code = warm();
    code.truncate(5 + 19);
    code.extend([0x8a, 0x40, 8, 0x84, 0xc0, 0x75, 5]);
    init(&mut code);
    code.extend([0x0f, 0xb6, 0xc0, 0xc3]);
    let (stats, patched) = apply(&code);
    assert_eq!(stats.native_guards, 1);
    assert_eq!(&patched[5 + 19..], &code[5 + 19..]);
    code[5 + 19 + 4] = 0xc1; // An unrelated TEST CL,AL cannot prove readiness.
    let (stats, patched) = apply(&code);
    assert_eq!(stats.guards_skipped + stats.cmp_je_nopped, 0);
    assert_eq!(&patched[5 + 19..], &code[5 + 19..]);
    let ops = decode(&patched[5..5 + 19]);
    assert_eq!(ops[1].mnemonic(), Mnemonic::Lea);
    assert_eq!(ops[1].op0_register(), Register::RCX); // The array is live.
}

#[test]
fn slide_encodes_the_real_slot_for_low_high_and_sib_registers() {
    for slot in [1, 15, 16, 18, i32::MAX as u32 / 8] {
        for n in (0..16u8).filter(|&n| n != 4) {
            let mut code = warm();
            code.extend(GS_RCX);
            code.extend([0x48 | ((n >> 3) << 2), 0x8b, ((n & 7) << 3) | 1]);
            code.extend(RET_ZERO);
            let p = plan(&code, slot, 0, &[]);
            assert_eq!(
                p.stats.slide_inlined, 1,
                "slot {slot} reg {n}, {:?}",
                p.stats
            );
            assert!(
                plan(&code, i32::MAX as u32 / 8 + 1, 0, &[])
                    .edits
                    .is_empty()
            );
            let ops = decode(&p.edits[0].bytes);
            assert!(gs_load(&ops[0]));
            let reg = ops[0].op0_register();
            assert_eq!(reg.number(), usize::from(n));
            assert_eq!(ops[1].op0_register(), reg);
            assert_eq!(ops[1].memory_base(), reg);
            assert_eq!(ops[1].memory_index(), Register::None);
            assert_eq!(ops[1].memory_displacement64(), u64::from(slot) * 8);
            assert_eq!(
                ops[1].len(),
                if slot < 16 { 4 } else { 7 } + usize::from(n & 7 == 4)
            );
            assert!(ops[2..].iter().all(|i| i.mnemonic() == Mnemonic::Nop));
        }
    }
}

#[test]
fn cold_branch_and_external_entry_preserve_the_first_guard() {
    let mut code = vec![0x74, 5]; // bypass init
    init(&mut code);
    let start = guard(&mut code);
    code.extend(RET_ZERO);
    let (stats, bytes) = apply(&code);
    assert_eq!(stats.guards_skipped + stats.cmp_je_nopped, 0);
    assert_eq!(&bytes[start + 19..], &code[start + 19..]);
    let mut code = warm();
    code.extend(RET_ZERO);
    let p = plan(&code, 18, 0, &[5]);
    assert_eq!(p.stats.guards_skipped + p.stats.cmp_je_nopped, 0);
}

#[test]
fn out_of_line_je_keeps_the_cold_target_addressable() {
    let mut code = warm();
    code.truncate(code.len() - 7);
    code.extend([0x74, 3]);
    code.extend(RET_ZERO);
    let cold = code.len();
    init(&mut code);
    code.extend([0xeb, 0xf6]); // JMP back to hot
    let (stats, bytes) = apply(&code);
    assert_eq!(stats.guards_skipped, 1);
    assert_eq!(&bytes[cold..], &code[cold..]);
}

#[test]
fn interior_edges_back_edges_and_misaligned_entries_refuse_the_whole_span() {
    for offset in 1..30 {
        let mut code = warm();
        code.extend(RET_ZERO);
        let target = 5 + offset;
        assert!(plan(&code, 18, 0, &[target]).edits.is_empty());
        let rel = (target as isize - code.len() as isize - 2) as i8;
        code.extend([0x75, rel as u8]);
        assert!(plan(&code, 18, 0, &[]).edits.is_empty(), "edge at {offset}");
    }
}

#[test]
fn only_the_erased_jne_can_enter_an_inlined_load() {
    let mut code = warm();
    let hot = code.len();
    code.extend(GS_RCX);
    code.extend([0x48, 0x8b, 1]);
    code.extend(RET_ZERO);
    let p = plan(&code, 18, 0, &[hot]);
    assert_eq!(p.stats.slide_inlined, 0);
    assert!(p.edits.iter().all(|e| e.end() <= START + hot as u32));
    code.extend([0xeb, (hot as i8 - code.len() as i8 - 2) as u8]);
    assert_eq!(plan(&code, 18, 0, &[]).stats.slide_inlined, 0);
}

#[test]
fn live_zf_cf_and_scratch_are_never_clobbered() {
    for cc in [0x74, 0x72] {
        // JZ or JC followed by a use of the old RCX
        let mut code = warm();
        code[5 + 17] = 0x14; // MOV RDX,[RCX+RAX*8], both inputs must survive
        code[5 + 20] = 0x7a; // CMP BYTE PTR [RDX+8],0
        code.extend([cc, 3, 0x48, 0x89, 0xc8]);
        code.extend(RET_ZERO);
        assert!(plan(&code, 18, 0, &[]).edits.is_empty());
    }
    for prefix in [
        &[0xb1, 1][..],
        &[0x66, 0x31, 0xc9],
        &[0x48, 0x0f, 0x45, 0xca],
    ] {
        let mut code = warm();
        code[5 + 17] = 0x14;
        code[5 + 20] = 0x7a;
        code.extend(prefix); // CL/CX or conditional write, not a kill
        code.extend([0x48, 0x89, 0xc8, 0xc3]);
        let (stats, bytes) = apply(&code);
        assert_eq!(stats.native_guards + stats.guards_skipped, 0);
        assert_eq!(&bytes[..5 + 19], &code[..5 + 19]);
    }
}

#[test]
fn live_array_is_preserved_when_the_index_is_overwritten_by_the_block() {
    let mut code = warm();
    code.extend([0x74, 3, 0x48, 0x89, 0xc8]); // ZF and RCX both live
    code.extend(RET_ZERO);
    for slot in [1, 18] {
        let p = plan(&code, slot, 0, &[]);
        assert_eq!(p.edits.len(), 1);
        let e = &p.edits[0];
        assert_eq!(e.end(), START + 5 + 19);
        let ops = decode(&e.bytes);
        assert!(gs_load(&ops[0]));
        assert_eq!(ops[0].op0_register(), Register::RCX);
        assert_eq!(ops[1].mnemonic(), Mnemonic::Lea);
        assert_eq!(ops[1].op0_register(), Register::RCX);
        assert_eq!(ops[1].memory_base(), Register::RCX);
        assert_eq!(ops[1].memory_displacement64(), u64::from(slot) * 8);
        assert_eq!(ops[2].op0_register(), Register::RAX);
        assert_eq!(ops[2].memory_base(), Register::RCX);
        assert!(ops.iter().all(|op| op.rflags_modified() == 0));
    }
}

#[test]
fn dfs_follows_both_paths_and_loop_carried_values() {
    // One branch overwrites RCX, the other enters the loop with it live.
    let ins = decode(&[
        0x74, 2, 0x31, 0xc9, 0x90, 0x75, 0xfd, 0x48, 0x89, 0xc8, 0xc3,
    ]);
    let mut g = Graph::new(&ins, &mut InstructionInfoFactory::new(), |_| false).unwrap();
    assert!(!g.dead(0, bit(Register::RCX), TARGET.init));
    assert!(g.dead(1, bit(Register::RCX), TARGET.init));
    assert!(!g.dead(0, bit(Register::RBX), TARGET.init));
}

#[test]
fn sub_rsp_and_unwind_prologue_are_never_redecoded_as_guard_prefixes() {
    let mut code = vec![0x48, 0x83, 0xec, 0x48];
    guard(&mut code);
    code.extend([0x48, 0x83, 0xc4, 0x48]);
    code.extend(RET_ZERO);
    let p = plan(&code, 18, 4, &[]);
    assert_eq!(p.edits[0].rva, START + 4);
    let (_, patched) = apply(&code);
    assert_eq!(&patched[..4], &[0x48, 0x83, 0xec, 0x48]);
    assert_eq!(&patched[34..], &code[34..]);
    assert!(plan(&code, 18, 5, &[]).edits.is_empty());
}

#[test]
fn unknown_transfer_truncation_and_wrong_signatures_disable_folding() {
    for tail in [&[0xff, 0xe0][..], &[0x0f], &[0xff, 0x24, 0xc1]] {
        let mut code = warm();
        code.extend(RET_ZERO);
        code.extend(tail);
        assert!(plan(&code, 18, 0, &[]).edits.is_empty());
    }
    for i in [2, 11, 18, 21, 22, 26] {
        let mut code = warm();
        code[5 + i] ^= 1;
        code.extend(RET_ZERO);
        assert!(plan(&code, 18, 0, &[]).edits.is_empty(), "byte {i}");
    }
}

#[test]
fn plan_validation_is_atomic_on_overlap_partial_load_or_unreachable_thunk() {
    let edit = |i| Edit {
        rva: START + i,
        bytes: vec![0x90; 8],
    };
    for p in [
        Plan {
            loads: vec![(START + 12, 0)],
            ..Default::default()
        },
        Plan {
            loads: vec![(START, 4)],
            ..Default::default()
        },
        Plan {
            loads: vec![(START + 1, 0), (START + 9, 1)],
            ..Default::default()
        },
        Plan {
            edits: vec![edit(0), edit(7)],
            ..Default::default()
        },
        Plan {
            edits: vec![edit(1)],
            loads: vec![(START, 0)],
            ..Default::default()
        },
        Plan {
            edits: vec![edit(0)],
            loads: vec![(START + 8, 1)],
            ..Default::default()
        },
    ] {
        let mut bytes = [0xcc; 20];
        assert!(p.apply(&mut bytes, START, 0x2000, usize::MAX).is_err());
        assert_eq!(bytes, [0xcc; 20]);
    }
    let mut bytes = [0xcc; 20];
    let plan = Plan {
        loads: vec![(START + 1, 0)],
        ..Default::default()
    };
    assert!(
        plan.apply(&mut bytes, START, usize::MAX, usize::MAX - 20)
            .is_err()
    );
    assert_eq!(bytes, [0xcc; 20]);
}
