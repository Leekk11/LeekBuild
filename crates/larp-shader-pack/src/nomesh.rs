//! Wire format shared by the Native translator, pack reader and recorder.
//! All offsets are bytes from the start of one group. The first two words
//! count vertices and primitives. Each index word packs three u8 indices
//! and bit 31 marks a culled triangle. Rows contain four raw 32-bit lanes.

/// Private pack forms. Mesh programs keep their title hash and logical
/// stage. One prep kernel at (hash 0, Compute) also identifies this ABI.
pub const PRODUCER: u8 = 96;
pub const UNPACK: u8 = 97;
pub const PREP: u8 = 98;
pub const LINKED: u8 = 99;

/// Link variants are keyed by the actual PS input signature. Color and
/// masked pixel programs can share one VS when their signatures coincide.
pub fn linked_key(hash: u64, pixel: &[u8]) -> Option<u64> {
    let word = |at: usize| Some(u32::from_le_bytes(*pixel.get(at..)?.first_chunk()?) as usize);
    let count = word(28)?;
    let table = pixel.get(32..)?.get(..count.checked_mul(4)?)?;
    for bytes in table.as_chunks::<4>().0 {
        let at = u32::from_le_bytes(*bytes) as usize;
        let part = pixel.get(at..)?;
        if part.starts_with(b"ISG1") {
            let size = word(at.checked_add(4)?)?;
            let digest = blake3::hash(part.get(8..)?.get(..size)?);
            return Some(hash ^ u64::from_le_bytes(*digest.as_bytes().first_chunk()?));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    pub max_vertices: u32,
    pub max_primitives: u32,
    pub vertex_rows: u32,
    pub primitive_rows: u32,
    pub indices: u32,
    pub vertices: u32,
    pub primitives: u32,
    pub stride: u32,
}

impl Layout {
    pub fn new(max_vertices: u32, max_primitives: u32, vertex_rows: u32, primitive_rows: u32) -> Option<Self> {
        if !(1..=256).contains(&max_vertices) || !(1..=256).contains(&max_primitives)
            || !(1..=32).contains(&vertex_rows) || primitive_rows > 32 {
            return None;
        }
        let indices = 16u32;
        let vertices = indices.checked_add(max_primitives.checked_mul(4)?)?.checked_next_multiple_of(16)?;
        let primitives = vertices.checked_add(max_vertices.checked_mul(vertex_rows)?.checked_mul(16)?)?;
        let stride = primitives.checked_add(max_primitives.checked_mul(primitive_rows)?.checked_mul(16)?)?.checked_next_multiple_of(256)?;
        Some(Self { max_vertices, max_primitives, vertex_rows, primitive_rows, indices, vertices, primitives, stride })
    }

    /// Stored with the unpack VS. Recompute offsets and reject a different
    /// ABI or a damaged stride before allocating any scratch memory.
    pub fn encode(self) -> Vec<u8> {
        [self.max_vertices, self.max_primitives, self.vertex_rows, self.primitive_rows, self.stride]
            .into_iter().flat_map(u32::to_le_bytes).collect()
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let words: &[[u8; 4]; 5] = bytes.as_chunks::<4>().0.try_into().ok()?;
        let [v, p, vr, pr, stride] = words.map(u32::from_le_bytes);
        let layout = Self::new(v, p, vr, pr)?;
        (bytes.len() == 20 && stride == layout.stride).then_some(layout)
    }

    /// Keep both byte addressing in DXIL and the DrawInstanced vertex count in u32.
    pub fn capacity(self, bytes: u64) -> Option<u32> {
        let groups = u32::try_from(bytes.min(u32::MAX.into())).ok()?.checked_div(self.stride)?
            .min(65_535).min(u32::MAX.checked_div(self.max_primitives.checked_mul(3)?)?);
        (groups > 0).then_some(groups)
    }

    pub fn chunks(self, groups: u32, bytes: u64) -> Option<impl Iterator<Item = Chunk>> {
        let capacity = self.capacity(bytes)?;
        let per_group = self.max_primitives.checked_mul(3)?;
        Some((0..groups).step_by(capacity as usize).map(move |base| {
            let count = (groups - base).min(capacity);
            // capacity() bounded both products, even for the final partial chunk.
            Chunk { base, count, vertices: count * per_group }
        }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Chunk {
    pub base: u32,
    pub count: u32,
    pub vertices: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_aligned_and_rejects_bad_metadata() {
        let l = Layout::new(4, 3, 2, 1).unwrap();
        assert_eq!((l.indices, l.vertices, l.primitives, l.stride), (16, 32, 160, 256));
        for n in [0, 257, u32::MAX] {
            assert!(Layout::new(n, 1, 1, 0).is_none());
            assert!(Layout::new(1, n, 1, 0).is_none());
        }
        assert!(Layout::new(1, 1, 0, 0).is_none());
        assert!(Layout::new(1, 1, 1, u32::MAX).is_none());
        let big = Layout::new(256, 256, 32, 32).unwrap();
        assert_eq!(big.stride % 256, 0);
        assert!(big.capacity(u64::MAX).unwrap().checked_mul(big.stride).is_some());
    }

    #[test]
    fn layout_metadata_rejects_wrong_size_or_stride() {
        let l = Layout::new(32, 64, 4, 1).unwrap();
        let mut bytes = l.encode();
        assert_eq!(Layout::decode(&bytes), Some(l));
        assert!(Layout::decode(&bytes[..19]).is_none());
        bytes.push(0);
        assert!(Layout::decode(&bytes).is_none());
        bytes[16] ^= 1;
        assert!(Layout::decode(&bytes[..20]).is_none());
    }

    #[test]
    fn chunks_bound_dispatch_draw_and_arena() {
        let l = Layout::new(4, 3, 2, 1).unwrap();
        assert!(l.chunks(1, 255).is_none());
        assert_eq!(l.chunks(0, 256).unwrap().count(), 0);
        assert_eq!(l.chunks(5, 520).unwrap().collect::<Vec<_>>(), [
            Chunk { base: 0, count: 2, vertices: 18 },
            Chunk { base: 2, count: 2, vertices: 18 },
            Chunk { base: 4, count: 1, vertices: 9 },
        ]);
        assert_eq!(l.chunks(u32::MAX, u64::MAX).unwrap().last().unwrap(),
            Chunk { base: u32::MAX - 65_535, count: 65_535, vertices: 589_815 });
    }
}
