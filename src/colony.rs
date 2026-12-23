//! The town all colony bots share: where it is, who does which job, what is in the stockpile,
//! which trees are known, and what is being built, dug and farmed. Bots ask it for work; the
//! planner keeps it current and hands out roles by what the town needs.
//!
//! Lock order: the colony before the world, never the other way round.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::{Block, BlockStateId};

use crate::inventory::Stack;
use crate::pathfind::{Pos, is_open, is_support, is_water};
use crate::recipes::Material;
use crate::schematic::{self, Building, Facing, HOUSE_SIZE};
use crate::world::{self, World, WorldView};

/// Claims nobody finished in this long are released, e.g. when a bot died or got stuck.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(45);
/// Building sites sit on a grid this far apart, leaving room for paths between houses.
const SITE_SPACING: i32 = 10;
/// Trees that bots failed to reach this many times are left alone.
const MAX_TREE_FAILURES: u32 = 3;
/// How far from the town center houses and trees may be, vertically.
const TOWN_HEIGHT_RANGE: i32 = 10;
const MIN_TREE_RADIUS: i32 = 48;
const MAX_TREE_RADIUS: i32 = 112;
/// A quarry is a two wide staircase this many steps down.
const QUARRY_STEPS: i32 = 20;
const QUARRY_HEADROOM: i32 = 3;
/// The most stockpile chests the square holds.
const CHEST_SITES: usize = 4;
/// A dry field goes within this many sites of the square when the ground allows.
const DRY_FIELD_RING: i32 = 2;
/// A chest with fewer free slots than this counts as full.
const CHEST_FULL: usize = 3;
/// A drop-off chest needs this many used slots before a hauler makes the trip.
const HAUL_MIN_SLOTS: usize = 4;
/// Bots keep a role at least this long, so they don't flip between jobs.
const ROLE_MIN_TIME: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Role {
    Lumberjack,
    Miner,
    Farmer,
    Crafter,
    Builder,
    Hauler,
    Fisher,
}

impl Role {
    pub const ALL: [Self; 7] = [
        Self::Lumberjack,
        Self::Miner,
        Self::Farmer,
        Self::Crafter,
        Self::Builder,
        Self::Hauler,
        Self::Fisher,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Lumberjack => "lumberjack",
            Self::Miner => "miner",
            Self::Farmer => "farmer",
            Self::Crafter => "crafter",
            Self::Builder => "builder",
            Self::Hauler => "hauler",
            Self::Fisher => "fisher",
        }
    }

    /// The tool this job goes faster with.
    pub fn tool(self) -> Option<Material> {
        match self {
            Self::Lumberjack => Some(Material::Axe),
            Self::Miner => Some(Material::Pickaxe),
            Self::Farmer => Some(Material::Hoe),
            Self::Fisher => Some(Material::FishingRod),
            Self::Crafter | Self::Builder | Self::Hauler => None,
        }
    }
}

#[derive(Clone, Copy)]
struct BotStatus {
    pos: (f64, f64, f64),
    role: Role,
    since: Instant,
    /// What the bot is doing right now, for the report.
    activity: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StepKind {
    /// Break a plant or snow in the way.
    Clear,
    /// Place a block of this material, facing this way.
    Place(Material, Option<Facing>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Step {
    pub pos: Pos,
    pub kind: StepKind,
}

impl Step {
    pub fn is_done(&self, view: &WorldView) -> bool {
        let state = view.block(self.pos.0, self.pos.1, self.pos.2);
        match self.kind {
            StepKind::Clear => is_open(state),
            StepKind::Place(..) => !is_open(state),
        }
    }

    fn material(&self) -> Option<Material> {
        match self.kind {
            StepKind::Place(material, _) => Some(material),
            StepKind::Clear => None,
        }
    }
}

#[derive(Default)]
struct Claims(HashMap<Pos, (u32, Instant)>);

impl Claims {
    /// Whether someone other than `bot` holds a live claim on `pos`.
    fn taken(&self, pos: Pos, bot: u32) -> bool {
        self.0
            .get(&pos)
            .is_some_and(|&(owner, at)| owner != bot && at.elapsed() < CLAIM_TIMEOUT)
    }

    fn claim(&mut self, pos: Pos, bot: u32) {
        self.0.insert(pos, (bot, Instant::now()));
    }

    fn release(&mut self, pos: Pos) {
        self.0.remove(&pos);
    }

    fn expire(&mut self) {
        self.0.retain(|_, (_, at)| at.elapsed() < CLAIM_TIMEOUT);
    }

    fn forget(&mut self, bot: u32) {
        self.0.retain(|_, (owner, _)| *owner != bot);
    }
}

struct Plot {
    number: u32,
    kind: Building,
    /// The north-west corner of the building at floor level.
    origin: Pos,
    steps: Vec<Step>,
    claims: Claims,
    finished: bool,
}

impl Plot {
    fn contains_column(&self, x: i32, z: i32, margin: i32) -> bool {
        if self.kind == Building::FarmFence {
            return self.steps.iter().any(|s| (s.pos.0 - x).abs() <= margin && (s.pos.2 - z).abs() <= margin);
        }
        x >= self.origin.0 - margin
            && x < self.origin.0 + HOUSE_SIZE + margin
            && z >= self.origin.2 - margin
            && z < self.origin.2 + HOUSE_SIZE + margin
    }

    /// The steps that may be worked on now: house layers go up in order, and the door last.
    fn eligible<'a>(&'a self, view: &'a WorldView) -> impl Iterator<Item = &'a Step> + 'a {
        let pending: Vec<&Step> = self.steps.iter().filter(|s| !s.is_done(view)).collect();
        let lowest = pending
            .iter()
            .filter(|s| !matches!(s.kind, StepKind::Place(Material::WoodenDoor, _)))
            .filter(|s| s.material().is_some())
            .map(|s| s.pos.1)
            .min();
        let only_door_left = lowest.is_none();
        pending.into_iter().filter(move |s| match s.kind {
            StepKind::Clear => true,
            StepKind::Place(Material::WoodenDoor, _) => only_door_left,
            StepKind::Place(..) => Some(s.pos.1) == lowest,
        })
    }
}

/// The town square, where the stockpile chests and the crafting table stand.
#[derive(Clone, Copy, Debug)]
pub struct Square {
    pub origin: Pos,
    pub table: Pos,
    pub chest_sites: [Pos; CHEST_SITES],
}

struct Quarry {
    /// Blocks to dig, from the top of the staircase down.
    steps: Vec<Pos>,
    /// The steps that were solid when the quarry was laid out. Steps over air or water were
    /// never dug, so they mustn't count towards the quarry being dug out.
    solid: Vec<Pos>,
    claims: Claims,
}

impl Quarry {
    /// Whether everything there was to dig has been dug.
    fn dug_out(&self, view: &WorldView) -> bool {
        self.solid.iter().all(|p| is_open(view.block(p.0, p.1, p.2)))
    }
}

struct Farm {
    /// The soil blocks; crops grow on top of them.
    soil: Vec<Pos>,
    claims: Claims,
}

/// A job handed to a builder.
#[derive(Clone, Copy, Debug)]
pub struct BuildJob {
    pub plot: u32,
    pub step: Step,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FarmJob {
    /// Hoe the soil at this block.
    Till(Pos),
    /// Plant seeds on the farmland at this block.
    Plant(Pos),
    /// Break the ripe wheat above this block.
    Harvest(Pos),
}

impl FarmJob {
    pub fn soil(self) -> Pos {
        match self {
            Self::Till(pos) | Self::Plant(pos) | Self::Harvest(pos) => pos,
        }
    }
}

/// What the crafter should make next for the town.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Demand {
    pub table: bool,
    pub chest: bool,
    /// A depot site that has no chest yet.
    pub depot: Option<Pos>,
    /// Tools bots are waiting for that the stockpile doesn't have.
    pub tools: Vec<Material>,
    /// Materials the houses being built still need, beyond what the stockpile has.
    pub building: Vec<(Material, u32)>,
    pub bread: bool,
}

#[derive(Default)]
struct ColonyState {
    center: Option<Pos>,
    trees: Vec<Pos>,
    tree_claims: Claims,
    tree_failures: HashMap<Pos, u32>,
    tree_radius: i32,
    plots: Vec<Plot>,
    /// Sites that didn't fit a building, and when, so they are retried later.
    rejected_sites: HashMap<(i32, i32), Instant>,
    bots: HashMap<u32, BotStatus>,
    houses_built: u32,
    trees_felled: u32,
    blocks_mined: u32,
    crops_harvested: u32,
    crafted: HashMap<&'static str, u32>,
    announcements: VecDeque<String>,
    /// Blocks within this many of the world spawn can only be changed by operators.
    spawn_protection: i32,
    world_spawn: Option<(i32, i32)>,
    square: Option<Square>,
    table_placed: bool,
    /// The stockpile chests and what was in them when a bot last looked.
    chests: HashMap<Pos, Vec<Stack>>,
    /// Drop-off chests at the worksites, in the same format as `chests`.
    depots: HashMap<Pos, Vec<Stack>>,
    /// Where drop-off chests go: by the quarry and by the field.
    depot_sites: Vec<Pos>,
    quarry: Option<Quarry>,
    /// Where earlier quarries were, which mustn't be dug again from a lower start.
    old_quarries: Vec<Pos>,
    farm: Option<Farm>,
    /// A water block with dry shore beside it, where the fisher casts.
    fishing_spot: Option<Pos>,
    /// Bots waiting for a tool, and which.
    tool_requests: HashMap<u32, Material>,
    /// The stairs item each plot's roof is made of, so a roof doesn't mix woods.
    plot_wood: HashMap<u32, u16>,
}

impl ColonyState {
    /// Whether any block of the columns from `min` to `max` is in spawn protection.
    fn protects(&self, min: (i32, i32), max: (i32, i32)) -> bool {
        self.world_spawn.is_some_and(|(sx, sz)| {
            let r = self.spawn_protection;
            r > 0 && max.0 >= sx - r && min.0 <= sx + r && max.1 >= sz - r && min.1 <= sz + r
        })
    }

    /// Whether a column belongs to the square, a house, the quarry or the farm.
    fn is_taken(&self, x: i32, z: i32, margin: i32) -> bool {
        let in_square = self.square.is_some_and(|s| {
            x >= s.origin.0 - margin
                && x < s.origin.0 + HOUSE_SIZE + margin
                && z >= s.origin.2 - margin
                && z < s.origin.2 + HOUSE_SIZE + margin
        });
        in_square
            || self.plots.iter().any(|p| p.contains_column(x, z, margin))
            || self
                .quarry
                .as_ref()
                .is_some_and(|q| q.steps.iter().any(|s| (s.0 - x).abs() <= margin && (s.2 - z).abs() <= margin))
            || self
                .old_quarries
                .iter()
                .any(|s| (s.0 - x).abs() <= margin.max(1) && (s.2 - z).abs() <= margin.max(1))
            || self
                .farm
                .as_ref()
                .is_some_and(|f| f.soil.iter().any(|s| (s.0 - x).abs() <= margin && (s.2 - z).abs() <= margin))
    }

    fn stock(&self, material: Material) -> u32 {
        self.chests
            .values()
            .flatten()
            .filter(|s| !s.is_empty() && material.matches(s.item))
            .map(|s| u32::from(s.count))
            .sum()
    }

    fn free_chest_slots(slots: &[Stack]) -> usize {
        // A chest nobody has looked in yet is a new, empty one.
        if slots.is_empty() {
            return 27;
        }
        slots.iter().filter(|s| s.is_empty()).count()
    }

    fn role_count(&self, role: Role) -> usize {
        self.bots.values().filter(|b| b.role == role).count()
    }
}

#[derive(Default)]
pub struct Colony {
    state: Mutex<ColonyState>,
}

static COLONY: LazyLock<Colony> = LazyLock::new(Colony::default);

/// Building sites around the town center, nearest first.
static SITES: LazyLock<Vec<(i32, i32)>> = LazyLock::new(|| {
    let mut sites = vec![(0, 0)];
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

/// The age of a wheat crop, or `None` if `state` isn't wheat.
fn wheat_age(state: u16) -> Option<usize> {
    Block::WHEAT
        .states
        .iter()
        .position(|s| s.id.as_u16() == state)
}

pub fn is_ripe_wheat(state: u16) -> bool {
    wheat_age(state) == Some(Block::WHEAT.states.len() - 1)
}

fn is_tillable(state: u16) -> bool {
    let block = BlockStateId::new_or_air(state).to_block();
    block.id == Block::GRASS_BLOCK.id || block.id == Block::DIRT.id
}

pub fn is_farmland(state: u16) -> bool {
    BlockStateId::new_or_air(state).to_block().id == Block::FARMLAND.id
}

impl Colony {
    pub fn shared() -> &'static Self {
        &COLONY
    }

    pub fn center(&self) -> Option<Pos> {
        self.state.lock().unwrap().center
    }

    /// The first bot to stand on dry ground founds the town there.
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

    /// A bot checks in with where it is and what it's doing, and learns its role.
    pub fn report(&self, bot: u32, pos: (f64, f64, f64), activity: &'static str) -> Role {
        let mut state = self.state.lock().unwrap();
        let status = state.bots.entry(bot).or_insert(BotStatus {
            pos,
            role: Role::Lumberjack,
            since: Instant::now(),
            activity,
        });
        status.pos = pos;
        status.activity = activity;
        status.role
    }

    pub fn leave(&self, bot: u32) {
        let mut state = self.state.lock().unwrap();
        state.bots.remove(&bot);
        state.tree_claims.forget(bot);
        state.tool_requests.remove(&bot);
        for plot in &mut state.plots {
            plot.claims.forget(bot);
        }
        if let Some(quarry) = &mut state.quarry {
            quarry.claims.forget(bot);
        }
        if let Some(farm) = &mut state.farm {
            farm.claims.forget(bot);
        }
    }

    pub fn take_announcement(&self) -> Option<String> {
        self.state.lock().unwrap().announcements.pop_front()
    }

    pub fn count(&self, what: &'static str) {
        let mut state = self.state.lock().unwrap();
        match what {
            "mined" => state.blocks_mined += 1,
            "harvested" => state.crops_harvested += 1,
            _ => *state.crafted.entry(what).or_insert(0) += 1,
        }
    }

    // --- Trees ---

    /// Claims the known tree nearest to `pos` that nobody else is felling.
    pub fn claim_tree(&self, bot: u32, pos: (f64, f64, f64)) -> Option<Pos> {
        let mut state = self.state.lock().unwrap();
        let tree = state
            .trees
            .iter()
            .filter(|tree| !state.tree_claims.taken(**tree, bot))
            .min_by(|a, b| distance_sq(pos, **a).total_cmp(&distance_sq(pos, **b)))
            .copied()?;
        state.tree_claims.claim(tree, bot);
        Some(tree)
    }

    pub fn release_tree(&self, tree: Pos, felled: bool) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.release(tree);
        if felled {
            state.trees.retain(|known| *known != tree);
            state.trees_felled += 1;
        }
    }

    /// A bot couldn't get to or fell `tree`; after a few tries nobody else bothers.
    pub fn tree_failed(&self, tree: Pos) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.release(tree);
        let failures = state.tree_failures.entry(tree).or_insert(0);
        *failures += 1;
        if *failures >= MAX_TREE_FAILURES {
            state.trees.retain(|known| *known != tree);
        }
    }

    // --- Stockpile and stations ---

    pub fn square(&self) -> Option<Square> {
        self.state.lock().unwrap().square
    }

    /// The crafting tables that stand: the square's, and those inside workshops.
    pub fn tables(&self, world: &World) -> Vec<Pos> {
        let state = self.state.lock().unwrap();
        let view = world.view();
        let mut tables: Vec<Pos> = state.square.filter(|_| state.table_placed).map(|s| s.table).into_iter().collect();
        for plot in state.plots.iter().filter(|p| p.kind == Building::Workshop) {
            for step in &plot.steps {
                if step.kind == StepKind::Place(Material::CraftingTable, None)
                    && block_id_at(&view, step.pos) == Block::CRAFTING_TABLE.id
                {
                    tables.push(step.pos);
                }
            }
        }
        tables
    }

    /// Where the next stockpile chest goes, if the square has room for one.
    pub fn next_chest_site(&self) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        let square = state.square?;
        square
            .chest_sites
            .into_iter()
            .find(|site| !state.chests.contains_key(site))
    }

    /// Where the fisher casts from, once water has been found.
    pub fn fishing_spot(&self) -> Option<Pos> {
        self.state.lock().unwrap().fishing_spot
    }

    pub fn has_stockpile(&self) -> bool {
        !self.state.lock().unwrap().chests.is_empty()
    }

    /// Remembers what a bot saw in a stockpile chest.
    pub fn record_chest(&self, chest: Pos, slots: &[Stack]) {
        let mut state = self.state.lock().unwrap();
        let state = &mut *state;
        if let Some(entry) = state.chests.get_mut(&chest).or(state.depots.get_mut(&chest)) {
            *entry = slots.to_vec();
        }
    }

    pub fn stock(&self, material: Material) -> u32 {
        self.state.lock().unwrap().stock(material)
    }

    /// The stockpile chest with the most of `material`.
    pub fn chest_with(&self, material: Material) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state
            .chests
            .iter()
            .map(|(pos, slots)| {
                let count: u32 = slots
                    .iter()
                    .filter(|s| !s.is_empty() && material.matches(s.item))
                    .map(|s| u32::from(s.count))
                    .sum();
                (*pos, count)
            })
            .filter(|(_, count)| *count > 0)
            .max_by_key(|(pos, count)| (*count, std::cmp::Reverse(*pos)))
            .map(|(pos, _)| pos)
    }

    /// The stockpile chest nearest `pos` with room to spare.
    pub fn chest_for_deposit(&self, pos: (f64, f64, f64)) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        let with_room = state
            .chests
            .iter()
            .filter(|(_, slots)| ColonyState::free_chest_slots(slots) > CHEST_FULL)
            .map(|(pos, _)| *pos)
            .min_by(|a, b| distance_sq(pos, *a).total_cmp(&distance_sq(pos, *b)));
        with_room.or_else(|| state.chests.keys().next().copied())
    }

    /// A drop-off chest near `pos` with room, else the nearest stockpile chest.
    pub fn chest_for_deposit_near(&self, pos: (f64, f64, f64), max_distance: f64) -> Option<Pos> {
        let near = {
            let state = self.state.lock().unwrap();
            state
                .depots
                .iter()
                .filter(|(_, slots)| ColonyState::free_chest_slots(slots) > CHEST_FULL)
                .map(|(p, _)| *p)
                .filter(|p| distance_sq(pos, *p) <= max_distance * max_distance)
                .min_by(|a, b| distance_sq(pos, *a).total_cmp(&distance_sq(pos, *b)))
        };
        near.or_else(|| self.chest_for_deposit(pos))
    }

    /// The drop-off chest holding the most, if it holds enough to be worth a trip.
    pub fn fullest_depot(&self) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state
            .depots
            .iter()
            .map(|(p, slots)| (*p, slots.iter().filter(|s| !s.is_empty()).count()))
            .filter(|&(_, used)| used >= HAUL_MIN_SLOTS)
            .max_by_key(|&(p, used)| (used, std::cmp::Reverse(p)))
            .map(|(p, _)| p)
    }

    /// A bot needs a tool for its job and there is none in the stockpile.
    pub fn request_tool(&self, bot: u32, tool: Material) {
        self.state.lock().unwrap().tool_requests.insert(bot, tool);
    }

    pub fn tool_received(&self, bot: u32) {
        self.state.lock().unwrap().tool_requests.remove(&bot);
    }

    /// What the crafter should make for the town.
    pub fn demand(&self, world: &World) -> Demand {
        let state = self.state.lock().unwrap();
        let view = world.view();
        let mut demand = Demand {
            table: state.square.is_some() && !state.table_placed,
            ..Demand::default()
        };
        let chest_sites_left = state.square.is_some() && state.chests.len() < CHEST_SITES;
        let all_full = state
            .chests
            .values()
            .all(|slots| ColonyState::free_chest_slots(slots) <= CHEST_FULL);
        demand.chest = chest_sites_left && all_full;
        demand.depot = state
            .depot_sites
            .iter()
            .find(|site| !state.depots.contains_key(site))
            .copied();

        for tool in state.tool_requests.values() {
            if state.stock(*tool) == 0 && !demand.tools.contains(tool) {
                demand.tools.push(*tool);
            }
        }

        let mut needed: Vec<(Material, u32)> = Vec::new();
        for plot in state.plots.iter().filter(|p| !p.finished) {
            for step in plot.steps.iter().filter(|s| !s.is_done(&view)) {
                if let Some(material) = step.material() {
                    match needed.iter_mut().find(|(m, _)| *m == material) {
                        Some((_, n)) => *n += 1,
                        None => needed.push((material, 1)),
                    }
                }
            }
        }
        demand.building = needed
            .into_iter()
            .filter_map(|(material, n)| {
                let have = state.stock(material);
                (n > have).then(|| (material, n - have))
            })
            .collect();
        demand.bread = state.stock(Material::Wheat) >= 3 && state.stock(Material::Bread) < 16;
        demand
    }

    // --- Building ---

    /// What the house nearest `pos` still needs, for a builder to fetch.
    pub fn building_needs(&self, world: &World, pos: (f64, f64, f64)) -> Vec<(Material, u32)> {
        let state = self.state.lock().unwrap();
        let view = world.view();
        let Some(plot) = state
            .plots
            .iter()
            .filter(|p| !p.finished)
            .min_by(|a, b| distance_sq(pos, a.origin).total_cmp(&distance_sq(pos, b.origin)))
        else {
            return Vec::new();
        };
        let mut needed: Vec<(Material, u32)> = Vec::new();
        for material in plot.steps.iter().filter(|s| !s.is_done(&view)).filter_map(Step::material) {
            match needed.iter_mut().find(|(m, _)| *m == material) {
                Some((_, n)) => *n += 1,
                None => needed.push((material, 1)),
            }
        }
        needed
    }

    #[cfg(test)]
    pub fn has_open_plot(&self) -> bool {
        self.state.lock().unwrap().plots.iter().any(|p| !p.finished)
    }

    /// Claims the next block of a house to place or clear, near `pos`, made of something
    /// `carrying` says the bot has.
    pub fn claim_build(
        &self,
        world: &World,
        bot: u32,
        pos: (f64, f64, f64),
        carrying: impl Fn(Material) -> bool,
    ) -> Option<BuildJob> {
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
            let ready: Vec<Step> = plot
                .eligible(&view)
                .filter(|step| !plot.claims.taken(step.pos, bot))
                .filter(|step| match step.kind {
                    StepKind::Clear => true,
                    StepKind::Place(material, facing) => {
                        carrying(material)
                            // Clear steps for this block come first.
                            && !plot.steps.iter().any(|other| {
                                other.pos == step.pos
                                    && other.kind == StepKind::Clear
                                    && !other.is_done(&view)
                            })
                            && support_face(&view, step.pos, facing.is_none()).is_some()
                    }
                })
                .copied()
                .collect();
            if let Some(step) = ready
                .into_iter()
                .min_by(|a, b| distance_sq(pos, a.pos).total_cmp(&distance_sq(pos, b.pos)))
            {
                let number = plot.number;
                state.plots[index].claims.claim(step.pos, bot);
                return Some(BuildJob { plot: number, step });
            }
        }
        None
    }

    /// Remembers which stairs a plot's roof is made of, if it hasn't been settled yet.
    pub fn note_wood(&self, plot: u32, stairs: u16) {
        self.state.lock().unwrap().plot_wood.entry(plot).or_insert(stairs);
    }

    /// The stairs the plot is already made of.
    pub fn wood_of_plot(&self, plot: u32) -> Option<u16> {
        self.state.lock().unwrap().plot_wood.get(&plot).copied()
    }

    /// The stairs the nearest unfinished plot is made of, for the crafter to match.
    pub fn roof_wood(&self) -> Option<u16> {
        let state = self.state.lock().unwrap();
        state
            .plots
            .iter()
            .filter(|p| !p.finished)
            .find_map(|p| state.plot_wood.get(&p.number).copied())
    }

    pub fn release_build(&self, job: BuildJob) {
        let mut state = self.state.lock().unwrap();
        if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
            plot.claims.release(job.step.pos);
        }
    }

    /// Blocks of an unfinished house that bots shouldn't stand in: unplaced blocks and the
    /// space they must keep walkable.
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
                    .filter(|s| s.material().is_some() && !s.is_done(&view))
                    .map(|s| s.pos)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether any bot other than `bot` overlaps block `pos`.
    pub fn bot_in(&self, bot: u32, pos: Pos) -> bool {
        let state = self.state.lock().unwrap();
        state
            .bots
            .iter()
            .any(|(&id, status)| id != bot && overlaps(status.pos, pos))
    }

    // --- Quarry ---

    /// Claims the next block of the quarry to dig, near `pos`.
    pub fn claim_dig(&self, world: &World, bot: u32, pos: (f64, f64, f64)) -> Option<Pos> {
        let mut state = self.state.lock().unwrap();
        let view = world.view();
        let quarry = state.quarry.as_mut()?;
        // Work the top of the staircase first, a few blocks at a time.
        let ready: Vec<Pos> = quarry
            .steps
            .iter()
            .filter(|&&p| !is_open(view.block(p.0, p.1, p.2)))
            .take(4)
            .filter(|&&p| !quarry.claims.taken(p, bot))
            .copied()
            .collect();
        let target = ready
            .into_iter()
            .min_by(|a, b| distance_sq(pos, *a).total_cmp(&distance_sq(pos, *b)))?;
        // Stop where the staircase breaks into water or lava.
        if touches_liquid(&view, target) {
            log::info!("Quarry hit water or lava at {target:?}; starting another");
            if let Some(quarry) = state.quarry.take() {
                state.old_quarries.extend(quarry.steps);
            }
            return None;
        }
        quarry.claims.claim(target, bot);
        Some(target)
    }

    pub fn release_dig(&self, pos: Pos) {
        if let Some(quarry) = &mut self.state.lock().unwrap().quarry {
            quarry.claims.release(pos);
        }
    }

    // --- Farm ---

    /// Claims a farm job near `pos`: harvesting ripe wheat, planting if the bot has seeds, or
    /// tilling if it has a hoe.
    pub fn claim_farm(
        &self,
        world: &World,
        bot: u32,
        pos: (f64, f64, f64),
        has_hoe: bool,
        has_seeds: bool,
    ) -> Option<FarmJob> {
        let mut state = self.state.lock().unwrap();
        let view = world.view();
        let farm = state.farm.as_mut()?;
        let job = farm
            .soil
            .iter()
            .filter(|&&s| !farm.claims.taken(s, bot))
            .filter_map(|&soil| {
                let ground = view.block(soil.0, soil.1, soil.2);
                let above = view.block(soil.0, soil.1 + 1, soil.2);
                if is_ripe_wheat(above) {
                    Some(FarmJob::Harvest(soil))
                } else if is_farmland(ground) && is_open(above) && wheat_age(above).is_none() {
                    has_seeds.then_some(FarmJob::Plant(soil))
                } else if is_tillable(ground) && is_open(above) {
                    has_hoe.then_some(FarmJob::Till(soil))
                } else {
                    None
                }
            })
            .min_by(|a, b| distance_sq(pos, a.soil()).total_cmp(&distance_sq(pos, b.soil())))?;
        farm.claims.claim(job.soil(), bot);
        Some(job)
    }

    pub fn release_farm(&self, job: FarmJob) {
        if let Some(farm) = &mut self.state.lock().unwrap().farm {
            farm.claims.release(job.soil());
        }
    }

    pub fn farm_center(&self) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state.farm.as_ref().and_then(|f| f.soil.first().copied())
    }

    // --- Planning ---

    /// Runs about once a second: refreshes the tree list, keeps track of the stockpile and
    /// stations, finishes and lays out buildings, hands out roles, and logs how the town is
    /// doing.
    pub fn plan(&self, world: &World, refresh_trees: bool, report: bool) {
        let Some(center) = self.center() else {
            return;
        };

        if refresh_trees {
            let radius = self.state.lock().unwrap().tree_radius;
            let trunks =
                world.find_trunks(center, radius, TOWN_HEIGHT_RANGE, TOWN_HEIGHT_RANGE * 2);
            let mut state = self.state.lock().unwrap();
            let view = world.view();
            let trees = trunks
                .into_iter()
                .filter(|&(x, _, z)| !state.is_taken(x, z, 1))
                .filter(|&(x, _, z)| !state.protects((x, z), (x, z)))
                .filter(|trunk| {
                    state
                        .tree_failures
                        .get(trunk)
                        .is_none_or(|&f| f < MAX_TREE_FAILURES)
                })
                .filter(|&trunk| is_natural_tree(&view, trunk))
                .collect();
            drop(view);
            state.trees = trees;
            let lumberjacks = state.role_count(Role::Lumberjack).max(1);
            // Look further out once the nearby forest runs low.
            if state.trees.len() < lumberjacks * 2 && state.tree_radius < MAX_TREE_RADIUS {
                state.tree_radius += 16;
            }
        }

        let mut state = self.state.lock().unwrap();
        state.tree_claims.expire();
        state
            .rejected_sites
            .retain(|_, at| at.elapsed() < Duration::from_secs(30));
        let live: Vec<u32> = state.bots.keys().copied().collect();
        state.tool_requests.retain(|bot, _| live.contains(bot));

        if state.square.is_none() {
            lay_out_square(&mut state, world, center);
        }
        let center = state.center.unwrap_or(center);
        {
            let view = world.view();
            if let Some(square) = state.square {
                let block_at =
                    |p: Pos| BlockStateId::new_or_air(view.block(p.0, p.1, p.2)).to_block().id;
                state.table_placed = block_at(square.table) == Block::CRAFTING_TABLE.id;
                for site in square.chest_sites {
                    let is_chest = block_at(site) == Block::CHEST.id;
                    if is_chest && !state.chests.contains_key(&site) {
                        log::info!("Stockpile chest placed at {} {} {}", site.0, site.1, site.2);
                        state.chests.insert(site, Vec::new());
                    } else if !is_chest && view.is_chunk_loaded(site.0, site.2) {
                        state.chests.remove(&site);
                    }
                }
            }

            let sites = state.depot_sites.clone();
            for site in sites {
                let is_chest = BlockStateId::new_or_air(view.block(site.0, site.1, site.2)).to_block().id == Block::CHEST.id;
                if is_chest && !state.depots.contains_key(&site) {
                    log::info!("Drop-off chest placed at {} {} {}", site.0, site.1, site.2);
                    state.depots.insert(site, Vec::new());
                } else if !is_chest && view.is_chunk_loaded(site.0, site.2) {
                    state.depots.remove(&site);
                }
            }

            // Chests of storage huts join the stockpile as they are placed.
            let hut_chests: Vec<Pos> = state
                .plots
                .iter()
                .filter(|p| p.kind == Building::Storage)
                .flat_map(|p| p.steps.iter())
                .filter(|s| matches!(s.kind, StepKind::Place(Material::Chest, _)))
                .map(|s| s.pos)
                .collect();
            for site in hut_chests {
                let is_chest = block_id_at(&view, site) == Block::CHEST.id;
                if is_chest && !state.chests.contains_key(&site) {
                    log::info!("Storage chest placed at {} {} {}", site.0, site.1, site.2);
                    state.chests.insert(site, Vec::new());
                } else if !is_chest && view.is_chunk_loaded(site.0, site.2) {
                    state.chests.remove(&site);
                }
            }

            let mut finished = Vec::new();
            for plot in &mut state.plots {
                plot.claims.expire();
                if !plot.finished && plot.steps.iter().all(|s| s.is_done(&view)) {
                    plot.finished = true;
                    // What actually stands there, to see it was built from the plan.
                    let mut built: HashMap<&'static str, u32> = HashMap::new();
                    for step in plot.steps.iter().filter(|s| s.material().is_some()) {
                        let block = BlockStateId::new_or_air(view.block(step.pos.0, step.pos.1, step.pos.2)).to_block();
                        *built.entry(block.name).or_insert(0) += 1;
                    }
                    let mut built: Vec<String> = built.into_iter().map(|(name, n)| format!("{n} {name}")).collect();
                    built.sort();
                    finished.push((plot.kind, plot.number, plot.origin, built.join(", ")));
                }
            }
            for (kind, number, origin, built) in finished {
                state.houses_built += 1;
                log::info!(
                    "{kind:?} #{number} finished at {} {} {}: {built}",
                    origin.0,
                    origin.1,
                    origin.2
                );
                state
                    .announcements
                    .push_back(format!("{kind:?} #{number} is finished!"));
            }

            if let Some(quarry) = &mut state.quarry {
                quarry.claims.expire();
                if quarry.dug_out(&view) {
                    log::info!("Quarry dug out; starting another");
                    if let Some(quarry) = state.quarry.take() {
                        state.old_quarries.extend(quarry.steps);
                    }
                }
            }
            if let Some(farm) = &mut state.farm {
                farm.claims.expire();
            }
        }

        if state.square.is_some() && state.quarry.is_none() {
            lay_out_quarry(&mut state, world, center);
        }
        if state.square.is_some() && state.farm.is_none() {
            lay_out_farm(&mut state, world);
        }
        // Keep enough houses going that builders don't crowd one, once there is a stockpile.
        let builders = state.role_count(Role::Builder);
        let open = state.plots.iter().filter(|p| !p.finished).count();
        if !state.chests.is_empty() && open < 1 + builders / 3 {
            lay_out_building(&mut state, world, center);
        }

        if state.farm.is_some()
            && state.plots.iter().any(|p| p.kind == Building::House && p.finished)
            && !state.plots.iter().any(|p| p.kind == Building::FarmFence)
        {
            lay_out_fence(&mut state, world);
        }

        assign_roles(&mut state);

        if report {
            log_report(&state, world);
        }
    }
}

fn block_id_at(view: &WorldView, p: Pos) -> pumpkin_data::BlockId {
    BlockStateId::new_or_air(view.block(p.0, p.1, p.2)).to_block().id
}

fn overlaps(pos: (f64, f64, f64), block: Pos) -> bool {
    let half = world::PLAYER_WIDTH / 2.0;
    let (bx, by, bz) = (f64::from(block.0), f64::from(block.1), f64::from(block.2));
    pos.0 + half > bx
        && pos.0 - half < bx + 1.0
        && pos.2 + half > bz
        && pos.2 - half < bz + 1.0
        && pos.1 + world::PLAYER_HEIGHT > by
        && pos.1 < by + 1.0
}

/// How many bots each job should have, given how many there are and what the town has.
fn desired_roles(state: &ColonyState) -> HashMap<Role, usize> {
    let n = state.bots.len();
    let mut desired = HashMap::new();
    let crafters = match n {
        0..=2 => 0,
        3..=19 => 1,
        _ => 2,
    };
    let builders = if n >= 2 && state.plots.iter().any(|p| !p.finished) {
        (n / 5).max(1)
    } else {
        0
    };
    let miners = if n >= 4 && state.quarry.is_some() {
        if state.stock(Material::Cobblestone) >= 192 {
            n / 12
        } else {
            (n / 6).max(1)
        }
    } else {
        0
    };
    let farmers = if n >= 5 && state.farm.is_some() {
        (n / 10).max(1)
    } else {
        0
    };
    let haulers = if n >= 8 && !state.depots.is_empty() { n / 8 } else { 0 };
    let fishers = usize::from(n >= 6 && !state.chests.is_empty() && state.fishing_spot.is_some());
    let specialists = crafters + builders + miners + farmers + haulers + fishers;
    desired.insert(Role::Crafter, crafters);
    desired.insert(Role::Builder, builders);
    desired.insert(Role::Miner, miners);
    desired.insert(Role::Farmer, farmers);
    desired.insert(Role::Hauler, haulers);
    desired.insert(Role::Fisher, fishers);
    desired.insert(Role::Lumberjack, n.saturating_sub(specialists));
    desired
}

/// Moves bots from jobs with too many hands to jobs with too few.
fn assign_roles(state: &mut ColonyState) {
    let desired = desired_roles(state);
    // Fill the scarcest jobs first.
    for role in [Role::Crafter, Role::Builder, Role::Miner, Role::Farmer, Role::Hauler, Role::Fisher, Role::Lumberjack] {
        while state.role_count(role) < desired[&role] {
            let candidate = state
                .bots
                .iter()
                .filter(|(_, b)| b.role != role)
                .filter(|(_, b)| state.role_count(b.role) > desired[&b.role])
                .filter(|(_, b)| b.since.elapsed() >= ROLE_MIN_TIME || b.role == Role::Lumberjack)
                .min_by_key(|(id, _)| **id)
                .map(|(id, _)| *id);
            let Some(bot) = candidate else {
                break;
            };
            let status = state.bots.get_mut(&bot).unwrap();
            log::info!(
                "Bot {bot} is now a {} (was a {})",
                role.name(),
                status.role.name()
            );
            status.role = role;
            status.since = Instant::now();
        }
    }
}

fn log_report(state: &ColonyState, world: &World) {
    let roles: Vec<String> = Role::ALL
        .iter()
        .map(|&role| format!("{} {}", state.role_count(role), role.name()))
        .filter(|s| !s.starts_with("0 "))
        .collect();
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
    let stock: Vec<String> = [
        ("logs", Material::Log),
        ("planks", Material::Planks),
        ("stairs", Material::WoodenStairs),
        ("cobble", Material::Cobblestone),
        ("wheat", Material::Wheat),
        ("bread", Material::Bread),
    ]
    .iter()
    .map(|(name, m)| format!("{} {name}", state.stock(*m)))
    .collect();
    let mut crafted: Vec<String> = state
        .crafted
        .iter()
        .map(|(name, n)| format!("{n} {name}"))
        .collect();
    crafted.sort();
    log::info!(
        "Colony: {} bots ({}); stockpile {} chests, {} free slots [{}]; {} trees felled, {} blocks mined, {} crops harvested, crafted [{}]; {} houses built{}; {} chunks cached",
        state.bots.len(),
        roles.join(", "),
        state.chests.len(),
        state
            .chests
            .values()
            .map(|slots| ColonyState::free_chest_slots(slots))
            .sum::<usize>(),
        stock.join(", "),
        state.trees_felled,
        state.blocks_mined,
        state.crops_harvested,
        crafted.join(", "),
        state.houses_built,
        if progress.is_empty() {
            String::new()
        } else {
            format!(", building {}", progress.join(", "))
        },
        world.loaded_chunk_count()
    );
}

/// The ground heights of a `size` square of columns from `origin`, if it's dry, unwooded and
/// level to within `max_step` blocks.
fn level_site(
    view: &WorldView,
    origin: (i32, i32),
    size: i32,
    center_y: i32,
    max_step: i32,
) -> Option<Vec<Vec<i32>>> {
    let mut heights = vec![vec![0; size as usize]; size as usize];
    for dx in 0..size {
        for dz in 0..size {
            heights[dx as usize][dz as usize] =
                ground(view, origin.0 + dx, origin.1 + dz, center_y)?;
        }
    }
    let top = *heights.iter().flatten().max()?;
    let bottom = *heights.iter().flatten().min()?;
    (top - bottom <= max_step && (top - center_y).abs() <= TOWN_HEIGHT_RANGE).then_some(heights)
}

/// The free building sites, nearest the town center first.
fn free_sites(state: &ColonyState, center: Pos) -> Vec<((i32, i32), (i32, i32))> {
    SITES
        .iter()
        .map(|&(gx, gz)| {
            (
                (gx, gz),
                (
                    center.0 + gx * SITE_SPACING - HOUSE_SIZE / 2,
                    center.2 + gz * SITE_SPACING - HOUSE_SIZE / 2,
                ),
            )
        })
        .filter(|&(_, origin)| {
            let far = (origin.0 + HOUSE_SIZE - 1, origin.1 + HOUSE_SIZE - 1);
            !state.protects(origin, far)
                && !state.rejected_sites.contains_key(&origin)
                && !(0..HOUSE_SIZE).any(|dx| {
                    (0..HOUSE_SIZE).any(|dz| state.is_taken(origin.0 + dx, origin.1 + dz, 0))
                })
        })
        .collect()
}

/// Whether the table and the four chests of a square on these ground heights stand level.
fn square_is_flat(heights: &[Vec<i32>]) -> bool {
    let table = heights[3][3];
    [(1, 1), (5, 1), (1, 5), (5, 5)]
        .iter()
        .all(|&(dx, dz)| heights[dx][dz] == table)
}

/// Picks the nearest level site for the town square.
fn lay_out_square(state: &mut ColonyState, world: &World, center: Pos) {
    let view = world.view();
    let sites = free_sites(state, center);
    let candidates = sites.len();
    // Prefer a site where the table and the chests stand at the same height; on a slope with
    // no such site, settle for the nearest one that's level enough.
    let mut fallback = None;
    let mut chosen = None;
    for (_, origin) in sites {
        match level_site(&view, origin, HOUSE_SIZE, center.1, 2) {
            Some(heights) if square_is_flat(&heights) => {
                chosen = Some((origin, heights));
                break;
            }
            Some(heights) => {
                fallback.get_or_insert((origin, heights));
            }
            None => {
                state.rejected_sites.insert(origin, Instant::now());
            }
        }
    }
    if let Some((origin, heights)) = chosen.or(fallback) {
        let at = |dx: i32, dz: i32| {
            (
                origin.0 + dx,
                heights[dx as usize][dz as usize] + 1,
                origin.1 + dz,
            )
        };
        let square = Square {
            origin: (origin.0, heights[3][3] + 1, origin.1),
            table: at(3, 3),
            chest_sites: [at(1, 1), at(5, 1), at(1, 5), at(5, 5)],
        };
        log::info!(
            "Town square at {} {} {}",
            square.table.0,
            square.table.1,
            square.table.2
        );
        state.square = Some(square);
        // The town grows around its square, wherever the first bot happened to land.
        state.center = Some(square.table);
        return;
    }
    log::debug!("No level site for the town square among {candidates} near {center:?}");
}

/// What to build next: a workshop after the first house, a storage hut once the square's
/// chests are used up and full, otherwise a house.
fn next_building(state: &ColonyState) -> Building {
    let has = |kind| state.plots.iter().any(|p| p.kind == kind);
    let house_done = state.plots.iter().any(|p| p.kind == Building::House && p.finished);
    let unfinished_storage = state.plots.iter().any(|p| p.kind == Building::Storage && !p.finished);
    let chests_full = state.chests.len() >= CHEST_SITES
        && state
            .chests
            .values()
            .all(|slots| ColonyState::free_chest_slots(slots) <= CHEST_FULL);
    if house_done && !has(Building::Workshop) {
        Building::Workshop
    } else if chests_full && !unfinished_storage {
        Building::Storage
    } else {
        Building::House
    }
}

/// Plans the next building on the nearest free level site, its door facing the town square.
fn lay_out_building(state: &mut ColonyState, world: &World, center: Pos) {
    let view = world.view();
    let square = state.square.map_or(center, |s| s.table);
    let kind = next_building(state);
    for ((gx, gz), origin) in free_sites(state, center) {
        let front = facing_towards((gx, gz), origin, square);
        match blueprint(&view, origin, center.1, front, kind) {
            Some((floor, steps)) => {
                let number = state.plots.len() as u32 + 1;
                log::info!(
                    "Laying out {kind:?} #{number} at {} {} {} facing {front:?} ({} blocks)",
                    floor.0,
                    floor.1,
                    floor.2,
                    steps.len()
                );
                state.plots.push(Plot {
                    number,
                    kind,
                    origin: floor,
                    steps,
                    claims: Claims::default(),
                    finished: false,
                });
                return;
            }
            None => {
                state.rejected_sites.insert(origin, Instant::now());
            }
        }
    }
}

/// Plans a fence ring round the farm's soil, with a gate gap on the side facing the square.
fn lay_out_fence(state: &mut ColonyState, world: &World) {
    let (Some(farm), Some(square)) = (&state.farm, state.square) else {
        return;
    };
    let Some(first) = farm.soil.first() else {
        return;
    };
    let min = farm.soil.iter().fold((first.0, first.2), |m, p| (m.0.min(p.0), m.1.min(p.2)));
    let max = farm.soil.iter().fold((first.0, first.2), |m, p| (m.0.max(p.0), m.1.max(p.2)));
    let (low, high) = farm.soil.iter().fold((first.1, first.1), |m, p| (m.0.min(p.1), m.1.max(p.1)));
    let (dx, dz) = (square.table.0 - (min.0 + max.0) / 2, square.table.2 - (min.1 + max.1) / 2);
    let gap = if dx.abs() >= dz.abs() {
        if dx > 0 { Facing::East } else { Facing::West }
    } else if dz > 0 {
        Facing::South
    } else {
        Facing::North
    };
    let view = world.view();
    let mut steps = Vec::new();
    for (x, z) in schematic::fence_ring(min, max, gap) {
        // Standing on the ground beside the field, level with the soil or a little off it.
        let Some(y) = (low - 1..=high + 1)
            .rev()
            .find(|&y| is_open(view.block(x, y, z)) && is_support(view.block(x, y - 1, z)))
        else {
            continue;
        };
        steps.push(Step {
            pos: (x, y, z),
            kind: StepKind::Place(Material::Fence, None),
        });
    }
    if steps.is_empty() || steps.iter().all(|s| s.is_done(&view)) {
        return;
    }
    drop(view);
    let number = state.plots.len() as u32 + 1;
    log::info!("Laying out FarmFence #{number} round the field at {} {} {} facing the gate {gap:?} ({} fences)", min.0, high, min.1, steps.len());
    state.plots.push(Plot {
        number,
        kind: Building::FarmFence,
        origin: (min.0 - 1, low + 1, min.1 - 1),
        steps,
        claims: Claims::default(),
        finished: false,
    });
}

/// The side of a site that faces `target`.
fn facing_towards((gx, gz): (i32, i32), origin: (i32, i32), target: Pos) -> Facing {
    let mid = (origin.0 + HOUSE_SIZE / 2, origin.1 + HOUSE_SIZE / 2);
    let (dx, dz) = (target.0 - mid.0, target.2 - mid.1);
    let (dx, dz) = if dx == 0 && dz == 0 { (-gx, -gz) } else { (dx, dz) };
    if dx.abs() >= dz.abs() {
        if dx > 0 { Facing::East } else { Facing::West }
    } else if dz > 0 {
        Facing::South
    } else {
        Facing::North
    }
}

/// Starts a staircase quarry at a free site away from the square, heading outwards.
fn lay_out_quarry(state: &mut ColonyState, world: &World, center: Pos) {
    let view = world.view();
    let sites = free_sites(state, center);
    // Out past the first ring of houses, so the staircase runs under nobody's floor.
    for ((gx, gz), origin) in sites.into_iter().filter(|((gx, gz), _)| gx.abs().max(gz.abs()) >= 2) {
        let mid = HOUSE_SIZE / 2;
        let start = (origin.0 + mid, origin.1 + mid);
        let Some(top) = ground(&view, start.0, start.1, center.1) else {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        };
        // Into the hill if there is one, so the staircase is rock rather than air; otherwise
        // away from town.
        let away = if gx.abs() >= gz.abs() {
            (gx.signum(), 0)
        } else {
            (0, gz.signum())
        };
        let (dx, dz) = [away, (1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .filter(|&(dx, dz)| (dx, dz) == away || (dx, dz) != (-away.0, -away.1))
            .max_by_key(|&(dx, dz)| {
                let rise = ground(&view, start.0 + dx * 8, start.1 + dz * 8, center.1).map_or(i32::MIN, |y| y - top);
                (rise, (dx, dz) == away)
            })
            .unwrap_or(away);
        let side = (dz.abs(), dx.abs());
        let mut steps = Vec::new();
        for i in 0..QUARRY_STEPS {
            let floor = top - i;
            for w in 0..2 {
                let x = start.0 + dx * i + side.0 * w;
                let z = start.1 + dz * i + side.1 * w;
                for h in (0..QUARRY_HEADROOM).rev() {
                    steps.push((x, floor + h, z));
                }
            }
        }
        let solid: Vec<Pos> = steps
            .iter()
            .copied()
            .filter(|p| !is_open(view.block(p.0, p.1, p.2)))
            .collect();
        // A staircase mostly through air or water is no quarry.
        if solid.len() < steps.len() / 3 {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        }
        let far = steps.last().copied().unwrap_or((start.0, top, start.1));
        if state.protects((start.0.min(far.0), start.1.min(far.2)), (start.0.max(far.0), start.1.max(far.2))) {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        }
        log::info!(
            "Opening a quarry at {} {} {} heading {:?}",
            start.0,
            top,
            start.1,
            (dx, dz)
        );
        // A chest behind the top of the staircase, for the miners to drop their stone in.
        let behind = [(-dx * 2, -dz * 2), (side.0 * 3, side.1 * 3), (-side.0 * 2, -side.1 * 2)]
            .into_iter()
            .map(|(ox, oz)| (start.0 + ox, start.1 + oz));
        let site = behind
            .filter(|&(x, z)| !steps.iter().any(|s| s.0 == x && s.2 == z))
            .find_map(|(x, z)| depot_site(&view, state, x, z, top, center.1));
        if let Some(site) = site {
            state.depot_sites.push(site);
        }
        state.quarry = Some(Quarry {
            steps,
            solid,
            claims: Claims::default(),
        });
        return;
    }
}

/// Lays out a field by water near the square, or on level ground next to it.
fn lay_out_farm(state: &mut ColonyState, world: &World) {
    const FIELD: usize = 16;
    let Some(square) = state.square else {
        return;
    };
    let view = world.view();
    let sy = square.table.1 - 1;
    let mut waters = Vec::new();
    for x in square.table.0 - 24..=square.table.0 + 24 {
        for z in square.table.2 - 24..=square.table.2 + 24 {
            for y in sy - TOWN_HEIGHT_RANGE..=sy + 2 {
                if is_water(view.block(x, y, z)) && is_open(view.block(x, y + 1, z)) {
                    waters.push((x, y, z));
                }
            }
        }
    }
    let near = |p: Pos| {
        let (dx, dz) = (p.0 - square.table.0, p.2 - square.table.2);
        dx * dx + dz * dz
    };
    waters.sort_by_key(|&w| near(w));
    // Fishing needs a bank to stand on, wherever the field ends up.
    state.fishing_spot = waters
        .iter()
        .copied()
        .find(|&(x, y, z)| {
            !state.protects((x - 1, z - 1), (x + 1, z + 1))
                && [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|&(dx, dz)| {
                    is_support(view.block(x + dx, y, z + dz))
                        && is_open(view.block(x + dx, y + 1, z + dz))
                        && is_open(view.block(x + dx, y + 2, z + dz))
                })
        });
    if let Some(spot) = state.fishing_spot {
        log::info!("Fishing spot at {} {} {}", spot.0, spot.1, spot.2);
    }
    for water in waters.into_iter().take(40) {
        let mut soil: Vec<Pos> = Vec::new();
        for x in water.0 - 4..=water.0 + 4 {
            for z in water.2 - 4..=water.2 + 4 {
                let pos = (x, water.1, z);
                if is_tillable(view.block(x, water.1, z))
                    && is_open(view.block(x, water.1 + 1, z))
                    && !state.is_taken(x, z, 1)
                    && !state.protects((x, z), (x, z))
                {
                    soil.push(pos);
                }
            }
        }
        if soil.len() >= 8 {
            soil.sort_by_key(|&p| near(p));
            soil.truncate(FIELD);
            log::info!(
                "Laying out a field of {} by the water at {} {} {}",
                soil.len(),
                water.0,
                water.1,
                water.2
            );
            if let Some(first) = soil.first().copied() {
                let site = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .filter(|&(ox, oz)| !soil.contains(&(first.0 + ox, first.1, first.2 + oz)))
                    .find_map(|(ox, oz)| depot_site(&view, state, first.0 + ox, first.2 + oz, first.1, square.table.1));
                if let Some(site) = site {
                    state.depot_sites.push(site);
                }
            }
            state.farm = Some(Farm {
                soil,
                claims: Claims::default(),
            });
            return;
        }
    }
    // No water nearby: a dry field on a free site, where wheat grows slower but still grows.
    let center = state.center.unwrap_or(square.table);
    // Near the square first, even if the ground there is a little less level.
    let sites = free_sites(state, center);
    let near = |&((gx, gz), _): &((i32, i32), (i32, i32))| gx.abs().max(gz.abs()) <= DRY_FIELD_RING;
    let mut candidates = Vec::new();
    for (only_near, max_step) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
        for site in sites.iter().filter(|site| !only_near || near(site)) {
            candidates.push((site.1, max_step));
        }
    }
    for (origin, heights) in candidates
        .into_iter()
        .filter_map(|(origin, step)| Some((origin, level_site(&view, origin, HOUSE_SIZE, center.1, step)?)))
    {
        let soil: Vec<Pos> = (1..HOUSE_SIZE - 1)
            .flat_map(|dx| (1..HOUSE_SIZE - 1).map(move |dz| (dx, dz)))
            .map(|(dx, dz)| (origin.0 + dx, heights[dx as usize][dz as usize], origin.1 + dz))
            .filter(|&(x, y, z)| is_tillable(view.block(x, y, z)) && is_open(view.block(x, y + 1, z)))
            .collect();
        if soil.len() >= 8 {
            log::info!(
                "Laying out a dry field of {} at {} {} {}",
                soil.len(),
                origin.0,
                soil[0].1,
                origin.1
            );
            let first = soil[0];
            let site = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .filter(|&(ox, oz)| !soil.contains(&(first.0 + ox, first.1, first.2 + oz)))
                .find_map(|(ox, oz)| depot_site(&view, state, first.0 + ox, first.2 + oz, first.1, center.1));
            if let Some(site) = site {
                state.depot_sites.push(site);
            }
            state.farm = Some(Farm {
                soil,
                claims: Claims::default(),
            });
            return;
        }
    }
}

/// An open, standable cell in column `(x, z)` near height `y`, where a drop-off chest can go.
fn depot_site(view: &WorldView, state: &ColonyState, x: i32, z: i32, y: i32, center_y: i32) -> Option<Pos> {
    if state.protects((x, z), (x, z)) {
        return None;
    }
    let ground = ground(view, x, z, center_y)?;
    let site = (x, ground + 1, z);
    ((ground - y).abs() <= 1 && is_open(view.block(x, ground + 1, z)) && is_open(view.block(x, ground + 2, z)))
        .then_some(site)
}

fn touches_liquid(view: &WorldView, (x, y, z): Pos) -> bool {
    [
        (1, 0, 0),
        (-1, 0, 0),
        (0, 1, 0),
        (0, 0, 1),
        (0, 0, -1),
        (0, -1, 0),
    ]
    .iter()
    .any(|(dx, dy, dz)| {
        BlockStateId::new_or_air(view.block(x + dx, y + dy, z + dz))
            .to_state()
            .is_liquid()
    })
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

/// The neighbour of `pos` a block can be placed against, and the face of it touching `pos`.
/// Prefers the one below. `from_above` allows clicking the underside of the block above,
/// which would place stairs upside down.
pub fn support_face(view: &WorldView, pos: Pos, from_above: bool) -> Option<(Pos, u8)> {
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
    .filter(|&(_, face)| from_above || face != 0)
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

/// Plans a building with its north-west corner at `origin`, levelling the ground under it with
/// cobblestone. Fails where the ground is too uneven, wet, or wooded. Returns the floor
/// corner and the steps.
fn blueprint(
    view: &WorldView,
    (ox, oz): (i32, i32),
    center_y: i32,
    front: Facing,
    kind: Building,
) -> Option<(Pos, Vec<Step>)> {
    let heights = level_site(view, (ox, oz), HOUSE_SIZE, center_y, 2)?;
    let floor = heights.iter().flatten().max()? + 1;
    let (blocks, open) = schematic::plan(kind, (ox, floor, oz), front);

    let mut steps = Vec::new();
    // Plans `pos` to end up holding `kind`, or, when `kind` is `None`, to be walkable.
    let mut add = |pos: Pos, kind: Option<StepKind>| -> Option<()> {
        let state = view.block(pos.0, pos.1, pos.2);
        if world::has_collision(state) {
            // Already solid: fine where a block goes, in the way anywhere else.
            return kind.map(|_| ());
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
        if let Some(kind) = kind {
            steps.push(Step { pos, kind });
        }
        Some(())
    };

    // Foundation, so the floor is level.
    for dx in 0..HOUSE_SIZE {
        for dz in 0..HOUSE_SIZE {
            for y in heights[dx as usize][dz as usize] + 1..floor {
                add(
                    (ox + dx, y, oz + dz),
                    Some(StepKind::Place(Material::Cobblestone, None)),
                )?;
            }
        }
    }
    for pos in &open {
        add(*pos, None)?;
    }
    for block in blocks {
        add(block.pos, Some(StepKind::Place(block.material, block.facing)))?;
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
        let (origin, steps) = blueprint(&view, (3, 3), 64, Facing::North, Building::House).unwrap();
        assert_eq!(origin, (3, 64, 3));
        let placed = steps.iter().filter(|s| s.material().is_some()).count();
        assert_eq!(placed, 12 + 19 + 42 + 1 + 36 + 16 + 7);
        // The first layer can go straight on the ground.
        assert!(support_face(&view, steps[0].pos, true).is_some());
    }

    #[test]
    fn levels_uneven_ground_and_rejects_steep_ground() {
        let world = flat_test_world();
        world.set_block(4, 64, 4, 1);
        {
            let view = world.view();
            let (origin, steps) = blueprint(&view, (3, 3), 64, Facing::North, Building::House).unwrap();
            assert_eq!(origin.1, 65);
            // Every other column is filled up to the new floor with cobblestone.
            let foundation = steps
                .iter()
                .filter(|s| s.pos.1 == 64 && s.kind == StepKind::Place(Material::Cobblestone, None))
                .count();
            assert_eq!(foundation, 48);
        }
        for y in 65..=67 {
            world.set_block(5, y, 5, 1);
        }
        assert!(blueprint(&world.view(), (3, 3), 64, Facing::North, Building::House).is_none());
    }

    #[test]
    fn quarry_over_air_is_not_dug_out_early() {
        let world = flat_test_world();
        // One block of stone to dig and two steps through air.
        world.set_block(0, 70, 0, 1);
        let quarry = Quarry {
            steps: vec![(0, 70, 0), (1, 70, 0), (2, 70, 0)],
            solid: vec![(0, 70, 0)],
            claims: Claims::default(),
        };
        assert!(!quarry.dug_out(&world.view()));
        world.set_block(0, 70, 0, 0);
        assert!(quarry.dug_out(&world.view()));
    }

    #[test]
    fn square_flatness_needs_table_and_chests_level() {
        let mut heights = vec![vec![64; 7]; 7];
        assert!(square_is_flat(&heights));
        heights[5][1] = 65;
        assert!(!square_is_flat(&heights));
    }

    fn colony_with_stockpile(world: &World, bots: u32) -> Colony {
        let colony = Colony::default();
        colony.found((0, 64, 0));
        for bot in 1..=bots {
            colony.report(bot, (0.5, 64.0, 0.5), "idle");
        }
        colony.plan(world, false, false);
        let square = colony.square().unwrap();
        world.set_block(
            square.chest_sites[0].0,
            square.chest_sites[0].1,
            square.chest_sites[0].2,
            Block::CHEST.default_state.id.as_u16(),
        );
        colony.plan(world, false, false);
        colony
    }

    #[test]
    fn builds_house_layers_in_order_from_what_bots_carry() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        assert!(colony.has_open_plot());
        // Only planks: nothing to do, since the bottom layer is cobblestone and logs.
        assert!(colony
            .claim_build(&world, 1, (0.5, 64.0, 0.5), |m| m == Material::Planks)
            .is_none());
        let job = colony
            .claim_build(&world, 1, (0.5, 64.0, 0.5), |_| true)
            .unwrap();
        assert!(matches!(job.step.kind, StepKind::Place(Material::Cobblestone | Material::Log, _)));
        let second = colony
            .claim_build(&world, 2, (0.5, 64.0, 0.5), |_| true)
            .unwrap();
        assert_ne!(job.step.pos, second.step.pos);
        colony.release_build(job);
        assert!(colony.claim_build(&world, 3, (0.5, 64.0, 0.5), |_| true).is_some());
    }

    #[test]
    fn remembers_the_wood_of_a_plot() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        assert_eq!(colony.roof_wood(), None);
        let job = colony.claim_build(&world, 1, (0.5, 64.0, 0.5), |_| true).unwrap();
        colony.note_wood(job.plot, 7);
        colony.note_wood(job.plot, 9);
        assert_eq!(colony.wood_of_plot(job.plot), Some(7));
        assert_eq!(colony.roof_wood(), Some(7));
    }

    #[test]
    fn keeps_out_of_spawn_protection() {
        let world = flat_test_world();
        let colony = Colony::default();
        colony.set_spawn_protection(9);
        colony.set_world_spawn(0, 0);
        colony.found((0, 64, 0));
        colony.report(1, (0.5, 64.0, 0.5), "idle");
        colony.plan(&world, false, false);
        let square = colony.square().unwrap();
        assert!(square.table.0.abs() > 9 || square.table.2.abs() > 9);
    }

    #[test]
    fn hands_out_roles_by_need() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 10);
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        assert_eq!(state.role_count(Role::Crafter), 1);
        assert_eq!(state.role_count(Role::Builder), 2);
        assert!(state.role_count(Role::Lumberjack) >= 5);
    }

    #[test]
    fn crafter_demand_follows_the_town() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let demand = colony.demand(&world);
        assert!(demand.table);
        assert!(!demand.chest);
        assert!(demand.building.iter().any(|(m, _)| *m == Material::WoodenStairs));
        colony.request_tool(2, Material::Pickaxe);
        assert_eq!(colony.demand(&world).tools, vec![Material::Pickaxe]);
        let chest = colony.square().unwrap().chest_sites[0];
        colony.record_chest(chest, &[Stack { item: pumpkin_data::item::Item::WOODEN_PICKAXE.id, count: 1 }]);
        assert!(colony.demand(&world).tools.is_empty());
    }

    #[test]
    fn hands_out_haulers_once_a_depot_exists() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 16);
        {
            let state = colony.state.lock().unwrap();
            assert!(!state.depots.is_empty() || desired_roles(&state)[&Role::Hauler] == 0);
        }
        let mut state = colony.state.lock().unwrap();
        state.depots.clear();
        assert_eq!(desired_roles(&state)[&Role::Hauler], 0);
        state.depots.insert((40, 64, 40), Vec::new());
        assert_eq!(desired_roles(&state)[&Role::Hauler], 2);
        drop(state);
        let small = colony_with_stockpile(&world, 7);
        let mut state = small.state.lock().unwrap();
        state.depots.insert((40, 64, 40), Vec::new());
        assert_eq!(desired_roles(&state)[&Role::Hauler], 0);
    }

    #[test]
    fn deposits_in_a_near_depot_before_the_square() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let square_chest = colony.square().unwrap().chest_sites[0];
        let depot = (square_chest.0 + 20, 64, square_chest.2);
        colony.state.lock().unwrap().depots.insert(depot, Vec::new());
        let near = (depot.0 as f64 - 3.0, 64.0, depot.2 as f64);
        assert_eq!(colony.chest_for_deposit_near(near, 24.0), Some(depot));
        // Out of range, or the depot is full: the square it is.
        let far = (depot.0 as f64 + 100.0, 64.0, depot.2 as f64);
        assert_eq!(colony.chest_for_deposit_near(far, 24.0), Some(square_chest));
        let full = vec![Stack { item: pumpkin_data::item::Item::COBBLESTONE.id, count: 64 }; 27];
        colony.record_chest(depot, &full);
        assert_eq!(colony.chest_for_deposit_near(near, 24.0), Some(square_chest));
        assert_eq!(colony.fullest_depot(), Some(depot));
    }

    #[test]
    fn each_kind_has_its_own_bill_of_materials() {
        let world = flat_test_world();
        let view = world.view();
        let bill = |kind| {
            let (_, steps) = blueprint(&view, (3, 3), 64, Facing::North, kind).unwrap();
            let blocks: Vec<schematic::Block> = steps
                .iter()
                .filter_map(|s| match s.kind {
                    StepKind::Place(material, facing) => Some(schematic::Block { pos: s.pos, material, facing }),
                    StepKind::Clear => None,
                })
                .collect();
            schematic::bill_of_materials(&blocks)
        };
        let count = |bill: &[(Material, u32)], m| bill.iter().find(|(x, _)| *x == m).map_or(0, |(_, n)| *n);
        let (house, workshop, storage) = (bill(Building::House), bill(Building::Workshop), bill(Building::Storage));
        assert_eq!(count(&house, Material::CraftingTable) + count(&house, Material::Chest), 0);
        assert_eq!(count(&workshop, Material::CraftingTable), 2);
        assert_eq!(count(&storage, Material::Chest), 4);
        assert_eq!(count(&storage, Material::Planks), count(&house, Material::Planks));
        assert_eq!(count(&workshop, Material::Planks), count(&house, Material::Planks) - 2);
    }

    #[test]
    fn builds_a_workshop_after_the_first_house() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let mut state = colony.state.lock().unwrap();
        assert_eq!(next_building(&state), Building::House);
        assert_eq!(state.plots.len(), 1);
        state.plots[0].finished = true;
        assert_eq!(next_building(&state), Building::Workshop);
    }

    #[test]
    fn storage_hut_chests_join_the_stockpile_and_workshop_tables_are_found() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let (storage, workshop) = {
            let view = world.view();
            let storage = blueprint(&view, (3, 13), 64, Facing::North, Building::Storage).unwrap();
            let workshop = blueprint(&view, (3, 23), 64, Facing::North, Building::Workshop).unwrap();
            (storage, workshop)
        };
        let cells = |steps: &[Step], material| -> Vec<Pos> {
            steps
                .iter()
                .filter(|s| matches!(s.kind, StepKind::Place(m, _) if m == material))
                .map(|s| s.pos)
                .collect()
        };
        let chests = cells(&storage.1, Material::Chest);
        let tables = cells(&workshop.1, Material::CraftingTable);
        assert_eq!((chests.len(), tables.len()), (4, 2));
        for (kind, (origin, steps)) in [(Building::Storage, storage), (Building::Workshop, workshop)] {
            colony.state.lock().unwrap().plots.push(Plot {
                number: 90,
                kind,
                origin,
                steps,
                claims: Claims::default(),
                finished: false,
            });
        }
        assert_eq!(colony.state.lock().unwrap().chests.len(), 1);
        assert_eq!(colony.tables(&world).len(), 0);
        for c in &chests[..2] {
            world.set_block(c.0, c.1, c.2, Block::CHEST.default_state.id.as_u16());
        }
        let t = tables[0];
        world.set_block(t.0, t.1, t.2, Block::CRAFTING_TABLE.default_state.id.as_u16());
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        assert_eq!(state.chests.len(), 3);
        assert!(chests[..2].iter().all(|c| state.chests.contains_key(c)));
        drop(state);
        assert_eq!(colony.tables(&world), vec![t]);
    }

    #[test]
    fn fences_the_farm_once_a_house_stands() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        {
            let mut state = colony.state.lock().unwrap();
            let y = 63;
            state.farm = Some(Farm {
                soil: (3..7).flat_map(|x| (13..17).map(move |z| (x, y, z))).collect(),
                claims: Claims::default(),
            });
            state.plots[0].finished = true;
        }
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        let plot = state.plots.iter().find(|p| p.kind == Building::FarmFence).unwrap();
        // 6x6 ring is 20 columns, less the gate.
        assert_eq!(plot.steps.len(), 19);
        assert!(plot.steps.iter().all(|s| s.pos.1 == 64 && s.kind == StepKind::Place(Material::Fence, None)));
        let gate_columns = [(4, 12), (5, 12), (2, 14), (2, 15), (7, 14), (7, 15), (4, 17), (5, 17)];
        assert_eq!(gate_columns.iter().filter(|(x, z)| !plot.steps.iter().any(|s| (s.pos.0, s.pos.2) == (*x, *z))).count(), 1);
        // Nothing planned inside the soil.
        assert!(plot.steps.iter().all(|s| !((3..7).contains(&s.pos.0) && (13..17).contains(&s.pos.2))));
    }
}
