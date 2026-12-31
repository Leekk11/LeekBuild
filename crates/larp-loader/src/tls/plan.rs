//! Build the complete plan from the original PE before changing a byte. The
//! mandatory one-instruction TLS relocation also covers leaf code outside
//! .pdata. Such gaps are never candidates for guard or load folding.

use anyhow::{Result, ensure};
use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory};
use larp_pe::layout::{data_directory_offset, dir, read_u32, read_u64};

use super::elide::{self, Edit, Target};
use super::{LOAD_LEN, Stats, THUNK_SIZE, rax_load};
use crate::PreparedImage;

#[cfg(test)]
mod verify;

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const INIT: u32 = 0x055d_b994;
const CALLBACK: u32 = 0x055d_d4f4;
const INDEX: u32 = 0x06e0_8b2c;
// BLAKE3 over all 53,246 original GS-load RVAs (little-endian, in order),
// including 195 leaf loads. Fail closed on an incomplete mandatory redirect.
const LOAD_RVAS: &str = "fe340508e6cee9f76b11f78388a17a2df143fe7ce4a5bda63690a95285720979";

// These ranges contain embedded jump tables, including tables shared across
// chained unwind entries. No TLS loads. Only for the exact above image and
// checked again by LOAD_RVAS. Do not decode table contents as instructions.
const MIXED: &[u32] = &[
    0x055e_b230,
    0x055f_36dc,
    0x055f_3ba1,
    0x0562_b8d0,
    0x0562_dd16,
    0x0562_e4ca,
    0x0563_5560,
    0x0563_7752,
    0x0564_71e8,
    0x0565_eff0,
];

fn exception_table(image: &PreparedImage) -> Option<&[u8]> {
    let data = &image.bytes;
    let at = data_directory_offset(data, dir::EXCEPTION)?;
    let rva = read_u32(data, at)?;
    let size = read_u32(data, at + 4)?;
    let section = image.info.sections.iter().find(|s| s.name == ".pdata")?;
    let end = rva.checked_add(size)?;
    if size == 0
        || !size.is_multiple_of(12)
        || rva < section.rva
        || end
            > section
                .rva
                .checked_add(section.virtual_size.min(section.file_size))?
    {
        return None;
    }
    let start = image.info.rva_to_file_offset(rva)? as usize;
    let rows = data.get(start..start.checked_add(size as usize)?)?;
    let mut prev = 0;
    for row in rows.chunks_exact(12) {
        let begin = read_u32(row, 0)?;
        let end = read_u32(row, 4)?;
        if begin < prev || begin >= end || end > image.info.size_of_image {
            return None;
        }
        prev = end;
    }
    Some(rows)
}

fn prologue_end(image: &PreparedImage, row: &[u8]) -> Option<u32> {
    let unwind = read_u32(row, 8)?;
    let at = image.info.rva_to_file_offset(unwind)? as usize;
    let header = image.bytes.get(at..at + 4)?;
    // Chained regions may be entered with another function's state.
    if header[0] & 7 != 1 || header[0] & 0x20 != 0 {
        return None;
    }
    let end = read_u32(row, 0)?.checked_add(u32::from(header[1]))?;
    (end < read_u32(row, 4)?).then_some(end)
}

/// The retail CRT leaf initializes R8, RCX, EDX=DLL_THREAD_ATTACH and
/// tail-jumps directly to the first callback. Do not search for a signature.
fn verified_target(
    image: &PreparedImage,
    section: u32,
    code: &[u8],
    index_rva: u32,
    slot: u32,
) -> Option<Target> {
    let tls = image.info.tls.as_ref()?;
    if tls.callback_rvas != [CALLBACK, 0x055e_2ebc] || index_rva != INDEX {
        return None;
    }
    let at = INIT.checked_sub(section)? as usize;
    let leaf = code.get(at..at + 14)?;
    if leaf[..10] != [0x45, 0x33, 0xc0, 0x33, 0xc9, 0x41, 0x8d, 0x50, 0x02, 0xe9] {
        return None;
    }
    let jump = Decoder::with_ip(64, &leaf[9..], u64::from(INIT + 9), DecoderOptions::NONE).decode();
    if jump.near_branch_target() != u64::from(CALLBACK) {
        return None;
    }
    Some(Target {
        init: INIT,
        index_rva,
        slot,
    })
}

#[derive(Default)]
pub(super) struct Plan {
    pub(super) loads: Vec<(u32, u8)>,
    pub edits: Vec<Edit>,
    pub stats: Stats,
    pub eager: bool,
}

/// One bit per byte of .text while loading only. Mark direct references
/// originating outside a function so a second entry cannot defeat its CFG.
struct Targets {
    start: u32,
    bits: Vec<u64>,
}

impl Targets {
    // Record address-taken code before proving a guard dominates its uses.
    // Include image-relative entries (switch and continuation tables) and
    // absolute pointers, using the on-disk preferred base before relocation.
    fn mark_data(&mut self, image: &PreparedImage) -> Result<()> {
        for section in image.info.sections.iter().filter(|s| s.name == ".rdata") {
            let start = section.file_offset as usize;
            let end = start + section.file_size.min(section.virtual_size) as usize;
            let bytes = image
                .bytes
                .get(start..end)
                .ok_or_else(|| anyhow::anyhow!("invalid TLS reference table"))?;
            for rva in bytes.chunks_exact(4) {
                self.mark(u64::from(read_u32(rva, 0).unwrap()));
            }
        }
        for (_, rva) in crate::prepare::dir64_relocations(&image.bytes, &image.info) {
            if let Some(offset) = image.info.rva_to_file_offset(rva)
                && let Some(va) = read_u64(&image.bytes, offset as usize)
                && let Some(target) = va.checked_sub(image.info.image_base)
            {
                self.mark(target);
            }
        }
        Ok(())
    }

    fn mark(&mut self, addr: u64) {
        if let Some(n) = addr.checked_sub(u64::from(self.start))
            && let Some(word) = self.bits.get_mut((n >> 6) as usize)
        {
            *word |= 1 << (n & 63);
        }
    }
    fn contains(&self, at: u32) -> bool {
        let n = at - self.start;
        self.bits[(n >> 6) as usize] & (1 << (n & 63)) != 0
    }
}

impl Plan {
    pub fn build(
        image: &PreparedImage,
        section: u32,
        code: &[u8],
        index_rva: u32,
        slot: u32,
        enabled: bool,
    ) -> Result<Self> {
        let mut plan = Plan::default();
        let retail = image.original_hash.to_hex().as_str() == RETAIL && section == 0x1000;
        let rows = exception_table(image);
        ensure!(
            rows.is_some() || !image.info.has_exception_table,
            "malformed TLS function table"
        );
        let rows = rows.unwrap_or_default();
        // Retail .text contains no DIR64 relocations. An earlier hook or
        // stale prepared DLL must not inherit the file's proof of identity.
        let t = (retail && enabled && !rows.is_empty())
            .then(|| verified_target(image, section, code, index_rva, slot))
            .flatten()
            .filter(|_| {
                image.info.rva_to_file_offset(section).is_some_and(|pos| {
                    let start = pos as usize;
                    image.bytes.get(start..start + code.len()) == Some(code)
                })
            });
        let mut targets = Targets {
            start: section,
            bits: if t.is_some() {
                vec![0; code.len().div_ceil(64)]
            } else {
                Vec::new()
            },
        };
        if t.is_some() {
            targets.mark_data(image)?;
        }
        let mut candidates = Vec::new();
        let end = section
            .checked_add(u32::try_from(code.len())?)
            .ok_or_else(|| anyhow::anyhow!("code section overflow"))?;
        let mut next = section;
        let slice = |a: u32, b: u32| &code[(a - section) as usize..(b - section) as usize];
        // All boundaries are PE RVAs. Decode the mandatory relocation sites
        // once, recording eligible functions for a second, local CFG pass.
        let mut visit = |a: u32, b: u32, row: Option<&[u8]>| {
            if a >= b {
                return;
            }
            if row.is_some() {
                plan.stats.functions += 1;
            }
            if retail && MIXED.contains(&a) {
                plan.stats.data_ranges += 1;
                return;
            }
            let mut decoder = Decoder::with_ip(64, slice(a, b), u64::from(a), DecoderOptions::NONE);
            let mut op = Instruction::default();
            let mut calls = 0;
            let first_load = plan.loads.len();
            let mut barrier = false;
            while decoder.can_decode() {
                decoder.decode_out(&mut op);
                if op.is_invalid() {
                    plan.stats.decoder_errors += 1;
                    barrier = true;
                    break;
                }
                if elide::gs_load(&op) {
                    plan.loads
                        .push((op.ip32(), op.op0_register().number() as u8));
                }
                if t.is_none() {
                    continue;
                }
                match op.flow_control() {
                    FlowControl::ConditionalBranch
                    | FlowControl::UnconditionalBranch
                    | FlowControl::Call => {
                        let dst = op.near_branch_target();
                        if dst < u64::from(a) || dst >= u64::from(b) {
                            targets.mark(dst);
                        }
                        if dst == u64::from(INIT) && op.is_call_near() {
                            calls += 1;
                        }
                    }
                    FlowControl::IndirectBranch => barrier = true,
                    _ => {}
                }
                if op.is_ip_rel_memory_operand() {
                    targets.mark(op.ip_rel_memory_address());
                }
            }
            plan.stats.calls += calls;
            if calls != 0 && row.is_some() {
                plan.stats.candidate_loads += plan.loads.len() - first_load;
            }
            if calls != 0
                && !barrier
                && let Some(prologue) = row.and_then(|r| prologue_end(image, r))
            {
                candidates.push((a, b, prologue));
            }
        };
        for row in rows.chunks_exact(12) {
            let a = read_u32(row, 0).unwrap();
            let b = read_u32(row, 4).unwrap();
            if a < section || b > end {
                continue;
            }
            visit(next, a, None);
            visit(a, b, Some(row));
            next = b;
        }
        visit(next, end, None);
        // A later MOV in the same range may still require relocation. Never
        // zero _tls_index with a partial inventory, even with folding off.
        ensure!(
            plan.stats.decoder_errors == 0,
            "undecodable static TLS code range"
        );
        if retail {
            let mut digest = blake3::Hasher::new();
            for (rva, _) in &plan.loads {
                digest.update(&rva.to_le_bytes());
            }
            ensure!(
                digest.finalize().to_hex().as_str() == LOAD_RVAS,
                "incomplete retail TLS relocation inventory"
            );
        }
        if let Some(t) = t {
            let mut factory = InstructionInfoFactory::new();
            let mut ins = Vec::new();
            for (a, b, prologue) in candidates {
                let body = slice(a, b);
                ins.clear();
                ins.extend(Decoder::with_ip(
                    64,
                    body,
                    u64::from(a),
                    DecoderOptions::NONE,
                ));
                elide::analyze(
                    &ins,
                    body,
                    prologue,
                    |at| targets.contains(at),
                    &mut factory,
                    t,
                    &mut plan.stats,
                    &mut plan.edits,
                );
            }
            plan.eager = !plan.edits.is_empty();
        }
        Ok(plan)
    }

    /// Validate every destination and rel32 before writing. Never scan new
    /// inline loads for relocation, including the first MOV of a slide.
    pub fn apply(&self, code: &mut [u8], section: u32, at: usize, thunks: usize) -> Result<usize> {
        let mut end = section;
        for edit in &self.edits {
            ensure!(
                edit.rva >= end && (edit.end() - section) as usize <= code.len(),
                "overlapping TLS edits"
            );
            end = edit.end();
        }
        let mut writes = Vec::with_capacity(self.loads.len());
        let mut edits = self.edits.iter().peekable();
        let mut next = section;
        for &(rva, reg) in &self.loads {
            ensure!(
                rva >= next && reg < 16 && reg != 4,
                "invalid TLS relocation"
            );
            next = rva
                .checked_add(LOAD_LEN as u32)
                .ok_or_else(|| anyhow::anyhow!("TLS load overflow"))?;
            ensure!(
                (next - section) as usize <= code.len(),
                "TLS load outside code"
            );
            while edits.peek().is_some_and(|edit| edit.end() <= rva) {
                edits.next();
            }
            if let Some(edit) = edits.peek()
                && edit.rva < next
            {
                ensure!(rva >= edit.rva && next <= edit.end(), "partial TLS load");
                continue;
            }
            let offset = (rva - section) as usize;
            let dst = thunks
                .checked_add(usize::from(reg) * THUNK_SIZE)
                .ok_or_else(|| anyhow::anyhow!("TLS thunk overflow"))?;
            let site = at
                .checked_add(offset)
                .ok_or_else(|| anyhow::anyhow!("TLS site address overflow"))?;
            let bytes =
                rax_load(site, 1, dst).ok_or_else(|| anyhow::anyhow!("TLS thunk outside rel32"))?;
            writes.push((offset, bytes));
        }
        for edit in &self.edits {
            code[(edit.rva - section) as usize..(edit.end() - section) as usize]
                .copy_from_slice(&edit.bytes);
        }
        for &(offset, bytes) in &writes {
            code[offset..offset + LOAD_LEN].copy_from_slice(&bytes);
        }
        Ok(writes.len())
    }
}
