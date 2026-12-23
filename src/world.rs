//! A minimal client-side copy of the world, just enough for bots to collide with real terrain.
//!
//! All bots share one `World`: they spawn in the same place and receive the same chunks,
//! so decoding and storing them once per bot would be wasted memory.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use pumpkin_data::BlockStateId;
use pumpkin_protocol::ser::{NetworkReadExt, ReadingError};
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::version::JavaMinecraftVersion;

use crate::block_remap;
use crate::client::version;

/// Block state ids from the server, in the numbering `pumpkin-data` uses.
fn state_id(id: u16) -> u16 {
    if version() < JavaMinecraftVersion::V_26_4 {
        block_remap::from_v26_3(id)
    } else {
        id
    }
}

const SECTION_VOLUME: usize = 16 * 16 * 16;
const AIR: u16 = 0;

/// Indirect palettes are used up to these bit widths, anything above is a direct (global) palette.
const BLOCK_MAX_INDIRECT_BITS: u8 = 8;
const BIOME_MAX_INDIRECT_BITS: u8 = 3;

/// Biomes are stored per 4x4x4 cell before 26.4, and per block from 26.4.
fn biome_volume() -> usize {
    if version() < JavaMinecraftVersion::V_26_4 {
        4 * 4 * 4
    } else {
        SECTION_VOLUME
    }
}

enum Section {
    Uniform(u16),
    Mixed(Box<[u16; SECTION_VOLUME]>),
}

impl Section {
    fn get(&self, x: usize, y: usize, z: usize) -> u16 {
        match self {
            Self::Uniform(id) => *id,
            Self::Mixed(ids) => ids[(y << 8) | (z << 4) | x],
        }
    }

    fn set(&mut self, x: usize, y: usize, z: usize, id: u16) {
        if let Self::Uniform(current) = *self {
            if current == id {
                return;
            }
            *self = Self::Mixed(Box::new([current; SECTION_VOLUME]));
        }
        if let Self::Mixed(ids) = self {
            ids[(y << 8) | (z << 4) | x] = id;
        }
    }
}

struct Chunk {
    min_section_y: i32,
    sections: Vec<Section>,
}

#[derive(Default)]
pub struct World {
    chunks: RwLock<HashMap<(i32, i32), Chunk>>,
}

static SHARED: LazyLock<Arc<World>> = LazyLock::new(|| Arc::new(World::default()));

impl World {
    pub fn shared() -> Arc<Self> {
        SHARED.clone()
    }

    pub fn is_loaded(&self, chunk_x: i32, chunk_z: i32) -> bool {
        self.chunks.read().unwrap().contains_key(&(chunk_x, chunk_z))
    }

    /// Reads a `LEVEL_CHUNK_WITH_LIGHT` packet body. Chunks another bot already loaded are skipped,
    /// since block updates keep them current.
    pub fn read_chunk(&self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let chunk_x = bytebuf.get_i32_be()?;
        let chunk_z = bytebuf.get_i32_be()?;
        if self.is_loaded(chunk_x, chunk_z) {
            return Ok(());
        }

        // Heightmaps: (type, long array) pairs
        let heightmap_count = bytebuf.get_var_int()?.0;
        for _ in 0..heightmap_count {
            bytebuf.get_var_int()?;
            let len = bytebuf.get_var_int()?.0;
            skip(bytebuf, len as usize * 8)?;
        }

        let data_len = bytebuf.get_var_int()?.0 as usize;
        if bytebuf.len() < data_len {
            return Err(ReadingError::Message("chunk data truncated".into()));
        }
        let (mut data, _rest) = bytebuf.split_at(data_len);

        let mut sections = Vec::new();
        while !data.is_empty() {
            data.get_i16_be()?; // non-air block count
            data.get_i16_be()?; // liquid block count (26.1+)
            sections.push(read_block_states(&mut data)?);
            skip_biomes(&mut data)?;
        }

        // The overworld has 24 sections starting at y=-64, the nether and end 16 starting at y=0.
        let min_section_y = if sections.len() == 24 { -4 } else { 0 };
        self.chunks.write().unwrap().insert(
            (chunk_x, chunk_z),
            Chunk {
                min_section_y,
                sections,
            },
        );
        Ok(())
    }

    /// Reads a `BLOCK_UPDATE` packet body.
    pub fn read_block_update(&self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let packed = bytebuf.get_i64_be()?;
        let x = (packed >> 38) as i32;
        let y = (packed << 52 >> 52) as i32;
        let z = (packed << 26 >> 38) as i32;
        let state = state_id(bytebuf.get_var_int()?.0 as u16);
        self.set_block(x, y, z, state);
        Ok(())
    }

    /// Reads a `SECTION_BLOCKS_UPDATE` packet body.
    pub fn read_section_update(&self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let packed = bytebuf.get_i64_be()?;
        let section_x = (packed >> 42) as i32;
        let section_y = (packed << 44 >> 44) as i32;
        let section_z = (packed << 22 >> 42) as i32;
        let count = bytebuf.get_var_int()?.0;
        for _ in 0..count {
            let entry = bytebuf.get_var_long()?.0;
            let state = state_id((entry >> 12) as u16);
            let local_x = ((entry >> 8) & 0xF) as i32;
            let local_z = ((entry >> 4) & 0xF) as i32;
            let local_y = (entry & 0xF) as i32;
            self.set_block(
                section_x * 16 + local_x,
                section_y * 16 + local_y,
                section_z * 16 + local_z,
                state,
            );
        }
        Ok(())
    }

    fn set_block(&self, x: i32, y: i32, z: i32, state: u16) {
        let mut chunks = self.chunks.write().unwrap();
        let Some(chunk) = chunks.get_mut(&(x >> 4, z >> 4)) else {
            return;
        };
        let section_index = (y >> 4) - chunk.min_section_y;
        if let Some(section) = usize::try_from(section_index)
            .ok()
            .and_then(|i| chunk.sections.get_mut(i))
        {
            section.set((x & 15) as usize, (y & 15) as usize, (z & 15) as usize, state);
        }
    }

    /// The block state at a position. Unloaded chunks and out-of-world positions read as air.
    pub fn block(&self, x: i32, y: i32, z: i32) -> u16 {
        let chunks = self.chunks.read().unwrap();
        Self::block_in(&chunks, x, y, z)
    }

    fn block_in(chunks: &HashMap<(i32, i32), Chunk>, x: i32, y: i32, z: i32) -> u16 {
        let Some(chunk) = chunks.get(&(x >> 4, z >> 4)) else {
            return AIR;
        };
        let section_index = (y >> 4) - chunk.min_section_y;
        usize::try_from(section_index)
            .ok()
            .and_then(|i| chunk.sections.get(i))
            .map_or(AIR, |section| {
                section.get((x & 15) as usize, (y & 15) as usize, (z & 15) as usize)
            })
    }

    pub fn is_liquid(&self, x: i32, y: i32, z: i32) -> bool {
        BlockStateId::new_or_air(self.block(x, y, z))
            .to_state()
            .is_liquid()
    }

    /// Whether every chunk touched by `area` is loaded.
    pub fn is_area_loaded(&self, area: &BoundingBox) -> bool {
        let chunks = self.chunks.read().unwrap();
        let (min_cx, max_cx) = ((area.min.x.floor() as i32) >> 4, (area.max.x.floor() as i32) >> 4);
        let (min_cz, max_cz) = ((area.min.z.floor() as i32) >> 4, (area.max.z.floor() as i32) >> 4);
        (min_cx..=max_cx).all(|cx| (min_cz..=max_cz).all(|cz| chunks.contains_key(&(cx, cz))))
    }

    /// Every block collision box overlapping `area`, in world coordinates.
    pub fn collision_boxes(&self, area: &BoundingBox) -> Vec<BoundingBox> {
        let chunks = self.chunks.read().unwrap();
        let mut boxes = Vec::new();
        // One extra block below catches shapes taller than a block, like fences and walls.
        for y in (area.min.y.floor() as i32 - 1)..=(area.max.y.floor() as i32) {
            for x in (area.min.x.floor() as i32)..=(area.max.x.floor() as i32) {
                for z in (area.min.z.floor() as i32)..=(area.max.z.floor() as i32) {
                    let state = Self::block_in(&chunks, x, y, z);
                    if state == AIR {
                        continue;
                    }
                    let offset = Vector3::new(f64::from(x), f64::from(y), f64::from(z));
                    for shape in BlockStateId::new_or_air(state)
                        .to_state()
                        .get_block_collision_shapes()
                    {
                        let shape = BoundingBox::new(shape.min + offset, shape.max + offset);
                        if overlaps(&shape, area) {
                            boxes.push(shape);
                        }
                    }
                }
            }
        }
        boxes
    }
}

fn skip(bytebuf: &mut &[u8], len: usize) -> Result<(), ReadingError> {
    if bytebuf.len() < len {
        return Err(ReadingError::Message("unexpected end of chunk data".into()));
    }
    *bytebuf = &bytebuf[len..];
    Ok(())
}

/// Number of longs a paletted container's packed data takes. Entries never span two longs.
const fn packed_len(bits: u8, volume: usize) -> usize {
    let per_long = 64 / bits as usize;
    volume.div_ceil(per_long)
}

fn read_block_states(data: &mut &[u8]) -> Result<Section, ReadingError> {
    let bits = data.get_u8()?;
    if bits == 0 {
        return Ok(Section::Uniform(state_id(data.get_var_int()?.0 as u16)));
    }

    let palette = if bits <= BLOCK_MAX_INDIRECT_BITS {
        let len = data.get_var_int()?.0;
        let mut palette = Vec::with_capacity(len as usize);
        for _ in 0..len {
            palette.push(state_id(data.get_var_int()?.0 as u16));
        }
        Some(palette)
    } else {
        None
    };

    let per_long = 64 / bits as usize;
    let mask = (1u64 << bits) - 1;
    let mut ids = Box::new([AIR; SECTION_VOLUME]);
    for long_index in 0..packed_len(bits, SECTION_VOLUME) {
        let long = data.get_u64_be()?;
        for i in 0..per_long {
            let index = long_index * per_long + i;
            if index >= SECTION_VOLUME {
                break;
            }
            let value = ((long >> (i * bits as usize)) & mask) as usize;
            ids[index] = match &palette {
                Some(palette) => palette.get(value).copied().unwrap_or(AIR),
                None => state_id(value as u16),
            };
        }
    }
    Ok(Section::Mixed(ids))
}

fn skip_biomes(data: &mut &[u8]) -> Result<(), ReadingError> {
    let bits = data.get_u8()?;
    if bits == 0 {
        data.get_var_int()?;
        return Ok(());
    }
    if bits <= BIOME_MAX_INDIRECT_BITS {
        let len = data.get_var_int()?.0;
        for _ in 0..len {
            data.get_var_int()?;
        }
    }
    skip(data, packed_len(bits, biome_volume()) * 8)
}

/// How far `mover` can travel along one axis before hitting any of `obstacles`.
fn clip_axis(obstacles: &[BoundingBox], mover: &BoundingBox, axis: usize, mut delta: f64) -> f64 {
    const EPSILON: f64 = 1e-7;
    let (a, b) = match axis {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    for obstacle in obstacles {
        // Only obstacles overlapping on the other two axes can block this one.
        if comp(&obstacle.max, a) <= comp(&mover.min, a) + EPSILON
            || comp(&obstacle.min, a) >= comp(&mover.max, a) - EPSILON
            || comp(&obstacle.max, b) <= comp(&mover.min, b) + EPSILON
            || comp(&obstacle.min, b) >= comp(&mover.max, b) - EPSILON
        {
            continue;
        }
        if delta > 0.0 && comp(&obstacle.min, axis) >= comp(&mover.max, axis) - EPSILON {
            delta = delta.min(comp(&obstacle.min, axis) - comp(&mover.max, axis));
        } else if delta < 0.0 && comp(&obstacle.max, axis) <= comp(&mover.min, axis) + EPSILON
        {
            delta = delta.max(comp(&obstacle.max, axis) - comp(&mover.min, axis));
        }
    }
    delta
}

fn comp(v: &Vector3<f64>, axis: usize) -> f64 {
    match axis {
        0 => v.x,
        1 => v.y,
        _ => v.z,
    }
}

fn overlaps(a: &BoundingBox, b: &BoundingBox) -> bool {
    a.min.x < b.max.x
        && a.max.x > b.min.x
        && a.min.y < b.max.y
        && a.max.y > b.min.y
        && a.min.z < b.max.z
        && a.max.z > b.min.z
}

fn shift(bb: &BoundingBox, offset: Vector3<f64>) -> BoundingBox {
    BoundingBox::new(bb.min + offset, bb.max + offset)
}

fn expand_towards(bb: &BoundingBox, motion: Vector3<f64>) -> BoundingBox {
    let moved = shift(bb, motion);
    BoundingBox::new(
        Vector3::new(
            bb.min.x.min(moved.min.x),
            bb.min.y.min(moved.min.y),
            bb.min.z.min(moved.min.z),
        ),
        Vector3::new(
            bb.max.x.max(moved.max.x),
            bb.max.y.max(moved.max.y),
            bb.max.z.max(moved.max.z),
        ),
    )
}

/// Moves `bb` by `motion` against `obstacles` the way vanilla does: Y first, then the larger
/// horizontal axis. Returns the motion actually applied.
fn collide(obstacles: &[BoundingBox], bb: &BoundingBox, motion: Vector3<f64>) -> Vector3<f64> {
    let mut moved = *bb;
    let y = clip_axis(obstacles, &moved, 1, motion.y);
    moved = shift(&moved, Vector3::new(0.0, y, 0.0));

    let x_first = motion.x.abs() >= motion.z.abs();
    let (first, second) = if x_first { (0, 2) } else { (2, 0) };
    let first_delta = clip_axis(obstacles, &moved, first, comp(&motion, first));
    moved = shift(&moved, axis_vector(first, first_delta));
    let second_delta = clip_axis(obstacles, &moved, second, comp(&motion, second));

    let (x, z) = if x_first {
        (first_delta, second_delta)
    } else {
        (second_delta, first_delta)
    };
    Vector3::new(x, y, z)
}

fn axis_vector(axis: usize, value: f64) -> Vector3<f64> {
    match axis {
        0 => Vector3::new(value, 0.0, 0.0),
        1 => Vector3::new(0.0, value, 0.0),
        _ => Vector3::new(0.0, 0.0, value),
    }
}

pub const PLAYER_WIDTH: f64 = 0.6;
pub const PLAYER_HEIGHT: f64 = 1.8;
const STEP_HEIGHT: f64 = 0.6;

pub fn player_box(x: f64, y: f64, z: f64) -> BoundingBox {
    let half = PLAYER_WIDTH / 2.0;
    BoundingBox::new(
        Vector3::new(x - half, y, z - half),
        Vector3::new(x + half, y + PLAYER_HEIGHT, z + half),
    )
}

/// Moves a player at `pos` by `motion`, stepping up ledges up to half a block like vanilla.
/// Returns the motion actually applied.
pub fn move_player(
    world: &World,
    pos: Vector3<f64>,
    motion: Vector3<f64>,
    on_ground: bool,
) -> Vector3<f64> {
    let bb = player_box(pos.x, pos.y, pos.z);
    let mut area = expand_towards(&bb, motion);
    area.max.y += STEP_HEIGHT;
    let obstacles = world.collision_boxes(&area);
    let applied = collide(&obstacles, &bb, motion);

    let blocked_horizontally = applied.x != motion.x || applied.z != motion.z;
    let landing = motion.y < 0.0 && applied.y != motion.y;
    if (on_ground || landing) && blocked_horizontally {
        // Try again from half a block up, then drop back down onto whatever we stepped on.
        let up = collide(
            &obstacles,
            &bb,
            Vector3::new(motion.x, STEP_HEIGHT, motion.z),
        );
        let stepped = shift(&bb, Vector3::new(up.x, up.y, up.z));
        let down = clip_axis(&obstacles, &stepped, 1, -up.y + motion.y.min(0.0));
        let step = Vector3::new(up.x, up.y + down, up.z);
        if step.x * step.x + step.z * step.z > applied.x * applied.x + applied.z * applied.z {
            return step;
        }
    }
    applied
}

/// A 3x3 chunk world of stone up to and including y=63, so players stand at y=64.
#[cfg(test)]
pub fn flat_test_world() -> World {
    let world = World::default();
    let mut chunks = world.chunks.write().unwrap();
    for cx in -1..=1 {
        for cz in -1..=1 {
            let sections = (0..24)
                .map(|i| Section::Uniform(if i < 8 { 1 } else { AIR }))
                .collect();
            chunks.insert(
                (cx, cz),
                Chunk {
                    min_section_y: -4,
                    sections,
                },
            );
        }
    }
    drop(chunks);
    world
}

#[cfg(test)]
mod tests {
    use super::*;

    const STONE: u16 = 1;

    fn flat_world() -> World {
        flat_test_world()
    }

    /// A chunk packet with stone and dirt in the bottom section and two biomes in every section.
    fn chunk_packet(biome_entries: usize) -> Vec<u8> {
        fn var_int(buf: &mut Vec<u8>, mut value: u32) {
            loop {
                let byte = (value & 0x7F) as u8;
                value >>= 7;
                if value == 0 {
                    buf.push(byte);
                    return;
                }
                buf.push(byte | 0x80);
            }
        }
        let dirt = pumpkin_data::Block::DIRT.default_state.id.as_u16();
        let mut sections = Vec::new();
        for section in 0..24 {
            sections.extend_from_slice(&[0, 0, 0, 0]); // block and liquid counts
            if section == 0 {
                // 4 bits per entry, palette [stone, dirt], dirt only at y=0 of the section
                sections.push(4);
                var_int(&mut sections, 2);
                var_int(&mut sections, u32::from(STONE));
                var_int(&mut sections, u32::from(dirt));
                for long in 0..SECTION_VOLUME / 16 {
                    let value: u64 = if long < 16 { 0x1111_1111_1111_1111 } else { 0 };
                    sections.extend_from_slice(&value.to_be_bytes());
                }
            } else {
                sections.push(0);
                var_int(&mut sections, 0);
            }
            // 1 bit per entry, palette of two biomes
            sections.push(1);
            var_int(&mut sections, 2);
            var_int(&mut sections, 0);
            var_int(&mut sections, 1);
            sections.extend(std::iter::repeat_n(0u8, biome_entries / 64 * 8));
        }

        let mut packet = Vec::new();
        packet.extend_from_slice(&3i32.to_be_bytes());
        packet.extend_from_slice(&(-2i32).to_be_bytes());
        var_int(&mut packet, 0); // no heightmaps
        var_int(&mut packet, sections.len() as u32);
        packet.extend(sections);
        packet.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // block entities and light, not read
        packet
    }

    fn reads_chunk_for(version: JavaMinecraftVersion, biome_entries: usize) {
        crate::client::speak_for_test(version);
        let world = World::default();
        world
            .read_chunk(&mut &chunk_packet(biome_entries)[..])
            .unwrap();
        let dirt = pumpkin_data::Block::DIRT.default_state.id.as_u16();
        assert_eq!(world.block(48, -64, -32), dirt);
        assert_eq!(world.block(63, -63, -17), STONE);
        assert_eq!(world.block(48, -48, -32), AIR);
        assert!(world.is_loaded(3, -2));
    }

    #[test]
    fn reads_v26_3_chunks_with_cell_biomes() {
        // Stone and dirt sit below the first inserted 26.4 block, so their ids are the same.
        reads_chunk_for(JavaMinecraftVersion::V_26_3, 64);
    }

    #[test]
    fn reads_v26_4_chunks_with_block_biomes() {
        reads_chunk_for(JavaMinecraftVersion::V_26_4_1, SECTION_VOLUME);
    }

    #[test]
    fn falls_onto_the_ground() {
        let world = flat_world();
        let applied = move_player(
            &world,
            Vector3::new(0.5, 64.5, 0.5),
            Vector3::new(0.0, -1.0, 0.0),
            false,
        );
        assert!((applied.y + 0.5).abs() < 1e-9);
    }

    #[test]
    fn walls_block_and_steps_are_climbed() {
        let world = flat_world();
        // A one-block wall at x=2 and a slab-height step at x=-2.
        for y in 64..66 {
            world.set_block(2, y, 0, STONE);
        }
        let bottom_slab = pumpkin_data::Block::STONE_SLAB.default_state.id.as_u16();
        world.set_block(-2, 64, 0, bottom_slab);

        let into_wall = move_player(
            &world,
            Vector3::new(1.5, 64.0, 0.5),
            Vector3::new(0.5, 0.0, 0.0),
            true,
        );
        assert!((into_wall.x - 0.2).abs() < 1e-9);
        assert_eq!(into_wall.y, 0.0);

        let onto_slab = move_player(
            &world,
            Vector3::new(-0.5, 64.0, 0.5),
            Vector3::new(-0.5, 0.0, 0.0),
            true,
        );
        assert!((onto_slab.x + 0.5).abs() < 1e-9);
        assert!((onto_slab.y - 0.5).abs() < 1e-9);
    }

    #[test]
    fn block_updates_change_collision() {
        let world = flat_world();
        let mut packet = Vec::new();
        let (x, y, z) = (0i64, 63i64, 0i64);
        packet.extend_from_slice(
            &(((x & 0x3FF_FFFF) << 38) | ((z & 0x3FF_FFFF) << 12) | (y & 0xFFF)).to_be_bytes(),
        );
        packet.push(0); // air
        world.read_block_update(&mut &packet[..]).unwrap();
        assert_eq!(world.block(0, 63, 0), AIR);
        assert_eq!(world.block(1, 63, 0), STONE);
    }
}
