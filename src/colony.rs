//! The town all colony bots share: where it is, which trees are known, which houses are being
//! built, and who has claimed what. Bots ask it for work; the planner keeps it current.
//!
//! Lock order: the colony before the world, never the other way round.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::BlockStateId;

use crate::pathfind::{Pos, is_open, is_support};
use crate::world::{self, World, WorldView};

/// Claims nobody finished in this long are released, e.g. when a bot died or got stuck.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(45);
/// A house is 5x5 with 3 high walls and a flat roof. Plots are this far apart.
const HOUSE_SIZE: i32 = 5;
const WALL_HEIGHT: i32 = 3;
const PLOT_SPACING: i32 = 8;
/// Trees that bots failed to reach this many times are left alone.
const MAX_TREE_FAILURES: u32 = 3;
/// How far from the town center houses and trees may be, vertically.
const TOWN_HEIGHT_RANGE: i32 = 10;
const MIN_TREE_RADIUS: i32 = 48;
const MAX_TREE_RADIUS: i32 = 112;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Job {
    Idle,
    Gathering,
    Building,
}

#[derive(Clone, Copy)]
struct BotStatus {
    pos: (f64, f64, f64),
    job: Job,
    logs: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StepKind {
    /// Break a plant or snow in the way.
    Clear,
    /// Place a log.
    Place,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Step {
    pub pos: Pos,
    pub kind: StepKind,
}

impl Step {
    fn is_done(&self, view: &WorldView) -> bool {
        let state = view.block(self.pos.0, self.pos.1, self.pos.2);
        match self.kind {
            StepKind::Clear => is_open(state),
            StepKind::Place => !is_open(state),
        }
    }
}

struct Plot {
    number: u32,
    /// The north-west corner of the house at floor level.
    origin: Pos,
    steps: Vec<Step>,
    claims: HashMap<Pos, (u32, Instant)>,
    finished: bool,
}

impl Plot {
    fn contains_column(&self, x: i32, z: i32, margin: i32) -> bool {
        x >= self.origin.0 - margin
            && x < self.origin.0 + HOUSE_SIZE + margin
            && z >= self.origin.2 - margin
            && z < self.origin.2 + HOUSE_SIZE + margin
    }
}

/// A job handed to a bot.
#[derive(Clone, Copy, Debug)]
pub struct BuildJob {
    pub plot: u32,
    pub step: Step,
}

#[derive(Default)]
struct ColonyState {
    center: Option<Pos>,
    trees: Vec<Pos>,
    tree_claims: HashMap<Pos, (u32, Instant)>,
    /// How often bots failed to get to or fell each tree.
    tree_failures: HashMap<Pos, u32>,
    tree_radius: i32,
    plots: Vec<Plot>,
    /// Sites that didn't fit a house, and when, so they are retried later.
    rejected_sites: HashMap<(i32, i32), Instant>,
    bots: HashMap<u32, BotStatus>,
    houses_built: u32,
    trees_felled: u32,
    announcements: VecDeque<String>,
    /// Blocks within this many of the world spawn can only be changed by operators.
    spawn_protection: i32,
    world_spawn: Option<(i32, i32)>,
}

impl ColonyState {
    /// Whether any block of the columns from `min` to `max` is in spawn protection.
    fn protects(&self, min: (i32, i32), max: (i32, i32)) -> bool {
        self.world_spawn.is_some_and(|(sx, sz)| {
            let r = self.spawn_protection;
            r > 0 && max.0 >= sx - r && min.0 <= sx + r && max.1 >= sz - r && min.1 <= sz + r
        })
    }
}

#[derive(Default)]
pub struct Colony {
    state: Mutex<ColonyState>,
}

static COLONY: LazyLock<Colony> = LazyLock::new(Colony::default);

/// House sites around the town center, nearest first. (0, 0) is the town square.
static SITES: LazyLock<Vec<(i32, i32)>> = LazyLock::new(|| {
    let mut sites = Vec::new();
    for ring in 1..=6i32 {
        for gx in -ring..=ring {
            for gz in -ring..=ring {
                if gx.abs().max(gz.abs()) == ring {
                    sites.push((gx, gz));
                }
            }
        }
    }
    sites.sort_by_key(|&(gx, gz)| gx * gx + gz * gz);
    sites
});

fn distance_sq(a: (f64, f64, f64), b: Pos) -> f64 {
    let dx = a.0 - (f64::from(b.0) + 0.5);
    let dy = a.1 - f64::from(b.1);
    let dz = a.2 - (f64::from(b.2) + 0.5);
    dx * dx + dy * dy + dz * dz
}

fn claim_valid(claim: Option<&(u32, Instant)>, bot: u32) -> bool {
    claim.is_some_and(|&(owner, at)| owner != bot && at.elapsed() < CLAIM_TIMEOUT)
}

impl Colony {
    pub fn shared() -> &'static Self {
        &COLONY
    }

    pub fn center(&self) -> Option<Pos> {
        self.state.lock().unwrap().center
    }

    /// The first bot to stand somewhere founds the town there.
    pub fn found(&self, at: Pos) {
        let mut state = self.state.lock().unwrap();
        if state.center.is_none() {
            log::info!("Colony founded at {} {} {}", at.0, at.1, at.2);
            state.center = Some(at);
            state.tree_radius = MIN_TREE_RADIUS;
        }
    }

    pub fn set_spawn_protection(&self, radius: i32) {
        self.state.lock().unwrap().spawn_protection = radius;
    }

    pub fn set_world_spawn(&self, x: i32, z: i32) {
        self.state.lock().unwrap().world_spawn = Some((x, z));
    }

    pub fn report(&self, bot: u32, pos: (f64, f64, f64), job: Job, logs: u32) {
        self.state
            .lock()
            .unwrap()
            .bots
            .insert(bot, BotStatus { pos, job, logs });
    }

    pub fn leave(&self, bot: u32) {
        let mut state = self.state.lock().unwrap();
        state.bots.remove(&bot);
        state.tree_claims.retain(|_, (owner, _)| *owner != bot);
        for plot in &mut state.plots {
            plot.claims.retain(|_, (owner, _)| *owner != bot);
        }
    }

    pub fn take_announcement(&self) -> Option<String> {
        self.state.lock().unwrap().announcements.pop_front()
    }

    /// Claims the known tree nearest to `pos` that nobody else is felling.
    pub fn claim_tree(&self, bot: u32, pos: (f64, f64, f64)) -> Option<Pos> {
        let mut state = self.state.lock().unwrap();
        let tree = state
            .trees
            .iter()
            .filter(|tree| !claim_valid(state.tree_claims.get(*tree), bot))
            .min_by(|a, b| distance_sq(pos, **a).total_cmp(&distance_sq(pos, **b)))
            .copied()?;
        state.tree_claims.insert(tree, (bot, Instant::now()));
        Some(tree)
    }

    pub fn release_tree(&self, tree: Pos, felled: bool) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.remove(&tree);
        if felled {
            state.trees.retain(|known| *known != tree);
            state.trees_felled += 1;
        }
    }

    /// A bot couldn't get to or fell `tree`; after a few tries nobody else bothers.
    pub fn tree_failed(&self, tree: Pos) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.remove(&tree);
        let failures = state.tree_failures.entry(tree).or_insert(0);
        *failures += 1;
        if *failures >= MAX_TREE_FAILURES {
            state.trees.retain(|known| *known != tree);
        }
    }

    pub fn has_trees(&self) -> bool {
        !self.state.lock().unwrap().trees.is_empty()
    }

    /// Claims the next block of a house to place or clear, near `pos`. Steps are taken in
    /// order, so foundations go in before walls and walls before the roof, and a block is only
    /// handed out once something it can be placed against is there.
    pub fn claim_build(&self, world: &World, bot: u32, pos: (f64, f64, f64)) -> Option<BuildJob> {
        let mut state = self.state.lock().unwrap();
        let view = world.view();
        let mut plots: Vec<usize> = (0..state.plots.len())
            .filter(|&i| !state.plots[i].finished)
            .collect();
        plots.sort_by(|&a, &b| {
            distance_sq(pos, state.plots[a].origin)
                .total_cmp(&distance_sq(pos, state.plots[b].origin))
        });

        for index in plots {
            let plot = &state.plots[index];
            let mut ready = Vec::new();
            for step in &plot.steps {
                if step.is_done(&view) || claim_valid(plot.claims.get(&step.pos), bot) {
                    continue;
                }
                let placeable = match step.kind {
                    StepKind::Clear => true,
                    StepKind::Place => {
                        // Clear steps for this block come first.
                        plot.steps.iter().all(|other| {
                            other.pos != step.pos
                                || other.kind != StepKind::Clear
                                || other.is_done(&view)
                        }) && support_face(&view, step.pos).is_some()
                    }
                };
                if placeable {
                    ready.push(*step);
                    // Only work near the front of the queue, so houses go up layer by layer.
                    if ready.len() >= 8 {
                        break;
                    }
                }
            }
            if let Some(step) = ready
                .into_iter()
                .min_by(|a, b| distance_sq(pos, a.pos).total_cmp(&distance_sq(pos, b.pos)))
            {
                let number = plot.number;
                state.plots[index]
                    .claims
                    .insert(step.pos, (bot, Instant::now()));
                return Some(BuildJob { plot: number, step });
            }
        }
        None
    }

    pub fn release_build(&self, job: BuildJob) {
        let mut state = self.state.lock().unwrap();
        if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
            plot.claims.remove(&job.step.pos);
        }
    }

    /// The blocks of an unfinished house that still need placing, which bots shouldn't stand in.
    pub fn pending_blocks(&self, world: &World, plot: u32) -> Vec<Pos> {
        let state = self.state.lock().unwrap();
        let view = world.view();
        state
            .plots
            .iter()
            .find(|p| p.number == plot)
            .map(|p| {
                p.steps
                    .iter()
                    .filter(|s| s.kind == StepKind::Place && !s.is_done(&view))
                    .map(|s| s.pos)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether any bot other than `bot` overlaps block `pos`.
    pub fn bot_in(&self, bot: u32, pos: Pos) -> bool {
        let state = self.state.lock().unwrap();
        let block = (
            f64::from(pos.0),
            f64::from(pos.1),
            f64::from(pos.2),
        );
        state.bots.iter().any(|(&id, status)| {
            let (x, y, z) = status.pos;
            let half = world::PLAYER_WIDTH / 2.0;
            id != bot
                && x + half > block.0
                && x - half < block.0 + 1.0
                && z + half > block.2
                && z - half < block.2 + 1.0
                && y + world::PLAYER_HEIGHT > block.1
                && y < block.1 + 1.0
        })
    }

    /// Runs about once a second: refreshes the tree list, finishes houses and lays out new
    /// ones, and logs how the town is doing.
    pub fn plan(&self, world: &World, refresh_trees: bool, report: bool) {
        let Some(center) = self.center() else {
            return;
        };

        if refresh_trees {
            let radius = self.state.lock().unwrap().tree_radius;
            let trunks = world.find_trunks(center, radius, TOWN_HEIGHT_RANGE, TOWN_HEIGHT_RANGE * 2);
            let mut state = self.state.lock().unwrap();
            let view = world.view();
            let trees = trunks
                .into_iter()
                .filter(|&(x, _, z)| !state.plots.iter().any(|p| p.contains_column(x, z, 1)))
                .filter(|&(x, _, z)| !state.protects((x, z), (x, z)))
                .filter(|trunk| state.tree_failures.get(trunk).is_none_or(|&f| f < MAX_TREE_FAILURES))
                .filter(|&trunk| is_natural_tree(&view, trunk))
                .collect();
            drop(view);
            state.trees = trees;
            let gatherers = state
                .bots
                .values()
                .filter(|b| b.job == Job::Gathering)
                .count()
                .max(1);
            // Look further out once the nearby forest runs low.
            if state.trees.len() < gatherers * 2 && state.tree_radius < MAX_TREE_RADIUS {
                state.tree_radius += 16;
            }
        }

        let mut state = self.state.lock().unwrap();
        state
            .tree_claims
            .retain(|_, (_, at)| at.elapsed() < CLAIM_TIMEOUT);
        state
            .rejected_sites
            .retain(|_, at| at.elapsed() < Duration::from_secs(30));

        {
            let view = world.view();
            let mut finished = Vec::new();
            for plot in &mut state.plots {
                plot.claims.retain(|_, (_, at)| at.elapsed() < CLAIM_TIMEOUT);
                if !plot.finished && plot.steps.iter().all(|s| s.is_done(&view)) {
                    plot.finished = true;
                    finished.push((plot.number, plot.origin));
                }
            }
            for (number, origin) in finished {
                state.houses_built += 1;
                log::info!(
                    "House #{number} finished at {} {} {}",
                    origin.0,
                    origin.1,
                    origin.2
                );
                state
                    .announcements
                    .push_back(format!("House #{number} is finished!"));
            }
        }

        // Keep enough houses going that builders don't crowd one.
        let builders = state
            .bots
            .values()
            .filter(|b| b.job == Job::Building || b.logs >= 16)
            .count();
        let open = state.plots.iter().filter(|p| !p.finished).count();
        if builders > 0 && open < 1 + builders / 6 {
            self.lay_out_house(&mut state, world, center);
        }

        if report {
            let mut jobs = [0; 3];
            let mut logs = 0;
            for bot in state.bots.values() {
                jobs[bot.job as usize] += 1;
                logs += bot.logs;
            }
            let view = world.view();
            let progress: Vec<String> = state
                .plots
                .iter()
                .filter(|p| !p.finished)
                .map(|p| {
                    let done = p.steps.iter().filter(|s| s.is_done(&view)).count();
                    format!("#{} {}/{}", p.number, done, p.steps.len())
                })
                .collect();
            log::info!(
                "Colony: {} bots ({} gathering, {} building, {} idle), {} logs carried, {} trees known, {} felled, {} houses built{}; {} chunks cached",
                state.bots.len(),
                jobs[Job::Gathering as usize],
                jobs[Job::Building as usize],
                jobs[Job::Idle as usize],
                logs,
                state.trees.len(),
                state.trees_felled,
                state.houses_built,
                if progress.is_empty() {
                    String::new()
                } else {
                    format!(", building {}", progress.join(", "))
                },
                world.loaded_chunk_count()
            );
        }
    }

    fn lay_out_house(&self, state: &mut ColonyState, world: &World, center: Pos) {
        let view = world.view();
        for &(gx, gz) in SITES.iter() {
            let origin_xz = (
                center.0 + gx * PLOT_SPACING - HOUSE_SIZE / 2,
                center.2 + gz * PLOT_SPACING - HOUSE_SIZE / 2,
            );
            let far_corner = (origin_xz.0 + HOUSE_SIZE - 1, origin_xz.1 + HOUSE_SIZE - 1);
            if state.protects(origin_xz, far_corner)
                || state.rejected_sites.contains_key(&origin_xz)
                || state
                    .plots
                    .iter()
                    .any(|p| (p.origin.0, p.origin.2) == origin_xz)
            {
                continue;
            }
            match house_blueprint(&view, origin_xz, center.1, (gx, gz)) {
                Some((origin, steps)) => {
                    let number = state.plots.len() as u32 + 1;
                    log::info!(
                        "Laying out house #{number} at {} {} {} ({} blocks)",
                        origin.0,
                        origin.1,
                        origin.2,
                        steps.len()
                    );
                    state.plots.push(Plot {
                        number,
                        origin,
                        steps,
                        claims: HashMap::new(),
                        finished: false,
                    });
                    return;
                }
                None => {
                    state.rejected_sites.insert(origin_xz, Instant::now());
                }
            }
        }
    }
}

/// A trunk with leaves near its top, so bots don't chop up log houses.
fn is_natural_tree(view: &WorldView, (x, y, z): Pos) -> bool {
    let mut top = y;
    while top < y + 32 && world::is_log(view.block(x, top + 1, z)) {
        top += 1;
    }
    (-2..=2).any(|dx| {
        (-2..=2).any(|dz| (-1..=2).any(|dy| world::is_leaves(view.block(x + dx, top + dy, z + dz))))
    })
}

/// The face of the neighbour of `pos` a block can be placed against, preferring the one below.
/// Returns the neighbour and the face of it that touches `pos`.
pub fn support_face(view: &WorldView, pos: Pos) -> Option<(Pos, u8)> {
    let (x, y, z) = pos;
    // (neighbour, face of the neighbour pointing at pos): 0 down, 1 up, 2 north, 3 south, 4 west, 5 east
    [
        ((x, y - 1, z), 1),
        ((x, y, z - 1), 3),
        ((x, y, z + 1), 2),
        ((x - 1, y, z), 5),
        ((x + 1, y, z), 4),
        ((x, y + 1, z), 0),
    ]
    .into_iter()
    .find(|&((nx, ny, nz), _)| is_support(view.block(nx, ny, nz)))
}

/// The ground height of a column, or `None` if a tree or water is there.
fn ground(view: &WorldView, x: i32, z: i32, center_y: i32) -> Option<i32> {
    if !view.is_chunk_loaded(x, z) {
        return None;
    }
    for y in (center_y - TOWN_HEIGHT_RANGE..=center_y + TOWN_HEIGHT_RANGE + 6).rev() {
        let state = view.block(x, y, z);
        if world::is_log(state) || world::is_leaves(state) {
            return None;
        }
        if BlockStateId::new_or_air(state).to_state().is_liquid() {
            return None;
        }
        if is_support(state) {
            return Some(y);
        }
    }
    None
}

/// Plans a house with its north-west corner at `origin`, levelling the ground under it.
/// Fails where the ground is too uneven, wet, or wooded.
fn house_blueprint(
    view: &WorldView,
    (ox, oz): (i32, i32),
    center_y: i32,
    (gx, gz): (i32, i32),
) -> Option<(Pos, Vec<Step>)> {
    let mut heights = [[0; HOUSE_SIZE as usize]; HOUSE_SIZE as usize];
    for dx in 0..HOUSE_SIZE {
        for dz in 0..HOUSE_SIZE {
            heights[dx as usize][dz as usize] = ground(view, ox + dx, oz + dz, center_y)?;
        }
    }
    let top = *heights.iter().flatten().max()?;
    let bottom = *heights.iter().flatten().min()?;
    if top - bottom > 2 || (top - center_y).abs() > TOWN_HEIGHT_RANGE {
        return None;
    }
    let floor = top + 1;

    // The door faces the town square.
    let door = if gx.abs() >= gz.abs() {
        if gx > 0 { (0, HOUSE_SIZE / 2) } else { (HOUSE_SIZE - 1, HOUSE_SIZE / 2) }
    } else if gz > 0 {
        (HOUSE_SIZE / 2, 0)
    } else {
        (HOUSE_SIZE / 2, HOUSE_SIZE - 1)
    };

    let mut steps = Vec::new();
    // Plans `pos` to end up holding a log, or, when `place` is false, to be walkable.
    let mut add = |pos: Pos, place: bool| -> Option<()> {
        let state = view.block(pos.0, pos.1, pos.2);
        if world::has_collision(state) {
            // Already solid: fine where a block goes, in the way anywhere else.
            return place.then_some(());
        }
        if !is_open(state) {
            // Plants, flowers and the like are broken first. Anything harder means another site.
            let hardness = BlockStateId::new_or_air(state).to_block().hardness;
            if !(0.0..=0.5).contains(&hardness) {
                return None;
            }
            steps.push(Step {
                pos,
                kind: StepKind::Clear,
            });
        }
        if place {
            steps.push(Step {
                pos,
                kind: StepKind::Place,
            });
        }
        Some(())
    };

    // Foundation, so the floor is level.
    for dx in 0..HOUSE_SIZE {
        for dz in 0..HOUSE_SIZE {
            for y in heights[dx as usize][dz as usize] + 1..floor {
                add((ox + dx, y, oz + dz), true)?;
            }
        }
    }
    // Walls, a layer at a time, leaving a two block doorway.
    for y in floor..floor + WALL_HEIGHT {
        for dx in 0..HOUSE_SIZE {
            for dz in 0..HOUSE_SIZE {
                let edge = dx == 0 || dz == 0 || dx == HOUSE_SIZE - 1 || dz == HOUSE_SIZE - 1;
                let doorway = (dx, dz) == door && y < floor + 2;
                if edge && !doorway {
                    add((ox + dx, y, oz + dz), true)?;
                } else {
                    // The inside and doorway must be walkable.
                    add((ox + dx, y, oz + dz), false)?;
                }
            }
        }
    }
    // The roof, from the edges inwards so every block has a neighbour to go against.
    let mut roof: Vec<(i32, i32)> = (0..HOUSE_SIZE)
        .flat_map(|dx| (0..HOUSE_SIZE).map(move |dz| (dx, dz)))
        .collect();
    let ring = |&(dx, dz): &(i32, i32)| dx.min(dz).min(HOUSE_SIZE - 1 - dx).min(HOUSE_SIZE - 1 - dz);
    roof.sort_by_key(ring);
    for (dx, dz) in roof {
        add((ox + dx, floor + WALL_HEIGHT, oz + dz), true)?;
    }

    // Don't plan houses that are already there.
    if steps.iter().all(|s| s.is_done(view)) {
        return None;
    }
    Some(((ox, floor, oz), steps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::flat_test_world;

    #[test]
    fn lays_out_a_house_on_flat_ground() {
        let world = flat_test_world();
        let view = world.view();
        let (origin, steps) = house_blueprint(&view, (3, 3), 64, (1, 0)).unwrap();
        assert_eq!(origin, (3, 64, 3));
        let placed = steps.iter().filter(|s| s.kind == StepKind::Place).count();
        // 16 wall columns, 3 high, less a two high door, and a 5x5 roof.
        assert_eq!(placed, 16 * 3 - 2 + 25);
        // The door is on the west side, facing the town square.
        assert!(!steps.iter().any(|s| s.pos == (3, 64, 5)));
        assert!(steps.iter().any(|s| s.pos == (3, 66, 5)));
        // The first wall layer can go straight on the ground.
        assert!(support_face(&view, steps[0].pos).is_some());
    }

    #[test]
    fn levels_uneven_ground_and_rejects_steep_ground() {
        let world = flat_test_world();
        world.set_block(4, 64, 4, 1);
        {
            let view = world.view();
            let (origin, steps) = house_blueprint(&view, (3, 3), 64, (1, 0)).unwrap();
            assert_eq!(origin.1, 65);
            // Every other column is filled up to the new floor.
            let foundation = steps.iter().filter(|s| s.pos.1 == 64).count();
            assert_eq!(foundation, 24);
        }
        for y in 65..=67 {
            world.set_block(5, y, 5, 1);
        }
        assert!(house_blueprint(&world.view(), (3, 3), 64, (1, 0)).is_none());
    }

    #[test]
    fn keeps_out_of_spawn_protection() {
        let world = flat_test_world();
        let colony = Colony::default();
        colony.set_spawn_protection(9);
        colony.set_world_spawn(0, 0);
        colony.found((0, 64, 0));
        colony.report(1, (0.5, 64.0, 0.5), Job::Building, 20);
        colony.plan(&world, false, false);
        let job = colony.claim_build(&world, 1, (0.5, 64.0, 0.5)).unwrap();
        let (x, _, z) = job.step.pos;
        assert!(x.abs() > 9 || z.abs() > 9);
    }

    #[test]
    fn hands_out_each_block_once() {
        let world = flat_test_world();
        let colony = Colony::default();
        colony.found((0, 64, 0));
        colony.report(1, (0.5, 64.0, 0.5), Job::Building, 20);
        colony.plan(&world, false, false);
        let first = colony.claim_build(&world, 1, (0.5, 64.0, 0.5)).unwrap();
        let second = colony.claim_build(&world, 2, (0.5, 64.0, 0.5)).unwrap();
        assert_ne!(first.step.pos, second.step.pos);
        assert_eq!(first.step.pos.1, 64);
        colony.release_build(first);
        let again = colony.claim_build(&world, 3, (0.5, 64.0, 0.5)).unwrap();
        assert_eq!(again.step.pos, first.step.pos);
    }
}
