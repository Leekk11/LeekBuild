//! Dead dynamic TLS guards and native fixed-slot loads. Derived from REA's
//! Wave 2 in larpalpatin/LarpCeption 35bfab6aa (GPL-3.0-or-later). Keep a
//! first check for callbacks on host threads predating title attachment.

use iced_x86::{
    Code, FlowControl, Instruction, InstructionInfoFactory, Mnemonic, OpKind, Register,
};

use super::flow::{Graph, bit, flags};
use super::{LOAD_LEN, Stats};

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub init: u32,
    pub index_rva: u32,
    pub slot: u32,
}

pub(super) struct Edit {
    pub rva: u32,
    pub bytes: Vec<u8>,
}

impl Edit {
    pub fn end(&self) -> u32 {
        self.rva + self.bytes.len() as u32
    }
}

pub(super) fn gs_load(ins: &Instruction) -> bool {
    ins.len() == LOAD_LEN
        && ins.code() == Code::Mov_r64_rm64
        && ins.op1_kind() == OpKind::Memory
        && ins.segment_prefix() == Register::GS
        && ins.memory_base() == Register::None
        && ins.memory_index() == Register::None
        && ins.memory_displacement64() == 0x58
        && ins.op0_register() != Register::RSP
}

fn index_load(ins: &Instruction, rva: u32) -> bool {
    ins.code() == Code::Mov_r32_rm32
        && ins.op1_kind() == OpKind::Memory
        && ins.memory_base() == Register::RIP
        && ins.segment_prefix() == Register::None
        && ins.ip_rel_memory_address() == u64::from(rva)
        && ins.op0_register() != Register::ESP
}

fn init_call(op: &Instruction, init: u32) -> bool {
    op.is_call_near() && op.len() == 5 && op.near_branch_target() == u64::from(init)
}

fn deref(op: &Instruction, base: Register, index: Register) -> bool {
    op.code() == Code::Mov_r64_rm64
        && op.op1_kind() == OpKind::Memory
        && op.segment_prefix() == Register::None
        && op.memory_displacement64() == 0
        && op.memory_base() == base
        && op.memory_index() == index
        && op.op0_register() != Register::RSP
}

/// Instruction indices. The setup can contain unrelated moves, but a whole
/// span can be erased only for the exact contiguous three MOVs.
#[derive(Clone, Copy)]
struct Guard {
    start: usize,
    index: usize,
    cmp: usize,
    branch: Option<usize>,
    hot: usize,
    scratch: u32,
    block: Register,
}

fn guard(g: &Graph<'_>, cmp: usize, t: Target) -> Option<Guard> {
    let ins = g.ins;
    let test = &ins[cmp];
    if test.memory_displacement64() != 8
        || test.segment_prefix() != Register::None
        || test.memory_index() != Register::None
        || !test.memory_base().is_gpr64()
        || test.memory_base() == Register::RSP
    {
        return None;
    }
    let block = test.memory_base();
    let (branch, hot) = match test.code() {
        Code::Cmp_rm8_imm8 if test.op0_kind() == OpKind::Memory && test.immediate8() == 0 => {
            let j = cmp + 1;
            let target = g.target(j)?;
            let hot = match ins[j].mnemonic() {
                Mnemonic::Jne if target == j + 2 && init_call(ins.get(j + 1)?, t.init) => target,
                Mnemonic::Je if init_call(&ins[target], t.init) && target != j + 1 => j + 1,
                _ => return None,
            };
            (Some(j), hot)
        }
        // A second compiler form materializes the byte, sometimes testing
        // it only after a distant join. Fold just the indexed address.
        // Never use such a load to prove that another guard is redundant.
        Code::Mov_r8_rm8
            if test.op1_kind() == OpKind::Memory
                && test.op0_register().full_register() != Register::RSP =>
        {
            (None, cmp + 1)
        }
        _ => return None,
    };
    let mut pair = None;
    let (mut gs, mut index) = (None, None);
    // Walk definitions, never byte offsets. In particular the immediate in
    // SUB RSP,48h cannot be mistaken for a REX prefix on a following MOV.
    for i in (cmp.saturating_sub(12)..cmp).rev() {
        let op = &ins[i];
        if op.flow_control() != FlowControl::Next {
            return None;
        }
        if let Some((arr, idx)) = pair {
            if gs.is_none() && gs_load(op) && op.op0_register() == arr {
                gs = Some(i);
            } else if index.is_none()
                && index_load(op, t.index_rva)
                && op.op0_register().full_register() == idx
            {
                index = Some(i);
            } else if !independent(g, i, bit(arr) | bit(idx) | bit(block)) {
                return None;
            }
            if let (Some(_), Some(index)) = (gs, index) {
                if g.interior(i, hot, None) {
                    return None;
                }
                return Some(Guard {
                    start: i,
                    index,
                    cmp,
                    branch,
                    hot,
                    scratch: bit(arr) | bit(idx),
                    block,
                });
            }
        } else if op.op0_register() == block
            && op.memory_index_scale() == 8
            && op.memory_base().is_gpr64()
            && op.memory_index().is_gpr64()
            && op.memory_index() != op.memory_base()
            && op.memory_base() != Register::RSP
            && deref(op, op.memory_base(), op.memory_index())
        {
            pair = Some((op.memory_base(), op.memory_index()));
        } else {
            // Require the block load immediately before the comparison.
            return None;
        }
    }
    None
}

fn independent(g: &Graph<'_>, i: usize, regs: u32) -> bool {
    let op = &g.ins[i];
    matches!(op.mnemonic(), Mnemonic::Mov | Mnemonic::Lea)
        && op.op0_kind() == OpKind::Register
        && op.op0_register().is_gpr()
        && bit(op.op0_register()) & (regs | bit(Register::RSP)) == 0
        && !gs_load(op)
        && !g.touches(i, regs | bit(Register::RSP))
}

fn nops(dst: &mut [u8]) {
    const NOP: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0f, 0x1f, 0],
        &[0x0f, 0x1f, 0x40, 0],
        &[0x0f, 0x1f, 0x44, 0, 0],
        &[0x66, 0x0f, 0x1f, 0x44, 0, 0],
        &[0x0f, 0x1f, 0x80, 0, 0, 0, 0],
        &[0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
        &[0x66, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0],
    ];
    for chunk in dst.chunks_mut(9) {
        chunk.copy_from_slice(NOP[chunk.len() - 1]);
    }
}

/// MOV r64,gs:[58h] / MOV r64,[r64+slot*8]. No hidden scratch or flags.
fn load(dst: &mut [u8], reg: Register, slot: u32) -> Option<usize> {
    if !reg.is_gpr64() || reg == Register::RSP {
        return None;
    }
    let n = reg.number() as u8;
    let (hi, lo) = (n >> 3, n & 7);
    let disp = i32::try_from(slot.checked_mul(8)?).ok()?;
    let short = disp <= 127;
    let n = 12 + usize::from(lo == 4);
    let end = n + if short { 1 } else { 4 };
    if end > dst.len() {
        return None;
    }
    dst[..9].copy_from_slice(&[0x65, 0x48 | hi << 2, 0x8b, lo << 3 | 4, 0x25, 0x58, 0, 0, 0]);
    dst[9] = 0x48 | hi << 2 | hi;
    dst[10] = 0x8b;
    dst[11] = (if short { 0x40 } else { 0x80 }) | lo << 3 | lo;
    if lo == 4 {
        dst[12] = 0x24;
    }
    dst[n..end].copy_from_slice(&disp.to_le_bytes()[..end - n]);
    nops(&mut dst[end..]);
    Some(end)
}

/// When the array pointer itself is live, preserve both results of
/// the original redirect. The block must overwrite the zeroed CRT index.
/// MOV array,GS:[58h] / LEA array,[array+slot*8] / MOV block,[array].
fn keep_array(dst: &mut [u8], array: Register, block: Register, slot: u32) -> Option<()> {
    let base = array.number() as u8;
    let reg = block.number() as u8;
    // [RSP/R12] needs SIB, [RBP/R13] needs a displacement. Skip these
    // rather than assuming a three-byte dereference always fits.
    if matches!(base & 7, 4 | 5) || array == block || block == Register::RSP {
        return None;
    }
    let end = load(dst, array, slot)?;
    if end + 3 > dst.len() {
        return None;
    }
    dst[10] = 0x8d; // the same ModRM and displacement, now LEA
    dst[end..end + 3].copy_from_slice(&[
        0x48 | (reg >> 3) << 2 | (base >> 3),
        0x8b,
        (reg & 7) << 3 | (base & 7),
    ]);
    nops(&mut dst[end + 3..]);
    Some(())
}

/// Keep the first real check. Replace only the setup with a native load.
/// With intervening instructions, retain their original addresses, encode
/// the OS index directly and keep the original scaled load and GS access.
fn native(g: &mut Graph<'_>, a: Guard, code: &[u8], t: Target) -> Option<Edit> {
    let ins = g.ins;
    let dead = g.dead(a.cmp, a.scratch & !bit(a.block), t.init);
    let rva = ins[a.start].ip32();
    let offset = (rva - ins[0].ip32()) as usize;
    let len = (ins[a.cmp].ip32() - rva) as usize;
    let mut bytes = code[offset..offset + len].to_vec();
    if !dead {
        let deref = &ins[a.cmp - 1];
        if a.cmp - a.start != 3 || deref.memory_index() != a.block {
            return None;
        }
        keep_array(&mut bytes, deref.memory_base(), a.block, t.slot)?;
    } else if a.cmp - a.start == 3 {
        load(&mut bytes, a.block, t.slot)?;
    } else {
        let op = &ins[a.index];
        let at = (op.ip32() - rva) as usize;
        let dst = &mut bytes[at..at + op.len()];
        let n = op.op0_register().number() as u8;
        let hi = usize::from(n >= 8);
        if dst.len() < hi + 5 {
            return None;
        }
        if hi != 0 {
            dst[0] = 0x41;
        }
        dst[hi] = 0xb8 | (n & 7);
        dst[hi + 1..hi + 5].copy_from_slice(&t.slot.to_le_bytes());
        nops(&mut dst[hi + 5..]);
    }
    Some(Edit { rva, bytes })
}

fn rewrite(
    g: &mut Graph<'_>,
    a: Guard,
    code: &[u8],
    cold: bool,
    t: Target,
    stats: &mut Stats,
) -> Option<Edit> {
    let ins = g.ins;
    let h = a.hot;
    let Some(j) = a.branch else {
        let edit = native(g, a, code, t)?;
        stats.native_guards += 1;
        return Some(edit);
    };
    let cf = flags(&ins[a.cmp]);
    let setup = a.scratch | bit(a.block);
    let full = a.cmp - a.start == 3;
    let rva = ins[a.start].ip32();
    if !cold && full {
        let erased = (ins[j].mnemonic() == Mnemonic::Jne).then_some(h);
        if let Some(next) = ins.get(h + 1)
            && gs_load(&ins[h])
            && deref(next, ins[h].op0_register(), Register::None)
            && !g.interior(a.start, h + 2, erased)
            && g.dead(
                h + 2,
                ((setup | bit(ins[h].op0_register())) & !bit(next.op0_register())) | cf,
                t.init,
            )
        {
            let mut bytes = vec![0; (next.next_ip32() - rva) as usize];
            load(&mut bytes, next.op0_register(), t.slot)?;
            stats.guards_skipped += 1;
            stats.slide_inlined += 1;
            return Some(Edit { rva, bytes });
        }
        if g.dead(h, setup | cf, t.init) {
            let mut bytes = vec![0; (ins[h].ip32() - rva) as usize];
            nops(&mut bytes);
            stats.guards_skipped += 1;
            return Some(Edit { rva, bytes });
        }
    }
    let mut edit = native(g, a, code, t);
    if !cold && g.dead(h, cf, t.init) {
        let patch = edit.get_or_insert_with(|| Edit {
            rva: ins[a.cmp].ip32(),
            bytes: Vec::new(),
        });
        let begin = patch.bytes.len();
        patch.bytes.resize((ins[h].ip32() - patch.rva) as usize, 0);
        nops(&mut patch.bytes[begin..]);
        stats.cmp_je_nopped += 1;
    }
    if edit.as_ref().is_some_and(|e| e.rva == rva) {
        stats.native_guards += 1;
    }
    edit
}

pub(super) fn analyze(
    ins: &[Instruction],
    code: &[u8],
    prologue_end: u32,
    external: impl Fn(u32) -> bool,
    factory: &mut InstructionInfoFactory,
    t: Target,
    stats: &mut Stats,
    edits: &mut Vec<Edit>,
) {
    let Some(mut g) = Graph::new(ins, factory, external) else {
        return;
    };
    let mut guards = Vec::new();
    let mut hot = vec![false; ins.len()];
    for i in 3..ins.len().saturating_sub(2) {
        if let Some(a) = guard(&g, i, t)
            && ins[a.start].ip32() >= prologue_end
        {
            if let Some(j) = a.branch {
                hot[j] = true;
            }
            guards.push(a);
        }
    }
    if guards.is_empty() {
        return;
    }
    let cold = g.cold_paths(t.init, &hot);
    let mut end = prologue_end;
    for a in guards {
        if ins[a.start].ip32() < end {
            continue;
        }
        if let Some(edit) = rewrite(&mut g, a, code, cold[a.start], t, stats) {
            end = edit.end();
            edits.push(edit);
        }
    }
}
