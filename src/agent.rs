//! One colony bot's brain: picks a job from the colony, walks there and does it. Each tick it
//! looks at what the bot senses and returns what the bot should do, which the client carries out.

use std::sync::atomic::{AtomicU32, Ordering};

use pumpkin_data::BlockStateId;

use crate::colony::{BuildJob, Colony, Job, StepKind, support_face};
use crate::inventory::{Inventory, is_log_item};
use crate::pathfind::{self, Pos, can_stand, find_path, is_open, node_of};
use crate::world::{self, World};

/// Bots fetch wood until they carry this many logs, then build until they run out.
const BUILD_WITH: u32 = 16;
/// The server allows 4.5 blocks plus one from the eyes to the block's box; stay well inside.
const REACH: f64 = 4.3;
const EYE_HEIGHT: f64 = 1.62;
const PATH_BUDGET: usize = 4000;
/// Ticks without reaching the next path node before the bot gives up on the path.
const STALL_TICKS: u32 = 50;
const MAX_REPLANS: u32 = 4;
/// Long trips are made of several partial paths; this many is too far.
const MAX_SEGMENTS: u32 = 20;
/// A task taking longer than this (two minutes) is stuck somehow, so the bot drops it.
const TASK_TIMEOUT: u32 = 2400;

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

pub struct Senses<'a> {
    pub world: &'a World,
    pub pos: (f64, f64, f64),
    pub on_ground: bool,
    pub in_water: bool,
    pub horizontal_collision: bool,
    pub inventory: &'a Inventory,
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
    Place { against: Pos, face: u8, cursor: (f32, f32, f32) },
    Chat(String),
}

#[derive(Clone, Copy, Debug)]
enum Goal {
    /// Stand at this block.
    At(Pos),
    /// Stand next to a tree trunk.
    Trunk(Pos),
    /// Stand where a block is in reach, without being in its way.
    Reach(Pos),
}

struct Route {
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
struct Dig {
    pos: Pos,
    face: u8,
    ticks: u32,
    needed: u32,
    finished: bool,
    attempts: u32,
}

#[derive(Debug)]
enum Task {
    Idle { ticks: u32 },
    Wander { target: Pos },
    Chop { tree: Pos, dig: Option<Dig> },
    Collect { tree: Pos, ticks: u32 },
    Build { job: BuildJob, dig: Option<Dig>, wait: u32, attempts: u32 },
}

pub struct Agent {
    pub id: u32,
    task: Task,
    route: Option<Route>,
    founded: bool,
    ticks: u64,
    /// Ticks spent on the current task.
    task_ticks: u32,
}

impl Default for Agent {
    fn default() -> Self {
        Self::new()
    }
}

fn eye(pos: Pos) -> (f64, f64, f64) {
    (
        f64::from(pos.0) + 0.5,
        f64::from(pos.1) + EYE_HEIGHT,
        f64::from(pos.2) + 0.5,
    )
}

fn center(pos: Pos) -> (f64, f64, f64) {
    (
        f64::from(pos.0) + 0.5,
        f64::from(pos.1) + 0.5,
        f64::from(pos.2) + 0.5,
    )
}

fn distance(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt()
}

/// The yaw and pitch that look from `from` at `to`, in Minecraft's convention.
fn look_at(from: (f64, f64, f64), to: (f64, f64, f64)) -> (f32, f32) {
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

/// Where on a block's face a click lands, relative to the block.
fn face_point(face: u8) -> (f32, f32, f32) {
    match face {
        0 => (0.5, 0.0, 0.5),
        1 => (0.5, 1.0, 0.5),
        2 => (0.5, 0.5, 0.0),
        3 => (0.5, 0.5, 1.0),
        4 => (0.0, 0.5, 0.5),
        _ => (1.0, 0.5, 0.5),
    }
}

/// Ticks to break a block bare-handed, like the server works it out. `None` if unbreakable.
fn dig_ticks(state: u16) -> Option<u32> {
    let block_state = BlockStateId::new_or_air(state).to_state();
    let hardness = BlockStateId::new_or_air(state).to_block().hardness;
    if hardness < 0.0 {
        return None;
    }
    let divisor = if block_state.tool_required() { 100.0 } else { 30.0 };
    // One extra tick covers the server receiving the start a tick late.
    Some((hardness * divisor).ceil() as u32 + 1)
}

impl Agent {
    pub fn new() -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            task: Task::Idle { ticks: 20 },
            route: None,
            founded: false,
            ticks: 0,
            task_ticks: 0,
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
            Task::Chop { tree, .. } | Task::Collect { tree, .. } => colony.release_tree(tree, false),
            Task::Build { job, .. } => colony.release_build(job),
            Task::Idle { .. } | Task::Wander { .. } => {}
        }
        self.route = None;
    }

    pub fn leave(&mut self) {
        self.abandon();
        Colony::shared().leave(self.id);
    }

    fn job(&self) -> Job {
        match self.task {
            Task::Chop { .. } | Task::Collect { .. } => Job::Gathering,
            Task::Build { .. } => Job::Building,
            Task::Idle { .. } | Task::Wander { .. } => Job::Idle,
        }
    }

    pub fn tick(&mut self, senses: &Senses) -> Vec<Action> {
        self.ticks += 1;
        let colony = Colony::shared();
        let logs = senses.inventory.hotbar_count(is_log_item);
        if self.ticks.is_multiple_of(10) {
            colony.report(self.id, senses.pos, self.job(), logs);
        }
        let mut actions = Vec::new();
        if !self.founded && senses.on_ground && !senses.in_water {
            self.founded = true;
            let (x, y, z) = senses.pos;
            colony.found(node_of(x, y, z));
        }
        if self.ticks.is_multiple_of(100)
            && let Some(message) = colony.take_announcement()
        {
            actions.push(Action::Chat(message));
        }

        if self.ticks.is_multiple_of(100) {
            log::debug!(
                "Bot {} at {:.2?} ground={} water={} task={:?} route={:?}",
                self.id,
                senses.pos,
                senses.on_ground,
                senses.in_water,
                self.task,
                self.route.as_ref().map(|r| (r.index, r.nodes.len(), r.nodes.get(r.index), r.stalled))
            );
        }
        let before = std::mem::discriminant(&self.task);
        match self.task {
            Task::Idle { ticks } => {
                if ticks > 0 {
                    self.task = Task::Idle { ticks: ticks - 1 };
                } else {
                    self.choose_task(senses, logs);
                }
            }
            Task::Wander { target } => {
                if self.travel(senses, Goal::At(target), Vec::new(), &mut actions) != Travel::Walking {
                    self.rest();
                }
            }
            Task::Chop { tree, dig } => self.chop(senses, tree, dig, &mut actions),
            Task::Collect { tree, ticks } => {
                match self.travel(senses, Goal::At(tree), Vec::new(), &mut actions) {
                    Travel::Walking => {}
                    // Picked up whatever fell, or as much as we can get to.
                    Travel::Arrived | Travel::Failed if ticks == 0 => {
                        colony.release_tree(tree, true);
                        self.rest();
                    }
                    Travel::Arrived | Travel::Failed => {
                        self.task = Task::Collect {
                            tree,
                            ticks: ticks - 1,
                        };
                    }
                }
            }
            Task::Build {
                job,
                dig,
                wait,
                attempts,
            } => self.build(senses, job, dig, wait, attempts, &mut actions),
        }

        if std::mem::discriminant(&self.task) == before {
            self.task_ticks += 1;
            if self.task_ticks > TASK_TIMEOUT && !matches!(self.task, Task::Idle { .. }) {
                log::debug!("Bot {} gave up on {:?}", self.id, self.task);
                self.abandon();
            }
        } else {
            self.task_ticks = 0;
        }
        actions
    }

    fn rest(&mut self) {
        self.route = None;
        self.task = Task::Idle {
            ticks: rand::random_range(10..40),
        };
    }

    fn choose_task(&mut self, senses: &Senses, logs: u32) {
        let colony = Colony::shared();
        let wants_to_build = logs >= BUILD_WITH || (logs > 0 && !colony.has_trees());
        if wants_to_build && let Some(job) = colony.claim_build(senses.world, self.id, senses.pos) {
            self.start_build(job);
            return;
        }
        if let Some(tree) = colony.claim_tree(self.id, senses.pos) {
            self.task = Task::Chop { tree, dig: None };
            return;
        }
        if logs > 0
            && let Some(job) = colony.claim_build(senses.world, self.id, senses.pos)
        {
            self.start_build(job);
            return;
        }
        // Nothing to do: stroll around the town square.
        let Some(home) = colony.center() else {
            self.rest();
            return;
        };
        let view = senses.world.view();
        for _ in 0..10 {
            let x = home.0 + rand::random_range(-10..=10);
            let z = home.2 + rand::random_range(-10..=10);
            // The highest dry spot in the column, not the bottom of a lake.
            if let Some(y) = (home.1 - 4..=home.1 + 4)
                .rev()
                .find(|&y| can_stand(&view, (x, y, z)) && !pathfind::is_water(view.block(x, y, z)))
            {
                self.task = Task::Wander { target: (x, y, z) };
                return;
            }
        }
        drop(view);
        self.rest();
    }

    fn start_build(&mut self, job: BuildJob) {
        self.route = None;
        self.task_ticks = 0;
        self.task = Task::Build {
            job,
            dig: None,
            wait: 0,
            attempts: 0,
        };
    }

    fn chop(&mut self, senses: &Senses, tree: Pos, dig: Option<Dig>, actions: &mut Vec<Action>) {
        let colony = Colony::shared();
        if let Some(dig) = dig {
            match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => self.task = Task::Chop { tree, dig: Some(dig) },
                DigResult::Done => self.task = Task::Chop { tree, dig: None },
                DigResult::Failed => {
                    colony.tree_failed(tree);
                    self.rest();
                }
            }
            return;
        }

        match self.travel(senses, Goal::Trunk(tree), Vec::new(), actions) {
            Travel::Walking => return,
            Travel::Failed => {
                colony.tree_failed(tree);
                self.rest();
                return;
            }
            Travel::Arrived => {}
        }

        // Fell the trunk from the bottom up, as far as we can reach.
        let (x, y, z) = senses.pos;
        let eyes = (x, y + EYE_HEIGHT, z);
        let next = {
            let view = senses.world.view();
            (0..12)
                .map(|dy| (tree.0, tree.1 + dy, tree.2))
                .take_while(|&(lx, ly, lz)| ly == tree.1 || !is_open(view.block(lx, ly, lz)))
                .find(|&(lx, ly, lz)| world::is_log(view.block(lx, ly, lz)))
                .filter(|&log| distance(eyes, center(log)) <= REACH)
                .map(|log| (log, view.block(log.0, log.1, log.2)))
        };
        match next {
            Some((log, state)) => {
                let Some(needed) = dig_ticks(state) else {
                    colony.tree_failed(tree);
                    self.rest();
                    return;
                };
                self.task = Task::Chop {
                    tree,
                    dig: Some(Dig {
                        pos: log,
                        face: facing_face(log, eyes),
                        ticks: 0,
                        needed,
                        finished: false,
                        attempts: 0,
                    }),
                };
            }
            None => {
                // The logs fell as items down the trunk: walk into it to pick them up.
                self.route = None;
                self.task = Task::Collect { tree, ticks: 30 };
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
    ) {
        let colony = Colony::shared();
        let target = job.step.pos;
        let state = senses.world.block(target.0, target.1, target.2);
        let done = match job.step.kind {
            StepKind::Clear => is_open(state),
            StepKind::Place => !is_open(state),
        };
        if done {
            colony.release_build(job);
            // Keep building straight away while we have logs.
            let logs = senses.inventory.hotbar_count(is_log_item);
            match (logs > 0)
                .then(|| colony.claim_build(senses.world, self.id, senses.pos))
                .flatten()
            {
                Some(next) => self.start_build(next),
                None => self.rest(),
            }
            return;
        }

        if let Some(dig) = dig {
            match self.dig(senses, dig, actions) {
                DigResult::Digging(dig) => {
                    self.task = Task::Build {
                        job,
                        dig: Some(dig),
                        wait,
                        attempts,
                    };
                }
                DigResult::Done => {
                    self.task = Task::Build {
                        job,
                        dig: None,
                        wait: 0,
                        attempts,
                    };
                }
                DigResult::Failed => {
                    colony.release_build(job);
                    self.rest();
                }
            }
            return;
        }

        if wait > 0 {
            // Waiting to see the block we placed show up.
            self.task = Task::Build {
                job,
                dig: None,
                wait: wait - 1,
                attempts,
            };
            return;
        }
        if attempts >= 3 {
            log::debug!("Bot {} couldn't do {:?}", self.id, job.step);
            colony.release_build(job);
            self.rest();
            return;
        }

        let avoid = colony.pending_blocks(senses.world, job.plot);
        match self.travel(senses, Goal::Reach(target), avoid, actions) {
            Travel::Walking => return,
            Travel::Failed => {
                colony.release_build(job);
                self.rest();
                return;
            }
            Travel::Arrived => {}
        }

        let (x, y, z) = senses.pos;
        let eyes = (x, y + EYE_HEIGHT, z);
        match job.step.kind {
            StepKind::Clear => {
                let Some(needed) = dig_ticks(state) else {
                    colony.release_build(job);
                    self.rest();
                    return;
                };
                self.task = Task::Build {
                    job,
                    dig: Some(Dig {
                        pos: target,
                        face: facing_face(target, eyes),
                        ticks: 0,
                        needed,
                        finished: false,
                        attempts: 0,
                    }),
                    wait: 0,
                    attempts: attempts + 1,
                };
            }
            StepKind::Place => {
                let Some(slot) = senses.inventory.hotbar_slot(is_log_item) else {
                    colony.release_build(job);
                    self.rest();
                    return;
                };
                if overlaps_bot(senses.pos, target) {
                    // We're leaning into the block: step back to the middle of ours.
                    let here = node_of(x, y, z);
                    let (dx, dz) = (f64::from(here.0) + 0.5 - x, f64::from(here.2) + 0.5 - z);
                    let length = dx.hypot(dz).max(1e-3);
                    actions.push(Action::Walk {
                        dir_x: dx / length,
                        dir_z: dz / length,
                        speed: 0.5,
                    });
                    return;
                }
                if colony.bot_in(self.id, target) {
                    // Someone else is standing there; come back to it later.
                    colony.release_build(job);
                    self.rest();
                    return;
                }
                let Some((against, face)) = support_face(&senses.world.view(), target) else {
                    colony.release_build(job);
                    self.rest();
                    return;
                };
                if slot != senses.inventory.selected {
                    actions.push(Action::SelectSlot(slot));
                }
                let cursor = face_point(face);
                let point = (
                    f64::from(against.0) + f64::from(cursor.0),
                    f64::from(against.1) + f64::from(cursor.1),
                    f64::from(against.2) + f64::from(cursor.2),
                );
                let (yaw, pitch) = look_at(eyes, point);
                actions.push(Action::Look { yaw, pitch });
                actions.push(Action::Place {
                    against,
                    face,
                    cursor,
                });
                actions.push(Action::Swing);
                self.task = Task::Build {
                    job,
                    dig: None,
                    wait: 10,
                    attempts: attempts + 1,
                };
            }
        }
    }

    fn dig(&mut self, senses: &Senses, mut dig: Dig, actions: &mut Vec<Action>) -> DigResult {
        let (x, y, z) = senses.pos;
        let eyes = (x, y + EYE_HEIGHT, z);
        let (yaw, pitch) = look_at(eyes, center(dig.pos));
        actions.push(Action::Look { yaw, pitch });

        if is_open(senses.world.block(dig.pos.0, dig.pos.1, dig.pos.2)) {
            return DigResult::Done;
        }
        // Mining in the air is five times slower on the server.
        if !senses.on_ground && !senses.in_water {
            return DigResult::Digging(dig);
        }
        if dig.ticks == 0 {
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

    /// Walks towards `goal`, finding and re-finding a path as needed.
    fn travel(
        &mut self,
        senses: &Senses,
        goal: Goal,
        avoid: Vec<Pos>,
        actions: &mut Vec<Action>,
    ) -> Travel {
        let (x, y, z) = senses.pos;
        let here = node_of(x, y, z);
        let same_goal = self
            .route
            .as_ref()
            .is_some_and(|route| goal_key(route.goal) == goal_key(goal));
        if !same_goal {
            self.route = None;
        }
        if senses.on_ground && reached(goal, here, senses.pos, &avoid) {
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
                return Travel::Failed;
            }
            let found = {
                let view = senses.world.view();
                let target = goal_target(goal);
                find_path(&view, here, target, PATH_BUDGET, |pos| {
                    reached_at(goal, pos, &avoid)
                })
            };
            let Some(path) = found else {
                log::debug!("Bot {} found no path to {goal:?} from {here:?}", self.id);
                self.route = None;
                return Travel::Failed;
            };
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
        let climbing = next.1 > here.1 && horizontal < 1.4;
        if (climbing || (senses.horizontal_collision && horizontal > 0.4))
            && (senses.on_ground || senses.in_water)
        {
            actions.push(Action::Jump);
        }
        Travel::Walking
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Travel {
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
    }
}

fn goal_target(goal: Goal) -> Pos {
    match goal {
        Goal::At(pos) | Goal::Trunk(pos) | Goal::Reach(pos) => pos,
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
            dx.abs() <= 1
                && dz.abs() <= 1
                && (dx, dz) != (0, 0)
                && (pos.1 - tree.1).abs() <= 1
        }
        Goal::Reach(target) => {
            let in_the_way = |cell: Pos| cell == target || avoid.contains(&cell);
            distance(eye(pos), center(target)) <= REACH - 0.3
                && !in_the_way(pos)
                && !in_the_way((pos.0, pos.1 + 1, pos.2))
                // Not right above the block, where placing it would push us up.
                && !(pos.0 == target.0 && pos.2 == target.2 && pos.1 == target.1 + 1)
        }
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
            let target = goal_target(goal);
            centered
                && reached_at(goal, here, avoid)
                && distance(eyes, center(target)) <= REACH
        }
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
    fn logs_take_three_seconds_by_hand() {
        let oak_log = pumpkin_data::Block::OAK_LOG.default_state.id.as_u16();
        assert_eq!(dig_ticks(oak_log), Some(61));
        let poppy = pumpkin_data::Block::POPPY.default_state.id.as_u16();
        assert_eq!(dig_ticks(poppy), Some(1));
        let bedrock = pumpkin_data::Block::BEDROCK.default_state.id.as_u16();
        assert_eq!(dig_ticks(bedrock), None);
    }

    #[test]
    fn walks_to_a_tree_and_starts_chopping() {
        let world = flat_test_world();
        let oak_log = pumpkin_data::Block::OAK_LOG.default_state.id.as_u16();
        for y in 64..68 {
            world.set_block(6, y, 0, oak_log);
        }
        let inventory = Inventory::default();
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Chop {
            tree: (6, 64, 0),
            dig: None,
        };

        // Walk a simulated bot along whatever the agent asks for.
        let mut pos = (0.5, 64.0, 0.5);
        let mut started = None;
        for _ in 0..200 {
            let senses = Senses {
                world: &world,
                pos,
                on_ground: true,
                in_water: false,
                horizontal_collision: false,
                inventory: &inventory,
            };
            for action in agent.tick(&senses) {
                match action {
                    Action::Walk { dir_x, dir_z, speed } => {
                        pos.0 += dir_x * 0.2 * speed;
                        pos.2 += dir_z * 0.2 * speed;
                    }
                    Action::StartDig { pos, .. } => started = Some(pos),
                    _ => {}
                }
            }
            if started.is_some() {
                break;
            }
        }
        assert_eq!(started, Some((6, 64, 0)));
        let here = node_of(pos.0, pos.1, pos.2);
        assert!((here.0 - 6).abs() <= 1 && here.2.abs() <= 1 && here != (6, 64, 0));
    }

    #[test]
    fn carries_logs_to_a_house_and_places_them() {
        let world = flat_test_world();
        let colony = Colony::shared();
        colony.found((0, 64, 0));
        let mut inventory = Inventory::default();
        let oak_log = pumpkin_data::item::Item::OAK_LOG.id;
        inventory.set_hotbar(3, crate::inventory::Stack { item: oak_log, count: 20 });
        let mut agent = Agent::new();
        agent.founded = true;
        agent.task = Task::Idle { ticks: 0 };
        colony.report(agent.id, (0.5, 64.0, 0.5), Job::Building, 20);
        colony.plan(&world, false, false);

        let mut pos = (0.5, 64.0, 0.5);
        let mut placed = None;
        let mut selected = None;
        for _ in 0..400 {
            let senses = Senses {
                world: &world,
                pos,
                on_ground: true,
                in_water: false,
                horizontal_collision: false,
                inventory: &inventory,
            };
            for action in agent.tick(&senses) {
                match action {
                    Action::Walk { dir_x, dir_z, speed } => {
                        pos.0 += dir_x * 0.2 * speed;
                        pos.2 += dir_z * 0.2 * speed;
                    }
                    Action::SelectSlot(slot) => selected = Some(slot),
                    Action::Place { against, face, .. } => placed = Some((against, face)),
                    _ => {}
                }
            }
            if placed.is_some() {
                break;
            }
        }
        assert_eq!(selected, Some(3));
        let (against, face) = placed.expect("the bot should place a log");
        // The first wall layer goes on top of the ground, within reach.
        assert_eq!((against.1, face), (63, 1));
        let eyes = (pos.0, pos.1 + EYE_HEIGHT, pos.2);
        assert!(distance(eyes, center((against.0, 64, against.2))) <= REACH);
        agent.leave();
    }
}
