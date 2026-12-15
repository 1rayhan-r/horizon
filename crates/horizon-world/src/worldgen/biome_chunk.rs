//! Quart and block-resolution biome storage and section-atomic filling.
use crate::heightmap::{Heightmap, HeightmapError, HeightmapType};
use horizon_core::{
    biome::BiomeZoom,
    position::{BlockPos, ChunkPos},
};
use std::cell::Cell;
use std::collections::BTreeSet;

const FIDDLE_A: i64 = 6364136223846793005;
const FIDDLE_B: i64 = 1442695040888963407;

#[derive(Clone, Debug)]
pub struct BiomeChunk<T> {
    position: ChunkPos,
    min_y: i32,
    height: i32,
    /// Lowest quart Y (`min_y >> 2`), cached for `noise_biome`.
    quart_bottom: i32,
    /// Highest quart Y, cached for `noise_biome`.
    quart_top: i32,
    sections: Vec<[T; 64]>,
}

/// A chunk's baked 16×16×16 biome sections. The generator keeps this dense
/// representation until the client-side paletted section is made.
#[derive(Clone, Debug)]
pub struct BlockBiomeChunk<T> {
    position: ChunkPos,
    min_y: i32,
    height: i32,
    sections: Vec<[T; 4096]>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum BiomeFillError<E> {
    InvalidBounds,
    Resolve(E),
}
impl<E: std::fmt::Display> std::fmt::Display for BiomeFillError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBounds => f.write_str("biome generation bounds are outside the chunk"),
            Self::Resolve(error) => error.fmt(f),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for BiomeFillError<E> {}
impl<T: Clone> BiomeChunk<T> {
    /// The heap bytes of its quart cells.
    pub fn heap_bytes(&self) -> usize {
        self.sections.capacity() * std::mem::size_of::<[T; 64]>()
    }
    /// A chunk's biome values use the same supported vertical bounds as terrain.
    /// Each section stores a dense 4×4×4 array; palette/network codecs are separate.
    pub fn new(
        position: ChunkPos,
        min_y: i32,
        height: i32,
        default: T,
    ) -> Result<Self, HeightmapError> {
        Heightmap::new(HeightmapType::WorldSurfaceWg, min_y, height)?;
        let quart_bottom = min_y >> 2;
        // One fresh section, cloned per remaining section: a bulk copy per
        // section instead of a `clone` call per cell.
        let section: [T; 64] = std::array::from_fn(|_| default.clone());
        Ok(Self {
            position,
            min_y,
            height,
            quart_bottom,
            quart_top: quart_bottom + (height >> 2) - 1,
            sections: std::iter::repeat_n(section, (height / 16) as usize).collect(),
        })
    }
    /// The chunk coordinates of this biome chunk.
    #[inline]
    pub fn position(&self) -> ChunkPos {
        self.position
    }
    /// The lowest block Y stored by this biome chunk.
    #[inline]
    pub(crate) fn min_y(&self) -> i32 {
        self.min_y
    }
    /// The vertical block span stored by this biome chunk.
    #[inline]
    pub(crate) fn height(&self) -> i32 {
        self.height
    }
    pub fn section(&self, index: usize) -> Option<&[T; 64]> {
        self.sections.get(index)
    }
    pub fn set_section(&mut self, index: usize, values: [T; 64]) -> bool {
        let Some(section) = self.sections.get_mut(index) else {
            return false;
        };
        *section = values;
        true
    }
    /// Vanilla clamps quart Y to the chunk and wraps X/Z to the local 4×4 grid.
    /// The caller is responsible for selecting the chunk containing X/Z.
    #[inline]
    pub fn noise_biome(&self, quart: [i32; 3]) -> &T {
        let y = quart[1]
            .wrapping_sub(self.quart_bottom)
            .clamp(0, self.quart_top - self.quart_bottom);
        let section = (y >> 2) as usize;
        &self.sections[section][index(quart[0], y, quart[2])]
    }
    /// The quart Ys `noise_biome` clamps to: the lowest and the highest.
    pub fn quart_range(&self) -> (i32, i32) {
        (self.quart_bottom, self.quart_top)
    }
    /// Fill noise biomes within the generation accessor. Sections are
    /// visited bottom to top; each resolver sees X/Y/Z loop order. A failed
    /// section retains its previous values while earlier sections stay committed.
    /// This does not decorate the resolver with blending or below-zero retrogen.
    pub fn fill<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        mut resolve: impl FnMut([i32; 3]) -> Result<T, E>,
    ) -> Result<(), BiomeFillError<E>> {
        self.fill_using_chunk(min_y, max_y, |quart, _| resolve(quart))
    }
    /// Decorate candidate sampling with the pinned below-zero biome policy.
    /// `upgrading` is captured once for this fill, as at native resolver creation.
    /// Keys describe holder identity; unkeyed/direct values must return `None`.
    pub fn fill_with_retrogen<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        upgrading: bool,
        resolve: impl FnMut([i32; 3]) -> Result<T, E>,
        biome_key: impl Fn(&T) -> Option<&str>,
    ) -> Result<(), BiomeFillError<E>> {
        let mut resolver = crate::retrogen::RetrogenBiomeResolver::new(upgrading, resolve);
        self.fill_using_chunk(min_y, max_y, |quart, chunk| {
            resolver.sample(quart, &biome_key, |old| Ok(chunk.noise_biome(old).clone()))
        })
    }
    fn fill_using_chunk<E>(
        &mut self,
        min_y: i32,
        max_y: i32,
        mut resolve: impl FnMut([i32; 3], &Self) -> Result<T, E>,
    ) -> Result<(), BiomeFillError<E>> {
        if min_y < self.min_y || max_y >= self.min_y + self.height || min_y > max_y {
            return Err(BiomeFillError::InvalidBounds);
        }
        // NoiseBiomeChunk.fillSections uses the accessor's section count as
        // the exclusive index, even when its first section is above ours.
        let start = ((min_y >> 4) - (self.min_y >> 4)) as usize;
        let count = ((max_y >> 4) - (min_y >> 4) + 1) as usize;
        for section in start..count {
            let section_y = (self.min_y >> 4) + section as i32;
            let mut values = self.sections[section].clone();
            fill_section_at(
                self.position.x.wrapping_shl(2),
                self.position.z.wrapping_shl(2),
                section_y,
                &mut values,
                |quart| resolve(quart, self),
            )
            .map_err(BiomeFillError::Resolve)?;
            self.sections[section] = values;
        }
        Ok(())
    }
}

impl<T: Clone> BlockBiomeChunk<T> {
    pub fn heap_bytes(&self) -> usize {
        self.sections.capacity() * std::mem::size_of::<[T; 4096]>()
    }
    pub fn new(
        position: ChunkPos,
        min_y: i32,
        height: i32,
        default: T,
    ) -> Result<Self, HeightmapError> {
        Heightmap::new(HeightmapType::WorldSurfaceWg, min_y, height)?;
        Ok(Self {
            position,
            min_y,
            height,
            sections: (0..height / 16)
                .map(|_| std::array::from_fn(|_| default.clone()))
                .collect(),
        })
    }
    pub fn position(&self) -> ChunkPos {
        self.position
    }
    pub fn section(&self, index: usize) -> Option<&[T; 4096]> {
        self.sections.get(index)
    }
    pub fn biome(&self, block: [i32; 3]) -> &T {
        let y = block[1].clamp(self.min_y, self.min_y + self.height - 1);
        let section = ((y - self.min_y) >> 4) as usize;
        &self.sections[section][index_block(block[0], y, block[2])]
    }
    pub fn set(&mut self, block: [i32; 3], value: T) {
        let y = block[1].clamp(self.min_y, self.min_y + self.height - 1);
        let section = ((y - self.min_y) >> 4) as usize;
        self.sections[section][index_block(block[0], y, block[2])] = value;
    }
}

/// Bake the 26.4 `CachedChunkBiomeResolver` result for one chunk. The source
/// closure receives absolute quart coordinates, including the one-cell margin
/// around the target chunk.
pub fn bake_block_biomes<T: Clone>(
    position: ChunkPos,
    min_y: i32,
    height: i32,
    seed: i64,
    mut noise_biome: impl FnMut([i32; 3]) -> T,
) -> Result<BlockBiomeChunk<T>, HeightmapError> {
    let mut out = BlockBiomeChunk::new(position, min_y, height, noise_biome([0, min_y >> 2, 0]))?;
    let min_quart = [
        position.x.wrapping_mul(4).wrapping_sub(1),
        (min_y >> 2).wrapping_sub(1),
        position.z.wrapping_mul(4).wrapping_sub(1),
    ];
    let y_size = height / 4 + 2;
    let mut noise = Vec::with_capacity((6 * y_size * 6) as usize);
    let mut fiddles = Vec::with_capacity((6 * y_size * 6) as usize);
    for x in 0..6 {
        for z in 0..6 {
            for y in 0..y_size {
                let quart = [min_quart[0] + x, min_quart[1] + y, min_quart[2] + z];
                noise.push(noise_biome(quart));
                let mut mixed = prepare_fiddle_seed(seed, quart);
                let x_fiddle = fiddle_value(mixed);
                mixed = next_fiddle_seed(seed, mixed);
                let y_fiddle = fiddle_value(mixed);
                mixed = next_fiddle_seed(seed, mixed);
                let z_fiddle = fiddle_value(mixed);
                fiddles.push([x_fiddle, y_fiddle, z_fiddle]);
            }
        }
    }
    let index =
        |x: i32, y: i32, z: i32| -> usize { ((x * 6 + z) as usize) * y_size as usize + y as usize };
    let noise_at = |x: i32, y: i32, z: i32| -> &T { &noise[index(x, y, z)] };
    let fiddle_at = |x: i32, y: i32, z: i32| -> [f64; 3] { fiddles[index(x, y, z)] };
    for y in min_y..min_y + height {
        for z in position.z * 16..position.z * 16 + 16 {
            for x in position.x * 16..position.x * 16 + 16 {
                let shifted = [x - 2, y - 2, z - 2];
                let base = shifted.map(|v| v >> 2);
                let fraction = shifted.map(|v| f64::from(v & 3) / 4.0);
                let parent = [
                    base[0] - min_quart[0],
                    base[1] - min_quart[1],
                    base[2] - min_quart[2],
                ];
                let mut selected = 0;
                let mut best = f64::INFINITY;
                for corner in 0..8 {
                    let x_even = (corner & 4) == 0;
                    let y_even = (corner & 2) == 0;
                    let z_even = (corner & 1) == 0;
                    let cx = parent[0] + i32::from(!x_even);
                    let cy = parent[1] + i32::from(!y_even);
                    let cz = parent[2] + i32::from(!z_even);
                    let f = fiddle_at(cx, cy, cz);
                    let dx = if x_even {
                        fraction[0]
                    } else {
                        fraction[0] - 1.0
                    } + f[0];
                    let dy = if y_even {
                        fraction[1]
                    } else {
                        fraction[1] - 1.0
                    } + f[1];
                    let dz = if z_even {
                        fraction[2]
                    } else {
                        fraction[2] - 1.0
                    } + f[2];
                    let distance = dx * dx + dy * dy + dz * dz;
                    if best > distance {
                        best = distance;
                        selected = corner;
                    }
                }
                let chosen = [
                    parent[0] + i32::from((selected & 4) != 0),
                    parent[1] + i32::from((selected & 2) != 0),
                    parent[2] + i32::from((selected & 1) != 0),
                ];
                out.set([x, y, z], noise_at(chosen[0], chosen[1], chosen[2]).clone());
            }
        }
    }
    Ok(out)
}

fn prepare_fiddle_seed(seed: i64, [x, y, z]: [i32; 3]) -> i64 {
    // BiomeManager.prepareFiddleSeed mixes the three coordinates twice.
    [x, y, z, x, y, z]
        .into_iter()
        .fold(seed, |mixed, coordinate| {
            next_fiddle_seed(i64::from(coordinate), mixed)
        })
}

fn next_fiddle_seed(seed: i64, mixed: i64) -> i64 {
    mixed
        .wrapping_mul(mixed.wrapping_mul(FIDDLE_A).wrapping_add(FIDDLE_B))
        .wrapping_add(seed)
}

fn fiddle_value(seed: i64) -> f64 {
    (((seed >> 24) & 1023) as f64 / 1024.0 - 0.5) * 0.9
}

fn index_block(x: i32, y: i32, z: i32) -> usize {
    (((y & 15) << 8) | ((z & 15) << 4) | (x & 15)) as usize
}

/// `LevelChunkSection.fillBiomesFromNoise`: resolve a section in x, y, z order.
pub fn fill_section<T, E>(
    position: ChunkPos,
    section_y: i32,
    values: &mut [T; 64],
    resolve: impl FnMut([i32; 3]) -> Result<T, E>,
) -> Result<(), E> {
    let x = position.x.wrapping_shl(4) >> 2;
    let z = position.z.wrapping_shl(4) >> 2;
    fill_section_at(x, z, section_y, values, resolve)
}
/// [`fill_section`] from the section's first quart X and Z.
fn fill_section_at<T, E>(
    x: i32,
    z: i32,
    section_y: i32,
    values: &mut [T; 64],
    mut resolve: impl FnMut([i32; 3]) -> Result<T, E>,
) -> Result<(), E> {
    for dx in 0..4 {
        for dy in 0..4 {
            for dz in 0..4 {
                let quart = [
                    x.wrapping_add(dx),
                    section_y.wrapping_shl(2).wrapping_add(dy),
                    z.wrapping_add(dz),
                ];
                values[index(dx, dy, dz)] = resolve(quart)?;
            }
        }
    }
    Ok(())
}
fn index(x: i32, y: i32, z: i32) -> usize {
    (((y & 3) << 4) | ((z & 3) << 2) | (x & 3)) as usize
}

/// Resident biome sections shared by decoration selection and block biome zoom.
/// The seed is already obfuscated, as for `BiomeZoom` and the client protocol.
pub struct BiomeRegion<T> {
    /// Sorted by chunk position. Regions hold a handful of chunks (a 3x3
    /// neighbourhood), so a binary search over a Vec beats tree node walks.
    chunks: Vec<BiomeChunk<T>>,
    zoom: BiomeZoom,
    /// Index of the chunk the last lookup found (regions are queried in
    /// bursts against one chunk); `usize::MAX` until the first hit. Chunk
    /// positions never change, so the cached index stays valid.
    last_chunk: Cell<usize>,
    /// Quart cell of the cached corner jitter below.
    jitter_base: Cell<[i32; 3]>,
    jitter: Cell<[[f64; 3]; 8]>,
    jitter_valid: Cell<bool>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BiomeRegionError {
    InvalidChunks,
    MissingChunk(ChunkPos),
}
impl std::fmt::Display for BiomeRegionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BiomeRegionError {}
impl<T: Clone> BiomeRegion<T> {
    pub fn new(chunks: Vec<BiomeChunk<T>>, obfuscated_seed: i64) -> Result<Self, BiomeRegionError> {
        if chunks.is_empty() || chunks.len() > 4096 {
            return Err(BiomeRegionError::InvalidChunks);
        }
        let min = chunks[0].min_y;
        let height = chunks[0].height;
        if chunks
            .iter()
            .any(|chunk| chunk.min_y != min || chunk.height != height)
        {
            return Err(BiomeRegionError::InvalidChunks);
        }
        let mut chunks = chunks;
        chunks.sort_unstable_by_key(|chunk| (chunk.position.x, chunk.position.z));
        if chunks.windows(2).any(|pair| {
            (pair[0].position.x, pair[0].position.z) == (pair[1].position.x, pair[1].position.z)
        }) {
            return Err(BiomeRegionError::InvalidChunks);
        }
        Ok(Self {
            chunks,
            zoom: BiomeZoom::new(obfuscated_seed),
            last_chunk: Cell::new(usize::MAX),
            jitter_base: Cell::new([0; 3]),
            jitter: Cell::new([[0.0; 3]; 8]),
            jitter_valid: Cell::new(false),
        })
    }
    fn chunk_index(&self, p: ChunkPos) -> Result<usize, BiomeRegionError> {
        let key = (p.x, p.z);
        let last = self.last_chunk.get();
        if let Some(chunk) = self.chunks.get(last)
            && (chunk.position.x, chunk.position.z) == key
        {
            return Ok(last);
        }
        match self
            .chunks
            .binary_search_by_key(&key, |chunk| (chunk.position.x, chunk.position.z))
        {
            Ok(index) => {
                self.last_chunk.set(index);
                Ok(index)
            }
            Err(_) => Err(BiomeRegionError::MissingChunk(p)),
        }
    }
    pub fn chunk(&self, p: ChunkPos) -> Result<&BiomeChunk<T>, BiomeRegionError> {
        Ok(&self.chunks[self.chunk_index(p)?])
    }
    pub fn chunk_mut(&mut self, p: ChunkPos) -> Result<&mut BiomeChunk<T>, BiomeRegionError> {
        let index = self.chunk_index(p)?;
        Ok(&mut self.chunks[index])
    }
    pub fn noise_biome(&self, quart: [i32; 3]) -> Result<&T, BiomeRegionError> {
        Ok(self
            .chunk(ChunkPos::new(quart[0] >> 2, quart[2] >> 2))?
            .noise_biome(quart))
    }
    pub fn biome(&self, block: BlockPos) -> Result<&T, BiomeRegionError> {
        self.noise_biome(self.quart_at_block(block))
    }
    pub fn quart_at_block(&self, block: BlockPos) -> [i32; 3] {
        // Blocks of one quart cell share its corner jitter: only the
        // eight-corner distance choice is per block, instead of re-mixing
        // all eight corners per block. Same choice `quart_at_block` on
        // `BiomeZoom` makes for the cell (see its `corner_jitter` test).
        let base = [block.x, block.y, block.z].map(|v| v.wrapping_sub(2) >> 2);
        let jitter = if self.jitter_valid.get() && self.jitter_base.get() == base {
            self.jitter.get()
        } else {
            let jitter = self.zoom.corner_jitter(base);
            self.jitter.set(jitter);
            self.jitter_base.set(base);
            self.jitter_valid.set(true);
            jitter
        };
        let corner = BiomeZoom::select_corner(block, &jitter);
        [
            base[0].wrapping_add(((corner >> 2) & 1) as i32),
            base[1].wrapping_add(((corner >> 1) & 1) as i32),
            base[2].wrapping_add((corner & 1) as i32),
        ]
    }
    pub fn zoom(&self) -> BiomeZoom {
        self.zoom
    }
    /// Distinct values currently stored anywhere in the chunk. The result is
    /// sorted by biome identity; callers must not use this order as registry order.
    pub fn present_in_chunk(&self, p: ChunkPos) -> Result<Vec<T>, BiomeRegionError>
    where
        T: Ord,
    {
        Ok(self
            .chunk(p)?
            .sections
            .iter()
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }
}
