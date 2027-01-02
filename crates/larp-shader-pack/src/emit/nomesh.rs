//! NoMesh uses the normal mesh register, descriptor and instruction lowering.
//! Only the final exports and the host stage change. The group base affects
//! console addressing, while the private arena is always local to a chunk.

use super::bitcode::{Attr, Bin, Cast, Term, V, pred};
use super::container::SigElement;
use super::shader::Shader;
use super::{HostShader, meshexact, signature, translate, translated_program};
use crate::dxbc::u32_at;
use crate::native::StageIo;
use crate::nomesh::Layout;
use crate::{Container, FourCC, HwStage, ShaderError, ShaderError::Malformed};

pub(super) const SCRATCH: u8 = 251;

thread_local! {
    pub(super) static LAYOUT: std::cell::Cell<Option<Layout>> = const { std::cell::Cell::new(None) };
}

/// Check masks before the regular signature reader reduces them to widths.
fn exports(data: &[u8]) -> Result<Vec<SigElement>, ShaderError> {
    let (n, base) = (u32_at(data, 0)? as usize, u32_at(data, 4)? as usize);
    if n > 128 || base < 8 || data.len().saturating_sub(base) / 32 < n {
        return Err(Malformed("invalid mesh signature table"));
    }
    let mut occupied = [0u8; 32];
    for i in 0..n {
        let at = base + 32 * i;
        let mask = data[at + 24];
        if mask == 0 || mask > 15 || (mask >> mask.trailing_zeros()) + 1 != 1 << mask.count_ones() {
            return Err(Malformed("invalid mesh signature mask"));
        }
        let row = u32_at(data, at + 20)? as usize;
        if row >= 32 || occupied[row] & mask != 0 {
            return Err(Malformed("unallocated or overlapping mesh output"));
        }
        occupied[row] |= mask;
        let name = u32_at(data, at + 4)? as usize;
        if !data.get(name..).is_some_and(|s| s.first() != Some(&0) && s.contains(&0)) {
            return Err(Malformed("invalid mesh output name"));
        }
    }
    signature(data)
}

fn rows(elements: &[SigElement]) -> u32 {
    elements.iter().filter_map(|e| e.row).max().map_or(0, |row| row + 1)
}

fn outputs(c: &Container<'_>) -> Result<(Vec<SigElement>, u32, u32), ShaderError> {
    let mut vertex = exports(c.part(FourCC::OSG1).ok_or(Malformed("missing mesh OSG1"))?.data)?;
    let mut prim = c.part(FourCC::PSG1).map(|p| exports(p.data)).transpose()?.unwrap_or_default();
    let mut positions = vertex.iter().filter(|e| e.kind == 3);
    if !positions.next().is_some_and(|e| {
        e.name.eq_ignore_ascii_case("SV_Position") && e.index == 0 && e.cols == 4 && e.comp == 9 && !e.half
    }) || positions.next().is_some() {
        return Err(Malformed("mesh requires one float4 SV_Position"));
    }
    // As on the MS path, primitive culling travels with the index export.
    prim.retain(|e| !matches!(e.kind, 10 | 30));
    let (vr, pr) = (rows(&vertex), rows(&prim));
    if vr + pr > 32 || vertex.iter().any(|e| !matches!(e.kind, 0 | 3 | 6 | 7))
        || prim.iter().any(|e| e.kind != 0)
    {
        return Err(Malformed("unsupported flattened mesh signature"));
    }
    let modes = c.part(FourCC::PSV0).and_then(|part| super::psv_interps(part.data, false));
    for e in &mut vertex {
        e.interp = modes.as_ref().and_then(|m| m.get(&(true, e.row?, e.col, 0)).copied())
            .filter(|&m| m != 0)
            .unwrap_or(match (e.kind, e.comp) {
                (3, _) => 4,
                (_, 9) => 2,
                _ => 1,
            });
    }
    for e in &mut prim {
        e.interp = 1;
        e.row = e.row.map(|r| r + vr);
    }
    vertex.extend(prim);
    for (i, e) in vertex.iter().enumerate() {
        if vertex[..i].iter().any(|o| o.name.eq_ignore_ascii_case(&e.name) && e.index == o.index) {
            return Err(Malformed("duplicate mesh output semantic"));
        }
    }
    Ok((vertex, vr, pr))
}

/// The returned program retains the mesh stage's public bindings. Private
/// b251/u251 space1 are supplied by the recorder, outside the title's ABI.
pub fn translate_nomesh(container: &[u8]) -> Result<(HostShader, Vec<u8>, Layout), ShaderError> {
    let c = Container::parse(container)?;
    let native = translated_program(&c)?;
    let StageIo::Ms(ms) = &native.io else { return Err(Malformed("expected mesh program")) };
    if ms.threads == 0 || ms.threads > 128 || ms.topology != 2 || ms.lds_bytes > 32768
        || native.layout.iter().any(|p| p.slot == SCRATCH)
    {
        return Err(Malformed("unsupported NoMesh group, topology, LDS or private register collision"));
    }
    let (elements, vr, pr) = outputs(&c)?;
    let layout = Layout::new(ms.max_vertices, ms.max_primitives, vr, pr)
        .ok_or(Malformed("invalid mesh export limits"))?;
    let mut producer = crate::with_translation_setting(&LAYOUT, Some(layout), || {
        meshexact::with_mode(meshexact::MeshExact::Live, || translate(container))
    })?;
    producer.stage = HwStage::Cs;
    let pairs = elements.into_iter().map(|e| (e.clone(), e)).collect();
    Ok((producer, unpack(layout, pairs), layout))
}

/// Vertex linkage, unlike mesh linkage, also fixes the register and columns.
/// Re-emit just the unpack shader for mismatched PS inputs. Each tuple
/// associates the immutable scratch row with the required rasterizer row.
pub fn link_nomesh(container: &[u8], pixel: &[u8], layout: Layout) -> Result<Vec<u8>, ShaderError> {
    let c = Container::parse(container)?;
    let src = exports(c.part(FourCC::OSG1).ok_or(Malformed("missing unpack OSG1"))?.data)?;
    if Layout::new(layout.max_vertices, layout.max_primitives, layout.vertex_rows, layout.primitive_rows) != Some(layout)
        || rows(&src) > layout.vertex_rows + layout.primitive_rows
    {
        return Err(Malformed("invalid unpack layout"));
    }
    let ps = Container::parse(pixel)?;
    let input = ps.part(FourCC::ISG1).ok_or(Malformed("missing pixel ISG1"))?;
    let mut pairs = Vec::new();
    let mut occupied = [false; 32];
    let mut position = false;
    let modes = super::psv_interps(ps.part(FourCC::PSV0).map_or(&[][..], |p| p.data), true);
    for mut dst in signature(input.data)? {
        if matches!(dst.kind, 10 | 12 | 13 | 28) { continue; }
        let from = src.iter().find(|e| e.name.eq_ignore_ascii_case(&dst.name) && e.index == dst.index)
            .ok_or(Malformed("missing mesh semantic"))?;
        let row = dst.row.ok_or(Malformed("unallocated pixel input"))?;
        if row >= 32 || from.comp != dst.comp || from.kind != dst.kind || dst.cols > from.cols || dst.col + dst.cols > 4 {
            return Err(Malformed("incompatible mesh semantic"));
        }
        position |= dst.kind == 3;
        occupied[row as usize] = true;
        dst.interp = modes.as_ref().and_then(|m| m.get(&(true, row, dst.col, 0)).copied())
            .filter(|&m| m != 0)
            .unwrap_or(if dst.kind == 3 { 4 } else if from.comp == 9 && from.row < Some(layout.vertex_rows) { 2 } else { 1 });
        pairs.push((from.clone(), dst));
    }
    // Clip and cull distances affect rasterization even if the PS reads none.
    for from in src.iter().filter(|e| matches!(e.kind, 6 | 7) || e.kind == 3 && !position) {
        if pairs.iter().any(|(e, _)| e == from) { continue; }
        let row = occupied.iter().position(|v| !*v).ok_or(Malformed("full VS signature"))?;
        occupied[row] = true;
        let mut dst = from.clone();
        dst.row = Some(row as u32);
        dst.interp = if dst.kind == 3 { 4 } else { 2 };
        pairs.push((from.clone(), dst));
    }
    pairs.sort_by_key(|(_, e)| (e.row, e.col));
    Ok(unpack(layout, pairs))
}

pub(super) fn constant(s: &mut Shader, column: u32) -> V {
    let h = s.root_cbv_handle(SCRATCH);
    let zero = s.m.i32(0);
    let row = s.op(s.entry, "cbufferLoadLegacy.i32", Attr::ReadOnly, s.t.cbuf_ret, 59, &[h, zero]);
    s.m.extract(s.entry, row, column)
}

fn write(s: &mut Shader, b: usize, address: V, bits: V) {
    let h = s.root_uav_handle(SCRATCH);
    let (u, mask, align) = (s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4));
    s.op(b, "rawBufferStore.i32", Attr::NoUnwind, s.t.void, 140,
        &[h, address, u, bits, u, u, u, mask, align]);
}

fn bin(s: &mut Shader, b: usize, op: Bin, x: V, y: u32) -> V {
    let k = s.m.i32(y);
    s.m.bin(b, op, x, k)
}

pub(super) fn store(s: &mut Shader, b: usize, index: V, pitch: u32, offset: u32, bits: V) {
    let stride = s.scratch.expect("validated mesh exports").stride;
    let zero = s.m.i32(0);
    let group = s.op(s.entry, "groupId.i32", Attr::ReadNone, s.t.i32, 94, &[zero]);
    let base = bin(s, s.entry, Bin::Mul, group, stride);
    let delta = bin(s, b, Bin::Mul, index, pitch);
    let row = s.m.bin(b, Bin::Add, base, delta);
    let address = bin(s, b, Bin::Add, row, offset);
    write(s, b, address, bits);
}

fn read(s: &mut Shader, base: V, offset: u32) -> V {
    let b = s.entry;
    let address = bin(s, b, Bin::Add, base, offset);
    let h = s.root_srv_handle(SCRATCH);
    let (u, mask, align) = (s.m.undef(s.t.i32), s.m.i8(1), s.m.i32(4));
    let ty = s.m.named_struct("dx.types.ResRet.i32", vec![s.t.i32; 5]);
    let r = s.op(b, "rawBufferLoad.i32", Attr::ReadOnly, ty, 139, &[h, address, u, mask, align]);
    s.m.extract(b, r, 0)
}

fn unpack(layout: Layout, elements: Vec<(SigElement, SigElement)>) -> Vec<u8> {
    let mut s = Shader::new(false);
    s.scratch_srv = true;
    let b = s.entry;
    s.inputs.push(SigElement {
        name: "SV_VertexID".into(), index: 0, kind: 1, comp: 5, interp: 0,
        row: Some(0), col: 0, cols: 1, usage: 1, half: false,
    });
    let (z, col, u) = (s.m.i32(0), s.m.i8(0), s.m.undef(s.t.i32));
    let id = s.op(b, "loadInput.i32", Attr::ReadNone, s.t.i32, 4, &[z, z, col, u]);
    let triangle = bin(&mut s, b, Bin::UDiv, id, 3);
    let group = bin(&mut s, b, Bin::UDiv, triangle, layout.max_primitives);
    let prim = bin(&mut s, b, Bin::URem, triangle, layout.max_primitives);
    let base = bin(&mut s, b, Bin::Mul, group, layout.stride);
    let vertices = read(&mut s, base, 0);
    let primitives = read(&mut s, base, 4);
    let index = bin(&mut s, b, Bin::Mul, prim, 4);
    let indices = s.m.bin(b, Bin::Add, base, index);
    let packed = read(&mut s, indices, layout.indices);
    let corner = bin(&mut s, b, Bin::URem, id, 3);
    let shift = bin(&mut s, b, Bin::Mul, corner, 8);
    let shifted = s.m.bin(b, Bin::LShr, packed, shift);
    let vertex = bin(&mut s, b, Bin::And, shifted, 255);
    let pruned = s.m.cmp(b, pred::IUGE, prim, primitives);
    let culled = s.m.cmp(b, pred::SLT, packed, z);
    let outside = s.m.cmp(b, pred::IUGE, vertex, vertices);
    let skip = s.m.bin(b, Bin::Or, pruned, culled);
    let skip = s.m.bin(b, Bin::Or, skip, outside);
    // Never form a load past the group even when the arena contains stale
    // index bytes from a larger preceding draw.
    let vertex = s.m.select(b, skip, z, vertex);
    let vo = bin(&mut s, b, Bin::Mul, vertex, layout.vertex_rows * 16);
    let po = bin(&mut s, b, Bin::Mul, prim, layout.primitive_rows * 16);
    let vbase = s.m.bin(b, Bin::Add, base, vo);
    let pbase = s.m.bin(b, Bin::Add, base, po);
    for (i, (source, mut el)) in elements.into_iter().enumerate() {
        let row = source.row.expect("validated signature");
        let (src, offset) = if row < layout.vertex_rows {
            (vbase, layout.vertices + row * 16)
        } else {
            (pbase, layout.primitives + (row - layout.vertex_rows) * 16)
        };
        for channel in 0..el.cols {
            let word = read(&mut s, src, offset + 4 * u32::from(source.col + channel));
            let bits = if el.kind == 3 { s.m.select(b, skip, z, word) } else { word };
            let (op, value) = if el.comp == 9 {
                ("storeOutput.f32", s.m.cast(b, Cast::Bitcast, bits, s.t.f32))
            } else {
                ("storeOutput.i32", bits)
            };
            let args = [s.m.i32(i as u32), z, s.m.i8(channel), value];
            s.op(b, op, Attr::NoUnwind, s.t.void, 5, &args);
        }
        el.usage = (1 << el.cols) - 1;
        s.outputs.push(el);
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}

/// Convert an untrusted 1-D DispatchMesh argument to a bounded dispatch,
/// a triangle-list draw and a clamp flag, all produced on the GPU.
pub fn nomesh_prep() -> Vec<u8> {
    let mut s = Shader::new(false);
    s.scratch_srv = true;
    s.threads = Some([1, 1, 1]);
    let b = s.entry;
    let (z, one) = (s.m.i32(0), s.m.i32(1));
    let offset = constant(&mut s, 2);
    let x = read(&mut s, offset, 0);
    let y = read(&mut s, offset, 4);
    let z_dim = read(&mut s, offset, 8);
    let capacity = constant(&mut s, 0);
    let vertices = constant(&mut s, 1);
    let y_ok = s.m.cmp(b, pred::EQ, y, one);
    let z_ok = s.m.cmp(b, pred::EQ, z_dim, one);
    let valid = s.m.bin(b, Bin::And, y_ok, z_ok);
    let clamp = s.m.cmp(b, pred::IUGT, x, capacity);
    let groups = s.m.select(b, clamp, capacity, x);
    let groups = s.m.select(b, valid, groups, z);
    let count = s.m.bin(b, Bin::Mul, groups, vertices);
    let flag = s.m.select(b, clamp, one, z);
    let flag = s.m.select(b, valid, flag, one);
    for (i, bits) in [groups, one, one, count, one, z, z, flag].into_iter().enumerate() {
        let addr = s.m.i32(i as u32 * 4);
        write(&mut s, b, addr, bits);
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}
