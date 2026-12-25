use super::super::tests::{board_kinds, colony_with_ore, colony_with_stockpile, pond};
use super::*;
use crate::pathfind::find_path;
use crate::world::{AIR, flat_test_world, flat_test_world_of};

const GRASS: fn() -> u16 = || Block::GRASS_BLOCK.default_state.id.as_u16();
const DIRT: fn() -> u16 = || Block::DIRT.default_state.id.as_u16();
const WATER: fn() -> u16 = || Block::WATER.default_state.id.as_u16();
const FENCE: fn() -> u16 = || Block::OAK_FENCE.default_state.id.as_u16();

/// A meadow reaching some 80 blocks each way: two blocks of dirt under grass at y 63.
fn meadow() -> World {
    let world = flat_test_world_of(5);
    for x in -80..96 {
        for z in -80..96 {
            world.set_block(x, 62, z, DIRT());
            world.set_block(x, 63, z, GRASS());
        }
    }
    world
}

/// A town with a stockpile and so many bots, on a meadow with a pond to its east.
fn town(bots: u32) -> (World, Colony) {
    let world = meadow();
    pond(&world, 28..34, -4..4);
    let colony = colony_with_stockpile(&world, bots);
    (world, colony)
}

/// Does the farm's work the way farmers would, until there's none left.
fn farm_it(world: &World, colony: &Colony) {
    for _ in 0..8 {
        let work = colony.state.lock().unwrap().farm.as_ref().unwrap().work(&world.view());
        if work.is_empty() {
            return;
        }
        for job in work {
            let (x, y, z) = job.soil();
            match job {
                FarmJob::Shave(_) | FarmJob::DigHole(_) | FarmJob::DigDirt(_) => world.set_block(x, y, z, AIR),
                FarmJob::FillIn(_) => world.set_block(x, y, z, DIRT()),
                FarmJob::PlaceWater(_) => world.set_block(x, y, z, WATER()),
                FarmJob::Till(_) => world.set_block(x, y, z, Block::FARMLAND.default_state.id.as_u16()),
                FarmJob::Plant(_) | FarmJob::Harvest(_) => world.set_block(x, y + 1, z, Block::WHEAT.default_state.id.as_u16()),
                FarmJob::FillBucket(_) => {}
            }
        }
    }
    panic!("the farm's work never ends");
}

/// Builds the farm's fence as planned: old posts down, new ones up.
fn build_fence(world: &World, colony: &Colony) {
    let steps: Vec<Step> = {
        let state = colony.state.lock().unwrap();
        state.plots.iter().filter(|p| p.kind == Building::FarmFence).flat_map(|p| p.steps.clone()).collect()
    };
    for step in steps {
        world.set_block(step.pos.0, step.pos.1, step.pos.2, if step.kind == StepKind::Clear { AIR } else { FENCE() });
    }
}

fn give_bucket(colony: &Colony) {
    colony.report_pockets(1, 20, vec![("bucket", 1)]);
}

fn size(colony: &Colony) -> (usize, usize) {
    let state = colony.state.lock().unwrap();
    let farm = state.farm.as_ref().unwrap();
    (farm.soil.len(), farm.plots.len())
}

#[test]
fn a_plot_for_every_five_bots() {
    let sizes: Vec<usize> = [0, 1, 5, 6, 10, 11, 50].into_iter().map(plots_wanted).collect();
    assert_eq!(sizes, [0, 1, 1, 2, 2, 3, 10]);
}

#[test]
fn the_shore_field_grows_with_the_town_a_step_at_a_time_and_stays_wet() {
    let (world, colony) = town(8);
    let (first, plots) = size(&colony);
    assert_eq!((first, plots), (STARTER_STEP, 0));
    // Not before what's there is planted.
    colony.plan(&world, false, false);
    assert_eq!(size(&colony).0, first);
    farm_it(&world, &colony);
    colony.plan(&world, false, false);
    assert_eq!(size(&colony).0, first + STARTER_STEP);
    for _ in 0..20 {
        farm_it(&world, &colony);
        colony.plan(&world, false, false);
    }
    // Without a bucket it takes the whole demand (two plots' worth) as far as the shore goes.
    let (grown, plots) = size(&colony);
    assert!(grown > 4 * STARTER_STEP && grown < 2 * PLOT_CROPS + STARTER_STEP, "{grown}");
    assert_eq!(plots, 0);
    let state = colony.state.lock().unwrap();
    let view = world.view();
    assert!(state.farm.as_ref().unwrap().soil.iter().all(|&s| is_hydrated(&view, s)));
}

#[test]
fn plots_follow_the_bucket_and_the_bots_and_never_go_away() {
    let (world, colony) = town(12);
    farm_it(&world, &colony);
    give_bucket(&colony);
    colony.plan(&world, false, false);
    assert_eq!(size(&colony), (STARTER_STEP, 1), "the grid takes over from the shore");
    // The next one waits until this one is watered and planted.
    colony.plan(&world, false, false);
    assert_eq!(size(&colony).1, 1);
    for _ in 0..6 {
        farm_it(&world, &colony);
        colony.plan(&world, false, false);
    }
    assert_eq!(size(&colony), (STARTER_STEP, 3), "12 bots: three plots, no more");
    {
        let state = colony.state.lock().unwrap();
        let view = world.view();
        let plots = &state.farm.as_ref().unwrap().plots;
        for &center in plots {
            let soil: Vec<Pos> = plot_soil(center).collect();
            assert_eq!(soil.len(), PLOT_CROPS);
            // Wet from its own water, whatever its neighbours do.
            for s in soil {
                assert!((s.0 - center.0).abs() <= 4 && (s.2 - center.2).abs() <= 4 && s.1 == center.1);
                assert!(is_hydrated(&view, s));
            }
        }
        // On one grid, sharing fence lines.
        for c in plots {
            assert_eq!(((c.0 - plots[0].0) % PLOT_PITCH, (c.2 - plots[0].2) % PLOT_PITCH), (0, 0));
        }
    }
    // Most bots leave: the farm stays as it is.
    for bot in 3..=12 {
        colony.leave(bot);
    }
    colony.plan(&world, false, false);
    assert_eq!(size(&colony), (STARTER_STEP, 3));
}

#[test]
fn plots_keep_clear_of_town_and_buildings_keep_clear_of_plots() {
    let (world, colony) = town(10);
    farm_it(&world, &colony);
    give_bucket(&colony);
    colony.plan(&world, false, false);
    let state = colony.state.lock().unwrap();
    let farm = state.farm.as_ref().unwrap();
    let plot = farm.plots[0];
    assert!(!farm.room.is_empty(), "room to grow");
    for (x, _, z) in plot_soil(plot) {
        assert!(!state.is_built_on(x, z, 1));
        assert!(!farm.soil.iter().any(|s| (s.0, s.2) == (x, z)));
    }
    for (_, origin) in free_sites(&state, state.center.unwrap()) {
        for dx in 0..HOUSE_SIZE {
            for dz in 0..HOUSE_SIZE {
                let (x, z) = (origin.0 + dx, origin.1 + dz);
                assert!(!farm.covers(x, z, 1) && !farm.reserves(x, z, 0), "a site at {origin:?} on the farm");
            }
        }
    }
}

/// What a plot round (40, 40) would take, on the meadow as `shape` leaves it.
fn plot_at_40(shape: impl Fn(&World)) -> Option<(Pos, u32)> {
    let world = meadow();
    shape(&world);
    let view = world.view();
    let state = ColonyState::default();
    Survey::new(&state, &view, 63).plot(&state, 40, 40, &[])
}

#[test]
fn uneven_ground_is_levelled_or_passed_over() {
    let bump = |w: &World, x, z| {
        w.set_block(x, 63, z, DIRT());
        w.set_block(x, 64, z, GRASS());
    };
    let dip = |w: &World, x, z| w.set_block(x, 63, z, AIR);
    assert_eq!(plot_at_40(|_| {}), Some(((40, 63, 40), 0)));
    assert_eq!(plot_at_40(|w| (36..41).for_each(|x| { bump(w, x, 36); dip(w, x, 44) })), Some(((40, 63, 40), 10)));
    // Twenty blocks to move is the most.
    let rows = |w: &World, n: i32| (0..n).for_each(|i| bump(w, 36 + i % 9, 36 + i / 9));
    assert_eq!(plot_at_40(|w| rows(w, 20)).map(|p| p.1), Some(20));
    assert_eq!(plot_at_40(|w| rows(w, 21)), None);
    // Too steep, wooded, wet, stony, and roofed over.
    assert_eq!(plot_at_40(|w| { bump(w, 38, 38); w.set_block(38, 64, 38, DIRT()); w.set_block(38, 65, 38, GRASS()) }), None);
    assert_eq!(plot_at_40(|w| w.set_block(38, 64, 38, Block::OAK_LOG.default_state.id.as_u16())), None);
    assert_eq!(plot_at_40(|w| w.set_block(38, 63, 38, WATER())), None);
    assert_eq!(plot_at_40(|w| w.set_block(38, 63, 38, 1)), None);
    // Nothing under the hole to hold the water.
    assert_eq!(plot_at_40(|w| w.set_block(40, 62, 40, AIR)), None);
}

#[test]
fn a_plot_is_levelled_then_dug_then_watered_before_its_middle_is_planted() {
    let world = meadow();
    let center = (40, 63, 40);
    world.set_block(37, 64, 37, GRASS());
    world.set_block(41, 63, 40, AIR);
    let work = || plot_work(&world.view(), center);
    let first = work();
    assert!(first.contains(&FarmJob::Shave((37, 64, 37))) && first.contains(&FarmJob::FillIn((41, 63, 40))));
    assert!(!first.iter().any(|j| matches!(j, FarmJob::DigHole(_) | FarmJob::PlaceWater(_))));
    world.set_block(37, 64, 37, AIR);
    world.set_block(41, 63, 40, DIRT());
    assert!(work().contains(&FarmJob::DigHole(center)));
    world.set_block(40, 63, 40, AIR);
    let dry = work();
    assert!(dry.contains(&FarmJob::PlaceWater(center)) && !dry.contains(&FarmJob::FillIn(center)));
    // Tilling doesn't wait for the water, but for the eight blocks the bucket is poured across.
    assert_eq!(dry.iter().filter(|j| matches!(j, FarmJob::Till(_))).count(), PLOT_CROPS - 8);
    world.set_block(40, 63, 40, WATER());
    assert_eq!(work().iter().filter(|j| matches!(j, FarmJob::Till(_))).count(), PLOT_CROPS);
    // A side falls away: it's filled in again.
    world.set_block(39, 63, 40, AIR);
    assert!(work().contains(&FarmJob::FillIn((39, 63, 40))));
    // Someone's chest on the field isn't dug up.
    world.set_block(38, 64, 38, Block::CHEST.default_state.id.as_u16());
    assert!(!work().iter().any(|j| matches!(j, FarmJob::Shave(_))));
}

#[test]
fn dips_without_dirt_send_farmers_digging_for_some() {
    let (world, colony) = town(5);
    farm_it(&world, &colony);
    give_bucket(&colony);
    colony.plan(&world, false, false);
    let plot = colony.state.lock().unwrap().farm.as_ref().unwrap().plots[0];
    world.set_block(plot.0 + 2, 63, plot.2 + 2, AIR);
    colony.pin_role(1, Some(Role::Farmer));
    colony.plan(&world, false, false);
    assert!(colony.dirt_wanted());
    let jobs = board_kinds(&colony);
    let fill = jobs.iter().find(|(k, _)| matches!(k, JobKind::Farm(FarmJob::FillIn(_)))).expect("a dip to fill");
    assert!(fill.1.as_deref().is_some_and(|w| w.contains("dirt")), "{fill:?}");
    let pit = jobs.iter().find_map(|(k, _)| match k {
        JobKind::Farm(FarmJob::DigDirt(p)) => Some(*p),
        _ => None,
    });
    let pit = pit.expect("somewhere to dig");
    assert!(!colony.state.lock().unwrap().is_taken(pit.0, pit.2, 1));
    colony.report_pockets(1, 20, vec![("bucket", 1), ("dirt", 1)]);
    colony.plan(&world, false, false);
    let jobs = board_kinds(&colony);
    assert!(!jobs.iter().any(|(k, _)| matches!(k, JobKind::Farm(FarmJob::DigDirt(_)))));
    assert!(jobs.iter().any(|(k, why)| matches!(k, JobKind::Farm(FarmJob::FillIn(_))) && why.is_none()));
}

#[test]
fn the_fence_moves_out_as_the_field_grows() {
    let (world, colony) = town(8);
    let house = |state: &mut ColonyState| state.plots.iter_mut().find(|p| p.kind == Building::House).unwrap().finished = true;
    house(&mut colony.state.lock().unwrap());
    let fences = |colony: &Colony| -> Vec<(u32, bool, Vec<Step>)> {
        let state = colony.state.lock().unwrap();
        state.plots.iter().filter(|p| p.kind == Building::FarmFence).map(|p| (p.number, p.finished, p.steps.clone())).collect()
    };
    colony.plan(&world, false, false);
    let first = fences(&colony);
    assert_eq!(first.len(), 1);
    build_fence(&world, &colony);
    for round in 0..4 {
        let before = size(&colony).0;
        farm_it(&world, &colony);
        colony.plan(&world, false, false);
        assert_eq!(size(&colony).0, before + STARTER_STEP, "the fence held the field back in round {round}");
        let now = fences(&colony);
        assert_eq!((now.len(), now[0].0), (1, first[0].0), "one fence, replanned");
        build_fence(&world, &colony);
        colony.plan(&world, false, false);
        let state = colony.state.lock().unwrap();
        let farm = state.farm.as_ref().unwrap();
        let view = world.view();
        assert!(farm.soil.iter().all(|s| !is_fence(view.block(s.0, s.1 + 1, s.2))), "an old post stands on the field");
        // What stands is what's planned: nothing left over anywhere.
        let planned: HashSet<Pos> = state.plots.iter().filter(|p| p.kind == Building::FarmFence).flat_map(|p| &p.steps).filter(|s| s.kind != StepKind::Clear).map(|s| s.pos).collect();
        for x in 0..80 {
            for z in -40..40 {
                assert!(!is_fence(view.block(x, 64, z)) || planned.contains(&(x, 64, z)), "a stray post at {x} {z}");
            }
        }
    }
    // A builder sets a post from the old plan after all: it's taken down again.
    let soil = colony.state.lock().unwrap().farm.as_ref().unwrap().soil[0];
    world.set_block(soil.0, soil.1 + 1, soil.2, FENCE());
    colony.plan(&world, false, false);
    let now = fences(&colony);
    assert!(!now[0].1 && now[0].2.contains(&Step { pos: (soil.0, soil.1 + 1, soil.2), kind: StepKind::Clear }));
}

#[test]
fn every_fenced_plot_can_be_walked_into() {
    let (world, colony) = town(30);
    farm_it(&world, &colony);
    give_bucket(&colony);
    colony.state.lock().unwrap().plots.iter_mut().find(|p| p.kind == Building::House).unwrap().finished = true;
    for _ in 0..12 {
        colony.plan(&world, false, false);
        farm_it(&world, &colony);
    }
    colony.plan(&world, false, false);
    build_fence(&world, &colony);
    let state = colony.state.lock().unwrap();
    let farm = state.farm.as_ref().unwrap();
    assert_eq!(farm.plots.len(), 6);
    assert_eq!(state.plots.iter().filter(|p| p.kind == Building::FarmFence).count(), 1);
    let view = world.view();
    let start = (0, 64, -40);
    for &(x, y, z) in &farm.plots {
        // Fenced: most of the line round it stands. And open: there's a way to beside its water.
        let standing = fence_line((x, y, z)).filter(|&(fx, fz)| is_fence(view.block(fx, y + 1, fz))).count();
        assert!((34..40).contains(&standing), "{standing} posts round {x} {z}");
        let mut at = start;
        let goal = (x + 1, y + 1, z);
        for _ in 0..10 {
            let path = find_path(&view, at, goal, 40_000, |p| p == goal).expect("a path");
            at = *path.nodes.last().unwrap_or(&at);
            if path.complete {
                break;
            }
        }
        assert_eq!(at, goal, "no way into the plot at {x} {z}");
    }
}

#[test]
fn buckets_are_filled_where_the_water_comes_back() {
    let world = meadow();
    let state = ColonyState::default();
    // A puddle close by, a pond farther off.
    world.set_block(20, 63, 0, WATER());
    let find = || find_water(&state, &world.view(), (0, 63, 0));
    assert_eq!(find(), Some((20, 63, 0)), "a puddle will do if there's nothing else");
    pond(&world, 50..54, -2..2);
    let p = find().unwrap();
    assert!((50..54).contains(&p.0) && refills(&world.view(), p), "{p:?}");
    // Water running off it is no use.
    world.set_block(10, 63, 0, Block::WATER.states[3].id.as_u16());
    assert_eq!(find(), Some(p));
    // Nor is the puddle the starter field lives on.
    let dry = meadow();
    dry.set_block(20, 63, 0, WATER());
    let state = ColonyState { farm: Some(Farm::new(vec![(21, 63, 0)])), ..ColonyState::default() };
    assert_eq!(find_water(&state, &dry.view(), (0, 63, 0)), None);
}

#[test]
fn water_jobs_say_what_they_wait_for() {
    let (world, colony) = town(5);
    farm_it(&world, &colony);
    give_bucket(&colony);
    colony.plan(&world, false, false);
    let plot = colony.state.lock().unwrap().farm.as_ref().unwrap().plots[0];
    world.set_block(plot.0, plot.1, plot.2, AIR);
    let why = |pockets: Vec<(&'static str, u32)>| {
        colony.report_pockets(1, 20, pockets);
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        let of = |f: fn(&FarmJob) -> bool| jobs.iter().find_map(|(k, why)| matches!(k, JobKind::Farm(j) if f(j)).then(|| why.clone()));
        (of(|j| matches!(j, FarmJob::FillBucket(_))), of(|j| matches!(j, FarmJob::PlaceWater(_))))
    };
    let (fill, pour) = why(vec![]);
    assert!(fill.unwrap().unwrap().contains("needs a bucket") && pour.unwrap().unwrap().contains("full bucket"));
    let (fill, pour) = why(vec![("bucket", 1)]);
    assert!(fill.unwrap().is_none() && pour.unwrap().is_some());
    let (fill, pour) = why(vec![("water_bucket", 1)]);
    assert!(fill.is_none() && pour.unwrap().is_none());
    assert_eq!(colony.claim_pour(&world, 1, (0.0, 64.0, 0.0)), Some(FarmJob::PlaceWater(plot)));
    assert_eq!(colony.claim_pour(&world, 2, (0.0, 64.0, 0.0)), None, "one bot pours");
}

#[test]
fn the_first_bucket_comes_before_iron_pickaxes_and_then_they_take_turns() {
    let world = flat_test_world();
    let colony = colony_with_ore(&world);
    for (bot, role) in [(1, Role::Miner), (2, Role::Miner), (3, Role::Farmer), (4, Role::Farmer)] {
        colony.report(bot, "BOT_test", (0.5, 64.0, 0.5), "idle");
        colony.pin_role(bot, Some(role));
    }
    {
        let mut state = colony.state.lock().unwrap();
        let mut farm = Farm::new(vec![(3, 63, 13)]);
        farm.water = Some((25, 63, 25));
        state.farm = Some(farm);
    }
    world.set_block(25, 63, 25, WATER());
    let wants = |pockets: Vec<(&'static str, u32)>| {
        colony.report_pockets(1, 20, pockets);
        colony.plan(&world, false, false);
        let jobs = board_kinds(&colony);
        let crafts = |m: Material| jobs.iter().any(|(k, _)| matches!(k, JobKind::Craft(c, _) if *c == m));
        // Either way it's iron that's smelted for it, and iron ore that's wanted.
        let smelts = jobs.iter().any(|(k, _)| *k == JobKind::Smelt(Material::IronIngot, 3));
        (crafts(Material::Bucket), crafts(Material::IronPickaxe), smelts)
    };
    assert_eq!(wants(vec![]), (true, false, true), "a bucket first");
    let iron = JobKind::MineOre((-11, 61, -1), Ore::Iron);
    assert_eq!(colony.state.lock().unwrap().board.get(iron.key()).map(|j| j.urgency), Some(1));
    assert_eq!(wants(vec![("bucket", 1)]), (false, true, true), "then a pickaxe");
    assert_eq!(wants(vec![("water_bucket", 1), ("iron_pickaxe", 1)]), (true, false, true), "then a bucket");
    assert_eq!(wants(vec![("bucket", 2), ("iron_pickaxe", 1)]), (false, true, true));
    assert_eq!(wants(vec![("bucket", 2), ("iron_pickaxe", 2)]), (false, false, false), "one each is enough");
}

#[test]
fn ripe_wheat_is_left_standing_once_the_town_has_food_put_by() {
    let (world, colony) = town(5);
    farm_it(&world, &colony);
    // As big as it'll get for this many.
    for _ in 0..8 {
        colony.plan(&world, false, false);
        farm_it(&world, &colony);
    }
    let soil = colony.state.lock().unwrap().farm.as_ref().unwrap().soil.clone();
    for &(x, y, z) in &soil {
        world.set_block(x, y + 1, z, Block::WHEAT.states[7].id.as_u16());
    }
    let chest = colony.square().unwrap().chest_sites[0];
    let harvests = |stock: &[(u16, u8)]| {
        let stacks: Vec<Stack> = stock.iter().map(|&(item, count)| Stack { item, count }).collect();
        colony.record_chest(chest, &stacks);
        colony.plan(&world, false, false);
        // The farmers' own claiming, from one job straight to the next, goes by the same rule.
        let state = colony.state.lock().unwrap();
        let claimable = state.farm.as_ref().unwrap().work(&world.view()).iter().any(|j| matches!(j, FarmJob::Harvest(_)));
        drop(state);
        let posted = board_kinds(&colony).iter().any(|(k, _)| matches!(k, JobKind::Farm(FarmJob::Harvest(_))));
        assert_eq!(posted, claimable);
        posted
    };
    // Five bots: 40 loaves, or the wheat for them.
    assert!(harvests(&[(Item::BREAD.id, 39)]));
    assert!(!harvests(&[(Item::BREAD.id, 40)]));
    assert!(!harvests(&[(Item::BREAD.id, 20), (Item::WHEAT.id, 60)]));
    // New soil short of seeds: harvesting gives them.
    world.set_block(soil[0].0, soil[0].1 + 1, soil[0].2, AIR);
    assert!(harvests(&[(Item::BREAD.id, 64)]));
    // More bots, more bread.
    let state = &mut *colony.state.lock().unwrap();
    assert_eq!(bread_wanted(state), 20);
    state.bots.clear();
    assert_eq!(bread_wanted(state), MIN_BREAD);
}

#[test]
fn a_restarted_colony_has_its_whole_farm_back() {
    let (world, colony) = town(10);
    farm_it(&world, &colony);
    give_bucket(&colony);
    for _ in 0..4 {
        colony.plan(&world, false, false);
        farm_it(&world, &colony);
    }
    let (soil, plots, room, square) = {
        let state = colony.state.lock().unwrap();
        let farm = state.farm.as_ref().unwrap();
        (farm.soil.clone(), farm.plots.clone(), farm.room.clone(), state.square)
    };
    assert_eq!(plots.len(), 2);
    let again = Colony::default();
    {
        let mut state = again.state.lock().unwrap();
        state.square = square;
        state.center = square.map(|s| s.table);
        state.resume_farm = Some(((28, 63, 0), soil.clone()));
        state.resume_plots = plots.clone();
        state.resume_room = room.clone();
        // Before the farm's ground is loaded nothing else may be put there.
        assert!(state.is_taken(plots[0].0, plots[0].2, 0));
    }
    // One bot is back so far: the farm is what it was all the same.
    again.report(1, "BOT_test", (0.5, 64.0, 0.5), "idle");
    again.plan(&world, false, false);
    let state = again.state.lock().unwrap();
    let farm = state.farm.as_ref().unwrap();
    assert_eq!((&farm.soil, &farm.plots, &farm.room), (&soil, &plots, &room));
    assert!(farm.work(&world.view()).is_empty(), "planted, as it was left");
}

#[test]
fn a_farmer_a_plot_as_far_as_the_town_can_spare_them() {
    let (_, colony) = town(20);
    let mut state = colony.state.lock().unwrap();
    let mut farmers = |plots: i32| {
        state.farm.as_mut().unwrap().plots = (0..plots).map(|i| (40 + 10 * i, 63, 40)).collect();
        desired_roles(&state)[&Role::Farmer]
    };
    assert_eq!([farmers(0), farmers(3), farmers(4), farmers(9)], [2, 3, 4, 4]);
}

/// A finished house with its corner at `origin`.
fn house_at(number: u32, (x, z): (i32, i32)) -> Plot {
    Plot {
        number,
        kind: Building::House,
        style: Style::Grid,
        origin: (x, 64, z),
        steps: Vec::new(),
        scaffold: Vec::new(),
        claims: Claims::default(),
        finished: true,
        resume: None,
    }
}

/// Whether any of these blocks stands on a building, or right beside one.
fn on_buildings(state: &ColonyState, posts: &[Pos]) -> bool {
    posts.iter().any(|p| state.is_built_on(p.0, p.2, 1))
}

/// An L of soil round the corner of a pond, and a house in the crook of it: clear of the soil,
/// but inside the rectangle the fence takes.
fn crooked_field() -> (World, ColonyState, Pos) {
    let table = (0, 64, 0);
    let soil: Vec<Pos> = (40..60).map(|x| (x, 63, 40)).chain((41..60).map(|z| (40, 63, z))).collect();
    let state = ColonyState {
        square: Some(Square { origin: (-4, 64, -4), table, chest_sites: [(-2, 64, -2); 4] }),
        center: Some(table),
        farm: Some(Farm::new(soil)),
        ..ColonyState::default()
    };
    (meadow(), state, table)
}

#[test]
fn no_building_goes_inside_the_fields_fence_or_close_by() {
    let (_, state, table) = crooked_field();
    let sites = free_sites(&state, table);
    assert!(!sites.is_empty());
    for (_, (x, z)) in sites {
        let apart = (39 - (x + HOUSE_SIZE - 1)).max(x - 60).max(39 - (z + HOUSE_SIZE - 1)).max(z - 60);
        assert!(apart > FARM_GAP, "a site at {x} {z}, {apart} from the fence");
    }
}

#[test]
fn a_field_awaiting_its_chunks_keeps_buildings_off() {
    let (_, mut state, table) = crooked_field();
    let with_farm = free_sites(&state, table);
    let soil = state.farm.take().unwrap().soil;
    state.resume_farm = Some(((39, 63, 39), soil));
    assert_eq!(free_sites(&state, table), with_farm);
}

#[test]
fn a_fence_leaves_out_a_building_already_in_its_way() {
    let (world, mut state, table) = crooked_field();
    // One across the fence's far side, as a town from an earlier version may have it.
    state.plots.push(house_at(1, (48, 56)));
    let posts = fence_posts(&state, &world.view(), table);
    assert!(posts.len() > 40, "{}", posts.len());
    assert!(!on_buildings(&state, &posts));
}

#[test]
fn the_field_does_not_grow_its_fence_round_a_building() {
    let world = meadow();
    // A shore to grow along both ways, and a house set back from one end of it.
    pond(&world, 30..70, 36..40);
    let soil: Vec<Pos> = (48..56).flat_map(|x| (40..42).map(move |z| (x, 63, z))).collect();
    let mut state = ColonyState { farm: Some(Farm::new(soil)), ..ColonyState::default() };
    state.plots.push(house_at(1, (60, 44)));
    for _ in 0..8 {
        let added = extend_starter(&state, &world.view());
        state.farm.as_mut().unwrap().soil.extend(added);
    }
    let soil = &state.farm.as_ref().unwrap().soil;
    assert!(soil.len() >= 48, "it still grows the other way: {}", soil.len());
    let (min, max) = bounds(soil).unwrap();
    assert!(max.0 + 1 < 60 || max.1 + 1 < 44, "the fence {min:?} to {max:?} takes in the house");
}

#[test]
fn the_farm_starts_a_little_way_out_of_town() {
    let world = meadow();
    // Water in the middle of town, and as good a pond farther out.
    pond(&world, 14..20, -4..4);
    pond(&world, -48..-42, -4..4);
    let colony = colony_with_stockpile(&world, 1);
    let state = colony.state.lock().unwrap();
    let table = state.square.unwrap().table;
    let out = |p: &Pos| (p.0 - table.0).abs().max((p.2 - table.2).abs());
    let soil = &state.farm.as_ref().unwrap().soil;
    assert!(soil.iter().all(|p| out(p) >= town_reach(&state, table) + FARM_GAP), "{soil:?}");
}

#[test]
fn water_in_town_will_do_when_there_is_no_other() {
    let world = meadow();
    pond(&world, 14..20, -4..4);
    let colony = colony_with_stockpile(&world, 1);
    let state = colony.state.lock().unwrap();
    let soil = &state.farm.as_ref().unwrap().soil;
    assert!(soil.iter().all(|&s| is_hydrated(&world.view(), s)));
}
