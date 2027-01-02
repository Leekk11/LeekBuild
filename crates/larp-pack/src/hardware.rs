//! 960df6e2c hashes the entire source text between the dynamic card and
//! settings fields in its recipe. Preserve that input only for the exact
//! revisions below. Any later edit automatically uses the new source,
//! invalidating hardware caches as before. NoMesh always hashes live text.
//!
//! The spans are the zero-context git hunks of this change (first line,
//! number of replacement lines, original text). Remove this compatibility
//! table at the next intentional hardware translator cache break.

type Span = (usize, usize, &'static str);

fn previous(source: &str, changes: &[Span]) -> String {
    let mut out = String::new();
    let mut lines = source.split_inclusive('\n');
    let mut at = 1;
    for &(start, count, original) in changes {
        out.extend(lines.by_ref().take(start - at));
        lines.by_ref().take(count).for_each(drop);
        out.push_str(original);
        at = start + count;
    }
    out.extend(lines);
    out
}

pub(super) fn sources(all: &[&str], no_mesh: bool, part: &mut impl FnMut(&[u8])) {
    for &source in all {
        if no_mesh {
            part(source.as_bytes());
            continue;
        }
        if source == include_str!("../../larp-shader-pack/src/nomesh.rs")
            || source == include_str!("../../larp-shader-pack/src/emit/nomesh.rs")
        {
            continue;
        }
        let Some((_, digest, changes)) = CHANGES.iter().find(|(file, _, _)| source == *file) else {
            part(source.as_bytes());
            continue;
        };
        let lf = source.replace("\r\n", "\n");
        if blake3::hash(lf.as_bytes()).to_hex().as_str() != *digest {
            part(source.as_bytes());
            continue;
        }
        let old = previous(&lf, changes);
        if lf.len() == source.len() {
            part(old.as_bytes());
        } else {
            part(old.replace('\n', "\r\n").as_bytes());
        }
    }
}

#[cfg(test)]
#[test]
fn nomesh_hardware_recipe_sources_match_960df6e2c() {
    let mut digest = blake3::Hasher::new();
    for files in [larp_shader::sources(), &super::MAKER[..]] {
        sources(files, false, &mut |bytes| {
            let lf = std::str::from_utf8(bytes).unwrap().replace("\r\n", "\n");
            digest.update(&(lf.len() as u64).to_le_bytes()).update(lf.as_bytes());
        });
    }
    assert_eq!(digest.finalize().to_hex().as_str(), "de7c1c25a81ae112751053b25d664370866519e4cf41209174e89c418dd0540b");
}

const CHANGES: &[(&str, &str, &[Span])] = &[
    (include_str!("bindings.rs"), "576fbcfcaf3b3a4db4c202849837396221ada46da0f5caa286594d783c9d6f4e", &[
        (72, 11, ""),
        (89, 1, ""),
        (97, 6, ""),
    ]),
    (include_str!("lib.rs"), "8b2a8e548ff6b6e4debda4c4045a9fcee3ac964c3c66fb9c0f4ee4748edd1aaa", &[
        (25, 3, ""),
        (60, 1, ""),
        (65, 3, "    fn also(&mut self) -> [(&'static str, &mut bool); 6] {\n        let Self { half, blackwell, rdna2, rx_9000, wine, no_rays, .. } = self;\n        [(\"half\", half), (\"blackwell\", blackwell), (\"rdna2\", rdna2), (\"rx9000\", rx_9000), (\"wine\", wine), (\"without-rays\", no_rays)]\n"),
        (257, 1, "    larp_shader::sources().iter().for_each(|s| part(s.as_bytes()));\n"),
        (259, 4, "    MAKER.iter().for_each(|s| part(s.as_bytes()));\n"),
        (377, 3, ""),
        (464, 1, ""),
        (474, 1, "        for container in containers.filter(|_| card.nvidia) {\n"),
        (482, 1, "        Self { pairs: handed, no_rays: card.no_rays }\n"),
        (705, 1, "            if key.2 != JOINED {\n"),
        (733, 1, "            if form != JOINED && !changed.contains(&hash) && !self.list.contains_key(&one.0) {\n"),
        (769, 3, ""),
        (857, 1, "        self.went.made[m.stage as usize] += usize::from(m.form == USUAL);\n"),
        (943, 4, ""),
        (965, 13, ""),
        (998, 11, "    if all.is_ok() {\n"),
        (1041, 1, "    const CARD: Card = Card { nvidia: true, amd: false, lanes: 32, half: true, blackwell: false, rdna2: false, rx_9000: false, wine: false, no_rays: false };\n"),
        (1047, 2, "        for card in [CARD, Card { no_rays: true, ..CARD }, Card { nvidia: false, amd: true, lanes: 64, ..Card::default() }, Card { nvidia: false, amd: false, lanes: 16, ..Card::default() }] {\n"),
        (1060, 2, "        let now = recipe(CARD);\n"),
        (1064, 1, "        part(CARD.to_string().as_bytes());\n"),
        (1067, 1, "        for name in [\"lib.rs\", \"bindings.rs\", \"handed.rs\", \"ours.rs\"] {\n"),
        (1072, 2, "        assert_eq!(now, recipe(CARD));\n        for card in [Card { no_rays: true, ..CARD }, Card { nvidia: false, amd: true, lanes: 64, ..CARD }] {\n"),
    ]),
    (include_str!("../../larp-shader-pack/src/emit/lower.rs"), "b03c6c1ec53117995f8504802506a6312d67179ab54210516405951579494428", &[
        (52, 1, ""),
        (5769, 1, ""),
        (7013, 3, "        if self.s.root_cbvs.iter().any(|r| r.0 >= super::shader::PROMOTED_CBV_BASE)\n"),
        (7025, 1, "        let root_cbvs: Vec<u8> = self.s.root_cbvs.iter().map(|r| r.0).collect();\n"),
        (7074, 1, "        let root_uavs = self.s.root_uavs.iter().map(|r| r.0).collect();\n"),
        (7224, 4, ""),
        (10305, 1, "        if tight || !fits(mesh) {\n"),
        (10334, 5, "        self.s\n            .op(e, \"setMeshOutputCounts\", Attr::NoUnwind, void, 168, &[v, p]);\n"),
        (10348, 12, ""),
        (10444, 7, ""),
        (21076, 14, ""),
        (21181, 14, ""),
    ]),
    (include_str!("../../larp-shader-pack/src/emit/meshcounts.rs"), "d7316f2f392cf8ec4d2b4c0aee57f02d8ea93c9f1e09d7f6614ae231c1c3ac4d", &[
        (77, 5, "                self.s.op(c, \"setMeshOutputCounts\", Attr::NoUnwind, void, 168, &[v, p]);\n"),
        (99, 5, "                self.s.op(c, \"setMeshOutputCounts\", Attr::NoUnwind, void, 168, &[v, p]);\n"),
    ]),
    (include_str!("../../larp-shader-pack/src/emit/mod.rs"), "a538c0d940c27c1fecc1265394849442eaa9ebc6b9b92275860ac94961e92059", &[
        (132, 2, ""),
    ]),
    (include_str!("../../larp-shader-pack/src/emit/shader.rs"), "bc63709d9b8fd7127901a27c74e3ff8a288470090f7c531ca1ed0bbdf03b41f8", &[
        (447, 5, ""),
        (571, 2, ""),
        (1139, 2, "        let fast_fp = super::shader_opt() & super::FAST_FP != 0;\n"),
        (1203, 1, ""),
        (1295, 8, ""),
        (1404, 1, "                    let rtas = super::sites::is_rtas_slot(slot);\n"),
    ]),
    (include_str!("../../larp-shader-pack/src/lib.rs"), "56c13aecb4b5745182b1640b46c168ab81c418674ecb451db98946a9d6eebc04", &[
        (17, 1, ""),
        (150, 1, ""),
        (174, 1, ""),
    ]),
];
