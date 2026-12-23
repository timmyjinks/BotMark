//! One colony bot's brain: takes a role from the colony, picks work for it, walks there and
//! does it. Each tick it looks at what the bot senses and returns what the bot should do, which
//! the client carries out. What each role chooses to do lives in `roles`; this is how it's done.

use std::sync::atomic::{AtomicU32, Ordering};

use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{Block, BlockStateId};

use crate::colony::{BuildJob, Colony, FarmJob, Role, StepKind, is_farmland, support_face};
use crate::inventory::{Inventory, MAIN_START, HOTBAR_START};
use crate::pathfind::{self, Pos, can_stand, find_path, is_open, node_of};
use crate::recipes::{Ingredient, Material, Recipe};
use crate::world::{self, World};

/// The server allows 4.5 blocks plus one from the eyes to the nearest point of the block.
/// Measured to the block's middle, this stays inside that.
pub const REACH: f64 = 4.8;
pub const EYE_HEIGHT: f64 = 1.62;
/// The server's 5.5 to a block's nearest point, less a margin.
const DIG_REACH: f64 = 5.0;
const PATH_BUDGET: usize = 4000;
/// Ticks without reaching the next path node before the bot gives up on the path.
const STALL_TICKS: u32 = 50;
const MAX_REPLANS: u32 = 4;
/// Long trips are made of several partial paths; this many is too far.
const MAX_SEGMENTS: u32 = 20;
/// A task taking longer than this (two minutes) is stuck somehow, so the bot drops it.
const TASK_TIMEOUT: u32 = 2400;
/// Ticks to wait for a bite before reeling in; the server's longest wait is 600.
const FISH_WAIT: u32 = 700;
/// Casts before the fisher goes to hand over its catch.
const MAX_CASTS: u32 = 6;
/// Bots eat below this much food, out of 20.
pub const HUNGRY: u32 = 14;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

pub struct Senses<'a> {
    pub world: &'a World,
    pub pos: (f64, f64, f64),
    pub on_ground: bool,
    pub in_water: bool,
    pub horizontal_collision: bool,
    pub inventory: &'a Inventory,
    pub food: u32,
    /// A fishing bobber splashed near us since last tick.
    pub bite: bool,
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
    /// Stand where a block is in reach, without being in its way.
    Reach(Pos),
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
    /// Take everything the chest holds, as far as pockets allow.
    pub take_all: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FishStage {
    Travel,
    Cast,
    /// Cast; waiting for the splash.
    Waiting,
    /// Reeled in; waiting for the catch to land in our pockets.
    Reel,
}

#[derive(Debug)]
pub enum Task {
    Idle { ticks: u32 },
    Wander { target: Pos },
    GetDry,
    /// `topped` once the bot has cut all it can reach of the trunk's top.
    Chop { tree: Pos, dig: Option<Dig>, topped: bool },
    Collect { at: Pos, ticks: u32, tree: Option<Pos> },
    Build { job: BuildJob, dig: Option<Dig>, wait: u32, attempts: u32 },
    Quarry { target: Pos, dig: Option<Dig> },
    Farm { job: FarmJob, dig: Option<Dig>, wait: u32, attempts: u32 },
    Seeds { target: Pos, dig: Option<Dig> },
    Chest { chest: Pos, errand: Errand, stage: Stage },
    Craft { recipe: Recipe, times: u32, table: Option<Pos>, stage: Stage, takes: u32 },
    PlaceStation { pos: Pos, material: Material, wait: u32, attempts: u32 },
    Eat { ticks: u32 },
    /// Fish from the bank beside the water block `spot`; `casts` counts the casts so far.
    Fish { spot: Pos, stage: FishStage, ticks: u32, casts: u32 },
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
            Self::Build { .. } => "building",
            Self::Quarry { .. } => "quarrying",
            Self::Farm { .. } => "farming",
            Self::Seeds { .. } => "gathering seeds",
            Self::Chest { .. } => "at the stockpile",
            Self::Craft { .. } => "crafting",
            Self::PlaceStation { .. } => "setting up the square",
            Self::Eat { .. } => "eating",
            Self::Fish { .. } => "fishing",
            Self::Escape { .. } => "digging out"
        }
    }
}

pub struct Agent {
    pub id: u32,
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
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            role: Role::Lumberjack,
            task: Task::Idle { ticks: 20 },
            route: None,
            founded: false,
            ticks: 0,
            task_ticks: 0,
            stuck: 0,
            door_cooldown: 0,
        }
    }

    /// The server moved us, so whatever path we were on no longer starts where we are.
    pub fn on_teleport(&mut self) {
        self.route = None;
    }

    /// Gives up the current task and its claims, e.g. when the bot died or left.
    pub fn abandon(&mut self) {
        let colony = Colony::shared();
        match std::mem::replace(&mut self.task, Task::Idle { ticks: 40 }) {
            Task::Chop { tree, .. } | Task::Collect { tree: Some(tree), .. } => {
                colony.release_tree(tree, false);
            }
            Task::Build { job, .. } => colony.release_build(job),
            Task::Quarry { target, .. } => colony.release_dig(target),
            Task::Farm { job, .. } => colony.release_farm(job),
            _ => {}
        }
        self.route = None;
    }

    pub fn leave(&mut self) {
        self.abandon();
        Colony::shared().leave(self.id);
    }

    pub fn tick(&mut self, senses: &Senses) -> Vec<Action> {
        self.ticks += 1;
        let colony = Colony::shared();
        if self.ticks.is_multiple_of(10) {
            self.role = colony.report(self.id, senses.pos, self.task.activity());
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
            Task::Build {
                job,
                dig,
                wait,
                attempts,
            } => self.build(senses, job, dig, wait, attempts, &mut actions),
            Task::Quarry { target, dig } => self.quarry(senses, target, dig, &mut actions),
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
            Task::Fish {
                spot,
                stage,
                ticks,
                casts,
            } => self.fish(senses, spot, stage, ticks, casts, &mut actions),
            Task::Escape { dig, steps, from } => self.escape(senses, dig, steps, from, &mut actions),
        };

        if std::mem::discriminant(&self.task) == before {
            self.task_ticks += 1;
            if self.task_ticks > TASK_TIMEOUT && !matches!(self.task, Task::Idle { .. }) {
                log::debug!("Bot {} gave up on {:?}", self.id, self.task);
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
        if is_open(state) {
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
        // Give the server a second to tell us the block is gone, then try again.
        if dig.finished && dig.ticks >= dig.needed + 20 {
            dig.attempts += 1;
            if dig.attempts >= 2 {
                log::debug!("Bot {} couldn't break {:?}", self.id, dig.pos);
                return DigResult::Failed;
            }
            dig.ticks = 0;
            dig.finished = false;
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
        let Some((against, face)) = support_face(&senses.world.view(), target, !upright) else {
            return false;
        };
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
        true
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

    fn chop(&mut self, senses: &Senses, tree: Pos, dig: Option<Dig>, topped: bool, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Chop { tree, dig: Some(dig), topped },
                DigResult::Done => Task::Chop { tree, dig: None, topped },
                DigResult::Failed => {
                    colony.tree_failed(tree);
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
            && reached(Goal::Trunk(tree), here, senses.pos, &[]);

        // Fell what we can reach from where we stand, lowest first.
        if (on_stump || beside)
            && let Some(&log) = logs.iter().find(|&&log| senses.can_reach(log))
        {
            return match self.new_dig(senses, log) {
                Some(dig) => Task::Chop { tree, dig: Some(dig), topped },
                None => {
                    colony.tree_failed(tree);
                    self.rest()
                }
            };
        }
        if on_stump {
            // Whatever is still up there is out of reach even from the stump.
            return self.take_stump(senses, tree, base_there, actions);
        }
        if !beside {
            return match self.travel(senses, Goal::Trunk(tree), &[], actions) {
                Travel::Walking => Task::Chop { tree, dig: None, topped },
                Travel::Arrived => Task::Chop { tree, dig: None, topped },
                Travel::Failed => {
                    colony.tree_failed(tree);
                    self.rest()
                }
            };
        }
        // The rest is too high from the ground: stand on the stump, a block higher.
        if !topped && !logs.is_empty() {
            let stump_free = {
                let view = senses.world.view();
                base_there && can_stand(&view, stump_top)
            };
            if stump_free {
                return match self.travel(senses, Goal::At(stump_top), &[], actions) {
                    Travel::Walking | Travel::Arrived => Task::Chop { tree, dig: None, topped },
                    // Can't get up there: leave the top, take the stump.
                    Travel::Failed => Task::Chop { tree, dig: None, topped: true },
                };
            }
        }
        self.take_stump(senses, tree, base_there, actions)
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
                Colony::shared().tree_failed(tree);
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
                    self.replant(senses, tree, actions);
                }
                self.rest()
            }
        }
    }

    /// Plants a sapling where a tree stood, so the forest grows back.
    fn replant(&self, senses: &Senses, tree: Pos, actions: &mut Vec<Action>) {
        let view = senses.world.view();
        let soil = BlockStateId::new_or_air(view.block(tree.0, tree.1 - 1, tree.2)).to_block();
        let fits = is_open(view.block(tree.0, tree.1, tree.2))
            && [Block::DIRT.id, Block::GRASS_BLOCK.id, Block::PODZOL.id, Block::COARSE_DIRT.id]
                .contains(&soil.id);
        drop(view);
        if fits
            && senses.can_reach(tree)
            && self.hold(senses.inventory, |i| Material::Sapling.matches(i), actions)
        {
            self.use_on_top(senses, (tree.0, tree.1 - 1, tree.2), actions);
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
            StepKind::Clear => is_open(state),
            StepKind::Place(..) => !is_open(state),
        };
        if done {
            colony.release_build(job);
            // Keep building straight away while we have materials.
            return match colony.claim_build(senses.world, self.id, senses.pos, |m| {
                senses.inventory.count(|i| m.matches(i)) > 0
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
                    colony.release_build(job);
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
            colony.release_build(job);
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
                colony.release_build(job);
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
                    colony.release_build(job);
                    self.rest()
                }
            },
            StepKind::Place(material, facing) => {
                if senses.inventory.count(|i| material.matches(i)) == 0 {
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
                    // Someone else is standing there; come back to it later.
                    colony.release_build(job);
                    return self.rest();
                }
                // Stick to the wood the plot is already made of, else our largest stack.
                let item = crate::roles::block_item(
                    senses.inventory,
                    material,
                    colony.wood_of_plot(job.plot),
                );
                if !self.hold(senses.inventory, |i| i == item, actions) {
                    return Task::Build {
                        job,
                        dig: None,
                        wait: 1,
                        attempts,
                    };
                }
                let upright = facing.is_some();
                if !self.use_on(senses, target, facing.map(|f| f.yaw()), upright, actions) {
                    colony.release_build(job);
                    return self.rest();
                }
                if material == Material::WoodenStairs {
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
                    // On to the next block of the staircase without stopping.
                    match colony.claim_dig(senses.world, self.id, senses.pos) {
                        Some(next) => Task::Quarry { target: next, dig: None },
                        None => self.rest(),
                    }
                }
                DigResult::Failed => {
                    colony.release_dig(target);
                    self.rest()
                }
            };
        }
        let state = senses.world.block(target.0, target.1, target.2);
        if is_open(state) {
            colony.release_dig(target);
            return self.rest();
        }
        if !can_harvest(senses.inventory, state) {
            // Stone without a pickaxe drops nothing.
            colony.release_dig(target);
            colony.request_tool(self.id, Material::Pickaxe);
            return self.rest();
        }
        match self.travel(senses, Goal::Reach(target), &[], actions) {
            Travel::Walking => Task::Quarry { target, dig: None },
            Travel::Failed => {
                colony.release_dig(target);
                self.rest()
            }
            Travel::Arrived => match self.new_dig(senses, target) {
                Some(dig) => Task::Quarry { target, dig: Some(dig) },
                None => {
                    colony.release_dig(target);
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
                FarmJob::Plant(_) => !is_open(view.block(crop.0, crop.1, crop.2)),
                FarmJob::Harvest(_) => is_open(view.block(crop.0, crop.1, crop.2)),
            }
        };
        if view_done && dig.is_none() {
            colony.release_farm(job);
            if matches!(job, FarmJob::Harvest(_)) {
                colony.count("harvested");
            }
            // Next job straight away, like replanting what we just harvested.
            let has_hoe = senses.inventory.count(|i| Material::Hoe.matches(i)) > 0;
            let has_seeds = senses.inventory.count(|i| Material::Seeds.matches(i)) > 0;
            return match colony.claim_farm(senses.world, self.id, senses.pos, has_hoe, has_seeds) {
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
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Farm {
                    job,
                    dig: Some(dig),
                    wait,
                    attempts,
                },
                // Wait a moment to pick up the wheat and seeds.
                DigResult::Done => Task::Farm {
                    job,
                    dig: None,
                    wait: 10,
                    attempts,
                },
                DigResult::Failed => {
                    colony.release_farm(job);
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
        if attempts >= 3 {
            colony.release_farm(job);
            return self.rest();
        }
        let target = if matches!(job, FarmJob::Harvest(_)) { crop } else { soil };
        match self.travel(senses, Goal::Reach(target), &[crop], actions) {
            Travel::Walking => {
                return Task::Farm {
                    job,
                    dig: None,
                    wait,
                    attempts,
                };
            }
            Travel::Failed => {
                colony.release_farm(job);
                return self.rest();
            }
            Travel::Arrived => {}
        }
        let tool: fn(u16) -> bool = match job {
            FarmJob::Till(_) => |i| Material::Hoe.matches(i),
            FarmJob::Plant(_) => |i| Material::Seeds.matches(i),
            FarmJob::Harvest(_) => {
                return match self.new_dig(senses, crop) {
                    Some(dig) => Task::Farm {
                        job,
                        dig: Some(dig),
                        wait: 0,
                        attempts: attempts + 1,
                    },
                    None => self.rest(),
                };
            }
        };
        if senses.inventory.count(tool) == 0 {
            colony.release_farm(job);
            return self.rest();
        }
        if !self.hold(senses.inventory, tool, actions) {
            return Task::Farm {
                job,
                dig: None,
                wait: 1,
                attempts,
            };
        }
        self.use_on_top(senses, soil, actions);
        Task::Farm {
            job,
            dig: None,
            wait: 8,
            attempts: attempts + 1,
        }
    }

    /// Breaks grass for seeds, then walks over to pick them up.
    fn seeds(&mut self, senses: &Senses, target: Pos, dig: Option<Dig>, actions: &mut Vec<Action>) -> Task {
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Seeds { target, dig: Some(dig) },
                DigResult::Done | DigResult::Failed => Task::Collect {
                    at: target,
                    ticks: 10,
                    tree: None,
                },
            };
        }
        if is_open(senses.world.block(target.0, target.1, target.2)) {
            return self.rest();
        }
        match self.travel(senses, Goal::Reach(target), &[], actions) {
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
                    let mut kept: Vec<(Material, u32)> = errand.keep.iter().map(|&(m, _)| (m, 0)).collect();
                    for slot in MAIN_START..HOTBAR_START + 9 {
                        let stack = senses.inventory.slot(slot);
                        if stack.is_empty() {
                            continue;
                        }
                        // Keep up to the asked amount of each kept material, in whole stacks.
                        let keep = errand.keep.iter().position(|(m, _)| m.matches(stack.item));
                        if let Some(i) = keep
                            && kept[i].1 < errand.keep[i].1
                        {
                            kept[i].1 += u32::from(stack.count);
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
                    let mut have = senses.inventory.count(|i| material.matches(i));
                    for (slot, stack) in window.slots[..container].iter().enumerate() {
                        if have >= wanted {
                            break;
                        }
                        if !stack.is_empty() && material.matches(stack.item) {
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
                let tools = [Material::Axe, Material::Pickaxe, Material::Hoe, Material::Shovel];
                if errand.withdraw.iter().any(|(m, _)| tools.contains(m)) {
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
            return self.rest();
        }
        if wait > 0 {
            return next(wait - 1, attempts);
        }
        if attempts >= 4 || senses.inventory.count(|i| material.matches(i)) == 0 {
            return self.rest();
        }
        match self.travel(senses, Goal::Reach(pos), &[], actions) {
            Travel::Walking => next(0, attempts),
            Travel::Failed => self.rest(),
            Travel::Arrived => {
                if let Some(nudge) = self.step_out_of(senses, pos) {
                    actions.push(nudge);
                    return next(0, attempts);
                }
                if !self.hold(senses.inventory, |i| material.matches(i), actions) {
                    return next(1, attempts);
                }
                if !self.use_on(senses, pos, None, true, actions) {
                    return self.rest();
                }
                next(10, attempts + 1)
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

    /// Casts a line at the water block `spot`, waits for the bite, and reels in, a few times
    /// over; then takes the catch home.
    fn fish(&mut self, senses: &Senses, spot: Pos, stage: FishStage, ticks: u32, casts: u32, actions: &mut Vec<Action>) -> Task {
        let again = |stage, ticks| Task::Fish { spot, stage, ticks, casts };
        let is_rod = |i| Material::FishingRod.matches(i);
        if stage != FishStage::Travel && (senses.in_water || senses.inventory.open.is_some()) {
            // Swept into the water or another window opened: the line is no good any more.
            return self.rest();
        }
        match stage {
            FishStage::Travel => {
                if senses.inventory.count(is_rod) == 0 {
                    return self.rest();
                }
                match self.travel(senses, Goal::Reach(spot), &[], actions) {
                    Travel::Walking => again(FishStage::Travel, 0),
                    Travel::Failed => self.rest(),
                    Travel::Arrived => again(FishStage::Cast, 0),
                }
            }
            FishStage::Cast => {
                if !self.hold(senses.inventory, is_rod, actions) {
                    // Give up if the rod can't be got into hand.
                    return if ticks > 40 { self.rest() } else { again(FishStage::Cast, ticks + 1) };
                }
                let (yaw, pitch) = look_at(senses.eyes(), center(spot));
                actions.push(Action::Look { yaw, pitch });
                // The look has to reach the server before the cast does, so wait a couple of ticks.
                if ticks < 2 {
                    return again(FishStage::Cast, ticks + 1);
                }
                actions.push(Action::UseItem);
                again(FishStage::Waiting, 0)
            }
            FishStage::Waiting => {
                if senses.bite {
                    actions.push(Action::UseItem);
                    Colony::shared().count("fish");
                    return Task::Fish { spot, stage: FishStage::Reel, ticks: 0, casts: casts + 1 };
                }
                if ticks >= FISH_WAIT {
                    // Nothing bit: reel the line in empty and end the session.
                    actions.push(Action::UseItem);
                    return Task::Fish { spot, stage: FishStage::Reel, ticks: 0, casts: MAX_CASTS };
                }
                again(FishStage::Waiting, ticks + 1)
            }
            FishStage::Reel => {
                if ticks < 20 {
                    return again(FishStage::Reel, ticks + 1);
                }
                if casts < MAX_CASTS {
                    // Caught something; cast again for more.
                    return again(FishStage::Cast, 0);
                }
                self.rest()
            }
        }
    }

    /// Cuts a step into the side of the hole we're in, towards town, and climbs onto it, a
    /// block at a time until we can walk again.
    fn escape(&mut self, senses: &Senses, dig: Option<Dig>, steps: u32, from: Pos, actions: &mut Vec<Action>) -> Task {
        if let Some(dig) = dig {
            return match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => Task::Escape { dig: Some(dig), steps, from },
                DigResult::Done => Task::Escape { dig: None, steps, from },
                DigResult::Failed => self.abort_escape(),
            };
        }
        let here = senses.here();
        if here.1 > from.1 {
            // Up a block: see whether we can walk from here.
            self.stuck = 0;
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
                || cells.iter().any(|&c| !breakable(c) || liquid(c))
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
            return Task::Escape { dig: None, steps: steps + 1, from };
        }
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
        if standing && reached(goal, here, senses.pos, avoid) && !(senses.in_water && matches!(goal, Goal::Dry)) {
            self.route = None;
            return Travel::Arrived;
        }

        let needs_path = match &self.route {
            None => true,
            Some(route) => route.index >= route.nodes.len() || route.stalled >= STALL_TICKS,
        };
        if needs_path {
            let (replans, segments) = match &self.route {
                None => (0, 0),
                // The end of a partial path is progress, not a failure.
                Some(r) if !r.complete && r.stalled < STALL_TICKS => (r.replans, r.segments + 1),
                Some(r) => (r.replans + 1, r.segments + 1),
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
                    _ => reached_at(goal, pos, avoid),
                })
            };
            let Some(path) = found else {
                log::debug!("Bot {} found no path to {goal:?} from {here:?}", self.id);
                // An unreachable goal is one thing; being unable to go anywhere is another.
                let view = senses.world.view();
                let boxed_in = find_path(&view, here, here, 300, |pos| {
                    (pos.0 - here.0).abs().max((pos.2 - here.2).abs()) >= 4
                })
                .is_none_or(|path| !path.complete);
                // Boxed in counts fast; nowhere being reachable for a while counts too.
                self.stuck += if boxed_in { 2 } else { 1 };
                self.route = None;
                return Travel::Failed;
            };
            self.stuck = 0;
            self.route = Some(Route {
                goal,
                nodes: path.nodes,
                index: 0,
                complete: path.complete,
                stalled: 0,
                replans,
                segments,
            });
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
        // A closed door in the way: open it. A shut one is what stops us walking on.
        self.door_cooldown = self.door_cooldown.saturating_sub(1);
        let door = {
            let view = senses.world.view();
            [next, (next.0, next.1 + 1, next.2)]
                .into_iter()
                .find(|&(dx, dy, dz)| pathfind::is_door(view.block(dx, dy, dz)))
        };
        if let Some(door) = door
            && horizontal < 1.6
            && (senses.horizontal_collision || route.stalled > 8)
            && self.door_cooldown == 0
        {
            self.door_cooldown = 30;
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
        if (climbing || swimming_up || (senses.horizontal_collision && horizontal > 0.4))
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

fn goal_key(goal: Goal) -> (u8, Pos) {
    match goal {
        Goal::At(pos) => (0, pos),
        Goal::Trunk(pos) => (1, pos),
        Goal::Reach(pos) => (2, pos),
        Goal::Dry => (3, (0, 0, 0)),
    }
}

fn goal_target(goal: Goal, here: Pos) -> Pos {
    match goal {
        Goal::At(pos) | Goal::Trunk(pos) | Goal::Reach(pos) => pos,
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
fn reached_at(goal: Goal, pos: Pos, avoid: &[Pos]) -> bool {
    match goal {
        Goal::At(target) => pos == target,
        Goal::Trunk(tree) => {
            let (dx, dz) = (pos.0 - tree.0, pos.2 - tree.2);
            dx.abs() <= 1 && dz.abs() <= 1 && (dx, dz) != (0, 0) && (pos.1 - tree.1).abs() <= 1
        }
        Goal::Reach(target) => {
            let in_the_way = |cell: Pos| cell == target || avoid.contains(&cell);
            distance(eye(pos), center(target)) <= REACH - 0.3
                && !in_the_way(pos)
                && !in_the_way((pos.0, pos.1 + 1, pos.2))
                // Not right above the block, where placing it would push us up.
                && !(pos.0 == target.0 && pos.2 == target.2 && pos.1 == target.1 + 1)
        }
        Goal::Dry => false,
    }
}

/// Whether the bot, standing at `pos` in block `here`, has reached `goal`.
fn reached(goal: Goal, here: Pos, pos: (f64, f64, f64), avoid: &[Pos]) -> bool {
    let centered = {
        let dx = pos.0 - (f64::from(here.0) + 0.5);
        let dz = pos.2 - (f64::from(here.2) + 0.5);
        dx.hypot(dz) < 0.4
    };
    match goal {
        Goal::At(target) => here == target && centered,
        Goal::Trunk(_) | Goal::Reach(_) => {
            // Check the real position too: being at the edge of a good node isn't enough.
            let eyes = (pos.0, pos.1 + EYE_HEIGHT, pos.2);
            let target = goal_target(goal, here);
            centered && reached_at(goal, here, avoid) && distance(eyes, center(target)) <= REACH
        }
        Goal::Dry => false,
    }
}

/// An ingredient as the material a bot would fetch for it.
pub fn material_of(ingredient: Ingredient) -> Option<Material> {
    match ingredient {
        Ingredient::Any(material) => Some(material),
        Ingredient::Item(item) => [Material::Planks, Material::Log, Material::Cobblestone]
            .into_iter()
            .find(|m| m.matches(item)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::Stack;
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
    /// until `stop` returns true for an action. Returns the bot's position.
    fn simulate(
        world: &World,
        agent: &mut Agent,
        inventory: &Inventory,
        start: (f64, f64, f64),
        ticks: u32,
        mut stop: impl FnMut(&Action) -> bool,
    ) -> Option<(f64, f64, f64)> {
        let mut pos = start;
        for _ in 0..ticks {
            let senses = Senses {
                world,
                pos,
                on_ground: true,
                in_water: false,
                horizontal_collision: false,
                inventory,
                food: 20,
                bite: false,
            };
            for action in agent.tick(&senses) {
                if stop(&action) {
                    return Some(pos);
                }
                match action {
                    Action::Walk { dir_x, dir_z, speed } => {
                        pos.0 += dir_x * 0.2 * speed;
                        pos.2 += dir_z * 0.2 * speed;
                    }
                    Action::Jump => {}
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
}
