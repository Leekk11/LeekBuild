#[path = "fixtures/nomesh.rs"]
mod fixture;

use larp_shader_pack::{Container, DxilProgram, FourCC, HwStage, ShaderKind, emit};

#[test]
fn nomesh_keeps_cbv_raw_srv_texture_and_sampler() {
    let ms = fixture::program(true);
    let reference = emit::translate(&ms).unwrap();
    let (producer, _, _) = emit::translate_nomesh(&ms).unwrap();
    assert_eq!(producer.user_data, reference.user_data);
    assert_eq!(producer.root_cbvs, reference.root_cbvs);
    assert_eq!(producer.root_srvs, reference.root_srvs);
    assert_eq!(producer.promoted_table_srvs, reference.promoted_table_srvs);
    assert_eq!(producer.promoted_samplers, reference.promoted_samplers);
    assert!(!producer.constant_reads.is_empty());
    #[cfg(windows)]
    if let Some(path) = emit::validator::Validator::default_path() {
        emit::validator::Validator::load(Some(&path)).unwrap().validate(&mut producer.dxil.clone()).unwrap();
    }
    #[cfg(all(feature = "host", windows))]
    {
        let mut cs = producer;
        // The offline Host helper takes root CBVs for all bN in space1.
        // Actual draws bind b251 with the one group-base constant.
        cs.root_cbvs.push(251);
        cs.root_uavs.push(251);
        let host = emit::host::Host::new().unwrap();
        host.compute_pipeline(&cs).unwrap();
    }
}

#[test]
fn nomesh_exports_are_validated_before_lowering() {
    let ms = fixture::mesh();
    let part = |kind| Container::parse(&ms).unwrap().part(kind).unwrap().offset + 8;
    for (sig, offset, bad) in [
        (FourCC::OSG1, 0, u32::MAX),
        (FourCC::OSG1, 20, 0),
        (FourCC::OSG1, 24, 1),
        (FourCC::OSG1, 32, 7),
        (FourCC::PSG1, 32, 5),
        (FourCC::PSG1, 32, 0),
        (FourCC::PSG1, 28, 32),
    ] {
        let mut m = ms.clone();
        let at = part(sig) + offset;
        m[at..at + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(emit::translate_nomesh(&m).is_err(), "{sig:?} at {offset}");
    }
}

#[test]
fn nomesh_dxil_validates_and_leaves_ms_unchanged() {
    let ms = fixture::mesh();
    let reference = emit::translate(&ms).unwrap();
    let (cs, vs, layout) = emit::translate_nomesh(&ms).unwrap();
    assert_eq!(emit::translate(&ms).unwrap().dxil, reference.dxil);
    assert_eq!(cs.stage, HwStage::Cs);
    assert_eq!(cs.root_cbvs, reference.root_cbvs);
    assert_eq!(cs.root_uavs, reference.root_uavs);
    assert_eq!(cs.user_data, reference.user_data);
    assert_eq!((layout.max_vertices, layout.max_primitives, layout.vertex_rows, layout.primitive_rows), (3, 33, 1, 1));
    let mut pixel = vs.clone();
    let parsed_vs = Container::parse(&vs).unwrap();
    if let Some(old_isg) = parsed_vs.part(FourCC::ISG1) {
        pixel[old_isg.offset..old_isg.offset + 4].copy_from_slice(b"XXXX");
    }
    let sig_offset = parsed_vs.part(FourCC::OSG1).unwrap().offset;
    pixel[sig_offset..sig_offset + 4].copy_from_slice(b"ISG1");
    // Swap COLOR and SV_Position to exercise linkage by row.
    pixel[sig_offset + 36] = 1;
    pixel[sig_offset + 68] = 0;
    let linked = emit::link_nomesh(&vs, &pixel, layout).unwrap();
    #[cfg(windows)]
    let mut validator = emit::validator::Validator::default_path()
        .map(|p| emit::validator::Validator::load(Some(&p)).unwrap());
    for (bytes, expected) in [
        (cs.dxil, ShaderKind::Compute),
        (vs, ShaderKind::Vertex),
        (linked, ShaderKind::Vertex),
        (emit::nomesh_prep(), ShaderKind::Compute),
    ] {
        let c = Container::parse(&bytes).unwrap();
        let program = DxilProgram::parse(c.part(FourCC::DXIL).unwrap().data).unwrap();
        assert_eq!((program.kind, program.shader_model), (expected, (6, 6)));
        assert!(c.part(FourCC::PSG1).is_none());
        #[cfg(windows)]
        if let Some(v) = &mut validator {
            v.validate(&mut bytes.clone()).unwrap_or_else(|e| panic!("{expected:?}: {e}"));
        }
    }
}
