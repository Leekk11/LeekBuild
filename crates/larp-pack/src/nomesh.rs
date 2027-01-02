//! Private forms retain the mesh program's title key and public bindings.
//! The producer is journaled last. A partial pair is never considered ready.

use super::*;
use larp_shader::nomesh::{Layout, linked_key};

pub(super) fn program(hash: u64, container: &[u8], native: &NativeProgram) -> Vec<Result<Made, Missing>> {
    let make = || {
        let translate = || emit::translate_nomesh(container).map_err(|e| e.to_string());
        let (cs, vs, layout) = match translate()? {
            (cs, _, _) if cs.unbounded_promoted_cbv().is_some() => emit::with_promote_cbvs_disabled(translate)?,
            pair => pair,
        };
        let made = |form, bindings, code| Made { hash, stage: Stage::Mesh, bindings, code, ours: false, form, note: None };
        Ok([
            made(UNPACK, layout.encode(), vs),
            made(PRODUCER, bindings::producer(&cs, native)?, cs.dxil),
        ])
    };
    match guarded(make) {
        Ok(pair) => pair.into_iter().map(Ok).collect(),
        Err(why) => vec![Err(Missing { hash, stage: Some(Stage::Mesh), why: format!("NoMesh: {why}") })],
    }
}

pub(super) fn prepare(pack: &mut Pack, check: Check<'_>) -> Result<(), String> {
    if !pack.list.contains_key(&(0, Stage::Compute, PREP)) {
        let prep = Made {
            hash: 0, stage: Stage::Compute, bindings: Vec::new(), code: guarded(|| Ok(emit::nomesh_prep()))?,
            ours: true, form: PREP, note: None,
        };
        check(&prep).map_err(|why| format!("NoMesh indirect kernel: {why}"))?;
        pack.put(0, &prep).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn kept(pack: &mut Pack, hash: u64) -> std::io::Result<Option<Vec<Made>>> {
    let mut out = Vec::new();
    for form in [UNPACK, PRODUCER] {
        let stage = Stage::Mesh;
        let Some(entry) = pack.list.get(&(hash, stage, form)) else { return Ok(None) };
        let mut bindings = vec![0; entry.bindings as usize];
        let mut code = vec![0; entry.code as usize];
        pack.file.seek(SeekFrom::Start(entry.at))?;
        pack.file.read_exact(&mut bindings)?;
        pack.file.read_exact(&mut code)?;
        if form == UNPACK && Layout::decode(&bindings).is_none() {
            pack.file.seek(SeekFrom::Start(pack.at))?;
            return Ok(None);
        }
        out.push(Made { hash, stage, bindings, code, form, ours: false, note: None });
    }
    pack.file.seek(SeekFrom::Start(pack.at))?;
    Ok(Some(out))
}

// As with hardware joined forms, group by the generic semantics the
// title compiled together, keeping only signatures until linking.
type Values = Vec<(String, u32, u8)>;

#[derive(Default)]
pub(super) struct Links {
    meshes: BTreeMap<u64, (Values, Vec<u8>, Layout)>,
    pixels: BTreeMap<Values, BTreeMap<u64, Vec<u8>>>,
}

pub(super) enum Candidate {
    Mesh(u64, Values, Vec<u8>, Layout),
    Pixel(Values, u64, Vec<u8>),
}

impl Links {
    pub(super) fn collect<'a>(hash: u64, container: &[u8], made: impl Iterator<Item = &'a Made>) -> Vec<Candidate> {
        made.filter_map(|m| match (m.form, m.stage) {
            (UNPACK, Stage::Mesh) => Some(Candidate::Mesh(
                hash, handed::declared(&m.code, true).ok()?, handed::signatures(&m.code).ok()?, Layout::decode(&m.bindings)?,
            )),
            (USUAL, Stage::Pixel | Stage::Quad) => Some(Candidate::Pixel(
                handed::declared(container, false).ok()?, linked_key(0, &m.code)?, handed::signatures(&m.code).ok()?,
            )),
            _ => None,
        }).collect()
    }

    pub(super) fn add(&mut self, values: Vec<Candidate>) {
        for value in values {
            match value {
                Candidate::Mesh(hash, declared, code, layout) => {
                    self.meshes.insert(hash, (declared, code, layout));
                }
                Candidate::Pixel(declared, key, code) => {
                    self.pixels.entry(declared).or_default().insert(key, code);
                }
            }
        }
    }

    pub(super) fn pairs(&self) -> Vec<Link<'_>> {
        let mut pairs = Vec::new();
        for (&hash, (values, vs, layout)) in &self.meshes {
            for (&signature, ps) in self.pixels.get(values).into_iter().flatten() {
                if needs_link(vs, ps) == Some(true) {
                    pairs.push(Link { hash, key: hash ^ signature, vs, ps, layout: *layout });
                }
            }
        }
        pairs
    }
}

/// VS/PS linkage is positional as well as semantic. Re-emit the unpack
/// shader when a pixel input is allocated to another register or column.
fn needs_link(vs: &[u8], ps: &[u8]) -> Option<bool> {
    let outputs = Container::parse(vs).ok()?.part(FourCC::OSG1)?.data;
    let inputs = Container::parse(ps).ok()?.part(FourCC::ISG1)?.data;
    let rows = |b: &[u8]| -> Option<BTreeMap<_, _>> {
        let word = |at: usize| Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?));
        let start = word(4)? as usize;
        let mut rows = BTreeMap::new();
        for i in 0..word(0)? as usize {
            let at = start + i * 32;
            if !matches!(word(at + 12)?, 0 | 1 | 2 | 3) { continue; }
            let name = b.get(word(at + 4)? as usize..)?.split(|&c| c == 0).next()?.to_ascii_lowercase();
            rows.insert((name, word(at + 8)?), (word(at + 20)?, *b.get(at + 24)?));
        }
        Some(rows)
    };
    let outputs = rows(outputs)?;
    Some(rows(inputs)?.iter().any(|(key, value)| outputs.get(key) != Some(value)))
}

pub(super) struct Link<'a> {
    hash: u64,
    key: u64,
    vs: &'a [u8],
    ps: &'a [u8],
    layout: Layout,
}

impl Link<'_> {
    pub(super) fn make(&self) -> Result<Made, Missing> {
        let code = guarded(|| emit::link_nomesh(self.vs, self.ps, self.layout).map_err(|e| e.to_string()))
            .map_err(|why| Missing { hash: self.hash, stage: Some(Stage::Mesh), why: format!("NoMesh vertex linkage: {why}") })?;
        Ok(Made { hash: self.key, stage: Stage::Mesh, bindings: Vec::new(), code, ours: false, form: LINKED, note: None })
    }
}
