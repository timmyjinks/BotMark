//! One colony bot's brain: takes a role from the colony, picks work for it, walks there and
//! does it. Each tick it looks at what the bot senses and returns what the bot should do, which
//! the client carries out. Which job a bot takes lives in `roles` and `jobs`; this is how it's
//! done, and the reflexes every bot has whatever its job: getting out of water, digging out of
//! holes, eating, opening doors, stepping out of a builder's way, picking things up, emptying
//! full pockets, and handing back spare tools.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{Block, BlockStateId};

use crate::colony::{BuildJob, Colony, FarmJob, Role, StepKind, is_any_air, is_farmland, is_water_source, is_wheat, needs_clearing, step_support, support_face};
use crate::inventory::{HOTBAR_START, Inventory, MAIN_START, Stack};
use crate::jobs::JobKind;
use crate::pathfind::{self, Pos, can_stand, find_path, is_open, node_of};
use crate::recipes::{self, Ingredient, Material, Ore, Recipe};
use crate::world::{self, World};

/// The server allows 4.5 blocks plus one from the eyes to the nearest point of the block.
/// Measured to the block's middle, this stays inside that.
pub const REACH: f64 = 4.8;
pub const EYE_HEIGHT: f64 = 1.62;
/// The server's 5.5 to a block's nearest point, less a margin.
const DIG_REACH: f64 = 5.0;
/// How far from the eyes to a block's middle close work (digging, harvesting) is done: the
/// block beside or in front, a couple up or down, not one across the room.
const WORK_REACH: f64 = 3.2;
/// How far from the eyes the server follows a bucket's aim: 4.5 blocks, less a margin.
const BUCKET_REACH: f64 = 4.3;
const PATH_BUDGET: usize = 4000;
/// Ticks without reaching the next path node before the bot gives up on the path.
const STALL_TICKS: u32 = 50;
const MAX_REPLANS: u32 = 4;
/// Long trips are made of several partial paths; this many is too far.
const MAX_SEGMENTS: u32 = 20;
/// This close to a goal, a path that only leads away means the goal can't be reached.
const NEAR_GOAL: f64 = 12.0;
/// A task taking longer than this (two minutes) is stuck somehow, so the bot drops it.
const TASK_TIMEOUT: u32 = 2400;
/// How close (in blocks, either way) a tree must be for a bot to dig its way to it when no
/// path leads there.
const TUNNEL_REACH: i32 = 8;
/// Ticks of the timeout each path step earns back: a step takes about five ticks.
const STEP_CREDIT: u32 = 20;
/// Bots eat below this much food, out of 20.
pub const HUNGRY: u32 = 14;
/// Bots go and pick up items left lying this close.
const PICKUP_RANGE: f64 = 8.0;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// How long a bot's claim on a station site holds without being renewed.
const STATION_CLAIM: Duration = Duration::from_secs(15);
/// Ticks a bot rests after giving up on a station site, before it tries again.
const STATION_BACKOFF: u32 = 200;
/// Ticks one station may take, walking included, before the bot gives up on it.
const STATION_PATIENCE: u32 = 600;

/// Station sites (table, chests) being placed right now: who is at it, and until when.
static STATION_CLAIMS: Mutex<Vec<(Pos, u32, Instant)>> = Mutex::new(Vec::new());
/// Where every bot stands, so a placer can tell whether someone is in the way.
static BOT_POSITIONS: Mutex<Option<BotPositions>> = Mutex::new(None);
type BotPositions = HashMap<u32, (f64, f64, f64)>;

/// Claims `pos` for `bot`; false if another bot is placing there.
fn claim_station(pos: Pos, bot: u32) -> bool {
    let mut claims = STATION_CLAIMS.lock().unwrap();
    claims.retain(|&(_, _, until)| until > Instant::now());
    match claims.iter_mut().find(|(p, ..)| *p == pos) {
        Some((_, owner, until)) if *owner == bot => {
            *until = Instant::now() + STATION_CLAIM;
            true
        }
        Some(_) => false,
        None => {
            claims.push((pos, bot, Instant::now() + STATION_CLAIM));
            true
        }
    }
}

fn release_station(pos: Pos, bot: u32) {
    STATION_CLAIMS.lock().unwrap().retain(|&(p, owner, _)| !(p == pos && owner == bot));
}

/// Station sites other bots are placing at.
fn claimed_by_others(bot: u32) -> Vec<Pos> {
    let now = Instant::now();
    let claims = STATION_CLAIMS.lock().unwrap();
    claims.iter().filter(|&&(_, owner, until)| owner != bot && until > now).map(|&(p, ..)| p).collect()
}

/// Whether any bot but `bot` stands inside block `pos`.
fn someone_in(pos: Pos, bot: u32) -> bool {
    let positions = BOT_POSITIONS.lock().unwrap();
    positions
        .as_ref()
        .is_some_and(|all| all.iter().any(|(&id, &at)| id != bot && overlaps_bot(at, pos)))
}

pub struct Senses<'a> {
    pub world: &'a World,
    pub pos: (f64, f64, f64),
    pub on_ground: bool,
    pub in_water: bool,
    pub horizontal_collision: bool,
    pub inventory: &'a Inventory,
    pub food: u32,
}

impl Senses<'_> {
    pub fn eyes(&self) -> (f64, f64, f64) {
        (self.pos.0, self.pos.1 + EYE_HEIGHT, self.pos.2)
    }

    pub fn here(&self) -> Pos {
        node_of(self.pos.0, self.pos.1, self.pos.2)
    }

    /// Whether block `pos` is in reach to dig, measured like the server: to its nearest point.
    pub fn can_reach(&self, pos: Pos) -> bool {
        reach_distance(self.eyes(), pos) <= DIG_REACH
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickMode {
    Pickup,
    QuickMove,
    Swap,
    Throw,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Accelerate towards a horizontal direction, scaled by `speed` (0-1).
    Walk { dir_x: f64, dir_z: f64, speed: f64 },
    Jump,
    /// Let go of the surface and sink a little, to swim under something low.
    Sink,
    Look { yaw: f32, pitch: f32 },
    StartDig { pos: Pos, face: u8 },
    FinishDig { pos: Pos, face: u8 },
    Swing,
    SelectSlot(usize),
    /// Use the held item on a block: places blocks, tills soil, plants seeds, opens chests.
    /// `yaw` turns the bot first, for blocks that face the way it looks.
    UseOn {
        against: Pos,
        face: u8,
        cursor: (f32, f32, f32),
        yaw: Option<f32>,
    },
    /// Use the held item in the air, like eating.
    UseItem,
    /// Use the held item looking exactly this way, as a bucket needs: the server works out
    /// from the look what it takes water from or pours it onto. `Look` turns the head over
    /// several ticks, so it may not be there yet.
    UseAimed { yaw: f32, pitch: f32 },
    Click {
        window: i32,
        state_id: i32,
        slot: i16,
        button: i8,
        mode: ClickMode,
    },
    CloseWindow(i32),
    Chat(String),
}

#[derive(Clone, Copy, Debug)]
pub enum Goal {
    /// Stand at this block.
    At(Pos),
    /// Stand next to a tree trunk.
    Trunk(Pos),
    /// Stand where a block is in reach and in sight, without being in its way: for placing,
    /// and for chests, tables and furnaces.
    Reach(Pos),
    /// Stand close in front of a block, in sight of it, as a player digging or harvesting it
    /// would: never through a wall or from across the room.
    Work(Pos),
    /// Get out of the water onto anywhere dry.
    Dry,
}

pub struct Route {
    goal: Goal,
    nodes: Vec<Pos>,
    index: usize,
    complete: bool,
    stalled: u32,
    /// Paths that didn't get us there: stalled, or complete without arriving.
    replans: u32,
    segments: u32,
    /// The nearest to the goal any path of this trip set out from.
    best: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Dig {
    pub pos: Pos,
    face: u8,
    ticks: u32,
    needed: u32,
    finished: bool,
    attempts: u32,
}

/// What to put into and take out of a stockpile chest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Errand {
    /// Put everything in except what `keep` lists.
    pub deposit: bool,
    pub keep: Vec<(Material, u32)>,
    pub withdraw: Vec<(Material, u32)>,
    /// Withdraw only this wood of what comes in woods: the wood of the building it's for.
    pub wood: Option<crate::recipes::Wood>,
    /// Take everything the chest holds, as far as pockets allow.
    pub take_all: bool,
}

/// What a bot means to put in the furnace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FurnaceLoad {
    /// What goes in to be smelted, and how many more of it.
    pub input: Option<Material>,
    pub inputs: u32,
    /// What to burn: enough of it goes in for what's in the input slot.
    pub fuel: Option<Material>,
}

/// One move at the furnace, worked out from what its slots hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FurnaceMove {
    /// Shift-click what's done (slot 2) into our pockets.
    TakeOutput,
    /// Something else is in the input slot: take it out first.
    ClearInput,
    /// Put `count` from our pocket slot `from` (window 0 numbering) into furnace slot `to`
    /// (0 the input, 1 the fuel).
    Put { from: usize, to: usize, count: u32 },
}

/// The next move at the furnace, `None` once there's nothing more to do: the output comes out
/// first, then the input goes in, then the fuel it takes. The furnace's slots are 0 input,
/// 1 fuel and 2 output, as Pumpkin's furnace screen lays them out. Fuel only goes on top of the
/// same fuel; another kind already there is left to burn.
pub(crate) fn furnace_step(container: &[Stack], inventory: &Inventory, load: &FurnaceLoad) -> Option<FurnaceMove> {
    let slot = |i: usize| container.get(i).copied().unwrap_or_default();
    let (input, fuel, output) = (slot(0), slot(1), slot(2));
    if !output.is_empty() {
        return Some(FurnaceMove::TakeOutput);
    }
    // Our biggest stack of `material`, of the item already in the slot if it holds any.
    let source = |material: Material, there: Stack| {
        inventory
            .slots_with(|i| material.matches(i) && (there.is_empty() || i == there.item))
            .into_iter()
            .max_by_key(|&s| inventory.slot(s).count)
    };
    if let Some(material) = load.input
        && load.inputs > 0
    {
        if !input.is_empty() && !material.matches(input.item) {
            return Some(FurnaceMove::ClearInput);
        }
        if let Some(from) = source(material, input) {
            let count = load.inputs.min(u32::from(inventory.slot(from).count));
            return Some(FurnaceMove::Put { from, to: 0, count });
        }
    }
    let material = load.fuel?;
    if input.is_empty() || (!fuel.is_empty() && !material.matches(fuel.item)) {
        return None;
    }
    let from = source(material, fuel)?;
    let item = inventory.slot(from).item;
    let needed = recipes::fuel_for(item, u32::from(input.count)).saturating_sub(u32::from(fuel.count));
    let count = needed.min(u32::from(inventory.slot(from).count));
    (count > 0).then_some(FurnaceMove::Put { from, to: 1, count })
}

/// The pocket slots a deposit keeps: whole stacks of each kept material up to its amount, the
/// best tools first, so a bot hands in its old pickaxe and not the iron one it just fetched.
pub(crate) fn kept_slots(inventory: &Inventory, keep: &[(Material, u32)]) -> Vec<usize> {
    let mut kept: Vec<usize> = Vec::new();
    for &(material, n) in keep {
        let mut slots = inventory.slots_with(|i| material.matches(i));
        slots.retain(|s| !kept.contains(s));
        slots.sort_by_key(|&s| {
            let item = inventory.slot(s).item;
            std::cmp::Reverse(if Material::is_tool(item) { recipes::tier(item) } else { 0 })
        });
        let mut total = 0;
        for slot in slots {
            if total >= n {
                break;
            }
            total += u32::from(inventory.slot(slot).count);
            kept.push(slot);
        }
    }
    kept
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Travel,
    /// Waiting for the server to open the container, since this tick.
    Opening(u32),
    /// Clicks sent; waiting this many ticks for the server to apply them.
    Settling(u32),
    Working,
}

#[derive(Debug)]
pub enum Task {
    Idle { ticks: u32 },
    Wander { target: Pos },
    GetDry,
    /// `topped` once the bot has cut all it can reach of the trunk's top.
    Chop { tree: Pos, dig: Option<Dig>, topped: bool },
    Collect { at: Pos, ticks: u32, tree: Option<Pos> },
    /// Plant a sapling where a tree was felled.
    Plant { at: Pos, wait: u32, tries: u32 },
    Build { job: BuildJob, dig: Option<Dig>, wait: u32, attempts: u32 },
    Quarry { target: Pos, dig: Option<Dig> },
    /// Mine one block of ore found beside the quarry.
    Ore { target: Pos, ore: Ore, dig: Option<Dig> },
    Farm { job: FarmJob, dig: Option<Dig>, wait: u32, attempts: u32 },
    Seeds { target: Pos, dig: Option<Dig> },
    Chest { chest: Pos, errand: Errand, stage: Stage },
    Craft { recipe: Recipe, times: u32, table: Option<Pos>, stage: Stage, takes: u32 },
    PlaceStation { pos: Pos, material: Material, wait: u32, attempts: u32 },
    /// Take out what the furnace made and put in what `load` says. `rounds` counts the moves
    /// made, so a furnace that won't take them is given up on.
    Furnace { furnace: Pos, load: FurnaceLoad, stage: Stage, rounds: u32 },
    Eat { ticks: u32 },
    /// Dig steps up and out of a hole there's no path out of.
    Escape { dig: Option<Dig>, steps: u32, from: Pos },
}

impl Task {
    fn activity(&self) -> &'static str {
        match self {
            Self::Idle { .. } => "idle",
            Self::Wander { .. } => "wandering",
            Self::GetDry => "swimming ashore",
            Self::Chop { .. } | Self::Collect { tree: Some(_), .. } => "felling a tree",
            Self::Collect { .. } => "picking up",
            Self::Plant { .. } => "planting a sapling",
            Self::Build { .. } => "building",
            Self::Quarry { .. } => "quarrying",
            Self::Ore { .. } => "mining ore",
            Self::Furnace { .. } => "at the furnace",
            Self::Farm { .. } => "farming",
            Self::Seeds { .. } => "gathering seeds",
            Self::Chest { .. } => "at the stockpile",
            Self::Craft { .. } => "crafting",
            Self::PlaceStation { material: Material::Torch, .. } => "putting up a torch",
            Self::PlaceStation { .. } => "setting up the square",
            Self::Eat { .. } => "eating",
            Self::Escape { .. } => "digging out"
        }
    }
}

pub struct Agent {
    pub id: u32,
    /// The in-game username, shown in the control panel.
    pub name: String,
    pub role: Role,
    pub(crate) task: Task,
    route: Option<Route>,
    founded: bool,
    ticks: u64,
    /// Ticks spent on the current task.
    task_ticks: u32,
    /// Path searches in a row that found no way to go anywhere.
    pub(crate) stuck: u32,
    /// Ticks until we may try a door again, so one push doesn't open and shut it.
    door_cooldown: u32,
    /// The job we hold from the colony's board, if any.
    pub(crate) job: Option<JobKind>,
    /// Steps taken on it and ticks spent on it, to tell when it isn't getting anywhere.
    pub(crate) job_steps: u32,
    pub(crate) job_ticks: u32,
    /// How much of a craft job's material we carried when we took it, to tell what we made.
    pub(crate) job_start: u32,
    /// Why we last had nothing to do, so it's logged once rather than every time.
    pub(crate) idle_reason: Option<String>,
    /// Blocks other bots are about to build in or put a station on, to keep out of.
    keep_clear: Vec<Pos>,
    /// A leaf on the path being broken to walk through.
    clearing: Option<Dig>,
    /// The tree no path leads to, which we are digging a straight way to instead.
    tunneling: Option<Pos>,
    /// Blocks that wouldn't break while digging out of a hole, and the spot we were digging
    /// out of. Escapes from there try other ways first, so a block the server won't let go of
    /// doesn't hold the bot in the hole for good.
    escape_failed: Vec<Pos>,
    escape_spot: Option<Pos>,
}

impl Default for Agent {
    fn default() -> Self {
        Self::new()
    }
}

pub fn eye(pos: Pos) -> (f64, f64, f64) {
    (
        f64::from(pos.0) + 0.5,
        f64::from(pos.1) + EYE_HEIGHT,
        f64::from(pos.2) + 0.5,
    )
}

pub fn center(pos: Pos) -> (f64, f64, f64) {
    (
        f64::from(pos.0) + 0.5,
        f64::from(pos.1) + 0.5,
        f64::from(pos.2) + 0.5,
    )
}

/// Whether nothing is left to break at a block being dug: air of any kind, or water or lava.
/// Not `is_open`: grass and flowers are open (they can be walked through and built over), yet
/// breaking them is the point when gathering seeds or clearing soil for the hoe. Taking them
/// for already gone meant farmers never broke them, and "dug" the same grass forever.
fn broken(state: u16) -> bool {
    is_any_air(state) || BlockStateId::new_or_air(state).to_state().is_liquid()
}

/// The distance from `from` to the nearest point of block `pos`.
fn reach_distance(from: (f64, f64, f64), pos: Pos) -> f64 {
    let near = |v: f64, lo: i32| v.clamp(f64::from(lo), f64::from(lo) + 1.0);
    distance(from, (near(from.0, pos.0), near(from.1, pos.1), near(from.2, pos.2)))
}

pub fn distance(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt()
}

/// The yaw and pitch that look from `from` at `to`, in Minecraft's convention.
pub fn look_at(from: (f64, f64, f64), to: (f64, f64, f64)) -> (f32, f32) {
    let (dx, dy, dz) = (to.0 - from.0, to.1 - from.1, to.2 - from.2);
    let yaw = (-dx).atan2(dz).to_degrees();
    let pitch = -dy.atan2(dx.hypot(dz)).to_degrees();
    (yaw as f32, pitch as f32)
}

/// The face of block `pos` that looks towards `from`.
fn facing_face(pos: Pos, from: (f64, f64, f64)) -> u8 {
    let c = center(pos);
    let (dx, dy, dz) = (from.0 - c.0, from.1 - c.1, from.2 - c.2);
    if dy.abs() >= dx.abs() && dy.abs() >= dz.abs() {
        if dy > 0.0 { 1 } else { 0 }
    } else if dx.abs() >= dz.abs() {
        if dx > 0.0 { 5 } else { 4 }
    } else if dz > 0.0 {
        3
    } else {
        2
    }
}

/// Where on a block's face a click lands, relative to the block. Side clicks land low, so
/// stairs and slabs go in the right way up.
fn face_point(face: u8) -> (f32, f32, f32) {
    match face {
        0 => (0.5, 0.0, 0.5),
        1 => (0.5, 1.0, 0.5),
        2 => (0.5, 0.25, 0.0),
        3 => (0.5, 0.25, 1.0),
        4 => (0.0, 0.25, 0.5),
        _ => (1.0, 0.25, 0.5),
    }
}

fn tool_stack(item: u16) -> ItemStack {
    ItemStack::new(1, Item::from_id(item).unwrap_or(&Item::AIR))
}

/// How fast `item` breaks `state` and whether it gets the drops, like the server works it out.
fn dig_speed(state: u16, item: u16) -> (f32, bool) {
    let block_state = BlockStateId::new_or_air(state).to_state();
    let block = BlockStateId::new_or_air(state).to_block();
    let stack = tool_stack(item);
    let correct = !block_state.tool_required() || stack.is_correct_for_drops(block);
    (stack.get_speed(block), correct)
}

/// Ticks to break a block holding `item`. `None` if unbreakable.
pub fn dig_ticks(state: u16, item: u16) -> Option<u32> {
    let hardness = BlockStateId::new_or_air(state).to_block().hardness;
    if hardness < 0.0 {
        return None;
    }
    if hardness == 0.0 {
        return Some(1);
    }
    let (speed, correct) = dig_speed(state, item);
    let per_tick = speed / hardness / if correct { 30.0 } else { 100.0 };
    // One extra tick covers the server receiving the start a tick late.
    Some((1.0 / per_tick).ceil() as u32 + 1)
}

/// The best thing we carry to break `state` with, by how fast it gets the drops.
fn best_tool(inventory: &Inventory, state: u16) -> Option<usize> {
    inventory
        .best(|item| {
            let (speed, correct) = dig_speed(state, item);
            if correct { speed } else { speed / 10.0 }
        })
        .filter(|&(_, score)| score > 1.0)
        .map(|(slot, _)| slot)
}

/// Whether `state` drops anything when broken holding the best tool we carry.
pub fn can_harvest(inventory: &Inventory, state: u16) -> bool {
    let block_state = BlockStateId::new_or_air(state).to_state();
    !block_state.tool_required()
        || !inventory
            .slots_with(|item| dig_speed(state, item).1)
            .is_empty()
}

impl Agent {
    pub fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id,
            name: format!("BOT_{id}"),
            role: Role::Lumberjack,
            task: Task::Idle { ticks: 20 },
            route: None,
            founded: false,
            ticks: 0,
            task_ticks: 0,
            stuck: 0,
            door_cooldown: 0,
            job: None,
            job_steps: 0,
            job_ticks: 0,
            job_start: 0,
            idle_reason: None,
            keep_clear: Vec::new(),
            clearing: None,
            tunneling: None,
            escape_failed: Vec::new(),
            escape_spot: None,
        }
    }

    /// An agent already at work on `task`, for tests that drive it from outside.
    #[cfg(test)]
    pub(crate) fn at_work(task: Task) -> Self {
        Self { founded: true, task, ..Self::new() }
    }

    /// An agent that goes by the in-game username `name`.
    pub fn named(name: String) -> Self {
        Self { name, ..Self::new() }
    }

    /// The server moved us, so whatever path we were on no longer starts where we are.
    pub fn on_teleport(&mut self) {
        self.route = None;
    }

    /// Gives up the current task and its claims, e.g. when the bot died or left.
    pub fn abandon(&mut self) {
        self.clearing = None;
        self.tunneling = None;
        let colony = Colony::shared();
        if let Some(job) = self.job.take() {
            colony.release_job(self.id, &job);
            colony.report_job(self.id, None, None);
        }
        self.job_steps = 0;
        self.job_ticks = 0;
        match std::mem::replace(&mut self.task, Task::Idle { ticks: 40 }) {
            Task::Chop { tree, .. } | Task::Collect { tree: Some(tree), .. } => {
                colony.release_tree(tree, false);
            }
            Task::Build { job, .. } => colony.release_build(job),
            Task::Quarry { target, .. } => colony.release_dig(target),
            Task::Ore { target, ore, .. } => colony.release_ore(target, ore),
            Task::Farm { job, .. } => colony.release_farm(job),
            _ => {}
        }
        self.route = None;
    }

    pub fn leave(&mut self) {
        self.abandon();
        // Gone bots don't stand in anyone's way.
        if let Some(positions) = BOT_POSITIONS.lock().unwrap().as_mut() {
            positions.remove(&self.id);
        }
        STATION_CLAIMS.lock().unwrap().retain(|&(_, owner, _)| owner != self.id);
        Colony::shared().leave(self.id);
    }

    pub fn tick(&mut self, senses: &Senses) -> Vec<Action> {
        self.ticks += 1;
        let colony = Colony::shared();
        if self.ticks.is_multiple_of(10) {
            let (role, reassigned) = colony.report(self.id, &self.name, senses.pos, self.task.activity());
            self.role = role;
            if reassigned {
                // Told from the control panel to change jobs: start on the new one now.
                self.abandon();
                self.task = Task::Idle { ticks: 0 };
            }
        }
        if self.ticks.is_multiple_of(20) {
            let mut carrying: Vec<(&'static str, u32)> = Vec::new();
            for stack in (MAIN_START..HOTBAR_START + 9).map(|slot| senses.inventory.slot(slot)) {
                if stack.is_empty() {
                    continue;
                }
                let name = Item::from_id(stack.item).map_or("?", |i| i.registry_key);
                match carrying.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, count)) => *count += u32::from(stack.count),
                    None => carrying.push((name, u32::from(stack.count))),
                }
            }
            colony.report_pockets(self.id, senses.food, carrying);
        }
        if self.ticks.is_multiple_of(100) {
            let carried: Vec<String> = (MAIN_START..HOTBAR_START + 9)
                .map(|slot| senses.inventory.slot(slot))
                .filter(|stack| !stack.is_empty())
                .map(|stack| {
                    let name = Item::from_id(stack.item).map_or("?", |i| i.registry_key);
                    format!("{}x{name}", stack.count)
                })
                .collect();
            log::debug!(
                "Bot {} ({}) at {:.2?} ground={} water={} food={} carrying [{}] task={:?} route={:?}",
                self.id,
                self.role.name(),
                senses.pos,
                senses.on_ground,
                senses.in_water,
                senses.food,
                carried.join(" "),
                self.task,
                self.route
                    .as_ref()
                    .map(|r| (r.index, r.nodes.len(), r.nodes.get(r.index), r.stalled))
            );
        }
        let mut actions = Vec::new();
        if !self.founded && senses.on_ground && !senses.in_water {
            self.founded = true;
            colony.found(senses.here());
        }
        if self.ticks.is_multiple_of(100)
            && let Some(message) = colony.take_announcement()
        {
            actions.push(Action::Chat(message));
        }

        BOT_POSITIONS.lock().unwrap().get_or_insert_with(HashMap::new).insert(self.id, senses.pos);
        // Reflex: don't loiter where a block is about to go, a building's or a table's: the
        // server refuses to place a block into a player.
        if self.ticks.is_multiple_of(10) {
            self.keep_clear = claimed_by_others(self.id);
            self.keep_clear.extend(colony.place_reservations(self.id));
        }
        if matches!(self.task, Task::Idle { .. } | Task::Wander { .. } | Task::Eat { .. } | Task::Collect { .. })
            && let Some((site, step)) = step_off(senses.pos, &self.keep_clear)
        {
            if self.ticks.is_multiple_of(20) {
                log::debug!("Bot {} steps out of the way of the block going in at {site:?}", self.id);
            }
            actions.push(step);
        }
        if let Some(job) = self.job {
            self.job_ticks += 1;
            if self.ticks.is_multiple_of(100) {
                colony.refresh_job(self.id, &job);
            }
        }

        let before = std::mem::discriminant(&self.task);
        let task = std::mem::replace(&mut self.task, Task::Idle { ticks: 0 });
        self.task = match task {
            Task::Idle { ticks } if ticks > 0 => Task::Idle { ticks: ticks - 1 },
            Task::Idle { .. } => self.choose_task(senses, &mut actions),
            Task::Wander { target } => {
                match self.travel(senses, Goal::At(target), &[], &mut actions) {
                    Travel::Walking => Task::Wander { target },
                    _ => self.rest(),
                }
            }
            Task::GetDry => match self.travel(senses, Goal::Dry, &[], &mut actions) {
                Travel::Walking => Task::GetDry,
                _ => self.rest(),
            },
            Task::Chop { tree, dig, topped } => self.chop(senses, tree, dig, topped, &mut actions),
            Task::Collect { at, ticks, tree } => self.collect(senses, at, ticks, tree, &mut actions),
            Task::Plant { at, wait, tries } => self.plant(senses, at, wait, tries, &mut actions),
            Task::Build {
                job,
                dig,
                wait,
                attempts,
            } => self.build(senses, job, dig, wait, attempts, &mut actions),
            Task::Quarry { target, dig } => self.quarry(senses, target, dig, &mut actions),
            Task::Ore { target, ore, dig } => self.mine_ore(senses, target, ore, dig, &mut actions),
            Task::Furnace { furnace, load, stage, rounds } => self.tend_furnace(senses, furnace, load, stage, rounds, &mut actions),
            Task::Farm {
                job,
                dig,
                wait,
                attempts,
            } => self.farm(senses, job, dig, wait, attempts, &mut actions),
            Task::Seeds { target, dig } => self.seeds(senses, target, dig, &mut actions),
            Task::Chest {
                chest,
                errand,
                stage,
            } => self.chest(senses, chest, errand, stage, &mut actions),
            Task::Craft {
                recipe,
                times,
                table,
                stage,
                takes,
            } => self.craft(senses, recipe, times, table, stage, takes, &mut actions),
            Task::PlaceStation {
                pos,
                material,
                wait,
                attempts,
            } => self.place_station(senses, pos, material, wait, attempts, &mut actions),
            Task::Eat { ticks } => self.eat(senses, ticks, &mut actions),
            Task::Escape { dig, steps, from } => self.escape(senses, dig, steps, from, &mut actions),
        };

        // Keep the claim on our tree alive, or after CLAIM_TIMEOUT others crowd round it.
        if self.ticks.is_multiple_of(100)
            && let Task::Chop { tree, .. } | Task::Collect { tree: Some(tree), .. } = self.task
        {
            colony.refresh_tree(tree, self.id);
        }
        if std::mem::discriminant(&self.task) == before {
            self.task_ticks += 1;
            if self.task_ticks > TASK_TIMEOUT && !matches!(self.task, Task::Idle { .. }) {
                log::debug!("Bot {} gave up on {:?}", self.id, self.task);
                // A tree that can't be felled in all this time shouldn't be handed out again.
                let tree = match self.task {
                    Task::Chop { tree, .. } | Task::Collect { tree: Some(tree), .. } => {
                        self.tree_failed(senses, tree);
                        Some(tree)
                    }
                    _ => None,
                };
                // Nor should the job, for a while: one strike, so not again if it is that tree.
                if let Some(job) = self.job.take() {
                    if !matches!(job, JobKind::Chop(t) if Some(t) == tree) {
                        colony.end_job(self.id, &job, false);
                    }
                    colony.report_job(self.id, None, None);
                }
                if let Some(window) = senses.inventory.open.as_ref() {
                    actions.push(Action::CloseWindow(window.id));
                }
                self.abandon();
            }
        } else {
            self.task_ticks = 0;
        }
        actions
    }

    /// The reflexes every bot has, whatever its role and job, before it carries on working:
    /// get out of water or lava, dig out of a hole there's no path out of, close a window left
    /// open, drop junk, eat when hungry, empty full pockets, hand back spare tools, and pick up
    /// what was left lying near by. (Opening doors on the way is part of `travel`, and stepping
    /// off a block someone is about to build is in `tick`.) `None` if none of them is needed.
    pub(crate) fn reflexes(&mut self, senses: &Senses, actions: &mut Vec<Action>) -> Option<Task> {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        if senses.in_water {
            log::debug!("Bot {} is in water or lava at {:?}; getting out", self.id, senses.here());
            return Some(Task::GetDry);
        }
        if self.stuck >= 6 {
            log::debug!("Bot {} is stuck at {:?}; digging out", self.id, senses.here());
            return Some(Task::Escape {
                dig: None,
                steps: 0,
                from: senses.here(),
            });
        }
        if let Some(window) = inventory.open.as_ref() {
            actions.push(Action::CloseWindow(window.id));
            return Some(self.rest());
        }
        // Drop what nobody uses, so pockets don't fill with dirt and flowers.
        // Farmers levelling a plot fill its dips with the dirt they dig.
        let keeps_dirt = self.role == Role::Farmer && colony.dirt_wanted();
        let junk = |i: u16| !crate::roles::is_useful(i) && !(keeps_dirt && Material::Dirt.matches(i));
        if let Some(&junk) = inventory.slots_with(junk).first() {
            actions.push(Action::Click {
                window: 0,
                state_id: inventory.state_id,
                slot: junk as i16,
                button: 1,
                mode: ClickMode::Throw,
            });
            return Some(Task::Idle { ticks: 2 });
        }
        if senses.food < HUNGRY {
            if inventory.count(Material::is_food) > 0 {
                log::debug!("Bot {} is hungry ({}/20); eating", self.id, senses.food);
                return Some(Task::Eat { ticks: 0 });
            }
            if let Some(chest) = colony.chest_with(Material::Bread) {
                log::debug!("Bot {} is hungry ({}/20); fetching bread from {chest:?}", self.id, senses.food);
                return Some(self.errand(chest, Errand {
                    withdraw: vec![(Material::Bread, 4)],
                    ..Errand::default()
                }));
            }
        }
        // Pockets full: nothing more can be picked up, so take it all home first.
        if inventory.free_slots() < 2 {
            let near = matches!(self.role, Role::Lumberjack | Role::Miner | Role::Farmer);
            if let Some(task) = self.deliver(senses, near) {
                log::debug!("Bot {}'s pockets are full; taking them to a chest", self.id);
                return Some(task);
            }
        }
        // Spare tools go to the stockpile, not into pockets where nobody can use them.
        let job_tool = self.job.as_ref().and_then(crate::roles::tool_needed);
        if crate::roles::carries_spare_tools(inventory, self.role, job_tool)
            && let Some(task) = self.deliver(senses, false)
        {
            log::debug!("Bot {} hands its spare tools in", self.id);
            return Some(task);
        }
        // Stone or logs left lying near by: go and stand there to pick them up.
        if inventory.free_slots() >= 4
            && let Some(at) = colony.claim_drop(senses.pos, PICKUP_RANGE)
        {
            let spot = {
                let view = senses.world.view();
                (at.1 - 3..=at.1).rev().map(|y| (at.0, y, at.2)).find(|&p| can_stand(&view, p))
            };
            if let Some(spot) = spot {
                log::debug!("Bot {} picks up what was left lying at {at:?}", self.id);
                return Some(Task::Collect {
                    at: spot,
                    ticks: 10,
                    tree: None,
                });
            }
        }
        None
    }

    pub(crate) fn rest(&mut self) -> Task {
        self.route = None;
        Task::Idle {
            ticks: rand::random_range(5..20),
        }
    }

    /// Holds an item `matches` accepts, swapping it into the hotbar if needed. Returns
    /// whether it is in hand now; if not, the actions to get it there were queued.
    fn hold(
        &self,
        inventory: &Inventory,
        matches: impl Fn(u16) -> bool,
        actions: &mut Vec<Action>,
    ) -> bool {
        if !inventory.held().is_empty() && matches(inventory.held().item) {
            return true;
        }
        if let Some(slot) = inventory.hotbar_slot(&matches) {
            actions.push(Action::SelectSlot(slot));
            return false;
        }
        if let Some(&slot) = inventory.slots_with(&matches).first() {
            // From the main inventory into the selected hotbar slot.
            actions.push(Action::Click {
                window: 0,
                state_id: inventory.state_id,
                slot: slot as i16,
                button: inventory.selected as i8,
                mode: ClickMode::Swap,
            });
        }
        false
    }

    fn hold_slot(&self, inventory: &Inventory, slot: usize, actions: &mut Vec<Action>) -> bool {
        if slot == HOTBAR_START + inventory.selected {
            return true;
        }
        if slot >= HOTBAR_START {
            actions.push(Action::SelectSlot(slot - HOTBAR_START));
        } else {
            actions.push(Action::Click {
                window: 0,
                state_id: inventory.state_id,
                slot: slot as i16,
                button: inventory.selected as i8,
                mode: ClickMode::Swap,
            });
        }
        false
    }

    pub(crate) fn new_dig(&self, senses: &Senses, pos: Pos) -> Option<Dig> {
        let state = senses.world.block(pos.0, pos.1, pos.2);
        let tool = best_tool(senses.inventory, state)
            .map_or(senses.inventory.held().item, |slot| senses.inventory.slot(slot).item);
        let needed = dig_ticks(state, tool)?;
        Some(Dig {
            pos,
            face: facing_face(pos, senses.eyes()),
            ticks: 0,
            needed,
            finished: false,
            attempts: 0,
        })
    }

    fn dig(&mut self, senses: &Senses, mut dig: Dig, actions: &mut Vec<Action>) -> DigResult {
        let (yaw, pitch) = look_at(senses.eyes(), center(dig.pos));
        actions.push(Action::Look { yaw, pitch });

        let state = senses.world.block(dig.pos.0, dig.pos.1, dig.pos.2);
        if broken(state) {
            return DigResult::Done;
        }
        // Mining in the air is five times slower on the server.
        if !senses.on_ground && !senses.in_water {
            return DigResult::Digging(dig);
        }
        if dig.ticks == 0 {
            // Take out the best tool first, and work out the time with it.
            if let Some(slot) = best_tool(senses.inventory, state)
                && !self.hold_slot(senses.inventory, slot, actions)
            {
                return DigResult::Digging(dig);
            }
            let Some(needed) = dig_ticks(state, senses.inventory.held().item) else {
                return DigResult::Failed;
            };
            dig.needed = needed;
            actions.push(Action::StartDig {
                pos: dig.pos,
                face: dig.face,
            });
        }
        dig.ticks += 1;
        if dig.ticks.is_multiple_of(4) && !dig.finished {
            actions.push(Action::Swing);
        }
        if !dig.finished && dig.ticks >= dig.needed {
            // An instant break needs nothing more than the start.
            if dig.needed > 2 {
                actions.push(Action::FinishDig {
                    pos: dig.pos,
                    face: dig.face,
                });
            }
            dig.finished = true;
        }
        // Give the server a second to tell us the block is gone. A busy server ticks slower
        // than we do and can get the finish before it counts the block as dug, so first finish
        // again without starting over: a new start would set its count back to nothing.
        if dig.finished && dig.ticks >= dig.needed + 20 {
            dig.attempts += 1;
            match dig.attempts {
                1 => {
                    actions.push(Action::FinishDig {
                        pos: dig.pos,
                        face: dig.face,
                    });
                    dig.ticks = dig.needed;
                }
                2 => {
                    dig.ticks = 0;
                    dig.finished = false;
                }
                _ => {
                    log::debug!(
                        "Bot {} couldn't break {} at {:?} holding {} (on ground {}, {} ticks a try, eyes {:.2} away)",
                        self.id,
                        BlockStateId::new_or_air(state).to_block().name,
                        dig.pos,
                        Item::from_id(senses.inventory.held().item).map_or("nothing", |i| i.registry_key),
                        senses.on_ground,
                        dig.needed,
                        reach_distance(senses.eyes(), dig.pos),
                    );
                    return DigResult::Failed;
                }
            }
        }
        DigResult::Digging(dig)
    }

    /// Uses the held item on `target`'s neighbour, which places blocks into `target`. Returns
    /// false if nothing is there to place against.
    fn use_on(
        &self,
        senses: &Senses,
        target: Pos,
        yaw: Option<f32>,
        upright: bool,
        actions: &mut Vec<Action>,
    ) -> bool {
        let Some(support) = support_face(&senses.world.view(), target, !upright) else {
            return false;
        };
        self.use_against(senses, support, yaw, actions);
        true
    }

    /// Uses the held item on face `face` of block `against`, looking along `yaw` if given.
    fn use_against(&self, senses: &Senses, (against, face): (Pos, u8), yaw: Option<f32>, actions: &mut Vec<Action>) {
        let cursor = face_point(face);
        let point = (
            f64::from(against.0) + f64::from(cursor.0),
            f64::from(against.1) + f64::from(cursor.1),
            f64::from(against.2) + f64::from(cursor.2),
        );
        let (look_yaw, pitch) = look_at(senses.eyes(), point);
        actions.push(Action::Look {
            yaw: yaw.unwrap_or(look_yaw),
            pitch,
        });
        actions.push(Action::UseOn {
            against,
            face,
            cursor,
            yaw,
        });
        actions.push(Action::Swing);
    }

    /// Uses the held item on the top of block `pos`, like a hoe on soil or seeds on farmland.
    fn use_on_top(&self, senses: &Senses, pos: Pos, actions: &mut Vec<Action>) {
        let (yaw, pitch) = look_at(senses.eyes(), (f64::from(pos.0) + 0.5, f64::from(pos.1) + 1.0, f64::from(pos.2) + 0.5));
        actions.push(Action::Look { yaw, pitch });
        actions.push(Action::UseOn {
            against: pos,
            face: 1,
            cursor: (0.5, 1.0, 0.5),
            yaw: None,
        });
        actions.push(Action::Swing);
    }

    // --- Tasks ---

    /// No path leads to `tree`: if it's close, dig a straight way to it instead.
    fn start_tunnel(&mut self, senses: &Senses, tree: Pos, topped: bool, actions: &mut Vec<Action>) -> Task {
        let here = senses.here();
        if (tree.0 - here.0).abs().max((tree.2 - here.2).abs()) > TUNNEL_REACH || (tree.1 - here.1).abs() > 3 {
            self.tree_failed(senses, tree);
            return self.rest();
        }
        log::debug!("Bot {} digs a way to the tree at {tree:?} from {here:?}", self.id);
        self.tunneling = Some(tree);
        self.tunnel_toward(senses, tree, topped, actions)
    }

    /// One step of a straight way to `tree`: break what fills the next block towards it (head
    /// height first), then step in. Gives the tree up on anything that isn't natural ground,
    /// leaves or wood, or with nothing to stand on.
    fn tunnel_toward(&mut self, senses: &Senses, tree: Pos, topped: bool, actions: &mut Vec<Action>) -> Task {
        let here = senses.here();
        let (dx, dz) = (tree.0 - here.0, tree.2 - here.2);
        // Straight along the longer way first: no diagonal steps, which need both sides open.
        let step = if dx.abs() >= dz.abs() { (here.0 + dx.signum(), here.1, here.2) } else { (here.0, here.1, here.2 + dz.signum()) };
        let give_up = |agent: &mut Self| {
            agent.tunneling = None;
            agent.tree_failed(senses, tree);
            agent.rest()
        };
        if (step.0, step.2) == (tree.0, tree.2) || !senses.on_ground {
            // Next to it already, but not at a height to cut it from: nothing more to dig.
            return if senses.on_ground { give_up(self) } else { Task::Chop { tree, dig: None, topped } };
        }
        let (blocker, ground_ok) = {
            let view = senses.world.view();
            let head = (step.0, step.1 + 1, step.2);
            let blocker = [head, step].into_iter().find(|&c| world::has_collision(view.block(c.0, c.1, c.2)));
            let below = view.block(step.0, step.1 - 1, step.2);
            (blocker.map(|c| (c, view.block(c.0, c.1, c.2))), world::has_collision(below) && !pathfind::is_water(below))
        };
        if let Some((cell, state)) = blocker {
            if !clearable(state) || !senses.can_reach(cell) {
                return give_up(self);
            }
            return match self.new_dig(senses, cell) {
                Some(dig) => Task::Chop { tree, dig: Some(dig), topped },
                None => give_up(self),
            };
        }
        if !ground_ok {
            return give_up(self);
        }
        match self.travel(senses, Goal::At(step), &[], actions) {
            Travel::Walking | Travel::Arrived => Task::Chop { tree, dig: None, topped },
            Travel::Failed => give_up(self),
        }
    }

    /// Gives up on `tree`, logging what stands round its trunk: the server says nothing, so
    /// this is what there is to go on when lumberjacks can't get at trees.
    fn tree_failed(&self, senses: &Senses, tree: Pos) {
        let report = tree_report(&senses.world.view(), tree);
        log::debug!("Bot {} can't fell the tree at {tree:?} from {:?}; round the trunk: {report}", self.id, senses.here());
        Colony::shared().tree_failed(tree);
    }

    fn chop(&mut self, senses: &Senses, tree: Pos, dig: Option<Dig>, topped: bool, actions: &mut Vec<Action>) -> Task {
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Chop { tree, dig: Some(dig), topped },
                DigResult::Done => Task::Chop { tree, dig: None, topped },
                DigResult::Failed => {
                    self.tree_failed(senses, tree);
                    self.rest()
                }
            };
        }

        // The trunk, bottom up. Cut logs leave gaps, so look all the way up.
        let (logs, base_there) = {
            let view = senses.world.view();
            let logs: Vec<Pos> = (1..20)
                .map(|dy| (tree.0, tree.1 + dy, tree.2))
                .filter(|&(x, y, z)| world::is_log(view.block(x, y, z)))
                .collect();
            (logs, world::is_log(view.block(tree.0, tree.1, tree.2)))
        };
        let stump_top = (tree.0, tree.1 + 1, tree.2);
        let here = senses.here();
        let on_stump = here == stump_top && senses.on_ground;
        let beside = !on_stump
            && senses.on_ground
            && reached(&senses.world.view(), Goal::Trunk(tree), here, senses.pos, &[]);

        // Fell what we can reach from where we stand, lowest first.
        if (on_stump || beside)
            && let Some(&log) = logs
                .iter()
                .find(|&&log| senses.can_reach(log) && in_sight(&senses.world.view(), senses.eyes(), log))
        {
            return match self.new_dig(senses, log) {
                Some(dig) => Task::Chop { tree, dig: Some(dig), topped },
                None => {
                    self.tree_failed(senses, tree);
                    self.rest()
                }
            };
        }
        // A log in reach but hidden: break whatever is in the straight line to it, then cut it.
        if on_stump || beside {
            self.tunneling = None;
            let blocker = {
                let view = senses.world.view();
                logs.iter()
                    .copied()
                    .find(|&log| senses.can_reach(log))
                    .and_then(|log| first_in_the_way(&view, senses.eyes(), log))
                    .filter(|&b| clearable(view.block(b.0, b.1, b.2)) && senses.can_reach(b))
            };
            if let Some(block) = blocker
                && let Some(dig) = self.new_dig(senses, block)
            {
                log::debug!("Bot {} clears {block:?} out of the line to the tree at {tree:?}", self.id);
                return Task::Chop { tree, dig: Some(dig), topped };
            }
        }
        // Leaves wrapped round the trunk hide the logs behind them: break the leaves in the way
        // of the lowest log in reach, as a player would.
        let hiding_leaf = || {
            let log = logs.iter().copied().find(|&log| senses.can_reach(log))?;
            leaf_to_break(senses, neighbours6(log))
        };
        if on_stump {
            if let Some(leaf) = hiding_leaf() {
                return self.clear_leaf(senses, tree, leaf, topped);
            }
            // Whatever is still up there is out of reach even from the stump.
            return self.take_stump(senses, tree, base_there, actions);
        }
        if !beside && self.tunneling == Some(tree) {
            return self.tunnel_toward(senses, tree, topped, actions);
        }
        if !beside {
            // Leaves where we'd stand beside the trunk: walk up to them and break them.
            // Bound first: in an `if let`, the view would be held through the walk below, and
            // `travel` takes the world's read lock again. With a block update waiting to
            // write, that second read never comes, and every bot freezes.
            let leaf = blocking_leaf(&senses.world.view(), tree, here);
            if let Some(leaf) = leaf {
                return match self.travel(senses, Goal::Work(leaf), &[], actions) {
                    Travel::Walking => Task::Chop { tree, dig: None, topped },
                    Travel::Arrived => self.clear_leaf(senses, tree, leaf, topped),
                    Travel::Failed => self.start_tunnel(senses, tree, topped, actions),
                };
            }
            return match self.travel(senses, Goal::Trunk(tree), &[], actions) {
                Travel::Walking => Task::Chop { tree, dig: None, topped },
                Travel::Arrived => Task::Chop { tree, dig: None, topped },
                Travel::Failed => self.start_tunnel(senses, tree, topped, actions),
            };
        }
        // Beside the trunk with its logs hidden behind leaves: break those first. Walking off
        // to climb the stump instead took bots out of the spot beside it, then back, and so on
        // across the block's edge until the task timed out.
        if let Some(leaf) = hiding_leaf() {
            return self.clear_leaf(senses, tree, leaf, topped);
        }
        // The rest is too high from the ground: stand on the stump, a block higher.
        if !topped && !logs.is_empty() && base_there {
            let head = (stump_top.0, stump_top.1 + 1, stump_top.2);
            if let Some(leaf) = leaf_to_break(senses, [stump_top, head]) {
                return self.clear_leaf(senses, tree, leaf, topped);
            }
            let (stump_free, launches) = {
                let view = senses.world.view();
                (can_stand(&view, stump_top), launch_spots(&view, tree))
            };
            if stump_free {
                // Jumping onto the stump needs head room: leaves over the spot beside it,
                // where a canopy hangs low, have to go first.
                let overhead = |spot: Pos| (spot.0, spot.1 + 2, spot.2);
                let open = launches.iter().any(|&(_, clear)| clear);
                if !open && let Some(&(spot, _)) = launches.iter().min_by_key(|(spot, _)| {
                    (spot.0 - here.0).abs() + (spot.2 - here.2).abs() + (spot.1 - here.1).abs()
                }) {
                    if spot != here {
                        return match self.travel(senses, Goal::At(spot), &[], actions) {
                            Travel::Walking | Travel::Arrived => Task::Chop { tree, dig: None, topped },
                            Travel::Failed => Task::Chop { tree, dig: None, topped: true },
                        };
                    }
                    return match leaf_to_break(senses, [overhead(spot)]) {
                        Some(leaf) => self.clear_leaf(senses, tree, leaf, topped),
                        // Not leaves, or not to be got at: leave the top, take the stump.
                        None => Task::Chop { tree, dig: None, topped: true },
                    };
                }
                return match self.travel(senses, Goal::At(stump_top), &[], actions) {
                    Travel::Walking | Travel::Arrived => Task::Chop { tree, dig: None, topped },
                    // Can't get up there: leave the top, take the stump.
                    Travel::Failed => Task::Chop { tree, dig: None, topped: true },
                };
            }
        }
        // Stuck on the ground: what can be seen once the leaves go is still worth cutting.
        if let Some(leaf) = hiding_leaf() {
            return self.clear_leaf(senses, tree, leaf, topped);
        }
        self.take_stump(senses, tree, base_there, actions)
    }

    /// Starts breaking `leaf`, which is in the way of felling `tree`.
    fn clear_leaf(&mut self, senses: &Senses, tree: Pos, leaf: Pos, topped: bool) -> Task {
        log::debug!("Bot {} breaks leaves at {leaf:?} to get at the tree at {tree:?}", self.id);
        match self.new_dig(senses, leaf) {
            Some(dig) => Task::Chop { tree, dig: Some(dig), topped },
            None => {
                self.tree_failed(senses, tree);
                self.rest()
            }
        }
    }

    /// Steps off the stump and cuts it, then picks up what fell.
    fn take_stump(&mut self, senses: &Senses, tree: Pos, base_there: bool, actions: &mut Vec<Action>) -> Task {
        if !base_there {
            self.route = None;
            return Task::Collect {
                at: tree,
                ticks: 30,
                tree: Some(tree),
            };
        }
        match self.travel(senses, Goal::Trunk(tree), &[], actions) {
            Travel::Walking => Task::Chop { tree, dig: None, topped: true },
            Travel::Failed => {
                self.tree_failed(senses, tree);
                self.rest()
            }
            Travel::Arrived => match self.new_dig(senses, tree) {
                Some(dig) => Task::Chop { tree, dig: Some(dig), topped: true },
                None => self.rest(),
            },
        }
    }

    /// Stands at `at` a while to pick up what dropped there, then replants a felled tree.
    fn collect(&mut self, senses: &Senses, at: Pos, ticks: u32, tree: Option<Pos>, actions: &mut Vec<Action>) -> Task {
        match self.travel(senses, Goal::At(at), &[], actions) {
            Travel::Walking => Task::Collect { at, ticks, tree },
            Travel::Arrived | Travel::Failed if ticks > 0 => Task::Collect {
                at,
                ticks: ticks - 1,
                tree,
            },
            Travel::Arrived | Travel::Failed => {
                if let Some(tree) = tree {
                    Colony::shared().release_tree(tree, true);
                    if Colony::shared().may_replant(tree.0, tree.2) && self.can_replant(senses, tree) {
                        self.route = None;
                        return Task::Plant { at: tree, wait: 0, tries: 0 };
                    }
                }
                self.rest()
            }
        }
    }

    /// Whether a sapling we carry can go at `at`: on soil, not crowding another tree or
    /// sapling. (Whether the town wants trees there is the colony's to say.)
    fn can_replant(&self, senses: &Senses, at: Pos) -> bool {
        let has_sapling = !senses.inventory.slots_with(|i| Material::Sapling.matches(i)).is_empty();
        has_sapling && plantable(&senses.world.view(), at)
    }

    /// Plants a sapling at `at`, where a tree stood outside the town, so the forest grows
    /// back: from beside the spot, in reach and in sight of the soil, like a player. `wait` counts down after each
    /// try for the server to show the sapling; `tries` gives up on a spot that won't take one.
    fn plant(&mut self, senses: &Senses, at: Pos, wait: u32, tries: u32, actions: &mut Vec<Action>) -> Task {
        let state = senses.world.block(at.0, at.1, at.2);
        if is_sapling(state) {
            log::debug!("Bot {} replanted the tree at {at:?}", self.id);
            return self.rest();
        }
        if tries >= 3 || !self.can_replant(senses, at) {
            if tries > 0 {
                log::debug!("Bot {} couldn't replant at {at:?}", self.id);
            }
            return self.rest();
        }
        let soil = (at.0, at.1 - 1, at.2);
        // Off the spot itself: Goal::Work never stands right on top of the block it works.
        match self.travel(senses, Goal::Work(soil), &[], actions) {
            Travel::Walking => Task::Plant { at, wait, tries },
            Travel::Failed => self.rest(),
            Travel::Arrived if wait > 0 => Task::Plant { at, wait: wait - 1, tries },
            Travel::Arrived => {
                if !self.hold(senses.inventory, |i| Material::Sapling.matches(i), actions) {
                    return Task::Plant { at, wait: 2, tries };
                }
                self.use_on_top(senses, soil, actions);
                Task::Plant { at, wait: 20, tries: tries + 1 }
            }
        }
    }

    fn build(
        &mut self,
        senses: &Senses,
        job: BuildJob,
        dig: Option<Dig>,
        wait: u32,
        attempts: u32,
        actions: &mut Vec<Action>,
    ) -> Task {
        let colony = Colony::shared();
        let target = job.step.pos;
        let state = senses.world.block(target.0, target.1, target.2);
        let done = match job.step.kind {
            // Or the block it made way for is in: that one stays.
            StepKind::Clear => is_open(state) || !colony.build_wanted(senses.world, job),
            StepKind::Place(..) => !is_open(state),
        };
        if done {
            colony.release_build(job);
            // Keep building straight away while we have materials.
            return match colony.claim_build(senses.world, self.id, senses.pos, |m, wood| {
                senses.inventory.count(|i| m.matches_wood(i, wood)) > 0
            }) {
                Some(next) => self.start_build(next),
                None => self.rest(),
            };
        }

        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Build {
                    job,
                    dig: Some(dig),
                    wait,
                    attempts,
                },
                DigResult::Done => Task::Build {
                    job,
                    dig: None,
                    wait: 0,
                    attempts,
                },
                DigResult::Failed => {
                    colony.fail_build(job);
                    self.rest()
                }
            };
        }

        if wait > 0 {
            // Waiting to see the block we placed show up.
            return Task::Build {
                job,
                dig: None,
                wait: wait - 1,
                attempts,
            };
        }
        if attempts >= 3 {
            log::debug!("Bot {} couldn't do {:?}", self.id, job.step);
            colony.fail_build(job);
            return self.rest();
        }

        let avoid = colony.pending_blocks(senses.world, job.plot);
        match self.travel(senses, Goal::Reach(target), &avoid, actions) {
            Travel::Walking => {
                return Task::Build {
                    job,
                    dig: None,
                    wait,
                    attempts,
                };
            }
            Travel::Failed => {
                colony.fail_build(job);
                return self.rest();
            }
            Travel::Arrived => {}
        }

        match job.step.kind {
            StepKind::Clear => match self.new_dig(senses, target) {
                Some(dig) => Task::Build {
                    job,
                    dig: Some(dig),
                    wait: 0,
                    attempts: attempts + 1,
                },
                None => {
                    colony.fail_build(job);
                    self.rest()
                }
            },
            StepKind::Place(material, facing) => {
                let wood = colony.wood_of_plot(job.plot);
                if senses.inventory.count(|i| material.matches_wood(i, wood)) == 0 {
                    colony.release_build(job);
                    return self.rest();
                }
                if let Some(nudge) = self.step_out_of(senses, target) {
                    actions.push(nudge);
                    return Task::Build {
                        job,
                        dig: None,
                        wait: 0,
                        attempts,
                    };
                }
                if colony.bot_in(self.id, target) {
                    // Someone else is standing there. Idle bots step off blocks being built
                    // (see `step_off`), so give them a moment; it counts as a try.
                    log::debug!("Bot {} waits for a bot to step off {target:?}", self.id);
                    return Task::Build {
                        job,
                        dig: None,
                        wait: 10,
                        attempts: attempts + 1,
                    };
                }
                // The wood the plot is made of; if that isn't settled, oak, else our largest stack.
                let item = crate::roles::block_item(senses.inventory, material, wood);
                if !self.hold(senses.inventory, |i| i == item, actions) {
                    return Task::Build {
                        job,
                        dig: None,
                        wait: 1,
                        attempts,
                    };
                }
                // Logs lie along their facing, which comes from the face they go against, not
                // from where the bot looks.
                let yaw = facing.filter(|_| material != Material::Log).map(|f| f.yaw());
                let Some(support) = step_support(&senses.world.view(), target, material, facing) else {
                    colony.fail_build(job);
                    return self.rest();
                };
                self.use_against(senses, support, yaw, actions);
                if material.is_wood() {
                    colony.note_wood(job.plot, item);
                }
                Task::Build {
                    job,
                    dig: None,
                    wait: 10,
                    attempts: attempts + 1,
                }
            }
        }
    }

    pub(crate) fn start_build(&mut self, job: BuildJob) -> Task {
        self.route = None;
        self.task_ticks = 0;
        Task::Build {
            job,
            dig: None,
            wait: 0,
            attempts: 0,
        }
    }

    /// If we lean into `target`, a step back to the middle of our own block.
    fn step_out_of(&self, senses: &Senses, target: Pos) -> Option<Action> {
        if !overlaps_bot(senses.pos, target) {
            return None;
        }
        let (x, _, z) = senses.pos;
        let here = senses.here();
        let (dx, dz) = (f64::from(here.0) + 0.5 - x, f64::from(here.2) + 0.5 - z);
        let length = dx.hypot(dz).max(1e-3);
        Some(Action::Walk {
            dir_x: dx / length,
            dir_z: dz / length,
            speed: 0.5,
        })
    }

    fn quarry(&mut self, senses: &Senses, target: Pos, dig: Option<Dig>, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Quarry { target, dig: Some(dig) },
                DigResult::Done => {
                    colony.count("mined");
                    colony.release_dig(target);
                    // Stone broken from afar drops out of pickup range: remember where, so a
                    // bot passing by can pick it up.
                    if distance(senses.pos, center(target)) > 2.0 {
                        colony.note_drop(target);
                    }
                    // On to the next block of the staircase without stopping.
                    match colony.claim_dig(senses.world, self.id, senses.pos) {
                        Some(next) => Task::Quarry { target: next, dig: None },
                        None => self.rest(),
                    }
                }
                DigResult::Failed => {
                    colony.fail_dig(target);
                    self.rest()
                }
            };
        }
        let state = senses.world.block(target.0, target.1, target.2);
        if crate::colony::is_dug(state) {
            colony.release_dig(target);
            return self.rest();
        }
        if !can_harvest(senses.inventory, state) {
            // Stone without a pickaxe drops nothing, nor iron ore without a stone one. Ore that
            // takes an iron pickaxe, or a stone one there's no making, is dug through with
            // whatever we have rather than hold up the quarry.
            let needed = recipes::pickaxe_for(state).unwrap_or(Material::Pickaxe);
            let make_do = needed == Material::IronPickaxe
                || (needed == Material::StonePickaxe && colony.digs_through_ore());
            if !make_do || senses.inventory.count(|i| Material::Pickaxe.matches(i)) == 0 {
                colony.release_dig(target);
                colony.request_tool(self.id, needed);
                return self.rest();
            }
        }
        match self.travel(senses, Goal::Work(target), &[], actions) {
            Travel::Walking => Task::Quarry { target, dig: None },
            Travel::Failed => {
                colony.fail_dig(target);
                self.rest()
            }
            Travel::Arrived => match self.new_dig(senses, target) {
                Some(dig) => Task::Quarry { target, dig: Some(dig) },
                None => {
                    colony.fail_dig(target);
                    self.rest()
                }
            },
        }
    }

    /// Mines a block of ore beside the quarry, from wherever in the tunnel it can be reached.
    fn mine_ore(&mut self, senses: &Senses, target: Pos, ore: Ore, dig: Option<Dig>, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Ore { target, ore, dig: Some(dig) },
                DigResult::Done => {
                    colony.count("mined");
                    colony.release_ore(target, ore);
                    if distance(senses.pos, center(target)) > 2.0 {
                        colony.note_drop(target);
                    }
                    self.rest()
                }
                DigResult::Failed => {
                    colony.fail_ore(target, ore);
                    self.rest()
                }
            };
        }
        let state = senses.world.block(target.0, target.1, target.2);
        if Ore::of(state) != Some(ore) {
            // Mined by someone else, or never what we took it for.
            colony.release_ore(target, ore);
            return self.rest();
        }
        if !can_harvest(senses.inventory, state) {
            colony.release_ore(target, ore);
            colony.request_tool(self.id, ore.pickaxe());
            return self.rest();
        }
        match self.travel(senses, Goal::Work(target), &[], actions) {
            Travel::Walking => Task::Ore { target, ore, dig: None },
            Travel::Failed => {
                colony.fail_ore(target, ore);
                self.rest()
            }
            Travel::Arrived => match self.new_dig(senses, target) {
                Some(dig) => Task::Ore { target, ore, dig: Some(dig) },
                None => {
                    colony.fail_ore(target, ore);
                    self.rest()
                }
            },
        }
    }

    fn farm(
        &mut self,
        senses: &Senses,
        job: FarmJob,
        dig: Option<Dig>,
        wait: u32,
        attempts: u32,
        actions: &mut Vec<Action>,
    ) -> Task {
        let colony = Colony::shared();
        let soil = job.soil();
        let crop = (soil.0, soil.1 + 1, soil.2);
        let view_done = {
            let view = senses.world.view();
            match job {
                FarmJob::Till(_) => is_farmland(view.block(soil.0, soil.1, soil.2)),
                FarmJob::Plant(_) => is_wheat(view.block(crop.0, crop.1, crop.2)),
                FarmJob::Harvest(_) => is_open(view.block(crop.0, crop.1, crop.2)),
                FarmJob::Shave(_) | FarmJob::DigDirt(_) | FarmJob::DigHole(_) => is_open(view.block(soil.0, soil.1, soil.2)),
                FarmJob::FillIn(_) => !is_open(view.block(soil.0, soil.1, soil.2)),
                FarmJob::FillBucket(_) => senses.inventory.count(|i| Material::WaterBucket.matches(i)) > 0,
                FarmJob::PlaceWater(_) => is_water_source(view.block(soil.0, soil.1, soil.2)),
            }
        };
        if view_done && dig.is_none() {
            colony.release_farm(job);
            colony.farm_worked(job);
            if attempts > 0 {
                log::debug!("Bot {}: {job:?} worked after {attempts} tries", self.id);
            }
            // A full bucket goes to the plot that waits for it before anything else.
            let full = senses.inventory.count(|i| Material::WaterBucket.matches(i)) > 0;
            if full && let Some(next) = colony.claim_pour(senses.world, self.id, senses.pos) {
                self.route = None;
                return Task::Farm { job: next, dig: None, wait: 0, attempts: 0 };
            }
            // Next job straight away. Farmland just tilled is planted first, before it has a
            // chance to dry back to dirt.
            let has_hoe = senses.inventory.count(|i| Material::Hoe.matches(i)) > 0;
            let has_seeds = senses.inventory.count(|i| Material::Seeds.matches(i)) > 0;
            let prefer = matches!(job, FarmJob::Till(_)).then_some(soil);
            return match colony.claim_farm(senses.world, self.id, senses.pos, (has_hoe, has_seeds), prefer) {
                Some(next) => Task::Farm {
                    job: next,
                    dig: None,
                    wait: 0,
                    attempts: 0,
                },
                None => self.rest(),
            };
        }
        if let Some(dig) = dig {
            let dug = dig.pos;
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Farm {
                    job,
                    dig: Some(dig),
                    wait,
                    attempts,
                },
                // The wheat and seeds fall where the crop stood, and bots only pick up what
                // they walk over: go and stand by it. The board then hands out the replanting.
                DigResult::Done if matches!(job, FarmJob::Harvest(_)) => {
                    colony.count("harvested");
                    colony.release_farm(job);
                    colony.farm_worked(job);
                    self.route = None;
                    let field: Vec<Pos> = colony.farm_soil_near(soil).into_iter().map(|s| (s.0, s.1 + 1, s.2)).collect();
                    let at = {
                        let view = senses.world.view();
                        pickup_spot(&view, crop, &field)
                    };
                    Task::Collect { at, ticks: 20, tree: None }
                }
                // Ground dug off a plot, or for its dips: pick the dirt up.
                DigResult::Done if matches!(job, FarmJob::Shave(p) | FarmJob::DigDirt(p) if p == dug) => {
                    colony.release_farm(job);
                    colony.farm_worked(job);
                    self.route = None;
                    Task::Collect { at: soil, ticks: 10, tree: None }
                }
                DigResult::Done if matches!(job, FarmJob::DigHole(p) if p == dug) => Task::Farm { job, dig: None, wait: 0, attempts },
                // Cleared grass off the soil: it may have dropped seeds, for whoever passes.
                DigResult::Done => {
                    colony.note_drop(dug);
                    Task::Farm {
                        job,
                        dig: None,
                        wait: 5,
                        attempts,
                    }
                }
                DigResult::Failed => {
                    log::debug!("Bot {}: giving up on {job:?}: couldn't break {:?} there", self.id, dig.pos);
                    colony.fail_farm(job);
                    self.rest()
                }
            };
        }
        if wait > 0 {
            return Task::Farm {
                job,
                dig: None,
                wait: wait - 1,
                attempts,
            };
        }
        // Three tries without the block changing: leave it alone for a while (longer each time)
        // and let the farmer find other work, rather than hoeing the same block forever.
        if attempts >= 3 {
            log::debug!(
                "Bot {}: giving up on {job:?} for now: {}; the server sent no change back",
                self.id,
                farm_report(senses, soil)
            );
            colony.fail_farm(job);
            return self.rest();
        }
        if colony.is_protected(soil.0, soil.2) {
            log::debug!("Bot {}: giving up on {job:?}: it is inside spawn protection, where the server refuses it", self.id);
            colony.fail_farm(job);
            return self.rest();
        }
        if matches!(job, FarmJob::FillBucket(_) | FarmJob::PlaceWater(_)) {
            return self.use_bucket(senses, job, attempts, actions);
        }
        if let FarmJob::FillIn(_) = job {
            return self.fill_dip(senses, job, attempts, actions);
        }
        let target = if matches!(job, FarmJob::Harvest(_)) { crop } else { soil };
        // Stand beside the field, not on it: landing on farmland from a jump or a drop
        // tramples it back to dirt. Only if nowhere off the field is in reach, stand on it.
        let mut field: Vec<Pos> = colony.farm_soil_near(soil).into_iter().map(|s| (s.0, s.1 + 1, s.2)).collect();
        if !field.contains(&crop) {
            field.push(crop);
        }
        let off_field = {
            let view = senses.world.view();
            off_field_spot(&view, target, &field)
        };
        let avoid = if off_field { field } else { vec![crop] };
        match self.travel(senses, Goal::Work(target), &avoid, actions) {
            Travel::Walking => {
                return Task::Farm {
                    job,
                    dig: None,
                    wait,
                    attempts,
                };
            }
            Travel::Failed => {
                log::debug!("Bot {}: giving up on {job:?}: no way to get within reach of {target:?}", self.id);
                colony.fail_farm(job);
                return self.rest();
            }
            Travel::Arrived => {}
        }
        let tool: fn(u16) -> bool = match job {
            FarmJob::Till(_) => |i| Material::Hoe.matches(i),
            FarmJob::Plant(_) => |i| Material::Seeds.matches(i),
            _ => {
                return match self.new_dig(senses, target) {
                    Some(dig) => Task::Farm {
                        job,
                        dig: Some(dig),
                        wait: 0,
                        attempts: attempts + 1,
                    },
                    None => {
                        colony.fail_farm(job);
                        self.rest()
                    }
                };
            }
        };
        // The server only tills soil, and only plants cleanly, with nothing above it: break any
        // grass or flowers there first.
        let cover = senses.world.block(crop.0, crop.1, crop.2);
        if needs_clearing(cover) {
            return match self.new_dig(senses, crop) {
                // Clearing counts as a try too: if what's there won't go, the farmer gives up on
                // the block after three, rather than breaking it again forever.
                Some(dig) => Task::Farm {
                    job,
                    dig: Some(dig),
                    wait: 0,
                    attempts: attempts + 1,
                },
                None => {
                    colony.fail_farm(job);
                    self.rest()
                }
            };
        }
        if senses.inventory.count(tool) == 0 {
            colony.release_farm(job);
            return self.rest();
        }
        if !self.hold(senses.inventory, tool, actions) {
            // Selecting a hotbar slot takes at once, but a swap from the main inventory shows
            // up only once the server confirms it; swapping again before then would swap it
            // straight back.
            let swapping = matches!(actions.last(), Some(Action::Click { .. }));
            return Task::Farm {
                job,
                dig: None,
                wait: if swapping { 5 } else { 1 },
                attempts,
            };
        }
        log::debug!("Bot {}: try {} at {job:?}: {}", self.id, attempts + 1, farm_report(senses, soil));
        self.use_on_top(senses, soil, actions);
        Task::Farm {
            job,
            dig: None,
            wait: 8,
            attempts: attempts + 1,
        }
    }

    /// Puts a block of dirt in a plot's dip.
    fn fill_dip(&mut self, senses: &Senses, job: FarmJob, attempts: u32, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        let dip = job.soil();
        let again = |wait: u32, attempts: u32| Task::Farm { job, dig: None, wait, attempts };
        if senses.inventory.count(|i| Material::Dirt.matches(i)) == 0 {
            colony.release_farm(job);
            return self.rest();
        }
        match self.travel(senses, Goal::Reach(dip), &[], actions) {
            Travel::Walking => return again(0, attempts),
            Travel::Failed => {
                log::debug!("Bot {}: giving up on {job:?}: no way to get within reach", self.id);
                colony.fail_farm(job);
                return self.rest();
            }
            Travel::Arrived => {}
        }
        if let Some(nudge) = self.step_out_of(senses, dip) {
            actions.push(nudge);
            return again(0, attempts);
        }
        if colony.bot_in(self.id, dip) {
            return again(10, attempts + 1);
        }
        if !self.hold(senses.inventory, |i| Material::Dirt.matches(i), actions) {
            return again(if matches!(actions.last(), Some(Action::Click { .. })) { 5 } else { 1 }, attempts);
        }
        if !self.use_on(senses, dip, None, false, actions) {
            colony.fail_farm(job);
            return self.rest();
        }
        again(10, attempts + 1)
    }

    /// Fills a bucket from the water at the job's block, or pours one into the hole there.
    fn use_bucket(&mut self, senses: &Senses, job: FarmJob, attempts: u32, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        let target = job.soil();
        let filling = matches!(job, FarmJob::FillBucket(_));
        let again = |wait: u32, attempts: u32| Task::Farm { job, dig: None, wait, attempts };
        let bucket: fn(u16) -> bool = if filling { |i| Material::Bucket.matches(i) } else { |i| Material::WaterBucket.matches(i) };
        if senses.inventory.count(bucket) == 0 {
            colony.release_farm(job);
            return self.rest();
        }
        match self.travel(senses, Goal::Work(target), &[], actions) {
            Travel::Walking => return again(0, attempts),
            Travel::Failed => {
                log::debug!("Bot {}: giving up on {job:?}: no way to get within reach", self.id);
                colony.fail_farm(job);
                return self.rest();
            }
            Travel::Arrived => {}
        }
        if !self.hold(senses.inventory, bucket, actions) {
            return again(if matches!(actions.last(), Some(Action::Click { .. })) { 5 } else { 3 }, attempts);
        }
        let aim = bucket_aim(&senses.world.view(), senses.eyes(), target, filling);
        match aim {
            Ok((yaw, pitch)) => {
                actions.push(Action::UseAimed { yaw, pitch });
                actions.push(Action::Swing);
                again(12, attempts + 1)
            }
            // Tall grass or the like in the way of the bucket: break it.
            Err(Some(cell)) if needs_clearing(senses.world.block(cell.0, cell.1, cell.2)) => match self.new_dig(senses, cell) {
                Some(dig) => Task::Farm { job, dig: Some(dig), wait: 0, attempts: attempts + 1 },
                None => {
                    colony.fail_farm(job);
                    self.rest()
                }
            },
            Err(blocker) => {
                log::debug!("Bot {}: giving up on {job:?} from {:.2?}: {blocker:?} is in the way", self.id, senses.pos);
                colony.fail_farm(job);
                self.rest()
            }
        }
    }

    /// Breaks grass for seeds, then walks over to pick them up.
    fn seeds(&mut self, senses: &Senses, target: Pos, dig: Option<Dig>, actions: &mut Vec<Action>) -> Task {
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Seeds { target, dig: Some(dig) },
                // A drop can't be picked up for its first ten ticks, and may bounce a little.
                DigResult::Done | DigResult::Failed => Task::Collect {
                    at: target,
                    ticks: 20,
                    tree: None,
                },
            };
        }
        if broken(senses.world.block(target.0, target.1, target.2)) {
            return self.rest();
        }
        match self.travel(senses, Goal::Work(target), &[], actions) {
            Travel::Walking => Task::Seeds { target, dig: None },
            Travel::Failed => self.rest(),
            Travel::Arrived => match self.new_dig(senses, target) {
                Some(dig) => Task::Seeds { target, dig: Some(dig) },
                None => self.rest(),
            },
        }
    }

    /// Walks to a stockpile chest, opens it, puts in and takes out what the errand says.
    fn chest(&mut self, senses: &Senses, chest: Pos, errand: Errand, stage: Stage, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        let open = senses.inventory.open.as_ref();
        match stage {
            Stage::Travel => {
                if let Some(window) = open {
                    // Some other container is still open.
                    actions.push(Action::CloseWindow(window.id));
                }
                match self.travel(senses, Goal::Reach(chest), &[], actions) {
                    Travel::Walking => Task::Chest { chest, errand, stage },
                    Travel::Failed => self.rest(),
                    Travel::Arrived => {
                        self.open_container(senses, chest, actions);
                        Task::Chest {
                            chest,
                            errand,
                            stage: Stage::Opening(0),
                        }
                    }
                }
            }
            Stage::Opening(ticks) => match open {
                Some(window) if window.loaded => Task::Chest {
                    chest,
                    errand,
                    stage: Stage::Working,
                },
                _ if ticks >= 40 => {
                    log::debug!("Bot {} couldn't open the chest at {chest:?}", self.id);
                    self.rest()
                }
                _ => Task::Chest {
                    chest,
                    errand,
                    stage: Stage::Opening(ticks + 1),
                },
            },
            Stage::Working => {
                let Some(window) = open else {
                    return self.rest();
                };
                let container = window.container_slots();
                colony.record_chest(chest, &window.slots[..container]);
                let mut clicks = 0;
                let click = |slot: usize, actions: &mut Vec<Action>| {
                    actions.push(Action::Click {
                        window: window.id,
                        state_id: window.state_id,
                        slot: slot as i16,
                        button: 0,
                        mode: ClickMode::QuickMove,
                    });
                };
                if errand.deposit {
                    let kept = kept_slots(senses.inventory, &errand.keep);
                    for slot in MAIN_START..HOTBAR_START + 9 {
                        if senses.inventory.slot(slot).is_empty() || kept.contains(&slot) {
                            continue;
                        }
                        click(window.player_slot(slot), actions);
                        clicks += 1;
                    }
                }
                if errand.take_all {
                    let room = senses.inventory.free_slots();
                    for (slot, stack) in window.slots[..container].iter().enumerate() {
                        if clicks >= room {
                            break;
                        }
                        if !stack.is_empty() {
                            click(slot, actions);
                            clicks += 1;
                        }
                    }
                }
                for &(material, wanted) in &errand.withdraw {
                    let mut have = senses.inventory.count(|i| material.matches_wood(i, errand.wood));
                    for (slot, stack) in window.slots[..container].iter().enumerate() {
                        if have >= wanted {
                            break;
                        }
                        if !stack.is_empty() && material.matches_wood(stack.item, errand.wood) {
                            // One bucket off a stack of them, so there's one for every farmer:
                            // pick the stack up, put one down in a free pocket, and put it back.
                            if material == Material::Bucket
                                && u32::from(stack.count) > wanted - have
                                && let Some(pocket) = (MAIN_START..HOTBAR_START + 9).find(|&s| senses.inventory.slot(s).is_empty())
                            {
                                let clicks_of = std::iter::once((slot, 0))
                                    .chain((have..wanted).map(|_| (window.player_slot(pocket), 1)))
                                    .chain([(slot, 0)]);
                                for (slot, button) in clicks_of {
                                    actions.push(Action::Click {
                                        window: window.id,
                                        state_id: window.state_id,
                                        slot: slot as i16,
                                        button,
                                        mode: ClickMode::Pickup,
                                    });
                                }
                                clicks += 1;
                                have = wanted;
                                continue;
                            }
                            click(slot, actions);
                            clicks += 1;
                            have += u32::from(stack.count);
                        }
                    }
                }
                log::debug!("Bot {} at the stockpile: {errand:?}, {clicks} moves", self.id);
                Task::Chest {
                    chest,
                    errand,
                    stage: Stage::Settling(6),
                }
            }
            Stage::Settling(ticks) if ticks > 0 => Task::Chest {
                chest,
                errand,
                stage: Stage::Settling(ticks - 1),
            },
            Stage::Settling(_) => {
                if let Some(window) = open {
                    colony.record_chest(chest, &window.slots[..window.container_slots()]);
                    actions.push(Action::CloseWindow(window.id));
                }
                if errand.withdraw.iter().any(|(m, _)| m.tool_kind().is_some()) {
                    colony.tool_received(self.id);
                }
                self.rest()
            }
        }
    }

    fn open_container(&self, senses: &Senses, pos: Pos, actions: &mut Vec<Action>) {
        let (yaw, pitch) = look_at(senses.eyes(), center(pos));
        actions.push(Action::Look { yaw, pitch });
        actions.push(Action::UseOn {
            against: pos,
            face: 1,
            cursor: (0.5, 1.0, 0.5),
            yaw: None,
        });
    }

    /// Crafts `times` of `recipe`, at the crafting table if it needs a 3x3 grid.
    #[expect(clippy::too_many_arguments)]
    fn craft(
        &mut self,
        senses: &Senses,
        recipe: Recipe,
        times: u32,
        table: Option<Pos>,
        stage: Stage,
        takes: u32,
        actions: &mut Vec<Action>,
    ) -> Task {
        let open = senses.inventory.open.as_ref();
        let next = |stage: Stage, takes: u32| Task::Craft {
            recipe: recipe.clone(),
            times,
            table,
            stage,
            takes,
        };
        match stage {
            Stage::Travel => {
                let Some(table) = table else {
                    if let Some(window) = open {
                        actions.push(Action::CloseWindow(window.id));
                    }
                    return next(Stage::Working, 0);
                };
                if let Some(window) = open {
                    actions.push(Action::CloseWindow(window.id));
                }
                match self.travel(senses, Goal::Reach(table), &[], actions) {
                    Travel::Walking => next(Stage::Travel, 0),
                    Travel::Failed => self.rest(),
                    Travel::Arrived => {
                        self.open_container(senses, table, actions);
                        next(Stage::Opening(0), 0)
                    }
                }
            }
            Stage::Opening(ticks) => match open {
                Some(window) if window.loaded => next(Stage::Working, 0),
                _ if ticks >= 40 => self.rest(),
                _ => next(Stage::Opening(ticks + 1), 0),
            },
            Stage::Settling(ticks) if ticks > 0 => next(Stage::Settling(ticks - 1), takes),
            Stage::Settling(_) | Stage::Working => {
                // The grid is window 0's own 2x2, or the table's 3x3.
                let (window_id, state_id, width, slots): (i32, i32, usize, Vec<crate::inventory::Stack>) =
                    match (table, open) {
                        (Some(_), Some(window)) if window.loaded => {
                            (window.id, window.state_id, 3, window.slots.clone())
                        }
                        (Some(_), _) => return self.rest(),
                        (None, _) => {
                            let slots = (0..46).map(|s| senses.inventory.slot(s)).collect();
                            (0, senses.inventory.state_id, 2, slots)
                        }
                    };
                let player_slot = |slot: usize| match open.filter(|_| table.is_some()) {
                    Some(window) => window.player_slot(slot),
                    None => slot,
                };
                let click = |slot: usize, button: i8, mode: ClickMode, actions: &mut Vec<Action>| {
                    actions.push(Action::Click {
                        window: window_id,
                        state_id,
                        slot: slot as i16,
                        button,
                        mode,
                    });
                };

                // Fill one cell per round: pick up a stack, drop `times` into the cell, put
                // the rest back.
                for (row, cells) in recipe.grid.iter().enumerate() {
                    for (col, cell) in cells.iter().enumerate() {
                        let Some(ingredient) = cell else {
                            continue;
                        };
                        let grid_slot = 1 + row * width + col;
                        let current = slots[grid_slot];
                        if !current.is_empty() && !ingredient.matches(current.item) {
                            // Something else is in the grid: take it out.
                            click(grid_slot, 0, ClickMode::QuickMove, actions);
                            return next(Stage::Settling(3), takes);
                        }
                        if u32::from(current.count) >= times {
                            continue;
                        }
                        let source = senses
                            .inventory
                            .slots_with(|item| {
                                ingredient.matches(item) && (current.is_empty() || item == current.item)
                            })
                            .into_iter()
                            .max_by_key(|&s| senses.inventory.slot(s).count);
                        let Some(source) = source else {
                            log::debug!("Bot {} ran out of {ingredient:?} crafting", self.id);
                            return self.finish_craft(senses, table, actions);
                        };
                        let count = senses.inventory.slot(source).count;
                        let drops = (times - u32::from(current.count)).min(u32::from(count));
                        click(player_slot(source), 0, ClickMode::Pickup, actions);
                        for _ in 0..drops {
                            click(grid_slot, 1, ClickMode::Pickup, actions);
                        }
                        click(player_slot(source), 0, ClickMode::Pickup, actions);
                        return next(Stage::Settling(3), takes);
                    }
                }
                // Every cell is filled: take the results out, one craft per click.
                if takes < times && !slots[0].is_empty() {
                    let batch = (times - takes).min(8);
                    for _ in 0..batch {
                        click(0, 0, ClickMode::QuickMove, actions);
                    }
                    let result = Item::from_id(recipe.result).map_or("item", |i| i.registry_key);
                    for _ in 0..batch {
                        Colony::shared().count(result);
                    }
                    return next(Stage::Settling(3), takes + batch);
                }
                self.finish_craft(senses, table, actions)
            }
        }
    }

    fn finish_craft(&mut self, senses: &Senses, table: Option<Pos>, actions: &mut Vec<Action>) -> Task {
        if table.is_some()
            && let Some(window) = senses.inventory.open.as_ref()
        {
            // Closing the table gives back anything left in the grid.
            actions.push(Action::CloseWindow(window.id));
        } else {
            // Take leftovers out of our own grid.
            for slot in 1..=4 {
                if !senses.inventory.slot(slot).is_empty() {
                    actions.push(Action::Click {
                        window: 0,
                        state_id: senses.inventory.state_id,
                        slot: slot as i16,
                        button: 0,
                        mode: ClickMode::QuickMove,
                    });
                }
            }
        }
        self.rest()
    }

    /// Puts down a crafting table or stockpile chest at the square.
    fn place_station(
        &mut self,
        senses: &Senses,
        pos: Pos,
        material: Material,
        wait: u32,
        attempts: u32,
        actions: &mut Vec<Action>,
    ) -> Task {
        let next = |wait, attempts| Task::PlaceStation {
            pos,
            material,
            wait,
            attempts,
        };
        if !is_open(senses.world.block(pos.0, pos.1, pos.2)) {
            log::info!("Bot {} set up a {material:?} at {} {} {}", self.id, pos.0, pos.1, pos.2);
            release_station(pos, self.id);
            return self.rest();
        }
        let id = self.id;
        let give_up = |this: &mut Self, why: &str| {
            log::debug!("Bot {id} gave up placing {material:?} at {pos:?}: {why}");
            release_station(pos, id);
            this.route = None;
            Task::Idle { ticks: STATION_BACKOFF }
        };
        if senses.inventory.count(|i| material.matches(i)) == 0 {
            return give_up(self, "nothing to place");
        }
        if !claim_station(pos, self.id) {
            log::debug!("Bot {} leaves {pos:?} to the bot placing there", self.id);
            return Task::Idle { ticks: STATION_BACKOFF / 4 };
        }
        if attempts >= 4 || self.task_ticks > STATION_PATIENCE {
            return give_up(self, "too many attempts or too long");
        }
        if wait > 0 {
            return next(wait - 1, attempts);
        }
        match self.travel(senses, Goal::Reach(pos), &[], actions) {
            Travel::Walking => next(0, attempts),
            Travel::Failed => give_up(self, "no way to get within reach"),
            Travel::Arrived => {
                if let Some(nudge) = self.step_out_of(senses, pos) {
                    actions.push(nudge);
                    return next(0, attempts);
                }
                if someone_in(pos, self.id) {
                    // Idle bots step away from claimed sites; give them a moment.
                    return next(5, attempts);
                }
                if !self.hold(senses.inventory, |i| material.matches(i), actions) {
                    return next(1, attempts);
                }
                if !self.use_on(senses, pos, None, true, actions) {
                    return give_up(self, "nothing to place against");
                }
                next(10, attempts + 1)
            }
        }
    }

    /// Walks to the furnace, opens it, and makes the moves `furnace_step` says, one at a time with
    /// a pause for the server between, then tells the colony what it holds and closes it.
    fn tend_furnace(
        &mut self,
        senses: &Senses,
        furnace: Pos,
        mut load: FurnaceLoad,
        stage: Stage,
        rounds: u32,
        actions: &mut Vec<Action>,
    ) -> Task {
        let colony = Colony::shared();
        let open = senses.inventory.open.as_ref();
        let next = |load: FurnaceLoad, stage: Stage, rounds: u32| Task::Furnace { furnace, load, stage, rounds };
        match stage {
            Stage::Travel => {
                if let Some(window) = open {
                    actions.push(Action::CloseWindow(window.id));
                }
                match self.travel(senses, Goal::Reach(furnace), &[], actions) {
                    Travel::Walking => next(load, stage, rounds),
                    Travel::Failed => self.rest(),
                    Travel::Arrived => {
                        self.open_container(senses, furnace, actions);
                        next(load, Stage::Opening(0), rounds)
                    }
                }
            }
            Stage::Opening(ticks) => match open {
                Some(window) if window.loaded => next(load, Stage::Working, rounds),
                _ if ticks >= 40 => {
                    log::debug!("Bot {} couldn't open the furnace at {furnace:?}", self.id);
                    self.rest()
                }
                _ => next(load, Stage::Opening(ticks + 1), rounds),
            },
            Stage::Settling(ticks) if ticks > 0 => next(load, Stage::Settling(ticks - 1), rounds),
            Stage::Settling(_) | Stage::Working => {
                let Some(window) = open else {
                    return self.rest();
                };
                // A furnace window has three slots of its own; anything else isn't the furnace.
                if window.container_slots() != 3 {
                    log::debug!("Bot {} opened something at {furnace:?} that isn't a furnace", self.id);
                    actions.push(Action::CloseWindow(window.id));
                    return self.rest();
                }
                let container = &window.slots[..3];
                colony.record_furnace(furnace, container);
                let step = if rounds >= 8 { None } else { furnace_step(container, senses.inventory, &load) };
                let click = |slot: usize, button: i8, mode: ClickMode, actions: &mut Vec<Action>| {
                    actions.push(Action::Click {
                        window: window.id,
                        state_id: window.state_id,
                        slot: slot as i16,
                        button,
                        mode,
                    });
                };
                match step {
                    None => {
                        log::debug!("Bot {} leaves the furnace holding {container:?}", self.id);
                        actions.push(Action::CloseWindow(window.id));
                        return self.rest();
                    }
                    Some(FurnaceMove::TakeOutput) => {
                        let made = container[2];
                        let name = Item::from_id(made.item).map_or("item", |i| i.registry_key);
                        for _ in 0..made.count {
                            colony.count(name);
                        }
                        click(2, 0, ClickMode::QuickMove, actions);
                    }
                    Some(FurnaceMove::ClearInput) => click(0, 0, ClickMode::QuickMove, actions),
                    Some(FurnaceMove::Put { from, to, count }) => {
                        // Pick up the stack, drop one at a time into the slot, put the rest back.
                        click(window.player_slot(from), 0, ClickMode::Pickup, actions);
                        for _ in 0..count {
                            click(to, 1, ClickMode::Pickup, actions);
                        }
                        click(window.player_slot(from), 0, ClickMode::Pickup, actions);
                        if to == 0 {
                            load.inputs = load.inputs.saturating_sub(count);
                        }
                    }
                }
                next(load, Stage::Settling(4), rounds + 1)
            }
        }
    }

    fn eat(&mut self, senses: &Senses, ticks: u32, actions: &mut Vec<Action>) -> Task {
        if ticks == 0 {
            if !self.hold(senses.inventory, Material::is_food, actions) {
                return if senses.inventory.count(Material::is_food) > 0 {
                    Task::Eat { ticks: 0 }
                } else {
                    self.rest()
                };
            }
            actions.push(Action::UseItem);
        }
        // Eating takes 32 ticks; the server finishes it.
        if ticks >= 40 {
            return self.rest();
        }
        Task::Eat { ticks: ticks + 1 }
    }

    /// Cuts a step into the side of the hole we're in, towards town, and climbs onto it, a
    /// block at a time until we can walk again.
    fn escape(&mut self, senses: &Senses, dig: Option<Dig>, steps: u32, from: Pos, actions: &mut Vec<Action>) -> Task {
        if self.escape_spot != Some(from) {
            self.escape_spot = Some(from);
            self.escape_failed.clear();
        }
        if let Some(dig) = dig {
            let pos = dig.pos;
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Escape { dig: Some(dig), steps, from },
                DigResult::Done => Task::Escape { dig: None, steps, from },
                DigResult::Failed => {
                    self.escape_failed.push(pos);
                    self.abort_escape()
                }
            };
        }
        // On the way up to a step, keep heading for it: only on landing can we tell whether
        // that was the way out.
        let airborne = !senses.on_ground && !senses.in_water;
        let here = if airborne { from } else { senses.here() };
        if here.1 > from.1 && steps < 8 && boxed_in(&senses.world.view(), here) {
            // Up a block, but still in the same hole or on the same ledge: cut the next step.
            return Task::Escape { dig: None, steps, from: here };
        }
        if here.1 > from.1 {
            // Up a block: see whether we can walk from here.
            self.stuck = 0;
            self.escape_spot = None;
            self.escape_failed.clear();
            return self.rest();
        }
        if steps >= 8 {
            return self.abort_escape();
        }
        let toward = Colony::shared().center().unwrap_or(here);
        let mut directions = [(1, 0), (-1, 0), (0, 1), (0, -1)];
        directions.sort_by_key(|&(dx, dz)| {
            let (x, z) = (here.0 + dx - toward.0, here.2 + dz - toward.2);
            x * x + z * z
        });
        let view = senses.world.view();
        let breakable = |p: Pos| {
            let hardness = BlockStateId::new_or_air(view.block(p.0, p.1, p.2)).to_block().hardness;
            (0.0..=5.0).contains(&hardness) || is_open(view.block(p.0, p.1, p.2))
        };
        let liquid = |p: Pos| BlockStateId::new_or_air(view.block(p.0, p.1, p.2)).to_state().is_liquid();
        for (dx, dz) in directions {
            let step = (here.0 + dx, here.1 + 1, here.2 + dz);
            let cells = [(here.0, here.1 + 2, here.2), step, (step.0, step.1 + 1, step.2)];
            // A step needs something to stand on, and nothing in the way we can't break.
            if !world::has_collision(view.block(step.0, here.1, step.2))
                || cells.iter().any(|&c| !breakable(c) || liquid(c) || self.escape_failed.contains(&c))
            {
                continue;
            }
            if let Some(&cell) = cells.iter().find(|&&c| !is_open(view.block(c.0, c.1, c.2))) {
                drop(view);
                return match self.new_dig(senses, cell) {
                    Some(dig) => Task::Escape { dig: Some(dig), steps, from },
                    None => self.abort_escape(),
                };
            }
            // The step is cut: jump onto it.
            let (x, _, z) = senses.pos;
            let (tx, tz) = (f64::from(step.0) + 0.5 - x, f64::from(step.2) + 0.5 - z);
            let length = tx.hypot(tz).max(1e-3);
            actions.push(Action::Walk {
                dir_x: tx / length,
                dir_z: tz / length,
                speed: 1.0,
            });
            actions.push(Action::Jump);
            return Task::Escape { dig: None, steps: steps + u32::from(!airborne), from };
        }
        // Every way out is one we failed at: the next escape tries them all again.
        self.escape_failed.clear();
        self.abort_escape()
    }

    /// Ends an escape that didn't get out. The stuck count starts again, so the next try is
    /// a few failed paths away rather than immediate, and the bot can't loop here forever.
    fn abort_escape(&mut self) -> Task {
        self.stuck = 0;
        self.rest()
    }

    /// Walks towards `goal`, finding and re-finding a path as needed.
    pub(crate) fn travel(&mut self, senses: &Senses, goal: Goal, avoid: &[Pos], actions: &mut Vec<Action>) -> Travel {
        let (x, _, z) = senses.pos;
        let here = senses.here();
        let same_goal = self
            .route
            .as_ref()
            .is_some_and(|route| goal_key(route.goal) == goal_key(goal));
        if !same_goal {
            self.route = None;
        }
        let standing = senses.on_ground || matches!(goal, Goal::Dry);
        let arrived = standing && reached(&senses.world.view(), goal, here, senses.pos, avoid);
        if arrived && !(senses.in_water && matches!(goal, Goal::Dry)) {
            self.route = None;
            return Travel::Arrived;
        }

        let needs_path = match &self.route {
            None => true,
            Some(route) => route.index >= route.nodes.len() || route.stalled >= STALL_TICKS,
        };
        // Mid-jump or falling, `here` is a block in the air: a path from there starts with a
        // step the bot can't make from the ground (two blocks up), and every try fails the same
        // way. Wait to land.
        if needs_path && self.route.is_some() && !senses.on_ground && !senses.in_water {
            return Travel::Walking;
        }
        if needs_path {
            let target = goal_target(goal, here);
            let from_goal = distance(center(here), center(target));
            let (mut replans, segments, best) = match &self.route {
                None => (0, 0, f64::INFINITY),
                // The end of a partial path is progress, not a failure, so long as it brought
                // us nearer than we have been. Back where we were, it was a detour that led
                // nowhere: the goal can't be got to from this side.
                Some(r) if !r.complete && r.stalled < STALL_TICKS => {
                    let progress = from_goal < r.best - 1.0;
                    (r.replans + u32::from(!progress), r.segments + 1, r.best.min(from_goal))
                }
                Some(r) => (r.replans + 1, r.segments + 1, r.best.min(from_goal)),
            };
            if replans > MAX_REPLANS || segments > MAX_SEGMENTS {
                log::debug!(
                    "Bot {} gave up walking to {goal:?} from {here:?} ({replans} replans, {segments} paths)",
                    self.id
                );
                self.route = None;
                self.stuck += 1;
                return Travel::Failed;
            }
            let found = {
                let view = senses.world.view();
                let target = goal_target(goal, here);
                find_path(&view, here, target, PATH_BUDGET, |pos| match goal {
                    Goal::Dry => can_stand(&view, pos) && !pathfind::is_water(view.block(pos.0, pos.1, pos.2)),
                    _ => reached_at(&view, goal, pos, avoid),
                })
            };
            let Some(path) = found else {
                log::debug!("Bot {} found no path to {goal:?} from {here:?}", self.id);
                // An unreachable goal is one thing; being unable to go anywhere is another.
                let view = senses.world.view();
                let boxed_in = boxed_in(&view, here);
                // Boxed in counts fast; nowhere being reachable for a while counts too.
                self.stuck += if boxed_in { 2 } else { 1 };
                self.route = None;
                return Travel::Failed;
            };
            // A partial path that ends further from the goal than we stand is the pathfinder
            // backing out of a dead end. Near the goal that means the goal can't be reached
            // (low leaves, water, a pit): going away and coming back again only loops.
            let end = path.nodes.last().copied().unwrap_or(here);
            let backs_off = !path.complete && distance(center(end), center(target)) > from_goal;
            if backs_off && (from_goal <= NEAR_GOAL || best.is_finite()) {
                replans += 1;
            }
            if backs_off && from_goal <= NEAR_GOAL {
                log::debug!("Bot {} can't get to {goal:?}: the way from {here:?} only leads away", self.id);
                self.route = None;
                return Travel::Failed;
            }
            if replans > MAX_REPLANS {
                log::debug!("Bot {} gave up walking to {goal:?} from {here:?}: no nearer after {replans} paths", self.id);
                self.route = None;
                return Travel::Failed;
            }
            self.stuck = 0;
            self.route = Some(Route {
                goal,
                nodes: path.nodes,
                index: 0,
                complete: path.complete,
                stalled: 0,
                replans,
                segments,
                best: best.min(from_goal),
            });
        }

        // Leaves on the way, which the path goes through: break them first, from where we
        // stand, then walk on.
        if let Some(dig) = self.clearing.take() {
            match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => {
                    self.clearing = Some(dig);
                    return Travel::Walking;
                }
                DigResult::Done => {}
                DigResult::Failed => {
                    if let Some(route) = self.route.as_mut() {
                        route.stalled = STALL_TICKS;
                    }
                    return Travel::Walking;
                }
            }
        }
        let ahead = self.route.as_ref().and_then(|r| r.nodes.get(r.index).copied());
        if let Some(next) = ahead
            && senses.on_ground
        {
            let leaf = {
                let view = senses.world.view();
                [next, (next.0, next.1 + 1, next.2)].into_iter().find(|p| world::is_leaves(view.block(p.0, p.1, p.2)))
            };
            if let Some(leaf) = leaf
                && senses.can_reach(leaf)
                && let Some(dig) = self.new_dig(senses, leaf)
            {
                log::debug!("Bot {} breaks leaves at {leaf:?} on its way to {goal:?}", self.id);
                if let Some(route) = self.route.as_mut() {
                    route.stalled = 0;
                }
                if let DigResult::Digging(dig) = self.dig(senses, dig, actions) {
                    self.clearing = Some(dig);
                }
                return Travel::Walking;
            }
        }

        let route = self.route.as_mut().unwrap();
        let Some(&next) = route.nodes.get(route.index) else {
            return Travel::Walking;
        };
        let (tx, tz) = (f64::from(next.0) + 0.5, f64::from(next.2) + 0.5);
        let (dx, dz) = (tx - x, tz - z);
        let horizontal = dx.hypot(dz);
        let at_height = (here.1 - next.1).abs() <= 1 && (senses.on_ground || senses.in_water);
        if horizontal < 0.35 && at_height {
            route.index += 1;
            route.stalled = 0;
            // Walking somewhere far is progress, not being stuck: each step earns back time
            // against the task's timeout, so a long trip to a far tree doesn't use it all up.
            self.task_ticks = self.task_ticks.saturating_sub(STEP_CREDIT);
        } else {
            route.stalled += 1;
        }
        if matches!(goal, Goal::Dry) && route.index >= route.nodes.len() && !senses.in_water {
            self.route = None;
            return Travel::Arrived;
        }

        if horizontal > 1e-3 {
            let last = route.index + 1 >= route.nodes.len();
            // Slow down for the last node so we stop on it.
            let speed = if last { (horizontal / 0.6).min(1.0) } else { 1.0 };
            actions.push(Action::Walk {
                dir_x: dx / horizontal,
                dir_z: dz / horizontal,
                speed,
            });
            let (yaw, _) = look_at((x, 0.0, z), (tx, 0.0, tz));
            actions.push(Action::Look { yaw, pitch: 10.0 });
        }
        // A shut door on the way: open it as we come up to it, like anyone would. Only shut
        // ones: clicking an open door closes it again, in our own face. The next two nodes are
        // looked at, since the door is often the node after the one we're heading for.
        self.door_cooldown = self.door_cooldown.saturating_sub(1);
        let door = door_ahead(&senses.world.view(), &route.nodes, route.index);
        if let Some(door) = door
            && distance(senses.eyes(), center(door)) < 3.5
            && self.door_cooldown == 0
        {
            self.door_cooldown = 10;
            log::debug!("Bot {} opens the door at {door:?}", self.id);
            let (yaw, pitch) = look_at(senses.eyes(), center(door));
            actions.push(Action::Look { yaw, pitch });
            actions.push(Action::UseOn {
                against: door,
                face: facing_face(door, senses.eyes()),
                cursor: (0.5, 0.5, 0.5),
                yaw: None,
            });
            actions.push(Action::Swing);
        }
        let climbing = next.1 > here.1 && horizontal < 1.4;
        // Swimmers keep their head up and climb out onto the bank.
        let swimming_up = senses.in_water && next.1 >= here.1;
        // Bumping into something, hop over it, unless the way on is too low to jump under:
        // there a hop hits the ceiling, which is another bump, and so on for ever.
        let bumped = senses.horizontal_collision
            && horizontal > 0.4
            && is_open(senses.world.view().block(next.0, next.1 + 2, next.2));
        // Bobbing at the surface takes a block more room overhead than swimming level with it,
        // so go down to pass a ledge that hangs low over the water.
        let low_ahead = senses.in_water && {
            let view = senses.world.view();
            let (nx, ny, nz) = next;
            pathfind::is_water(view.block(nx, ny, nz))
                && !pathfind::is_water(view.block(nx, ny + 1, nz))
                && !is_open(view.block(nx, ny + 2, nz))
        };
        if low_ahead && senses.pos.1 > f64::from(next.1) + 0.05 {
            actions.push(Action::Sink);
        } else if (climbing || swimming_up || bumped)
            && (senses.on_ground || senses.in_water)
        {
            actions.push(Action::Jump);
        }
        Travel::Walking
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Travel {
    Walking,
    Arrived,
    Failed,
}

enum DigResult {
    Digging(Dig),
    Done,
    Failed,
}

/// Whether there's no walking even a few blocks away from `here`.
fn boxed_in(view: &world::WorldView, here: Pos) -> bool {
    find_path(view, here, here, 300, |pos| (pos.0 - here.0).abs().max((pos.2 - here.2).abs()) >= 4)
        .is_none_or(|path| !path.complete)
}

/// Reflex: a shut door on the next two nodes of a route, feet or head high. Open ones are left
/// alone: clicking an open door shuts it again.
fn door_ahead(view: &world::WorldView, nodes: &[Pos], index: usize) -> Option<Pos> {
    nodes
        .iter()
        .skip(index)
        .take(2)
        .flat_map(|&(x, y, z)| [(x, y, z), (x, y + 1, z)])
        .find(|&(x, y, z)| pathfind::is_closed_door(view.block(x, y, z)))
}

/// Reflex: if a bot at `pos` stands in one of `cells`, where a block is about to go, the cell
/// and a step away from it.
fn step_off(pos: (f64, f64, f64), cells: &[Pos]) -> Option<(Pos, Action)> {
    let site = cells.iter().copied().find(|&site| overlaps_bot(pos, site))?;
    let (dx, dz) = (pos.0 - (f64::from(site.0) + 0.5), pos.2 - (f64::from(site.2) + 0.5));
    let length = dx.hypot(dz);
    let (dir_x, dir_z) = if length < 1e-3 { (1.0, 0.0) } else { (dx / length, dz / length) };
    Some((site, Action::Walk { dir_x, dir_z, speed: 1.0 }))
}

fn goal_key(goal: Goal) -> (u8, Pos) {
    match goal {
        Goal::At(pos) => (0, pos),
        Goal::Trunk(pos) => (1, pos),
        Goal::Reach(pos) => (2, pos),
        Goal::Dry => (3, (0, 0, 0)),
        Goal::Work(pos) => (4, pos),
    }
}

fn goal_target(goal: Goal, here: Pos) -> Pos {
    match goal {
        Goal::At(pos) | Goal::Trunk(pos) | Goal::Reach(pos) | Goal::Work(pos) => pos,
        Goal::Dry => here,
    }
}

fn overlaps_bot(pos: (f64, f64, f64), block: Pos) -> bool {
    let half = world::PLAYER_WIDTH / 2.0;
    let (bx, by, bz) = (f64::from(block.0), f64::from(block.1), f64::from(block.2));
    pos.0 + half > bx
        && pos.0 - half < bx + 1.0
        && pos.2 + half > bz
        && pos.2 - half < bz + 1.0
        && pos.1 + world::PLAYER_HEIGHT > by
        && pos.1 < by + 1.0
}

/// Whether standing at node `pos` satisfies `goal`.
pub(crate) fn reached_at(view: &world::WorldView, goal: Goal, pos: Pos, avoid: &[Pos]) -> bool {
    // Work is done standing on dry ground: a swimming bot is never on the ground, so a spot in
    // water would never count as arrived, and the bot would bob there until it gave up.
    let dry = || !pathfind::is_water(view.block(pos.0, pos.1, pos.2));
    match goal {
        Goal::At(target) => pos == target,
        Goal::Trunk(tree) => {
            let (dx, dz) = (pos.0 - tree.0, pos.2 - tree.2);
            dx.abs() <= 1 && dz.abs() <= 1 && (dx, dz) != (0, 0) && (pos.1 - tree.1).abs() <= 1 && dry()
        }
        Goal::Reach(target) | Goal::Work(target) => {
            let in_the_way = |cell: Pos| cell == target || avoid.contains(&cell);
            distance(eye(pos), center(target)) <= goal_reach(goal) - 0.3
                && !in_the_way(pos)
                && !in_the_way((pos.0, pos.1 + 1, pos.2))
                // Not right above the block, where placing it would push us up.
                && !(pos.0 == target.0 && pos.2 == target.2 && pos.1 == target.1 + 1)
                && dry()
                // Placing into an open cell goes by reach alone: a roof block is set from the
                // floor without its wall top in view. Digging and using things need sight.
                && (placing(view, goal) || in_sight(view, eye(pos), target))
        }
        Goal::Dry => false,
    }
}

/// Whether the bot, standing at `pos` in block `here`, has reached `goal`.
fn reached(view: &world::WorldView, goal: Goal, here: Pos, pos: (f64, f64, f64), avoid: &[Pos]) -> bool {
    match goal {
        // In the block is enough: bots that couldn't get the last tenth of a block to its
        // middle (a neighbour's edge, a step) shuffled at it until they timed out.
        Goal::At(target) => here == target,
        Goal::Trunk(_) | Goal::Reach(_) | Goal::Work(_) => {
            // Check the real position too: being at the edge of a good node isn't enough.
            let eyes = (pos.0, pos.1 + EYE_HEIGHT, pos.2);
            let target = goal_target(goal, here);
            // Anywhere in the right block will do: what counts is reach from where the eyes
            // really are. Insisting on its middle left bots shuffling across a block's edge,
            // in the spot already, until they timed out.
            reached_at(view, goal, here, avoid) && distance(eyes, center(target)) <= goal_reach(goal)
        }
        Goal::Dry => false,
    }
}

/// Whether `goal` is reaching an open cell to put a block in.
fn placing(view: &world::WorldView, goal: Goal) -> bool {
    matches!(goal, Goal::Reach(t) if !world::has_collision(view.block(t.0, t.1, t.2)))
}

fn goal_reach(goal: Goal) -> f64 {
    if matches!(goal, Goal::Work(_)) { WORK_REACH } else { REACH }
}

fn is_sapling(state: u16) -> bool {
    state != world::AIR && pumpkin_data::tag::Block::MINECRAFT_SAPLINGS.1.contains(&BlockStateId::new_or_air(state).to_block().id.as_u16())
}

/// Whether a sapling can grow at `at`: soil below, room above, and no trunk or sapling right
/// beside it to crowd it.
fn plantable(view: &world::WorldView, at: Pos) -> bool {
    let (x, y, z) = at;
    let soil = BlockStateId::new_or_air(view.block(x, y - 1, z)).to_block().id;
    let soils = [
        Block::DIRT.id,
        Block::GRASS_BLOCK.id,
        Block::PODZOL.id,
        Block::COARSE_DIRT.id,
        Block::ROOTED_DIRT.id,
        Block::MOSS_BLOCK.id,
        Block::MUD.id,
    ];
    let crowded = (-1..=1).any(|dx| {
        (-1..=1).any(|dz| {
            let state = view.block(x + dx, y, z + dz);
            (dx, dz) != (0, 0) && (world::is_log(state) || is_sapling(state))
        })
    });
    soils.contains(&soil) && is_open(view.block(x, y, z)) && is_open(view.block(x, y + 1, z)) && !crowded
}

/// The six blocks touching `pos`.
fn neighbours6(pos: Pos) -> [Pos; 6] {
    let (x, y, z) = pos;
    [(x, y - 1, z), (x, y + 1, z), (x, y, z - 1), (x, y, z + 1), (x - 1, y, z), (x + 1, y, z)]
}

/// The nearest of `cells` that is leaves the bot can break from where it stands: in reach and
/// in sight. Only leaves: nothing else is cleared to get at a tree.
fn leaf_to_break(senses: &Senses, cells: impl IntoIterator<Item = Pos>) -> Option<Pos> {
    let view = senses.world.view();
    let eyes = senses.eyes();
    cells
        .into_iter()
        .filter(|&(x, y, z)| world::is_leaves(view.block(x, y, z)))
        .filter(|&leaf| senses.can_reach(leaf) && in_sight(&view, eyes, leaf))
        .min_by(|&a, &b| reach_distance(eyes, a).total_cmp(&reach_distance(eyes, b)))
}

/// The spots straight beside `tree`'s trunk, level with its base, from which a bot can jump
/// onto the stump, and whether there is head room over them for the jump.
fn launch_spots(view: &world::WorldView, tree: Pos) -> Vec<(Pos, bool)> {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .map(|(dx, dz)| (tree.0 + dx, tree.1, tree.2 + dz))
        .filter(|&spot| can_stand(view, spot))
        .map(|spot| (spot, !world::has_collision(view.block(spot.0, spot.1 + 2, spot.2))))
        .collect()
}

/// When leaves fill every spot beside `tree`'s trunk, the next leaf to break to make room for
/// one: a way two blocks high is cut in through the leaves to a spot straight beside the base,
/// from the outside in, so each leaf is broken from right in front of it. The way with the
/// fewest leaves to break wins, then the one nearest `from`.
fn blocking_leaf(view: &world::WorldView, tree: Pos, from: Pos) -> Option<Pos> {
    let room = (-1..=1).any(|dx| {
        (-1..=1).any(|dz| {
            (-1..=1).any(|dy| {
                let pos = (tree.0 + dx, tree.1 + dy, tree.2 + dz);
                reached_at(view, Goal::Trunk(tree), pos, &[]) && can_stand(view, pos)
            })
        })
    });
    if room {
        return None;
    }
    let clearable = |(x, y, z): Pos| {
        let ground = view.block(x, y - 1, z);
        let firm = world::has_collision(ground) && !world::is_leaves(ground) && !world::is_log(ground);
        let open = |(x, y, z): Pos| {
            let state = view.block(x, y, z);
            world::is_leaves(state) || !world::has_collision(state)
        };
        firm && open((x, y, z)) && open((x, y + 1, z))
    };
    let leaves_in = |(x, y, z): Pos| {
        [(x, y, z), (x, y + 1, z)].into_iter().filter(|&(x, y, z)| world::is_leaves(view.block(x, y, z)))
    };
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .filter_map(|(dx, dz)| {
            let way: Vec<Pos> = (1..=3)
                .map(|r| (tree.0 + dx * r, tree.1, tree.2 + dz * r))
                .take_while(|&spot| clearable(spot))
                .collect();
            // The way must reach the trunk, and the outermost leaves go first.
            if way.first() != Some(&(tree.0 + dx, tree.1, tree.2 + dz)) {
                return None;
            }
            let count = way.iter().flat_map(|&spot| leaves_in(spot)).count();
            let next = way.iter().rev().find_map(|&spot| {
                let mut cells: Vec<Pos> = leaves_in(spot).collect();
                // The head-high leaf first: it is the one in the way of seeing in.
                cells.reverse();
                cells.first().copied()
            })?;
            let near = (way[0].0 - from.0).abs() + (way[0].2 - from.2).abs();
            Some(((count, near), next))
        })
        .min_by_key(|&(key, _)| key)
        .map(|(_, leaf)| leaf)
}

/// Whether eyes at `eyes` see `target` with nothing solid in between, the way a player has to
/// see a block to dig it or place against it. A solid block needs an open face turned towards
/// the eyes; an open cell (where something is to be placed) needs a clear line to its middle.
pub(crate) fn in_sight(view: &world::WorldView, eyes: (f64, f64, f64), target: Pos) -> bool {
    let c = center(target);
    if !world::has_collision(view.block(target.0, target.1, target.2)) {
        return clear_line(view, eyes, c, target);
    }
    [(0, -1, 0), (0, 1, 0), (0, 0, -1), (0, 0, 1), (-1, 0, 0), (1, 0, 0)].into_iter().any(|(dx, dy, dz)| {
        let side = (target.0 + dx, target.1 + dy, target.2 + dz);
        let (fx, fy, fz) = (f64::from(dx), f64::from(dy), f64::from(dz));
        let face = (c.0 + fx * 0.5, c.1 + fy * 0.5, c.2 + fz * 0.5);
        let towards = (eyes.0 - face.0) * fx + (eyes.1 - face.1) * fy + (eyes.2 - face.2) * fz > 0.0;
        towards && !world::has_collision(view.block(side.0, side.1, side.2)) && clear_line(view, eyes, face, target)
    })
}

/// Whether nothing solid but `target` itself lies on the line from `from` to `to`.
fn clear_line(view: &world::WorldView, from: (f64, f64, f64), to: (f64, f64, f64), target: Pos) -> bool {
    let steps = (distance(from, to) / 0.1).ceil().max(1.0) as i32;
    (1..steps).all(|i| {
        let t = f64::from(i) / f64::from(steps);
        let p = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t, from.2 + (to.2 - from.2) * t);
        let cell = (p.0.floor() as i32, p.1.floor() as i32, p.2.floor() as i32);
        cell == target || !world::has_collision(view.block(cell.0, cell.1, cell.2))
    })
}

/// The first solid block on the straight line from `eyes` to the middle of `target`, other
/// than `target` itself: what stands between a bot and the block it wants.
fn first_in_the_way(view: &world::WorldView, eyes: (f64, f64, f64), target: Pos) -> Option<Pos> {
    let to = center(target);
    let steps = (distance(eyes, to) / 0.05).ceil().max(1.0) as i32;
    (1..steps).find_map(|i| {
        let t = f64::from(i) / f64::from(steps);
        let p = (eyes.0 + (to.0 - eyes.0) * t, eyes.1 + (to.1 - eyes.1) * t, eyes.2 + (to.2 - eyes.2) * t);
        let cell = (p.0.floor() as i32, p.1.floor() as i32, p.2.floor() as i32);
        (cell != target && world::has_collision(view.block(cell.0, cell.1, cell.2))).then_some(cell)
    })
}

/// What a bucket used from `eyes` towards `to` meets, worked out as the server does: the first
/// block on the line that isn't air or water, or with `scoop`, still water too. With it, the
/// cell the line came from, which is where water is poured. Plants count as whole blocks.
fn bucket_hits(view: &world::WorldView, eyes: (f64, f64, f64), to: (f64, f64, f64), scoop: bool) -> Option<(Pos, Pos)> {
    const STEP: f64 = 0.01;
    /// How high still water stands in its block, with air above.
    const SURFACE: f64 = 8.0 / 9.0;
    let length = distance(eyes, to).max(1e-6);
    let along = |a: f64, b: f64, d: f64| a + (b - a) * d / length;
    let cell_of = |p: (f64, f64, f64)| (p.0.floor() as i32, p.1.floor() as i32, p.2.floor() as i32);
    let mut last = cell_of(eyes);
    for i in 1..=(BUCKET_REACH / STEP) as i32 {
        let d = f64::from(i) * STEP;
        let p = (along(eyes.0, to.0, d), along(eyes.1, to.1, d), along(eyes.2, to.2, d));
        let cell = cell_of(p);
        let state = view.block(cell.0, cell.1, cell.2);
        if is_any_air(state) {
            last = cell;
        } else if pathfind::is_water(state) {
            let covered = pathfind::is_water(view.block(cell.0, cell.1 + 1, cell.2));
            if scoop && is_water_source(state) && (covered || p.1 - p.1.floor() <= SURFACE) {
                return Some((cell, last));
            }
            last = cell;
        } else {
            return Some((cell, last));
        }
    }
    None
}

/// The yaw and pitch that make a bucket used from `eyes` scoop the water at `target`, or pour
/// into the hole there. Failing that, what's in the way.
fn bucket_aim(view: &world::WorldView, eyes: (f64, f64, f64), target: Pos, scoop: bool) -> Result<(f32, f32), Option<Pos>> {
    let (x, y, z) = (f64::from(target.0), f64::from(target.1), f64::from(target.2));
    let points: Vec<(f64, f64, f64)> = if scoop {
        [(0.5, 0.5), (0.3, 0.3), (0.7, 0.7), (0.3, 0.7), (0.7, 0.3)].into_iter().map(|(dx, dz)| (x + dx, y + 0.6, z + dz)).collect()
    } else {
        // The hole's floor, then its walls.
        std::iter::once((x + 0.5, y - 0.05, z + 0.5))
            .chain([0.3, 0.6, 0.8].into_iter().flat_map(|up| {
                [(1.05, 0.5), (-0.05, 0.5), (0.5, 1.05), (0.5, -0.05)].map(|(dx, dz)| (x + dx, y + up, z + dz))
            }))
            .collect()
    };
    let hits = |to| bucket_hits(view, eyes, to, scoop);
    let good = |&to: &(f64, f64, f64)| hits(to).is_some_and(|(hit, from)| if scoop { hit == target } else { from == target });
    points
        .iter()
        .copied()
        .find(good)
        .map(|to| look_at(eyes, to))
        .ok_or_else(|| hits(points[0]).map(|(hit, _)| hit))
}

/// What a lumberjack may break to get at a tree: leaves, wood and natural ground. Never
/// anything built, nor stone, ore or the like.
fn clearable(state: u16) -> bool {
    if world::is_leaves(state) || world::is_log(state) {
        return true;
    }
    let block = BlockStateId::new_or_air(state).to_block();
    [
        Block::DIRT.id,
        Block::GRASS_BLOCK.id,
        Block::PODZOL.id,
        Block::COARSE_DIRT.id,
        Block::ROOTED_DIRT.id,
        Block::MOSS_BLOCK.id,
        Block::MUD.id,
        Block::SAND.id,
        Block::GRAVEL.id,
    ]
    .contains(&block.id)
}

/// The eight spots beside a trunk, as ground/feet/head block names (`-` for air), with why
/// none would do to stand in: for the debug log.
fn tree_report(view: &world::WorldView, tree: Pos) -> String {
    let name = |p: Pos| {
        let state = view.block(p.0, p.1, p.2);
        if state == 0 { "-".to_string() } else { BlockStateId::new_or_air(state).to_block().name.to_string() }
    };
    let mut spots = Vec::new();
    for (dx, dz) in [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)] {
        let feet = (tree.0 + dx, tree.1, tree.2 + dz);
        let stand = (-1..=1).map(|dy| (feet.0, feet.1 + dy, feet.2)).find(|&p| can_stand(view, p) && !pathfind::is_water(view.block(p.0, p.1, p.2)));
        let what = format!("{}/{}/{}", name((feet.0, feet.1 - 1, feet.2)), name(feet), name((feet.0, feet.1 + 1, feet.2)));
        spots.push(match stand {
            Some(p) => format!("({dx},{dz}) ok at y{} [{what}]", p.1),
            None => format!("({dx},{dz}) no [{what}]"),
        });
    }
    spots.join(", ")
}

/// What a farmer sees of `soil` and what it holds, for the debug log when a till or plant
/// fails: the server says nothing when it refuses, so this is what there is to go on.
fn farm_report(senses: &Senses, soil: Pos) -> String {
    let name = |p: Pos| BlockStateId::new_or_air(senses.world.block(p.0, p.1, p.2)).to_block().name;
    let held = senses.inventory.held();
    let held = if held.is_empty() {
        "nothing".to_string()
    } else {
        format!("{}x{}", held.count, Item::from_id(held.item).map_or("?", |i| i.registry_key))
    };
    format!(
        "soil {soil:?} is {} with {} above, holding {held} in hotbar slot {}, eyes {:.2} from the block (server allows 5.5), standing at {:.2?}",
        name(soil),
        name((soil.0, soil.1 + 1, soil.2)),
        senses.inventory.selected,
        reach_distance(senses.eyes(), soil),
        senses.pos
    )
}

/// Where to stand to pick up what dropped at `cell`, a crop's place on the field (`field`
/// holds the cells above its soil). Players pick up items within a block of their sides, so
/// standing level beside it, off the field, does; that spares the farmland from being landed
/// on. Failing that, the cell itself.
fn pickup_spot(view: &world::WorldView, cell: Pos, field: &[Pos]) -> Pos {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .map(|(dx, dz)| (cell.0 + dx, cell.1, cell.2 + dz))
        .find(|&p| !field.contains(&p) && can_stand(view, p) && !pathfind::is_water(view.block(p.0, p.1, p.2)))
        .unwrap_or(cell)
}

/// Whether there is somewhere off the field (`field` holds the cells above its soil) to stand
/// with `target` in reach.
fn off_field_spot(view: &world::WorldView, target: Pos, field: &[Pos]) -> bool {
    let reach = WORK_REACH.ceil() as i32;
    (target.0 - reach..=target.0 + reach).any(|x| {
        (target.2 - reach..=target.2 + reach).any(|z| {
            (target.1 - 2..=target.1 + 2).any(|y| {
                let pos = (x, y, z);
                reached_at(view, Goal::Work(target), pos, field) && can_stand(view, pos)
            })
        })
    })
}

/// An ingredient as the material a bot would fetch for it.
pub fn material_of(ingredient: Ingredient) -> Option<Material> {
    match ingredient {
        Ingredient::Any(material) => Some(material),
        Ingredient::Item(item) => [
            Material::Planks,
            Material::Log,
            Material::Cobblestone,
            Material::Coal,
            Material::Charcoal,
            Material::IronIngot,
        ]
        .into_iter()
        .find(|m| m.matches(item)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::flat_test_world;

    #[test]
    fn look_at_matches_minecraft_angles() {
        // Yaw 0 looks towards +Z, 90 towards -X; positive pitch looks down.
        let (yaw, pitch) = look_at((0.0, 0.0, 0.0), (0.0, 0.0, 1.0));
        assert!(yaw.abs() < 1e-4 && pitch.abs() < 1e-4);
        let (yaw, _) = look_at((0.0, 0.0, 0.0), (-1.0, 0.0, 0.0));
        assert!((yaw - 90.0).abs() < 1e-4);
        let (_, pitch) = look_at((0.0, 1.0, 0.0), (0.0, 0.0, 1.0));
        assert!((pitch - 45.0).abs() < 1e-4);
    }

    #[test]
    fn tools_speed_up_digging() {
        let oak_log = Block::OAK_LOG.default_state.id.as_u16();
        let air = Item::AIR.id;
        assert_eq!(dig_ticks(oak_log, air), Some(61));
        // A wooden axe is twice as fast, a stone one four times.
        assert_eq!(dig_ticks(oak_log, Item::WOODEN_AXE.id), Some(31));
        assert_eq!(dig_ticks(oak_log, Item::STONE_AXE.id), Some(16));
        let stone = Block::STONE.default_state.id.as_u16();
        // By hand stone takes 7.5 seconds and drops nothing.
        assert_eq!(dig_ticks(stone, air), Some(151));
        assert_eq!(dig_ticks(stone, Item::WOODEN_PICKAXE.id), Some(24));
        let mut inventory = Inventory::default();
        assert!(!can_harvest(&inventory, stone));
        inventory.set_slot(20, Stack { item: Item::WOODEN_PICKAXE.id, count: 1 });
        assert!(can_harvest(&inventory, stone));
        assert_eq!(best_tool(&inventory, stone), Some(20));
        let poppy = Block::POPPY.default_state.id.as_u16();
        assert_eq!(dig_ticks(poppy, air), Some(1));
        let bedrock = Block::BEDROCK.default_state.id.as_u16();
        assert_eq!(dig_ticks(bedrock, air), None);
    }

    /// Runs `agent` in a simulated bot that walks where it's told and stands on the ground,
    /// until `stop` returns true for an action. Returns the bot's position. The bot's hotbar
    /// selection follows what it picks, and saplings it uses on soil get planted.
    fn simulate(
        world: &World,
        agent: &mut Agent,
        inventory: &Inventory,
        start: (f64, f64, f64),
        ticks: u32,
        mut stop: impl FnMut(&Action) -> bool,
    ) -> Option<(f64, f64, f64)> {
        let mut pos = start;
        let mut inventory = inventory.clone();
        for _ in 0..ticks {
            let senses = Senses {
                world,
                pos,
                on_ground: true,
                in_water: false,
                horizontal_collision: false,
                inventory: &inventory,
                food: 20,
            };
            let actions = agent.tick(&senses);
            for action in actions {
                if stop(&action) {
                    return Some(pos);
                }
                match action {
                    Action::SelectSlot(slot) => inventory.selected = slot,
                    Action::UseOn { against: (x, y, z), face: 1, .. }
                        if Material::Sapling.matches(inventory.held().item) && world.block(x, y + 1, z) == 0 =>
                    {
                        world.set_block(x, y + 1, z, Block::OAK_SAPLING.default_state.id.as_u16());
                    }
                    Action::Walk { dir_x, dir_z, speed } => {
                        pos.0 += dir_x * 0.2 * speed;
                        pos.2 += dir_z * 0.2 * speed;
                    }
                    Action::Jump | Action::Sink => {}
                    // Breaking blocks happens at once in this world.
                    Action::FinishDig { pos: block, .. } | Action::StartDig { pos: block, .. }
                        if BlockStateId::new_or_air(world.block(block.0, block.1, block.2))
                            .to_block()
                            .hardness
                            == 0.0 =>
                    {
                        world.set_block(block.0, block.1, block.2, 0);
                    }
                    Action::FinishDig { pos: block, .. } => world.set_block(block.0, block.1, block.2, 0),
                    _ => {}
                }
                // Standing on a block the walk ended up on top of.
                let here = node_of(pos.0, pos.1, pos.2);
                let view = world.view();
                if !can_stand(&view, here) {
                    for dy in [1, -1, 2, -2] {
                        if can_stand(&view, (here.0, here.1 + dy, here.2)) {
                            pos.1 = f64::from(here.1 + dy);
                            break;
                        }
                    }
                }
            }
        }
        None
    }

    #[test]
    fn fells_a_whole_tall_trunk() {
        let world = flat_test_world();
        let oak_log = Block::OAK_LOG.default_state.id.as_u16();
        let leaves = Block::OAK_LEAVES.default_state.id.as_u16();
        // Eight logs: too tall to reach the top from the ground.
        for y in 64..72 {
            world.set_block(6, y, 0, oak_log);
        }
        world.set_block(6, 72, 0, leaves);
        let inventory = Inventory::default();
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Chop {
            tree: (6, 64, 0),
            dig: None,
            topped: false,
        };
        let mut stood_on_stump = false;
        simulate(&world, &mut agent, &inventory, (0.5, 64.0, 0.5), 2000, |action| {
            if let Action::FinishDig { pos, .. } = action
                && pos.1 >= 71
            {
                stood_on_stump = true;
            }
            false
        });
        assert!(stood_on_stump, "the top logs need the bot on the stump");
        for y in 64..72 {
            assert!(!world::is_log(world.block(6, y, 0)), "log at y={y} left standing, task {:?}", agent.task);
        }
    }

    /// A tree at `base`: a trunk `height` logs tall with a canopy wrapped round it from
    /// `canopy` blocks up, two wide, narrowing to one at the top.
    fn leafy_tree(world: &World, base: Pos, height: i32, canopy: i32) {
        let oak_log = Block::OAK_LOG.default_state.id.as_u16();
        let leaves = Block::OAK_LEAVES.default_state.id.as_u16();
        let (x, y, z) = base;
        for dy in 0..height {
            world.set_block(x, y + dy, z, oak_log);
        }
        for dy in canopy..=height {
            let radius: i32 = if dy < height - 1 { 2 } else { 1 };
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    let corner = dx.abs() == 2 && dz.abs() == 2;
                    if !corner && !world::is_log(world.block(x + dx, y + dy, z + dz)) {
                        world.set_block(x + dx, y + dy, z + dz, leaves);
                    }
                }
            }
        }
    }

    /// Lets a bot starting at `start` fell `tree`; returns the agent and what it broke.
    fn chop_tree(world: &World, tree: Pos, start: (f64, f64, f64), ticks: u32) -> (Agent, Vec<(Pos, u16)>) {
        let inventory = Inventory::default();
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Chop { tree, dig: None, topped: false };
        let mut broke = Vec::new();
        simulate(world, &mut agent, &inventory, start, ticks, |action| {
            if let Action::FinishDig { pos, .. } | Action::StartDig { pos, .. } = *action {
                broke.push((pos, world.block(pos.0, pos.1, pos.2)));
            }
            false
        });
        (agent, broke)
    }

    fn logs_left(world: &World, tree: Pos, height: i32) -> Vec<i32> {
        (0..height).map(|dy| tree.1 + dy).filter(|&y| world::is_log(world.block(tree.0, y, tree.2))).collect()
    }

    #[test]
    fn fells_a_trunk_wrapped_in_leaves() {
        // An oak: the canopy hangs from the third log up, so the jump onto the stump has no
        // head room and the top logs are hidden from the ground.
        let world = flat_test_world();
        let tree = (6, 64, 0);
        leafy_tree(&world, tree, 6, 2);
        let (agent, broke) = chop_tree(&world, tree, (0.5, 64.0, 0.5), 2400);
        assert_eq!(logs_left(&world, tree, 6), Vec::<i32>::new(), "task {:?}", agent.task);
        // Only the tree went: some leaves to get at it, never the ground.
        assert!(broke.iter().all(|&(_, state)| world::is_log(state) || world::is_leaves(state) || state == 0), "{broke:?}");
        let leaves = broke.iter().filter(|&&(_, state)| world::is_leaves(state)).count();
        assert!(leaves <= 6, "broke {leaves} leaves to fell one oak: {broke:?}");
        assert!((-16..32).all(|x| world::has_collision(world.block(x, 63, 0))));
    }

    #[test]
    fn walks_in_under_a_canopy_hanging_at_head_height() {
        // What lumberjacks met in the forest: a wide canopy one block off the ground, leaf
        // litter underfoot, and no open spot anywhere near the trunk.
        let world = flat_test_world();
        let tree = (8, 64, 0);
        for y in 64..69 {
            world.set_block(tree.0, y, tree.2, Block::OAK_LOG.default_state.id.as_u16());
        }
        for x in 4..=12 {
            for z in -4..=4 {
                if (x, z) != (tree.0, tree.2) {
                    world.set_block(x, 65, z, Block::OAK_LEAVES.default_state.id.as_u16());
                    world.set_block(x, 64, z, Block::LEAF_LITTER.default_state.id.as_u16());
                }
            }
        }
        let (agent, broke) = chop_tree(&world, tree, (0.5, 64.0, 0.5), 2400);
        assert!(logs_left(&world, tree, 5).iter().all(|&y| y > 66), "logs left {:?}, task {:?}", logs_left(&world, tree, 5), agent.task);
        assert!(broke.iter().all(|&(_, state)| world::is_log(state) || world::is_leaves(state) || state == 0), "{broke:?}");
    }

    #[test]
    fn digs_a_straight_way_to_a_tree_no_path_leads_to() {
        // A trunk walled in by dirt three high: there's no walking round it, nor jumping over.
        let world = flat_test_world();
        let tree = (8, 64, 0);
        for y in 64..68 {
            world.set_block(tree.0, y, tree.2, Block::OAK_LOG.default_state.id.as_u16());
        }
        for x in 6..=10 {
            for z in -2..=2 {
                if (x - tree.0).abs() == 2 || (z - tree.2).abs() == 2 {
                    for y in 64..67 {
                        world.set_block(x, y, z, Block::DIRT.default_state.id.as_u16());
                    }
                }
            }
        }
        let (agent, broke) = chop_tree(&world, tree, (3.5, 64.0, 0.5), 2400);
        assert!(!world::is_log(world.block(tree.0, tree.1, tree.2)), "trunk still there, task {:?}", agent.task);
        // Only dirt from the wall and the tree itself went.
        assert!(broke.iter().all(|&(_, state)| world::is_log(state) || state == 0 || clearable(state)), "{broke:?}");
        assert!(broke.iter().filter(|&&(_, state)| !world::is_log(state) && state != 0).count() <= 4, "{broke:?}");
    }

    #[test]
    fn makes_room_beside_a_trunk_in_low_leaves() {
        // Leaves from the second log up fill every spot beside the trunk at head height.
        let world = flat_test_world();
        let tree = (6, 64, 0);
        leafy_tree(&world, tree, 6, 1);
        let (agent, broke) = chop_tree(&world, tree, (0.5, 64.0, 0.5), 2400);
        assert_eq!(logs_left(&world, tree, 6), Vec::<i32>::new(), "task {:?}", agent.task);
        assert!(broke.iter().all(|&(_, state)| world::is_log(state) || world::is_leaves(state) || state == 0), "{broke:?}");
    }

    #[test]
    fn leaves_no_gap_under_a_tall_leafy_trunk() {
        // Ten logs: the top is out of reach even from the stump, but nothing in reach is left
        // floating over a gap: what's left starts out of reach.
        let world = flat_test_world();
        let tree = (6, 64, 0);
        leafy_tree(&world, tree, 10, 4);
        let (agent, _) = chop_tree(&world, tree, (0.5, 64.0, 0.5), 2400);
        let left = logs_left(&world, tree, 10);
        // From the stump, eyes are at 66.62: the server's reach covers up to about y 71.
        assert!(left.iter().all(|&y| y >= 71), "logs {left:?} left, task {:?}", agent.task);
        assert!(!matches!(agent.task, Task::Chop { .. }), "still chopping: {:?}", agent.task);
    }

    fn with_saplings() -> Inventory {
        let mut inventory = Inventory::default();
        inventory.set_hotbar(4, Stack { item: Item::OAK_SAPLING.id, count: 3 });
        inventory
    }

    #[test]
    fn replants_where_a_tree_was_felled() {
        let world = flat_test_world();
        let spot = (8, 64, 3);
        world.set_block(8, 63, 3, Block::GRASS_BLOCK.default_state.id.as_u16());
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Plant { at: spot, wait: 0, tries: 0 };
        // The bot starts right on the spot, as it does after picking up the logs, and places
        // from beside it.
        let end = simulate(&world, &mut agent, &with_saplings(), (8.5, 64.0, 3.5), 200, |action| {
            matches!(action, Action::UseOn { .. })
        });
        let at = end.expect("the bot should use a sapling on the soil");
        // A sapling has no collision, so the server takes it even with the bot's edge over
        // the spot; standing in it is what's avoided.
        assert_ne!(node_of(at.0, at.1, at.2), spot, "planted from on the spot at {at:?}");
        // Carry on from there till the sapling is in.
        simulate(&world, &mut agent, &with_saplings(), at, 200, |_| false);
        assert!(is_sapling(world.block(spot.0, spot.1, spot.2)), "no sapling, task {:?}", agent.task);
        assert!(!matches!(agent.task, Task::Plant { .. }), "{:?}", agent.task);
    }

    #[test]
    fn no_saplings_in_town() {
        let world = flat_test_world();
        // Every spot of this test world is in the town round here.
        Colony::shared().found((0, 64, 0));
        let tree = (8, 64, 3);
        world.set_block(8, 63, 3, Block::GRASS_BLOCK.default_state.id.as_u16());
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Collect { at: tree, ticks: 0, tree: Some(tree) };
        let mut used = false;
        simulate(&world, &mut agent, &with_saplings(), (8.5, 64.0, 3.5), 100, |action| {
            used |= matches!(action, Action::UseOn { .. });
            false
        });
        assert!(!used && !is_sapling(world.block(tree.0, tree.1, tree.2)), "task {:?}", agent.task);
    }

    #[test]
    fn saplings_need_soil_and_room() {
        let world = flat_test_world();
        world.set_block(8, 63, 3, Block::GRASS_BLOCK.default_state.id.as_u16());
        assert!(plantable(&world.view(), (8, 64, 3)));
        // Not beside a trunk or another sapling, nor on stone.
        world.set_block(9, 64, 3, Block::OAK_LOG.default_state.id.as_u16());
        assert!(!plantable(&world.view(), (8, 64, 3)));
        world.set_block(9, 64, 3, Block::OAK_SAPLING.default_state.id.as_u16());
        assert!(!plantable(&world.view(), (8, 64, 3)));
        world.set_block(2, 63, 3, Block::STONE.default_state.id.as_u16());
        assert!(!plantable(&world.view(), (2, 64, 3)));
    }

    #[test]
    fn places_stairs_facing_the_ridge() {
        let world = flat_test_world();
        let stone = 1;
        world.set_block(3, 64, 0, stone);
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, Stack { item: Item::OAK_STAIRS.id, count: 4 });
        let mut agent = Agent::new();
        agent.founded = true;
        let colony = Colony::shared();
        colony.found((0, 64, 0));
        let job = BuildJob {
            plot: 999,
            step: crate::colony::Step {
                pos: (3, 65, 0),
                kind: StepKind::Place(Material::WoodenStairs, Some(crate::schematic::Facing::South)),
            },
        };
        agent.task = agent.start_build(job);
        let mut placed = None;
        simulate(&world, &mut agent, &inventory, (0.5, 64.0, 2.5), 300, |action| {
            if let Action::UseOn { against, face, yaw, cursor } = action {
                placed = Some((*against, *face, *yaw, *cursor));
                true
            } else {
                false
            }
        });
        let (against, face, yaw, cursor) = placed.expect("the bot should place the stairs");
        assert_eq!((against, face), ((3, 64, 0), 1));
        assert_eq!(yaw, Some(0.0));
        assert!(cursor.1 >= 0.5);
    }

    #[test]
    fn opens_only_shut_doors_just_ahead() {
        use pumpkin_data::block_properties::OakDoorLikeProperties;
        let world = flat_test_world();
        let shut = Block::OAK_DOOR.default_state.id.as_u16();
        let mut props = OakDoorLikeProperties::from_state_id(BlockStateId::new_or_air(shut));
        props.open = true;
        let open = props.to_state_id(&Block::OAK_DOOR).as_u16();
        assert!(pathfind::is_closed_door(shut) && !pathfind::is_closed_door(open));
        world.set_block(3, 64, 0, shut);
        let nodes: Vec<Pos> = (0..6).map(|x| (x, 64, 0)).collect();
        // The door is the node after next: not yet.
        assert_eq!(door_ahead(&world.view(), &nodes, 0), None);
        assert_eq!(door_ahead(&world.view(), &nodes, 2), Some((3, 64, 0)));
        // An open one is left alone, or we'd shut it in our own face.
        world.set_block(3, 64, 0, open);
        assert_eq!(door_ahead(&world.view(), &nodes, 2), None);
        // The top half of a door counts too.
        world.set_block(4, 65, 0, shut);
        assert_eq!(door_ahead(&world.view(), &nodes, 3), Some((4, 65, 0)));
    }

    #[test]
    fn steps_off_a_block_someone_will_build() {
        let cells = [(5, 64, 5)];
        assert!(step_off((0.5, 64.0, 0.5), &cells).is_none());
        let Some((site, Action::Walk { dir_x, .. })) = step_off((5.2, 64.0, 5.5), &cells) else {
            panic!("expected a step away");
        };
        assert_eq!(site, (5, 64, 5));
        // Away from the middle of the block, towards the side we're already on.
        assert!(dir_x < 0.0);
    }

    #[test]
    fn does_not_hop_under_a_low_ceiling() {
        let hops = |ceiling: bool| {
            let world = flat_test_world();
            if ceiling {
                world.set_block(1, 66, 0, 1);
            }
            let empty = Inventory::default();
            let mut agent = Agent::new();
            let senses = Senses { horizontal_collision: true, pos: (0.5, 64.0, 0.5), ..senses_at(&world, &empty, false, 20) };
            let mut actions = Vec::new();
            agent.travel(&senses, Goal::Reach((8, 64, 0)), &[], &mut actions);
            assert!(actions.iter().any(|a| matches!(a, Action::Walk { .. })));
            actions.iter().any(|a| matches!(a, Action::Jump))
        };
        assert!(hops(false), "bumping into something, it hops");
        assert!(!hops(true), "a hop would only hit the ceiling");
    }

    #[test]
    fn dips_under_a_ledge_low_over_the_water() {
        let world = flat_test_world();
        let water = Block::WATER.default_state.id.as_u16();
        // A walled channel with a ledge over its middle, one block of air above the water.
        for x in 0..=6 {
            for y in 63..=66 {
                world.set_block(x, y, -1, 1);
                world.set_block(x, y, 1, 1);
            }
            world.set_block(x, 63, 0, water);
        }
        for y in 63..=66 {
            world.set_block(-1, y, 0, 1);
        }
        world.set_block(1, 65, 0, 1);
        let empty = Inventory::default();
        let swim = |y: f64| {
            let mut agent = Agent::new();
            let senses = Senses { on_ground: false, pos: (0.5, y, 0.5), ..senses_at(&world, &empty, true, 20) };
            let mut actions = Vec::new();
            agent.travel(&senses, Goal::Reach((12, 64, 0)), &[], &mut actions);
            let has = |f: fn(&Action) -> bool| actions.iter().any(f);
            (has(|a| matches!(a, Action::Sink)), has(|a| matches!(a, Action::Jump)))
        };
        assert_eq!(swim(63.4), (true, false), "too high to fit under it");
        assert_eq!(swim(62.9), (false, true), "low enough: hold that height");
        world.set_block(1, 65, 0, 0);
        assert_eq!(swim(63.4), (false, true), "nothing overhead: stay up");
    }

    #[test]
    fn an_escape_goes_on_until_it_is_really_out() {
        let world = flat_test_world();
        // A shaft with a step in it: up on the step, it's still a hole.
        for x in -3..=3 {
            for z in -3..=3 {
                for y in 64..=67 {
                    world.set_block(x, y, z, 1);
                }
            }
        }
        for y in 65..=67 {
            world.set_block(0, y, 0, 0);
            world.set_block(1, y, 0, 0);
        }
        let empty = Inventory::default();
        let on_step = Senses { pos: (0.5, 65.0, 0.5), ..senses_at(&world, &empty, false, 20) };
        let mut agent = Agent::new();
        let task = agent.escape(&on_step, None, 1, (1, 64, 0), &mut Vec::new());
        assert!(matches!(task, Task::Escape { from: (0, 65, 0), .. }), "{task:?}");
        // Halfway up to the step, it carries on towards it.
        let rising = Senses { on_ground: false, pos: (1.4, 64.8, 0.5), ..senses_at(&world, &empty, false, 20) };
        let mut actions = Vec::new();
        world.set_block(1, 64, 0, 0);
        // The step is the only side that can be climbed.
        for (x, z) in [(2, 0), (1, 1), (1, -1)] {
            world.set_block(x, 65, z, Block::BEDROCK.default_state.id.as_u16());
        }
        let task = agent.escape(&rising, None, 1, (1, 64, 0), &mut actions);
        assert!(matches!(task, Task::Escape { steps: 1, from: (1, 64, 0), .. }), "{task:?}");
        assert!(actions.iter().any(|a| matches!(a, Action::Walk { .. })), "{actions:?}");
        let open = flat_test_world();
        let outside = Senses { pos: (0.5, 64.0, 0.5), ..senses_at(&open, &empty, false, 20) };
        let task = agent.escape(&outside, None, 1, (1, 63, 0), &mut Vec::new());
        assert!(!matches!(task, Task::Escape { .. }), "{task:?}");
    }

    fn senses_at<'a>(world: &'a World, inventory: &'a Inventory, in_water: bool, food: u32) -> Senses<'a> {
        Senses {
            world,
            pos: (0.5, 64.0, 0.5),
            on_ground: true,
            in_water,
            horizontal_collision: false,
            inventory,
            food,
        }
    }

    #[test]
    fn escape_tries_another_side_after_a_block_wont_break() {
        let world = flat_test_world();
        // Standing at the bottom of a hole two blocks deep.
        world.set_block(0, 62, 0, 0);
        world.set_block(0, 63, 0, 0);
        let empty = Inventory::default();
        let senses = Senses { pos: (0.5, 62.0, 0.5), ..senses_at(&world, &empty, false, 20) };
        let from = senses.here();
        let mut agent = Agent::new();
        let mut actions = Vec::new();
        let first = match agent.escape(&senses, None, 0, from, &mut actions) {
            Task::Escape { dig: Some(dig), .. } => dig,
            other => panic!("expected a step to dig, got {other:?}"),
        };
        // The server never lets that block go: the next try cuts a step elsewhere.
        agent.escape_failed.push(first.pos);
        match agent.escape(&senses, None, 0, from, &mut actions) {
            Task::Escape { dig: Some(dig), .. } => assert_ne!(dig.pos, first.pos),
            other => panic!("expected another step to dig, got {other:?}"),
        }
        // Out of the hole, the failures are forgotten.
        let up = Senses { pos: (1.5, 63.0, 0.5), ..senses_at(&world, &empty, false, 20) };
        agent.escape(&up, None, 0, from, &mut actions);
        assert!(agent.escape_failed.is_empty());
    }

    #[test]
    fn reflexes_come_before_any_job() {
        let world = flat_test_world();
        let mut agent = Agent::new();
        let mut actions = Vec::new();
        let empty = Inventory::default();
        assert!(matches!(agent.reflexes(&senses_at(&world, &empty, true, 20), &mut actions), Some(Task::GetDry)));
        // Dirt in the pockets is thrown out.
        let mut dirt = Inventory::default();
        dirt.set_hotbar(0, Stack { item: Item::DIRT.id, count: 3 });
        assert!(agent.reflexes(&senses_at(&world, &dirt, false, 20), &mut actions).is_some());
        assert!(actions.iter().any(|a| matches!(a, Action::Click { mode: ClickMode::Throw, .. })));
        // Stuck in a hole: dig out.
        agent.stuck = 6;
        assert!(matches!(agent.reflexes(&senses_at(&world, &empty, false, 20), &mut actions), Some(Task::Escape { .. })));
        agent.stuck = 0;
        // Fed, dry and tidy: on to work.
        assert!(agent.reflexes(&senses_at(&world, &empty, false, 20), &mut actions).is_none());
        let mut bread = Inventory::default();
        bread.set_hotbar(0, Stack { item: Item::BREAD.id, count: 2 });
        assert!(matches!(agent.reflexes(&senses_at(&world, &bread, false, 5), &mut actions), Some(Task::Eat { .. })));
    }

    #[test]
    fn one_bot_places_a_station_at_a_time() {
        let site = (9000, 64, 9000);
        assert!(claim_station(site, 9001));
        assert!(claim_station(site, 9001));
        assert!(!claim_station(site, 9002));
        release_station(site, 9001);
        assert!(claim_station(site, 9002));
        release_station(site, 9002);
    }

    /// Runs a farmer standing still beside the field, with a server that tills, plants and
    /// breaks the way Pumpkin does: a hoe in hand turns grass or dirt with air above into
    /// farmland, seeds in hand put wheat on farmland with air above, and plants break at once.
    /// Stops when `done` says so. Returns what the bot did, in order. The bot stands at x 19.5, right beside the plot at x 20,
    /// well away from where other tests leave things lying in the shared colony.
    fn farm_until(world: &World, agent: &mut Agent, inventory: &mut Inventory, done: impl Fn(&World) -> bool) -> Vec<String> {
        let mut log = Vec::new();
        for _ in 0..200 {
            if done(world) {
                return log;
            }
            let senses = Senses {
                world,
                pos: (19.5, 64.0, 0.5),
                on_ground: true,
                in_water: false,
                horizontal_collision: false,
                inventory,
                food: 20,
            };
            let actions = agent.tick(&senses);
            for action in actions {
                match action {
                    Action::SelectSlot(slot) => {
                        inventory.selected = slot;
                        log.push(format!("select {slot}"));
                    }
                    Action::StartDig { pos: (x, y, z), .. } => {
                        if BlockStateId::new_or_air(world.block(x, y, z)).to_block().hardness == 0.0 {
                            world.set_block(x, y, z, 0);
                        }
                        log.push(format!("dig {:?}", (x, y, z)));
                    }
                    Action::UseOn { against: (x, y, z), face, .. } => {
                        let held = inventory.held().item;
                        let ground = BlockStateId::new_or_air(world.block(x, y, z)).to_block().id;
                        let air_above = world.block(x, y + 1, z) == 0;
                        if face == 1 && air_above && Material::Hoe.matches(held) && [Block::GRASS_BLOCK.id, Block::DIRT.id].contains(&ground) {
                            world.set_block(x, y, z, Block::FARMLAND.default_state.id.as_u16());
                        }
                        if face == 1 && air_above && Material::Seeds.matches(held) && ground == Block::FARMLAND.id {
                            world.set_block(x, y + 1, z, Block::WHEAT.default_state.id.as_u16());
                        }
                        let name = Item::from_id(held).map_or("?", |i| i.registry_key);
                        log.push(format!("use {name} on {:?} face {face}", (x, y, z)));
                    }
                    _ => {}
                }
            }
        }
        panic!("the farmer never got there: {log:?}, task {:?}", agent.task);
    }

    #[test]
    fn a_farmer_clears_grass_tills_and_plants() {
        let world = flat_test_world();
        let soil = (20, 63, 0);
        world.set_block(soil.0, soil.1, soil.2, Block::GRASS_BLOCK.default_state.id.as_u16());
        world.set_block(soil.0, soil.1 + 1, soil.2, Block::SHORT_GRASS.default_state.id.as_u16());
        let mut inventory = Inventory::default();
        inventory.set_hotbar(1, Stack { item: Item::STONE_HOE.id, count: 1 });
        inventory.set_hotbar(2, Stack { item: Item::WHEAT_SEEDS.id, count: 4 });
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Farm { job: FarmJob::Till(soil), dig: None, wait: 0, attempts: 0 };
        let tilled = farm_until(&world, &mut agent, &mut inventory, |w| is_farmland(w.block(20, 63, 0)));
        assert_eq!(tilled, ["dig (20, 64, 0)", "select 1", "use stone_hoe on (20, 63, 0) face 1"]);

        agent.task = Task::Farm { job: FarmJob::Plant(soil), dig: None, wait: 0, attempts: 0 };
        let planted = farm_until(&world, &mut agent, &mut inventory, |w| is_wheat(w.block(20, 64, 0)));
        assert_eq!(planted, ["select 2", "use wheat_seeds on (20, 63, 0) face 1"]);
    }

    #[test]
    fn a_farmer_walks_over_the_harvest_to_pick_it_up() {
        let world = flat_test_world();
        let soil = (20, 63, 0);
        world.set_block(soil.0, soil.1, soil.2, Block::FARMLAND.default_state.id.as_u16());
        world.set_block(soil.0, soil.1 + 1, soil.2, Block::WHEAT.states[7].id.as_u16());
        let mut inventory = Inventory::default();
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Farm { job: FarmJob::Harvest(soil), dig: None, wait: 0, attempts: 0 };
        let log = farm_until(&world, &mut agent, &mut inventory, |w| w.block(20, 64, 0) == 0);
        assert_eq!(log, ["dig (20, 64, 0)"]);
        // The wheat and seeds lie where it grew: the farmer goes and stands by it, off the field.
        let senses = Senses { pos: (19.5, 64.0, 0.5), ..senses_at(&world, &inventory, false, 20) };
        agent.tick(&senses);
        assert!(matches!(agent.task, Task::Collect { at: (21, 64, 0), .. }), "{:?}", agent.task);
        // Hemmed in by more of the field, it stands on the crop's own block.
        let field = [(20, 64, 0), (21, 64, 0), (19, 64, 0), (20, 64, 1), (20, 64, -1)];
        assert_eq!(pickup_spot(&world.view(), (20, 64, 0), &field), (20, 64, 0));
    }

    #[test]
    fn a_bucket_is_aimed_as_the_server_follows_it() {
        let world = flat_test_world();
        let water = Block::WATER.default_state.id.as_u16();
        let hole = (20, 63, 0);
        // What a look meets, worked out from its angles alone.
        let follow = |eyes: (f64, f64, f64), (yaw, pitch): (f32, f32), scoop: bool| {
            let (yaw, pitch) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
            let to = (eyes.0 - yaw.sin() * pitch.cos(), eyes.1 - pitch.sin(), eyes.2 + yaw.cos() * pitch.cos());
            bucket_hits(&world.view(), eyes, to, scoop)
        };
        // From anywhere a bot may stand beside the hole or a block further off.
        let spots: Vec<(f64, f64, f64)> = [(-1.9, 0.5), (-1.0, 0.1), (-0.5, 0.5), (-0.1, 0.9), (0.5, 1.5), (1.4, -0.4), (2.3, 0.5)]
            .into_iter()
            .map(|(dx, dz)| (20.0 + dx, 64.0 + EYE_HEIGHT, dz))
            .collect();
        world.set_block(hole.0, hole.1, hole.2, 0);
        for &eyes in &spots {
            let aim = bucket_aim(&world.view(), eyes, hole, false).unwrap_or_else(|b| panic!("no aim from {eyes:?}: {b:?}"));
            assert_eq!(follow(eyes, aim, false).unwrap().1, hole, "from {eyes:?}");
        }
        world.set_block(hole.0, hole.1, hole.2, water);
        for &eyes in &spots {
            let aim = bucket_aim(&world.view(), eyes, hole, true).unwrap();
            assert_eq!(follow(eyes, aim, true).unwrap().0, hole, "from {eyes:?}");
        }
        // Running water isn't scooped, and grass over it is in the way.
        world.set_block(hole.0, hole.1, hole.2, Block::WATER.states[2].id.as_u16());
        assert!(bucket_aim(&world.view(), spots[0], hole, true).is_err());
        world.set_block(hole.0, hole.1, hole.2, 0);
        world.set_block(hole.0, hole.1 + 1, hole.2, Block::SHORT_GRASS.default_state.id.as_u16());
        assert_eq!(bucket_aim(&world.view(), spots[2], hole, false), Err(Some((20, 64, 0))));
    }

    /// A farmer who stands still and does one farm job, with a server that handles buckets,
    /// dirt and digging. Returns what's in the farmer's hand at the end.
    fn water_work(world: &World, agent: &mut Agent, inventory: &mut Inventory, job: FarmJob, done: impl Fn(&World, &Inventory) -> bool) -> u16 {
        agent.founded = true;
        agent.task = Task::Farm { job, dig: None, wait: 0, attempts: 0 };
        for _ in 0..200 {
            if done(world, inventory) {
                return inventory.held().item;
            }
            let senses = Senses { pos: (19.5, 64.0, 0.5), ..senses_at(world, inventory, false, 20) };
            let eyes = senses.eyes();
            for action in agent.tick(&senses) {
                match action {
                    Action::SelectSlot(slot) => inventory.selected = slot,
                    Action::FinishDig { pos, .. } => world.set_block(pos.0, pos.1, pos.2, 0),
                    Action::UseOn { against, face: 1, .. } if inventory.held().item == Item::DIRT.id => {
                        world.set_block(against.0, against.1 + 1, against.2, Block::DIRT.default_state.id.as_u16());
                    }
                    Action::UseAimed { yaw, pitch } => {
                        let (yaw, pitch) = (f64::from(yaw).to_radians(), f64::from(pitch).to_radians());
                        let to = (eyes.0 - yaw.sin() * pitch.cos(), eyes.1 - pitch.sin(), eyes.2 + yaw.cos() * pitch.cos());
                        let slot = inventory.selected;
                        let empty = Material::Bucket.matches(inventory.held().item);
                        let Some((hit, from)) = bucket_hits(&world.view(), eyes, to, empty) else { continue };
                        if empty && is_water_source(world.block(hit.0, hit.1, hit.2)) {
                            world.set_block(hit.0, hit.1, hit.2, 0);
                            inventory.set_hotbar(slot, Stack { item: Item::WATER_BUCKET.id, count: 1 });
                        } else if Material::WaterBucket.matches(inventory.held().item) {
                            world.set_block(from.0, from.1, from.2, Block::WATER.default_state.id.as_u16());
                            inventory.set_hotbar(slot, Stack { item: Item::BUCKET.id, count: 1 });
                        }
                    }
                    _ => {}
                }
            }
        }
        panic!("{job:?} never got done; task {:?}", agent.task);
    }

    #[test]
    fn a_farmer_digs_the_hole_fills_a_bucket_and_pours_it_in() {
        let world = flat_test_world();
        let (water, hole) = ((20, 63, 0), (18, 63, 0));
        world.set_block(water.0, water.1, water.2, Block::WATER.default_state.id.as_u16());
        world.set_block(hole.0, hole.1, hole.2, Block::DIRT.default_state.id.as_u16());
        let mut inventory = Inventory::default();
        inventory.set_hotbar(3, Stack { item: Item::BUCKET.id, count: 1 });
        inventory.set_hotbar(4, Stack { item: Item::DIRT.id, count: 2 });
        let mut agent = Agent::new();
        water_work(&world, &mut agent, &mut inventory, FarmJob::DigHole(hole), |w, _| w.block(hole.0, hole.1, hole.2) == 0);
        let held = water_work(&world, &mut agent, &mut inventory, FarmJob::FillBucket(water), |_, i| {
            i.count(|item| Material::WaterBucket.matches(item)) == 1
        });
        assert_eq!(held, Item::WATER_BUCKET.id);
        let held = water_work(&world, &mut agent, &mut inventory, FarmJob::PlaceWater(hole), |w, _| {
            is_water_source(w.block(hole.0, hole.1, hole.2))
        });
        assert_eq!(held, Item::BUCKET.id);
        // The dry hole left where the water was is a dip like any other. (Throwing dirt away is
        // for bots that aren't levelling; this goes straight to the job.)
        let pos = (19.5, 64.0, 0.5);
        let mut actions = Vec::new();
        inventory.selected = 4;
        let senses = Senses { pos, ..senses_at(&world, &inventory, false, 20) };
        let task = agent.farm(&senses, FarmJob::FillIn(water), None, 0, 0, &mut actions);
        assert!(matches!(task, Task::Farm { attempts: 1, .. }), "{task:?}");
        assert!(actions.iter().any(|a| matches!(a, Action::UseOn { against: (20, 62, 0), face: 1, .. })), "{actions:?}");
    }

    #[test]
    fn one_bucket_is_taken_off_a_stack_of_them() {
        let world = flat_test_world();
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, stack(Item::STONE_HOE.id, 1));
        let mut slots = vec![Stack::default(); 27 + 36];
        slots[4] = stack(Item::BUCKET.id, 3);
        inventory.open = Some(crate::inventory::Window { id: 7, loaded: true, slots, state_id: 9 });
        let errand = Errand { withdraw: vec![(Material::Bucket, 1)], ..Errand::default() };
        let mut actions = Vec::new();
        let mut agent = Agent::new();
        // A chest of its own, as the colony is shared between tests.
        agent.chest(&senses_at(&world, &inventory, false, 20), (9100, 64, 9100), errand, Stage::Working, &mut actions);
        let clicks: Vec<(i16, i8, ClickMode)> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Click { window: 7, slot, button, mode, .. } => Some((*slot, *button, *mode)),
                _ => None,
            })
            .collect();
        // Pick the stack up, put one down in the first free pocket, put the rest back.
        assert_eq!(clicks, [(4, 0, ClickMode::Pickup), (27, 1, ClickMode::Pickup), (4, 0, ClickMode::Pickup)]);
    }

    #[test]
    fn work_is_done_from_dry_ground_not_water() {
        let world = flat_test_world();
        let tree = (8, 64, 4);
        // A pond on the west side of the trunk, its surface level with the ground.
        world.set_block(7, 63, 4, Block::WATER.default_state.id.as_u16());
        let view = world.view();
        assert!(!reached_at(&view, Goal::Trunk(tree), (7, 63, 4), &[]));
        assert!(reached_at(&view, Goal::Trunk(tree), (9, 64, 4), &[]));
        assert!(!reached_at(&view, Goal::Work((8, 63, 4)), (7, 63, 4), &[]));
    }

    #[test]
    fn blocks_are_worked_in_sight_and_close_not_through_walls() {
        let world = flat_test_world();
        let view = world.view();
        let stand = (10, 64, 0);
        // The ground in front is in sight and in close reach.
        assert!(reached_at(&view, Goal::Work((11, 63, 0)), stand, &[]));
        // Three blocks off is in reach for placing, but too far for close work.
        assert!(reached_at(&view, Goal::Reach((13, 64, 0)), stand, &[]));
        assert!(!reached_at(&view, Goal::Work((13, 64, 0)), stand, &[]));
        drop(view);
        // A wall in between hides what is behind it.
        world.set_block(11, 64, 0, 1);
        world.set_block(11, 65, 0, 1);
        let view = world.view();
        assert!(in_sight(&view, eye(stand), (11, 64, 0)));
        assert!(!in_sight(&view, eye(stand), (12, 64, 0)));
        // Digging behind it is out; placing goes by reach, as a roof is set from the floor.
        assert!(!reached_at(&view, Goal::Work((12, 63, 0)), stand, &[]));
        assert!(reached_at(&view, Goal::Reach((12, 64, 0)), stand, &[]));
        // A chest behind the wall can't be opened from here.
        drop(view);
        world.set_block(12, 64, 0, Block::CHEST.default_state.id.as_u16());
        let view = world.view();
        assert!(!reached_at(&view, Goal::Reach((12, 64, 0)), stand, &[]));
        // Ground with ground all round it but the wall's foot shows no open face at all.
        assert!(!in_sight(&view, eye(stand), (11, 62, 0)));
    }

    #[test]
    fn farmers_stand_beside_the_field_when_they_can() {
        let world = flat_test_world();
        let field: Vec<Pos> = (2..6).flat_map(|x| (0..2).map(move |z| (x, 64, z))).collect();
        // Off the field, within reach of a block in its middle.
        assert!(off_field_spot(&world.view(), (3, 63, 0), &field));
        // A field in a pit with nothing but the field to stand on: the bot must use it.
        let walled: Vec<Pos> = (-8..8).flat_map(|x| (-8..8).map(move |z| (x, 64, z))).collect();
        for &(x, y, z) in &walled {
            if !(-1..=1).contains(&x) || !(-1..=1).contains(&z) {
                world.set_block(x, y, z, 1);
                world.set_block(x, y + 1, z, 1);
            }
        }
        let pit: Vec<Pos> = (-1..=1).flat_map(|x| (-1..=1).map(move |z| (x, 64, z))).collect();
        assert!(!off_field_spot(&world.view(), (0, 63, 0), &pit));
    }

    fn stack(item: u16, count: u8) -> Stack {
        Stack { item, count }
    }

    #[test]
    fn furnace_moves_take_out_then_load_then_fuel() {
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, stack(Item::RAW_IRON.id, 5));
        inventory.set_hotbar(1, stack(Item::OAK_PLANKS.id, 10));
        let load = FurnaceLoad {
            input: Some(Material::RawIron),
            inputs: 4,
            fuel: Some(Material::Planks),
        };
        let empty = Stack::default();
        // What's done comes out first.
        let done = [empty, empty, stack(Item::IRON_INGOT.id, 2)];
        assert_eq!(furnace_step(&done, &inventory, &load), Some(FurnaceMove::TakeOutput));
        // Something else in the input slot is taken out.
        let other = [stack(Item::OAK_LOG.id, 1), empty, empty];
        assert_eq!(furnace_step(&other, &inventory, &load), Some(FurnaceMove::ClearInput));
        // The ore goes in, as many as asked...
        let hotbar = |i: usize| HOTBAR_START + i;
        assert_eq!(
            furnace_step(&[empty; 3], &inventory, &load),
            Some(FurnaceMove::Put { from: hotbar(0), to: 0, count: 4 })
        );
        // ...then planks for four smelts: 4 x 200 ticks at 300 a plank is three of them.
        let loaded = FurnaceLoad { inputs: 0, ..load };
        let ore_in = [stack(Item::RAW_IRON.id, 4), empty, empty];
        assert_eq!(furnace_step(&ore_in, &inventory, &loaded), Some(FurnaceMove::Put { from: hotbar(1), to: 1, count: 3 }));
        // Enough fuel there, or another fuel burning: nothing more to do.
        let fuelled = [stack(Item::RAW_IRON.id, 4), stack(Item::OAK_PLANKS.id, 3), empty];
        assert_eq!(furnace_step(&fuelled, &inventory, &loaded), None);
        let coal = [stack(Item::RAW_IRON.id, 4), stack(Item::COAL.id, 1), empty];
        assert_eq!(furnace_step(&coal, &inventory, &loaded), None);
        // Nothing to smelt, no fuel goes in.
        assert_eq!(furnace_step(&[empty; 3], &inventory, &loaded), None);
    }

    #[test]
    fn a_bot_at_the_furnace_clicks_the_ore_into_the_input_slot() {
        let world = flat_test_world();
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, stack(Item::RAW_IRON.id, 5));
        // The furnace's three slots, then our 36.
        inventory.open = Some(crate::inventory::Window {
            id: 4,
            loaded: true,
            slots: vec![Stack::default(); 39],
            state_id: 9,
        });
        let senses = senses_at(&world, &inventory, false, 20);
        let mut agent = Agent::new();
        let load = FurnaceLoad {
            input: Some(Material::RawIron),
            inputs: 3,
            fuel: None,
        };
        let mut actions = Vec::new();
        let task = agent.tend_furnace(&senses, (9100, 64, 9100), load, Stage::Working, 0, &mut actions);
        let clicks: Vec<(i16, i8, ClickMode)> = actions
            .iter()
            .filter_map(|a| match *a {
                Action::Click { window: 4, slot, button, mode, .. } => Some((slot, button, mode)),
                _ => None,
            })
            .collect();
        // Hotbar slot 0 shows as window slot 3 + 27: picked up, three dropped in, put back.
        let ore = 3 + 27;
        assert_eq!(
            clicks,
            vec![
                (ore, 0, ClickMode::Pickup),
                (0, 1, ClickMode::Pickup),
                (0, 1, ClickMode::Pickup),
                (0, 1, ClickMode::Pickup),
                (ore, 0, ClickMode::Pickup)
            ]
        );
        let Task::Furnace { load, stage, rounds, .. } = task else {
            panic!("expected to wait at the furnace, got {task:?}");
        };
        assert_eq!((load.inputs, stage, rounds), (0, Stage::Settling(4), 1));
    }

    #[test]
    fn a_deposit_keeps_the_best_tool() {
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, stack(Item::WOODEN_PICKAXE.id, 1));
        inventory.set_hotbar(4, stack(Item::IRON_PICKAXE.id, 1));
        inventory.set_hotbar(5, stack(Item::BREAD.id, 3));
        let kept = kept_slots(&inventory, &[(Material::Pickaxe, 1), (Material::Bread, 8)]);
        assert_eq!(kept, vec![HOTBAR_START + 4, HOTBAR_START + 5]);
    }
}
