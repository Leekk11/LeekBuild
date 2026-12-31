//! Optional read-only checks on local PE files. Never map either as executable code.
use super::hooks;
use larp_pe::ImageInfo;
use std::collections::HashSet;
use std::path::PathBuf;

const COUNT: usize = 84;

#[test]
fn render_and_ray_entry_ranges_are_distinct() {
    let mut entries = hooks();
    assert_eq!(entries.len(), COUNT);
    assert_eq!(super::rays::hooks().len(), 12);
    entries.sort_unstable_by_key(|entry| entry.rva);
    for pair in entries.windows(2) {
        assert!(pair[0].rva + pair[0].entry.len() <= pair[1].rva);
    }
}

fn data(variable: &str) -> Vec<u8> {
    let file = PathBuf::from(std::env::var_os(variable).expect(variable));
    std::fs::read(file).expect("read local PE file")
}

#[test]
#[ignore = "set LEEK_RETAIL_PE to the original retail executable"]
fn retail_render_entries_match_disk_image() {
    let bytes = data("LEEK_RETAIL_PE");
    let hash = blake3::hash(&bytes);
    assert_eq!(hash.to_hex().as_str(), crate::title::BUILD);
    let image = ImageInfo::parse(&bytes).unwrap();
    assert!(!image.is_dll());
    let entries = hooks();
    assert_eq!(entries.len(), COUNT);
    for entry in &entries {
        let rva = u32::try_from(entry.rva).unwrap();
        let last = rva.checked_add(u32::try_from(entry.entry.len() - 1).unwrap()).unwrap();
        let start = image.rva_to_file_offset(rva).expect("file-backed entry");
        let end = image.rva_to_file_offset(last).expect("file-backed end");
        assert!(image.sections.iter().any(|section| {
            section.characteristics & 0x2000_0000 != 0
                && rva >= section.rva
                && last - section.rva < section.file_size.min(section.virtual_size)
        }), "{} outside executable section", entry.name);
        assert_eq!(&bytes[start as usize..=end as usize], entry.entry, "{}", entry.name);
    }
    println!("{hash} — {} of {COUNT} Native entry signatures matched", entries.len());
}

/// Check literal references into the exact spans validated above. A mod may
/// also compute an address at runtime. This test cannot exclude that case.
#[test]
#[ignore = "set LEEK_RETAIL_PE and LEEK_BRIDGE_PE to the local files"]
fn bridge_has_no_direct_render_entry_references() {
    let original = data("LEEK_RETAIL_PE");
    assert_eq!(blake3::hash(&original).to_hex().as_str(), crate::title::BUILD);
    let base = ImageInfo::parse(&original).unwrap().image_base;
    let bytes = data("LEEK_BRIDGE_PE");
    let image = ImageInfo::parse(&bytes).unwrap();
    assert!(image.is_dll());
    let mut relative = HashSet::new();
    let mut absolute = HashSet::new();
    for entry in hooks() {
        for rva in entry.rva..entry.rva + entry.entry.len() {
            relative.insert((rva as u32).to_le_bytes());
            absolute.insert((base + rva as u64).to_le_bytes());
        }
    }
    let mut scanned = 0;
    for section in &image.sections {
        let offset = section.file_offset as usize;
        let length = section.file_size.min(section.virtual_size) as usize;
        if length == 0 { continue; }
        let contents = &bytes[offset..offset + length];
        assert!(!contents.windows(4).any(|word| relative.contains(word)), "RVA match in {}", section.name);
        assert!(!contents.windows(8).any(|word| absolute.contains(word)), "VA match in {}", section.name);
        scanned += 1;
    }
    assert!(scanned > 0);
    println!("Bridge {} — {scanned} file-backed sections, no direct RVA/VA references to {COUNT} entry ranges", blake3::hash(&bytes));
}
