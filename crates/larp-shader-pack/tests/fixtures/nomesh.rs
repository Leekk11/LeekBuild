//! One synthetic wave32 GFX10 mesh program in the console XDAT format.

fn signature(name: &str, system: u32, comp: u32, mask: u32) -> Vec<u8> {
    let mut sig: Vec<_> = [1u32, 8, 0, 40, 0, system, comp, 0, mask, 0]
        .into_iter().flat_map(u32::to_le_bytes).collect();
    sig.extend(name.as_bytes());
    sig.push(0);
    sig
}

/// One full-screen triangle with uint COLOR0 = 32 * logical_group + 1.
/// Lanes 1..31 attempt to overdraw with other colors but set the cull bit.
/// The 33rd triangle has no writer and must also remain invisible.
pub fn mesh() -> Vec<u8> {
    program(false)
}

pub fn program(resources: bool) -> Vec<u8> {
    const RECORD: usize = 0x68;
    const IO: usize = RECORD + 0x54;
    const CODE: usize = IO + 0x45c;
    let mut payload = vec![0; CODE];
    payload[..8].copy_from_slice(&6u64.to_le_bytes());
    for slot in [0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48, 0x60] {
        let offset = if slot == 0x48 { RECORD as u64 } else { 0xdead_beef_dead_beef };
        payload[slot..slot + 8].copy_from_slice(&offset.to_le_bytes());
    }
    let vop = |opcode: u32, dst: u32, src0: u32, src1: u32| {
        (opcode << 25) | (dst << 17) | (src1 << 9) | src0
    };
    #[rustfmt::skip]
    let mut words = vec![
        0xd765_0000, 193 | (128 << 9), // v_mbcnt_lo_u32_b32 v0, -1, 0
        0x7e00_0505,                   // v_readfirstlane_b32 s0, v5 (group * 32)
        vop(0x1b, 1, 129, 0),          // x = lane & 1
        vop(0x1b, 2, 130, 0),          // y = lane & 2
        0x7e02_0d01, 0x7e04_0d02,      // v_cvt_f32_u32
        vop(0x08, 1, 246, 1),          // x *= 4
        vop(0x08, 2, 244, 2),          // y *= 2
        vop(0x03, 1, 243, 1),          // x -= 1
        vop(0x03, 2, 243, 2),          // y -= 1
        0x7e06_0280, 0x7e08_02f2,      // z = 0, w = 1.0
        0xf800_00cf, 0x0403_0201,      // exp pos0
        vop(0x25, 6, 0, 0),            // lane + group * 32
        vop(0x25, 6, 129, 6),          // + 1
        0xf800_0201, 6,                // exp param0 (per primitive)
        vop(0x25, 7, 193, 0),          // lane - 1
        vop(0x1b, 7, 255, 7), 0x8000_0000,
        vop(0x1d, 7, 255, 7), 0x8020_0400, // {0,1,2}, culled except lane zero
        0xf800_0941, 7,                // exp prim, done
        0xbf81_0000,                   // s_endpgm
    ];
    if resources {
        // Mesh user SGPRs start at s8. Read descriptor tables in s8, s10,
        // s12, s14 and feed every result into an exported component.
        let mut reads = Vec::new();
        for (src, dst, op) in [(8, 16, 2), (10, 20, 2), (12, 24, 3), (14, 32, 2)] {
            reads.push(0xbe80_0380 | (src + 1) << 16);
            reads.extend([0xf400_0000 | op << 18 | dst << 6 | (src >> 1), 125 << 25]);
        }
        reads.extend([
            0xf400_0000 | 8 << 18 | 36 << 6 | 8, 125 << 25, // s_buffer_load_dword s36, s[16:19]
            0xe000_0000 | 12 << 18, 0x8005_0800,            // buffer_load_dword v8, s[20:23]
            0xf000_0000 | 0x27 << 18 | 0x108, 8 << 21 | 6 << 16 | 9 << 8 | 1, // sample_lz
            vop(0x25, 1, 36, 1),
            vop(0x25, 2, 264, 2),
            vop(0x25, 3, 265, 3),
        ]);
        let at = words.iter().position(|&w| w == 0xf800_00cf).unwrap();
        words.splice(at..at, reads);
    }
    payload[RECORD..RECORD + 8].copy_from_slice(&(CODE as u64).to_le_bytes());
    payload[RECORD + 8..RECORD + 16].copy_from_slice(&(4 * words.len() as u64).to_le_bytes());
    payload[RECORD + 0x14] = 32;
    payload[RECORD + 0x50] = 10;
    let io = &mut payload[IO..];
    io[0xc8..0xce].copy_from_slice(&[6, 0, 128, 0, 0, 0]);
    io[0x188] = 1;
    io[0x448..0x450].copy_from_slice(&[32, 0, 3, 0, 33, 0, 0, 2]);
    payload.extend(words.into_iter().flat_map(u32::to_le_bytes));
    if resources {
        let layout = payload.len() as u64;
        payload[RECORD + 0x28..RECORD + 0x30].copy_from_slice(&layout.to_le_bytes());
        payload[RECORD + 0x30..RECORD + 0x38].copy_from_slice(&(layout + 80).to_le_bytes());
        payload[RECORD + 0x38] = 4;
        payload[RECORD + 0x3c] = 4;
        for slot in 0u32..4 {
            payload.extend([3, 0, 1, 0, 2 * slot | slot << 8].into_iter().flat_map(u32::to_le_bytes));
        }
        for (slot, (kind, width)) in [(2, 4), (0, 4), (0, 8), (1, 4)].into_iter().enumerate() {
            let slot = slot as u32;
            payload.extend([kind | 3 << 8, 0, 0, 0, width | (slot * 2) << 8 | slot << 16]
                .into_iter().flat_map(u32::to_le_bytes));
        }
    }
    let mut fssm = b"FSSM".to_vec();
    fssm.extend(0x101u32.to_le_bytes());
    fssm.extend((payload.len() as u64).to_le_bytes());
    fssm.extend(payload);
    let mut buf = vec![0; zlib_rs::compress_bound(fssm.len())];
    let (compressed, status) = zlib_rs::compress_slice(&mut buf, &fssm, Default::default());
    assert_eq!(status, zlib_rs::ReturnCode::Ok);
    let mut dxil = vec![0; 0x18];
    dxil[0] = 0x66;
    dxil[2] = 13;
    dxil.extend(b"XDAT");
    for word in [1, 0x24, 0x0d, 0x30, 24 + compressed.len() as u32] {
        dxil.extend(word.to_le_bytes());
    }
    dxil.extend(b"XBCH");
    dxil.extend(3u32.to_le_bytes());
    dxil.extend((compressed.len() as u64).to_le_bytes());
    dxil.extend((fssm.len() as u64).to_le_bytes());
    dxil.extend_from_slice(compressed);
    let mut container = vec![0; 44];
    container[..4].copy_from_slice(b"DXBC");
    container[20] = 1;
    container[28] = 3;
    for (i, (name, body)) in [
        (b"OSG1", signature("SV_Position", 1, 3, 15)),
        (b"PSG1", signature("COLOR", 0, 1, 1)),
        (b"DXIL", dxil),
    ].into_iter().enumerate() {
        let pos = container.len() as u32;
        container[32 + 4*i..36 + 4*i].copy_from_slice(&pos.to_le_bytes());
        container.extend(name);
        container.extend((body.len() as u32).to_le_bytes());
        container.extend(body);
    }
    let len = container.len() as u32;
    container[24..28].copy_from_slice(&len.to_le_bytes());
    container
}
