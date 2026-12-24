//! Building plans: which block goes where, made of what, and which way it faces.

use crate::pathfind::Pos;
use crate::recipes::Material;

/// A horizontal direction, in the order a quarter turn clockwise steps through.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Facing {
    North,
    East,
    South,
    West,
}

impl Facing {
    const ALL: [Self; 4] = [Self::North, Self::East, Self::South, Self::West];

    /// The yaw a player looks in to face this way.
    pub fn yaw(self) -> f32 {
        match self {
            Self::South => 0.0,
            Self::West => 90.0,
            Self::North => 180.0,
            Self::East => -90.0,
        }
    }

    /// The facing a name like `North` (as `{:?}` writes it) stands for.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| format!("{f:?}") == name)
    }

    fn turned(self, quarters: u8) -> Self {
        Self::ALL[(self as usize + quarters as usize) % 4]
    }
}

/// One block of a plan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Block {
    pub pos: Pos,
    pub material: Material,
    /// Which way the bot faces when placing it, for stairs and doors.
    pub facing: Option<Facing>,
}

/// The houses are 7x7, so the inside is 5x5.
pub const HOUSE_SIZE: i32 = 7;
const WALL_HEIGHT: i32 = 3;

/// What a plan builds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Building {
    /// A cottage to live in.
    House,
    /// A house with wide front windows and crafting tables inside.
    Workshop,
    /// A house with chests along its walls, which join the stockpile.
    Storage,
    /// A fence round a field; laid out from the field, not by `plan`.
    FarmFence,
}

impl Building {
    /// The building a name like `House` (as `{:?}` writes it) stands for.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::House, Self::Workshop, Self::Storage, Self::FarmFence]
            .into_iter()
            .find(|b| format!("{b:?}") == name)
    }
}

/// Where a plan stands and which way it is turned, so the plans are written once, with the
/// door on local north (`z = 0`), and placed turned to face `front`.
#[derive(Clone, Copy)]
struct Frame {
    origin: Pos,
    quarters: i32,
}

impl Frame {
    fn new(origin: Pos, front: Facing) -> Self {
        let quarters = match front {
            Facing::North => 0,
            Facing::East => 1,
            Facing::South => 2,
            Facing::West => 3,
        };
        Self { origin, quarters }
    }

    /// The world position of a local one.
    fn place(self, lx: i32, y: i32, lz: i32) -> Pos {
        let last = HOUSE_SIZE - 1;
        let (x, z) = match self.quarters {
            0 => (lx, lz),
            1 => (last - lz, lx),
            2 => (last - lx, last - lz),
            _ => (lz, last - lx),
        };
        (self.origin.0 + x, self.origin.1 + y, self.origin.2 + z)
    }
}

/// Plans a building: a cobblestone footing, log corner posts, plank walls with windows, a door
/// in the middle of the front, and a gabled roof of stairs with plank gable ends and ridge.
/// Workshops and storage huts add what stands inside.
///
/// `origin` is the corner with the smallest x and z, at floor level. `front` is the side the
/// door is on. Returns the blocks in the order to build them, and the blocks that must stay
/// open: the inside, the windows and the doorway.
pub fn plan(kind: Building, origin: Pos, front: Facing) -> (Vec<Block>, Vec<Pos>) {
    let last = HOUSE_SIZE - 1;
    let mid = HOUSE_SIZE / 2;
    let frame = Frame::new(origin, front);
    let quarters = frame.quarters as u8;
    let mut blocks = Vec::new();
    let mut open = Vec::new();
    let mut add = |lx: i32, y: i32, lz: i32, material: Material, facing: Option<Facing>| {
        blocks.push(Block {
            pos: frame.place(lx, y, lz),
            material,
            facing: facing.map(|f| f.turned(quarters)),
        });
    };

    let edge = |lx: i32, lz: i32| lx == 0 || lz == 0 || lx == last || lz == last;
    let corner = |lx: i32, lz: i32| (lx == 0 || lx == last) && (lz == 0 || lz == last);
    let door = |lx: i32, lz: i32, y: i32| (lx, lz) == (mid, 0) && y < 2;
    let window = |lx: i32, lz: i32, y: i32| {
        y == 1
            && ((lz == mid && (lx == 0 || lx == last))
                || (lx == mid && lz == last)
                // Workshops get two more windows, either side of the door.
                || (kind == Building::Workshop && lz == 0 && (lx == mid - 2 || lx == mid + 2)))
    };

    for y in 0..WALL_HEIGHT {
        for lx in 0..HOUSE_SIZE {
            for lz in 0..HOUSE_SIZE {
                if !edge(lx, lz) || door(lx, lz, y) || window(lx, lz, y) {
                    continue;
                }
                let material = if corner(lx, lz) {
                    Material::Log
                } else if y == 0 {
                    Material::Cobblestone
                } else {
                    Material::Planks
                };
                add(lx, y, lz, material, None);
            }
        }
    }

    // What stands inside, on the floor (local cells, and which way the placer looks).
    // Chests keep a gap between them so they stay single.
    let furniture: Vec<(i32, i32, Material, Option<Facing>)> = match kind {
        Building::House | Building::FarmFence => Vec::new(),
        Building::Workshop => vec![
            (1, last - 1, Material::CraftingTable, None),
            (last - 1, last - 1, Material::CraftingTable, None),
        ],
        Building::Storage => vec![
            (1, last - 1, Material::Chest, Some(Facing::South)),
            (mid, last - 1, Material::Chest, Some(Facing::South)),
            (last - 1, last - 1, Material::Chest, Some(Facing::South)),
            (last - 1, mid, Material::Chest, Some(Facing::East)),
        ],
    };
    for &(lx, lz, material, facing) in &furniture {
        add(lx, 0, lz, material, facing);
    }

    // The roof ridge runs from side to side; each slope rises from the front or back wall.
    // Gable ends first, so the stairs of each row have something to go against.
    for h in 0..mid {
        let y = WALL_HEIGHT + h;
        // The top row of each gable is part of the ridge.
        for lx in [0, last] {
            for lz in (h + 1..last - h).filter(|_| h < mid - 1) {
                add(lx, y, lz, Material::Planks, None);
            }
        }
        for lx in 0..HOUSE_SIZE {
            add(lx, y, h, Material::WoodenStairs, Some(Facing::South));
            add(lx, y, last - h, Material::WoodenStairs, Some(Facing::North));
        }
    }
    for lx in 0..HOUSE_SIZE {
        add(lx, WALL_HEIGHT + mid - 1, mid, Material::Planks, None);
    }
    // The door last, from outside, once nobody needs to get in to build.
    add(mid, 0, 0, Material::WoodenDoor, Some(Facing::South));

    for y in 0..WALL_HEIGHT {
        for lx in 0..HOUSE_SIZE {
            for lz in 0..HOUSE_SIZE {
                let furnished = y == 0 && furniture.iter().any(|&(fx, fz, ..)| (fx, fz) == (lx, lz));
                if !furnished && (!edge(lx, lz) || window(lx, lz, y) || (door(lx, lz, y) && y > 0)) {
                    open.push(frame.place(lx, y, lz));
                }
            }
        }
    }
    (blocks, open)
}

/// The columns of a fence ring one block outside the rectangle `min..=max`, less the middle of
/// the side `gap` faces, which is left open as a gate.
pub fn fence_ring(min: (i32, i32), max: (i32, i32), gap: Facing) -> Vec<(i32, i32)> {
    let (x0, z0, x1, z1) = (min.0 - 1, min.1 - 1, max.0 + 1, max.1 + 1);
    let (mx, mz) = ((x0 + x1) / 2, (z0 + z1) / 2);
    let gate = match gap {
        Facing::North => (mx, z0),
        Facing::South => (mx, z1),
        Facing::West => (x0, mz),
        Facing::East => (x1, mz),
    };
    let mut ring = Vec::new();
    for x in x0..=x1 {
        for z in z0..=z1 {
            if (x == x0 || x == x1 || z == z0 || z == z1) && (x, z) != gate {
                ring.push((x, z));
            }
        }
    }
    ring
}

/// How many of each material a plan takes.
#[cfg(test)]
pub fn bill_of_materials(blocks: &[Block]) -> Vec<(Material, u32)> {
    let mut bill: Vec<(Material, u32)> = Vec::new();
    for block in blocks {
        match bill.iter_mut().find(|(m, _)| *m == block.material) {
            Some((_, n)) => *n += 1,
            None => bill.push((block.material, 1)),
        }
    }
    bill
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_house_has_a_roof_door_and_windows() {
        let (blocks, open) = plan(Building::House, (0, 64, 0), Facing::North);
        let bill = bill_of_materials(&blocks);
        let count = |m| bill.iter().find(|(x, _)| *x == m).map_or(0, |(_, n)| *n);
        assert_eq!(count(Material::Log), 12);
        assert_eq!(count(Material::Cobblestone), 19);
        assert_eq!(count(Material::WoodenStairs), 42);
        assert_eq!(count(Material::WoodenDoor), 1);
        // Walls less the door top and three windows, gable ends and the ridge.
        assert_eq!(count(Material::Planks), 36 + 16 + 7);
        // The door is in the middle of the north wall and the doorway stays open above it.
        assert!(blocks.iter().any(|b| b.pos == (3, 64, 0) && b.material == Material::WoodenDoor));
        assert!(open.contains(&(3, 65, 0)));
        assert!(open.contains(&(3, 64, 3)));
        // Front stairs rise towards the ridge.
        let front = blocks.iter().find(|b| b.pos == (2, 67, 0)).unwrap();
        assert_eq!((front.material, front.facing), (Material::WoodenStairs, Some(Facing::South)));
    }

    #[test]
    fn houses_turn_to_face_the_square() {
        let (blocks, _) = plan(Building::House, (0, 64, 0), Facing::East);
        let door = blocks.iter().find(|b| b.material == Material::WoodenDoor).unwrap();
        assert_eq!(door.pos, (6, 64, 3));
        assert_eq!(door.facing, Some(Facing::West));
        // The front slope now rises westwards.
        let eave = blocks.iter().find(|b| b.pos == (6, 67, 2)).unwrap();
        assert_eq!(eave.facing, Some(Facing::West));
        assert!(blocks.iter().all(|b| (0..7).contains(&b.pos.0) && (0..7).contains(&b.pos.2)));
    }

    fn count(blocks: &[Block], material: Material) -> u32 {
        bill_of_materials(blocks)
            .iter()
            .find(|(m, _)| *m == material)
            .map_or(0, |(_, n)| *n)
    }

    #[test]
    fn a_fence_ring_surrounds_the_field_with_one_gate() {
        let ring = fence_ring((10, 10), (14, 14), Facing::South);
        // 7x7 ring is 24 columns, less the gate.
        assert_eq!(ring.len(), 23);
        assert!(!ring.contains(&(12, 15)));
        assert!(ring.contains(&(12, 9)) && ring.contains(&(9, 12)) && ring.contains(&(15, 12)));
        assert!(ring.iter().all(|&(x, z)| x == 9 || x == 15 || z == 9 || z == 15));
        assert!(ring.iter().all(|&(x, z)| !((10..=14).contains(&x) && (10..=14).contains(&z))));
    }

    #[test]
    fn a_workshop_has_wide_windows_and_tables() {
        let (blocks, open) = plan(Building::Workshop, (0, 64, 0), Facing::North);
        assert_eq!(count(&blocks, Material::CraftingTable), 2);
        // Two more windows than the house, so two fewer wall blocks.
        assert_eq!(count(&blocks, Material::Planks), 36 + 16 + 7 - 2);
        assert!(open.contains(&(1, 65, 0)) && open.contains(&(5, 65, 0)));
        // The tables stand on the floor, inside, and aren't in the open list.
        for table in blocks.iter().filter(|b| b.material == Material::CraftingTable) {
            assert_eq!(table.pos.1, 64);
            assert!(!open.contains(&table.pos));
        }
    }

    #[test]
    fn a_storage_hut_has_four_separate_chests_facing_the_door() {
        let (blocks, _) = plan(Building::Storage, (0, 64, 0), Facing::North);
        let chests: Vec<&Block> = blocks.iter().filter(|b| b.material == Material::Chest).collect();
        assert_eq!(chests.len(), 4);
        for a in &chests {
            for b in &chests {
                let apart = (a.pos.0 - b.pos.0).abs() + (a.pos.2 - b.pos.2).abs();
                assert!(a.pos == b.pos || apart > 1, "{:?} touches {:?}", a.pos, b.pos);
            }
        }
        // Placed looking south, so their fronts face the door in the north wall.
        assert!(chests.iter().filter(|c| c.facing == Some(Facing::South)).count() == 3);
        // Turned with the building.
        let (turned, _) = plan(Building::Storage, (0, 64, 0), Facing::East);
        assert!(turned.iter().any(|b| b.material == Material::Chest && b.facing == Some(Facing::West)));
    }

    #[test]
    fn every_kind_stays_inside_its_footprint_in_every_rotation() {
        for kind in [Building::House, Building::Workshop, Building::Storage] {
            for front in Facing::ALL {
                let (blocks, open) = plan(kind, (10, 64, 20), front);
                let inside = |p: &Pos| (10..17).contains(&p.0) && (20..27).contains(&p.2);
                assert!(blocks.iter().all(|b| inside(&b.pos)), "{kind:?} {front:?}");
                assert!(open.iter().all(inside));
                // The doorway's outside faces the way the building does.
                let door = blocks.iter().find(|b| b.material == Material::WoodenDoor).unwrap();
                assert_eq!(door.facing, Some(front.turned(2)));
            }
        }
    }
}
