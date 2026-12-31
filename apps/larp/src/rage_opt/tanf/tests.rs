use super::*;
use larp_pe::ImportEntry;

struct Fake(Resolution);
impl ImportResolver for Fake {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        assert!(dll == DLL || dll == "ucrtbase.dll");
        assert!(matches!(symbol, ImportSymbol::Name {name, ..} if name == "tanf"));
        self.0
    }
}

#[test]
fn fail_closed_on_wrong_import_prior_hook_or_unresolved_slot() {
    let module = ImportModule {
        dll: DLL.to_uppercase(),
        entries: vec![ImportEntry {
            symbol: ImportSymbol::Name {
                hint: 119,
                name: "tanf".into(),
            },
            iat_slot_rva: IAT,
        }],
    };
    let original = std::slice::from_ref(&module);
    let host = Fake(Resolution::Found {
        address: 0x1234,
        provenance: Provenance::Host,
    });
    let valid = |m: &[ImportModule]| verified_slot(m, &[], &JMP, &host, 0x1234);
    assert!(valid(original));
    assert!(!valid(&[]));
    assert!(!valid(&[module.clone(), module.clone()]));
    assert!(!verified_slot(original, original, &JMP, &host, 0x1234));
    for slot in [0, 0x1235, fast_tanf as *const () as usize] {
        assert!(!verified_slot(original, &[], &JMP, &host, slot));
    }
    for bad in [
        Resolution::Missing,
        Resolution::Found {
            address: 0x1234,
            provenance: Provenance::Hle,
        },
        Resolution::Found {
            address: 0x1234,
            provenance: Provenance::Title,
        },
    ] {
        assert!(!verified_slot(original, &[], &JMP, &Fake(bad), 0x1234));
    }
    for i in 0..JMP.len() {
        let mut wrong = JMP;
        wrong[i] ^= 1;
        assert!(!verified_slot(original, &[], &wrong, &host, 0x1234));
    }
    for sym in [
        ImportSymbol::Ordinal(119),
        ImportSymbol::Name {
            hint: 119,
            name: "atanf".into(),
        },
    ] {
        let mut wrong = module.clone();
        wrong.entries[0].symbol = sym;
        assert!(!valid(&[module.clone(), wrong.clone()]));
        assert!(!valid(&[wrong]));
    }
    let mut wrong = module.clone();
    wrong.entries[0].iat_slot_rva += 8;
    assert!(!valid(&[wrong]));
    for delta in -8..=8 {
        let mut alias = module.clone();
        alias.entries[0].symbol = ImportSymbol::Ordinal(119);
        alias.entries[0].iat_slot_rva = IAT.checked_add_signed(delta).unwrap();
        assert_eq!(valid(&[module.clone(), alias.clone()]), delta.abs() == 8);
        assert_eq!(
            verified_slot(original, &[alias], &JMP, &host, 0x1234),
            delta.abs() == 8
        );
    }
    let mut wrong = module;
    wrong.dll.push_str(".other");
    assert!(!valid(&[wrong]));
}

#[test]
fn retail_tanf_import_and_system32_binding_offline() {
    let Some(path) = std::env::var_os("GAMEFILE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(blake3::hash(&bytes).to_hex().as_str(), super::super::RETAIL);
    let pe = larp_pe::ImageInfo::parse(&bytes).unwrap();
    let offset = pe.rva_to_file_offset(THUNK as u32).unwrap() as usize;
    let thunk = &bytes[offset..offset + 6];
    let op = iced_x86::Decoder::with_ip(64, thunk, THUNK as u64, iced_x86::DecoderOptions::NONE)
        .decode();
    assert_eq!(op.mnemonic(), iced_x86::Mnemonic::Jmp);
    assert_eq!(op.ip_rel_memory_address(), u64::from(IAT));
    // Resolve only the host export. The retail file stays ordinary bytes.
    let resolver = larp_hle::HleResolver::new(larp_hle::HostPolicy::default());
    let symbol = ImportSymbol::Name {
        hint: 0,
        name: "tanf".into(),
    };
    let Resolution::Found {
        address,
        provenance: Provenance::Host,
    } = resolver.resolve("ucrtbase.dll", &symbol)
    else {
        panic!("system tanf unavailable");
    };
    assert!(verified_slot(
        &pe.imports,
        &pe.delay_imports,
        thunk,
        &resolver,
        address
    ));
    assert!(!verified_slot(
        &pe.imports,
        &pe.delay_imports,
        thunk,
        &resolver,
        address + 1
    ));
    eprintln!(
        "tanf: {DLL}!tanf, one IAT slot {IAT:#x}, thunk {THUNK:#x}, matches host ucrtbase!tanf"
    );
}

#[test]
fn ieee_special_cases_and_tiny_values_are_bit_exact() {
    let host = selected();
    for sign in [0, 0x8000_0000] {
        for bits in [0, 1, 2, 0x0040_0000, 0x007f_ffff, 0x0080_0000, 0x3980_0000] {
            let x = f32::from_bits(sign | bits);
            assert_eq!(fast_tanf(x).to_bits(), x.to_bits());
            // SAFETY: selected checked this processor's features.
            assert_eq!(unsafe { host(x) }.to_bits(), x.to_bits());
        }
        for bits in [0x7f80_0000, 0x7f80_0001, 0x7fc0_0000, 0x7fff_ffff] {
            assert!(fast_tanf(f32::from_bits(sign | bits)).is_nan());
            // SAFETY: same checked host entry.
            assert!(unsafe { host(f32::from_bits(sign | bits)) }.is_nan());
        }
    }
}

#[test]
fn within_one_ulp_across_dense_sweeps_poles_and_exponents() {
    let host = selected();
    let mut count = 0u64;
    let mut max_ulp = 0;
    let mut worst = (0.0, 0.0);
    let mut check = |x: f32| {
        let reference = f64::from(x).tan();
        let expected = reference as f32;
        let actual = fast_tanf(x);
        // SAFETY: selected checked this processor's features. Both math
        // entries must produce the same f32, including signed zero.
        assert_eq!(unsafe { host(x) }.to_bits(), actual.to_bits(), "{x:?}");
        assert!(
            expected.is_finite()
                && actual.is_finite()
                && expected.is_sign_negative() == actual.is_sign_negative(),
            "{x:?} -> {actual:?}, expected {expected:?}"
        );
        let ulp = actual.to_bits().abs_diff(expected.to_bits());
        assert!(
            ulp <= 1,
            "{x:?} -> {actual:?}, expected {expected:?}, {ulp} ULP"
        );
        max_ulp = max_ulp.max(ulp);
        let mag = expected.abs();
        // Use the spacing on the reference side at a power-of-two boundary.
        let next = if reference.abs() < f64::from(mag) {
            mag.to_bits() - 1
        } else {
            mag.to_bits() + 1
        };
        let step = (f64::from(f32::from_bits(next)) - f64::from(mag)).abs();
        let error = (f64::from(actual) - reference).abs() / step;
        if error > worst.0 {
            worst = (error, x);
        }
        count += 1;
    };
    for i in -200_000..=200_000 {
        check(i as f32 / 2000.0);
    }
    // Adjacent floats on both sides of every change of fast path.
    for x in [
        f32::from_bits(0x3980_0000),
        std::f32::consts::FRAC_PI_4,
        1_048_576.0,
    ] {
        for bits in x.to_bits() - 256..=x.to_bits() + 256 {
            check(f32::from_bits(bits));
            check(-f32::from_bits(bits));
        }
    }
    // Adjacent representable floats straddling poles in both directions.
    // Include every quadrant through the reduction limit, including zeros.
    for k in 1..=667_545 {
        let mid = ((k as f64 * std::f64::consts::FRAC_PI_2) as f32).to_bits();
        let radius = if k % 2 == 1 && k < 1024 { 256 } else { 1 };
        for bits in mid - radius..=mid + radius {
            let x = f32::from_bits(bits);
            check(x);
            check(-x);
        }
    }
    for exp in 1..=254 {
        let mid = exp << 23;
        for bits in mid - 2..=mid + 2 {
            let x = f32::from_bits(bits);
            check(x);
            check(-x);
        }
    }
    for bits in (1..0x0080_0000).step_by(113) {
        check(f32::from_bits(bits));
        check(-f32::from_bits(bits));
    }
    // Near-rounding ties found by a sweep of every representable angle
    // handled by the rational path. The first previously rounded away.
    for bits in [0x4543_0628, 0x4081_74dd] {
        let x = f32::from_bits(bits);
        check(x);
        check(-x);
        assert_eq!(fast_tanf(x), f64::from(x).tan() as f32);
    }
    for x in [f32::MAX, 1.0e10, 1.0e20, 1.0e30] {
        check(x);
        check(-x);
    }
    assert!(count >= 250_000);
    assert!(worst.0 <= 1.0, "{worst:?}");
    eprintln!(
        "tanf: {count} finite samples, max {max_ulp} ULP vs rounded f64::tan, {:.10} ULP vs f64 at {:?}",
        worst.0, worst.1
    );
}
