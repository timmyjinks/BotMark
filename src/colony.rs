//! The town all colony bots share: where it is, who does which job, what is in the stockpile,
//! which trees are known, and what is being built, dug and farmed. Bots ask it for work; the
//! planner keeps it current and hands out roles by what the town needs.
//!
//! Lock order: the colony before the world, never the other way round.
//! Never take the world twice on one thread either (a `world.view()` and then any `world.*`
//! call while the view lives): with a chunk update waiting in between, that thread deadlocks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use pumpkin_data::item::Item;
use pumpkin_data::{Block, BlockStateId};

use crate::chronicle;
use crate::inventory::Stack;
use crate::jobs::{Board, Job, JobKind, WorkType};
use crate::pathfind::{Pos, can_stand, is_open, is_support, is_water};
use crate::recipes::{self, Material, Ore, Wood};
use crate::schematic::{self, Building, Facing, HOUSE_SIZE, Style};
use crate::world::{self, World, WorldView};

mod farm;

use farm::Farm;
pub use farm::is_water_source;

/// Claims nobody finished in this long are released, e.g. when a bot died or got stuck.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(45);
/// Building sites sit on a grid this far apart, leaving room for paths between houses: three
/// 5x5 grid cells, so every building's posts line up with its neighbours'.
const SITE_SPACING: i32 = 3 * schematic::GRID;
/// Planks' worth of oak (four a log) the town needs before a new building is made of oak
/// rather than of the wood it has most of.
const ENOUGH_OAK: u32 = 64;
/// How many rings of sites a town starts with round its square.
const MIN_SITE_RINGS: i32 = 6;
/// How far a town can grow, in rings of sites: some 240 blocks out.
const MAX_SITE_RINGS: i32 = 20;
/// The least time between two rings being added, so the sites already in it are tried again
/// (rejected sites are, after 30 seconds) before the town reaches further.
const SITE_GROWTH_PAUSE: Duration = Duration::from_secs(60);
/// Trees that bots failed to reach this many times are left alone.
const MAX_TREE_FAILURES: u32 = 3;
/// How far from the town center houses and trees may be, vertically.
const TOWN_HEIGHT_RANGE: i32 = 10;
/// How far out from the town center its building sites can go, the outermost ring of sites
/// and a house, plus a margin kept free of trees.
/// How far from what the town has built saplings are kept: room for paths and the next houses.
const TOWN_MARGIN: i32 = 10;
const MIN_TREE_RADIUS: i32 = 48;
const MAX_TREE_RADIUS: i32 = 112;
/// A quarry is a two wide staircase this many steps down at most; it never goes deeper than
/// this below the surface, to stay well clear of lava.
const QUARRY_STEPS: i32 = 20;
const QUARRY_HEADROOM: i32 = 3;
/// The staircase never takes the floor below this height, whatever the surface.
const QUARRY_MIN_FLOOR: i32 = 16;
/// Once the staircase is dug, a gallery runs on from its bottom this many blocks.
const QUARRY_SPINE: i32 = 24;
/// Side tunnels branch off the gallery every this many blocks, two wide, leaving a two wide
/// pillar between them.
const QUARRY_BRANCH_SPACING: i32 = 4;
/// How many side tunnels leave each side of the gallery, at most.
const QUARRY_BRANCHES: i32 = 6;
/// How long each side tunnel is.
const QUARRY_BRANCH_LEN: i32 = 12;
/// Arms in one section of gallery: the gallery itself, then its side tunnels.
const QUARRY_SECTION: i32 = 1 + 2 * QUARRY_BRANCHES;
/// How far the gallery may run from the foot of the staircase before the walk out to the face
/// (at some four blocks a second, a minute each way) makes the quarry not worth working. Short
/// of that a quarry only shuts down when it's blocked: water, lava, protected or unloaded
/// ground, or no floor ahead. Some forty thousand blocks of stone.
const QUARRY_MAX_REACH: i32 = 240;
/// When a section's side tunnels are dug, the gallery carries on into another section.
const QUARRY_SECTIONS: i32 = QUARRY_MAX_REACH / QUARRY_SPINE;
/// How many columns of a shut-down quarry the control panel is sent, at most.
const OLD_QUARRY_COLUMNS_SHOWN: usize = 6000;
/// The most stockpile chests the square holds.
const CHEST_SITES: usize = 4;
/// A dry field goes this many sites from the square when the ground allows: just past the
/// first two rings of houses.
const DRY_FIELD_RINGS: std::ops::RangeInclusive<i32> = 3..=4;
/// A chest with fewer free slots than this counts as full.
const CHEST_FULL: usize = 3;
/// A drop-off chest needs this many used slots before a hauler makes the trip.
const HAUL_MIN_SLOTS: usize = 2;
/// How many drop-off chests there are at most: one for the active quarry, one for the farm. Once
/// the farm has a grid of plots, that has one of its own.
const MAX_DEPOT_SITES: usize = 2;
/// Drop-off chests wait for this many stockpile chests at the square before they are built.
const SQUARE_CHESTS_FIRST: usize = 2;
/// A town an earlier run left is picked up again if the first bot lands this close to it.
const RESUME_RANGE: i32 = 256;
/// How far down a resumed building's foundation may reach to meet the ground.
const MAX_FOUNDATION: i32 = 6;

/// Items left lying despawn after five minutes; bots stop looking a little before that.
const DROP_LIFETIME: Duration = Duration::from_secs(240);

/// Bots keep a role at least this long, so they don't flip between jobs.
const ROLE_MIN_TIME: Duration = Duration::from_secs(20);

/// Quarry blocks looked over for ore each plan cycle, so a big quarry is gone over in turn
/// rather than all at once.
const ORE_SCAN_BUDGET: usize = 3000;
/// How far a vein is followed from where it shows in a tunnel, counted in blocks of ore.
const VEIN_REACH: i32 = 3;
/// The most ore blocks one vein adds.
const VEIN_MAX: usize = 16;
/// The most ore jobs on the board at once, the wanted kinds and the nearest first.
const ORE_JOBS: usize = 24;
/// Torches go every this many blocks along a quarry tunnel.
const TORCH_SPACING: usize = 8;
/// The most torch jobs on the board at once.
const TORCH_JOBS: usize = 12;
/// The six blocks that share a face with a block.
const SIDES: [(i32, i32, i32); 6] = [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)];
/// What the stockpile panel shows, by group: the label and the material counted.
const STOCK_ROWS: [(&str, &str, Material); 33] = [
    ("wood", "logs", Material::Log),
    ("wood", "planks", Material::Planks),
    ("wood", "sticks", Material::Stick),
    ("wood", "stairs", Material::WoodenStairs),
    ("wood", "doors", Material::WoodenDoor),
    ("wood", "fences", Material::Fence),
    ("wood", "saplings", Material::Sapling),
    ("stone", "cobble", Material::Cobblestone),
    ("ores", "coal", Material::Coal),
    ("ores", "charcoal", Material::Charcoal),
    ("ores", "raw iron", Material::RawIron),
    ("ores", "raw copper", Material::RawCopper),
    ("ores", "raw gold", Material::RawGold),
    ("ores", "redstone", Material::Redstone),
    ("ores", "lapis", Material::Lapis),
    ("ores", "diamonds", Material::Diamond),
    ("ores", "emeralds", Material::Emerald),
    ("metals", "iron ingots", Material::IronIngot),
    ("metals", "copper ingots", Material::CopperIngot),
    ("metals", "gold ingots", Material::GoldIngot),
    ("food", "seeds", Material::Seeds),
    ("food", "wheat", Material::Wheat),
    ("food", "bread", Material::Bread),
    ("food", "fish", Material::Fish),
    ("tools", "pickaxes", Material::Pickaxe),
    ("tools", "iron pickaxes", Material::IronPickaxe),
    ("tools", "axes", Material::Axe),
    ("tools", "hoes", Material::Hoe),
    ("tools", "shovels", Material::Shovel),
    ("tools", "torches", Material::Torch),
    ("tools", "furnaces", Material::Furnace),
    ("tools", "buckets", Material::Bucket),
    ("tools", "water buckets", Material::WaterBucket),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Role {
    Lumberjack,
    Miner,
    Farmer,
    Crafter,
    Builder,
    Hauler,
}

impl Role {
    pub const ALL: [Self; 6] = [
        Self::Lumberjack,
        Self::Miner,
        Self::Farmer,
        Self::Crafter,
        Self::Builder,
        Self::Hauler,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Lumberjack => "lumberjack",
            Self::Miner => "miner",
            Self::Farmer => "farmer",
            Self::Crafter => "crafter",
            Self::Builder => "builder",
            Self::Hauler => "hauler",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == name)
    }

    /// The tool this job goes faster with.
    pub fn tool(self) -> Option<Material> {
        match self {
            Self::Lumberjack => Some(Material::Axe),
            Self::Miner => Some(Material::Pickaxe),
            Self::Farmer => Some(Material::Hoe),
            Self::Crafter | Self::Builder | Self::Hauler => None,
        }
    }
}

/// The specialist roles in the order they are filled when there aren't bots for them all.
/// Lumberjacks are never in it: they are whoever is left over.
const DEFAULT_PRIORITY: [Role; 5] = [Role::Crafter, Role::Builder, Role::Miner, Role::Farmer, Role::Hauler];

#[derive(Clone)]
struct BotStatus {
    /// The in-game username.
    name: String,
    pos: (f64, f64, f64),
    role: Role,
    since: Instant,
    /// What the bot is doing right now, for the report.
    activity: &'static str,
    food: u32,
    /// Item name and count of what the bot carries.
    carrying: Vec<(&'static str, u32)>,
    /// Set from the control panel: the planner never moves this bot to another job.
    pinned: bool,
    /// The role was changed from the control panel; the bot drops its task to start on it.
    reassigned: bool,
    /// The job the bot holds, in words.
    job: Option<String>,
    /// Why the bot found nothing to do, when it didn't.
    idle_reason: Option<String>,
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

    /// Who holds a live claim on `pos`.
    fn owner(&self, pos: Pos) -> Option<u32> {
        self.0.get(&pos).filter(|(_, at)| at.elapsed() < CLAIM_TIMEOUT).map(|&(owner, _)| owner)
    }
}

struct Plot {
    number: u32,
    kind: Building,
    style: Style,
    /// The north-west corner of the building at floor level.
    origin: Pos,
    steps: Vec<Step>,
    /// Where the scaffold for the roof goes, while it's needed; see `pending`.
    scaffold: Vec<Pos>,
    claims: Claims,
    finished: bool,
    /// Planned in an earlier run and picked up again: its steps are worked out, facing this
    /// way, once its chunks are loaded. Until then it has no steps and can't be finished.
    resume: Option<Facing>,
}

impl Plot {
    fn contains_column(&self, x: i32, z: i32, margin: i32) -> bool {
        if self.kind == Building::FarmFence {
            return self.steps.iter().any(|s| (s.pos.0 - x).abs() <= margin && (s.pos.2 - z).abs() <= margin);
        }
        x >= self.origin.0 - margin
            && x < self.origin.0 + self.style.size() + margin
            && z >= self.origin.2 - margin
            && z < self.origin.2 + self.style.size() + margin
    }

    /// Whether one of the plan's steps is done. A plant is cleared to make way for a block of
    /// the building or its scaffold: once that block stands there the clearing is over, or bots
    /// would break what was just placed, over and over.
    fn is_done(&self, step: &Step, view: &WorldView) -> bool {
        step.is_done(view)
            || step.kind == StepKind::Clear
                && world::has_collision(view.block(step.pos.0, step.pos.1, step.pos.2))
                && (self.scaffold.contains(&step.pos)
                    || self.steps.iter().any(|s| s.pos == step.pos && s.material().is_some()))
    }

    /// The steps still to do, the scaffold's among them: it goes up once only the roof rows out
    /// of reach from the floor are left, and comes down once they're in. Which of the two it is
    /// follows from what stands there, so a restart carries on where the last run stopped.
    fn pending(&self, view: &WorldView) -> Vec<Step> {
        let mut pending: Vec<Step> = self.steps.iter().filter(|s| !self.is_done(s, view)).copied().collect();
        if self.scaffold.is_empty() {
            return pending;
        }
        let kind = match lowest_layer(&pending) {
            None => StepKind::Clear,
            Some(y) if y >= self.origin.1 + schematic::SCAFFOLD_FROM => StepKind::Place(Material::Planks, None),
            Some(_) => return pending,
        };
        pending.extend(self.scaffold.iter().map(|&pos| Step { pos, kind }).filter(|s| !s.is_done(view)));
        pending
    }

    /// The steps that may be worked on now: house layers go up in order, and the door last.
    fn eligible(&self, view: &WorldView) -> impl Iterator<Item = Step> + use<> {
        let pending = self.pending(view);
        let lowest = lowest_layer(&pending);
        pending.into_iter().filter(move |s| match s.kind {
            StepKind::Clear => true,
            StepKind::Place(Material::WoodenDoor, _) => lowest.is_none(),
            StepKind::Place(..) => Some(s.pos.1) == lowest,
        })
    }
}

/// The height of the lowest blocks still to place, the door aside.
fn lowest_layer(pending: &[Step]) -> Option<i32> {
    pending
        .iter()
        .filter(|s| s.material().is_some_and(|m| m != Material::WoodenDoor))
        .map(|s| s.pos.1)
        .min()
}

/// The town square, where the stockpile chests and the crafting table stand.
#[derive(Clone, Copy, Debug)]
pub struct Square {
    pub origin: Pos,
    pub table: Pos,
    pub chest_sites: [Pos; CHEST_SITES],
}

/// Where a quarry's staircase runs, so tunnels can be laid out from its bottom.
#[derive(Clone, Copy, Debug)]
struct QuarryLayout {
    /// The column at the top of the staircase (the first of the two lanes).
    start: (i32, i32),
    /// The surface height there.
    top: i32,
    /// The way the staircase heads.
    dir: (i32, i32),
    /// The way the second lane lies from the first.
    side: (i32, i32),
    /// How many steps the staircase has.
    depth: i32,
}

impl QuarryLayout {
    /// What the chronicle needs to put this quarry back after a restart.
    fn fields(&self) -> serde_json::Value {
        serde_json::json!({
            "start": [self.start.0, self.start.1],
            "top": self.top,
            "dir": [self.dir.0, self.dir.1],
            "side": [self.side.0, self.side.1],
            "depth": self.depth,
        })
    }

    /// The staircase's blocks, from the top down: two lanes, each step three high.
    fn staircase(&self) -> Vec<Pos> {
        let mut steps = Vec::new();
        for i in 0..self.depth {
            let floor = self.top - i;
            for w in 0..2 {
                let (x, z) = (self.start.0 + self.dir.0 * i + self.side.0 * w, self.start.1 + self.dir.1 * i + self.side.1 * w);
                for h in (0..QUARRY_HEADROOM).rev() {
                    steps.push((x, floor + h, z));
                }
            }
        }
        steps
    }

    /// The column `along` steps down the staircase and `lane` blocks across (negative lanes lie
    /// on the far side of the first one).
    fn column(&self, along: i32, lane: i32) -> (i32, i32) {
        (
            self.start.0 + self.dir.0 * along + self.side.0 * lane,
            self.start.1 + self.dir.1 * along + self.side.1 * lane,
        )
    }
}

struct Quarry {
    /// Blocks to dig: the staircase from the top down, then the tunnels added as it grows.
    steps: Vec<Pos>,
    /// The steps that were solid when the quarry was laid out. Steps over air or water were
    /// never dug, so they mustn't count towards the quarry being dug out.
    solid: Vec<Pos>,
    claims: Claims,
    layout: QuarryLayout,
    /// Blocks that must not be dug, such as ones beside water or lava, and everything that lies
    /// beyond them in the same tunnel. The rest of the quarry carries on without them.
    off_limits: HashSet<Pos>,
    /// Where each arm (the staircase, the gallery, then the side tunnels) begins in `steps`.
    arm_starts: Vec<usize>,
    /// The next arm to lay out once everything so far is dug.
    next_arm: i32,
    /// How long the gallery turned out to be, since the side tunnels hang off it.
    spine_len: i32,
    /// What stopped the gallery going on, once something has.
    stopped: Option<String>,
}

impl Quarry {
    /// Whether everything there was to dig has been dug.
    fn dug_out(&self, view: &WorldView) -> bool {
        self.solid
            .iter()
            .all(|p| self.off_limits.contains(p) || is_dug(view.block(p.0, p.1, p.2)))
    }

    /// Forbids digging `target` and the rest of its arm, which can only be reached through it.
    fn close_off(&mut self, target: Pos) {
        let Some(index) = self.steps.iter().position(|&p| p == target) else {
            self.off_limits.insert(target);
            return;
        };
        let arm = self.arm_starts.partition_point(|&s| s <= index);
        let end = self.arm_starts.get(arm).copied().unwrap_or(self.steps.len());
        self.off_limits.extend(self.steps[index..end].iter().copied());
    }

    /// How many steps down the staircase is usable: the columns before the first blocked one.
    fn usable_depth(&self) -> i32 {
        let per_column = (2 * QUARRY_HEADROOM) as usize;
        let depth = self.layout.depth as usize;
        (0..depth)
            .find(|&i| {
                self.steps[i * per_column..(i + 1) * per_column]
                    .iter()
                    .any(|p| self.off_limits.contains(p))
            })
            .unwrap_or(depth) as i32
    }
}

/// A job handed to a builder.
#[derive(Clone, Copy, Debug, PartialEq)]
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
    /// Dig this block of ground off a plot, down to the plot's level.
    Shave(Pos),
    /// Fill this dip in a plot with dirt, up to the plot's level.
    FillIn(Pos),
    /// Dig a block of dirt here, for the dips.
    DigDirt(Pos),
    /// Dig out the middle of a plot, for its water.
    DigHole(Pos),
    /// Fill a bucket from the water at this block.
    FillBucket(Pos),
    /// Empty a bucket of water into the hole in the middle of a plot.
    PlaceWater(Pos),
}

impl FarmJob {
    /// The block it's done to: soil, mostly, with the crop above it.
    pub fn soil(self) -> Pos {
        match self {
            Self::Till(pos)
            | Self::Plant(pos)
            | Self::Harvest(pos)
            | Self::Shave(pos)
            | Self::FillIn(pos)
            | Self::DigDirt(pos)
            | Self::DigHole(pos)
            | Self::FillBucket(pos)
            | Self::PlaceWater(pos) => pos,
        }
    }

    /// How soon it's needed, on the job board's scale: a plot is made ready before the rest.
    fn urgency(self) -> u8 {
        match self {
            Self::Till(_) | Self::Plant(_) | Self::Harvest(_) => 2,
            _ => 1,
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
    /// Rings of sites added beyond `MIN_SITE_RINGS` once the town filled the ones it had, and
    /// when the last was.
    extra_rings: i32,
    last_growth: Option<Instant>,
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
    /// Drop-off chests of quarries and farms that are gone. Nobody drops things in them any
    /// more; haulers empty them and then they are forgotten.
    retired_depots: Vec<Pos>,
    quarry: Option<Quarry>,
    /// The columns earlier quarries dug, which mustn't be dug again from a lower start.
    old_quarries: HashSet<(i32, i32)>,
    farm: Option<Farm>,
    /// Bots waiting for a tool, and which.
    tool_requests: HashMap<u32, Material>,
    /// The wood each building is made of, so it doesn't mix woods: settled from the town's
    /// wood before it's begun, and fixed by its first wooden block.
    plot_wood: HashMap<u32, Wood>,
    /// A quarry an earlier run left, to put back once its ground is loaded: its layout and how
    /// many tunnels it had laid out.
    resume_quarry: Option<(QuarryLayout, i32)>,
    /// The field an earlier run left, to pick up instead of laying out another: its water and
    /// its soil, if that was written down.
    resume_farm: Option<(Pos, Vec<Pos>)>,
    /// The grid plots an earlier run laid out, and the places it kept free for more.
    resume_plots: Vec<Pos>,
    resume_room: Vec<Pos>,
    /// The most bots there have been at once: the farm is sized for them, and never shrinks.
    peak_bots: usize,
    /// A plot has dips to fill, so farmers hold on to dirt.
    dirt_wanted: bool,
    /// Bot counts set from the control panel, in place of what the planner would pick.
    quotas: HashMap<Role, usize>,
    /// The fill order set from the control panel; empty means `DEFAULT_PRIORITY`.
    priority: Vec<Role>,
    /// The jobs the town needs done, posted each plan cycle.
    board: Board,
    /// Where items were left lying when a block broke out of a bot's pickup range, and when.
    /// Bots can't see item entities, so this is how they know where to look.
    drops: Vec<(Pos, Instant)>,
    /// Ore found in or beside the quarry's tunnels, veins followed a little way in.
    ores: HashMap<Pos, Ore>,
    /// Ore the scan saw and left alone: part of a tunnel (the quarry digs it anyway), too deep
    /// below a floor, or off limits. Remembered so it isn't looked into again every cycle.
    ores_passed: HashSet<Pos>,
    ore_claims: Claims,
    /// Where in the quarry's blocks the ore scan carries on next cycle.
    ore_cursor: usize,
    /// The square's furnace, once one stands.
    furnace: Option<Pos>,
    /// What was in the furnace when a bot last looked.
    furnace_seen: Option<FurnaceSeen>,
}

/// The furnace's three slots as a bot last saw them, and when.
#[derive(Clone, Copy, Debug)]
struct FurnaceSeen {
    input: Stack,
    fuel: Stack,
    output: Stack,
    at: Instant,
}

/// The columns from one corner to the other, both included.
type Rect = ((i32, i32), (i32, i32));

/// Whether two rectangles overlap or have at most `gap - 1` blocks between them.
fn rects_within(a: Rect, b: Rect, gap: i32) -> bool {
    a.0.0 - gap <= b.1.0 && b.0.0 <= a.1.0 + gap && a.0.1 - gap <= b.1.1 && b.0.1 <= a.1.1 + gap
}

impl ColonyState {
    /// Whether any block of the columns from `min` to `max` is in spawn protection.
    /// How many rings of sites the town has.
    fn site_rings(&self) -> i32 {
        (MIN_SITE_RINGS + self.extra_rings).min(MAX_SITE_RINGS)
    }

    fn protects(&self, min: (i32, i32), max: (i32, i32)) -> bool {
        self.world_spawn.is_some_and(|(sx, sz)| {
            let r = self.spawn_protection;
            r > 0 && max.0 >= sx - r && min.0 <= sx + r && max.1 >= sz - r && min.1 <= sz + r
        })
    }

    /// Whether a sapling may go in column `x`, `z`: not in town. That is what the town has
    /// built or laid out (the square, house plots, the quarry, old quarries, the farm) plus
    /// `TOWN_MARGIN`, the founding spot before any of that exists, and spawn protection. The
    /// forest just beyond grows back, close enough to keep the lumberjacks' walks short.
    fn may_replant(&self, x: i32, z: i32) -> bool {
        let by_center = self.square.is_none()
            && self.center.is_some_and(|c| (x - c.0).abs().max((z - c.2).abs()) <= TOWN_MARGIN);
        !by_center
            && !self.is_taken(x, z, TOWN_MARGIN)
            && !self.farm.as_ref().is_some_and(|f| f.reserves(x, z, 0))
            && !self.protects((x, z), (x, z))
    }

    /// Whether a column belongs to the square, a house, the quarry or the farm.
    fn is_taken(&self, x: i32, z: i32, margin: i32) -> bool {
        self.is_built_on(x, z, margin)
            || self.farm.as_ref().is_some_and(|f| f.covers(x, z, margin))
            || self.resume_plots.iter().any(|c| (c.0 - x).abs().max((c.2 - z).abs()) <= 5 + margin)
            || self.plots.iter().any(|p| p.kind == Building::FarmFence && p.contains_column(x, z, margin))
    }

    /// Whether a column belongs to the square, a house or the quarry.
    fn is_built_on(&self, x: i32, z: i32, margin: i32) -> bool {
        let in_square = self.square.is_some_and(|s| {
            x >= s.origin.0 - margin
                && x < s.origin.0 + HOUSE_SIZE + margin
                && z >= s.origin.2 - margin
                && z < s.origin.2 + HOUSE_SIZE + margin
        });
        in_square
            || self.plots.iter().any(|p| p.kind != Building::FarmFence && p.contains_column(x, z, margin))
            || self
                .quarry
                .as_ref()
                .is_some_and(|q| q.steps.iter().any(|s| (s.0 - x).abs() <= margin && (s.2 - z).abs() <= margin))
            || {
                let m = margin.max(1);
                (-m..=m).any(|dx| (-m..=m).any(|dz| self.old_quarries.contains(&(x + dx, z + dz))))
            }
    }

    /// Whether the square or a building stands within `gap` blocks of the rectangle from `min`
    /// to `max`.
    fn has_building_near(&self, min: (i32, i32), max: (i32, i32), gap: i32) -> bool {
        let near = |origin: Pos, size: i32| {
            let far = (origin.0 + size - 1, origin.2 + size - 1);
            rects_within(((origin.0, origin.2), far), (min, max), gap)
        };
        self.square.is_some_and(|s| near(s.origin, HOUSE_SIZE))
            || self.plots.iter().any(|p| p.kind != Building::FarmFence && near(p.origin, p.style.size()))
    }

    /// Whether the rectangle from `min` to `max` is too close to the farm for a building,
    /// counting a farm from an earlier run whose ground hasn't loaded yet.
    fn crowds_farm(&self, min: (i32, i32), max: (i32, i32)) -> bool {
        let near = |yard: Rect| rects_within(yard, (min, max), farm::FARM_GAP);
        self.farm.as_ref().is_some_and(|f| f.is_near(min, max, farm::FARM_GAP))
            || self.resume_farm.as_ref().is_some_and(|(water, soil)| {
                // Without its soil on record, as far as it's looked for round its water.
                near(farm::yard(soil).unwrap_or(((water.0 - 7, water.2 - 7), (water.0 + 7, water.2 + 7))))
            })
            || self.resume_plots.iter().chain(&self.resume_room).any(|&c| near(farm::plot_yard(c)))
    }

    fn stock(&self, material: Material) -> u32 {
        self.stock_of(material, None)
    }

    /// How many of `material` the stockpile holds, only of `wood` if that's given.
    fn stock_of(&self, material: Material, wood: Option<Wood>) -> u32 {
        self.chests
            .values()
            .flatten()
            .filter(|s| !s.is_empty() && material.matches_wood(s.item, wood))
            .map(|s| u32::from(s.count))
            .sum()
    }

    /// How much wood of each kind the town has for building, in the stockpile and in
    /// pockets, counted in planks: four a log.
    fn woods(&self) -> Vec<(Wood, u32)> {
        let mut woods: Vec<(Wood, u32)> = Vec::new();
        let mut add = |item: u16, count: u32| {
            let per = if Material::Log.matches(item) {
                4
            } else if Material::Planks.matches(item) {
                1
            } else {
                return;
            };
            let Some(wood) = recipes::wood_of(item) else { return };
            match woods.iter_mut().find(|(w, _)| *w == wood) {
                Some((_, n)) => *n += per * count,
                None => woods.push((wood, per * count)),
            }
        };
        for stack in self.chests.values().flatten().filter(|s| !s.is_empty()) {
            add(stack.item, u32::from(stack.count));
        }
        for &(name, count) in self.bots.values().flat_map(|b| &b.carrying) {
            if let Some(item) = Item::from_registry_key(name) {
                add(item.id, count);
            }
        }
        woods
    }

    /// The wood a building not yet begun should be made of: oak while the town has a fair
    /// amount of it, else the wood it has most of, keeping `current` while it has at least
    /// half as much of that. `None` while the town has no wood at all.
    fn town_wood(&self, current: Option<Wood>) -> Option<Wood> {
        let woods = self.woods();
        let amount = |wood: Wood| woods.iter().find(|(w, _)| *w == wood).map_or(0, |(_, n)| *n);
        let (most, top) = woods.iter().copied().max_by_key(|&(w, n)| (n, std::cmp::Reverse(w)))?;
        if top == 0 {
            return None;
        }
        if amount(recipes::PREFERRED_WOOD) >= ENOUGH_OAK.min(top) {
            return Some(recipes::PREFERRED_WOOD);
        }
        match current {
            Some(wood) if amount(wood) * 2 >= top => Some(wood),
            _ => Some(most),
        }
    }

    /// The wood plot `number` is made of, once settled.
    fn wood_of(&self, number: u32) -> Option<Wood> {
        self.plot_wood.get(&number).copied()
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

    fn priority(&self) -> Vec<Role> {
        if self.priority.is_empty() {
            DEFAULT_PRIORITY.to_vec()
        } else {
            self.priority.clone()
        }
    }

    /// How many of `material` the town has: in the stockpile, in pockets, and in the furnace.
    fn held(&self, material: Material) -> u32 {
        let pockets: u32 = self
            .bots
            .values()
            .flat_map(|b| &b.carrying)
            .filter(|(name, _)| Item::from_registry_key(name).is_some_and(|i| material.matches(i.id)))
            .map(|&(_, n)| n)
            .sum();
        let furnace: u32 = self
            .furnace_seen
            .iter()
            .flat_map(|f| [f.input, f.output])
            .filter(|s| !s.is_empty() && material.matches(s.item))
            .map(|s| u32::from(s.count))
            .sum();
        self.stock(material) + pockets + furnace
    }

    /// Stone pickaxes that can be put to work: the stockpile's, the miners', and what a
    /// crafter has just made. One gone astray in another bot's pocket doesn't count.
    fn stone_pickaxes_at_hand(&self) -> u32 {
        let pockets: u32 = self
            .bots
            .values()
            .filter(|b| matches!(b.role, Role::Miner | Role::Crafter))
            .flat_map(|b| &b.carrying)
            .filter(|(name, _)| *name == "stone_pickaxe")
            .map(|&(_, n)| n)
            .sum();
        self.stock(Material::StonePickaxe) + pockets
    }

    /// With no stone pickaxe and no cobblestone to make one, waiting would be for good: the
    /// cobblestone comes from the quarry. The ore in its way is lost instead.
    fn digs_through_ore(&self) -> bool {
        self.stone_pickaxes_at_hand() == 0 && self.stock(Material::Cobblestone) < 3
    }
}

#[derive(Default)]
pub struct Colony {
    state: Mutex<ColonyState>,
}

static COLONY: LazyLock<Colony> = LazyLock::new(Colony::default);

/// Building sites around the town center, nearest first, out to `MAX_SITE_RINGS`; a town
/// uses those within its own rings.
static SITES: LazyLock<Vec<(i32, i32)>> = LazyLock::new(|| {
    let mut sites = vec![(0, 0)];
    for ring in 1..=MAX_SITE_RINGS {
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

/// How far a tree is to walk to: height counts extra, since a tree in a hole or on a hill
/// near by can be far to get to.
fn tree_distance(from: (f64, f64, f64), tree: Pos) -> f64 {
    let dy = from.1 - f64::from(tree.1);
    distance_sq(from, tree) + dy * dy * 8.0
}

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

/// Whether `state` is wheat of any age: what planting seeds leaves on farmland.
pub fn is_wheat(state: u16) -> bool {
    wheat_age(state).is_some()
}

/// What a block of the field needs next: harvesting ripe wheat, planting bare farmland, or
/// tilling grass or dirt. `None` while the wheat grows, or if water or a solid block sits on it.
fn farm_need(view: &WorldView, soil: Pos) -> Option<FarmJob> {
    let ground = view.block(soil.0, soil.1, soil.2);
    let above = view.block(soil.0, soil.1 + 1, soil.2);
    if is_ripe_wheat(above) {
        Some(FarmJob::Harvest(soil))
    } else if is_farmland(ground) && is_clear_cover(above) && !is_wheat(above) {
        Some(FarmJob::Plant(soil))
    } else if is_tillable(ground) && is_clear_cover(above) {
        Some(FarmJob::Till(soil))
    } else {
        None
    }
}

/// Whether the space above soil is fit for a crop: air, or a plant that breaks at once (grass,
/// flowers). Water and lava are not. The server only lets a hoe till soil with real air above,
/// so plants there must be cleared first; see `needs_clearing`.
fn is_clear_cover(state: u16) -> bool {
    is_open(state) && !BlockStateId::new_or_air(state).to_state().is_liquid()
}

/// Whether something that isn't air sits where a crop goes, and must be broken before the
/// hoe (which the server only accepts on soil with air above) or the seeds will work.
pub fn needs_clearing(state: u16) -> bool {
    !is_any_air(state) && is_clear_cover(state)
}

/// Air, cave air or void air: the server treats all three as air (it tills soil under any of
/// them), and generated terrain leaves cave air on the surface. Taking it for a plant had
/// farmers "breaking" thin air forever.
pub fn is_any_air(state: u16) -> bool {
    let id = BlockStateId::new_or_air(state).to_block().id;
    [Block::AIR.id, Block::CAVE_AIR.id, Block::VOID_AIR.id].contains(&id)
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

    /// Whether a lumberjack may plant a sapling in column `x`, `z`: anywhere but the town.
    pub fn may_replant(&self, x: i32, z: i32) -> bool {
        self.state.lock().unwrap().may_replant(x, z)
    }

    pub fn center(&self) -> Option<Pos> {
        self.state.lock().unwrap().center
    }

    /// The first bot to stand on dry ground founds the town there.
    /// If an earlier run on this server left a town near here, the colony picks it up again:
    /// its town square and the buildings it hadn't finished.
    pub fn found(&self, at: Pos) {
        let mut state = self.state.lock().unwrap();
        if state.center.is_some() {
            return;
        }
        state.tree_radius = MIN_TREE_RADIUS;
        let town = chronicle::previous_town()
            .filter(|t| (t.table.0 - at.0).abs() <= RESUME_RANGE && (t.table.2 - at.2).abs() <= RESUME_RANGE);
        let Some(town) = town else {
            chronicle::event("founded", format!("Colony founded at {} {} {}", at.0, at.1, at.2), Some(at));
            state.center = Some(at);
            return;
        };
        let square = Square { origin: town.origin, table: town.table, chest_sites: town.chest_sites };
        state.square = Some(square);
        let depots = MAX_DEPOT_SITES + usize::from(!town.farm_plots.is_empty());
        for depot in town.depots.iter().rev().take(depots).rev() {
            state.depot_sites.push(*depot);
        }
        for (q, tunnels) in &town.old_quarries {
            let layout = QuarryLayout { start: q.start, top: q.top, dir: q.dir, side: q.side, depth: q.depth };
            state.old_quarries.extend(old_quarry_columns(&layout, tunnels));
        }
        state.resume_quarry = town.quarry.map(|q| {
            (QuarryLayout { start: q.start, top: q.top, dir: q.dir, side: q.side, depth: q.depth }, q.arms)
        });
        state.center = Some(square.table);
        chronicle::event_with(
            "town_resumed",
            format!(
                "Picking up the town at {} {} {} from an earlier run: {} buildings standing, {} unfinished{}",
                square.table.0,
                square.table.1,
                square.table.2,
                town.finished.len(),
                town.unfinished.len(),
                match (town.farm.is_some(), town.farm_plots.len()) {
                    (false, 0) => String::new(),
                    (true, 0) => ", and its field".to_string(),
                    (_, n) => format!(", and its farm of {n} plots"),
                }
            ),
            Some(square.table),
            square_fields(&square),
        );
        // What's built stays: its ground is taken, it's counted and drawn, and it keeps its
        // number. Its steps are worked out from what stands there once its chunks are loaded.
        for (planned, number) in &town.finished {
            state.plots.push(Plot {
                number: *number,
                kind: planned.kind,
                style: planned.style,
                origin: planned.floor,
                steps: Vec::new(),
                scaffold: Vec::new(),
                claims: Claims::default(),
                finished: true,
                resume: Some(planned.front),
            });
        }
        state.resume_farm = town.farm.clone();
        state.resume_plots = town.farm_plots.clone();
        state.resume_room = town.farm_room.clone();
        for planned in town.unfinished {
            let number = state.plots.iter().map(|p| p.number).max().unwrap_or(0) + 1;
            let floor = planned.floor;
            chronicle::event_with(
                "building_resumed",
                format!("Picking up {:?} #{number} at {} {} {} facing {:?}", planned.kind, floor.0, floor.1, floor.2, planned.front),
                Some(floor),
                plot_fields(planned.kind, planned.style, number, floor, planned.front),
            );
            state.plots.push(Plot {
                number,
                kind: planned.kind,
                style: planned.style,
                origin: floor,
                steps: Vec::new(),
                scaffold: Vec::new(),
                claims: Claims::default(),
                finished: false,
                resume: Some(planned.front),
            });
        }
        // As many rings as the town had already grown to.
        let table = square.table;
        let outermost = state
            .plots
            .iter()
            .map(|p| {
                let half = p.style.size() / 2;
                let (dx, dz) = ((p.origin.0 + half - table.0).abs(), (p.origin.2 + half - table.2).abs());
                (dx.max(dz) + SITE_SPACING / 2) / SITE_SPACING
            })
            .max()
            .unwrap_or(0);
        state.extra_rings = (outermost - MIN_SITE_RINGS).max(0);
        state.tree_radius = state.tree_radius.max(state.site_rings() * SITE_SPACING + HOUSE_SIZE + TOWN_MARGIN);
    }

    pub fn set_spawn_protection(&self, radius: i32) {
        self.state.lock().unwrap().spawn_protection = radius;
    }

    pub fn set_world_spawn(&self, x: i32, z: i32) {
        self.state.lock().unwrap().world_spawn = Some((x, z));
    }

    /// A bot checks in with where it is and what it's doing, and learns its role, and whether
    /// it was told from the control panel to drop what it's doing for it.
    pub fn report(&self, bot: u32, name: &str, pos: (f64, f64, f64), activity: &'static str) -> (Role, bool) {
        let mut state = self.state.lock().unwrap();
        let status = state.bots.entry(bot).or_insert(BotStatus {
            name: name.to_string(),
            pos,
            role: Role::Lumberjack,
            since: Instant::now(),
            activity,
            food: 20,
            carrying: Vec::new(),
            pinned: false,
            reassigned: false,
            job: None,
            idle_reason: None,
        });
        status.pos = pos;
        status.activity = activity;
        (status.role, std::mem::take(&mut status.reassigned))
    }

    /// A bot tells the control panel how fed it is and what it carries.
    pub fn report_pockets(&self, bot: u32, food: u32, carrying: Vec<(&'static str, u32)>) {
        if let Some(status) = self.state.lock().unwrap().bots.get_mut(&bot) {
            status.food = food;
            status.carrying = carrying;
        }
    }

    // --- Control panel ---

    /// Puts a bot in a role and keeps it there, or with `None` hands it back to the planner.
    /// False if there's no such bot.
    pub fn pin_role(&self, bot: u32, role: Option<Role>) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(status) = state.bots.get_mut(&bot) else {
            return false;
        };
        status.pinned = role.is_some();
        if let Some(role) = role
            && role != status.role
        {
            log::info!("Bot {bot} is now a {} (was a {}), set from the control panel", role.name(), status.role.name());
            status.role = role;
            status.since = Instant::now();
            status.reassigned = true;
        }
        true
    }

    /// Sets how many bots a role should have, or with `None` leaves it to the planner.
    /// Lumberjacks can't be set: they are whoever is left over.
    pub fn set_quota(&self, role: Role, count: Option<usize>) -> bool {
        if role == Role::Lumberjack {
            return false;
        }
        let mut state = self.state.lock().unwrap();
        match count {
            Some(n) => state.quotas.insert(role, n),
            None => state.quotas.remove(&role),
        };
        true
    }

    /// Sets the order specialist roles are filled in. Roles left out go last, in the
    /// default order. False if the list names a lumberjack or a role twice.
    pub fn set_priority(&self, order: &[Role]) -> bool {
        let mut seen = Vec::new();
        for &role in order {
            if role == Role::Lumberjack || seen.contains(&role) {
                return false;
            }
            seen.push(role);
        }
        seen.extend(DEFAULT_PRIORITY.iter().filter(|r| !order.contains(r)));
        self.state.lock().unwrap().priority = seen;
        true
    }

    /// Everything the control panel shows, as JSON.
    pub fn snapshot(&self, world: &World) -> serde_json::Value {
        use serde_json::json;
        let state = self.state.lock().unwrap();
        let desired = desired_roles(&state);
        let pos = |p: Pos| json!([p.0, p.1, p.2]);
        let mut bots: Vec<_> = state.bots.iter().collect();
        bots.sort_by_key(|(id, _)| **id);
        let bots: Vec<_> = bots
            .into_iter()
            .map(|(id, b)| {
                json!({
                    "id": id,
                    "name": b.name,
                    "role": b.role.name(),
                    "pinned": b.pinned,
                    "activity": b.activity,
                    "pos": [b.pos.0, b.pos.1, b.pos.2],
                    "food": b.food,
                    "carrying": b.carrying,
                    "role_secs": b.since.elapsed().as_secs(),
                    "waiting_for": state.tool_requests.get(id).map(|t| t.label()),
                    "job": b.job,
                    "idle_reason": b.idle_reason,
                })
            })
            .collect();
        let roles: Vec<_> = Role::ALL
            .iter()
            .map(|&role| {
                json!({
                    "role": role.name(),
                    "count": state.role_count(role),
                    "desired": desired[&role],
                    "quota": state.quotas.get(&role),
                    "pinned": state.bots.values().filter(|b| b.pinned && b.role == role).count(),
                })
            })
            .collect();
        // Name, count and group: [name, count] first, so older readers of the pairs still work.
        let stock: Vec<_> = STOCK_ROWS.iter().map(|(group, name, m)| json!([name, state.stock(*m), group])).collect();
        let view = world.view();
        let busy = furnace_busy(&state, &view);
        let plots: Vec<_> = state
            .plots
            .iter()
            .map(|p| {
                let done = p.steps.iter().filter(|s| p.is_done(s, &view)).count();
                let (min, max) = p.steps.iter().fold(
                    ((p.origin.0, p.origin.2), (p.origin.0 + p.style.size() - 1, p.origin.2 + p.style.size() - 1)),
                    |((x0, z0), (x1, z1)), s| ((x0.min(s.pos.0), z0.min(s.pos.2)), (x1.max(s.pos.0), z1.max(s.pos.2))),
                );
                json!({
                    "number": p.number,
                    "kind": format!("{:?}", p.kind),
                    "origin": pos(p.origin),
                    "min": [min.0, min.1],
                    "max": [max.0, max.1],
                    "done": done,
                    "total": p.steps.len(),
                    "finished": p.finished,
                })
            })
            .collect();
        drop(view);
        let free_slots: usize = state.chests.values().map(|s| ColonyState::free_chest_slots(s)).sum();
        let (jobs, job_counts) = jobs_json(&state);
        let mut crafted: Vec<_> = state.crafted.iter().collect();
        crafted.sort();
        json!({
            "center": state.center.map(pos),
            "bots": bots,
            "roles": roles,
            "priority": state.priority().iter().map(|r| r.name()).collect::<Vec<_>>(),
            "stock": stock,
            "chests": state.chests.keys().copied().map(pos).collect::<Vec<_>>(),
            "free_slots": free_slots,
            "depots": state.depots.keys().copied().map(pos).collect::<Vec<_>>(),
            "square": state.square.map(|s| json!({"origin": pos(s.origin), "table": pos(s.table)})),
            "furnace": state.furnace.map(pos),
            "furnace_info": state.furnace_seen.map(|f| {
                let slot = |s: Stack| (!s.is_empty()).then(|| json!([Item::from_id(s.item).map_or("?", |i| i.registry_key), s.count]));
                json!({"input": slot(f.input), "fuel": slot(f.fuel), "output": slot(f.output), "seen_secs": f.at.elapsed().as_secs(), "busy": busy})
            }),
            "ores": state.ores.iter().take(400).map(|(p, ore)| json!([p.0, p.1, p.2, ore.name()])).collect::<Vec<_>>(),
            "quarry": state.quarry.as_ref().map(|q| q.steps.iter().copied().map(pos).collect::<Vec<_>>()),
            "quarry_info": state.quarry.as_ref().map(|q| json!({
                "blocks": q.steps.len(),
                "left": q.solid.iter().filter(|p| !q.off_limits.contains(p)).count(),
                "off_limits": q.off_limits.len(),
                "arms": q.arm_starts.len(),
                "arms_planned": QUARRY_SECTION * QUARRY_SECTIONS,
            })),
            "old_quarries": state.old_quarries.iter().take(OLD_QUARRY_COLUMNS_SHOWN).map(|&(x, z)| [x, z]).collect::<Vec<_>>(),
            "farm": state.farm.as_ref().map(|f| f.all_soil().map(pos).collect::<Vec<_>>()),
            "farm_plots": state.farm.as_ref().map(|f| f.plots.iter().copied().map(pos).collect::<Vec<_>>()),
            "farm_plots_wanted": farm::plots_wanted(state.peak_bots),
            "trees": state.trees.iter().take(400).copied().map(pos).collect::<Vec<_>>(),
            "plots": plots,
            "stats": {
                "houses_built": state.houses_built,
                "trees_felled": state.trees_felled,
                "blocks_mined": state.blocks_mined,
                "crops_harvested": state.crops_harvested,
            },
            "crafted": crafted,
            "jobs": jobs,
            "job_counts": job_counts,
            "events": chronicle::recent(),
        })
    }

    /// The minutely record of the town for the chronicle: what it has and has done, without
    /// the bots' roles or whereabouts.
    pub fn summary(&self, world: &World) -> serde_json::Value {
        use serde_json::json;
        let s = self.snapshot(world);
        let plots: Vec<_> = s["plots"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| json!({"number": p["number"], "kind": p["kind"], "done": p["done"], "total": p["total"], "finished": p["finished"]}))
            .collect();
        let food: Vec<u64> = s["bots"].as_array().into_iter().flatten().filter_map(|b| b["food"].as_u64()).collect();
        let mut ores_known = serde_json::Map::new();
        for ore in s["ores"].as_array().into_iter().flatten().filter_map(|o| o[3].as_str()) {
            let n = ores_known.get(ore).and_then(serde_json::Value::as_u64).unwrap_or(0);
            ores_known.insert(ore.to_string(), json!(n + 1));
        }
        json!({
            "message": format!("{} bots, {} buildings finished", food.len(), s["stats"]["houses_built"]),
            "bots": food.len(),
            "average_food": if food.is_empty() { 0.0 } else { food.iter().sum::<u64>() as f64 / food.len() as f64 },
            "center": s["center"],
            "stock": s["stock"],
            "chests": s["chests"].as_array().map_or(0, Vec::len),
            "free_slots": s["free_slots"],
            "depots": s["depots"].as_array().map_or(0, Vec::len),
            "stats": s["stats"],
            "crafted": s["crafted"],
            "plots": plots,
            "quarry": s["quarry_info"],
            "farm_blocks": s["farm"].as_array().map_or(0, Vec::len),
            "farm_plots": s["farm_plots"].as_array().map_or(0, Vec::len),
            "furnace": s["furnace"],
            "ores_known": ores_known,
        })
    }

    pub fn leave(&self, bot: u32) {
        let mut state = self.state.lock().unwrap();
        state.bots.remove(&bot);
        state.tree_claims.forget(bot);
        state.board.forget(bot);
        state.tool_requests.remove(&bot);
        state.ore_claims.forget(bot);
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

    /// Keeps `bot`'s claim on `tree` from timing out while it is still working on it.
    pub fn refresh_tree(&self, tree: Pos, bot: u32) {
        let mut state = self.state.lock().unwrap();
        if !state.tree_claims.taken(tree, bot) {
            state.tree_claims.claim(tree, bot);
        }
    }

    pub fn release_tree(&self, tree: Pos, felled: bool) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.release(tree);
        state.board.release(JobKind::Chop(tree).key());
        if felled {
            state.trees.retain(|known| *known != tree);
            state.trees_felled += 1;
        }
    }

    /// A bot couldn't get to or fell `tree`; after a few tries nobody else bothers.
    pub fn tree_failed(&self, tree: Pos) {
        let mut state = self.state.lock().unwrap();
        state.tree_claims.release(tree);
        state.board.fail(JobKind::Chop(tree).key());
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
        if state.retired_depots.contains(&chest) && slots.iter().all(|s| s.is_empty()) {
            state.retired_depots.retain(|p| *p != chest);
            state.depots.remove(&chest);
        }
    }

    pub fn stock(&self, material: Material) -> u32 {
        self.state.lock().unwrap().stock(material)
    }

    /// How many of `material` the stockpile holds, only of `wood` if that's given.
    pub fn stock_of(&self, material: Material, wood: Option<Wood>) -> u32 {
        self.state.lock().unwrap().stock_of(material, wood)
    }

    /// The stockpile chest with the most of `material`.
    pub fn chest_with(&self, material: Material) -> Option<Pos> {
        self.chest_with_wood(material, None)
    }

    /// The stockpile chest with the most of `material`, only of `wood` if that's given.
    pub fn chest_with_wood(&self, material: Material, wood: Option<Wood>) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state
            .chests
            .iter()
            .map(|(pos, slots)| {
                let count: u32 = slots
                    .iter()
                    .filter(|s| !s.is_empty() && material.matches_wood(s.item, wood))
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
                .filter(|(p, _)| !state.retired_depots.contains(p))
                .filter(|(_, slots)| ColonyState::free_chest_slots(slots) > CHEST_FULL)
                .map(|(p, _)| *p)
                .filter(|p| distance_sq(pos, *p) <= max_distance * max_distance)
                .min_by(|a, b| distance_sq(pos, *a).total_cmp(&distance_sq(pos, *b)))
        };
        near.or_else(|| self.chest_for_deposit(pos))
    }

    /// The drop-off chest holding the most, if it holds enough to be worth a trip. One nobody
    /// has looked in since it was placed counts as worth a look, as what's in it is unknown.
    #[cfg(test)]
    pub fn fullest_depot(&self) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state
            .depots
            .iter()
            .map(|(p, slots)| {
                let used = if slots.is_empty() { HAUL_MIN_SLOTS } else { slots.iter().filter(|s| !s.is_empty()).count() };
                (*p, used)
            })
            .filter(|&(_, used)| used >= HAUL_MIN_SLOTS)
            .max_by_key(|&(p, used)| (used, std::cmp::Reverse(p)))
            .map(|(p, _)| p)
    }

    /// Whether ore in the quarry's way is to be dug out with a lesser pickaxe: see
    /// `ColonyState::digs_through_ore`.
    pub fn digs_through_ore(&self) -> bool {
        self.state.lock().unwrap().digs_through_ore()
    }

    /// A bot needs a tool for its job and there is none in the stockpile.
    pub fn request_tool(&self, bot: u32, tool: Material) {
        self.state.lock().unwrap().tool_requests.insert(bot, tool);
    }

    pub fn tool_received(&self, bot: u32) {
        self.state.lock().unwrap().tool_requests.remove(&bot);
    }

    /// Drops a bot's request unless it is for `tool`, the one its current job uses (of any
    /// make: a miner may ask for a stone pickaxe for iron ore). A request made as a lumberjack
    /// would otherwise outlive the bot becoming a builder.
    pub fn sync_tool_request(&self, bot: u32, tool: Option<Material>) {
        let mut state = self.state.lock().unwrap();
        if state.tool_requests.get(&bot).is_some_and(|asked| asked.tool_kind() != tool) {
            state.tool_requests.remove(&bot);
        }
    }

    /// What the crafter should make for the town.
    #[cfg(test)]
    pub fn demand(&self, world: &World) -> Demand {
        let state = self.state.lock().unwrap();
        demand_of(&state, &world.view())
    }

    // --- Building ---

    /// What plot `number` still needs, for a builder to fetch.
    pub fn building_needs(&self, world: &World, number: u32) -> Vec<(Material, u32)> {
        let state = self.state.lock().unwrap();
        let view = world.view();
        let Some(plot) = state.plots.iter().find(|p| p.number == number && !p.finished) else {
            return Vec::new();
        };
        let mut needed: Vec<(Material, u32)> = Vec::new();
        for material in plot.pending(&view).iter().filter_map(Step::material) {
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
        carrying: impl Fn(Material, Option<Wood>) -> bool,
    ) -> Option<BuildJob> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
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
            let wood = state.wood_of(plot.number);
            let ready: Vec<Step> = plot
                .eligible(&view)
                .filter(|step| !plot.claims.taken(step.pos, bot))
                .filter(|step| {
                    let key = JobKind::Build(BuildJob { plot: plot.number, step: *step }).key();
                    !state.board.resting(key) && !state.board.given_up(key)
                })
                .filter(|step| match step.kind {
                    StepKind::Clear => true,
                    StepKind::Place(material, facing) => {
                        carrying(material, wood)
                            // Clear steps for this block come first.
                            && !plot.steps.iter().any(|other| {
                                other.pos == step.pos
                                    && other.kind == StepKind::Clear
                                    && !other.is_done(&view)
                            })
                            && step_support(&view, step.pos, material, facing).is_some()
                    }
                })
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

    /// Remembers the wood a plot is made of from a wooden block placed on it, if it hasn't been
    /// settled yet.
    pub fn note_wood(&self, plot: u32, item: u16) {
        if let Some(wood) = recipes::wood_of(item) {
            self.state.lock().unwrap().plot_wood.entry(plot).or_insert(wood);
        }
    }

    /// The wood the plot is made of, once settled.
    pub fn wood_of_plot(&self, plot: u32) -> Option<Wood> {
        self.state.lock().unwrap().wood_of(plot)
    }

    /// The wood the crafter should make `material` of: that of the first unfinished building
    /// still needing it (or, for planks, anything made of them), else the town's.
    pub fn wood_wanted(&self, world: &World, material: Material) -> Option<Wood> {
        let state = self.state.lock().unwrap();
        wood_wanted(&state, &world.view(), material).or_else(|| state.town_wood(None))
    }

    pub fn release_build(&self, job: BuildJob) {
        let mut state = self.state.lock().unwrap();
        if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
            plot.claims.release(job.step.pos);
        }
        state.board.release(JobKind::Build(job).key());
    }

    /// A building step couldn't be done: it rests before anyone tries it again, longer each
    /// time, so a block nobody can reach doesn't keep a builder walking back and forth.
    pub fn fail_build(&self, job: BuildJob) {
        let mut state = self.state.lock().unwrap();
        if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
            plot.claims.release(job.step.pos);
        }
        let strikes = state.board.fail(JobKind::Build(job).key());
        log::debug!("Building step {:?} failed ({strikes} in a row); it rests", job.step);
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
                p.pending(&view)
                    .iter()
                    .filter(|s| s.material().is_some())
                    .map(|s| s.pos)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether a building step still has to be done. A bot may hold on to one that no longer
    /// does: a plant to clear where someone has since placed the block that goes there.
    pub fn build_wanted(&self, world: &World, job: BuildJob) -> bool {
        let state = self.state.lock().unwrap();
        let view = world.view();
        state.plots.iter().find(|p| p.number == job.plot).is_some_and(|p| p.pending(&view).contains(&job.step))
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
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let view = world.view();
        let quarry = state.quarry.as_mut()?;
        let board = &state.board;
        // Work the top of the staircase first, a few blocks at a time.
        let ready: Vec<Pos> = quarry
            .steps
            .iter()
            .filter(|&&p| !quarry.off_limits.contains(&p) && !is_dug(view.block(p.0, p.1, p.2)))
            .take(4)
            // Only blocks with an open side: a miner digs what's in front of it, not through rock.
            .filter(|&&p| has_open_side(&view, p))
            .filter(|&&p| !quarry.claims.taken(p, bot) && !board.resting(JobKind::Mine(p).key()))
            .copied()
            .collect();
        let target = ready
            .into_iter()
            .min_by(|a, b| distance_sq(pos, *a).total_cmp(&distance_sq(pos, *b)))?;
        // Never dig beside water or lava. That block and what lies beyond it in the same
        // tunnel are left alone, and the quarry carries on elsewhere.
        if touches_liquid(&view, target) {
            chronicle::event("quarry_blocked", format!("Quarry hit water or lava at {target:?}; leaving that way alone"), Some(target));
            quarry.close_off(target);
            quarry.claims.release(target);
            return None;
        }
        quarry.claims.claim(target, bot);
        Some(target)
    }

    pub fn release_dig(&self, pos: Pos) {
        let mut state = self.state.lock().unwrap();
        if let Some(quarry) = &mut state.quarry {
            quarry.claims.release(pos);
        }
        state.board.release(JobKind::Mine(pos).key());
    }

    /// A quarry block couldn't be dug or reached: it rests before anyone tries it again.
    pub fn fail_dig(&self, pos: Pos) {
        let mut state = self.state.lock().unwrap();
        if let Some(quarry) = &mut state.quarry {
            quarry.claims.release(pos);
        }
        state.board.fail(JobKind::Mine(pos).key());
    }

    /// Lets go of an ore block, mined or not.
    pub fn release_ore(&self, pos: Pos, ore: Ore) {
        let mut state = self.state.lock().unwrap();
        state.ore_claims.release(pos);
        state.board.release(JobKind::MineOre(pos, ore).key());
    }

    /// An ore block couldn't be mined or reached: it rests before anyone tries it again.
    pub fn fail_ore(&self, pos: Pos, ore: Ore) {
        let mut state = self.state.lock().unwrap();
        state.ore_claims.release(pos);
        state.board.fail(JobKind::MineOre(pos, ore).key());
    }

    // --- Furnace ---

    /// The square's furnace, if one stands.
    pub fn furnace(&self) -> Option<Pos> {
        self.state.lock().unwrap().furnace
    }

    /// Remembers what a bot saw in the furnace: input, fuel and output.
    pub fn record_furnace(&self, pos: Pos, slots: &[Stack]) {
        let mut state = self.state.lock().unwrap();
        if state.furnace != Some(pos) || slots.len() < 3 {
            return;
        }
        state.furnace_seen = Some(FurnaceSeen {
            input: slots[0],
            fuel: slots[1],
            output: slots[2],
            at: Instant::now(),
        });
    }

    /// Why the furnace is no use to visit just now, if it isn't: still smelting what it holds.
    pub fn furnace_busy(&self, world: &World) -> Option<String> {
        let state = self.state.lock().unwrap();
        furnace_busy(&state, &world.view())
    }

    /// What the furnace held when last seen: its input and its fuel.
    pub fn furnace_holds(&self) -> Option<(Stack, Stack)> {
        self.state.lock().unwrap().furnace_seen.map(|f| (f.input, f.fuel))
    }

    // --- Farm ---

    /// Claims a farm job near `pos`: harvesting ripe wheat, planting if the bot has seeds, or
    /// tilling if it has a hoe and seeds to plant there straight after (bare farmland dries
    /// back to dirt, and tilling what can't be planted is wasted work), or levelling a new plot.
    /// The block `prefer`, like the one just tilled, goes first if it needs anything.
    pub fn claim_farm(
        &self,
        world: &World,
        bot: u32,
        pos: (f64, f64, f64),
        (has_hoe, has_seeds): (bool, bool),
        prefer: Option<Pos>,
    ) -> Option<FarmJob> {
        let mut state = self.state.lock().unwrap();
        let view = world.view();
        let farm = state.farm.as_mut()?;
        let job = farm
            .work(&view)
            .into_iter()
            .filter(|j| !farm.claims.taken(j.soil(), bot) && !farm.resting(j.soil()))
            .filter(|j| match j {
                FarmJob::Plant(_) => has_seeds,
                FarmJob::Till(_) => has_seeds && has_hoe,
                FarmJob::Harvest(_) | FarmJob::Shave(_) | FarmJob::DigHole(_) => true,
                // These take dirt or a bucket: they come from the board.
                _ => false,
            })
            .min_by_key(|job| (Some(job.soil()) != prefer, (distance_sq(pos, job.soil()) * 16.0) as i64))?;
        farm.claims.claim(job.soil(), bot);
        Some(job)
    }

    /// Claims the hole nearest `pos` that waits for water, for a bot with a full bucket.
    pub fn claim_pour(&self, world: &World, bot: u32, pos: (f64, f64, f64)) -> Option<FarmJob> {
        let mut state = self.state.lock().unwrap();
        let view = world.view();
        let farm = state.farm.as_mut()?;
        let job = farm
            .work(&view)
            .into_iter()
            .filter(|j| matches!(j, FarmJob::PlaceWater(_)))
            .filter(|j| !farm.claims.taken(j.soil(), bot) && !farm.resting(j.soil()))
            .min_by_key(|j| (distance_sq(pos, j.soil()) * 16.0) as i64)?;
        farm.claims.claim(job.soil(), bot);
        Some(job)
    }

    /// The farm's soil blocks within reach of someone working at `near`.
    pub fn farm_soil_near(&self, near: Pos) -> Vec<Pos> {
        const NEARBY: i32 = 8;
        let state = self.state.lock().unwrap();
        state.farm.as_ref().map_or_else(Vec::new, |f| {
            f.all_soil().filter(|s| (s.0 - near.0).abs().max((s.2 - near.2).abs()) <= NEARBY).collect()
        })
    }

    /// Whether the farm has plots, whose farmers each carry a bucket.
    pub fn farm_has_plots(&self) -> bool {
        self.state.lock().unwrap().farm.as_ref().is_some_and(|f| !f.plots.is_empty())
    }

    /// Whether farmers should hold on to dirt, to fill dips with.
    pub fn dirt_wanted(&self) -> bool {
        self.state.lock().unwrap().dirt_wanted
    }

    /// Whether the column at `x`, `z` is in spawn protection, where the server lets nobody
    /// but operators break or place blocks.
    pub fn is_protected(&self, x: i32, z: i32) -> bool {
        self.state.lock().unwrap().protects((x, z), (x, z))
    }

    pub fn release_farm(&self, job: FarmJob) {
        let mut state = self.state.lock().unwrap();
        if let Some(farm) = &mut state.farm {
            farm.claims.release(job.soil());
        }
        state.board.release(JobKind::Farm(job).key());
    }

    /// Gives up on a job that isn't working. The soil is left alone for a while, longer each time
    /// it fails again, so the bot moves on to other work instead of retrying at once.
    pub fn fail_farm(&self, job: FarmJob) {
        let mut state = self.state.lock().unwrap();
        state.board.fail(JobKind::Farm(job).key());
        if let Some(farm) = &mut state.farm {
            farm.claims.release(job.soil());
            let strikes = farm.trouble.get(&job.soil()).map_or(0, |&(n, _)| n) + 1;
            farm.trouble.insert(job.soil(), (strikes, Instant::now()));
        }
    }

    /// Notes that a job worked, so its soil starts with a clean slate.
    pub fn farm_worked(&self, job: FarmJob) {
        let mut state = self.state.lock().unwrap();
        state.board.succeed(JobKind::Farm(job).key());
        if let Some(farm) = &mut state.farm {
            farm.trouble.remove(&job.soil());
        }
    }

    pub fn farm_center(&self) -> Option<Pos> {
        let state = self.state.lock().unwrap();
        state.farm.as_ref().and_then(Farm::middle)
    }


    // --- Jobs ---

    /// The jobs `bot` would take as a `role`, best first.
    pub fn job_candidates(&self, bot: u32, role: Role, pos: (f64, f64, f64)) -> Vec<Job> {
        self.state.lock().unwrap().board.candidates(bot, role, pos)
    }

    /// Takes a job for `bot`, with the colony's own claim for world jobs. False if someone
    /// else has it.
    pub fn claim_job(&self, bot: u32, kind: &JobKind) -> bool {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let key = kind.key();
        if state.board.resting(key) || state.board.given_up(key) {
            return false;
        }
        let free = match *kind {
            JobKind::Chop(tree) => !state.tree_claims.taken(tree, bot),
            JobKind::Mine(p) => state.quarry.as_ref().is_some_and(|q| !q.claims.taken(p, bot)),
            JobKind::MineOre(p, _) => state.ores.contains_key(&p) && !state.ore_claims.taken(p, bot),
            JobKind::Farm(job) => state.farm.as_ref().is_some_and(|f| !f.claims.taken(job.soil(), bot)),
            JobKind::Build(job) => {
                state.plots.iter().any(|p| p.number == job.plot && !p.claims.taken(job.step.pos, bot))
            }
            _ => true,
        };
        if !free || !state.board.claim(key, bot) {
            return false;
        }
        match *kind {
            JobKind::Chop(tree) => state.tree_claims.claim(tree, bot),
            JobKind::Mine(p) => {
                if let Some(q) = &mut state.quarry {
                    q.claims.claim(p, bot);
                }
            }
            JobKind::MineOre(p, _) => state.ore_claims.claim(p, bot),
            JobKind::Farm(job) => {
                if let Some(f) = &mut state.farm {
                    f.claims.claim(job.soil(), bot);
                }
            }
            JobKind::Build(job) => {
                if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
                    plot.claims.claim(job.step.pos, bot);
                }
            }
            _ => {}
        }
        true
    }

    /// Whether `bot` still holds the job. World jobs end when their task lets go of the
    /// colony's claim, done or not; board jobs when the board drops them.
    pub fn holds_job(&self, bot: u32, kind: &JobKind) -> bool {
        let state = self.state.lock().unwrap();
        match *kind {
            JobKind::Chop(tree) => state.tree_claims.owner(tree) == Some(bot),
            JobKind::Mine(p) => state.quarry.as_ref().is_some_and(|q| q.claims.owner(p) == Some(bot)),
            JobKind::MineOre(p, _) => state.ore_claims.owner(p) == Some(bot),
            JobKind::Farm(job) => state.farm.as_ref().is_some_and(|f| f.claims.owner(job.soil()) == Some(bot)),
            JobKind::Build(job) => state
                .plots
                .iter()
                .any(|p| p.number == job.plot && p.claims.owner(job.step.pos) == Some(bot)),
            _ => state.board.holds(kind.key(), bot),
        }
    }

    /// Keeps `bot`'s claim on its job alive.
    pub fn refresh_job(&self, bot: u32, kind: &JobKind) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        state.board.refresh(kind.key(), bot);
        let refresh = |claims: &mut Claims, pos: Pos| {
            if claims.owner(pos) == Some(bot) {
                claims.claim(pos, bot);
            }
        };
        match *kind {
            JobKind::Chop(tree) => refresh(&mut state.tree_claims, tree),
            JobKind::Mine(p) => {
                if let Some(q) = &mut state.quarry {
                    refresh(&mut q.claims, p);
                }
            }
            JobKind::MineOre(p, _) => refresh(&mut state.ore_claims, p),
            JobKind::Farm(job) => {
                if let Some(f) = &mut state.farm {
                    refresh(&mut f.claims, job.soil());
                }
            }
            JobKind::Build(job) => {
                if let Some(plot) = state.plots.iter_mut().find(|p| p.number == job.plot) {
                    refresh(&mut plot.claims, job.step.pos);
                }
            }
            _ => {}
        }
    }

    /// `bot` is done with its job: `worked` or not. A failed job rests before it is offered
    /// again, and after repeated failures is left alone.
    pub fn end_job(&self, bot: u32, kind: &JobKind, worked: bool) {
        if !self.holds_job(bot, kind) && kind.is_world_job() {
            // The task already let go of it, with its own verdict.
            if !worked {
                self.state.lock().unwrap().board.fail(kind.key());
            }
            return;
        }
        match (*kind, worked) {
            (JobKind::Chop(tree), false) => self.tree_failed(tree),
            (JobKind::Chop(tree), true) => self.release_tree(tree, false),
            (JobKind::Mine(p), false) => self.fail_dig(p),
            (JobKind::Mine(p), true) => self.release_dig(p),
            (JobKind::MineOre(p, ore), false) => self.fail_ore(p, ore),
            (JobKind::MineOre(p, ore), true) => self.release_ore(p, ore),
            (JobKind::Farm(job), false) => self.fail_farm(job),
            (JobKind::Farm(job), true) => self.release_farm(job),
            (JobKind::Build(job), false) => self.fail_build(job),
            (JobKind::Build(job), true) => self.release_build(job),
            (_, true) => self.state.lock().unwrap().board.succeed(kind.key()),
            (_, false) => {
                let strikes = self.state.lock().unwrap().board.fail(kind.key());
                log::debug!("Job \"{}\" failed ({strikes} in a row); it rests", kind.describe());
            }
        }
    }

    /// Lets go of a job without counting it as failed, e.g. when the bot is reassigned.
    pub fn release_job(&self, bot: u32, kind: &JobKind) {
        if !self.holds_job(bot, kind) {
            return;
        }
        match *kind {
            JobKind::Chop(tree) => self.release_tree(tree, false),
            JobKind::Mine(p) => self.release_dig(p),
            JobKind::MineOre(p, ore) => self.release_ore(p, ore),
            JobKind::Farm(job) => self.release_farm(job),
            JobKind::Build(job) => self.release_build(job),
            _ => self.state.lock().unwrap().board.release(kind.key()),
        }
    }

    /// A bot tells the control panel its job, or why it has none.
    pub fn report_job(&self, bot: u32, job: Option<String>, idle_reason: Option<String>) {
        if let Some(status) = self.state.lock().unwrap().bots.get_mut(&bot) {
            status.job = job;
            status.idle_reason = idle_reason;
        }
    }

    /// Building blocks other bots are about to place, which nobody should stand in.
    pub fn place_reservations(&self, bot: u32) -> Vec<Pos> {
        let state = self.state.lock().unwrap();
        state
            .plots
            .iter()
            .filter(|p| !p.finished)
            .flat_map(|p| {
                p.steps
                    .iter()
                    .filter(|s| s.material().is_some())
                    .map(|s| s.pos)
                    .chain(p.scaffold.iter().copied())
                    .filter(|&pos| p.claims.owner(pos).is_some_and(|owner| owner != bot))
            })
            .collect()
    }

    // --- Dropped items ---

    /// Remembers that items fell at `pos`, out of reach of whoever broke the block.
    pub fn note_drop(&self, pos: Pos) {
        let mut state = self.state.lock().unwrap();
        if !state.drops.iter().any(|d| d.0 == pos) {
            state.drops.push((pos, Instant::now()));
        }
    }

    /// The nearest fresh drop within `range`, taken off the list for `bot` to go and fetch.
    pub fn claim_drop(&self, from: (f64, f64, f64), range: f64) -> Option<Pos> {
        let mut state = self.state.lock().unwrap();
        state.drops.retain(|d| d.1.elapsed() < DROP_LIFETIME);
        let index = (0..state.drops.len())
            .filter(|&i| distance_sq(from, state.drops[i].0) <= range * range)
            .min_by(|&a, &b| distance_sq(from, state.drops[a].0).total_cmp(&distance_sq(from, state.drops[b].0)))?;
        Some(state.drops.remove(index).0)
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
            let max_radius = MAX_TREE_RADIUS.max(state.site_rings() * SITE_SPACING + MAX_TREE_RADIUS - MIN_TREE_RADIUS);
            if state.trees.len() < lumberjacks * 2 && state.tree_radius < max_radius {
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
                        chronicle::event("stockpile_chest", format!("Stockpile chest placed at {} {} {}", site.0, site.1, site.2), Some(site));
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
                    chronicle::event("dropoff_chest", format!("Drop-off chest placed at {} {} {}", site.0, site.1, site.2), Some(site));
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
                    chronicle::event("storage_chest", format!("Storage chest placed at {} {} {}", site.0, site.1, site.2), Some(site));
                    state.chests.insert(site, Vec::new());
                } else if !is_chest && view.is_chunk_loaded(site.0, site.2) {
                    state.chests.remove(&site);
                }
            }

            for plot in &mut state.plots {
                let Some(front) = plot.resume else {
                    continue;
                };
                let (x, z) = (plot.origin.0, plot.origin.2);
                let far = (x + plot.style.size() - 1, z + plot.style.size() - 1);
                if view.is_chunk_loaded(x, z) && view.is_chunk_loaded(far.0, far.1) {
                    plot.steps = resumed_steps(&view, plot.kind, plot.style, plot.origin, front);
                    plot.scaffold = schematic::scaffold(plot.style, plot.kind, plot.origin, front);
                    plot.resume = None;
                    let done = plot.steps.iter().filter(|s| s.is_done(&view)).count();
                    log::info!("{:?} #{} picked up: {done} of {} steps already done", plot.kind, plot.number, plot.steps.len());
                    // Finished since it was last seen (by hand, say): nothing to do, nothing to announce.
                    // A building that was finished stays finished, whatever's been knocked off it.
                    plot.finished = plot.finished || plot.pending(&view).is_empty();
                }
            }

            let mut finished = Vec::new();
            for plot in &mut state.plots {
                plot.claims.expire();
                if !plot.finished && plot.resume.is_none() && plot.pending(&view).is_empty() {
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
                // A fence is planned anew each time the farm grows; only buildings count.
                if kind != Building::FarmFence {
                    state.houses_built += 1;
                }
                chronicle::event_with(
                    "building_finished",
                    format!("{kind:?} #{number} finished at {} {} {}: {built}", origin.0, origin.1, origin.2),
                    Some(origin),
                    serde_json::json!({"kind": format!("{kind:?}"), "number": number}),
                );
                if kind != Building::FarmFence {
                    state.announcements.push_back(format!("{kind:?} #{number} is finished!"));
                }
            }

            if let Some(quarry) = &mut state.quarry {
                quarry.claims.expire();
                if quarry.dug_out(&view) {
                    expand_quarry(&mut state, &view);
                }
            }
            state.ore_claims.expire();
            scan_for_ore(&mut state, &view);

            // The furnace, wherever around the table it was put down.
            if let Some(square) = state.square {
                let standing = furnace_sites(&square)
                    .into_iter()
                    .flat_map(|(x, y, z)| [(x, y, z), (x, y + 1, z), (x, y - 1, z)])
                    .find(|&p| block_id_at(&view, p) == Block::FURNACE.id);
                if standing.is_some() && state.furnace.is_none() {
                    let p = standing.unwrap_or_default();
                    chronicle::event("furnace_placed", format!("Furnace placed at {} {} {}", p.0, p.1, p.2), Some(p));
                }
                if standing.is_some() || view.is_chunk_loaded(square.table.0, square.table.2) {
                    if standing != state.furnace {
                        state.furnace_seen = None;
                    }
                    state.furnace = standing;
                }
            }
        }

        if state.square.is_some() && state.quarry.is_none() {
            if let Some((layout, arms)) = state.resume_quarry {
                let resumed = resume_quarry(&state, &world.view(), layout, arms);
                if let Some(quarry) = resumed {
                    let (x, z) = layout.start;
                    chronicle::event_with(
                        "quarry_resumed",
                        format!("Picking up the quarry at {x} {} {z} from an earlier run, with {} tunnels", layout.top, quarry.arm_starts.len() - 1),
                        Some((x, layout.top, z)),
                        serde_json::json!({"quarry": layout.fields(), "arms": arms}),
                    );
                    state.quarry = Some(quarry);
                    state.resume_quarry = None;
                }
            } else {
                lay_out_quarry(&mut state, world, center);
            }
        }
        if state.square.is_some() && state.farm.is_none() {
            if let Some((water, soil)) = state.resume_farm.clone() {
                let view = world.view();
                if view.is_chunk_loaded(water.0, water.2) {
                    let soil = if soil.is_empty() { farmland_around(&view, water) } else { soil };
                    drop(view);
                    state.resume_farm = None;
                    if soil.len() >= 4 {
                        chronicle::event_with(
                            "farm_resumed",
                            format!("Picking up the field of {} by the water at {} {} {}", soil.len(), water.0, water.1, water.2),
                            Some(water),
                            serde_json::json!({"soil": soil.iter().map(|p| [p.0, p.1, p.2]).collect::<Vec<_>>()}),
                        );
                        state.farm = Some(Farm::new(soil));
                    } else {
                        log::info!("The old field by {water:?} is gone; laying out a new one");
                    }
                }
            } else {
                lay_out_farm(&mut state, world);
            }
        }
        farm::tend(&mut state, &world.view());
        retire_old_depot_sites(&mut state);
        // Keep enough houses going that builders don't crowd one, once there is a stockpile.
        let builders = state.role_count(Role::Builder);
        let open = state.plots.iter().filter(|p| !p.finished).count();
        if !state.chests.is_empty() && open < 1 + builders / 3 {
            lay_out_building(&mut state, world, center);
        }

        assign_roles(&mut state);
        {
            let view = world.view();
            settle_woods(&mut state, &view);
            post_jobs(&mut state, &view);
        }

        if report {
            log_report(&state, world);
        }
    }
}

/// What the crafter should make for the town.
fn demand_of(state: &ColonyState, view: &WorldView) -> Demand {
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
    // The square's own chests come first: a drop-off chest is only worth a chest once the
    // stockpile has room to take what the haulers bring.
    let square_ready = state.square.is_none()
        || (!demand.chest && state.chests.len() >= SQUARE_CHESTS_FIRST.min(CHEST_SITES));
    demand.depot = state
        .depot_sites
        .iter()
        .find(|site| !state.depots.contains_key(site))
        .copied()
        .filter(|_| square_ready);

    // One tool per bot that asked, so three miners don't wait on a single pickaxe.
    for tool in state.tool_requests.values() {
        let asked = state.tool_requests.values().filter(|t| *t == tool).count() as u32;
        if state.stock(*tool) < asked && !demand.tools.contains(tool) {
            demand.tools.push(*tool);
        }
    }

    // By wood as well as material: oak stairs in the stockpile are no use to a birch house.
    let mut needed: Vec<(Material, Option<Wood>, u32)> = Vec::new();
    for plot in state.plots.iter().filter(|p| !p.finished) {
        let wood = state.wood_of(plot.number);
        for step in plot.pending(view) {
            if let Some(material) = step.material() {
                let wood = wood.filter(|_| material.is_wood());
                match needed.iter_mut().find(|(m, w, _)| *m == material && *w == wood) {
                    Some((_, _, n)) => *n += 1,
                    None => needed.push((material, wood, 1)),
                }
            }
        }
    }
    let mut building: Vec<(Material, u32)> = Vec::new();
    for (material, wood, n) in needed {
        let have = state.stock_of(material, wood);
        if n > have {
            match building.iter_mut().find(|(m, _)| *m == material) {
                Some((_, total)) => *total += n - have,
                None => building.push((material, n - have)),
            }
        }
    }
    demand.building = building;
    demand.bread = state.stock(Material::Wheat) >= 3 && state.stock(Material::Bread) < farm::bread_wanted(state);
    demand
}

/// The job board for the control panel: the jobs, held ones first, then open, blocked,
/// resting and failed; and how many there are in each state.
fn jobs_json(state: &ColonyState) -> (Vec<serde_json::Value>, serde_json::Value) {
    use crate::jobs::JobState;
    use serde_json::json;
    let board = &state.board;
    let order = [JobState::Claimed, JobState::Open, JobState::Blocked, JobState::Resting, JobState::Failed];
    let mut jobs: Vec<(usize, &Job, JobState)> = board
        .jobs()
        .iter()
        .map(|j| {
            let s = board.state(j);
            (order.iter().position(|o| *o == s).unwrap_or(0), j, s)
        })
        .collect();
    jobs.sort_by_key(|(rank, j, _)| (*rank, j.kind.work().name(), j.urgency, j.id));
    let mut counts = serde_json::Map::new();
    for s in order {
        counts.insert(s.name().into(), json!(jobs.iter().filter(|(_, _, js)| *js == s).count()));
    }
    counts.insert("total".into(), json!(jobs.len()));
    let list = jobs
        .into_iter()
        .take(300)
        .map(|(_, j, s)| {
            let failures = board.strikes(j.kind.key());
            let why = match s {
                JobState::Failed => Some(format!("failed {failures} times in a row; left alone for now")),
                JobState::Resting => Some(format!("failed {failures} times; resting before it's tried again")),
                _ => j.blocked.clone(),
            };
            json!({
                "id": j.id,
                "type": j.kind.work().name(),
                "what": j.kind.describe(),
                "priority": j.urgency,
                "pos": [j.pos.0, j.pos.1, j.pos.2],
                "claimed_by": j.claimed_by(),
                "state": s.name(),
                "failures": failures,
                "why": why,
            })
        })
        .collect();
    (list, serde_json::Value::Object(counts))
}

/// How many trees are on the board at once, at least; nearest the town first.
const TREE_JOBS: usize = 16;
/// Below this many logs in the stockpile, felling trees is urgent.
const LOW_LOGS: u32 = 32;

/// Whether any bot carries an item whose name `matches`, as last reported.
fn anyone_carries(state: &ColonyState, matches: impl Fn(&str) -> bool) -> bool {
    state.bots.values().any(|b| b.carrying.iter().any(|(name, _)| matches(name)))
}

/// How many of the item named `name` all bots carry between them, as last reported.
fn carried(state: &ColonyState, name: &str) -> u32 {
    state.bots.values().flat_map(|b| &b.carrying).filter(|(n, _)| *n == name).map(|&(_, count)| count).sum()
}

/// The planks a craft of `material` takes, roughly; for telling when the town has no wood.
fn planks_for(material: Material) -> u32 {
    match material {
        Material::WoodenStairs | Material::WoodenDoor => 6,
        Material::Chest => 8,
        Material::CraftingTable | Material::Fence => 4,
        Material::Planks => 1,
        Material::Axe | Material::Pickaxe | Material::Hoe | Material::Shovel => 5,
        // Just the sticks.
        Material::StonePickaxe | Material::IronPickaxe | Material::IronAxe | Material::IronHoe | Material::IronShovel | Material::Torch => 1,
        _ => 0,
    }
}

fn material_name(m: Material) -> String {
    m.label()
}

/// What a craft that isn't all wood waits for, if anything: coal for torches, cobblestone for
/// a stone pickaxe, ingots for iron goods. Only the stockpile counts, as that's where the
/// crafter fetches from.
fn craft_blocked(state: &ColonyState, material: Material) -> Option<String> {
    let ingots = |n: u32| {
        let have = state.stock(Material::IronIngot);
        (have < n).then(|| format!("needs {n} iron ingots: {have} in the stockpile; a smelt job is posted"))
    };
    match material {
        Material::Torch => (state.stock(Material::Coal) + state.stock(Material::Charcoal) == 0)
            .then(|| "needs coal or charcoal: none in the stockpile; mining coal or smelting charcoal".to_string()),
        Material::StonePickaxe => {
            (state.stock(Material::Cobblestone) < 3).then(|| "needs 3 cobblestone; waiting for the miners".to_string())
        }
        Material::IronPickaxe | Material::IronAxe | Material::Bucket => ingots(3),
        Material::IronHoe => ingots(2),
        Material::IronShovel => ingots(1),
        Material::IronDoor => ingots(6),
        _ => None,
    }
}

/// The wood of the first unfinished building that still needs `material`, or for planks,
/// anything made of them.
fn wood_wanted(state: &ColonyState, view: &WorldView, material: Material) -> Option<Wood> {
    let wanted = |m: Material| {
        m == material
            || (material == Material::Planks
                && matches!(m, Material::WoodenStairs | Material::WoodenDoor | Material::Fence))
    };
    state
        .plots
        .iter()
        .filter(|p| !p.finished && p.resume.is_none())
        .filter(|p| p.pending(view).iter().any(|s| s.material().is_some_and(wanted)))
        .find_map(|p| state.wood_of(p.number))
}

/// Settles what wood each unfinished building is made of. Once a wooden block is in, that
/// block's wood; before then the town's, which may still change with what the lumberjacks
/// bring, so a building isn't begun in a wood the town has run out of.
fn settle_woods(state: &mut ColonyState, view: &WorldView) {
    let mut settled: Vec<(u32, Option<Wood>)> = Vec::new();
    for plot in state.plots.iter().filter(|p| !p.finished && p.resume.is_none()) {
        let built_of = plot
            .steps
            .iter()
            .filter(|s| s.material().is_some_and(Material::is_wood) && s.is_done(view))
            .find_map(|s| recipes::wood_of_name(BlockStateId::new_or_air(view.block(s.pos.0, s.pos.1, s.pos.2)).to_block().name));
        let wood = built_of.or_else(|| state.town_wood(state.wood_of(plot.number)));
        settled.push((plot.number, wood));
    }
    for (number, wood) in settled {
        match wood {
            Some(wood) => state.plot_wood.insert(number, wood),
            None => state.plot_wood.remove(&number),
        };
    }
}

/// The woods unfinished buildings are short of: what they still need of them, in planks,
/// beyond what the town has.
fn woods_short(state: &ColonyState, view: &WorldView) -> Vec<Wood> {
    let woods = state.woods();
    let mut short = Vec::new();
    for plot in state.plots.iter().filter(|p| !p.finished && p.resume.is_none()) {
        let Some(wood) = state.wood_of(plot.number) else { continue };
        let need: u32 = plot
            .pending(view)
            .iter()
            .filter_map(Step::material)
            .map(|m| match m {
                Material::Log => 4,
                Material::Planks => 1,
                Material::WoodenStairs | Material::WoodenDoor | Material::Fence => 2,
                _ => 0,
            })
            .sum();
        let have = woods.iter().find(|(w, _)| *w == wood).map_or(0, |(_, n)| *n);
        if need > have && !short.contains(&wood) {
            short.push(wood);
        }
    }
    short
}

/// A job to post: kind, place, urgency, why it's blocked, and the colony's claim on it.
type Posting = (JobKind, Pos, u8, Option<String>, Option<u32>);

/// Posts every job the town needs done now, from its plans and its stockpile. Jobs whose
/// prerequisite is missing are posted blocked, with the reason, and the prerequisite is posted
/// too (a tool to craft, planks to make), so the panel shows what the town is waiting for.
fn post_jobs(state: &mut ColonyState, view: &WorldView) {
    let demand = demand_of(state, view);
    let home = state.square.map(|s| s.table).or(state.center).unwrap_or((0, 64, 0));
    let wood = state.stock(Material::Log) * 4 + state.stock(Material::Planks);
    // What's made of planks for a building is made of that building's wood.
    let craft_woods: Vec<(Material, Wood, u32)> = [Material::WoodenStairs, Material::WoodenDoor, Material::Fence, Material::Planks]
        .into_iter()
        .filter_map(|m| {
            let w = wood_wanted(state, view, m)?;
            Some((m, w, state.stock_of(Material::Log, Some(w)) * 4 + state.stock_of(Material::Planks, Some(w))))
        })
        .collect();
    let wood_blocked = |material: Material| {
        let need = planks_for(material);
        match craft_woods.iter().find(|(m, ..)| *m == material) {
            Some(&(_, w, have)) => (have < need)
                .then(|| format!("needs {need} {w} planks: no {w} logs or planks in the stockpile; waiting for lumberjacks")),
            None => (wood < need).then(|| format!("needs {need} planks: no logs or planks in the stockpile; waiting for lumberjacks")),
        }
    };
    // Each job: what, where, urgency, why it's blocked, and who holds it in the colony's claims.
    let mut posts: Vec<Posting> = Vec::new();

    // Stations: the square's table and chests, then the drop-off chests.
    if let Some(square) = state.square {
        if !state.table_placed {
            posts.push((JobKind::Station(square.table, Material::CraftingTable), square.table, 0, wood_blocked(Material::CraftingTable), None));
        } else if let Some(site) = square.chest_sites.into_iter().find(|site| !state.chests.contains_key(site))
            && (demand.chest || state.chests.is_empty())
        {
            posts.push((JobKind::Station(site, Material::Chest), site, 0, wood_blocked(Material::Chest), None));
        }
        if let Some(site) = demand.depot
            && !state.chests.is_empty()
            && state.table_placed
        {
            posts.push((JobKind::Station(site, Material::Chest), site, 1, wood_blocked(Material::Chest), None));
        }
    }

    // Crafting: tools bots asked for, what the buildings need, bread.
    let mut crafts: Vec<(Material, u32, u8)> = Vec::new();
    let mut want = |material: Material, n: u32, urgency: u8| match crafts.iter_mut().find(|c| c.0 == material) {
        Some(c) => {
            c.1 = c.1.max(n);
            c.2 = c.2.min(urgency);
        }
        None => crafts.push((material, n, urgency)),
    };
    for &tool in &demand.tools {
        let asked = state.tool_requests.values().filter(|t| **t == tool).count() as u32;
        want(tool, asked.saturating_sub(state.stock(tool)).max(1), 1);
    }
    let pickaxe_around = state.stock(Material::Pickaxe) > 0 || anyone_carries(state, |n| n.ends_with("_pickaxe"));
    let hoe_around = state.stock(Material::Hoe) > 0 || anyone_carries(state, |n| n.ends_with("_hoe"));
    // A quarry or field that nobody can work for want of a tool: make one.
    if state.quarry.is_some() && !pickaxe_around {
        want(Material::Pickaxe, 1, 1);
    }
    let craftable = [
        Material::WoodenStairs,
        Material::WoodenDoor,
        Material::Planks,
        Material::Fence,
        Material::CraftingTable,
        Material::Chest,
    ];
    for &(material, n) in &demand.building {
        if craftable.contains(&material) {
            want(material, n, 2);
        }
    }
    // Stairs, doors and fences are made of planks: with logs but few planks, make planks.
    let from_planks = demand
        .building
        .iter()
        .any(|(m, _)| matches!(m, Material::WoodenStairs | Material::WoodenDoor | Material::Fence));
    let planks_wood = wood_wanted(state, view, Material::Planks);
    if from_planks && state.stock_of(Material::Planks, planks_wood) < 6 && state.stock_of(Material::Log, planks_wood) > 0 {
        want(Material::Planks, 16, 2);
    }
    if demand.bread {
        want(Material::Bread, 4, 3);
    }

    // Metal. Once the town has seen iron, its miners get iron pickaxes. The ingots are smelted
    // from raw iron, which is mined from the ore the tunnels turn up, with coal or wood to burn.
    // Each missing link is posted too, saying what it waits for.
    let iron_seen = state.ores.values().any(|o| *o == Ore::Iron) || state.held(Ore::Iron.drop()) + state.held(Material::IronIngot) > 0;
    let miners = state.role_count(Role::Miner) as u32;
    let iron_picks = state.held(Material::IronPickaxe);
    let mut ingots_wanted = 0;
    // Farmers' buckets and miners' iron pickaxes take turns, the first bucket before any
    // pickaxe: without it the farm can't leave the shore.
    let buckets = state.held(Material::Bucket) + state.held(Material::WaterBucket);
    let bucket_short = buckets < farm::buckets_wanted(state);
    let pickaxe_short = iron_seen && miners > iron_picks;
    if bucket_short && (!pickaxe_short || buckets <= iron_picks) {
        want(Material::Bucket, 1, 2);
        ingots_wanted += 3;
    } else if pickaxe_short {
        let n = if bucket_short { 1 } else { (miners - iron_picks).min(2) };
        want(Material::IronPickaxe, n, 3);
        ingots_wanted += 3 * n;
    } else if state.stock(Material::IronIngot) >= 3 {
        // Iron to spare: an axe for the lumberjacks. It uses what's there and sends nobody
        // smelting.
        if state.held(Material::IronAxe) == 0 && state.role_count(Role::Lumberjack) > 0 {
            want(Material::IronAxe, 1, 3);
        }
    }
    let ingots_short = ingots_wanted.saturating_sub(state.stock(Material::IronIngot));

    // Torches for the tunnels and the doors, from coal, or charcoal when there's no coal.
    let torch_spots = torch_sites(state, view);
    let torches = state.held(Material::Torch);
    let torches_short = (torches as usize) < torch_spots.len();
    if torches_short {
        want(Material::Torch, 8, 3);
    }
    let coal = state.held(Material::Coal) + state.held(Material::Charcoal);
    let torch_coal_short = torches_short && coal == 0;
    let fuel = recipes::FUELS.iter().any(|&f| state.stock(f) > 0) || state.furnace_seen.is_some_and(|f| !f.fuel.is_empty());

    let mut smelts: Vec<(Material, u32)> = Vec::new();
    if ingots_short > 0 {
        smelts.push((Material::IronIngot, ingots_short));
    }
    if torch_coal_short && state.stock(Material::Log) > 0 {
        smelts.push((Material::Charcoal, 2));
    }
    // The ore the town is short of is mined first: iron for the ingots, coal for fuel and torches.
    let mut wanted_ores: Vec<Ore> = Vec::new();
    if ingots_short > state.held(Ore::Iron.drop()) {
        wanted_ores.push(Ore::Iron);
    }
    if !fuel || torch_coal_short {
        wanted_ores.push(Ore::Coal);
    }
    let furnace_at = state.furnace;
    let iron_showing = state.ores.values().any(|o| *o == Ore::Iron);
    for &(output, n) in &smelts {
        let Some(input) = recipes::smelt_input(output) else {
            continue;
        };
        let blocked = if furnace_at.is_none() {
            Some("no furnace at the square; a job to put one down is posted".to_string())
        } else if state.held(input) == 0 {
            Some(match output {
                Material::IronIngot if iron_showing => "no raw iron in the stockpile; mining the iron ore the quarry found".to_string(),
                Material::IronIngot => "no raw iron, and no iron ore showing in the quarry yet".to_string(),
                _ => "no logs to burn into charcoal; waiting for the lumberjacks".to_string(),
            })
        } else if !fuel {
            Some("no fuel (coal, charcoal, planks or logs) in the stockpile; mining coal and felling trees".to_string())
        } else {
            furnace_busy(state, view)
        };
        posts.push((JobKind::Smelt(output, n), furnace_at.unwrap_or(home), 2, blocked, None));
    }
    // A furnace at the square, once there's something to smelt.
    let raw_ore = [Material::RawIron, Material::RawCopper, Material::RawGold].iter().any(|&m| state.stock(m) > 0);
    if furnace_at.is_none()
        && state.table_placed
        && (!smelts.is_empty() || raw_ore)
        && let Some(square) = state.square
        && let Some(site) = furnace_site(view, state, &square)
    {
        let cobble = state.stock(Material::Cobblestone);
        let blocked = (cobble < 8).then(|| format!("needs 8 cobblestone: {cobble} in the stockpile; waiting for the miners"));
        posts.push((JobKind::Station(site, Material::Furnace), site, 1, blocked, None));
    }

    // Ore showing in or beside the tunnels, the kinds the town is short of and the nearest
    // first. Never ore beside water or lava, by the quarry's own rule: mining it lets them in.
    let quarry_top = state.quarry.as_ref().map_or(home, |q| (q.layout.start.0, q.layout.top, q.layout.start.1));
    let mut ores: Vec<(u8, i64, Pos, Ore)> = state
        .ores
        .iter()
        .filter(|(p, _)| SIDES.iter().any(|d| is_dug(view.block(p.0 + d.0, p.1 + d.1, p.2 + d.2))))
        .filter(|(p, _)| !touches_liquid(view, **p))
        .map(|(&p, &ore)| {
            let urgency = if wanted_ores.contains(&ore) { 1 } else { 3 };
            let (dx, dy, dz) = (p.0 - quarry_top.0, p.1 - quarry_top.1, p.2 - quarry_top.2);
            (urgency, i64::from(dx * dx + dy * dy + dz * dz), p, ore)
        })
        .collect();
    ores.sort_by_key(|&(urgency, distance, p, _)| (urgency, distance, p));
    for (urgency, _, p, ore) in ores.into_iter().take(ORE_JOBS) {
        let pickaxe = ore.pickaxe();
        let blocked = (state.held(pickaxe) == 0).then(|| {
            if pickaxe == Material::StonePickaxe {
                want(pickaxe, 1, 2);
            }
            let craft = if pickaxe == Material::IronPickaxe { "" } else { "; a craft job is posted" };
            format!("needs a {}: none in the stockpile{craft}", material_name(pickaxe))
        });
        posts.push((JobKind::MineOre(p, ore), p, urgency, blocked, state.ore_claims.owner(p)));
    }

    // Torches, a few at a time.
    for &(site, work) in torch_spots.iter().take(TORCH_JOBS) {
        let blocked = (torches == 0).then(|| "no torches in the stockpile; a craft job is posted".to_string());
        posts.push((JobKind::Torch(site, work), site, 3, blocked, None));
    }

    // Building: every step of an unfinished building that can be worked on now.
    let mut short: Vec<Material> = Vec::new();
    for plot in state.plots.iter().filter(|p| !p.finished && p.resume.is_none()) {
        let plot_wood = state.wood_of(plot.number);
        for step in plot.eligible(view) {
            let blocked = match step.kind {
                StepKind::Clear => None,
                StepKind::Place(material, facing) => {
                    let clear_first = plot
                        .steps
                        .iter()
                        .any(|o| o.pos == step.pos && o.kind == StepKind::Clear && !o.is_done(view));
                    if clear_first || step_support(view, step.pos, material, facing).is_none() {
                        continue;
                    }
                    (state.stock_of(material, plot_wood) == 0).then(|| {
                        if !short.contains(&material) {
                            short.push(material);
                        }
                        let source = match material {
                            Material::Cobblestone => "waiting for the miners",
                            Material::Log => "waiting for the lumberjacks",
                            _ => "a craft job is posted",
                        };
                        let wood = plot_wood.filter(|_| material.is_wood()).map_or(String::new(), |w| format!("{w} "));
                        format!("no {wood}{} in the stockpile; {source}", material_name(material))
                    })
                }
            };
            let job = BuildJob { plot: plot.number, step };
            posts.push((JobKind::Build(job), step.pos, 2, blocked, plot.claims.owner(step.pos)));
        }
    }

    // The quarry: the next few blocks of the staircase or tunnels, as `claim_dig` hands out.
    let stone_pickaxe_around = state.stone_pickaxes_at_hand() > 0;
    let digs_through_ore = state.digs_through_ore();
    if let Some(quarry) = &mut state.quarry {
        let next: Vec<Pos> = quarry
            .steps
            .iter()
            .filter(|&&p| !quarry.off_limits.contains(&p) && !is_dug(view.block(p.0, p.1, p.2)))
            .take(4)
            .copied()
            .collect();
        for p in next {
            if touches_liquid(view, p) {
                chronicle::event("quarry_blocked", format!("Quarry hit water or lava at {p:?}; leaving that way alone"), Some(p));
                quarry.close_off(p);
                quarry.claims.release(p);
                continue;
            }
            // Iron or copper ore in the way takes a stone pickaxe to keep. (Ore that needs iron
            // is dug through with whatever there is, rather than stop the quarry for it.)
            let stone_needed = recipes::pickaxe_for(view.block(p.0, p.1, p.2)) == Some(Material::StonePickaxe);
            let blocked = if !pickaxe_around {
                Some("needs a pickaxe: none in the stockpile; a craft job is posted".to_string())
            } else if stone_needed && !stone_pickaxe_around && !digs_through_ore {
                want(Material::StonePickaxe, 1, 1);
                Some("ore in the way needs a stone pickaxe: none in the stockpile; a craft job is posted".to_string())
            } else {
                None
            };
            posts.push((JobKind::Mine(p), p, 2, blocked, quarry.claims.owner(p)));
        }
    }

    // The farm: what each block of it needs next.
    let farm = farm::post(state, view, hoe_around);
    posts.extend(farm.jobs);
    if farm.hoe {
        want(Material::Hoe, 1, 1);
    }

    // However many bots asked, no more stone pickaxes than there are blocks that need one,
    // less those already to hand.
    let stone_work = posts
        .iter()
        .filter(|(kind, ..)| match *kind {
            JobKind::Mine(p) => recipes::pickaxe_for(view.block(p.0, p.1, p.2)) == Some(Material::StonePickaxe),
            JobKind::MineOre(_, ore) => ore.pickaxe() == Material::StonePickaxe,
            _ => false,
        })
        .count() as u32;
    let at_hand = state.stone_pickaxes_at_hand();
    crafts.retain_mut(|(material, n, _)| {
        if *material == Material::StonePickaxe {
            *n = (*n).min(stone_work).saturating_sub(at_hand);
        }
        *n > 0
    });

    for (material, n, urgency) in crafts {
        let blocked = if material == Material::Bread {
            None
        } else {
            craft_blocked(state, material).or_else(|| wood_blocked(material))
        };
        posts.push((JobKind::Craft(material, n), home, urgency, blocked, None));
    }

    // Trees, nearest the town first. Urgent while the stockpile is short of wood.
    let short_of_wood = state.stock(Material::Log) < LOW_LOGS || short.contains(&Material::Log) || wood < 6;
    let mut trees: Vec<Pos> = state.trees.clone();
    let from = (f64::from(home.0) + 0.5, f64::from(home.1), f64::from(home.2) + 0.5);
    // Trees of a wood a building is short of come first, and are urgent.
    let woods_short = woods_short(state, view);
    let wanted = |tree: &Pos| {
        let name = BlockStateId::new_or_air(view.block(tree.0, tree.1, tree.2)).to_block().name;
        recipes::wood_of_name(name).is_some_and(|w| woods_short.contains(&w))
    };
    trees.sort_by(|a, b| (!wanted(a)).cmp(&!wanted(b)).then(tree_distance(from, *a).total_cmp(&tree_distance(from, *b))));
    let wanted_trees = TREE_JOBS.max(state.bots.len() * 2);
    // Trees being felled stay on the board whatever their distance.
    let claimed: Vec<Pos> = state.trees.iter().copied().filter(|t| state.tree_claims.owner(*t).is_some()).collect();
    for tree in trees.into_iter().take(wanted_trees).chain(claimed).collect::<HashSet<Pos>>() {
        let urgency = if short_of_wood || wanted(&tree) { 1 } else { 2 };
        posts.push((JobKind::Chop(tree), tree, urgency, None, state.tree_claims.owner(tree)));
    }

    // Hauling: drop-off chests with enough in them to be worth the trip.
    if !state.chests.is_empty() {
        for (&depot, slots) in &state.depots {
            let used = if slots.is_empty() { HAUL_MIN_SLOTS } else { slots.iter().filter(|s| !s.is_empty()).count() };
            // Wheat is worth the trip on its own: bread is baked only from the stockpile's.
            let wheat: u32 = slots.iter().filter(|s| Material::Wheat.matches(s.item)).map(|s| u32::from(s.count)).sum();
            if used >= HAUL_MIN_SLOTS || wheat >= 3 {
                // Fuller chests first.
                let urgency = if ColonyState::free_chest_slots(slots) <= CHEST_FULL { 1 } else { 2 };
                posts.push((JobKind::Haul(depot), depot, urgency, None, None));
            }
        }
    }

    state.board.begin_posting();
    for (kind, pos, urgency, blocked, owner) in posts {
        state.board.post(kind, pos, urgency, blocked, owner);
    }
    state.board.finish_posting();
}

/// Every new quarry and farm adds a drop-off site, and the old ones linger. Only the newest
/// few are kept (the quarry's and the farm's); an older site that already has a chest is
/// retired, to be emptied by the haulers, and one without is forgotten.
fn retire_old_depot_sites(state: &mut ColonyState) {
    let grid = state.farm.as_ref().is_some_and(|f| !f.plots.is_empty()) || !state.resume_plots.is_empty();
    while state.depot_sites.len() > MAX_DEPOT_SITES + usize::from(grid) {
        let old = state.depot_sites.remove(0);
        if state.depots.contains_key(&old) {
            state.retired_depots.push(old);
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
        // One a plot, but no more than one bot in five.
        let plots = state.farm.as_ref().map_or(0, |f| f.plots.len());
        (n / 10).max(plots.min(n / 5)).max(1)
    } else {
        0
    };
    let haulers = if n >= 8 && !state.depots.is_empty() { n / 8 } else { 0 };
    desired.insert(Role::Crafter, crafters);
    desired.insert(Role::Builder, builders);
    desired.insert(Role::Miner, miners);
    desired.insert(Role::Farmer, farmers);
    desired.insert(Role::Hauler, haulers);
    desired.extend(state.quotas.iter().map(|(&r, &c)| (r, c)));
    // More asked for than there are bots: the last roles in the priority order go short.
    let mut spare = n;
    for role in state.priority() {
        let count = desired.get_mut(&role).unwrap();
        *count = (*count).min(spare);
        spare -= *count;
    }
    desired.insert(Role::Lumberjack, spare);
    desired
}

/// Moves bots from jobs with too many hands to jobs with too few.
fn assign_roles(state: &mut ColonyState) {
    let desired = desired_roles(state);
    // Fill jobs in priority order, the most needed first.
    let mut order = state.priority();
    order.push(Role::Lumberjack);
    for role in order {
        while state.role_count(role) < desired[&role] {
            let candidate = state
                .bots
                .iter()
                .filter(|(_, b)| b.role != role && !b.pinned)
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
            let done = p.steps.iter().filter(|s| p.is_done(s, &view)).count();
            format!("#{} {}/{}", p.number, done, p.steps.len())
        })
        .collect();
    // Let go of the world before asking it anything else: a second read on this thread waits
    // behind any chunk update queued meanwhile, which waits for this read, and all bots freeze.
    drop(view);
    let stock: Vec<String> = [
        ("logs", Material::Log),
        ("planks", Material::Planks),
        ("stairs", Material::WoodenStairs),
        ("cobble", Material::Cobblestone),
        ("wheat", Material::Wheat),
        ("bread", Material::Bread),
        ("coal", Material::Coal),
        ("raw iron", Material::RawIron),
        ("iron ingots", Material::IronIngot),
        ("torches", Material::Torch),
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
    let jobs = &state.board;
    let count = |s: crate::jobs::JobState| jobs.jobs().iter().filter(|j| jobs.state(j) == s).count();
    let job_summary = format!(
        "jobs: {} held, {} open, {} blocked, {} resting, {} failed",
        count(crate::jobs::JobState::Claimed),
        count(crate::jobs::JobState::Open),
        count(crate::jobs::JobState::Blocked),
        count(crate::jobs::JobState::Resting),
        count(crate::jobs::JobState::Failed)
    );
    log::info!(
        "Colony: {} bots ({}); {job_summary}; stockpile {} chests, {} free slots [{}]; {} trees felled, {} blocks mined, {} crops harvested, crafted [{}]; {} houses built{}; {} chunks cached",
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
    let rings = state.site_rings();
    SITES
        .iter()
        .filter(|&&(gx, gz)| gx.abs().max(gz.abs()) <= rings)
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
                // A little way from the farm, and off the places it may still grow into.
                && !state.crowds_farm(origin, far)
                // A block clear all round, which a town begun on an earlier, tighter layout
                // of sites needs to keep a path between old buildings and new.
                && !(0..HOUSE_SIZE).any(|dx| {
                    (0..HOUSE_SIZE).any(|dz| {
                        let (x, z) = (origin.0 + dx, origin.1 + dz);
                        state.is_taken(x, z, 1)
                    })
                })
        })
        .collect()
}

/// Where on its site the square's table stands, and its four chests: the table in the middle,
/// the chests on the grid's inner corners round it.
const SQUARE_TABLE: (usize, usize) = (HOUSE_SIZE as usize / 2, HOUSE_SIZE as usize / 2);
const SQUARE_CHESTS: [(usize, usize); 4] = {
    let (near, far) = (SQUARE_TABLE.0 - 2, SQUARE_TABLE.0 + 2);
    [(near, near), (far, near), (near, far), (far, far)]
};

/// Whether the table and the four chests of a square on these ground heights stand level.
fn square_is_flat(heights: &[Vec<i32>]) -> bool {
    let table = heights[SQUARE_TABLE.0][SQUARE_TABLE.1];
    SQUARE_CHESTS.iter().all(|&(dx, dz)| heights[dx][dz] == table)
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
            origin: (origin.0, heights[SQUARE_TABLE.0][SQUARE_TABLE.1] + 1, origin.1),
            table: at(SQUARE_TABLE.0 as i32, SQUARE_TABLE.1 as i32),
            chest_sites: SQUARE_CHESTS.map(|(dx, dz)| at(dx as i32, dz as i32)),
        };
        chronicle::event_with(
            "town_square",
            format!("Town square at {} {} {}", square.table.0, square.table.1, square.table.2),
            Some(square.table),
            square_fields(&square),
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
    // Whether every site that didn't fit was looked at properly: one whose ground isn't
    // loaded says nothing about the town being full.
    let mut all_seen = true;
    for ((gx, gz), origin) in free_sites(state, center) {
        let front = facing_towards((gx, gz), origin, square);
        let far = (origin.0 + HOUSE_SIZE - 1, origin.1 + HOUSE_SIZE - 1);
        all_seen &= view.is_chunk_loaded(origin.0, origin.1) && view.is_chunk_loaded(far.0, far.1);
        match blueprint(&view, origin, center.1, front, kind) {
            Some((floor, steps)) => {
                let number = state.plots.len() as u32 + 1;
                chronicle::event_with(
                    "building_laid_out",
                    format!(
                        "Laying out {kind:?} #{number} at {} {} {} facing {front:?} ({} blocks)",
                        floor.0,
                        floor.1,
                        floor.2,
                        steps.len()
                    ),
                    Some(floor),
                    plot_fields(kind, Style::Grid, number, floor, front),
                );
                state.plots.push(Plot {
                    number,
                    kind,
                    style: Style::Grid,
                    origin: floor,
                    steps,
                    scaffold: schematic::scaffold(Style::Grid, kind, floor, front),
                    claims: Claims::default(),
                    finished: false,
                    resume: None,
                });
                return;
            }
            None => {
                state.rejected_sites.insert(origin, Instant::now());
            }
        }
    }
    if all_seen {
        grow_town(state, center);
    }
}

/// Adds a ring of building sites round the town, which has no room left in the ones it has,
/// and sends the lumberjacks' search out past it.
fn grow_town(state: &mut ColonyState, center: Pos) {
    if state.site_rings() >= MAX_SITE_RINGS || state.last_growth.is_some_and(|at| at.elapsed() < SITE_GROWTH_PAUSE) {
        return;
    }
    state.extra_rings += 1;
    state.last_growth = Some(Instant::now());
    let rings = state.site_rings();
    let reach = rings * SITE_SPACING;
    // Trees are looked for out past the houses, as far beyond as the town started out with.
    state.tree_radius = state.tree_radius.max(reach + HOUSE_SIZE + TOWN_MARGIN);
    chronicle::event(
        "town_grows",
        format!("No room left for buildings: the town grows to {rings} rings of sites, {reach} blocks out"),
        Some(center),
    );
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
        // Not so deep that the bottom nears lava.
        let depth = QUARRY_STEPS.min(top - QUARRY_MIN_FLOOR);
        if depth < 6 {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        }
        let layout = QuarryLayout { start, top, dir: (dx, dz), side, depth };
        let steps = layout.staircase();
        let solid: Vec<Pos> = steps
            .iter()
            .copied()
            .filter(|p| !is_open(view.block(p.0, p.1, p.2)))
            .collect();
        // A staircase mostly through air or water is no quarry.
        if solid.len() < steps.len() / 3 || solid.iter().any(|&p| touches_liquid(&view, p)) {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        }
        let far = steps.last().copied().unwrap_or((start.0, top, start.1));
        if state.protects((start.0.min(far.0), start.1.min(far.2)), (start.0.max(far.0), start.1.max(far.2))) {
            state.rejected_sites.insert(origin, Instant::now());
            continue;
        }
        chronicle::event_with(
            "quarry_opened",
            format!("Opening a quarry at {} {} {} heading {:?}", start.0, top, start.1, (dx, dz)),
            Some((start.0, top, start.1)),
            serde_json::json!({"quarry": layout.fields()}),
        );
        // A chest behind the top of the staircase, for the miners to drop their stone in.
        let behind = [(-dx * 2, -dz * 2), (side.0 * 3, side.1 * 3), (-side.0 * 2, -side.1 * 2)]
            .into_iter()
            .map(|(ox, oz)| (start.0 + ox, start.1 + oz));
        let in_dig = |x: i32, z: i32| steps.iter().any(|s| s.0 == x && s.2 == z);
        let site = behind
            .filter(|&(x, z)| !in_dig(x, z))
            .find_map(|(x, z)| depot_site(&view, state, x, z, top, center.1))
            .or_else(|| find_depot_site(&view, state, (start.0, top, start.1), center.1, |x, z| {
                // Nor where the gallery will run on from the staircase.
                let along = (x - start.0) * dx + (z - start.1) * dz;
                let across = (x - start.0) * side.0 + (z - start.1) * side.1;
                in_dig(x, z) || (along >= 0 && (-1..=2).contains(&across))
            }));
        if let Some(site) = site {
            state.depot_sites.push(site);
        }
        state.quarry = Some(Quarry {
            steps,
            solid,
            claims: Claims::default(),
            layout,
            off_limits: HashSet::new(),
            arm_starts: vec![0],
            next_arm: 0,
            spine_len: 0,
            stopped: None,
        });
        return;
    }
}

/// Grows a dug-out quarry sideways instead of abandoning it. From the bottom of the staircase a
/// gallery runs on, with side tunnels branching off it and pillars left between them, all three
/// blocks high so bots can walk. Only when no tunnel can be laid out is the quarry given up.
fn expand_quarry(state: &mut ColonyState, view: &WorldView) {
    let Some(mut quarry) = state.quarry.take() else {
        return;
    };
    let layout = quarry.layout;
    let usable = quarry.usable_depth();
    if usable >= 3 {
        // Level with the last usable step, so the way back up is the staircase itself.
        let floor = layout.top - (usable - 1);
        while quarry.next_arm < QUARRY_SECTION * QUARRY_SECTIONS {
            let arm = quarry.next_arm;
            quarry.next_arm += 1;
            let (length, cells) = quarry_arm_cells(state, view, &mut quarry, usable, floor, arm);
            // Short stubs aren't worth the trouble.
            if length < 3 {
                continue;
            }
            let start = quarry.steps.len();
            let mut added = Vec::new();
            for &(x, z) in &cells {
                for h in (0..QUARRY_HEADROOM).rev() {
                    added.push((x, floor + h, z));
                }
            }
            let solid: Vec<Pos> = added
                .iter()
                .copied()
                .filter(|p| !is_open(view.block(p.0, p.1, p.2)))
                .collect();
            if solid.len() < added.len() / 3 {
                continue;
            }
            chronicle::event_with(
                "quarry_extended",
                format!("Quarry dug out; extending it with tunnel {arm} ({length} long) at height {floor}"),
                cells.first().map(|&(x, z)| (x, floor, z)),
                serde_json::json!({"arms": quarry.next_arm, "length": length}),
            );
            quarry.arm_starts.push(start);
            quarry.steps.extend(added);
            quarry.solid.extend(solid);
            state.quarry = Some(quarry);
            return;
        }
    }
    let why = quarry
        .stopped
        .clone()
        .unwrap_or_else(|| "the staircase is cut short by water or lava".to_string());
    let (x, z) = quarry.layout.start;
    chronicle::event_with(
        "quarry_retired",
        format!(
            "Quarry at {x} {} {z} shut down: {why}; all {} tunnels dug, {} blocks in all. Starting another",
            quarry.layout.top,
            quarry.arm_starts.len(),
            quarry.steps.len()
        ),
        Some((x, quarry.layout.top, z)),
        serde_json::json!({
            "quarry": quarry.layout.fields(),
            "arms": quarry.next_arm,
            "reach": quarry.spine_len,
            "why": why,
            "status": "shut down",
        }),
    );
    state.old_quarries.extend(quarry.steps.iter().map(|p| (p.0, p.2)));
}

/// The columns (two wide, in digging order) of tunnel `arm`: arm 0 is the gallery that carries on
/// from the staircase, then come the side tunnels, alternating from either side of it.
fn quarry_arm_columns(quarry: &Quarry, usable: i32, arm: i32) -> Vec<[(i32, i32); 2]> {
    let layout = quarry.layout;
    // The gallery starts on the column after the last usable step.
    let origin = usable;
    if arm == 0 {
        return (0..QUARRY_SPINE)
            .map(|d| [layout.column(origin + d, 0), layout.column(origin + d, 1)])
            .collect();
    }
    let (section, k) = (arm / QUARRY_SECTION, arm % QUARRY_SECTION);
    if k == 0 {
        // The gallery carries on only if the last section of it got all the way.
        if quarry.spine_len < section * QUARRY_SPINE {
            return Vec::new();
        }
        let from = origin + section * QUARRY_SPINE;
        return (0..QUARRY_SPINE)
            .map(|d| [layout.column(from + d, 0), layout.column(from + d, 1)])
            .collect();
    }
    let branch = (k - 1) / 2;
    let along = origin + section * QUARRY_SPINE + 2 + branch * QUARRY_BRANCH_SPACING;
    // The branch hangs off the gallery, so the gallery must reach it.
    if along + 1 >= origin + quarry.spine_len {
        return Vec::new();
    }
    let positive = (k - 1) % 2 == 0;
    (1..=QUARRY_BRANCH_LEN)
        .map(|j| {
            let lane = if positive { 1 + j } else { -j };
            [layout.column(along, lane), layout.column(along + 1, lane)]
        })
        .collect()
}

/// Lays out tunnel `arm` of the quarry as far as it can go: its length in columns and the
/// columns. A gallery section also records how far the gallery now reaches.
fn quarry_arm_cells(
    state: &ColonyState,
    view: &WorldView,
    quarry: &mut Quarry,
    usable: i32,
    floor: i32,
    arm: i32,
) -> (i32, Vec<(i32, i32)>) {
    let columns = quarry_arm_columns(quarry, usable, arm);
    let mut cells = Vec::new();
    let mut length = 0;
    let mut blocked = None;
    for column in &columns {
        if let Some(why) = column.iter().find_map(|&(x, z)| quarry_column_trouble(state, view, x, z, floor, &quarry.off_limits)) {
            blocked = Some(why);
            break;
        }
        length += 1;
        cells.extend(column.iter().copied());
    }
    if arm % QUARRY_SECTION == 0 {
        let section = arm / QUARRY_SECTION;
        if columns.is_empty() {
            // The last section was cut short, so the gallery goes no further.
        } else {
            quarry.spine_len = section * QUARRY_SPINE + length;
            if let Some(why) = blocked {
                quarry.stopped = Some(format!("the gallery {why} {} blocks in", quarry.spine_len));
            } else if section + 1 >= QUARRY_SECTIONS {
                quarry.stopped = Some(format!(
                    "the gallery reaches {} blocks, about a minute's walk each way",
                    quarry.spine_len
                ));
            }
        }
    }
    (length, cells)
}

/// Puts back a quarry an earlier run left: its staircase and the first `arms` tunnels it had
/// laid out, as they stand now (what was dug counts as done). `None` until the chunks it spans
/// are loaded, since tunnels are cut short at unloaded ground.
fn resume_quarry(state: &ColonyState, view: &WorldView, layout: QuarryLayout, arms: i32) -> Option<Quarry> {
    let sections = arms / QUARRY_SECTION + 1;
    let reach = layout.depth + sections * QUARRY_SPINE;
    let corners = [(0, 0), (reach, -QUARRY_BRANCH_LEN - 1), (reach, QUARRY_BRANCH_LEN + 2)];
    if !corners.iter().all(|&(along, lane)| {
        let (x, z) = layout.column(along, lane);
        view.is_chunk_loaded(x, z)
    }) {
        return None;
    }
    let steps = layout.staircase();
    let solid = steps.iter().copied().filter(|p| !is_dug(view.block(p.0, p.1, p.2))).collect();
    let mut quarry = Quarry {
        steps,
        solid,
        claims: Claims::default(),
        layout,
        off_limits: HashSet::new(),
        arm_starts: vec![0],
        next_arm: 0,
        spine_len: 0,
        stopped: None,
    };
    let usable = quarry.usable_depth();
    let floor = layout.top - (usable - 1);
    for arm in 0..arms {
        let (length, cells) = quarry_arm_cells(state, view, &mut quarry, usable, floor, arm);
        if length < 3 {
            continue;
        }
        quarry.arm_starts.push(quarry.steps.len());
        for &(x, z) in &cells {
            for h in (0..QUARRY_HEADROOM).rev() {
                let p = (x, floor + h, z);
                quarry.steps.push(p);
                if !is_dug(view.block(p.0, p.1, p.2)) {
                    quarry.solid.push(p);
                }
            }
        }
    }
    quarry.next_arm = arms;
    Some(quarry)
}

/// The columns a shut-down quarry took up: the staircase, then each tunnel that was dug, two wide,
/// with the pillars between them left out.
fn old_quarry_columns(layout: &QuarryLayout, tunnels: &[chronicle::SavedTunnel]) -> Vec<(i32, i32)> {
    let mut columns: Vec<(i32, i32)> = (0..layout.depth).flat_map(|i| [layout.column(i, 0), layout.column(i, 1)]).collect();
    for tunnel in tunnels {
        // Which way it runs and which way its second lane lies, as in `quarry_arm_columns`.
        let (run, wide) = match tunnel.arm % QUARRY_SECTION {
            0 => (layout.dir, layout.side),
            k if k % 2 == 1 => (layout.side, layout.dir),
            _ => ((-layout.side.0, -layout.side.1), layout.dir),
        };
        for d in 0..tunnel.length {
            let (x, z) = (tunnel.from.0 + run.0 * d, tunnel.from.1 + run.1 * d);
            columns.extend([(x, z), (x + wide.0, z + wide.1)]);
        }
    }
    columns
}

/// What stops a tunnel running through this column, said so the colony log can tell why a
/// quarry stopped growing; `None` if nothing does.
fn quarry_column_trouble(
    state: &ColonyState,
    view: &WorldView,
    x: i32,
    z: i32,
    floor: i32,
    off_limits: &HashSet<Pos>,
) -> Option<&'static str> {
    if !view.is_chunk_loaded(x, z) {
        return Some("ran into ground no bot has loaded");
    }
    if state.protects((x, z), (x, z)) {
        return Some("reached spawn protection");
    }
    // Floor to lintel, plus the floor below and the roof above so nothing leaks in.
    for y in floor - 1..=floor + QUARRY_HEADROOM {
        if off_limits.contains(&(x, y, z)) {
            return Some("met ground left alone for water or lava");
        }
        if touches_liquid(view, (x, y, z)) {
            return Some("hit water or lava");
        }
    }
    (!is_support(view.block(x, floor - 1, z))).then_some("ran out of floor (a cave or a drop)")
}

/// How far from the square to look for a shore.
const SHORE_SEARCH: i32 = 64;
/// How far along the shore from a field's water its room to grow is counted.
const SHORE_ROOM: i32 = 9;
/// Soil blocks a field starts with.
const FIELD: usize = 16;
/// Soil blocks a shoreline needs before it counts as a field at all.
const SHORE_MIN_SOIL: usize = 10;

/// A candidate field by the water: the water block it hangs off and the soil it would use.
struct Shore {
    water: Pos,
    soil: Vec<Pos>,
    score: i32,
}

/// Looks over the shores near the square and returns the best field site, if any is good.
///
/// Soil must sit at the water's own level (so water can reach it, within 4 blocks), be grass or
/// dirt with room above for crops and sunlight, and be clear of spawn protection and other
/// buildings. Larger stretches of land, with room for the field to grow along the shore, and
/// bigger bodies of water score higher than a lone puddle or a cliff edge; distance from the
/// square only breaks ties between similar shores. Shores a little way out of town come first;
/// water in town, or right by it, is for when there's nothing else.
fn best_shore(state: &ColonyState, view: &WorldView, table: Pos) -> Option<Shore> {
    let edge = farm::town_reach(state, table) + farm::FARM_GAP;
    best_shore_beyond(state, view, table, edge, farm::FARM_GAP).or_else(|| best_shore_beyond(state, view, table, 0, 1))
}

/// The best field site at least `edge` blocks from the table, its fence `gap` from any building.
fn best_shore_beyond(state: &ColonyState, view: &WorldView, table: Pos, edge: i32, gap: i32) -> Option<Shore> {
    let sy = table.1 - 1;
    let dist = |p: Pos| f64::from(((p.0 - table.0).pow(2) + (p.2 - table.2).pow(2)) as u32).sqrt();
    // Soil needs air or breakable plants above it, and a clear sky so the wheat gets light.
    let usable = |x: i32, y: i32, z: i32| {
        (x - table.0).abs().max((z - table.2).abs()) >= edge
            && is_tillable(view.block(x, y, z))
            && is_clear_cover(view.block(x, y + 1, z))
            && is_open(view.block(x, y + 2, z))
            && is_open(view.block(x, y + 3, z))
            && !state.is_taken(x, z, 1)
            && !state.protects((x, z), (x, z))
    };
    let mut shores: Vec<Pos> = Vec::new();
    for x in table.0 - SHORE_SEARCH..=table.0 + SHORE_SEARCH {
        for z in table.2 - SHORE_SEARCH..=table.2 + SHORE_SEARCH {
            for y in sy - TOWN_HEIGHT_RANGE..=sy + 2 {
                if is_water(view.block(x, y, z))
                    && is_open(view.block(x, y + 1, z))
                    && [(1, 0), (-1, 0), (0, 1), (0, -1)]
                        .into_iter()
                        .any(|(dx, dz)| usable(x + dx, y, z + dz))
                {
                    shores.push((x, y, z));
                }
            }
        }
    }
    shores.sort_by(|a, b| dist(*a).total_cmp(&dist(*b)));
    // Wet ground a little further along the shore counts too: the field grows into it.
    let mut wet: HashMap<Pos, bool> = HashMap::new();
    let mut best: Option<Shore> = None;
    for water in shores.into_iter().take(400) {
        let mut soil = Vec::new();
        let mut body = 0;
        for x in water.0 - 4..=water.0 + 4 {
            for z in water.2 - 4..=water.2 + 4 {
                if is_water(view.block(x, water.1, z)) {
                    body += 1;
                } else if usable(x, water.1, z) {
                    soil.push((x, water.1, z));
                }
            }
        }
        // A lone puddle or a thin strip of land isn't worth a farm.
        if soil.len() < SHORE_MIN_SOIL || body < 4 {
            continue;
        }
        let room = (water.0 - SHORE_ROOM..=water.0 + SHORE_ROOM)
            .flat_map(|x| (water.2 - SHORE_ROOM..=water.2 + SHORE_ROOM).map(move |z| (x, water.1, z)))
            .filter(|&p| *wet.entry(p).or_insert_with(|| usable(p.0, p.1, p.2) && farm::is_hydrated(view, p)))
            .count();
        let score = soil.len().min(24) as i32 * 4 + room.min(80) as i32 * 2 + body.min(16) - (dist(water) / 3.0) as i32;
        if best.as_ref().is_none_or(|b| score > b.score) {
            soil.sort_by_key(|&p| (p.0 - water.0).pow(2) + (p.2 - water.2).pow(2));
            soil.truncate(FIELD);
            // Its fence goes round the whole of it, so there may be no building in there.
            if !farm::has_clear_yard(state, &soil, gap) {
                continue;
            }
            best = Some(Shore { water, soil, score });
        }
    }
    best
}

/// Lays out a field by water near the square, or on level ground next to it.
/// The field an earlier run left by `water`, when it didn't write the soil down: the farmland
/// and dirt or grass under crops within the reach of that water, at its level.
fn farmland_around(view: &WorldView, water: Pos) -> Vec<Pos> {
    let mut soil = Vec::new();
    for x in water.0 - 6..=water.0 + 6 {
        for z in water.2 - 6..=water.2 + 6 {
            for y in water.1 - 1..=water.1 + 1 {
                let above = view.block(x, y + 1, z);
                if is_farmland(view.block(x, y, z)) || (is_tillable(view.block(x, y, z)) && is_wheat(above)) {
                    soil.push((x, y, z));
                }
            }
        }
    }
    soil.truncate(32);
    soil
}

fn lay_out_farm(state: &mut ColonyState, world: &World) {
    let Some(square) = state.square else {
        return;
    };
    let view = world.view();
    if let Some(Shore { water, soil, score }) = best_shore(state, &view, square.table) {
        chronicle::event_with(
            "farm_laid_out",
            format!("Laying out a field of {} by the water at {} {} {} (score {score})", soil.len(), water.0, water.1, water.2),
            Some(water),
            serde_json::json!({"soil": soil.iter().map(|p| [p.0, p.1, p.2]).collect::<Vec<_>>()}),
        );
        let first = soil[0];
        let site = [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .filter(|&(ox, oz)| !soil.contains(&(first.0 + ox, first.1, first.2 + oz)))
            .find_map(|(ox, oz)| depot_site(&view, state, first.0 + ox, first.2 + oz, first.1, square.table.1))
            .or_else(|| find_depot_site(&view, state, first, square.table.1, |x, z| soil.iter().any(|s| s.0 == x && s.2 == z)));
        if let Some(site) = site {
            state.depot_sites.push(site);
        }
        state.farm = Some(Farm::new(soil));
        return;
    }
    // No water nearby: a dry field on a free site, where wheat grows slower but still grows.
    let center = state.center.unwrap_or(square.table);
    // Just out of town first, even if the ground there is a little less level.
    let sites = free_sites(state, center);
    let near = |&((gx, gz), _): &((i32, i32), (i32, i32))| DRY_FIELD_RINGS.contains(&gx.abs().max(gz.abs()));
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
            .filter(|&(x, y, z)| is_tillable(view.block(x, y, z)) && is_clear_cover(view.block(x, y + 1, z)))
            .collect();
        if soil.len() >= 8 {
            chronicle::event_with(
                "farm_laid_out",
                format!("Laying out a dry field of {} at {} {} {}", soil.len(), origin.0, soil[0].1, origin.1),
                Some((origin.0, soil[0].1, origin.1)),
                serde_json::json!({"soil": soil.iter().map(|p| [p.0, p.1, p.2]).collect::<Vec<_>>()}),
            );
            let first = soil[0];
            let site = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .filter(|&(ox, oz)| !soil.contains(&(first.0 + ox, first.1, first.2 + oz)))
                .find_map(|(ox, oz)| depot_site(&view, state, first.0 + ox, first.2 + oz, first.1, center.1))
                .or_else(|| find_depot_site(&view, state, first, center.1, |x, z| soil.iter().any(|s| s.0 == x && s.2 == z)));
            if let Some(site) = site {
                state.depot_sites.push(site);
            }
            state.farm = Some(Farm::new(soil));
            return;
        }
    }
}

/// An open, standable cell in column `(x, z)` near height `y`, where a drop-off chest can go.
/// Somewhere for a drop-off chest near `around`: the nearest open, walkable spot in rings out
/// to six blocks that isn't part of the dig (`avoid`) or someone's plot, on ground no more
/// than two blocks above or below. Only the three spots right beside a quarry's top used to be
/// tried, and on rough ground none of them fit, so quarries went without a drop-off at all.
fn find_depot_site(
    view: &WorldView,
    state: &ColonyState,
    around: Pos,
    center_y: i32,
    avoid: impl Fn(i32, i32) -> bool,
) -> Option<Pos> {
    for slack in [1, 2] {
        for r in 2..=6i32 {
            let mut ring: Vec<(i32, i32)> = (-r..=r)
                .flat_map(|dx| (-r..=r).map(move |dz| (dx, dz)))
                .filter(|&(dx, dz)| dx.abs().max(dz.abs()) == r)
                .collect();
            ring.sort_by_key(|&(dx, dz)| dx * dx + dz * dz);
            for (dx, dz) in ring {
                let (x, z) = (around.0 + dx, around.2 + dz);
                if avoid(x, z) || state.is_taken(x, z, 0) || state.depot_sites.iter().any(|d| d.0 == x && d.2 == z) {
                    continue;
                }
                if let Some(site) = depot_site_within(view, state, x, z, around.1, center_y, slack) {
                    return Some(site);
                }
            }
        }
    }
    log::debug!("No spot for a drop-off chest near {around:?}");
    None
}

fn depot_site(view: &WorldView, state: &ColonyState, x: i32, z: i32, y: i32, center_y: i32) -> Option<Pos> {
    depot_site_within(view, state, x, z, y, center_y, 1)
}

fn depot_site_within(view: &WorldView, state: &ColonyState, x: i32, z: i32, y: i32, center_y: i32, slack: i32) -> Option<Pos> {
    if state.protects((x, z), (x, z)) {
        return None;
    }
    let ground = ground(view, x, z, center_y)?;
    let site = (x, ground + 1, z);
    ((ground - y).abs() <= slack
        && is_support(view.block(x, ground, z))
        && is_open(view.block(x, ground + 1, z))
        && is_open(view.block(x, ground + 2, z)))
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

/// Whether a quarry block is dug: open, or holding a torch a bot put there. Torches aren't open
/// (nothing can be placed into one), and taking them for rock had miners digging up the lights.
pub fn is_dug(state: u16) -> bool {
    is_open(state) || [Block::TORCH.id, Block::WALL_TORCH.id].contains(&BlockStateId::new_or_air(state).to_block().id)
}

/// Looks over the next stretch of the quarry for ore in its walls, floors and roofs, and follows
/// each new find a little way into the rock. Ore that has since gone (mined, or changed) is
/// forgotten. Ore that is itself part of a tunnel is left to the quarry, which digs it anyway.
fn scan_for_ore(state: &mut ColonyState, view: &WorldView) {
    state
        .ores
        .retain(|p, ore| !view.is_chunk_loaded(p.0, p.2) || Ore::of(view.block(p.0, p.1, p.2)) == Some(*ore));
    let Some(quarry) = &state.quarry else {
        return;
    };
    let n = quarry.steps.len();
    if n == 0 {
        return;
    }
    let start = state.ore_cursor % n;
    let budget = ORE_SCAN_BUDGET.min(n);
    let mut seen: Vec<(Pos, Pos)> = Vec::new();
    for i in 0..budget {
        let p = quarry.steps[(start + i) % n];
        if !is_dug(view.block(p.0, p.1, p.2)) {
            continue;
        }
        for (dx, dy, dz) in SIDES {
            let q = (p.0 + dx, p.1 + dy, p.2 + dz);
            if !state.ores.contains_key(&q) && !state.ores_passed.contains(&q) && Ore::of(view.block(q.0, q.1, q.2)).is_some() {
                seen.push((p, q));
            }
        }
    }
    state.ore_cursor = (start + budget) % n;
    if seen.is_empty() {
        return;
    }
    let steps: HashSet<Pos> = quarry.steps.iter().copied().collect();
    for (open, seed) in seen {
        if state.ores.contains_key(&seed) || state.ores_passed.contains(&seed) {
            continue;
        }
        let vein = follow_vein(state, view, &steps, open, seed);
        let Some(&(_, ore)) = vein.first().filter(|(p, _)| *p == seed) else {
            state.ores_passed.insert(seed);
            continue;
        };
        chronicle::event_with(
            "ore_found",
            format!("Found {} {} ore beside the quarry at {} {} {}", vein.len(), ore.name(), seed.0, seed.1, seed.2),
            Some(seed),
            serde_json::json!({"ore": ore.name(), "blocks": vein.len()}),
        );
        state.ores.extend(vein);
    }
}

/// The ore blocks joined to `seed`, which shows from the dug block `open`: up to `VEIN_REACH`
/// blocks of ore in, at most `VEIN_MAX` of them, and none more than a block below the tunnel
/// floor, so mining a vein leaves no pit to fall into. Not ore that is off limits (beside water
/// or lava), in spawn protection, or part of the quarry's own tunnels.
fn follow_vein(state: &ColonyState, view: &WorldView, steps: &HashSet<Pos>, open: Pos, seed: Pos) -> Vec<(Pos, Ore)> {
    let mut floor = open.1;
    while floor > open.1 - 3 && is_dug(view.block(open.0, floor - 1, open.2)) {
        floor -= 1;
    }
    let lowest = floor - 1;
    let off_limits = state.quarry.as_ref().map(|q| &q.off_limits);
    let mut vein = Vec::new();
    let mut visited: HashSet<Pos> = HashSet::from([seed]);
    let mut queue: VecDeque<(Pos, i32)> = VecDeque::from([(seed, 0)]);
    while let Some((p, depth)) = queue.pop_front() {
        let Some(ore) = Ore::of(view.block(p.0, p.1, p.2)) else {
            continue;
        };
        if p.1 < lowest
            || steps.contains(&p)
            || off_limits.is_some_and(|o| o.contains(&p))
            || state.protects((p.0, p.2), (p.0, p.2))
        {
            continue;
        }
        vein.push((p, ore));
        if vein.len() >= VEIN_MAX {
            break;
        }
        if depth < VEIN_REACH {
            for (dx, dy, dz) in SIDES {
                let q = (p.0 + dx, p.1 + dy, p.2 + dz);
                if visited.insert(q) {
                    queue.push_back((q, depth + 1));
                }
            }
        }
    }
    vein
}

/// Where the furnace may go: two blocks from the table on each side, between two chests.
fn furnace_sites(square: &Square) -> [Pos; 4] {
    let (x, y, z) = square.table;
    [(x, y, z - 2), (x + 2, y, z), (x, y, z + 2), (x - 2, y, z)]
}

/// The first furnace site with room for it and ground to stand it on, at the table's height
/// or a block either way.
fn furnace_site(view: &WorldView, state: &ColonyState, square: &Square) -> Option<Pos> {
    furnace_sites(square)
        .into_iter()
        .flat_map(|(x, y, z)| [(x, y, z), (x, y + 1, z), (x, y - 1, z)])
        .find(|&(x, y, z)| {
            !state.protects((x, z), (x, z))
                && is_open(view.block(x, y, z))
                && is_open(view.block(x, y + 1, z))
                && is_support(view.block(x, y - 1, z))
        })
}

/// Why the furnace is no use to visit now, if so: lit and still working through what was put
/// in, by the server's two hundred ticks an item. Once that time is up, or it went out (no
/// fuel), it's worth a visit to take out the results or add fuel.
fn furnace_busy(state: &ColonyState, view: &WorldView) -> Option<String> {
    use pumpkin_data::block_properties::FurnaceLikeProperties;
    let furnace = state.furnace?;
    let seen = state.furnace_seen?;
    if seen.input.is_empty() {
        return None;
    }
    let block = view.block(furnace.0, furnace.1, furnace.2);
    let id = BlockStateId::new_or_air(block);
    let lit = id.to_block().id == Block::FURNACE.id && FurnaceLikeProperties::from_state_id(id).lit;
    let total = u64::from(seen.input.count) * u64::from(recipes::SMELT_TICKS) / 20 + 3;
    let elapsed = seen.at.elapsed().as_secs();
    let what = Item::from_id(seen.input.item).map_or("items", |i| i.registry_key);
    (lit && elapsed < total).then(|| format!("the furnace is smelting {} {what}; done in about {}s", seen.input.count, total - elapsed))
}

/// Where torches go: every `TORCH_SPACING` blocks along each quarry tunnel, on the floor of
/// its first lane, and on the ground beside the door of each finished building. Only spots
/// that are dug out (or open ground), with something to stand a torch on. The quarry's first,
/// from the top of the staircase down.
fn torch_sites(state: &ColonyState, view: &WorldView) -> Vec<(Pos, WorkType)> {
    let fits = |(x, y, z): Pos| {
        is_any_air(view.block(x, y, z)) && is_support(view.block(x, y - 1, z)) && !state.protects((x, z), (x, z))
    };
    let mut sites = Vec::new();
    if let Some(quarry) = &state.quarry {
        for (arm, &start) in quarry.arm_starts.iter().enumerate() {
            let end = quarry.arm_starts.get(arm + 1).copied().unwrap_or(quarry.steps.len());
            // Each column is three blocks, top down, and the two lanes take turns.
            for k in (0..(end - start) / 3).step_by(2 * TORCH_SPACING) {
                let floor = quarry.steps[start + 3 * k + 2];
                if !quarry.off_limits.contains(&floor) && fits(floor) {
                    sites.push((floor, WorkType::Mine));
                }
            }
        }
    }
    for plot in state.plots.iter().filter(|p| p.finished && p.kind != Building::FarmFence) {
        let Some((door, facing)) = plot.steps.iter().find_map(|s| match s.kind {
            StepKind::Place(Material::WoodenDoor, Some(facing)) => Some((s.pos, facing)),
            _ => None,
        }) else {
            continue;
        };
        // The door is put in from outside, facing in.
        let (fx, fz) = match facing {
            Facing::North => (0, -1),
            Facing::South => (0, 1),
            Facing::East => (1, 0),
            Facing::West => (-1, 0),
        };
        let outside = (door.0 - fx, door.1, door.2 - fz);
        let beside = [(outside.0 + fz, outside.1, outside.2 + fx), (outside.0 - fz, outside.1, outside.2 - fx)];
        if let Some(site) = beside.into_iter().find(|&p| fits(p) && !state.is_taken(p.0, p.2, 0)) {
            sites.push((site, WorkType::Construct));
        }
    }
    sites
}

/// A trunk with leaves near its top, so bots don't chop up log houses.
/// Whether any of the six blocks around `pos` is open, so a bot could see and dig it.
fn has_open_side(view: &WorldView, (x, y, z): Pos) -> bool {
    [(0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1), (-1, 0, 0), (1, 0, 0)]
        .into_iter()
        .any(|(dx, dy, dz)| !world::has_collision(view.block(x + dx, y + dy, z + dz)))
}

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

/// The block to place a building step against, and its face. A log with a facing lies on its
/// side along it, which takes placing it against the side of a neighbour on that line, as the
/// face clicked sets a log's axis; everything else goes through `support_face`.
pub fn step_support(view: &WorldView, pos: Pos, material: Material, facing: Option<Facing>) -> Option<(Pos, u8)> {
    let (x, y, z) = pos;
    match (material, facing) {
        (Material::Log, Some(Facing::East | Facing::West)) => [((x - 1, y, z), 5), ((x + 1, y, z), 4)]
            .into_iter()
            .find(|&((nx, ny, nz), _)| is_support(view.block(nx, ny, nz))),
        (Material::Log, Some(_)) => [((x, y, z - 1), 3), ((x, y, z + 1), 2)]
            .into_iter()
            .find(|&((nx, ny, nz), _)| is_support(view.block(nx, ny, nz))),
        _ => support_face(view, pos, facing.is_none()),
    }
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
/// What the chronicle needs to rebuild a plot's plan after a restart.
fn plot_fields(kind: Building, style: Style, number: u32, floor: Pos, front: Facing) -> serde_json::Value {
    serde_json::json!({
        "kind": format!("{kind:?}"),
        "style": format!("{style:?}"),
        "number": number,
        "floor": [floor.0, floor.1, floor.2],
        "front": format!("{front:?}"),
    })
}

/// What the chronicle needs to put the town square back after a restart.
fn square_fields(square: &Square) -> serde_json::Value {
    let p = |p: Pos| [p.0, p.1, p.2];
    serde_json::json!({"square": {
        "origin": p(square.origin),
        "table": p(square.table),
        "chest_sites": square.chest_sites.map(p),
    }})
}

/// The steps of a building planned in an earlier run, from its plan and what stands there now:
/// blocks already in place count as done. Unlike `blueprint` the site isn't vetted, since the
/// building is already under way; the foundation reaches down to whatever ground is there.
fn resumed_steps(view: &WorldView, kind: Building, style: Style, floor: Pos, front: Facing) -> Vec<Step> {
    let (blocks, open) = schematic::plan_styled(style, kind, floor, front);
    let scaffold = schematic::scaffold(style, kind, floor, front);
    // The top half of the door, which comes with the bottom one and has to stay open until then.
    let door_top = blocks.iter().find(|b| b.material == Material::WoodenDoor).map(|b| (b.pos.0, b.pos.1 + 1, b.pos.2));
    let mut steps = Vec::new();
    for dx in 0..style.size() {
        for dz in 0..style.size() {
            let (x, z) = (floor.0 + dx, floor.2 + dz);
            let ground = (floor.1 - MAX_FOUNDATION..floor.1)
                .rev()
                .find(|&y| world::has_collision(view.block(x, y, z)))
                .unwrap_or(floor.1 - MAX_FOUNDATION);
            for y in ground + 1..floor.1 {
                steps.push(Step { pos: (x, y, z), kind: StepKind::Place(Material::Cobblestone, None) });
            }
        }
    }
    for pos in open {
        let state = view.block(pos.0, pos.1, pos.2);
        // The scaffold isn't in the way: it comes down by itself once the roof is on.
        let built = scaffold.contains(&pos) && world::has_collision(state)
            || door_top == Some(pos) && crate::pathfind::is_door(state);
        if !is_open(state) && !built {
            steps.push(Step { pos, kind: StepKind::Clear });
        }
    }
    for block in blocks {
        let state = view.block(block.pos.0, block.pos.1, block.pos.2);
        if !is_open(state) && !world::has_collision(state) {
            // A plant or snow where a block goes: broken first.
            steps.push(Step { pos: block.pos, kind: StepKind::Clear });
        }
        steps.push(Step { pos: block.pos, kind: StepKind::Place(block.material, block.facing) });
    }
    steps
}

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
    use super::farm::{farm_pause, is_hydrated};
    use super::*;
    use crate::world::{AIR, flat_test_world};

    #[test]
    fn lays_out_a_house_on_flat_ground() {
        let world = flat_test_world();
        let view = world.view();
        let (origin, steps) = blueprint(&view, (3, 3), 64, Facing::North, Building::House).unwrap();
        assert_eq!(origin, (3, 64, 3));
        let placed = steps.iter().filter(|s| s.material().is_some()).count();
        assert_eq!(placed, schematic::plan(Building::House, origin, Facing::North).0.len());
        // The first layer can go straight on the ground.
        assert!(support_face(&view, steps[0].pos, true).is_some());
    }

    #[test]
    fn a_full_town_grows_another_ring_of_sites() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let mut state = colony.state.lock().unwrap();
        let center = state.square.unwrap().table;
        let ring = |state: &ColonyState| free_sites(state, center).iter().map(|((gx, gz), _)| gx.abs().max(gz.abs())).max();
        assert_eq!(ring(&state), Some(MIN_SITE_RINGS));
        // Every site the town has is no good.
        for (_, origin) in free_sites(&state, center) {
            state.rejected_sites.insert(origin, Instant::now());
        }
        assert!(free_sites(&state, center).is_empty());
        lay_out_building(&mut state, &world, center);
        assert_eq!(state.site_rings(), MIN_SITE_RINGS + 1);
        assert_eq!(ring(&state), Some(MIN_SITE_RINGS + 1));
        assert!(state.tree_radius > (MIN_SITE_RINGS + 1) * SITE_SPACING);
        // Not again straight away.
        for (_, origin) in free_sites(&state, center) {
            state.rejected_sites.insert(origin, Instant::now());
        }
        lay_out_building(&mut state, &world, center);
        assert_eq!(state.site_rings(), MIN_SITE_RINGS + 1);
    }

    #[test]
    fn beam_logs_go_against_a_neighbour_along_their_line() {
        let world = flat_test_world();
        let log = Block::OAK_LOG.default_state.id.as_u16();
        // In the air beside a post to the west, with a block below too.
        world.set_block(10, 66, 10, log);
        world.set_block(11, 65, 10, log);
        let view = world.view();
        let beam = (11, 66, 10);
        // Lying east-west: against the post's east face, never the block below.
        assert_eq!(step_support(&view, beam, Material::Log, Some(Facing::East)), Some(((10, 66, 10), 5)));
        // Lying north-south there's nothing on its line to go against.
        assert_eq!(step_support(&view, beam, Material::Log, Some(Facing::North)), None);
        // Standing, it goes on the block below.
        assert_eq!(step_support(&view, beam, Material::Log, None), Some(((11, 65, 10), 1)));
    }

    #[test]
    fn a_resumed_building_counts_what_is_already_built() {
        let world = flat_test_world();
        let (floor, planned) = blueprint(&world.view(), (3, 3), 64, Facing::North, Building::House).unwrap();
        // Half a run ago, the bottom layer went in.
        let bottom: Vec<Pos> = planned
            .iter()
            .filter(|s| s.material().is_some() && s.pos.1 == floor.1)
            .map(|s| s.pos)
            .collect();
        for p in &bottom {
            world.set_block(p.0, p.1, p.2, Block::COBBLESTONE.default_state.id.as_u16());
        }
        let colony = Colony::default();
        colony.found((0, 64, 0));
        colony.state.lock().unwrap().plots.push(Plot {
            number: 1,
            kind: Building::House,
            style: Style::Grid,
            origin: floor,
            steps: Vec::new(),
            scaffold: Vec::new(),
            claims: Claims::default(),
            finished: false,
            resume: Some(Facing::North),
        });
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        let plot = state.plots.iter().find(|p| p.number == 1).unwrap();
        assert!(plot.resume.is_none() && !plot.finished);
        let view = world.view();
        let placed = plot.steps.iter().filter(|s| s.material().is_some()).count();
        assert_eq!(placed, planned.iter().filter(|s| s.material().is_some()).count());
        assert_eq!(plot.steps.iter().filter(|s| s.material().is_some() && s.is_done(&view)).count(), bottom.len());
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
            assert_eq!(foundation as i32, HOUSE_SIZE * HOUSE_SIZE - 1);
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
            layout: QuarryLayout {
                start: (0, 0),
                top: 70,
                dir: (1, 0),
                side: (0, 1),
                depth: 3,
            },
            off_limits: HashSet::new(),
            arm_starts: vec![0],
            next_arm: 0,
            spine_len: 0,
            stopped: None,
        };
        assert!(!quarry.dug_out(&world.view()));
        world.set_block(0, 70, 0, 0);
        assert!(quarry.dug_out(&world.view()));
    }

    /// A small staircase quarry in the stone test world, laid out the way `lay_out_quarry` does.
    fn test_quarry() -> Quarry {
        let layout = QuarryLayout {
            start: (-14, 0),
            top: 63,
            dir: (1, 0),
            side: (0, 1),
            depth: 8,
        };
        let mut steps = Vec::new();
        for i in 0..layout.depth {
            for w in 0..2 {
                let (x, z) = layout.column(i, w);
                for h in (0..QUARRY_HEADROOM).rev() {
                    steps.push((x, layout.top - i + h, z));
                }
            }
        }
        Quarry {
            solid: steps.clone(),
            steps,
            claims: Claims::default(),
            layout,
            off_limits: HashSet::new(),
            arm_starts: vec![0],
            next_arm: 0,
            spine_len: 0,
            stopped: None,
        }
    }

    fn dig_all(world: &World, quarry: &Quarry) {
        for p in &quarry.steps {
            world.set_block(p.0, p.1, p.2, 0);
        }
    }

    #[test]
    fn dug_out_quarry_grows_sideways_instead_of_being_replaced() {
        let world = flat_test_world();
        let colony = Colony::default();
        let quarry = test_quarry();
        dig_all(&world, &quarry);
        colony.state.lock().unwrap().quarry = Some(quarry);
        let mut state = colony.state.lock().unwrap();
        let mut rounds = 0;
        while state.quarry.is_some() && rounds < 40 {
            let quarry = state.quarry.as_ref().unwrap();
            assert!(quarry.dug_out(&world.view()));
            let before = quarry.steps.len();
            expand_quarry(&mut state, &world.view());
            if let Some(quarry) = &state.quarry {
                assert!(quarry.steps.len() > before, "an expansion adds blocks");
                // The new tunnel sits level with the bottom of the staircase, three high.
                let new = &quarry.steps[before..];
                assert!(new.iter().all(|p| (56..59).contains(&p.1)));
                dig_all(&world, quarry);
            }
            rounds += 1;
        }
        // The gallery and its twelve side tunnels, then the gallery carries on into a second
        // section until it meets the edge of this small world; only then is it given up.
        assert!(state.quarry.is_none());
        assert!(rounds > 1 + QUARRY_SECTION, "it grew past its first section: {rounds} rounds");
        assert!(!state.old_quarries.is_empty());
        // It was given up for running into the edge of what's loaded, and the log says so.
        let retired = chronicle::recent().into_iter().rev().find(|e| e["type"] == "quarry_retired").unwrap();
        assert!(retired["why"].as_str().unwrap().contains("ground no bot has loaded"), "{retired}");
        assert!(retired["reach"].as_i64().unwrap() > QUARRY_SPINE as i64);
    }

    #[test]
    fn a_drop_off_chest_finds_room_further_out_when_the_spots_beside_are_taken() {
        let world = flat_test_world();
        let colony = Colony::default();
        let state = colony.state.lock().unwrap();
        let view = world.view();
        let around = (0, 63, 0);
        let near = |x: i32, z: i32| x.abs().max(z.abs()) <= 3;
        let site = find_depot_site(&view, &state, around, 63, near).unwrap();
        assert_eq!((site.0.abs().max(site.2.abs()), site.1), (4, 64));
        // Nowhere at all: none, rather than a chest in the dig.
        assert_eq!(find_depot_site(&view, &state, around, 63, |_, _| true), None);
    }

    #[test]
    fn finished_buildings_and_the_field_come_back_after_a_restart() {
        let world = flat_test_world();
        let colony = Colony::default();
        {
            let mut state = colony.state.lock().unwrap();
            state.plots.push(Plot {
                number: 7,
                kind: Building::House,
                style: Style::Grid,
                origin: (-15, 64, -15),
                steps: Vec::new(),
                scaffold: Vec::new(),
                claims: Claims::default(),
                finished: true,
                resume: Some(Facing::South),
            });
            state.resume_farm = Some(((10, 63, 10), Vec::new()));
        }
        // Farmland by the water, as an earlier run left it.
        let farmland = Block::FARMLAND.default_state.id.as_u16();
        for x in 11..15 {
            world.set_block(x, 63, 10, farmland);
        }
        colony.state.lock().unwrap().square = Some(Square { origin: (0, 64, 0), table: (3, 64, 3), chest_sites: [(1, 64, 1); 4] });
        colony.state.lock().unwrap().center = Some((3, 64, 3));
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        // The house is still finished (nothing of it stands in this empty world), keeps its
        // number and its ground.
        let house = state.plots.iter().find(|p| p.number == 7).unwrap();
        assert!(house.finished && house.resume.is_none() && !house.steps.is_empty());
        assert!(state.is_taken(-12, -12, 0));
        // The field was found again from its farmland, not laid out somewhere new.
        assert_eq!(state.farm.as_ref().unwrap().soil, vec![(11, 63, 10), (12, 63, 10), (13, 63, 10), (14, 63, 10)]);
    }

    #[test]
    fn a_resumed_quarry_comes_back_with_its_tunnels() {
        let world = flat_test_world();
        let colony = Colony::default();
        let quarry = test_quarry();
        let layout = quarry.layout;
        dig_all(&world, &quarry);
        let mut state = colony.state.lock().unwrap();
        state.quarry = Some(quarry);
        // Grow it a few tunnels and dig half of the last one.
        for _ in 0..4 {
            expand_quarry(&mut state, &world.view());
            dig_all(&world, state.quarry.as_ref().unwrap());
        }
        expand_quarry(&mut state, &world.view());
        let original = state.quarry.take().unwrap();
        let resumed = resume_quarry(&state, &world.view(), layout, original.next_arm).unwrap();
        assert_eq!(resumed.steps, original.steps);
        assert_eq!(resumed.next_arm, original.next_arm);
        assert_eq!(resumed.spine_len, original.spine_len);
        // What's dug counts as done: only the last tunnel is left to dig.
        assert!(!resumed.dug_out(&world.view()));
        let view = world.view();
        let still_solid: Vec<Pos> = original.solid.iter().copied().filter(|p| !is_open(view.block(p.0, p.1, p.2))).collect();
        assert!(!still_solid.is_empty());
        assert_eq!(resumed.solid, still_solid);
        let last = *original.arm_starts.last().unwrap();
        assert!(resumed.solid.iter().all(|p| original.steps[last..].contains(p)));
    }

    #[test]
    fn saplings_go_only_outside_the_town() {
        let mut state = ColonyState::default();
        // No town yet: anywhere will do.
        assert!(state.may_replant(5, 5));
        state.center = Some((0, 64, 0));
        // By the founding spot, before anything is built.
        assert!(!state.may_replant(5, 5));
        assert!(!state.may_replant(TOWN_MARGIN, 0));
        assert!(state.may_replant(TOWN_MARGIN + 1, 0));
        // Once the farm is laid out, what counts is the margin round it, not distance from
        // the center: the forest just beyond grows back.
        state.farm = Some(Farm::new(vec![(100, 63, 0)]));
        assert!(!state.may_replant(100 + TOWN_MARGIN, 0));
        assert!(state.may_replant(100 + TOWN_MARGIN + 1, 0));
        assert!(state.may_replant(0, -90));
        // So does spawn protection.
        state.world_spawn = Some((0, 200));
        state.spawn_protection = 16;
        assert!(!state.may_replant(10, 210));
    }

    #[test]
    fn a_shut_down_quarry_keeps_its_shape_after_a_restart() {
        let world = flat_test_world();
        let mut state = ColonyState::default();
        let quarry = test_quarry();
        let layout = quarry.layout;
        dig_all(&world, &quarry);
        // Water by a side tunnel cuts it short.
        world.set_block(-4, 57, 9, Block::WATER.default_state.id.as_u16());
        state.quarry = Some(quarry);
        let mut tunnels = Vec::new();
        loop {
            expand_quarry(&mut state, &world.view());
            let Some(quarry) = &state.quarry else { break };
            dig_all(&world, quarry);
            // What the log gets for it: its number, first column and length.
            let new = &quarry.steps[*quarry.arm_starts.last().unwrap()..];
            tunnels.push(chronicle::SavedTunnel {
                arm: quarry.next_arm - 1,
                from: (new[0].0, new[0].2),
                length: new.len() as i32 / (2 * QUARRY_HEADROOM),
            });
        }
        assert!(tunnels.len() > 3);
        let restored: HashSet<(i32, i32)> = old_quarry_columns(&layout, &tunnels).into_iter().collect();
        assert_eq!(restored, state.old_quarries);
    }

    #[test]
    fn expansion_stops_short_of_water() {
        let world = flat_test_world();
        let colony = Colony::default();
        let quarry = test_quarry();
        dig_all(&world, &quarry);
        // Water beside the second lane of the gallery, a few blocks along.
        world.set_block(0, 56, 2, Block::WATER.default_state.id.as_u16());
        let mut state = colony.state.lock().unwrap();
        state.quarry = Some(quarry);
        expand_quarry(&mut state, &world.view());
        let quarry = state.quarry.as_ref().unwrap();
        assert!(quarry.steps.iter().all(|&p| !touches_liquid(&world.view(), p) || !quarry.solid.contains(&p)));
        // The gallery was cut short before the water, stopping at the column beside it.
        assert_eq!(quarry.spine_len, 6);
        assert!(quarry.steps.iter().skip(quarry.arm_starts[1]).all(|p| p.0 <= -1));
    }

    #[test]
    fn hitting_water_closes_off_one_tunnel_not_the_quarry() {
        let world = flat_test_world();
        let colony = Colony::default();
        // Water just beside the staircase's fifth step.
        world.set_block(-10, 59, 2, Block::WATER.default_state.id.as_u16());
        colony.state.lock().unwrap().quarry = Some(test_quarry());
        let mut claimed = Vec::new();
        for _ in 0..80 {
            match colony.claim_dig(&world, 1, (-14.0, 64.0, 0.0)) {
                Some(p) => {
                    world.set_block(p.0, p.1, p.2, 0);
                    colony.release_dig(p);
                    claimed.push(p);
                }
                None => {
                    if colony.state.lock().unwrap().quarry.as_ref().unwrap().off_limits.is_empty() {
                        break;
                    }
                }
            }
        }
        let state = colony.state.lock().unwrap();
        let quarry = state.quarry.as_ref().expect("the quarry survives");
        assert!(!quarry.off_limits.is_empty());
        let beside_water = |p: &Pos| (p.0 + 10).abs() + (p.1 - 59).abs() + (p.2 - 2).abs() == 1;
        assert!(!claimed.is_empty() && !claimed.iter().any(beside_water));
        assert!(state.old_quarries.is_empty());
    }

    #[test]
    fn square_flatness_needs_table_and_chests_level() {
        let mut heights = vec![vec![64; HOUSE_SIZE as usize]; HOUSE_SIZE as usize];
        assert!(square_is_flat(&heights));
        heights[6][2] = 65;
        assert!(!square_is_flat(&heights));
    }

    fn roles_of(colony: &Colony) -> HashMap<Role, usize> {
        let state = colony.state.lock().unwrap();
        Role::ALL.iter().map(|&r| (r, state.role_count(r))).collect()
    }

    #[test]
    fn quotas_override_the_planner_and_short_the_lowest_priority() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 6);
        // Six bots: one crafter and one builder by default.
        assert_eq!(desired_roles(&colony.state.lock().unwrap())[&Role::Crafter], 1);
        assert!(colony.set_quota(Role::Farmer, Some(0)));
        assert!(colony.set_quota(Role::Miner, Some(0)));
        assert!(colony.set_quota(Role::Hauler, Some(4)));
        assert!(colony.set_quota(Role::Builder, Some(3)));
        assert!(!colony.set_quota(Role::Lumberjack, Some(1)));
        {
            let desired = desired_roles(&colony.state.lock().unwrap());
            // crafter 1 + builder 3 leaves 2 of the 4 haulers asked for, and no lumberjacks.
            assert_eq!(desired[&Role::Builder], 3);
            assert_eq!(desired[&Role::Hauler], 2);
            assert_eq!(desired[&Role::Lumberjack], 0);
        }
        // Haulers first: they get all four, and builders go short.
        assert!(colony.set_priority(&[Role::Hauler]));
        assert!(!colony.set_priority(&[Role::Hauler, Role::Hauler]));
        assert!(!colony.set_priority(&[Role::Lumberjack]));
        let desired = desired_roles(&colony.state.lock().unwrap());
        assert_eq!(desired[&Role::Hauler], 4);
        assert_eq!(desired[&Role::Crafter], 1);
        assert_eq!(desired[&Role::Builder], 1);
        colony.set_quota(Role::Hauler, None);
        colony.set_quota(Role::Builder, None);
        assert_eq!(desired_roles(&colony.state.lock().unwrap())[&Role::Hauler], 0);
    }

    #[test]
    fn pinned_bots_keep_their_role_and_drop_their_task() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        assert!(colony.pin_role(2, Some(Role::Miner)));
        assert!(!colony.pin_role(99, Some(Role::Miner)));
        // The bot hears about it once.
        assert_eq!(colony.report(2, "BOT_test", (0.5, 64.0, 0.5), "idle"), (Role::Miner, true));
        assert_eq!(colony.report(2, "BOT_test", (0.5, 64.0, 0.5), "idle"), (Role::Miner, false));
        // No quarry, so the planner wants no miners, but it leaves the pinned one be.
        colony.state.lock().unwrap().bots.values_mut().for_each(|b| b.since -= ROLE_MIN_TIME);
        colony.plan(&world, false, false);
        assert_eq!(roles_of(&colony)[&Role::Miner], 1);
        // Unpinned, the planner takes it back.
        assert!(colony.pin_role(2, None));
        colony.plan(&world, false, false);
        assert_eq!(roles_of(&colony)[&Role::Miner], 0);
        let snapshot = colony.snapshot(&world);
        assert_eq!(snapshot["bots"].as_array().unwrap().len(), 3);
        assert_eq!(snapshot["priority"][0], "crafter");
    }

    pub(super) fn board_kinds(colony: &Colony) -> Vec<(JobKind, Option<String>)> {
        let state = colony.state.lock().unwrap();
        state.board.jobs().iter().map(|j| (j.kind, j.blocked.clone())).collect()
    }

    #[test]
    fn posts_jobs_with_reasons_and_their_prerequisites() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let jobs = board_kinds(&colony);
        // The square's table first; with no wood anywhere it says so.
        let (_, table) = jobs
            .iter()
            .find(|(k, _)| matches!(k, JobKind::Station(_, Material::CraftingTable)))
            .expect("a table job");
        assert!(table.as_deref().is_some_and(|why| why.contains("planks")), "{table:?}");
        // The house's first layer is on the board, waiting for stone from the miners.
        let stone = jobs
            .iter()
            .find(|(k, _)| matches!(k, JobKind::Build(b) if b.step.kind == StepKind::Place(Material::Cobblestone, None)))
            .expect("a foundation job");
        assert!(stone.1.as_deref().is_some_and(|why| why.contains("miners")), "{stone:?}");
        // Stairs for the roof are posted to the crafter, blocked on wood.
        assert!(jobs.iter().any(|(k, why)| matches!(k, JobKind::Craft(Material::WoodenStairs, _)) && why.is_some()));
        // Trees would be too, if there were any.
        assert!(!jobs.iter().any(|(k, _)| matches!(k, JobKind::Chop(_))));
        let snapshot = colony.snapshot(&world);
        assert_eq!(snapshot["job_counts"]["total"].as_u64().unwrap() as usize, jobs.len());
        assert!(snapshot["jobs"].as_array().unwrap().iter().any(|j| j["state"] == "blocked" && j["why"].is_string()));
    }

    #[test]
    fn a_tool_nobody_has_is_posted_for_the_quarry() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        colony.state.lock().unwrap().quarry = Some(test_quarry());
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        assert!(jobs.iter().any(|(k, _)| *k == JobKind::Craft(Material::Pickaxe, 1)));
        let mine = jobs.iter().find(|(k, _)| matches!(k, JobKind::Mine(_))).expect("quarry jobs");
        assert!(mine.1.as_deref().is_some_and(|why| why.contains("pickaxe")));
    }

    /// A colony whose quarry runs into copper ore for its next `ore` blocks.
    fn colony_with_ore_in_the_way(world: &World, bots: u32, ore: usize) -> Colony {
        let colony = colony_with_stockpile(world, bots);
        let quarry = test_quarry();
        let view = world.view();
        let next: Vec<Pos> = quarry.steps.iter().copied().filter(|p| !is_dug(view.block(p.0, p.1, p.2))).take(ore).collect();
        drop(view);
        for p in next {
            world.set_block(p.0, p.1, p.2, Block::COPPER_ORE.default_state.id.as_u16());
        }
        colony.state.lock().unwrap().quarry = Some(quarry);
        colony.set_quota(Role::Miner, Some(bots as usize));
        colony.plan(world, false, false);
        colony
    }

    fn stone_pickaxe_crafts(colony: &Colony) -> Vec<u32> {
        board_kinds(colony)
            .iter()
            .filter_map(|(k, _)| match k {
                JobKind::Craft(Material::StonePickaxe, n) => Some(*n),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ore_in_the_way_does_not_stop_the_quarry_when_no_stone_pickaxe_can_be_made() {
        let world = flat_test_world();
        let colony = colony_with_ore_in_the_way(&world, 3, 4);
        colony.report_pockets(1, 20, vec![("wooden_pickaxe", 1)]);
        let blocked = |colony: &Colony| {
            board_kinds(colony).into_iter().filter(|(k, _)| matches!(k, JobKind::Mine(_))).map(|(_, why)| why).collect::<Vec<_>>()
        };
        // No cobblestone for one, and the quarry is where it comes from: dig through.
        colony.plan(&world, false, false);
        assert_eq!(blocked(&colony), vec![None; 4]);
        assert!(colony.digs_through_ore());
        // With cobblestone to make one of, the ore is worth waiting to keep.
        let chest = colony.square().unwrap().chest_sites[0];
        colony.record_chest(chest, &[Stack { item: pumpkin_data::item::Item::COBBLESTONE.id, count: 3 }]);
        colony.plan(&world, false, false);
        assert!(blocked(&colony).iter().all(|why| why.as_deref().is_some_and(|w| w.contains("stone pickaxe"))));
        assert!(!colony.digs_through_ore());
    }

    #[test]
    fn only_as_many_stone_pickaxes_are_made_as_there_is_work_and_none_on_hand() {
        let world = flat_test_world();
        let colony = colony_with_ore_in_the_way(&world, 6, 1);
        let chest = colony.square().unwrap().chest_sites[0];
        colony.record_chest(chest, &[Stack { item: pumpkin_data::item::Item::COBBLESTONE.id, count: 64 }]);
        for bot in 1..=6 {
            colony.request_tool(bot, Material::StonePickaxe);
        }
        colony.plan(&world, false, false);
        assert_eq!(stone_pickaxe_crafts(&colony), vec![1]);
        // One a miner already carries does the job.
        colony.report_pockets(1, 20, vec![("stone_pickaxe", 1)]);
        colony.plan(&world, false, false);
        assert_eq!(stone_pickaxe_crafts(&colony), Vec::<u32>::new());
    }

    #[test]
    fn one_bot_holds_a_job_and_failures_rest_it() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let build = board_kinds(&colony)
            .into_iter()
            .find_map(|(k, _)| matches!(k, JobKind::Build(_)).then_some(k))
            .unwrap();
        let JobKind::Build(step) = build else { unreachable!() };
        assert!(colony.claim_job(1, &build));
        assert!(!colony.claim_job(2, &build));
        assert!(colony.holds_job(1, &build) && !colony.holds_job(2, &build));
        // Someone about to build there: others keep off the block.
        assert!(colony.place_reservations(2).contains(&step.step.pos));
        assert!(!colony.place_reservations(1).contains(&step.step.pos));
        colony.end_job(1, &build, false);
        assert!(!colony.holds_job(1, &build));
        // It rests: neither the board nor the builders' own claiming hand it out now.
        assert!(!colony.claim_job(2, &build));
        let here = (f64::from(step.step.pos.0), 64.0, f64::from(step.step.pos.2));
        assert!(colony.job_candidates(2, Role::Builder, here).iter().all(|j| j.kind != build));
        if let Some(other) = colony.claim_build(&world, 2, here, |_, _| true) {
            assert_ne!(other, step);
        }
    }

    #[test]
    fn haul_jobs_follow_the_drop_off_chests() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let depot = (40, 64, 40);
        let stone = Stack { item: pumpkin_data::item::Item::COBBLESTONE.id, count: 64 };
        colony.state.lock().unwrap().depots.insert(depot, vec![stone; 5]);
        colony.plan(&world, false, false);
        let haul = JobKind::Haul(depot);
        assert!(board_kinds(&colony).iter().any(|(k, _)| *k == haul));
        // Everyone hauls: the crafter is offered it too.
        assert!(colony.job_candidates(1, Role::Crafter, (40.0, 64.0, 40.0)).iter().any(|j| j.kind == haul));
        assert!(colony.claim_job(1, &haul));
        colony.end_job(1, &haul, true);
        colony.record_chest(depot, &[Stack::default(); 27]);
        colony.plan(&world, false, false);
        assert!(!board_kinds(&colony).iter().any(|(k, _)| *k == haul));
    }

    #[test]
    fn drops_are_picked_up_by_one_bot_near_by() {
        let colony = Colony::default();
        colony.note_drop((10, 60, 10));
        colony.note_drop((10, 60, 10));
        assert_eq!(colony.claim_drop((100.0, 60.0, 100.0), 8.0), None);
        assert_eq!(colony.claim_drop((12.0, 60.0, 10.0), 8.0), Some((10, 60, 10)));
        // Once is enough: the next bot isn't sent to the same spot.
        assert_eq!(colony.claim_drop((12.0, 60.0, 10.0), 8.0), None);
    }

    pub(super) fn colony_with_stockpile(world: &World, bots: u32) -> Colony {
        let colony = Colony::default();
        colony.found((0, 64, 0));
        for bot in 1..=bots {
            colony.report(bot, "BOT_test", (0.5, 64.0, 0.5), "idle");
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
            .claim_build(&world, 1, (0.5, 64.0, 0.5), |m, _| m == Material::Planks)
            .is_none());
        let job = colony
            .claim_build(&world, 1, (0.5, 64.0, 0.5), |_, _| true)
            .unwrap();
        assert!(matches!(job.step.kind, StepKind::Place(Material::Cobblestone | Material::Log, _)));
        let second = colony
            .claim_build(&world, 2, (0.5, 64.0, 0.5), |_, _| true)
            .unwrap();
        assert_ne!(job.step.pos, second.step.pos);
        colony.release_build(job);
        assert!(colony.claim_build(&world, 3, (0.5, 64.0, 0.5), |_, _| true).is_some());
    }

    #[test]
    fn a_building_keeps_to_the_wood_it_was_begun_in() {
        use pumpkin_data::item::Item;
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let job = colony.claim_build(&world, 1, (0.5, 64.0, 0.5), |_, _| true).unwrap();
        // No wood in town: nothing settled yet, so any wood will do.
        assert_eq!(colony.wood_of_plot(job.plot), None);
        colony.note_wood(job.plot, Item::BIRCH_LOG.id);
        colony.note_wood(job.plot, Item::OAK_PLANKS.id);
        assert_eq!(colony.wood_of_plot(job.plot), Some("birch"));
        // Now only birch will do for it.
        let carrying_oak = |_: Material, wood: Option<Wood>| wood.is_none_or(|w| w == "oak");
        colony.release_build(job);
        assert!(colony.claim_build(&world, 1, (0.5, 64.0, 0.5), carrying_oak).is_none_or(|j| j.plot != job.plot
            || matches!(j.step.kind, StepKind::Place(Material::Cobblestone, _) | StepKind::Clear)));
    }

    #[test]
    fn a_new_building_is_oak_when_the_town_has_enough_of_it() {
        use pumpkin_data::item::Item;
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let chest = colony.square().unwrap().chest_sites[0];
        let stack = |item: u16, count: u8| Stack { item, count };
        let plot = colony.state.lock().unwrap().plots[0].number;
        // Mostly birch, a little oak: birch.
        colony.record_chest(chest, &[stack(Item::BIRCH_LOG.id, 40), stack(Item::OAK_LOG.id, 3)]);
        colony.plan(&world, false, false);
        assert_eq!(colony.wood_of_plot(plot), Some("birch"));
        // Enough oak: oak, even with more birch, as nothing's built of birch yet.
        colony.record_chest(chest, &[stack(Item::BIRCH_LOG.id, 40), stack(Item::OAK_LOG.id, 16)]);
        colony.plan(&world, false, false);
        assert_eq!(colony.wood_of_plot(plot), Some("oak"));
        // Stairs of another wood in the stockpile don't count towards the house's.
        assert!(colony.stock_of(Material::Log, Some("oak")) == 16 && colony.stock_of(Material::Log, None) == 56);
        assert_eq!(colony.wood_wanted(&world, Material::WoodenStairs), Some("oak"));
        // Once an oak log is in, it stays oak whatever the stockpile holds.
        let log = {
            let state = colony.state.lock().unwrap();
            state.plots[0].steps.iter().find(|s| s.kind == StepKind::Place(Material::Log, None)).unwrap().pos
        };
        world.set_block(log.0, log.1, log.2, Block::OAK_LOG.default_state.id.as_u16());
        colony.record_chest(chest, &[stack(Item::BIRCH_LOG.id, 60)]);
        colony.plan(&world, false, false);
        assert_eq!(colony.wood_of_plot(plot), Some("oak"));
    }

    #[test]
    fn keeps_out_of_spawn_protection() {
        let world = flat_test_world();
        let colony = Colony::default();
        colony.set_spawn_protection(9);
        colony.set_world_spawn(0, 0);
        colony.found((0, 64, 0));
        colony.report(1, "BOT_test", (0.5, 64.0, 0.5), "idle");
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
    fn keeps_only_the_newest_depot_sites_and_square_chests_come_first() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 4);
        let mut state = colony.state.lock().unwrap();
        state.depot_sites = vec![(40, 64, 40), (50, 64, 40), (60, 64, 40)];
        state.depots.insert((40, 64, 40), Vec::new());
        retire_old_depot_sites(&mut state);
        assert_eq!(state.depot_sites, vec![(50, 64, 40), (60, 64, 40)]);
        assert_eq!(state.retired_depots, vec![(40, 64, 40)]);
        drop(state);
        // The retired chest takes no more deposits, but is still emptied, then forgotten.
        let near = (40.0, 64.0, 40.0);
        assert_ne!(colony.chest_for_deposit_near(near, 24.0), Some((40, 64, 40)));
        assert_eq!(colony.fullest_depot(), Some((40, 64, 40)));
        colony.record_chest((40, 64, 40), &[Stack::default(); 27]);
        assert_eq!(colony.fullest_depot(), None);
        // One stockpile chest is not enough for a drop-off chest yet; a second one is wanted.
        let world2 = flat_test_world();
        let fresh = colony_with_stockpile(&world2, 4);
        fresh.state.lock().unwrap().depot_sites = vec![(50, 64, 40)];
        assert_eq!(fresh.demand(&world2).depot, None);
        let second = fresh.square().unwrap().chest_sites[1];
        world2.set_block(second.0, second.1, second.2, Block::CHEST.default_state.id.as_u16());
        fresh.plan(&world2, false, false);
        assert_eq!(fresh.demand(&world2).depot, Some((50, 64, 40)));
    }

    #[test]
    fn tool_requests_follow_the_job_and_count_heads() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 4);
        colony.request_tool(1, Material::Axe);
        colony.request_tool(2, Material::Pickaxe);
        colony.request_tool(3, Material::Pickaxe);
        colony.sync_tool_request(1, Some(Material::Axe));
        colony.sync_tool_request(2, None);
        let demand = colony.demand(&world);
        assert_eq!(demand.tools.len(), 2);
        assert!(demand.tools.contains(&Material::Axe) && demand.tools.contains(&Material::Pickaxe));
        let chest = colony.square().unwrap().chest_sites[0];
        colony.record_chest(chest, &[Stack { item: pumpkin_data::item::Item::WOODEN_PICKAXE.id, count: 1 }]);
        assert!(!colony.demand(&world).tools.contains(&Material::Pickaxe));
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
        assert_eq!(count(&storage, Material::Chest), 6);
        assert_eq!(count(&storage, Material::Planks), count(&house, Material::Planks));
        assert!(count(&workshop, Material::Planks) < count(&house, Material::Planks));
    }

    /// Builds a whole building the way bots do: claims each step, walks from where the last one
    /// was done to where it's in reach, and does it. Returns the steps nobody could get to.
    fn build_all(world: &World, colony: &Colony) -> Vec<Step> {
        use crate::agent::{Goal, reached_at};
        let block = |material| {
            let block = match material {
                Material::WoodenStairs => &Block::OAK_STAIRS,
                Material::WoodenDoor => &Block::OAK_DOOR,
                Material::Chest => &Block::CHEST,
                Material::CraftingTable => &Block::CRAFTING_TABLE,
                Material::Cobblestone => &Block::COBBLESTONE,
                Material::Log => &Block::OAK_LOG,
                _ => &Block::OAK_PLANKS,
            };
            block.default_state.id.as_u16()
        };
        let mut at: Pos = (0, 64, 0);
        let mut failed = Vec::new();
        for _ in 0..2000 {
            let pos = (f64::from(at.0) + 0.5, f64::from(at.1), f64::from(at.2) + 0.5);
            let Some(job) = colony.claim_build(world, 1, pos, |_, _| true) else {
                break;
            };
            let target = job.step.pos;
            let avoid = colony.pending_blocks(world, job.plot);
            let goal = |view: &WorldView, p: Pos| reached_at(view, Goal::Reach(target), p, &avoid);
            let there = {
                let view = world.view();
                if goal(&view, at) {
                    Some(at)
                } else {
                    crate::pathfind::find_path(&view, at, target, 4000, |p| goal(&view, p))
                        .filter(|path| path.complete)
                        .and_then(|path| path.nodes.last().copied())
                }
            };
            let Some(there) = there else {
                failed.push(job.step);
                colony.fail_build(job);
                continue;
            };
            at = there;
            let state = match job.step.kind {
                StepKind::Clear => AIR,
                StepKind::Place(material, _) => block(material),
            };
            world.set_block(target.0, target.1, target.2, state);
            colony.release_build(job);
            // Whatever we stood on may be gone.
            while !world::has_collision(world.block(at.0, at.1 - 1, at.2)) {
                at.1 -= 1;
            }
        }
        failed
    }

    #[test]
    fn bots_can_reach_every_block_of_every_building() {
        for style in [Style::Grid, Style::Cottage] {
            for kind in [Building::House, Building::Workshop, Building::Storage] {
                for front in [Facing::North, Facing::East, Facing::South, Facing::West] {
                    let world = flat_test_world();
                    let colony = Colony::default();
                    colony.found((0, 64, 0));
                    colony.state.lock().unwrap().plots.push(Plot {
                        number: 1,
                        kind,
                        style,
                        origin: (3, 64, 3),
                        steps: resumed_steps(&world.view(), kind, style, (3, 64, 3), front),
                        scaffold: schematic::scaffold(style, kind, (3, 64, 3), front),
                        claims: Claims::default(),
                        finished: false,
                        resume: None,
                    });
                    let failed = build_all(&world, &colony);
                    let state = colony.state.lock().unwrap();
                    let view = world.view();
                    let steps = &state.plots[0].steps;
                    let done = steps.iter().filter(|s| s.is_done(&view)).count();
                    assert!(failed.is_empty(), "{style:?} {kind:?} facing {front:?}: {done} of {}, stuck on {failed:?}", steps.len());
                    assert_eq!(done, steps.len(), "{style:?} {kind:?} facing {front:?}");
                    assert!(state.plots[0].pending(&view).is_empty(), "the scaffold is down again");
                }
            }
        }
    }

    #[test]
    fn blocks_placed_where_a_plant_was_cleared_stay() {
        let world = flat_test_world();
        let (floor, front) = ((3, 64, 3), Facing::North);
        for x in 0..HOUSE_SIZE {
            for z in 0..HOUSE_SIZE {
                world.set_block(floor.0 + x, floor.1, floor.2 + z, Block::POPPY.default_state.id.as_u16());
            }
        }
        let colony = Colony::default();
        colony.found((0, 64, 0));
        let scaffold = schematic::scaffold(Style::Grid, Building::House, floor, front);
        colony.state.lock().unwrap().plots.push(Plot {
            number: 1,
            kind: Building::House,
            style: Style::Grid,
            origin: floor,
            steps: resumed_steps(&world.view(), Building::House, Style::Grid, floor, front),
            scaffold: scaffold.clone(),
            claims: Claims::default(),
            finished: false,
            resume: None,
        });
        let footing = Step { pos: (floor.0 + 1, floor.1, floor.2 + HOUSE_SIZE - 1), kind: StepKind::Clear };
        let job = BuildJob { plot: 1, step: footing };
        assert!(colony.build_wanted(&world, job), "the flower goes first");
        // The footing goes in, and a scaffold block on the floor inside.
        let cobble = Block::COBBLESTONE.default_state.id.as_u16();
        for p in [footing.pos, scaffold[0]] {
            world.set_block(p.0, p.1, p.2, cobble);
            let step = Step { pos: p, kind: StepKind::Clear };
            assert!(!colony.build_wanted(&world, BuildJob { plot: 1, step }), "{p:?} would be broken again");
        }
        world.set_block(footing.pos.0, footing.pos.1, footing.pos.2, Block::POPPY.default_state.id.as_u16());
        world.set_block(scaffold[0].0, scaffold[0].1, scaffold[0].2, Block::POPPY.default_state.id.as_u16());

        assert!(build_all(&world, &colony).is_empty());
        let state = colony.state.lock().unwrap();
        let view = world.view();
        assert!(state.plots[0].pending(&view).is_empty());
        assert!(scaffold.iter().all(|p| is_open(view.block(p.0, p.1, p.2))), "the scaffold is down again");
    }

    #[test]
    fn a_restart_leaves_the_door_that_is_in() {
        let world = flat_test_world();
        let (floor, front) = ((3, 64, 3), Facing::North);
        let (blocks, _) = schematic::plan(Building::House, floor, front);
        let planks = Block::OAK_PLANKS.default_state.id.as_u16();
        for b in &blocks {
            world.set_block(b.pos.0, b.pos.1, b.pos.2, planks);
        }
        // A door takes two blocks, though the plan only places the lower one.
        let door = blocks.iter().find(|b| b.material == Material::WoodenDoor).unwrap().pos;
        let oak_door = Block::OAK_DOOR.default_state.id.as_u16();
        world.set_block(door.0, door.1, door.2, oak_door);
        world.set_block(door.0, door.1 + 1, door.2, oak_door);

        let steps = resumed_steps(&world.view(), Building::House, Style::Grid, floor, front);
        let left: Vec<_> = steps.iter().filter(|s| !s.is_done(&world.view())).collect();
        assert!(left.is_empty(), "{left:?}");
        // Anything else in the doorway still goes.
        world.set_block(door.0, door.1 + 1, door.2, planks);
        let steps = resumed_steps(&world.view(), Building::House, Style::Grid, floor, front);
        assert!(steps.contains(&Step { pos: (door.0, door.1 + 1, door.2), kind: StepKind::Clear }));
    }

    #[test]
    fn a_restart_keeps_the_scaffold_while_the_roof_needs_it() {
        let world = flat_test_world();
        let (floor, front) = ((3, 64, 3), Facing::North);
        let planks = Block::OAK_PLANKS.default_state.id.as_u16();
        let scaffold = schematic::scaffold(Style::Grid, Building::House, floor, front);
        let (blocks, _) = schematic::plan(Building::House, floor, front);
        for p in blocks.iter().map(|b| b.pos).filter(|p| p.1 < floor.1 + schematic::SCAFFOLD_FROM).chain(scaffold.iter().copied()) {
            world.set_block(p.0, p.1, p.2, planks);
        }
        let plot = Plot {
            number: 1,
            kind: Building::House,
            style: Style::Grid,
            origin: floor,
            steps: resumed_steps(&world.view(), Building::House, Style::Grid, floor, front),
            scaffold: scaffold.clone(),
            claims: Claims::default(),
            finished: false,
            resume: None,
        };
        assert!(plot.pending(&world.view()).iter().all(|s| s.material().is_some() && !scaffold.contains(&s.pos)));
        for b in &blocks {
            world.set_block(b.pos.0, b.pos.1, b.pos.2, planks);
        }
        let left = plot.pending(&world.view());
        assert_eq!(left.len(), scaffold.len());
        assert!(left.iter().all(|s| s.kind == StepKind::Clear && scaffold.contains(&s.pos)));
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
        assert_eq!((chests.len(), tables.len()), (6, 2));
        for (kind, (origin, steps)) in [(Building::Storage, storage), (Building::Workshop, workshop)] {
            colony.state.lock().unwrap().plots.push(Plot {
                number: 90,
                kind,
                style: Style::Grid,
                origin,
                steps,
                scaffold: Vec::new(),
                claims: Claims::default(),
                finished: false,
                resume: None,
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
            state.farm = Some(Farm::new((3..7).flat_map(|x| (13..17).map(move |z| (x, y, z))).collect()));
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

    /// Covers the top of the test world with grass, so there is something to till.
    pub(super) fn grassland(world: &World) {
        for x in -15..31 {
            for z in -15..31 {
                world.set_block(x, 63, z, Block::GRASS_BLOCK.default_state.id.as_u16());
            }
        }
    }

    /// Carves a pond of water into the flat world, level with the ground at y = 63.
    pub(super) fn pond(world: &World, x: std::ops::Range<i32>, z: std::ops::Range<i32>) {
        for x in x {
            for z in z.clone() {
                world.set_block(x, 63, z, Block::WATER.default_state.id.as_u16());
            }
        }
    }

    #[test]
    fn picks_a_shore_with_room_over_a_puddle() {
        let world = flat_test_world();
        grassland(&world);
        // A single water block close to the square, and a real pond farther off.
        world.set_block(12, 63, 12, Block::WATER.default_state.id.as_u16());
        pond(&world, 24..28, 0..4);
        let colony = colony_with_stockpile(&world, 1);
        let mut state = colony.state.lock().unwrap();
        state.farm = None;
        lay_out_farm(&mut state, &world);
        let farm = state.farm.as_ref().unwrap();
        assert_eq!(farm.soil.len(), 16);
        // By the pond, all at the water's level.
        assert!(farm.soil.iter().all(|&(x, y, z)| y == 63 && (20..=31).contains(&x) && (-4..=8).contains(&z)));
    }

    #[test]
    fn shore_needs_open_sky_over_the_soil() {
        let world = flat_test_world();
        grassland(&world);
        pond(&world, 24..28, 0..4);
        // A roof over all the land around the pond.
        for x in 20..45 {
            for z in -10..15 {
                world.set_block(x, 66, z, Block::STONE.default_state.id.as_u16());
            }
        }
        let colony = colony_with_stockpile(&world, 1);
        let state = colony.state.lock().unwrap();
        let square = state.square.unwrap();
        assert!(best_shore(&state, &world.view(), square.table).is_none());
    }

    #[test]
    fn jobs_that_fail_rest_before_they_are_offered_again() {
        let world = flat_test_world();
        grassland(&world);
        let colony = colony_with_stockpile(&world, 1);
        let soil: Vec<Pos> = (3..7).map(|x| (x, 63, 13)).collect();
        colony.state.lock().unwrap().farm = Some(Farm::new(soil));
        let pos = (3.5, 64.0, 13.5);
        let job = colony.claim_farm(&world, 1, pos, (true, true), None).unwrap();
        colony.fail_farm(job);
        // The next job is a different block, not the one that just failed.
        let next = colony.claim_farm(&world, 1, pos, (true, true), None).unwrap();
        assert_ne!(next.soil(), job.soil());
        for x in 3..7 {
            colony.fail_farm(FarmJob::Till((x, 63, 13)));
        }
        assert!(colony.claim_farm(&world, 1, pos, (true, true), None).is_none());
        // Pauses grow with each failure, up to a cap.
        assert!(farm_pause(2) > farm_pause(1));
        assert_eq!(farm_pause(50), Duration::from_secs(300));
    }

    #[test]
    fn grass_over_soil_must_be_cleared_before_the_hoe() {
        let grass = Block::SHORT_GRASS.default_state.id.as_u16();
        assert!(needs_clearing(grass));
        assert!(!needs_clearing(AIR));
        // Generated terrain leaves cave air on the surface; it's air to the server too.
        assert!(!needs_clearing(Block::CAVE_AIR.default_state.id.as_u16()));
        assert!(!needs_clearing(Block::VOID_AIR.default_state.id.as_u16()));
        assert!(!is_clear_cover(Block::WATER.default_state.id.as_u16()));
        assert!(is_clear_cover(grass));
    }

    #[test]
    fn a_shore_field_stays_wet() {
        let world = flat_test_world();
        grassland(&world);
        pond(&world, 24..28, 0..4);
        let colony = colony_with_stockpile(&world, 1);
        let mut state = colony.state.lock().unwrap();
        state.farm = None;
        lay_out_farm(&mut state, &world);
        let view = world.view();
        let farm = state.farm.as_ref().unwrap();
        assert!(farm.soil.iter().all(|&s| is_hydrated(&view, s)), "{:?}", farm.soil);
    }

    #[test]
    fn soil_is_tilled_only_with_seeds_and_planted_straight_after() {
        let world = flat_test_world();
        grassland(&world);
        let colony = colony_with_stockpile(&world, 1);
        let soil: Vec<Pos> = (3..7).map(|x| (x, 63, 13)).collect();
        colony.state.lock().unwrap().farm = Some(Farm::new(soil));
        let pos = (3.5, 64.0, 12.5);
        // A hoe but no seeds: the farmland would only dry out again.
        assert_eq!(colony.claim_farm(&world, 1, pos, (true, false), None), None);
        let till = colony.claim_farm(&world, 1, pos, (true, true), None).unwrap();
        assert_eq!(till, FarmJob::Till((3, 63, 13)));
        colony.release_farm(till);
        // Once tilled, that block is planted next, even with another one nearer.
        world.set_block(3, 63, 13, Block::FARMLAND.default_state.id.as_u16());
        let from_far_end = (6.5, 64.0, 12.5);
        let next = colony.claim_farm(&world, 1, from_far_end, (true, true), Some((3, 63, 13)));
        assert_eq!(next, Some(FarmJob::Plant((3, 63, 13))));
        // Planted wheat needs nothing until it is ripe, then harvesting.
        world.set_block(3, 64, 13, Block::WHEAT.default_state.id.as_u16());
        assert_eq!(farm_need(&world.view(), (3, 63, 13)), None);
        world.set_block(3, 64, 13, Block::WHEAT.states[7].id.as_u16());
        assert_eq!(farm_need(&world.view(), (3, 63, 13)), Some(FarmJob::Harvest((3, 63, 13))));
    }

    #[test]
    fn seeds_are_gathered_while_bare_soil_lacks_them() {
        let world = flat_test_world();
        grassland(&world);
        let colony = colony_with_stockpile(&world, 1);
        colony.state.lock().unwrap().farm = Some(Farm::new((3..7).map(|x| (x, 63, 13)).collect()));
        colony.report_pockets(1, 20, vec![("stone_hoe", 1)]);
        colony.plan(&world, false, false);
        {
            let state = colony.state.lock().unwrap();
            let jobs = state.board.jobs();
            assert!(jobs.iter().any(|j| j.kind == JobKind::GatherSeeds));
            let till = jobs.iter().find(|j| matches!(j.kind, JobKind::Farm(FarmJob::Till(_)))).unwrap();
            assert!(till.blocked.as_deref().is_some_and(|why| why.contains("no seeds")), "{:?}", till.blocked);
        }
        // Seeds for every bare block: no more grass is broken, and tilling can start.
        colony.report_pockets(1, 20, vec![("stone_hoe", 1), ("wheat_seeds", 4)]);
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        let jobs = state.board.jobs();
        assert!(!jobs.iter().any(|j| j.kind == JobKind::GatherSeeds));
        assert!(jobs.iter().filter(|j| matches!(j.kind, JobKind::Farm(FarmJob::Till(_)))).all(|j| j.blocked.is_none()));
    }

    #[test]
    fn a_drop_off_chest_with_wheat_is_hauled() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 1);
        let depot = (20, 64, 20);
        let mut slots = vec![Stack::default(); 27];
        slots[0] = Stack { item: pumpkin_data::item::Item::WHEAT.id, count: 5 };
        colony.state.lock().unwrap().depots.insert(depot, slots);
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        assert!(state.board.jobs().iter().any(|j| j.kind == JobKind::Haul(depot)));
    }

    #[test]
    fn the_field_fence_leaves_a_walkable_gate_and_stays_out_of_the_water() {
        let world = world::flat_test_world_of(2);
        let colony = colony_with_stockpile(&world, 1);
        let square = colony.square().unwrap();
        // A field north of the square whose ring crosses a pond on its west side, and whose
        // middle gate cell (facing the square) is under water too.
        let soil: Vec<Pos> = (3..9).flat_map(|x| (-20..-16).map(move |z| (x, 63, z))).collect();
        // The ring runs from x 2 to 9 and z -21 to -16; the gate's middle is at x 5.
        let (gx, gz) = (5, -16);
        assert!((square.table.2 + 18).abs() > (square.table.0 - 5).abs() && square.table.2 > gz, "{square:?}");
        pond(&world, 0..3, -22..-14);
        world.set_block(gx, 63, gz, Block::WATER.default_state.id.as_u16());
        let depot = (9, 64, -18);
        {
            let mut state = colony.state.lock().unwrap();
            state.farm = Some(Farm::new(soil));
            state.depot_sites.push(depot);
            state.plots[0].finished = true;
        }
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        let plot = state.plots.iter().find(|p| p.kind == Building::FarmFence).unwrap();
        let fenced = |x: i32, z: i32| plot.steps.iter().any(|s| (s.pos.0, s.pos.2) == (x, z));
        let view = world.view();
        assert!(plot.steps.iter().all(|s| !is_water(view.block(s.pos.0, s.pos.1, s.pos.2))));
        assert!(!fenced(depot.0, depot.2));
        // The gate is on the side facing the square, beside the flooded middle, on dry ground.
        let gaps: Vec<i32> = (3..9).filter(|&x| !fenced(x, gz)).collect();
        assert!(gaps.iter().any(|&x| x != gx && can_stand(&view, (x, 64, gz))), "{gaps:?}");
    }

    /// A colony with a stockpile chest, a dug-out test quarry, and in the staircase's wall at
    /// x -11 a vein of iron five blocks long running away from the tunnel.
    pub(super) fn colony_with_ore(world: &World) -> Colony {
        let colony = colony_with_stockpile(world, 3);
        let quarry = test_quarry();
        dig_all(world, &quarry);
        let iron = Block::IRON_ORE.default_state.id.as_u16();
        for z in -5..=-1 {
            world.set_block(-11, 61, z, iron);
        }
        colony.state.lock().unwrap().quarry = Some(quarry);
        colony
    }

    #[test]
    fn ore_in_a_tunnel_wall_is_posted_and_its_vein_followed_but_not_beside_water() {
        let world = flat_test_world();
        let colony = colony_with_ore(&world);
        // Coal in the far wall of the staircase, with water behind it.
        world.set_block(-12, 62, 2, Block::COAL_ORE.default_state.id.as_u16());
        world.set_block(-12, 62, 3, Block::WATER.default_state.id.as_u16());
        colony.plan(&world, false, false);
        {
            let state = colony.state.lock().unwrap();
            // The vein is followed three blocks in, no further.
            for z in -4..=-1 {
                assert_eq!(state.ores.get(&(-11, 61, z)), Some(&Ore::Iron), "z {z}");
            }
            assert!(!state.ores.contains_key(&(-11, 61, -5)));
            assert_eq!(state.ores.get(&(-12, 62, 2)), Some(&Ore::Coal));
        }
        let jobs = board_kinds(&colony);
        let ore_jobs: Vec<_> = jobs.iter().filter(|(k, _)| matches!(k, JobKind::MineOre(..))).collect();
        // Only the block that shows is posted; the rest wait until it's mined.
        assert_eq!(ore_jobs.len(), 1, "{ore_jobs:?}");
        let (kind, why) = ore_jobs[0];
        assert_eq!(*kind, JobKind::MineOre((-11, 61, -1), Ore::Iron));
        // Iron takes a stone pickaxe, which nobody has: it says so, and one is to be crafted.
        assert!(why.as_deref().is_some_and(|w| w.contains("stone pickaxe")), "{why:?}");
        assert!(jobs.iter().any(|(k, _)| *k == JobKind::Craft(Material::StonePickaxe, 1)));
        // Mined, the next block of the vein shows and is posted in its turn.
        world.set_block(-11, 61, -1, AIR);
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        assert!(jobs.iter().any(|(k, _)| *k == JobKind::MineOre((-11, 61, -2), Ore::Iron)));
        assert!(!jobs.iter().any(|(k, _)| matches!(k, JobKind::MineOre((-11, 61, -1), _))));
        assert!(!colony.state.lock().unwrap().ores.contains_key(&(-11, 61, -1)));
    }

    #[test]
    fn a_vein_is_not_followed_down_into_a_pit() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let quarry = test_quarry();
        dig_all(&world, &quarry);
        // Ore under the floor of the step at x -11 (floor 60), and more below that.
        let coal = Block::COAL_ORE.default_state.id.as_u16();
        for y in 56..=59 {
            world.set_block(-11, y, 0, coal);
        }
        colony.state.lock().unwrap().quarry = Some(quarry);
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        assert!(state.ores.contains_key(&(-11, 59, 0)));
        assert!(!state.ores.contains_key(&(-11, 58, 0)), "only a block below the floor");
    }

    #[test]
    fn an_iron_pickaxe_wanted_posts_smelting_which_posts_mining_and_fuel() {
        let world = flat_test_world();
        let colony = colony_with_ore(&world);
        colony.pin_role(1, Some(Role::Miner));
        let square = colony.square().unwrap();
        let (t, chest) = (square.table, square.chest_sites[0]);
        world.set_block(t.0, t.1, t.2, Block::CRAFTING_TABLE.default_state.id.as_u16());
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        let why = |kind: JobKind| jobs.iter().find(|(k, _)| *k == kind).unwrap_or_else(|| panic!("no {kind:?} in {jobs:?}")).1.clone();
        // The miner wants an iron pickaxe, which waits for ingots...
        assert!(why(JobKind::Craft(Material::IronPickaxe, 1)).is_some_and(|w| w.contains("iron ingots")));
        // ...which are to be smelted, at a furnace there isn't yet...
        assert!(why(JobKind::Smelt(Material::IronIngot, 3)).is_some_and(|w| w.contains("no furnace")));
        let furnace_job = jobs.iter().find(|(k, _)| matches!(k, JobKind::Station(_, Material::Furnace))).expect("a furnace job");
        assert!(furnace_job.1.as_deref().is_some_and(|w| w.contains("cobblestone")), "{furnace_job:?}");
        // ...from raw iron, so the iron ore is the most urgent ore to mine.
        let urgency = |state: &ColonyState, kind: JobKind| state.board.get(kind.key()).map(|j| j.urgency);
        let iron = JobKind::MineOre((-11, 61, -1), Ore::Iron);
        assert_eq!(urgency(&colony.state.lock().unwrap(), iron), Some(1));

        // The furnace stands and there's raw iron, but nothing to burn: fuel is what it waits
        // for, and coal goes up the list.
        let JobKind::Station(site, _) = furnace_job.0 else { unreachable!() };
        world.set_block(site.0, site.1, site.2, Block::FURNACE.default_state.id.as_u16());
        world.set_block(-12, 62, 2, Block::COAL_ORE.default_state.id.as_u16());
        colony.record_chest(chest, &[Stack { item: Item::RAW_IRON.id, count: 3 }]);
        colony.plan(&world, false, false);
        assert_eq!(colony.furnace(), Some(site));
        let jobs = board_kinds(&colony);
        let smelt = jobs.iter().find(|(k, _)| matches!(k, JobKind::Smelt(Material::IronIngot, _))).expect("a smelt job");
        assert!(smelt.1.as_deref().is_some_and(|w| w.contains("fuel")), "{smelt:?}");
        let coal = JobKind::MineOre((-12, 62, 2), Ore::Coal);
        assert_eq!(urgency(&colony.state.lock().unwrap(), coal), Some(1));

        // Planks to burn: the smelting can go ahead.
        colony.record_chest(chest, &[Stack { item: Item::RAW_IRON.id, count: 3 }, Stack { item: Item::OAK_PLANKS.id, count: 8 }]);
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        let smelt = jobs.iter().find(|(k, _)| matches!(k, JobKind::Smelt(Material::IronIngot, _))).unwrap();
        assert_eq!(smelt.1, None);
        let snapshot = colony.snapshot(&world);
        assert_eq!(snapshot["furnace"], serde_json::json!([site.0, site.1, site.2]));
        assert!(snapshot["stock"].as_array().unwrap().iter().any(|r| r[0] == "raw iron" && r[1] == 3 && r[2] == "ores"));
    }

    #[test]
    fn torches_go_along_the_tunnels_and_are_not_dug_up() {
        let world = flat_test_world();
        let colony = colony_with_stockpile(&world, 3);
        let quarry = test_quarry();
        dig_all(&world, &quarry);
        colony.state.lock().unwrap().quarry = Some(quarry);
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        let torches: Vec<Pos> = jobs
            .iter()
            .filter_map(|(k, _)| match k {
                JobKind::Torch(p, WorkType::Mine) => Some(*p),
                _ => None,
            })
            .collect();
        // The top of the staircase, on its floor, and no torches anywhere: blocked, and a craft
        // job for them is up, itself waiting for coal.
        assert!(torches.contains(&(-14, 63, 0)), "{torches:?}");
        assert!(jobs.iter().any(|(k, why)| matches!(k, JobKind::Torch(..)) && why.is_some()));
        assert!(
            jobs.iter()
                .any(|(k, why)| *k == JobKind::Craft(Material::Torch, 8) && why.as_deref().is_some_and(|w| w.contains("coal")))
        );
        // A torch put down counts as dug, so the quarry doesn't dig it back up.
        world.set_block(-14, 63, 0, Block::TORCH.default_state.id.as_u16());
        let state = colony.state.lock().unwrap();
        let quarry = state.quarry.as_ref().unwrap();
        let view = world.view();
        let staircase = (quarry.layout.depth * 2 * QUARRY_HEADROOM) as usize;
        assert!(quarry.steps[..staircase].iter().all(|p| is_dug(view.block(p.0, p.1, p.2))));
        drop(view);
        assert!(!torch_sites(&state, &world.view()).iter().any(|(p, _)| *p == (-14, 63, 0)));
    }
}
