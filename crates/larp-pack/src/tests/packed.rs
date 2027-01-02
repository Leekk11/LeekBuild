//! Synthetic GFX10 programs exercise both sides of a packed pair without game files.
use super::*;
use crate::handed::tests::{part, parts};

/// Build one XDAT native program, using the FSSM layout read by larp-shader-pack.
fn program_part(mesh: bool, words: &[u32]) -> Vec<u8> {
    const RECORD: usize = 0x68;
    const IO: usize = RECORD + 0x54;
    let code = IO + if mesh { 0x45c } else { 0x14c + 8 * 404 };
    let mut payload = vec![0; code];
    payload[..8].copy_from_slice(&6u64.to_le_bytes());
    for slot in [0x08, 0x10, 0x18, 0x20, 0x28, 0x30, 0x48, 0x60] {
        let offset = if slot == if mesh { 0x48 } else { 0x30 } {
            RECORD as u64
        } else {
            0xdead_beef_dead_beef
        };
        payload[slot..slot + 8].copy_from_slice(&offset.to_le_bytes());
    }
    payload[RECORD..RECORD + 8].copy_from_slice(&(code as u64).to_le_bytes());
    payload[RECORD + 8..RECORD + 16].copy_from_slice(&(4 * words.len() as u64).to_le_bytes());
    payload[RECORD + 0x14] = 32; // wave32
    payload[RECORD + 0x50] = 8; // VGPRs
    let io = &mut payload[IO..];
    if mesh {
        // COLOR0 is a half4 in two VGPRs. TEXCOORD0 and TEXCOORD1 are full precision.
        io[0xc8..0xda].copy_from_slice(&[6, 1, 0, 1, 0, 3, 6, 2, 1, 2, 0, 0, 6, 3, 2, 3, 0, 0]);
        io[0x188] = 3;
        io[0x448..0x450].copy_from_slice(&[32, 0, 32, 0, 32, 0, 0, 2]);
    } else {
        io[0x24..0x2c].copy_from_slice(&[6, 1, 15, 0, 0, 1, 0, 0x18]);
        io[0x124] = 1;
        io[0x134] = 2; // perspective center, v0 and v1
        io[0x13c] = 1; // MRT0.x
        for patch in io[0x14c..].chunks_exact_mut(404) {
            patch[..4].fill(0xff);
        }
    }
    payload.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    let mut fssm = b"FSSM".to_vec();
    fssm.extend(0x101u32.to_le_bytes());
    fssm.extend((payload.len() as u64).to_le_bytes());
    fssm.extend(payload);
    let mut buf = vec![0; zlib_rs::compress_bound(fssm.len())];
    let (compressed, status) =
        zlib_rs::compress_slice(&mut buf, &fssm, zlib_rs::DeflateConfig::new(1));
    assert_eq!(status, zlib_rs::ReturnCode::Ok);
    let mut data = vec![0; 0x18];
    data[0] = 0x66;
    data[2] = if mesh { 13 } else { 0 };
    data.extend(b"XDAT");
    for w in [1, 0x24, 0x0d, 0x30, 24 + compressed.len() as u32] {
        data.extend(w.to_le_bytes());
    }
    data.extend(b"XBCH");
    data.extend(3u32.to_le_bytes());
    data.extend((compressed.len() as u64).to_le_bytes());
    data.extend((fssm.len() as u64).to_le_bytes());
    data.extend_from_slice(compressed);
    data
}

fn shaders() -> [(u64, Vec<u8>); 2] {
    let mut values = part(&[
        ("SV_Position", 0, 1, 0, 15, 0),
        ("COLOR", 0, 0, 1, 15, 0),
        ("TEXCOORD", 0, 0, 2, 15, 0),
        ("TEXCOORD", 1, 0, 3, 1, 0),
    ]);
    values[8 + 32 + 16] = 6;
    let target = part(&[("SV_Target", 0, 64, 0, 1, 0)]);
    #[rustfmt::skip]
    let ms = program_part(true, &[
        0x7e00_02ff, 0x4000_3c00, // v_mov_b32 v0, halves(1, 2)
        0x7e02_02ff, 0x4400_4200, // v_mov_b32 v1, halves(3, 4)
        0xf800_00cf, 0,          // exp pos0
        0xf800_0203, 0x100,      // exp param0, v0, v1
        0xf800_021f, 0,          // exp param1
        0xf800_0221, 0,          // exp param2
        0xf800_0941, 0,          // exp prim, done
        0xbf81_0000,             // s_endpgm
    ]);
    #[rustfmt::skip]
    let ps = program_part(false, &[
        0xd742_0002, 0x140 | (256 << 9),               // v_interp_p1ll_f16 v2, COLOR0.w, v0
        0xd75a_0003, 0x140 | (257 << 9) | (258 << 18), // v_interp_p2_f16 v3, COLOR0.w, v1, v2
        0x7e08_1703,                                 // v_cvt_f32_f16 v4, v3
        0xf800_1801, 4,                              // exp mrt0.x, v4, done
        0xbf81_0000,
    ]);
    let mesh = parts(&[(b"OSG1", &values), (b"DXIL", &ms)]);
    let pixel = parts(&[(b"ISG1", &values), (b"OSG1", &target), (b"DXIL", &ps)]);
    [mesh, pixel].map(|c| (hash(&c), c))
}

#[test]
fn nomesh_private_forms_validate_and_never_serialize_an_ms() {
    let _guard = CARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let at = Folder::new("nomesh");
    let out = at.0.join("render.pack");
    let card = Card { no_mesh: true, ..CARD };
    let programs = shaders();
    let went = make(&programs, card, &at.0, &out, 1, None, &|_| Ok(()), &|_, _| {}).unwrap();
    assert!(went.missing.is_empty(), "{:?}", went.missing);
    assert_eq!((went.packed, went.joined, went.made[Stage::Mesh as usize]), (0, 0, 1));
    let bytes = std::fs::read(out).unwrap();
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let mut found = BTreeSet::new();
    #[cfg(windows)]
    let mut validator = emit::validator::Validator::default_path()
        .map(|p| emit::validator::Validator::load(Some(&p)).unwrap());
    for row in bytes[HEAD as usize..].chunks_exact(ENTRY as usize).take(count as usize) {
        let ((hash, stage, form), entry) = Entry::read(row.try_into().unwrap()).unwrap();
        let start = entry.at as usize;
        let payload = &bytes[start..start + entry.bindings as usize + entry.code as usize];
        let (bindings, code) = payload.split_at(entry.bindings as usize);
        assert_eq!(entry.mark, mark(bindings, code));
        #[cfg(windows)]
        if let Some(v) = &mut validator {
            v.validate(&mut code.to_vec()).unwrap_or_else(|e| panic!("{stage:?}, form {form}: {e}"));
        }
        let dxil = Container::parse(code).unwrap().part(FourCC::DXIL).unwrap().data;
        let model = u32::from_le_bytes(dxil[..4].try_into().unwrap());
        match (stage, form) {
            (Stage::Mesh, PRODUCER) => {
                assert_eq!(hash, programs[0].0);
                assert_eq!(model, 0x50066);
                assert_eq!(&bindings[..8], b"VSH5\x06\0\0\0");
            }
            (Stage::Mesh, UNPACK) => {
                assert_eq!(hash, programs[0].0);
                assert_eq!(model, 0x10066);
                let layout = larp_shader::nomesh::Layout::decode(bindings).unwrap();
                assert_eq!((layout.max_vertices, layout.max_primitives, layout.vertex_rows), (32, 32, 4));
            }
            (Stage::Mesh, LINKED) => assert_eq!(model, 0x10066),
            (Stage::Compute, PREP) => assert_eq!((hash, model), (0, 0x50066)),
            (Stage::Pixel | Stage::Quad, USUAL) => assert_eq!(model, 0x66),
            _ => panic!("unexpected {stage:?} form {form}"),
        }
        found.insert(form);
    }
    assert!(found.is_superset(&BTreeSet::from([PRODUCER, UNPACK, PREP, USUAL])));
}

#[test]
fn native_pair_has_valid_packed_mesh_pixel_and_masked_pixel_code() {
    let _guard = CARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let at = Folder::new("packed");
    let out = at.0.join("render.pack");
    let went = make(
        &shaders(),
        CARD,
        &at.0,
        &out,
        1,
        None,
        &|_| Ok(()),
        &|_, _| {},
    )
    .unwrap();
    assert!(went.missing.is_empty(), "{:?}", went.missing);
    assert_eq!(went.packed, 3);
    let file = std::fs::read(out).unwrap();
    assert_eq!(u32::from_le_bytes(file[8..12].try_into().unwrap()), 6);
    let mut stages = BTreeSet::new();
    #[cfg(windows)]
    let mut validator = emit::validator::Validator::default_path()
        .map(|p| emit::validator::Validator::load(Some(&p)).unwrap());
    for row in file[HEAD as usize..].chunks_exact(ENTRY as usize).take(6) {
        let ((_, stage, form), entry) = Entry::read(row.try_into().unwrap()).unwrap();
        assert!(stages.insert((stage, form)));
        let packed = form == PACKED;
        assert_eq!(entry.bindings == 0, packed);
        let start = entry.at as usize + entry.bindings as usize;
        let code = &file[start..start + entry.code as usize];
        #[cfg(windows)]
        if let Some(v) = &mut validator {
            v.validate(&mut code.to_vec())
                .unwrap_or_else(|e| panic!("{stage:?}, form {form}: {e}"));
        }
        let signature = if stage == Stage::Mesh {
            FourCC::OSG1
        } else {
            FourCC::ISG1
        };
        let sig = Container::parse(code)
            .unwrap()
            .part(signature)
            .unwrap()
            .data;
        // Original interpolated float4 becomes a flat uint2. The high half of
        // its second word is consumed by both pixel variants through barycentrics.
        let color = 8 + 32;
        assert_eq!(
            (sig[color + 16], sig[color + 24]),
            if packed { (1, 3) } else { (3, 15) }
        );
        if stage != Stage::Mesh && packed {
            assert_eq!(sig[color + 25], 2);
            assert!(sig.windows(16).any(|s| s == b"SV_Barycentrics\0"));
        }
    }
    for stage in [Stage::Mesh, Stage::Pixel, Stage::Quad] {
        assert!(stages.contains(&(stage, USUAL)) && stages.contains(&(stage, PACKED)));
    }
}
