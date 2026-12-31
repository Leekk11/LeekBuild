//! Native form 3. Keep the console's rows intact while resolving its exports and
//! interpolations. Only the DXIL operations and final signatures use the shorter
//! integer columns, two binary16 values per uint, low half first.
use super::{Attr, Bin, Lower, SigElement, V, Value, Why, flags};

thread_local! {
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(in crate::emit) fn with_packed<T>(f: impl FnOnce() -> T) -> T {
    crate::with_translation_setting(&ENABLED, true, f)
}

pub(super) fn enabled() -> bool {
    ENABLED.get()
}

pub(super) fn packs(e: &SigElement) -> bool {
    e.kind == 0 && e.half && e.comp == 9
}

/// A flat uint cannot share a register with an interpolated element. D3D12
/// links mesh to pixel by semantic. Keep ordinary elements in place and put
/// packed ones into free rows, preserving the original element IDs in DXIL.
pub(super) fn signature(elements: &mut [SigElement]) -> Result<(), Why> {
    let mut used = [0u8; 32];
    for e in elements.iter().filter(|e| !packs(e)) {
        if let Some(row) = e.row {
            *used
                .get_mut(row as usize)
                .ok_or("signature exceeds 32 rows")? = 4;
        }
    }
    for e in elements.iter_mut().filter(|e| packs(e)) {
        let cols = e.cols.div_ceil(2);
        let row = used
            .iter()
            .position(|&n| n + cols <= 4)
            .ok_or("no free row for packed halves")?;
        e.row = Some(row as u32);
        e.col = used[row];
        used[row] += cols;
        e.cols = cols;
        e.comp = 5; // uint
        e.half = false;
        e.interp = 1; // nointerpolation
        e.usage = u8::from(e.usage & 3 != 0) | (u8::from(e.usage & 12 != 0) << 1);
    }
    Ok(())
}

impl Lower<'_> {
    /// The console can export two halves from one VGPR, or each from the low
    /// half of a different VGPR. Gather only values under the same export guard.
    pub(super) fn packed_output(
        &mut self,
        stores: &[(usize, u8, Value, Option<bool>)],
        id: usize,
        col: u8,
    ) -> Result<Option<V>, Why> {
        let source = |channel| {
            stores
                .iter()
                .find(|s| s.0 == id && s.1 == channel)
                .and_then(|s| s.3.map(|high| (s.2, high)))
                .ok_or("packed output split between different exports")
        };
        if col % 2 == 1 {
            source(col - 1)?;
            return Ok(None);
        }
        let (lo, high) = source(col)?;
        let mut x = self.i32_of(lo)?;
        let shift = self.s.m.i32(16);
        if high {
            x = self.s.m.bin(self.cur, Bin::LShr, x, shift);
        }
        let mask = self.s.m.i32(0xffff);
        let bottom = self.s.m.bin(self.cur, Bin::And, x, mask);
        if col + 1 == self.s.outputs[id].cols {
            return Ok(Some(bottom));
        }
        let (hi, high) = source(col + 1)?;
        let y = self.i32_of(hi)?;
        let top = if high {
            let mask = self.s.m.i32(0xffff0000);
            self.s.m.bin(self.cur, Bin::And, y, mask)
        } else {
            self.s.m.bin(self.cur, Bin::Shl, y, shift)
        };
        Ok(Some(self.s.m.bin(self.cur, Bin::Or, bottom, top)))
    }

    /// Decode a channel at one triangle corner. Flat reads use the provoking
    /// vertex directly. All other reads are weighted only after conversion.
    pub(super) fn packed_input(&mut self, id: usize, col: u8, vertex: Option<u8>) -> V {
        self.s.inputs[id].usage |= 1 << col;
        let entry = self.s.entry;
        let (name, op, last) = match vertex {
            Some(k) => {
                self.s.flags |= flags::BARYCENTRICS;
                ("attributeAtVertex.i32", 137, self.s.m.i8(k))
            }
            None => ("loadInput.i32", 4, self.s.m.undef(self.s.t.i32)),
        };
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col / 2),
            last,
        ];
        let mut word = self
            .s
            .op(entry, name, Attr::ReadNone, self.s.t.i32, op, &args);
        if col % 2 == 1 {
            let shift = self.s.m.i32(16);
            word = self.s.m.bin(entry, Bin::LShr, word, shift);
        }
        self.s.op(
            entry,
            "legacyF16ToF32",
            Attr::ReadNone,
            self.s.t.f32,
            131,
            &[word],
        )
    }
}
