//! What a colony bot does next. First come the reflexes every bot has whatever its role (in
//! `agent`: getting out of water, eating, opening doors and so on). Then it carries on with the
//! job it holds from the colony's job board, and when it has none it takes the best one its
//! role ranks highest (see `jobs`). Each job is worked a step at a time: fetch the tool, fetch
//! the materials, then do it.

use pumpkin_data::item::Item;
use pumpkin_data::{Block, BlockStateId};

use crate::agent::{Agent, Errand, FurnaceLoad, Senses, Stage, Task, kept_slots, material_of};
use crate::colony::{Colony, FarmJob, Role, StepKind, is_any_air};
use crate::inventory::Inventory;
use crate::jobs::{self, JobKind, WorkType};
use crate::pathfind::{can_stand, is_open, is_water};
use crate::recipes::{self, Head, Ingredient, Material, Recipe, Wood};

/// Lumberjacks take their logs home at this many.
const LOAD: u32 = 24;
/// ...or at this many while the stockpile is short of logs, since builders and the crafter
/// are waiting on them.
const SHORT_LOAD: u32 = 12;
/// The stockpile counts as short of logs below this many.
const LOW_LOGS: u32 = 32;
/// The logs the crafter fetches at once to turn into building materials.
const CRAFT_LOGS: u32 = 24;
/// Builders fetch this much of each material at once.
const BUILD_LOAD: u32 = 64;
/// Workers use a drop-off chest this close, rather than walking to the square.
const DEPOT_RANGE: f64 = 24.0;
/// A job that has taken this many steps (fetching, crafting, walking off to do it) without
/// being done isn't getting anywhere, and is given up.
const MAX_JOB_STEPS: u32 = 12;
/// ...nor is one held this long (three minutes).
const JOB_PATIENCE: u32 = 3600;
/// Clumps of grass a bot breaks for seeds in one job.
const SEED_CLUMPS: u32 = 8;

/// Items worth keeping: everything a role, recipe or building uses, and food.
pub(crate) fn is_useful(item: u16) -> bool {
    use Material::*;
    [
        Log,
        Planks,
        Stick,
        Cobblestone,
        WoodenStairs,
        WoodenDoor,
        CraftingTable,
        Chest,
        Fence,
        Axe,
        Pickaxe,
        Hoe,
        Shovel,
        Seeds,
        Wheat,
        Bread,
        Sapling,
        Coal,
        Charcoal,
        RawIron,
        IronIngot,
        RawCopper,
        CopperIngot,
        RawGold,
        GoldIngot,
        Redstone,
        Lapis,
        Diamond,
        Emerald,
        Torch,
        Furnace,
        Bucket,
        WaterBucket,
        IronDoor,
    ]
    .iter()
    .any(|m| m.matches(item))
        || Material::is_food(item)
        || item == Item::COBBLED_DEEPSLATE.id
}

fn is_tool(item: u16) -> bool {
    Material::is_tool(item)
}

/// What a bot always keeps when emptying its pockets at the stockpile.
fn keep_for(role: Role) -> Vec<(Material, u32)> {
    // Only the tool for our own job; the crafter's tools are for everyone else.
    let mut keep = vec![(Material::Bread, 8)];
    if let Some(tool) = role.tool() {
        keep.push((tool, 1));
    }
    match role {
        // A bucket each, for the plots' water, and what dirt a plot's dips still need.
        Role::Farmer => keep.extend([
            (Material::Seeds, 64),
            (Material::Bucket, 1),
            (Material::WaterBucket, 1),
            (Material::Dirt, 64),
        ]),
        Role::Lumberjack => keep.push((Material::Sapling, 8)),
        // The crafter keeps its raw materials, and hands over the bread it bakes.
        // Planks too: they're what stairs and doors are made from, so handing them over only
        // to make more from logs is a loop that turns all the wood into planks.
        Role::Crafter => keep = vec![(Material::Log, 64), (Material::Planks, 64), (Material::Stick, 16)],
        // Builders hold on to what they fetched for the house, logs included.
        Role::Builder => keep.extend([
            (Material::Planks, 64),
            (Material::Log, 64),
            (Material::WoodenStairs, 64),
            (Material::WoodenDoor, 1),
            (Material::CraftingTable, 4),
            (Material::Chest, 4),
            (Material::Fence, 64),
            (Material::Cobblestone, 64),
        ]),
        _ => {}
    }
    keep
}

fn has(inventory: &Inventory, material: Material) -> u32 {
    inventory.count(|i| material.matches(i))
}

/// How much of `material` the keep list keeps.
fn kept(keep: &[(Material, u32)], material: Material) -> u32 {
    keep.iter().filter(|(k, _)| *k == material).map(|&(_, n)| n).sum()
}

/// Which item of `material` to build with: that of `wood` if we carry it, else oak, else our
/// largest stack, so a building isn't made of mixed woods.
pub(crate) fn block_item(inventory: &Inventory, material: Material, wood: Option<Wood>) -> u16 {
    let carried: Vec<u16> = inventory
        .slots_with(|i| material.matches(i))
        .into_iter()
        .map(|s| inventory.slot(s).item)
        .collect();
    let of = |w: Wood| material.of_wood(w).filter(|item| carried.contains(item));
    match wood.and_then(of).or_else(|| of(recipes::PREFERRED_WOOD)) {
        Some(item) => item,
        None => carried
            .iter()
            .copied()
            .max_by_key(|&item| (inventory.count(|i| i == item), std::cmp::Reverse(item)))
            .unwrap_or(Item::AIR.id),
    }
}

/// Whether a bot carries building goods that aren't for its own job.
fn carries_foreign_goods(inventory: &Inventory, role: Role) -> bool {
    let keep = keep_for(role);
    // A few logs picked up on the way aren't worth a trip.
    let loose = [
        (Material::Log, 16),
        (Material::Sapling, 8),
        (Material::Planks, 0),
        (Material::Stick, 0),
        (Material::Cobblestone, 0),
        (Material::WoodenStairs, 0),
        (Material::WoodenDoor, 0),
        (Material::CraftingTable, 0),
        (Material::Chest, 0),
        (Material::Bucket, 0),
        (Material::WaterBucket, 0),
    ];
    // Only whole stacks are handed in, so only what's in stacks we don't keep counts. Two buckets
    // in one pocket, say, would otherwise bring the bot back to the chest again and again.
    let kept_slots = kept_slots(inventory, &keep);
    let spare = |m: Material| -> u32 {
        inventory
            .slots_with(|i| m.matches(i))
            .into_iter()
            .filter(|slot| !kept_slots.contains(slot))
            .map(|slot| u32::from(inventory.slot(slot).count))
            .sum()
    };
    loose.iter().any(|&(m, slack)| spare(m) > slack) || carries_spare_tools(inventory, role, None)
}

/// Whether a bot holds tools beyond the one for its own job and `also`, the one its current
/// job needs. They belong in the stockpile, where the bot that asked for them can find them.
pub(crate) fn carries_spare_tools(inventory: &Inventory, role: Role, also: Option<Material>) -> bool {
    [Material::Axe, Material::Pickaxe, Material::Hoe, Material::Shovel]
        .into_iter()
        .any(|tool| has(inventory, tool) > u32::from(role.tool() == Some(tool) || also.and_then(Material::tool_kind) == Some(tool)))
}

/// How many logs a bot carries before taking them home: fewer when the stockpile is short,
/// so the builders and the crafter aren't left waiting while the wood sits in pockets.
fn log_load(colony: &Colony) -> u32 {
    if colony.stock(Material::Log) < LOW_LOGS {
        SHORT_LOAD
    } else {
        LOAD
    }
}

/// The tool a job can't be done without.
pub(crate) fn tool_needed(kind: &JobKind) -> Option<Material> {
    match kind {
        JobKind::Mine(_) => Some(Material::Pickaxe),
        JobKind::MineOre(_, ore) => Some(ore.pickaxe()),
        JobKind::Farm(FarmJob::Till(_)) => Some(Material::Hoe),
        _ => None,
    }
}

/// Whether a job has gone on so long, or taken so many steps, that it isn't getting done.
fn job_stalled(steps: u32, ticks: u32) -> bool {
    steps > MAX_JOB_STEPS || ticks > JOB_PATIENCE
}

/// The next step of a job.
#[derive(Debug)]
pub(crate) enum Work {
    /// Do this, then come back to the job.
    Do(Task),
    /// Do this, and the job is done (like handing over what was crafted).
    Finish(Task),
    /// Nothing left to do.
    Done,
    /// This bot can't do it now, and why.
    Cannot(String),
}

impl Agent {
    pub(crate) fn choose_task(&mut self, senses: &Senses, actions: &mut Vec<crate::agent::Action>) -> Task {
        if let Some(task) = self.reflexes(senses, actions) {
            return task;
        }
        // A request made in an earlier role is no good to the crafter now.
        Colony::shared().sync_tool_request(self.id, self.role.tool());
        if let Some(task) = self.continue_job(senses) {
            return task;
        }
        if let Some(task) = self.unload(senses) {
            return task;
        }
        match self.take_job(senses) {
            Ok(task) => task,
            Err(why) => self.nothing_to_do(senses, why),
        }
    }

    pub(crate) fn errand(&mut self, chest: (i32, i32, i32), errand: Errand) -> Task {
        Task::Chest {
            chest,
            errand,
            stage: Stage::Travel,
        }
    }

    /// Empties pockets into the stockpile, if there is one and anything would go in. Workers
    /// out at the quarry or the field use a drop-off chest near by when `use_depots`.
    pub(crate) fn deliver(&mut self, senses: &Senses, use_depots: bool) -> Option<Task> {
        self.deliver_keeping(senses, use_depots, keep_for(self.role))
    }

    fn deliver_keeping(&mut self, senses: &Senses, use_depots: bool, keep: Vec<(Material, u32)>) -> Option<Task> {
        let inventory = senses.inventory;
        // Whole stacks go in, so with nothing but stacks we keep there's nothing to hand in.
        let kept = kept_slots(inventory, &keep);
        if inventory.slots_with(|_| true).iter().all(|slot| kept.contains(slot)) {
            return None;
        }
        let colony = Colony::shared();
        let chest = if use_depots {
            colony.chest_for_deposit_near(senses.pos, DEPOT_RANGE)?
        } else {
            colony.chest_for_deposit(senses.pos)?
        };
        Some(self.errand(chest, Errand {
            deposit: true,
            keep,
            withdraw: Vec::new(),
            wood: None,
            take_all: false,
        }))
    }

    /// Whether this bot works out in the field, and drops its loads in the chest there.
    fn uses_depots(&self) -> bool {
        matches!(self.role, Role::Lumberjack | Role::Miner | Role::Farmer)
    }

    /// Carries on with the job we hold: the next step of it, or nothing if it's over.
    fn continue_job(&mut self, senses: &Senses) -> Option<Task> {
        let kind = self.job?;
        let colony = Colony::shared();
        if !colony.holds_job(self.id, &kind) {
            log::debug!("Bot {} is done with \"{}\"", self.id, kind.describe());
            self.clear_job();
            return None;
        }
        if job_stalled(self.job_steps, self.job_ticks) {
            log::debug!(
                "Bot {} gives up on \"{}\": not done after {} steps and {} ticks",
                self.id,
                kind.describe(),
                self.job_steps,
                self.job_ticks
            );
            colony.end_job(self.id, &kind, false);
            self.clear_job();
            return None;
        }
        match self.work_on(senses, kind, self.job_steps) {
            Work::Do(task) => {
                self.job_steps += 1;
                Some(task)
            }
            Work::Finish(task) => {
                colony.end_job(self.id, &kind, true);
                self.clear_job();
                Some(task)
            }
            Work::Done => {
                colony.end_job(self.id, &kind, true);
                self.clear_job();
                None
            }
            Work::Cannot(why) => {
                log::debug!("Bot {} can't go on with \"{}\": {why}", self.id, kind.describe());
                colony.end_job(self.id, &kind, false);
                self.clear_job();
                None
            }
        }
    }

    fn clear_job(&mut self) {
        self.job = None;
        self.job_steps = 0;
        self.job_ticks = 0;
        self.idle_reason = None;
        Colony::shared().report_job(self.id, None, None);
    }

    /// Takes the best job on the board this bot can do now, and starts on it. If there is
    /// none, says why.
    fn take_job(&mut self, senses: &Senses) -> Result<Task, String> {
        let colony = Colony::shared();
        let candidates = colony.job_candidates(self.id, self.role, senses.pos);
        if candidates.is_empty() {
            return Err(format!("no jobs on the board for a {}", self.role.name()));
        }
        let mut why: Option<String> = None;
        for job in candidates {
            let kind = job.kind;
            let (task, finished) = match self.work_on(senses, kind, 0) {
                Work::Do(task) => (task, false),
                Work::Finish(task) => (task, true),
                Work::Done => continue,
                Work::Cannot(reason) => {
                    why.get_or_insert_with(|| format!("can't {}: {reason}", kind.describe()));
                    continue;
                }
            };
            if !colony.claim_job(self.id, &kind) {
                continue;
            }
            log::debug!("Bot {} ({}) takes job #{}: {}", self.id, self.role.name(), job.id, kind.describe());
            if finished {
                colony.end_job(self.id, &kind, true);
            } else {
                self.job = Some(kind);
                self.job_steps = 1;
                self.job_ticks = 0;
                self.job_start = match kind {
                    JobKind::Craft(material, _) | JobKind::Smelt(material, _) => has(senses.inventory, material),
                    _ => 0,
                };
                self.idle_reason = None;
                colony.report_job(self.id, Some(kind.describe()), None);
            }
            return Ok(task);
        }
        Err(why.unwrap_or_else(|| "every job on offer is taken".into()))
    }

    /// Nothing on the board for us: take home what we carry, else look busy near town, and
    /// say why.
    fn nothing_to_do(&mut self, senses: &Senses, why: String) -> Task {
        if self.idle_reason.as_ref() != Some(&why) {
            log::debug!("Bot {} ({}) has nothing to do: {why}", self.id, self.role.name());
            Colony::shared().report_job(self.id, None, Some(why.clone()));
            self.idle_reason = Some(why);
        }
        let use_depots = self.uses_depots();
        if senses.inventory.count(|i| !Material::Bread.matches(i) && !is_tool(i)) > 0
            && let Some(task) = self.deliver(senses, use_depots)
        {
            return task;
        }
        self.wander(senses)
    }

    /// Takes a full load home before starting another job: logs, stone or wheat by the
    /// stack, pockets nearly full, or goods that are no use to this role.
    fn unload(&mut self, senses: &Senses) -> Option<Task> {
        let inventory = senses.inventory;
        let keep = keep_for(self.role);
        let loads = [
            (Material::Log, log_load(Colony::shared())),
            (Material::Cobblestone, 64),
            (Material::Wheat, 16),
        ];
        let loaded = loads.iter().any(|&(m, n)| has(inventory, m).saturating_sub(kept(&keep, m)) >= n);
        // The crafter's made goods count too: what it made in an earlier job goes in now.
        if loaded || inventory.free_slots() < 4 || carries_foreign_goods(inventory, self.role) {
            let use_depots = self.uses_depots();
            return self.deliver(senses, use_depots);
        }
        None
    }

    /// The tool a job goes better or only with. `Ok(None)` if we have it or can do without,
    /// `Ok(Some(task))` to go and fetch one from the stockpile. Only bots whose role this is
    /// the work of ask the crafter for one; the rest leave the job to them.
    fn fetch_tool(&mut self, senses: &Senses, tool: Material, required: bool, work: WorkType) -> Result<Option<Task>, String> {
        let primary = jobs::primary(self.role) == work;
        let colony = Colony::shared();
        if has(senses.inventory, tool) > 0 {
            // The tool of our own trade: trade it in for an iron one once the stockpile has one.
            // The old one is then a spare, and goes back.
            if primary
                && let Some(better) = tool.iron()
                && has(senses.inventory, better) == 0
                && let Some(chest) = colony.chest_with(better)
            {
                log::debug!("Bot {} fetches a better {} from {chest:?}", self.id, better.label());
                return Ok(Some(self.errand(chest, Errand {
                    withdraw: vec![(better, 1)],
                    ..Errand::default()
                })));
            }
            return Ok(None);
        }
        if !required && !primary {
            return Ok(None);
        }
        if let Some(chest) = colony.chest_with(tool) {
            log::debug!("Bot {} fetches a {tool:?} from {chest:?} for its job", self.id);
            return Ok(Some(self.errand(chest, Errand {
                withdraw: vec![(tool, 1)],
                ..Errand::default()
            })));
        }
        if primary {
            colony.request_tool(self.id, tool);
        }
        if required {
            Err(format!(
                "needs a {}; none in the stockpile{}",
                tool.label(),
                if primary { " (asked the crafter for one)" } else { "" }
            ))
        } else {
            Ok(None)
        }
    }

    /// The next step of `kind`, `steps` steps into it.
    pub(crate) fn work_on(&mut self, senses: &Senses, kind: JobKind, steps: u32) -> Work {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        let work = kind.work();
        let tool = match kind {
            JobKind::Chop(_) => self.fetch_tool(senses, Material::Axe, false, work),
            // Iron or copper ore in the quarry's way is kept only with a stone pickaxe.
            JobKind::Mine(p) => {
                let stone = recipes::pickaxe_for(senses.world.block(p.0, p.1, p.2)) == Some(Material::StonePickaxe)
                    && !colony.digs_through_ore();
                let pickaxe = if stone { Material::StonePickaxe } else { Material::Pickaxe };
                self.fetch_tool(senses, pickaxe, true, work)
            }
            _ => match tool_needed(&kind) {
                Some(tool) => self.fetch_tool(senses, tool, true, work),
                None => Ok(None),
            },
        };
        match tool {
            Ok(Some(task)) => return Work::Do(task),
            Err(why) => return Work::Cannot(why),
            Ok(None) => {}
        }
        match kind {
            JobKind::Chop(tree) => Work::Do(Task::Chop {
                tree,
                dig: None,
                topped: false,
            }),
            JobKind::Mine(target) => Work::Do(Task::Quarry { target, dig: None }),
            JobKind::MineOre(target, ore) => Work::Do(Task::Ore { target, ore, dig: None }),
            JobKind::Smelt(output, n) => self.smelt_step(senses, output, n, steps),
            JobKind::Torch(pos, _) => {
                if !is_any_air(senses.world.block(pos.0, pos.1, pos.2)) {
                    return Work::Done;
                }
                if has(inventory, Material::Torch) > 0 {
                    return Work::Do(place(pos, Material::Torch));
                }
                match colony.chest_with(Material::Torch) {
                    Some(chest) if steps < 2 => Work::Do(self.errand(chest, Errand {
                        withdraw: vec![(Material::Torch, 8)],
                        ..Errand::default()
                    })),
                    _ => Work::Cannot("no torches in pockets or the stockpile".into()),
                }
            }
            JobKind::Farm(job) => {
                // A bucket is part of a farmer's kit once the farm has plots. One is taken
                // along when the stockpile has it; only the jobs with water wait for it.
                let holds = |m: Material| has(inventory, m) > 0;
                let has_bucket = holds(Material::Bucket) || holds(Material::WaterBucket);
                let fetch = |m: Material| Errand { withdraw: vec![(m, 1)], ..Errand::default() };
                if self.role == Role::Farmer
                    && !has_bucket
                    && steps == 0
                    && colony.farm_has_plots()
                    && let Some(chest) = colony.chest_with(Material::Bucket)
                {
                    return Work::Do(self.errand(chest, fetch(Material::Bucket)));
                }
                let needed = match job {
                    FarmJob::FillBucket(_) if holds(Material::WaterBucket) => return Work::Done,
                    FarmJob::FillBucket(_) => Some((Material::Bucket, "no bucket in pockets or the stockpile")),
                    FarmJob::PlaceWater(_) => Some((Material::WaterBucket, "no full bucket in pockets or the stockpile")),
                    // Dirt isn't kept in the stockpile.
                    FarmJob::FillIn(_) if !holds(Material::Dirt) => return Work::Cannot("no dirt in pockets".into()),
                    _ => None,
                };
                if let Some((material, why)) = needed
                    && !holds(material)
                {
                    return match colony.chest_with(material) {
                        Some(chest) if steps < 2 => Work::Do(self.errand(chest, fetch(material))),
                        _ => Work::Cannot(why.into()),
                    };
                }
                // Tilled soil is planted straight away, so tilling takes seeds too.
                if matches!(job, FarmJob::Till(_) | FarmJob::Plant(_)) && has(inventory, Material::Seeds) == 0 {
                    return match colony.chest_with(Material::Seeds) {
                        Some(chest) if steps < 2 => Work::Do(self.errand(chest, Errand {
                            withdraw: vec![(Material::Seeds, 16)],
                            ..Errand::default()
                        })),
                        _ => Work::Cannot("no seeds to plant: none in pockets or the stockpile".into()),
                    };
                }
                Work::Do(Task::Farm {
                    job,
                    dig: None,
                    wait: 0,
                    attempts: 0,
                })
            }
            JobKind::GatherSeeds => {
                // A few clumps a job: one in eight drops a seed. The board takes the job down
                // once there are seeds enough for the field.
                if steps >= SEED_CLUMPS || has(inventory, Material::Seeds) >= 16 {
                    return Work::Done;
                }
                match self.find_grass(senses) {
                    Some(target) => Work::Do(Task::Seeds { target, dig: None }),
                    None => Work::Cannot("no grass near the field".into()),
                }
            }
            JobKind::Build(job) => {
                let StepKind::Place(material, _) = job.step.kind else {
                    return Work::Do(self.start_build(job));
                };
                // A building is all one wood: only what's of its wood will do.
                let wood = colony.wood_of_plot(job.plot);
                let carried = |m: Material| inventory.count(|i| m.matches_wood(i, wood));
                if carried(material) > 0 {
                    return Work::Do(self.start_build(job));
                }
                if colony.stock_of(material, wood) == 0 || steps >= 2 {
                    let of = wood.filter(|_| material.is_wood()).map_or(String::new(), |w| format!("{w} "));
                    return Work::Cannot(format!("no {of}{} in pockets or the stockpile", material.label()));
                }
                // Fetch what the building needs that the stockpile has, this block's first.
                let mut fetch: Vec<(Material, u32)> = vec![(material, BUILD_LOAD)];
                for (m, n) in colony.building_needs(senses.world, job.plot) {
                    if m != material && colony.stock_of(m, wood) > 0 && carried(m) < n.min(BUILD_LOAD) {
                        fetch.push((m, n.min(BUILD_LOAD)));
                    }
                }
                match colony.chest_with_wood(material, wood) {
                    Some(chest) => Work::Do(self.errand(chest, Errand {
                        withdraw: fetch,
                        wood,
                        ..Errand::default()
                    })),
                    None => Work::Cannot("the stockpile's chests are unknown".into()),
                }
            }
            JobKind::Haul(depot) => {
                if steps == 0 {
                    if !colony.has_stockpile() {
                        return Work::Cannot("no stockpile chest to haul to".into());
                    }
                    if inventory.free_slots() < 6 {
                        return Work::Cannot("pockets too full to haul".into());
                    }
                    return Work::Do(self.errand(depot, Errand {
                        take_all: true,
                        ..Errand::default()
                    }));
                }
                match self.deliver(senses, false) {
                    Some(task) => Work::Finish(task),
                    None => Work::Done,
                }
            }
            JobKind::Craft(material, n) => {
                // What we already carry of it goes to the stockpile first, as do the results.
                let made = if steps == 0 { has(inventory, material) > 0 } else { has(inventory, material) > self.job_start };
                if made {
                    let keep = keep_for(self.role).into_iter().filter(|(m, _)| *m != material).collect();
                    return match self.deliver_keeping(senses, false, keep) {
                        Some(task) => Work::Finish(task),
                        None => Work::Done,
                    };
                }
                match self.craft_step(senses, material, n) {
                    Ok(task) => Work::Do(task),
                    Err(why) => Work::Cannot(why),
                }
            }
            JobKind::Station(pos, material) => {
                if !is_open(senses.world.block(pos.0, pos.1, pos.2)) {
                    return Work::Done;
                }
                if has(inventory, material) > 0 {
                    return Work::Do(place(pos, material));
                }
                let (recipe, from) = match material {
                    Material::CraftingTable => (recipes::crafting_table(), "wood"),
                    Material::Furnace => (recipes::furnace(), "cobblestone"),
                    _ => (recipes::chest(), "wood"),
                };
                match self.make(senses, recipe, 1) {
                    Some(task) => Work::Do(task),
                    None => Work::Cannot(format!("no {from} for a {} in pockets or the stockpile", material.label())),
                }
            }
        }
    }

    /// The next step towards crafting `n` of `material` for the stockpile.
    fn craft_step(&mut self, senses: &Senses, material: Material, n: u32) -> Result<Task, String> {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        if material.tool_kind().is_some() {
            let stone = colony.stock(Material::Cobblestone) + has(inventory, Material::Cobblestone) >= 3;
            let (head, from) = match material {
                Material::IronPickaxe | Material::IronAxe | Material::IronHoe | Material::IronShovel => (Head::Iron, "iron ingots"),
                Material::StonePickaxe => (Head::Stone, "cobblestone"),
                _ if stone => (Head::Stone, "cobblestone"),
                _ => (Head::Wood, "planks"),
            };
            let recipe = recipes::tool(material, head).ok_or("no recipe for it")?;
            return self.make(senses, recipe, 1).ok_or_else(|| format!("no {from} or sticks for it in pockets or the stockpile"));
        }
        if material == Material::Torch {
            // Coal first, charcoal if that's all there is; the recipe takes either.
            let (fuel, count) = [(Material::Coal, Item::COAL.id), (Material::Charcoal, Item::CHARCOAL.id)]
                .into_iter()
                .map(|(m, item)| (item, has(inventory, m) + colony.stock(m)))
                .find(|&(_, count)| count > 0)
                .ok_or("no coal or charcoal in pockets or the stockpile")?;
            let times = n.div_ceil(4).min(4).min(count);
            return self.make(senses, recipes::torch(fuel), times).ok_or_else(|| "can't get coal and sticks for torches".into());
        }
        if material == Material::Bread {
            // Only as many loaves as there is wheat for, or the crafter goes on fetching wheat
            // that isn't there.
            let wheat = has(inventory, Material::Wheat) + colony.stock(Material::Wheat);
            let times = n.min(4).min(wheat / 3).max(1);
            return self.make(senses, recipes::bread(), times).ok_or_else(|| "needs 3 wheat".into());
        }
        // What's made of wood is made of the wood of the building that needs it, so a house
        // isn't roofed in another wood than its walls.
        let wood = material.is_wood().then(|| colony.wood_wanted(senses.world, material)).flatten();
        let planks_needed = match material {
            Material::WoodenStairs | Material::WoodenDoor => 6,
            Material::Fence => 4,
            _ => 0,
        };
        let recipe = match material {
            Material::WoodenStairs => self.wood_for(senses, 6, wood).and_then(recipes::stairs),
            Material::WoodenDoor => self.wood_for(senses, 6, wood).and_then(recipes::door),
            Material::Planks => self.log_for(senses, wood).and_then(recipes::planks),
            Material::Fence => self.wood_for(senses, 4, wood).and_then(recipes::fence),
            Material::CraftingTable => Some(recipes::crafting_table()),
            Material::Chest => Some(recipes::chest()),
            Material::Furnace => Some(recipes::furnace()),
            Material::Bucket => Some(recipes::bucket()),
            Material::IronDoor => Some(recipes::iron_door()),
            other => return Err(format!("{} isn't crafted", other.label())),
        };
        let Some(recipe) = recipe else {
            // Planks of the wood from the stockpile (which may hold hundreds) rather than
            // waiting on logs; else logs of it.
            let fetch = |m: Material, n: u32| {
                let errand = Errand {
                    withdraw: vec![(m, n)],
                    wood,
                    ..Errand::default()
                };
                colony.chest_with_wood(m, wood).map(|chest| (chest, errand))
            };
            let errand = (planks_needed > 0 && colony.stock_of(Material::Planks, wood) >= planks_needed)
                .then(|| fetch(Material::Planks, 64))
                .flatten()
                .or_else(|| fetch(Material::Log, CRAFT_LOGS));
            if let Some((chest, errand)) = errand {
                return Ok(self.errand(chest, errand));
            }
            let of = wood.map_or(String::new(), |w| format!("{w} "));
            return Err(format!("no {of}wood to make it from: no {of}logs or planks in pockets or the stockpile"));
        };
        // Never more crafts than the wood we carry covers, or the crafter goes off to fetch
        // logs of exactly that wood and can loop on it forever.
        let wood = |r: &Recipe| r.grid[0][0].map_or(0, |i| wood_count(inventory, ingredient_item(i)) / 6);
        let times = match material {
            Material::WoodenStairs => n.div_ceil(4).min(16).min(wood(&recipe).max(1)),
            Material::WoodenDoor => n.div_ceil(3).min(4).min(wood(&recipe).max(1)),
            // One craft per log of the kind we carry.
            Material::Planks => {
                let log = recipe.grid[0][0].map_or(0, |i| inventory.count(|item| i.matches(item)));
                n.div_ceil(4).min(16).min(log.max(1))
            }
            Material::CraftingTable | Material::Chest => n.min(2),
            Material::Fence => n.div_ceil(3).min(8),
            _ => 1,
        };
        self.make(senses, recipe, times)
            .ok_or_else(|| "can't get the ingredients: not in pockets or the stockpile".into())
    }

    /// The next step of smelting `n` of `output` at the square's furnace: take home what came
    /// out, else fetch what goes in and something to burn, and load the furnace. Loading it is
    /// a job done; once the furnace has worked through it, the next visit takes the results.
    fn smelt_step(&mut self, senses: &Senses, output: Material, n: u32, steps: u32) -> Work {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        let Some(furnace) = colony.furnace() else {
            return Work::Cannot("no furnace at the square".into());
        };
        let Some(input) = recipes::smelt_input(output) else {
            return Work::Cannot(format!("the furnace doesn't make {}", output.label()));
        };
        // What came out goes to the stockpile.
        if steps > 0 && has(inventory, output) > self.job_start {
            let keep = keep_for(self.role).into_iter().filter(|(m, _)| *m != output && *m != input).collect();
            return match self.deliver_keeping(senses, false, keep) {
                Some(task) => Work::Finish(task),
                None => Work::Done,
            };
        }
        if let Some(busy) = colony.furnace_busy(senses.world) {
            // Busy since we loaded it: that was the job.
            return if steps == 0 { Work::Cannot(busy) } else { Work::Done };
        }
        let (in_furnace, fuel_in) = colony.furnace_holds().unwrap_or_default();
        let carried = has(inventory, input);
        // Logs aren't burnt to smelt logs into charcoal; the planks are.
        let fuels: Vec<Material> = recipes::FUELS.into_iter().filter(|&f| f != input).collect();
        let fuel = fuels.iter().copied().find(|&f| has(inventory, f) > 0);
        let batch = n.clamp(1, 16);
        // Ore to put in, or ore left in a furnace that isn't busy (it went out), with nothing
        // in the fuel slot and none in our pockets: something to burn first, from the stockpile.
        let to_smelt = carried.min(batch) + u32::from(in_furnace.count);
        if fuel.is_none() && fuel_in.is_empty() && to_smelt > 0 {
            let Some((stocked, chest)) = fuels.iter().find_map(|&f| Some((f, colony.chest_with(f)?))) else {
                return Work::Cannot("no fuel (coal, charcoal, planks or logs) in pockets or the stockpile".into());
            };
            if steps >= 4 {
                return Work::Cannot("couldn't get fuel from the stockpile".into());
            }
            let count = recipes::fuel_for(recipes::fuel_example(stocked), to_smelt).max(1);
            return Work::Do(self.errand(chest, Errand {
                withdraw: vec![(stocked, count)],
                ..Errand::default()
            }));
        }
        if carried > 0 || !in_furnace.is_empty() {
            // Load it, or (with nothing to put in) take out what's done and keep it burning.
            let load = FurnaceLoad {
                input: (carried > 0).then_some(input),
                inputs: carried.min(batch),
                fuel,
            };
            if load.input.is_none() && steps > 0 {
                return Work::Done;
            }
            return Work::Do(Task::Furnace {
                furnace,
                load,
                stage: Stage::Travel,
                rounds: 0,
            });
        }
        if steps >= 3 {
            return Work::Cannot(format!("couldn't get {} from the stockpile", input.label()));
        }
        let Some(chest) = colony.chest_with(input) else {
            return Work::Cannot(format!("no {} in pockets or the stockpile", input.label()));
        };
        let mut withdraw = vec![(input, batch)];
        if let Some(&stocked) = fuels.iter().find(|&&f| colony.stock(f) > 0)
            && fuel.is_none()
        {
            withdraw.push((stocked, recipes::fuel_for(recipes::fuel_example(stocked), batch).max(1)));
        }
        Work::Do(self.errand(chest, Errand {
            withdraw,
            ..Errand::default()
        }))
    }

    /// The grass nearest the field to break for seeds, where the bot can stand to pick them
    /// up. Not in spawn protection, where the server won't let it be broken.
    fn find_grass(&self, senses: &Senses) -> Option<(i32, i32, i32)> {
        let colony = Colony::shared();
        let center = colony.farm_center().unwrap_or_else(|| senses.here());
        // A whole plot takes more seeds than the grass right round it gives.
        const RANGE: i32 = 32;
        let grass = [Block::SHORT_GRASS.id, Block::TALL_GRASS.id, Block::FERN.id];
        let mut found: Vec<(i32, (i32, i32, i32))> = Vec::new();
        {
            let view = senses.world.view();
            for x in center.0 - RANGE..=center.0 + RANGE {
                for z in center.2 - RANGE..=center.2 + RANGE {
                    for y in center.1 - 3..=center.1 + 4 {
                        let block = BlockStateId::new_or_air(view.block(x, y, z)).to_block();
                        if grass.contains(&block.id) && can_stand(&view, (x, y, z)) {
                            found.push(((x - center.0).abs() + (z - center.2).abs(), (x, y, z)));
                        }
                    }
                }
            }
        }
        found.sort_unstable();
        found.into_iter().map(|(_, pos)| pos).find(|&(x, _, z)| !colony.is_protected(x, z))
    }

    /// The planks to make stairs or a door from: a wood we carry `n` planks' worth of, in
    /// planks or logs. Prefers the wood of the roof `prefer` (a stairs item) already has.
    fn wood_for(&self, senses: &Senses, n: u32, wood: Option<Wood>) -> Option<u16> {
        pick_wood(senses.inventory, n, wood)
    }

    /// The log of `wood` we carry, or with no wood asked for, the kind we carry most of.
    fn log_for(&self, senses: &Senses, wood: Option<Wood>) -> Option<u16> {
        let inventory = senses.inventory;
        inventory
            .slots_with(|i| Material::Log.matches_wood(i, wood))
            .into_iter()
            .map(|s| inventory.slot(s).item)
            .max_by_key(|&log| inventory.count(|i| i == log))
    }

    /// The next step towards crafting `times` of `recipe`: fetching or making its
    /// ingredients, or the craft itself. `None` if it can't be done.
    fn make(&mut self, senses: &Senses, recipe: Recipe, times: u32) -> Option<Task> {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        let mut fetch = Vec::new();
        // Logs fetched for planks of one wood must be of that wood.
        let mut wood = None;
        for (ingredient, per_craft) in recipe.ingredients() {
            let needed = per_craft * times;
            let have = inventory.count(|i| ingredient.matches(i));
            if have >= needed {
                continue;
            }
            let lacking = needed - have;
            // Planks and sticks we can make on the spot from what we carry.
            match ingredient {
                Ingredient::Any(Material::Planks) | Ingredient::Item(_)
                    if Material::Planks.matches(ingredient_item(ingredient)) =>
                {
                    let log = match ingredient {
                        Ingredient::Item(planks) => inventory
                            .slots_with(|i| Material::Log.matches(i) && recipes::planks(i).is_some_and(|r| r.result == planks))
                            .first()
                            .map(|&s| inventory.slot(s).item),
                        _ => inventory
                            .slots_with(|i| Material::Log.matches(i))
                            .first()
                            .map(|&s| inventory.slot(s).item),
                    };
                    if let Some(log) = log
                        && let Some(planks) = recipes::planks(log)
                    {
                        return Some(craft_task(planks, lacking.div_ceil(4), None));
                    }
                    if let Ingredient::Item(planks) = ingredient {
                        wood = recipes::wood_of(planks);
                    }
                    fetch.push((Material::Log, lacking.div_ceil(4)));
                }
                Ingredient::Any(Material::Stick) => {
                    if has(inventory, Material::Planks) >= 2 {
                        return Some(craft_task(recipes::sticks(), lacking.div_ceil(4), None));
                    }
                    fetch.push((Material::Planks, 2 * lacking.div_ceil(4)));
                }
                other => fetch.push((material_of(other)?, lacking)),
            }
        }
        if !fetch.is_empty() {
            // Only worth a trip if the stockpile has the first thing we're missing.
            let chest = colony.chest_with_wood(fetch[0].0, wood)?;
            return Some(self.errand(chest, Errand {
                deposit: false,
                keep: Vec::new(),
                withdraw: fetch,
                wood,
                take_all: false,
            }));
        }
        let table = if recipe.fits_inventory_grid() {
            None
        } else {
            let from = senses.pos;
            let dist = |t: &(i32, i32, i32)| {
                let (dx, dz) = (from.0 - f64::from(t.0), from.2 - f64::from(t.2));
                dx * dx + dz * dz + (from.1 - f64::from(t.1)).powi(2)
            };
            Some(colony.tables(senses.world).into_iter().min_by(|a, b| dist(a).total_cmp(&dist(b)))?)
        };
        Some(craft_task(recipe, times, table))
    }

    fn wander(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        let Some(home) = colony.square().map(|s| s.table).or_else(|| colony.center()) else {
            return self.rest();
        };
        let view = senses.world.view();
        for _ in 0..10 {
            let x = home.0 + rand::random_range(-10..=10);
            let z = home.2 + rand::random_range(-10..=10);
            // The highest dry spot in the column, not the bottom of a lake.
            if let Some(y) = (home.1 - 4..=home.1 + 4)
                .rev()
                .find(|&y| can_stand(&view, (x, y, z)) && !is_water(view.block(x, y, z)))
            {
                return Task::Wander { target: (x, y, z) };
            }
        }
        drop(view);
        self.rest()
    }
}

/// The planks we can make `n` of from what we carry: planks plus four per log of the same wood.
/// Only of `wood` if that's given; otherwise oak if we can, else what we have most of.
fn pick_wood(inventory: &Inventory, n: u32, wood: Option<Wood>) -> Option<u16> {
    let mut woods: Vec<(u16, u32)> = Vec::new();
    let mut add = |planks: u16, count: u32| match woods.iter_mut().find(|(p, _)| *p == planks) {
        Some((_, total)) => *total += count,
        None => woods.push((planks, count)),
    };
    for slot in inventory.slots_with(|i| Material::Planks.matches(i)) {
        let stack = inventory.slot(slot);
        add(stack.item, u32::from(stack.count));
    }
    for slot in inventory.slots_with(|i| Material::Log.matches(i)) {
        let stack = inventory.slot(slot);
        if let Some(recipe) = recipes::planks(stack.item) {
            add(recipe.result, 4 * u32::from(stack.count));
        }
    }
    let of = |planks: u16| recipes::wood_of(planks);
    woods
        .into_iter()
        .filter(|&(planks, total)| total >= n && wood.is_none_or(|w| of(planks) == Some(w)))
        .max_by_key(|&(planks, total)| (of(planks) == Some(recipes::PREFERRED_WOOD), total, std::cmp::Reverse(planks)))
        .map(|(planks, _)| planks)
}

/// The planks of kind `planks` we carry or can make from our logs.
fn wood_count(inventory: &Inventory, planks: u16) -> u32 {
    let logs = inventory.count(|i| Material::Log.matches(i) && recipes::planks(i).is_some_and(|r| r.result == planks));
    inventory.count(|i| i == planks) + 4 * logs
}

fn ingredient_item(ingredient: Ingredient) -> u16 {
    match ingredient {
        Ingredient::Item(item) => item,
        Ingredient::Any(Material::Planks) => Item::OAK_PLANKS.id,
        Ingredient::Any(_) => Item::AIR.id,
    }
}

fn craft_task(recipe: Recipe, times: u32, table: Option<(i32, i32, i32)>) -> Task {
    Task::Craft {
        recipe,
        times,
        table,
        stage: Stage::Travel,
        takes: 0,
    }
}

fn place(pos: (i32, i32, i32), material: Material) -> Task {
    Task::PlaceStation {
        pos,
        material,
        wait: 0,
        attempts: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::Stack;

    #[test]
    fn keeps_tools_and_food_but_not_dirt() {
        assert!(is_useful(Item::OAK_LOG.id));
        assert!(is_useful(Item::STONE_PICKAXE.id));
        assert!(is_useful(Item::BREAD.id));
        assert!(!is_useful(Item::DIRT.id));
        assert!(!is_useful(Item::GRANITE.id));
    }

    #[test]
    fn a_stack_partly_kept_is_not_handed_in_over_and_over() {
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, Stack { item: Item::BUCKET.id, count: 2 });
        assert!(!carries_foreign_goods(&inventory, Role::Farmer), "the stack is kept whole");
        inventory.set_hotbar(1, Stack { item: Item::WATER_BUCKET.id, count: 1 });
        inventory.set_hotbar(2, Stack { item: Item::WATER_BUCKET.id, count: 1 });
        assert!(carries_foreign_goods(&inventory, Role::Farmer), "the second full one goes in");
        assert!(carries_foreign_goods(&inventory, Role::Miner));
    }

    #[test]
    fn crafter_makes_planks_before_a_table() {
        let mut inventory = Inventory::default();
        inventory.set_hotbar(0, Stack { item: Item::BIRCH_LOG.id, count: 3 });
        let world = crate::world::flat_test_world();
        let senses = Senses {
            world: &world,
            pos: (0.5, 64.0, 0.5),
            on_ground: true,
            in_water: false,
            horizontal_collision: false,
            inventory: &inventory,
            food: 20,
        };
        let mut agent = Agent::new();
        let task = agent.make(&senses, recipes::crafting_table(), 1).unwrap();
        let Task::Craft { recipe, times, table, .. } = task else {
            panic!("expected a craft, got {task:?}");
        };
        assert_eq!(recipe.result, Item::BIRCH_PLANKS.id);
        assert_eq!((times, table), (1, None));

        inventory.set_hotbar(1, Stack { item: Item::BIRCH_PLANKS.id, count: 4 });
        let senses = Senses {
            world: &world,
            pos: (0.5, 64.0, 0.5),
            on_ground: true,
            in_water: false,
            horizontal_collision: false,
            inventory: &inventory,
            food: 20,
        };
        let Task::Craft { recipe, .. } = agent.make(&senses, recipes::crafting_table(), 1).unwrap() else {
            panic!("expected a craft");
        };
        assert_eq!(recipe.result, Item::CRAFTING_TABLE.id);
    }

    fn inventory_of(stacks: &[(u16, u8)]) -> Inventory {
        let mut inventory = Inventory::default();
        for (n, &(item, count)) in stacks.iter().enumerate() {
            inventory.set_hotbar(n, Stack { item, count });
        }
        inventory
    }

    #[test]
    fn counts_the_planks_of_one_wood_including_logs() {
        let inventory = inventory_of(&[(Item::OAK_PLANKS.id, 5), (Item::OAK_LOG.id, 2), (Item::BIRCH_LOG.id, 9)]);
        assert_eq!(wood_count(&inventory, Item::OAK_PLANKS.id), 13);
        assert_eq!(wood_count(&inventory, Item::BIRCH_PLANKS.id), 36);
        assert_eq!(wood_count(&inventory, Item::SPRUCE_PLANKS.id), 0);
    }

    #[test]
    fn spare_tools_are_foreign_goods() {
        let axe = Item::WOODEN_AXE.id;
        let pick = Item::STONE_PICKAXE.id;
        let inventory = inventory_of(&[(axe, 1), (pick, 1)]);
        assert!(carries_spare_tools(&inventory, Role::Lumberjack, None));
        assert!(!carries_spare_tools(&inventory_of(&[(axe, 1)]), Role::Lumberjack, None));
        assert!(carries_spare_tools(&inventory_of(&[(axe, 1)]), Role::Builder, None));
        assert!(carries_foreign_goods(&inventory, Role::Miner));
    }

    #[test]
    fn farmer_delivers_building_goods_not_a_few_logs() {
        let wheat = inventory_of(&[(Item::WHEAT.id, 3), (Item::OAK_LOG.id, 5)]);
        assert!(!carries_foreign_goods(&wheat, Role::Farmer));
        let stairs = inventory_of(&[(Item::OAK_STAIRS.id, 1)]);
        assert!(carries_foreign_goods(&stairs, Role::Farmer));
        let logs = inventory_of(&[(Item::OAK_LOG.id, 40)]);
        assert!(carries_foreign_goods(&logs, Role::Farmer));
        // Builders keep what they build with.
        assert!(!carries_foreign_goods(&stairs, Role::Builder));
    }

    #[test]
    fn crafts_from_logs_of_the_buildings_wood() {
        // Four logs make 16 planks: enough for 6 although we carry no planks.
        let logs = inventory_of(&[(Item::BIRCH_LOG.id, 4)]);
        assert_eq!(pick_wood(&logs, 6, None), Some(Item::BIRCH_PLANKS.id));
        assert_eq!(pick_wood(&logs, 20, None), None);
        // Logs and planks of one wood add up.
        let mixed = inventory_of(&[(Item::BIRCH_LOG.id, 1), (Item::BIRCH_PLANKS.id, 3), (Item::OAK_PLANKS.id, 5)]);
        assert_eq!(pick_wood(&mixed, 6, None), Some(Item::BIRCH_PLANKS.id));
        // Oak when there's enough of it, even with more of another.
        let both = inventory_of(&[(Item::OAK_LOG.id, 2), (Item::BIRCH_LOG.id, 8)]);
        assert_eq!(pick_wood(&both, 6, None), Some(Item::OAK_PLANKS.id));
        // The building's wood or nothing.
        assert_eq!(pick_wood(&both, 6, Some("birch")), Some(Item::BIRCH_PLANKS.id));
        assert_eq!(pick_wood(&both, 6, Some("spruce")), None);
    }

    #[test]
    fn builds_with_the_plots_wood_when_carried() {
        let inventory = inventory_of(&[(Item::BIRCH_STAIRS.id, 10), (Item::OAK_STAIRS.id, 3)]);
        let stairs = Material::WoodenStairs;
        assert_eq!(block_item(&inventory, stairs, Some("birch")), Item::BIRCH_STAIRS.id);
        // Nothing settled: oak first.
        assert_eq!(block_item(&inventory, stairs, None), Item::OAK_STAIRS.id);
        let birch = inventory_of(&[(Item::BIRCH_STAIRS.id, 10), (Item::SPRUCE_STAIRS.id, 3)]);
        assert_eq!(block_item(&birch, stairs, None), Item::BIRCH_STAIRS.id);
    }

    #[test]
    fn stalled_jobs_are_given_up() {
        assert!(!job_stalled(3, 600));
        assert!(job_stalled(MAX_JOB_STEPS + 1, 10));
        assert!(job_stalled(1, JOB_PATIENCE + 1));
    }

    #[test]
    fn the_tool_a_job_needs_is_not_spare() {
        let pick = inventory_of(&[(Item::WOODEN_PICKAXE.id, 1)]);
        assert!(carries_spare_tools(&pick, Role::Builder, None));
        let mine = JobKind::Mine((0, 60, 0));
        assert!(!carries_spare_tools(&pick, Role::Builder, tool_needed(&mine)));
        assert_eq!(tool_needed(&JobKind::Chop((0, 64, 0))), None);
    }

    #[test]
    fn loads_beyond_what_a_role_keeps() {
        // Builders keep the logs they fetched for a house, lumberjacks take them home.
        let keep = keep_for(Role::Builder);
        assert_eq!(kept(&keep, Material::Log), 64);
        assert_eq!(kept(&keep_for(Role::Lumberjack), Material::Log), 0);
    }

    #[test]
    fn a_crafter_hands_over_what_it_carries_before_crafting_more() {
        let world = crate::world::flat_test_world();
        let inventory = inventory_of(&[(Item::OAK_STAIRS.id, 8)]);
        let senses = Senses {
            world: &world,
            pos: (0.5, 64.0, 0.5),
            on_ground: true,
            in_water: false,
            horizontal_collision: false,
            inventory: &inventory,
            food: 20,
        };
        let mut agent = Agent::new();
        agent.role = Role::Crafter;
        // With no stockpile known there's nowhere to put them: the job is done for this bot.
        let work = agent.work_on(&senses, JobKind::Craft(Material::WoodenStairs, 20), 0);
        assert!(matches!(work, Work::Done | Work::Finish(Task::Chest { .. })), "{work:?}");
        // With no wood at all, it says so.
        let empty = Inventory::default();
        let senses = Senses { inventory: &empty, ..senses };
        let Work::Cannot(why) = agent.work_on(&senses, JobKind::Craft(Material::WoodenDoor, 1), 0) else {
            panic!("expected the door to be blocked");
        };
        assert!(why.contains("wood"), "{why}");
    }
}
