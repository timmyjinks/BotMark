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

/// Buildings are laid out on a grid of 5x5 cells that share their edges: a log post every
/// `GRID` blocks, and three blocks of wall between posts, where the windows go. Every building
/// is two cells by two, so 9x9 with a 7x7 inside; the town's sites sit on the same grid.
pub const GRID: i32 = 4;
const CELLS: i32 = 2;
pub const HOUSE_SIZE: i32 = GRID * CELLS + 1;
/// A cobblestone footing, two rows of wall and a log beam along the top.
const WALL_HEIGHT: i32 = 4;

/// The houses earlier versions built: 7x7, with a 5x5 inside. Kept so a town from an earlier
/// run is finished the way it was started.
const COTTAGE_SIZE: i32 = 7;
const COTTAGE_WALL_HEIGHT: i32 = 3;

/// How a building is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Style {
    /// The 9x9 timber frame on the 5x5 grid.
    Grid,
    /// The 7x7 cottage of earlier versions.
    Cottage,
}

impl Style {
    pub fn size(self) -> i32 {
        match self {
            Self::Grid => HOUSE_SIZE,
            Self::Cottage => COTTAGE_SIZE,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Grid, Self::Cottage].into_iter().find(|s| format!("{s:?}") == name)
    }
}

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
    size: i32,
}

impl Frame {
    fn new(origin: Pos, front: Facing, size: i32) -> Self {
        let quarters = match front {
            Facing::North => 0,
            Facing::East => 1,
            Facing::South => 2,
            Facing::West => 3,
        };
        Self { origin, quarters, size }
    }

    /// The world position of a local one.
    fn place(self, lx: i32, y: i32, lz: i32) -> Pos {
        let last = self.size - 1;
        let (x, z) = match self.quarters {
            0 => (lx, lz),
            1 => (last - lz, lx),
            2 => (last - lx, last - lz),
            _ => (lz, last - lx),
        };
        (self.origin.0 + x, self.origin.1 + y, self.origin.2 + z)
    }
}

/// Plans a building in `style`; see `plan`.
pub fn plan_styled(style: Style, kind: Building, origin: Pos, front: Facing) -> (Vec<Block>, Vec<Pos>) {
    match style {
        Style::Grid => plan(kind, origin, front),
        Style::Cottage => cottage_plan(kind, origin, front),
    }
}

/// Plans a building on the 5x5 grid: a log post at every grid line, a cobblestone footing and
/// plank walls between them with a log beam along the top, a window in the middle of each
/// three-wide bay, the door in a bay of the front, and a gabled roof of stairs whose gable ends
/// carry the middle posts up to a log ridge. Workshops get wide windows that fill their bays;
/// workshops and storage huts add what stands inside.
///
/// Logs with a facing lie on their side along it; the rest stand upright.
///
/// `origin` is the corner with the smallest x and z, at floor level. `front` is the side the
/// door is on. Returns the blocks in the order to build them, and the blocks that must stay
/// open: the inside, the windows and the doorway.
pub fn plan(kind: Building, origin: Pos, front: Facing) -> (Vec<Block>, Vec<Pos>) {
    let last = HOUSE_SIZE - 1;
    let mid = HOUSE_SIZE / 2;
    let frame = Frame::new(origin, front, HOUSE_SIZE);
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
    let post = |lx: i32, lz: i32| edge(lx, lz) && lx % GRID == 0 && lz % GRID == 0;
    // How far along its wall a column is, and which way that wall runs.
    let along = |lx: i32, lz: i32| if lz == 0 || lz == last { (lx, Facing::East) } else { (lz, Facing::South) };
    let door = |lx: i32, lz: i32, y: i32| (lx, lz) == (DOOR, 0) && y < 2;
    // The bay of the front wall the door is in keeps its wall either side of it.
    let door_bay = |lx: i32, lz: i32| lz == 0 && lx / GRID == DOOR / GRID;
    let window = |lx: i32, lz: i32, y: i32| {
        let (at, _) = along(lx, lz);
        let in_bay = match kind {
            Building::Workshop => at % GRID != 0,
            _ => at % GRID == GRID / 2,
        };
        edge(lx, lz) && !post(lx, lz) && (1..WALL_HEIGHT - 1).contains(&y) && in_bay && !door_bay(lx, lz)
    };

    for y in 0..WALL_HEIGHT {
        for lx in 0..HOUSE_SIZE {
            for lz in 0..HOUSE_SIZE {
                if !edge(lx, lz) || door(lx, lz, y) || window(lx, lz, y) {
                    continue;
                }
                let (material, facing) = if post(lx, lz) {
                    (Material::Log, None)
                } else if y == 0 {
                    (Material::Cobblestone, None)
                } else if y == WALL_HEIGHT - 1 {
                    (Material::Log, Some(along(lx, lz).1))
                } else {
                    (Material::Planks, None)
                };
                add(lx, y, lz, material, facing);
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
        Building::Storage => {
            let mut chests: Vec<_> = (1..last).step_by(2).map(|lx| (lx, last - 1, Material::Chest, Some(Facing::South))).collect();
            chests.push((1, mid, Material::Chest, Some(Facing::West)));
            chests.push((last - 1, mid, Material::Chest, Some(Facing::East)));
            chests
        }
    };
    for &(lx, lz, material, facing) in &furniture {
        add(lx, 0, lz, material, facing);
    }

    // The roof ridge runs from side to side; each slope rises from the front or back wall.
    // Gable ends first, so the stairs of each row have something to go against. The middle
    // posts of the side walls carry on up the gables to the ridge.
    for h in 0..mid {
        let y = WALL_HEIGHT + h;
        // The top row of each gable is part of the ridge.
        for lx in [0, last] {
            for lz in (h + 1..last - h).filter(|_| h < mid - 1) {
                add(lx, y, lz, if lz == mid { Material::Log } else { Material::Planks }, None);
            }
        }
        for lx in 0..HOUSE_SIZE {
            add(lx, y, h, Material::WoodenStairs, Some(Facing::South));
            add(lx, y, last - h, Material::WoodenStairs, Some(Facing::North));
        }
    }
    // The ridge: a beam lying between the gable posts, which stand.
    for lx in 0..HOUSE_SIZE {
        let facing = (lx != 0 && lx != last).then_some(Facing::East);
        add(lx, WALL_HEIGHT + mid - 1, mid, Material::Log, facing);
    }
    // The door last, from outside, once nobody needs to get in to build.
    add(DOOR, 0, 0, Material::WoodenDoor, Some(Facing::South));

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

/// Where along the front wall the door is: the middle of its first bay.
const DOOR: i32 = GRID / 2;

/// The cottage of earlier versions: a cobblestone footing, log corner posts, plank walls with
/// windows, a door in the middle of the front, and a gabled roof of stairs.
fn cottage_plan(kind: Building, origin: Pos, front: Facing) -> (Vec<Block>, Vec<Pos>) {
    const HOUSE_SIZE: i32 = COTTAGE_SIZE;
    const WALL_HEIGHT: i32 = COTTAGE_WALL_HEIGHT;
    let last = HOUSE_SIZE - 1;
    let mid = HOUSE_SIZE / 2;
    let frame = Frame::new(origin, front, HOUSE_SIZE);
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

/// The lowest height over the floor of the blocks that take a scaffold to reach: the roof rows
/// too far over the head of a bot on the floor.
pub const SCAFFOLD_FROM: i32 = 6;

/// Where the scaffold for a building's roof stands: a gangway two blocks up under the ridge,
/// with a step up to it behind the front wall. It's put up for the high rows of the roof and
/// taken down after, so it isn't part of the plan. It keeps clear of what stands inside.
pub fn scaffold(style: Style, kind: Building, origin: Pos, front: Facing) -> Vec<Pos> {
    // Cottages are low enough to do without.
    if kind == Building::FarmFence || style == Style::Cottage {
        return Vec::new();
    }
    let mid = HOUSE_SIZE / 2;
    let frame = Frame::new(origin, front, HOUSE_SIZE);
    let mut cells = vec![frame.place(2, 0, mid - 1), frame.place(2, 0, mid)];
    cells.extend((2..HOUSE_SIZE - 2).map(|lx| frame.place(lx, 1, mid)));
    cells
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
    fn a_house_is_framed_on_the_grid() {
        let (blocks, open) = plan(Building::House, (0, 64, 0), Facing::North);
        let at = |p: Pos| blocks.iter().find(|b| b.pos == p).map(|b| (b.material, b.facing));
        // Upright posts every four blocks along the walls, from the floor to the beam.
        for (x, z) in [(0, 0), (4, 0), (8, 0), (0, 4), (8, 4), (0, 8), (4, 8), (8, 8)] {
            for y in 64..68 {
                assert_eq!(at((x, y, z)), Some((Material::Log, None)), "post at {x} {y} {z}");
            }
        }
        // A cobblestone footing between them, and a beam lying along the top of each wall.
        assert_eq!(at((1, 64, 8)), Some((Material::Cobblestone, None)));
        assert_eq!(at((2, 67, 0)), Some((Material::Log, Some(Facing::East))));
        assert_eq!(at((0, 67, 2)), Some((Material::Log, Some(Facing::South))));
        // A window two high in the middle of every three-wide bay, but the door's.
        for p in [(6, 65, 0), (6, 66, 0), (2, 65, 8), (6, 66, 8), (0, 65, 2), (8, 66, 6)] {
            assert!(at(p).is_none() && open.contains(&p), "window at {p:?}");
        }
        assert_eq!(at((1, 65, 0)), Some((Material::Planks, None)));
        // The door in the middle of the front's first bay, its top open, a plank over it.
        assert_eq!(at((2, 64, 0)), Some((Material::WoodenDoor, Some(Facing::South))));
        assert!(open.contains(&(2, 65, 0)));
        assert_eq!(at((2, 66, 0)), Some((Material::Planks, None)));
        // The roof: front stairs rise to a log ridge; the side posts go on up the gables.
        assert_eq!(at((2, 68, 0)), Some((Material::WoodenStairs, Some(Facing::South))));
        assert_eq!(at((4, 71, 4)), Some((Material::Log, Some(Facing::East))));
        for y in 68..72 {
            assert_eq!(at((0, y, 4)), Some((Material::Log, None)));
        }
        let bill = bill_of_materials(&blocks);
        let count = |m| bill.iter().find(|(x, _)| *x == m).map_or(0, |(_, n)| *n);
        assert_eq!(count(Material::WoodenStairs), 72);
        assert_eq!(count(Material::WoodenDoor), 1);
        // The inside stays clear.
        assert!(open.contains(&(4, 64, 4)) && open.contains(&(1, 67, 1)));
    }

    #[test]
    fn houses_turn_to_face_the_square() {
        let (blocks, _) = plan(Building::House, (0, 64, 0), Facing::East);
        let door = blocks.iter().find(|b| b.material == Material::WoodenDoor).unwrap();
        assert_eq!(door.pos, (8, 64, 2));
        assert_eq!(door.facing, Some(Facing::West));
        // The front slope now rises westwards, and the front beam runs north and south.
        let eave = blocks.iter().find(|b| b.pos == (8, 68, 2)).unwrap();
        assert_eq!(eave.facing, Some(Facing::West));
        let beam = blocks.iter().find(|b| b.pos == (8, 67, 2)).unwrap();
        assert_eq!((beam.material, beam.facing), (Material::Log, Some(Facing::South)));
        assert!(blocks.iter().all(|b| (0..9).contains(&b.pos.0) && (0..9).contains(&b.pos.2)));
    }

    #[test]
    fn earlier_cottages_keep_their_plan() {
        let (blocks, open) = plan_styled(Style::Cottage, Building::House, (0, 64, 0), Facing::North);
        assert!(blocks.iter().all(|b| (0..7).contains(&b.pos.0) && (0..7).contains(&b.pos.2)));
        assert_eq!(count(&blocks, Material::Log), 12);
        assert_eq!(count(&blocks, Material::WoodenStairs), 42);
        assert!(blocks.iter().any(|b| b.pos == (3, 64, 0) && b.material == Material::WoodenDoor));
        assert!(open.contains(&(3, 65, 0)));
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
        let (house, _) = plan(Building::House, (0, 64, 0), Facing::North);
        assert_eq!(count(&blocks, Material::CraftingTable), 2);
        // Seven bays open their whole width, two high: two more blocks each than a house's.
        assert_eq!(count(&blocks, Material::Planks), count(&house, Material::Planks) - 7 * 2 * 2);
        assert!(open.contains(&(5, 65, 0)) && open.contains(&(7, 66, 0)) && open.contains(&(0, 65, 1)));
        // The door's bay keeps its wall.
        assert!(!open.contains(&(1, 65, 0)));
        // The tables stand on the floor, inside, and aren't in the open list.
        for table in blocks.iter().filter(|b| b.material == Material::CraftingTable) {
            assert_eq!(table.pos.1, 64);
            assert!(!open.contains(&table.pos));
        }
    }

    #[test]
    fn a_storage_hut_has_six_separate_chests_facing_in() {
        let (blocks, _) = plan(Building::Storage, (0, 64, 0), Facing::North);
        let chests: Vec<&Block> = blocks.iter().filter(|b| b.material == Material::Chest).collect();
        assert_eq!(chests.len(), 6);
        for a in &chests {
            for b in &chests {
                let apart = (a.pos.0 - b.pos.0).abs() + (a.pos.2 - b.pos.2).abs();
                assert!(a.pos == b.pos || apart > 1, "{:?} touches {:?}", a.pos, b.pos);
            }
        }
        // Along the back, placed looking south so their fronts face the door in the north wall.
        assert!(chests.iter().filter(|c| c.facing == Some(Facing::South)).count() == 4);
        // Turned with the building.
        let (turned, _) = plan(Building::Storage, (0, 64, 0), Facing::East);
        assert!(turned.iter().any(|b| b.material == Material::Chest && b.facing == Some(Facing::West)));
    }

    #[test]
    fn every_kind_stays_inside_its_footprint_in_every_rotation() {
        for kind in [Building::House, Building::Workshop, Building::Storage] {
            for front in Facing::ALL {
                let (blocks, open) = plan(kind, (10, 64, 20), front);
                let inside = |p: &Pos| (10..19).contains(&p.0) && (20..29).contains(&p.2);
                assert!(blocks.iter().all(|b| inside(&b.pos)), "{kind:?} {front:?}");
                assert!(open.iter().all(inside));
                // The doorway's outside faces the way the building does.
                let door = blocks.iter().find(|b| b.material == Material::WoodenDoor).unwrap();
                assert_eq!(door.facing, Some(front.turned(2)));
            }
        }
    }
}
