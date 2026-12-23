//! What each colony role chooses to do next. Every bot first looks after itself (gets out of
//! water, eats, drops junk, takes its loot to the stockpile, fetches its tool), then works its
//! job, and lends a hand felling trees when its job has nothing to do.

use std::sync::Mutex;

use pumpkin_data::item::Item;
use pumpkin_data::{Block, BlockStateId};

use crate::agent::{Action, Agent, ClickMode, Errand, FishStage, HUNGRY, Senses, Stage, Task, material_of};
use crate::colony::{Colony, Demand, Role};
use crate::inventory::Inventory;
use crate::pathfind::{can_stand, is_water};
use crate::recipes::{self, Ingredient, Material, Recipe};

/// Lumberjacks take their logs home at this many.
const LOAD: u32 = 48;
/// The logs the crafter fetches at once to turn into building materials.
const CRAFT_LOGS: u32 = 24;
/// Builders fetch this much of each material at once.
const BUILD_LOAD: u32 = 64;
/// Workers use a drop-off chest this close, rather than walking to the square.
const DEPOT_RANGE: f64 = 24.0;

/// Items worth keeping: everything a role, recipe or building uses, and food.
fn is_useful(item: u16) -> bool {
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
        FishingRod,
        String,
    ]
    .iter()
    .any(|m| m.matches(item))
        || Material::is_food(item)
        || [Item::COAL.id, Item::RAW_IRON.id, Item::COBBLED_DEEPSLATE.id].contains(&item)
}

fn is_tool(item: u16) -> bool {
    [Material::Axe, Material::Pickaxe, Material::Hoe, Material::Shovel, Material::FishingRod]
        .iter()
        .any(|m| m.matches(item))
}

/// What a bot always keeps when emptying its pockets at the stockpile.
fn keep_for(role: Role) -> Vec<(Material, u32)> {
    // Only the tool for our own job; the crafter's tools are for everyone else.
    let mut keep = vec![(Material::Bread, 8)];
    if let Some(tool) = role.tool() {
        keep.push((tool, 1));
    }
    match role {
        Role::Farmer => keep.push((Material::Seeds, 64)),
        Role::Lumberjack => keep.push((Material::Sapling, 8)),
        Role::Fisher => keep.push((Material::Fish, 4)),
        // The crafter keeps its raw materials, and hands over the bread it bakes.
        Role::Crafter => keep = vec![(Material::Log, 64), (Material::Stick, 16)],
        // Builders hold on to what they fetched for the house.
        Role::Builder => keep.extend([
            (Material::Planks, 64),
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

/// Which item of `material` to build with: `prefer` if we carry it, else our largest stack,
/// so a building isn't made of mixed woods when we can help it.
pub(crate) fn block_item(inventory: &Inventory, material: Material, prefer: Option<u16>) -> u16 {
    let carried: Vec<u16> = inventory
        .slots_with(|i| material.matches(i))
        .into_iter()
        .map(|s| inventory.slot(s).item)
        .collect();
    match prefer.filter(|p| carried.contains(p)) {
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
    let kept = |m: Material| keep.iter().filter(|(k, _)| *k == m).map(|&(_, n)| n).sum::<u32>();
    // A few logs picked up on the way aren't worth a trip.
    let loose = [
        (Material::Log, 16),
        (Material::Planks, 0),
        (Material::Stick, 0),
        (Material::Cobblestone, 0),
        (Material::WoodenStairs, 0),
        (Material::WoodenDoor, 0),
        (Material::CraftingTable, 0),
        (Material::Chest, 0),
    ];
    loose.iter().any(|&(m, slack)| has(inventory, m) > kept(m) + slack)
}

/// The demand the crafter last logged, so it only logs when that changes.
static LAST_DEMAND: Mutex<Option<Demand>> = Mutex::new(None);

/// Whether `demand` differs from what `last` holds, which it then remembers.
fn demand_changed(last: &mut Option<Demand>, demand: &Demand) -> bool {
    if last.as_ref() == Some(demand) {
        return false;
    }
    *last = Some(demand.clone());
    true
}

impl Agent {
    pub(crate) fn choose_task(&mut self, senses: &Senses, actions: &mut Vec<Action>) -> Task {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        if senses.in_water {
            return Task::GetDry;
        }
        if self.stuck >= 6 {
            log::debug!("Bot {} is stuck at {:?}; digging out", self.id, senses.here());
            return Task::Escape {
                dig: None,
                steps: 0,
                from: senses.here(),
            };
        }
        if let Some(window) = inventory.open.as_ref() {
            actions.push(Action::CloseWindow(window.id));
            return self.rest();
        }
        // Drop what nobody uses, so pockets don't fill with dirt and flowers.
        if let Some(&junk) = inventory.slots_with(|i| !is_useful(i)).first() {
            actions.push(Action::Click {
                window: 0,
                state_id: inventory.state_id,
                slot: junk as i16,
                button: 1,
                mode: ClickMode::Throw,
            });
            return Task::Idle { ticks: 2 };
        }
        if senses.food < HUNGRY {
            if has(inventory, Material::Bread) > 0 || inventory.count(Material::is_food) > 0 {
                return Task::Eat { ticks: 0 };
            }
            if let Some(chest) = colony.chest_with(Material::Bread) {
                return self.errand(chest, Errand {
                    withdraw: vec![(Material::Bread, 4)],
                    ..Errand::default()
                });
            }
        }

        // Fetch the tool for the job, or ask the crafter for one.
        if let Some(tool) = self.role.tool()
            && has(inventory, tool) == 0
        {
            match colony.chest_with(tool) {
                Some(chest) => {
                    return self.errand(chest, Errand {
                        withdraw: vec![(tool, 1)],
                        ..Errand::default()
                    });
                }
                None => colony.request_tool(self.id, tool),
            }
        }

        match self.role {
            Role::Lumberjack => self.lumberjack(senses),
            Role::Miner => self.miner(senses),
            Role::Farmer => self.farmer(senses),
            Role::Crafter => self.crafter(senses),
            Role::Builder => self.builder(senses),
            Role::Hauler => self.hauler(senses),
            Role::Fisher => self.fisher(senses),
        }
    }

    fn errand(&mut self, chest: (i32, i32, i32), errand: Errand) -> Task {
        Task::Chest {
            chest,
            errand,
            stage: Stage::Travel,
        }
    }

    /// Empties pockets into the stockpile, if there is one and anything would go in.
    fn deliver(&mut self, senses: &Senses, use_depots: bool) -> Option<Task> {
        let keep = keep_for(self.role);
        let inventory = senses.inventory;
        let kept: u32 = keep
            .iter()
            .map(|&(m, n)| inventory.count(|i| m.matches(i)).min(n.max(64)))
            .sum();
        let carried = inventory.count(|_| true);
        if carried <= kept {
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
            take_all: false,
        }))
    }

    /// Carries what workers left in the drop-off chests to the square.
    fn hauler(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        if senses.inventory.count(|_| true) > 0
            && let Some(chest) = colony.chest_for_deposit(senses.pos)
        {
            return self.errand(chest, Errand {
                deposit: true,
                ..Errand::default()
            });
        }
        if let Some(depot) = colony.fullest_depot() {
            return self.errand(depot, Errand {
                take_all: true,
                ..Errand::default()
            });
        }
        self.wander(senses)
    }

    fn lumberjack(&mut self, senses: &Senses) -> Task {
        // Builders and the crafter pitch in here too, and take their logs to the square.
        let depots = matches!(self.role, Role::Lumberjack | Role::Miner | Role::Farmer);
        let inventory = senses.inventory;
        if (has(inventory, Material::Log) >= LOAD || inventory.free_slots() < 4)
            && let Some(task) = self.deliver(senses, depots)
        {
            return task;
        }
        if let Some(tree) = Colony::shared().claim_tree(self.id, senses.pos) {
            return Task::Chop {
                tree,
                dig: None,
                topped: false,
            };
        }
        // No trees left nearby: bring home what we have.
        if has(inventory, Material::Log) > 0
            && let Some(task) = self.deliver(senses, depots)
        {
            return task;
        }
        self.wander(senses)
    }

    fn miner(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        if (has(inventory, Material::Cobblestone) >= 64 || inventory.free_slots() < 4)
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        if has(inventory, Material::Pickaxe) > 0
            && let Some(target) = colony.claim_dig(senses.world, self.id, senses.pos)
        {
            return Task::Quarry { target, dig: None };
        }
        if has(inventory, Material::Cobblestone) > 0
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        // No pickaxe yet: help with the wood until the crafter makes one.
        self.lumberjack(senses)
    }

    /// Fishes at the town's pond, and takes the catch home once there is a load of it.
    fn fisher(&mut self, senses: &Senses) -> Task {
        let inventory = senses.inventory;
        if (has(inventory, Material::Fish) >= 12 || inventory.free_slots() < 4)
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        if has(inventory, Material::FishingRod) > 0
            && let Some(spot) = Colony::shared().fishing_spot()
        {
            return Task::Fish {
                spot,
                stage: FishStage::Travel,
                ticks: 0,
                casts: 0,
            };
        }
        if has(inventory, Material::Fish) > 0
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        // No rod yet: help with the wood until the crafter finds the string for one.
        self.lumberjack(senses)
    }

    fn farmer(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        // Goods picked up while helping out aren't ours to hold on to.
        if (has(inventory, Material::Wheat) >= 16
            || inventory.free_slots() < 4
            || carries_foreign_goods(inventory, Role::Farmer))
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        let has_hoe = has(inventory, Material::Hoe) > 0;
        let seeds = has(inventory, Material::Seeds);
        if let Some(job) = colony.claim_farm(senses.world, self.id, senses.pos, has_hoe, seeds > 0) {
            return Task::Farm {
                job,
                dig: None,
                wait: 0,
                attempts: 0,
            };
        }
        // Grass drops seeds now and then.
        if seeds < 16
            && let Some(grass) = self.find_grass(senses)
        {
            return Task::Seeds {
                target: grass,
                dig: None,
            };
        }
        if has(inventory, Material::Wheat) > 0
            && let Some(task) = self.deliver(senses, true)
        {
            return task;
        }
        self.lumberjack(senses)
    }

    fn find_grass(&self, senses: &Senses) -> Option<(i32, i32, i32)> {
        let center = Colony::shared().farm_center().unwrap_or_else(|| senses.here());
        let view = senses.world.view();
        let grass = [Block::SHORT_GRASS.id, Block::TALL_GRASS.id, Block::FERN.id];
        let mut best = None;
        let mut best_distance = i32::MAX;
        for x in center.0 - 16..=center.0 + 16 {
            for z in center.2 - 16..=center.2 + 16 {
                for y in center.1 - 3..=center.1 + 4 {
                    let block = BlockStateId::new_or_air(view.block(x, y, z)).to_block();
                    if grass.contains(&block.id) && can_stand(&view, (x, y, z)) {
                        let d = (x - center.0).abs() + (z - center.2).abs();
                        if d < best_distance {
                            best_distance = d;
                            best = Some((x, y, z));
                        }
                    }
                }
            }
        }
        best
    }

    fn builder(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        if let Some(job) = colony.claim_build(senses.world, self.id, senses.pos, |m| has(inventory, m) > 0) {
            return self.start_build(job);
        }
        // Fetch what the house needs that the stockpile has.
        let needs = colony.building_needs(senses.world, senses.pos);
        let fetch: Vec<(Material, u32)> = needs
            .iter()
            .filter(|(m, _)| colony.stock(*m) > 0)
            .map(|&(m, n)| (m, n.min(BUILD_LOAD)))
            .filter(|&(m, n)| has(inventory, m) < n)
            .collect();
        if !fetch.is_empty()
            && let Some(chest) = colony.chest_with(fetch[0].0)
        {
            return self.errand(chest, Errand {
                deposit: false,
                keep: Vec::new(),
                withdraw: fetch,
                take_all: false,
            });
        }
        // Waiting on materials: pitch in where they come from.
        let short_of_stone = needs.iter().any(|(m, _)| *m == Material::Cobblestone)
            && colony.stock(Material::Cobblestone) == 0;
        if short_of_stone && has(inventory, Material::Pickaxe) > 0 {
            return self.miner(senses);
        }
        self.lumberjack(senses)
    }

    fn crafter(&mut self, senses: &Senses) -> Task {
        let colony = Colony::shared();
        let inventory = senses.inventory;
        let demand = colony.demand(senses.world);
        let square = colony.square();
        if demand_changed(&mut LAST_DEMAND.lock().unwrap(), &demand) {
            log::debug!("Bot {} (crafter) sees {demand:?}", self.id);
        }

        // Set up the square first: the crafting table, then a chest.
        if demand.table
            && let Some(square) = square
        {
            if has(inventory, Material::CraftingTable) > 0 {
                return place(square.table, Material::CraftingTable);
            }
            if let Some(task) = self.make(senses, recipes::crafting_table(), 1) {
                return task;
            }
        }
        if let Some(site) = colony.next_chest_site()
            && (demand.chest || !colony.has_stockpile())
            && !demand.table
        {
            if has(inventory, Material::Chest) > 0 {
                return place(site, Material::Chest);
            }
            if let Some(task) = self.make(senses, recipes::chest(), 1) {
                return task;
            }
        }
        // Then a drop-off chest for the workers out at the quarry and the field.
        if let Some(site) = demand.depot
            && colony.has_stockpile()
            && !demand.table
        {
            if has(inventory, Material::Chest) > 0 {
                return place(site, Material::Chest);
            }
            if let Some(task) = self.make(senses, recipes::chest(), 1) {
                return task;
            }
        }
        // Without a stockpile there's nothing to fetch from: gather wood for it.
        if !colony.has_stockpile() {
            return self.lumberjack(senses);
        }
        // Hand over what's been made before making more: tools others wait for, and goods.
        let made_tools = inventory.count(is_tool) > 0;
        let made_goods = has(inventory, Material::WoodenStairs) >= 16
            || has(inventory, Material::WoodenDoor) > 0
            || has(inventory, Material::Planks) >= 64
            || has(inventory, Material::Bread) > 0;
        if (made_tools || made_goods)
            && let Some(task) = self.deliver(senses, false)
        {
            return task;
        }

        // Then what others are waiting for: tools first, then house materials and bread.
        for tool in demand.tools.iter().filter(|t| has(inventory, **t) == 0) {
            let stone = colony.stock(Material::Cobblestone) + has(inventory, Material::Cobblestone) >= 3;
            let recipe = match tool {
                Material::FishingRod => Some(recipes::fishing_rod()),
                _ => recipes::tool(*tool, stone),
            };
            if let Some(recipe) = recipe
                && let Some(task) = self.make(senses, recipe, 1)
            {
                return task;
            }
        }
        let mut wants: Vec<(Recipe, u32)> = Vec::new();
        let roof = colony.roof_wood();
        for &(material, n) in &demand.building {
            // What we already carry is on its way to the stockpile.
            let Some(n) = n.checked_sub(has(inventory, material)).filter(|&n| n > 0) else {
                continue;
            };
            let recipe = match material {
                Material::WoodenStairs => self.wood_for(senses, 6, roof).and_then(recipes::stairs),
                Material::WoodenDoor => self.wood_for(senses, 6, roof).and_then(recipes::door),
                Material::Planks => self.log_for(senses).and_then(recipes::planks),
                Material::Fence => self.wood_for(senses, 4, None).and_then(recipes::fence),
                Material::CraftingTable => Some(recipes::crafting_table()),
                Material::Chest => Some(recipes::chest()),
                _ => continue,
            };
            match recipe {
                Some(recipe) => {
                    let times = match material {
                        Material::WoodenStairs => n.div_ceil(4).min(16),
                        Material::WoodenDoor => n.div_ceil(3).min(4),
                        // One craft per log of the kind we carry.
                        Material::Planks => {
                            let log = recipe.grid[0][0].map_or(0, |i| inventory.count(|item| i.matches(item)));
                            n.div_ceil(4).min(16).min(log.max(1))
                        }
                        Material::CraftingTable | Material::Chest => n.min(2),
                        Material::Fence => n.div_ceil(3).min(8),
                        _ => 1,
                    };
                    wants.push((recipe, times));
                }
                // Logs first; what wood they are decides the stairs and doors.
                None if colony.stock(Material::Log) > 0 => {
                    if let Some(chest) = colony.chest_with(Material::Log) {
                        return self.errand(chest, Errand {
                            withdraw: vec![(Material::Log, CRAFT_LOGS)],
                            ..Errand::default()
                        });
                    }
                }
                None => {}
            }
        }
        if demand.bread {
            wants.push((recipes::bread(), 4));
        }
        for (recipe, times) in wants {
            if let Some(task) = self.make(senses, recipe, times) {
                return task;
            }
        }

        // Nothing wanted right now: put away what we made, then help with the wood.
        let products = inventory
            .slots_with(|i| !Material::Log.matches(i) && !is_tool(i))
            .len();
        if products > 0
            && let Some(task) = self.deliver(senses, false)
        {
            return task;
        }
        // Building materials matter more than more wood: stock up on logs to craft from.
        let wood_wanted = demand
            .building
            .iter()
            .any(|(m, _)| matches!(m, Material::WoodenStairs | Material::WoodenDoor | Material::Planks));
        if wood_wanted
            && has(inventory, Material::Log) < CRAFT_LOGS
            && let Some(chest) = colony.chest_with(Material::Log)
        {
            return self.errand(chest, Errand {
                withdraw: vec![(Material::Log, CRAFT_LOGS)],
                ..Errand::default()
            });
        }
        self.lumberjack(senses)
    }

    /// The planks to make stairs or a door from: a wood we carry `n` planks' worth of, in
    /// planks or logs. Prefers the wood of the roof `prefer` (a stairs item) already has.
    fn wood_for(&self, senses: &Senses, n: u32, prefer: Option<u16>) -> Option<u16> {
        pick_wood(senses.inventory, n, prefer)
    }

    /// The kind of log we carry most of.
    fn log_for(&self, senses: &Senses) -> Option<u16> {
        let inventory = senses.inventory;
        inventory
            .slots_with(|i| Material::Log.matches(i))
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
                            .slots_with(|i| recipes::planks(i).is_some_and(|r| r.result == planks))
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
            let chest = colony.chest_with(fetch[0].0)?;
            return Some(self.errand(chest, Errand {
                deposit: false,
                keep: Vec::new(),
                withdraw: fetch,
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
fn pick_wood(inventory: &Inventory, n: u32, prefer: Option<u16>) -> Option<u16> {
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
    let matches_roof = |planks: u16| {
        prefer.is_some_and(|stairs| recipes::stairs(planks).is_some_and(|r| r.result == stairs))
    };
    woods
        .into_iter()
        .filter(|&(_, total)| total >= n)
        .max_by_key(|&(planks, total)| (matches_roof(planks), total, std::cmp::Reverse(planks)))
        .map(|(planks, _)| planks)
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
            bite: false,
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
            bite: false,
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
    fn crafts_from_logs_and_prefers_the_roof_wood() {
        // Four logs make 16 planks: enough for 6 although we carry no planks.
        let logs = inventory_of(&[(Item::BIRCH_LOG.id, 4)]);
        assert_eq!(pick_wood(&logs, 6, None), Some(Item::BIRCH_PLANKS.id));
        assert_eq!(pick_wood(&logs, 20, None), None);
        // Logs and planks of one wood add up.
        let mixed = inventory_of(&[(Item::BIRCH_LOG.id, 1), (Item::BIRCH_PLANKS.id, 3), (Item::OAK_PLANKS.id, 5)]);
        assert_eq!(pick_wood(&mixed, 6, None), Some(Item::BIRCH_PLANKS.id));
        // The roof's wood wins even when there's more of another.
        let both = inventory_of(&[(Item::OAK_LOG.id, 8), (Item::BIRCH_LOG.id, 2)]);
        assert_eq!(pick_wood(&both, 6, None), Some(Item::OAK_PLANKS.id));
        assert_eq!(pick_wood(&both, 6, Some(Item::BIRCH_STAIRS.id)), Some(Item::BIRCH_PLANKS.id));
    }

    #[test]
    fn builds_with_the_plots_wood_when_carried() {
        let inventory = inventory_of(&[(Item::OAK_STAIRS.id, 10), (Item::BIRCH_STAIRS.id, 3)]);
        let stairs = Material::WoodenStairs;
        assert_eq!(block_item(&inventory, stairs, None), Item::OAK_STAIRS.id);
        assert_eq!(block_item(&inventory, stairs, Some(Item::BIRCH_STAIRS.id)), Item::BIRCH_STAIRS.id);
        // Not carrying the roof's wood: use what we have rather than stall.
        assert_eq!(block_item(&inventory, stairs, Some(Item::SPRUCE_STAIRS.id)), Item::OAK_STAIRS.id);
    }

    #[test]
    fn logs_the_demand_only_when_it_changes() {
        let mut last = None;
        let mut demand = Demand::default();
        assert!(demand_changed(&mut last, &demand));
        assert!(!demand_changed(&mut last, &demand));
        demand.bread = true;
        assert!(demand_changed(&mut last, &demand));
        assert!(!demand_changed(&mut last, &demand));
    }
}
