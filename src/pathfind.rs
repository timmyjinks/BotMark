//! A* over the blocks a player can stand in, using the moves the bot's physics can make:
//! walking (also diagonally), jumping up one block, dropping up to three, and swimming.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use pumpkin_data::{Block, BlockStateId, tag};

use crate::world::{self, AIR, WorldView};

pub type Pos = (i32, i32, i32);

const MAX_DROP: i32 = 3;
/// Swimming is slow and climbing out is hard, so paths go round water when they can.
const SWIM_COST: f32 = 12.0;
const JUMP_COST: f32 = 0.5;
/// Leaves in the way are broken and walked through, as a player would under a low canopy.
/// Each one costs this much walking, so open ground is still taken when there is any.
const LEAF_COST: f32 = 3.0;
/// How far a search that got no closer to its target must have reached to be worth following.
const MIN_ESCAPE_DISTANCE: f32 = 6.0;

/// What occupies a block, as far as walking through or standing on it goes.
fn top_of_collision(state: u16) -> Option<f64> {
    if state == AIR {
        return None;
    }
    BlockStateId::new_or_air(state)
        .to_state()
        .get_block_collision_shapes()
        .map(|shape| shape.max.y)
        .reduce(f64::max)
}

fn is_hazard(state: u16) -> bool {
    let block = BlockStateId::new_or_air(state).to_block();
    [
        &Block::LAVA,
        &Block::FIRE,
        &Block::SOUL_FIRE,
        &Block::CACTUS,
        &Block::MAGMA_BLOCK,
        &Block::CAMPFIRE,
        &Block::SWEET_BERRY_BUSH,
        &Block::POWDER_SNOW,
    ]
    .iter()
    .any(|hazard| hazard.id == block.id)
}

pub fn is_water(state: u16) -> bool {
    state != AIR && BlockStateId::new_or_air(state).to_state().is_liquid() && !is_hazard(state)
}

/// A wooden door, which bots open to walk through.
pub fn is_door(state: u16) -> bool {
    state != AIR
        && tag::Block::MINECRAFT_WOODEN_DOORS
            .1
            .contains(&BlockStateId::new_or_air(state).to_block().id.as_u16())
}

/// A wooden door that's shut, and so in the way until someone opens it.
pub fn is_closed_door(state: u16) -> bool {
    use pumpkin_data::block_properties::OakDoorLikeProperties;
    if !is_door(state) {
        return false;
    }
    let id = BlockStateId::new_or_air(state);
    !OakDoorLikeProperties::from_state_id(id).open
}

/// Feet can be in blocks no taller than a slab, which the physics steps onto.
fn feet_passable(state: u16) -> bool {
    is_door(state) || !is_hazard(state) && top_of_collision(state).is_none_or(|top| top <= 0.5)
}

fn head_passable(state: u16) -> bool {
    is_door(state) || !is_hazard(state) && top_of_collision(state).is_none()
}

/// Something to stand on that isn't taller than a block, so fences and walls aren't.
fn supports(state: u16) -> bool {
    !is_hazard(state) && top_of_collision(state).is_some_and(|top| top <= 1.0)
}

/// Whether a bot can be at `pos`: standing on the block below, or swimming.
pub fn can_stand(view: &WorldView, pos: Pos) -> bool {
    let (x, y, z) = pos;
    if !view.is_chunk_loaded(x, z) {
        return false;
    }
    let feet = view.block(x, y, z);
    if !feet_passable(feet) || !head_passable(view.block(x, y + 1, z)) {
        return false;
    }
    is_water(feet) || supports(view.block(x, y - 1, z))
}

/// How many leaves fill the feet and head of `pos`, if breaking them would leave a dry place
/// to stand; 0 if there are none, or if anything else is in the way.
pub fn leaves_in_the_way(view: &WorldView, (x, y, z): Pos) -> u32 {
    if !view.is_chunk_loaded(x, z) || !supports(view.block(x, y - 1, z)) {
        return 0;
    }
    let (feet, head) = (view.block(x, y, z), view.block(x, y + 1, z));
    if is_water(feet) {
        return 0;
    }
    let leaf = |state: u16, open: fn(u16) -> bool| {
        if world::is_leaves(state) { Some(1) } else if open(state) { Some(0) } else { None }
    };
    match (leaf(feet, feet_passable), leaf(head, head_passable)) {
        (Some(a), Some(b)) => a + b,
        _ => 0,
    }
}

fn passable(view: &WorldView, (x, y, z): Pos) -> bool {
    feet_passable(view.block(x, y, z)) && head_passable(view.block(x, y + 1, z))
}

/// The block a bot whose feet are at `y` counts as standing in.
pub fn node_of(x: f64, y: f64, z: f64) -> Pos {
    (x.floor() as i32, (y + 0.5).floor() as i32, z.floor() as i32)
}

#[derive(PartialEq)]
struct Open {
    f: f32,
    g: f32,
    pos: Pos,
}

impl Eq for Open {}

impl Ord for Open {
    fn cmp(&self, other: &Self) -> Ordering {
        // A min-heap on f, preferring nodes further along on ties.
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| self.g.total_cmp(&other.g))
    }
}

impl PartialOrd for Open {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn heuristic(a: Pos, b: Pos) -> f32 {
    let dx = (a.0 - b.0).abs() as f32;
    let dz = (a.2 - b.2).abs() as f32;
    let dy = (a.1 - b.1).abs() as f32;
    let (small, large) = if dx < dz { (dx, dz) } else { (dz, dx) };
    large + small * (std::f32::consts::SQRT_2 - 1.0) + dy
}

/// Where a bot at `from` can get to in one move, and what it costs.
fn neighbors(view: &WorldView, from: Pos, out: &mut Vec<(Pos, f32)>) {
    out.clear();
    let (x, y, z) = from;
    let swimming = is_water(view.block(x, y, z));
    for (dx, dz) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ] {
        let diagonal = dx != 0 && dz != 0;
        // Don't cut corners: both blocks beside a diagonal move must be clear.
        if diagonal && (!passable(view, (x + dx, y, z)) || !passable(view, (x, y, z + dz))) {
            continue;
        }
        let base = if diagonal { std::f32::consts::SQRT_2 } else { 1.0 };
        let (nx, nz) = (x + dx, z + dz);
        let water_cost = |pos: Pos| {
            if is_water(view.block(pos.0, pos.1, pos.2)) {
                SWIM_COST
            } else {
                0.0
            }
        };

        let level = (nx, y, nz);
        if can_stand(view, level) {
            out.push((level, base + water_cost(level)));
            continue;
        }
        // Straight on through leaves at feet or head height, breaking them on the way.
        if !diagonal && !swimming {
            let leaves = leaves_in_the_way(view, level);
            if leaves > 0 {
                out.push((level, base + LEAF_COST * leaves as f32));
                continue;
            }
        }

        // Jump up a block, which needs room above our head.
        let up = (nx, y + 1, nz);
        if !diagonal && head_passable(view.block(x, y + 2, z)) && can_stand(view, up) {
            out.push((up, base + JUMP_COST + water_cost(up)));
            continue;
        }

        // Walk off an edge and fall onto the first thing below.
        if swimming || !passable(view, level) {
            continue;
        }
        for drop in 1..=MAX_DROP {
            let down = (nx, y - drop, nz);
            if !feet_passable(view.block(nx, y - drop, nz)) {
                break;
            }
            if can_stand(view, down) {
                out.push((down, base + 0.2 * drop as f32 + water_cost(down)));
                break;
            }
        }
    }
}

pub struct Path {
    /// Every block the bot passes through, starting after `from`.
    pub nodes: Vec<Pos>,
    /// Whether the path ends at a goal, rather than as close as the search budget got.
    pub complete: bool,
}

/// Finds a path from `from` to any position `is_goal` accepts, heading towards `target`.
/// Gives up after visiting `budget` positions, returning the path to the closest one if that
/// gets any closer than `from`.
pub fn find_path(
    view: &WorldView,
    from: Pos,
    target: Pos,
    budget: usize,
    is_goal: impl Fn(Pos) -> bool,
) -> Option<Path> {
    let mut open = BinaryHeap::new();
    let mut came_from: HashMap<Pos, Pos> = HashMap::new();
    let mut best_g: HashMap<Pos, f32> = HashMap::new();
    let mut moves = Vec::with_capacity(8);

    best_g.insert(from, 0.0);
    open.push(Open {
        f: heuristic(from, target),
        g: 0.0,
        pos: from,
    });
    let mut closest = (heuristic(from, target), from);
    let mut visited = 0;
    let mut out_of_budget = false;

    while let Some(Open { g, pos, .. }) = open.pop() {
        if best_g.get(&pos).is_some_and(|&best| g > best) {
            continue;
        }
        if is_goal(pos) {
            return Some(Path {
                nodes: rebuild(&came_from, from, pos),
                complete: true,
            });
        }
        let h = heuristic(pos, target);
        if h < closest.0 {
            closest = (h, pos);
        }
        visited += 1;
        if visited >= budget {
            out_of_budget = true;
            break;
        }
        neighbors(view, pos, &mut moves);
        for &(next, cost) in &moves {
            let next_g = g + cost;
            if best_g.get(&next).is_none_or(|&best| next_g < best) {
                best_g.insert(next, next_g);
                came_from.insert(next, pos);
                open.push(Open {
                    f: next_g + heuristic(next, target),
                    g: next_g,
                    pos: next,
                });
            }
        }
    }

    if closest.1 == from && out_of_budget {
        // Nothing got closer to the target, as in a hollow whose way out leads away from it.
        // Head for the furthest place the search reached, so the next search starts from
        // somewhere new rather than failing again from here.
        let furthest = best_g
            .keys()
            .map(|&pos| (heuristic(from, pos), pos))
            .filter(|&(distance, _)| distance >= MIN_ESCAPE_DISTANCE)
            .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if let Some((_, pos)) = furthest {
            closest.1 = pos;
        }
    }
    (closest.1 != from).then(|| Path {
        nodes: rebuild(&came_from, from, closest.1),
        complete: false,
    })
}

fn rebuild(came_from: &HashMap<Pos, Pos>, from: Pos, to: Pos) -> Vec<Pos> {
    let mut nodes = vec![to];
    let mut current = to;
    while let Some(&previous) = came_from.get(&current) {
        if previous == from {
            break;
        }
        nodes.push(previous);
        current = previous;
    }
    nodes.reverse();
    nodes
}

/// Whether something can be placed at or walked through `pos` without first being broken.
pub fn is_open(state: u16) -> bool {
    state == AIR || BlockStateId::new_or_air(state).to_state().replaceable()
}

/// Whether a block can be placed against `state`.
pub fn is_support(state: u16) -> bool {
    world::has_collision(state) && !BlockStateId::new_or_air(state).to_state().replaceable()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_shut_door_from_an_open_one() {
        use pumpkin_data::block_properties::OakDoorLikeProperties;
        let door = &Block::OAK_DOOR;
        let mut props = OakDoorLikeProperties::default(door);
        props.open = false;
        let shut = props.to_state_id(door).as_u16();
        props.open = true;
        let open = props.to_state_id(door).as_u16();
        assert!(is_closed_door(shut));
        assert!(!is_closed_door(open));
        assert!(!is_closed_door(AIR));
    }
    use crate::world::{World, flat_test_world};

    const STONE: u16 = 1;

    fn path(world: &World, from: Pos, to: Pos) -> Option<Path> {
        find_path(&world.view(), from, to, 10_000, |pos| pos == to)
    }

    #[test]
    fn walks_across_flat_ground() {
        let world = flat_test_world();
        let found = path(&world, (0, 64, 0), (5, 64, 3)).unwrap();
        assert!(found.complete);
        assert_eq!(*found.nodes.last().unwrap(), (5, 64, 3));
        // Diagonal moves make it shorter than walking each axis.
        assert_eq!(found.nodes.len(), 5);
    }

    #[test]
    fn goes_around_walls_and_over_steps() {
        let world = flat_test_world();
        // A wall two high at x=2 for z in -3..=3, and a one-block step at x=-2.
        for z in -3..=3 {
            world.set_block(2, 64, z, STONE);
            world.set_block(2, 65, z, STONE);
        }
        world.set_block(-2, 64, 0, STONE);

        let around = path(&world, (0, 64, 0), (4, 64, 0)).unwrap();
        assert!(around.complete);
        // Never through or over the wall, so round one of its ends.
        assert!(around.nodes.iter().all(|&(x, _, z)| x != 2 || z.abs() > 3));
        assert!(around.nodes.iter().all(|&(_, y, _)| y == 64));

        let over = path(&world, (0, 64, 0), (-2, 65, 0)).unwrap();
        assert!(over.complete);
        assert_eq!(over.nodes, vec![(-1, 64, 0), (-2, 65, 0)]);
    }

    #[test]
    fn drops_but_does_not_climb_two_blocks() {
        let world = flat_test_world();
        for y in 64..66 {
            world.set_block(1, y, 0, STONE);
        }
        // From the pillar top at (1, 66, 0) we can drop down, but not get back up.
        let down = path(&world, (1, 66, 0), (2, 64, 0)).unwrap();
        assert!(down.complete);
        assert_eq!(down.nodes, vec![(2, 64, 0)]);
        let up = path(&world, (0, 64, 0), (1, 66, 0));
        assert!(up.is_none_or(|p| !p.complete));
    }

    #[test]
    fn returns_partial_paths_within_budget() {
        let world = flat_test_world();
        let found = find_path(&world.view(), (0, 64, 0), (40, 64, 0), 20, |pos| {
            pos == (40, 64, 0)
        })
        .unwrap();
        assert!(!found.complete);
        assert!(found.nodes.last().unwrap().0 > 0);
    }

    #[test]
    fn leaves_a_hollow_when_the_budget_runs_out() {
        let world = flat_test_world();
        // A ring wall two high round the start, open only on the far side from the target, and
        // a long wall beyond so the way out leads away from the target.
        for x in -3i32..=3 {
            for z in -3i32..=3 {
                if x.abs() == 3 || z.abs() == 3 {
                    world.set_block(x, 64, z, STONE);
                    world.set_block(x, 65, z, STONE);
                }
            }
        }
        world.set_block(-3, 64, 0, 0);
        world.set_block(-3, 65, 0, 0);
        let found = find_path(&world.view(), (2, 64, 0), (300, 64, 0), 30, |pos| pos == (300, 64, 0))
            .expect("a partial path out of the hollow");
        assert!(!found.complete);
        let end = *found.nodes.last().unwrap();
        assert!(heuristic((2, 64, 0), end) >= MIN_ESCAPE_DISTANCE);
    }

    #[test]
    fn walks_in_under_a_low_canopy_through_the_leaves() {
        let world = flat_test_world();
        let leaves = Block::OAK_LEAVES.default_state.id.as_u16();
        // A trunk at (10, 64, 0) with leaves at head height all round it, and some at feet
        // height too: there is no way to the trunk but through them.
        world.set_block(10, 64, 0, Block::OAK_LOG.default_state.id.as_u16());
        for x in 7..=13 {
            for z in -3..=3 {
                if (x, z) != (10, 0) {
                    world.set_block(x, 65, z, leaves);
                }
            }
        }
        world.set_block(9, 64, 0, leaves);
        let view = world.view();
        assert_eq!(leaves_in_the_way(&view, (9, 64, 0)), 2);
        assert_eq!(leaves_in_the_way(&view, (8, 64, 0)), 1);
        assert_eq!(leaves_in_the_way(&view, (2, 64, 0)), 0);
        let found = find_path(&view, (2, 64, 0), (10, 64, 0), 4000, |pos| pos == (9, 64, 0)).expect("a way in");
        assert!(found.complete);
        // Open ground is still preferred: with a gap in the canopy, the path uses it.
        drop(view);
        for x in 7..=9 {
            world.set_block(x, 65, 0, 0);
        }
        world.set_block(9, 64, 0, 0);
        let view = world.view();
        let found = find_path(&view, (2, 64, 0), (10, 64, 0), 4000, |pos| pos == (9, 64, 0)).unwrap();
        assert!(found.nodes.iter().all(|&p| leaves_in_the_way(&view, p) == 0), "{:?}", found.nodes);
    }
}
