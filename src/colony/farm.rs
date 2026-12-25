//! The town's farm: a starter field on the shore of natural water, then, once there's a bucket,
//! a grid of 9x9 plots with a water block in the middle of each, which keeps all 80 blocks of
//! soil round it wet. Plots sit ten blocks apart, so neighbours share a fence line.
//!
//! The farm grows with the most bots the town has had, one step at a time, and never shrinks.
//! Each plot is levelled first (bumps shaved, dips filled with dirt), then its middle is dug
//! out and filled from a bucket, and then it's tilled and planted like any field.

use super::*;

/// From the middle of a plot to its outermost soil: as far as water reaches.
const PLOT_REACH: i32 = 4;
/// From the middle of one plot to the next: nine blocks of field and one fence line.
const PLOT_PITCH: i32 = 2 * PLOT_REACH + 2;
/// Crops on one plot: 9x9 less the water.
const PLOT_CROPS: usize = 80;
/// How many bots a plot is meant to feed.
const BOTS_PER_PLOT: usize = 5;
/// Soil the starter field begins with, and gains each time it grows.
const STARTER_STEP: usize = 16;
/// Blocks kept clear between the farm's fence and the town's buildings: the farm stands a
/// little way out of town, and the town doesn't close in on it.
pub(super) const FARM_GAP: i32 = 6;
/// A plot's site may need at most this many blocks dug off or filled in.
const MAX_MOVED: u32 = 20;
/// How far beyond the last building the first plot may lie.
const GRID_SEARCH: i32 = 40;
/// How many sites for the first plot are compared by their room to grow.
const SITES_COMPARED: usize = 100;
/// How far from the farm water to fill a bucket from is looked for.
const WATER_SEARCH: i32 = 96;
/// How long to wait before looking again for a plot's site or for water, having found none.
const SEARCH_PAUSE: Duration = Duration::from_secs(60);
/// The most farm jobs on the board at once.
const FARM_JOBS: usize = 64;
/// Loaves (or the wheat for them) per bot after which ripe wheat is left standing.
const STORED_LOAVES_PER_BOT: u32 = 8;
/// Never fewer loaves than this, however small the town.
const MIN_STORED_LOAVES: u32 = 32;
/// Baked loaves per bot the crafter keeps in stock, and the least it keeps.
const BREAD_PER_BOT: u32 = 4;
const MIN_BREAD: u32 = 16;

/// How many plots a town that has had this many bots should have.
pub(super) fn plots_wanted(peak_bots: usize) -> usize {
    peak_bots.div_ceil(BOTS_PER_PLOT)
}

/// How much bread to keep baked.
pub(super) fn bread_wanted(state: &ColonyState) -> u32 {
    MIN_BREAD.max(state.bots.len() as u32 * BREAD_PER_BOT)
}

/// Whether the town has less bread, and wheat to bake, than its people should have put by.
fn short_of_food(state: &ColonyState) -> bool {
    let in_depots = |m: Material| -> u32 {
        state.depots.values().flatten().filter(|s| !s.is_empty() && m.matches(s.item)).map(|s| u32::from(s.count)).sum()
    };
    let all = |m: Material| state.held(m) + in_depots(m);
    let loaves = all(Material::Bread) + all(Material::Wheat) / 3;
    loaves < MIN_STORED_LOAVES.max(state.bots.len() as u32 * STORED_LOAVES_PER_BOT)
}

pub(super) struct Farm {
    /// The starter field's soil blocks; crops grow on top of them.
    pub soil: Vec<Pos>,
    /// The grid's plots, by the block in the middle of each, level with its soil: the water.
    pub plots: Vec<Pos>,
    /// Where the grid may go next, kept free of buildings.
    pub room: Vec<Pos>,
    pub claims: Claims,
    /// Soil that a job failed on: how many times in a row, and when. Jobs there wait out a
    /// growing pause before anyone tries again, so a bad block can't keep bots spinning.
    pub trouble: HashMap<Pos, (u32, Instant)>,
    /// Whether ripe wheat is wanted. When there's food enough it's left standing.
    pub harvest: bool,
    /// The field changed since its fence was planned.
    fence_stale: bool,
    /// Where buckets are filled, once found.
    pub water: Option<Pos>,
    water_searched: Option<Instant>,
    site_searched: Option<Instant>,
}

impl Farm {
    pub fn new(soil: Vec<Pos>) -> Self {
        Self {
            soil,
            plots: Vec::new(),
            room: Vec::new(),
            claims: Claims::default(),
            trouble: HashMap::new(),
            harvest: true,
            fence_stale: true,
            water: None,
            water_searched: None,
            site_searched: None,
        }
    }

    /// Whether `soil` failed recently enough that it should be left alone for now.
    pub fn resting(&self, soil: Pos) -> bool {
        self.trouble
            .get(&soil)
            .is_some_and(|&(strikes, at)| at.elapsed() < farm_pause(strikes))
    }

    /// Every block of soil, of the starter field and the plots.
    pub fn all_soil(&self) -> impl Iterator<Item = Pos> + '_ {
        self.soil.iter().copied().chain(self.plots.iter().flat_map(|&c| plot_soil(c)))
    }

    /// Somewhere on the farm: where its newest part is.
    pub fn middle(&self) -> Option<Pos> {
        self.plots.last().or(self.soil.first()).copied()
    }

    /// Whether a column is on the farm, or within `margin` of its soil. Fences go by their plot.
    pub fn covers(&self, x: i32, z: i32, margin: i32) -> bool {
        on_plots(&self.plots, x, z, margin)
            || bounds(&self.soil).is_some_and(|(min, max)| {
                (min.0 - margin..=max.0 + margin).contains(&x)
                    && (min.1 - margin..=max.1 + margin).contains(&z)
                    && self.soil.iter().any(|s| (s.0 - x).abs() <= margin && (s.2 - z).abs() <= margin)
            })
    }

    /// Whether the rectangle from `min` to `max` comes within `gap` blocks of the farm: the
    /// ground its fences go round, whether soil or not, and the plots still to come.
    pub fn is_near(&self, min: (i32, i32), max: (i32, i32), gap: i32) -> bool {
        yard(&self.soil).is_some_and(|y| rects_within(y, (min, max), gap))
            || self.plots.iter().chain(&self.room).any(|&c| rects_within(plot_yard(c), (min, max), gap))
    }

    /// Whether a column is on a plot still to come, its fence line included.
    pub fn reserves(&self, x: i32, z: i32, margin: i32) -> bool {
        on_plots(&self.room, x, z, margin + 1)
    }

    /// What every part of the farm needs next, but for the trips to fill buckets.
    pub fn work(&self, view: &WorldView) -> Vec<FarmJob> {
        let wanted = |job: &FarmJob| self.harvest || !matches!(job, FarmJob::Harvest(_));
        let mut jobs: Vec<FarmJob> = self.soil.iter().filter_map(|&s| farm_need(view, s)).filter(wanted).collect();
        for &center in &self.plots {
            if view.is_chunk_loaded(center.0 - PLOT_REACH, center.2 - PLOT_REACH)
                && view.is_chunk_loaded(center.0 + PLOT_REACH, center.2 + PLOT_REACH)
            {
                jobs.extend(plot_work(view, center).into_iter().filter(wanted));
            }
        }
        jobs
    }

    /// Whether what there is of the farm is in use: every plot watered, and wheat on all but a
    /// few stubborn blocks. Only then does it grow.
    fn planted(&self, view: &WorldView) -> bool {
        let (mut all, mut green) = (0, 0);
        for (x, y, z) in self.all_soil() {
            all += 1;
            green += usize::from(is_wheat(view.block(x, y + 1, z)));
        }
        green * 10 >= all * 9 && self.plots.iter().all(|&c| is_watered(view, c))
    }
}

/// How long soil is left alone after `strikes` failures in a row: 20s, 40s, 80s, up to 5 minutes.
pub(super) fn farm_pause(strikes: u32) -> Duration {
    Duration::from_secs((20u64 << strikes.saturating_sub(1).min(4)).min(300))
}

/// The soil of the plot round `center`.
fn plot_soil((x, y, z): Pos) -> impl Iterator<Item = Pos> {
    (-PLOT_REACH..=PLOT_REACH)
        .flat_map(move |dx| (-PLOT_REACH..=PLOT_REACH).map(move |dz| (x + dx, y, z + dz)))
        .filter(move |&(sx, _, sz)| (sx, sz) != (x, z))
}

fn on_plots(plots: &[Pos], x: i32, z: i32, margin: i32) -> bool {
    plots.iter().any(|c| (c.0 - x).abs().max((c.2 - z).abs()) <= PLOT_REACH + margin)
}

/// The corners of the rectangle round these blocks.
fn bounds(blocks: &[Pos]) -> Option<((i32, i32), (i32, i32))> {
    let first = blocks.first()?;
    Some(blocks.iter().fold(((first.0, first.2), (first.0, first.2)), |(min, max), p| {
        ((min.0.min(p.0), min.1.min(p.2)), (max.0.max(p.0), max.1.max(p.2)))
    }))
}

/// The rectangle a field's fence encloses, the fence included.
pub(super) fn yard(soil: &[Pos]) -> Option<Rect> {
    bounds(soil).map(|(min, max)| ((min.0 - 1, min.1 - 1), (max.0 + 1, max.1 + 1)))
}

/// The ground of the plot round `center`, its fence line included.
pub(super) fn plot_yard((x, _, z): Pos) -> Rect {
    let r = PLOT_REACH + 1;
    ((x - r, z - r), (x + r, z + r))
}

/// Whether a starter field of this soil could be fenced: nothing the town has built within
/// `gap` of its fence, no plot of the grid on its ground, and no way into the quarry.
pub(super) fn has_clear_yard(state: &ColonyState, soil: &[Pos], gap: i32) -> bool {
    let Some(yard) = yard(soil) else { return true };
    let floor = soil.iter().map(|s| s.1).min().unwrap_or(0);
    let on_yard = |x: i32, z: i32| rects_within(yard, ((x, z), (x, z)), 0);
    !state.has_building_near(yard.0, yard.1, gap)
        && !state.farm.as_ref().is_some_and(|f| f.plots.iter().chain(&f.room).any(|&c| rects_within(plot_yard(c), yard, 0)))
        // Its tunnels run far below; only the top of the staircase is in the way.
        && !state.quarry.as_ref().is_some_and(|q| q.steps.iter().any(|s| s.1 >= floor && on_yard(s.0, s.2)))
}

/// Still water, which a bucket can take: not a flowing edge.
pub fn is_water_source(state: u16) -> bool {
    state == Block::WATER.default_state.id.as_u16()
}

/// Whether a plot's middle holds its water. Frozen over it still does.
fn is_watered(view: &WorldView, center: Pos) -> bool {
    let state = view.block(center.0, center.1, center.2);
    is_water_source(state) || BlockStateId::new_or_air(state).to_block().id == Block::ICE.id
}

fn is_fence(state: u16) -> bool {
    BlockStateId::new_or_air(state).to_block().name.ends_with("_fence")
}

/// What the plot round `center` needs next. Its ground is levelled before the middle is dug
/// out, so the water has a wall on every side, and the soil right beside the middle waits for
/// the water: crops there would stand between the bucket and the hole.
fn plot_work(view: &WorldView, center: Pos) -> Vec<FarmJob> {
    let (x, y, z) = center;
    let mut jobs = Vec::new();
    for (sx, sy, sz) in plot_soil(center).chain([center]) {
        let above = view.block(sx, sy + 1, sz);
        // Only ground: a chest or a torch someone put there isn't a bump to shave.
        if is_tillable(above) {
            jobs.push(FarmJob::Shave((sx, sy + 1, sz)));
        } else if (sx, sz) != (x, z) && is_open(view.block(sx, sy, sz)) {
            jobs.push(FarmJob::FillIn((sx, sy, sz)));
        }
    }
    let level = jobs.is_empty();
    let watered = is_watered(view, center);
    if level && !watered {
        let solid = |p: Pos| is_support(view.block(p.0, p.1, p.2));
        if !is_open(view.block(x, y, z)) {
            jobs.push(FarmJob::DigHole(center));
        } else if [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, -1, 0)]
            .into_iter()
            .all(|(dx, dy, dz)| solid((x + dx, y + dy, z + dz)))
        {
            jobs.push(FarmJob::PlaceWater(center));
        }
    }
    jobs.extend(
        plot_soil(center)
            .filter(|s| watered || (s.0 - x).abs().max((s.2 - z).abs()) > 1)
            .filter_map(|s| farm_need(view, s)),
    );
    jobs
}

/// Whether farmland at `soil` stays wet: the server looks for water up to four blocks away
/// across, level with the farmland or one above it.
pub(super) fn is_hydrated(view: &WorldView, soil: Pos) -> bool {
    (-PLOT_REACH..=PLOT_REACH).any(|dx| {
        (-PLOT_REACH..=PLOT_REACH).any(|dz| (0..=1).any(|dy| is_water(view.block(soil.0 + dx, soil.1 + dy, soil.2 + dz))))
    })
}

/// Whether water taken from `p` flows back: two still neighbours, over something solid or
/// more still water.
fn refills(view: &WorldView, (x, y, z): Pos) -> bool {
    let source = |x, y, z| is_water_source(view.block(x, y, z));
    let sides = [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().filter(|(dx, dz)| source(x + dx, y, z + dz)).count();
    source(x, y, z) && sides >= 2 && (is_support(view.block(x, y - 1, z)) || source(x, y - 1, z))
}

/// The ground round town, looked up once a column.
struct Survey<'a> {
    view: &'a WorldView<'a>,
    center_y: i32,
    heights: HashMap<(i32, i32), Option<i32>>,
    /// Columns on or near what the town has built or dug, but for the plots' own fences.
    taken: HashSet<(i32, i32)>,
    chests: HashSet<(i32, i32)>,
}

impl<'a> Survey<'a> {
    fn new(state: &ColonyState, view: &'a WorldView<'a>, center_y: i32) -> Self {
        let mut taken = HashSet::new();
        let mut take = |min: (i32, i32), max: (i32, i32)| {
            taken.extend((min.0..=max.0).flat_map(|x| (min.1..=max.1).map(move |z| (x, z))));
        };
        let around = |(x, z): (i32, i32), size: i32, gap: i32| ((x - gap, z - gap), (x + size - 1 + gap, z + size - 1 + gap));
        if let Some(square) = state.square {
            let (min, max) = around((square.origin.0, square.origin.2), HOUSE_SIZE, FARM_GAP);
            take(min, max);
        }
        for plot in state.plots.iter().filter(|p| p.kind != Building::FarmFence) {
            let (min, max) = around((plot.origin.0, plot.origin.2), plot.style.size(), FARM_GAP);
            take(min, max);
        }
        let quarry: HashSet<(i32, i32)> = state.quarry.iter().flat_map(|q| &q.steps).map(|p| (p.0, p.2)).collect();
        for &column in quarry.iter().chain(&state.old_quarries) {
            let (min, max) = around(column, 1, 1);
            take(min, max);
        }
        // The starter field with its fence, and a path outside it.
        if let Some((min, max)) = state.farm.as_ref().and_then(|f| bounds(&f.soil)) {
            take((min.0 - 2, min.1 - 2), (max.0 + 2, max.1 + 2));
        }
        let chests = state.depot_sites.iter().chain(state.depots.keys()).map(|d| (d.0, d.2)).collect();
        Self { view, center_y, heights: HashMap::new(), taken, chests }
    }

    fn height(&mut self, x: i32, z: i32) -> Option<i32> {
        let (view, center_y) = (self.view, self.center_y);
        *self.heights.entry((x, z)).or_insert_with(|| ground(view, x, z, center_y))
    }

    /// The plot that would fit round column `(x, z)`, by its middle, and how many blocks need
    /// moving to level it. `None` if the ground is taken, wooded, wet, not soil, or too rough.
    fn plot(&mut self, state: &ColonyState, x: i32, z: i32, others: &[Pos]) -> Option<(Pos, u32)> {
        let ring = PLOT_REACH + 1;
        if others.iter().any(|c| (c.0 - x).abs().max((c.2 - z).abs()) < PLOT_PITCH)
            || state.protects((x - ring, z - ring), (x + ring, z + ring))
        {
            return None;
        }
        let mut heights = Vec::with_capacity(PLOT_CROPS + 1);
        for cx in x - ring..=x + ring {
            for cz in z - ring..=z + ring {
                if self.taken.contains(&(cx, cz)) {
                    return None;
                }
                if (cx - x).abs() < ring && (cz - z).abs() < ring {
                    if self.chests.contains(&(cx, cz)) {
                        return None;
                    }
                    heights.push(((cx, cz), self.height(cx, cz)?));
                }
            }
        }
        // The height most of it is at already.
        let mut counts: HashMap<i32, u32> = HashMap::new();
        for &(_, h) in &heights {
            *counts.entry(h).or_insert(0) += 1;
        }
        let (&level, _) = counts.iter().max_by_key(|&(&h, &n)| (n, std::cmp::Reverse(h)))?;
        let mut moved = 0;
        for ((cx, cz), h) in heights {
            let block = |y: i32| self.view.block(cx, y, cz);
            let fits = match h - level {
                0 => is_tillable(block(level)),
                1 => is_tillable(block(level + 1)) && is_tillable(block(level)),
                -1 => true,
                _ => false,
            };
            if !fits || !is_open(block(level + 2)) || !is_open(block(level + 3)) {
                return None;
            }
            moved += u32::from(h != level && (cx, cz) != (x, z) || h > level);
        }
        (moved <= MAX_MOVED && is_support(self.view.block(x, level - 1, z))).then_some(((x, level, z), moved))
    }
}

/// How far the town's buildings reach from its square, counting two rings of sites as built
/// however young the town is.
pub(super) fn town_reach(state: &ColonyState, table: Pos) -> i32 {
    state
        .plots
        .iter()
        .filter(|p| p.kind != Building::FarmFence)
        .map(|p| {
            let half = p.style.size() / 2;
            (p.origin.0 + half - table.0).abs().max((p.origin.2 + half - table.2).abs()) + half
        })
        .max()
        .unwrap_or(0)
        .max(2 * SITE_SPACING)
}

/// Where the next plot goes: beside the ones there are, on the flattest ground; else, and for
/// the first, at the edge of town where there's the most room for more. With it, the places
/// round it that would take a plot too.
fn next_plot(state: &ColonyState, view: &WorldView, table: Pos) -> Option<(Pos, Vec<Pos>)> {
    let none = Vec::new();
    let plots = state.farm.as_ref().map_or(&none, |f| &f.plots);
    let mut survey = Survey::new(state, view, table.1 - 1);
    let distance = |p: Pos| (p.0 - table.0).abs().max((p.2 - table.2).abs());
    let beside = |c: Pos| [(1, 0), (-1, 0), (0, 1), (0, -1)].map(|(dx, dz)| (c.0 + dx * PLOT_PITCH, c.2 + dz * PLOT_PITCH));
    let next = plots
        .iter()
        .flat_map(|&c| beside(c))
        .filter_map(|(x, z)| survey.plot(state, x, z, plots))
        .min_by_key(|&(p, moved)| (moved, distance(p), p));
    let around = |survey: &mut Survey, c: Pos| -> Vec<Pos> {
        let mut with = plots.clone();
        with.push(c);
        (-1..=1)
            .flat_map(|i| (-1..=1).map(move |j| (i, j)))
            .filter(|&d| d != (0, 0))
            .filter_map(|(i, j)| survey.plot(state, c.0 + i * PLOT_PITCH, c.2 + j * PLOT_PITCH, &with))
            .map(|(p, _)| p)
            .collect()
    };
    if let Some((site, _)) = next {
        let room = around(&mut survey, site);
        return Some((site, room));
    }
    let near = town_reach(state, table) + FARM_GAP + PLOT_REACH + 2;
    let far = near + GRID_SEARCH;
    let mut sites: Vec<(Pos, u32)> = (-far..=far)
        .step_by(4)
        .flat_map(|dx| (-far..=far).step_by(4).map(move |dz| (dx, dz)))
        .filter(|(dx, dz)| dx.abs().max(dz.abs()) >= near)
        .filter_map(|(dx, dz)| survey.plot(state, table.0 + dx, table.2 + dz, plots))
        .collect();
    // Room to grow takes longer to work out, so only for the flattest and nearest.
    let cost = |&(site, moved): &(Pos, u32)| moved as i32 * 2 + distance(site) / 2;
    sites.sort_by_key(|s| (cost(s), s.0));
    sites
        .into_iter()
        .take(SITES_COMPARED)
        .map(|s| (around(&mut survey, s.0), s))
        .max_by_key(|(room, s)| (room.len() as i32 * 4 - cost(s), std::cmp::Reverse(s.0)))
        .map(|(room, (site, _))| (site, room))
}

/// Looks for water to fill buckets from, nearest the farm first: where the pool fills up
/// again, or failing that, still water the starter field doesn't live on.
fn find_water(state: &ColonyState, view: &WorldView, from: Pos) -> Option<Pos> {
    let farm = state.farm.as_ref();
    let usable = |p: Pos| {
        let (x, y, z) = p;
        is_water_source(view.block(x, y, z))
            && is_open(view.block(x, y + 1, z))
            && !is_water(view.block(x, y + 1, z))
            && !state.protects((x, z), (x, z))
            && !farm.is_some_and(|f| f.resting(p) || f.plots.iter().any(|c| (c.0, c.2) == (x, z)))
            && [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
                let bank = (x + dx, y + 1, z + dz);
                can_stand(view, bank) && !is_water(view.block(bank.0, bank.1, bank.2))
            })
    };
    let starter_lives_on = |p: Pos| {
        farm.is_some_and(|f| f.soil.iter().any(|s| (s.0 - p.0).abs().max((s.2 - p.2).abs()) <= PLOT_REACH))
    };
    let mut spare = None;
    for r in 0..=WATER_SEARCH {
        for a in -r..=r {
            // The four sides of the square ring, each corner once.
            let ring = [(a, -r), (a, r), (-r, a), (r, a)];
            for (dx, dz) in ring.into_iter().take(if r == 0 { 1 } else if a.abs() == r { 2 } else { 4 }) {
                let (x, z) = (from.0 + dx, from.2 + dz);
                if !view.is_chunk_loaded(x, z) {
                    continue;
                }
                for y in (from.1 - TOWN_HEIGHT_RANGE..=from.1 + TOWN_HEIGHT_RANGE).rev() {
                    let p = (x, y, z);
                    if !is_water_source(view.block(x, y, z)) || !usable(p) {
                        continue;
                    }
                    if refills(view, p) {
                        return Some(p);
                    }
                    if spare.is_none() && !starter_lives_on(p) {
                        spare = Some(p);
                    }
                }
            }
        }
    }
    spare
}

/// Grows the starter field along its shore: the nearest blocks to it that would do for soil,
/// level with it and wet.
fn extend_starter(state: &ColonyState, view: &WorldView) -> Vec<Pos> {
    let Some(farm) = &state.farm else {
        return Vec::new();
    };
    let usable = |p: Pos| {
        let (x, y, z) = p;
        let above = view.block(x, y + 1, z);
        is_tillable(view.block(x, y, z))
            // The old fence stands on the next soil out: it comes down when the field grows.
            && (is_clear_cover(above) || is_fence(above))
            && is_open(view.block(x, y + 2, z))
            && is_open(view.block(x, y + 3, z))
            && !state.is_built_on(x, z, 1)
            && !farm.reserves(x, z, 1)
            && !on_plots(&farm.plots, x, z, 2)
            && !state.depot_sites.iter().chain(state.depots.keys()).any(|d| (d.0, d.2) == (x, z))
            && !state.protects((x, z), (x, z))
            && is_hydrated(view, p)
    };
    // The fence is a rectangle round all of the soil, so that is what must stay clear of the
    // town, not just the new soil. A field that is close to it already keeps a path at least.
    let gap = if has_clear_yard(state, &farm.soil, FARM_GAP) { FARM_GAP } else { 1 };
    let mut soil = farm.soil.clone();
    let mut fits = |p: Pos| {
        soil.push(p);
        let fits = has_clear_yard(state, &soil, gap);
        if !fits {
            soil.pop();
        }
        fits
    };
    let mut seen: HashSet<Pos> = farm.soil.iter().copied().collect();
    let mut queue: VecDeque<Pos> = farm.soil.iter().copied().collect();
    let mut added = Vec::new();
    while let Some((x, y, z)) = queue.pop_front() {
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)] {
            let p = (x + dx, y, z + dz);
            if seen.insert(p) && usable(p) && fits(p) {
                added.push(p);
                queue.push_back(p);
                if added.len() == STARTER_STEP {
                    return added;
                }
            }
        }
    }
    added
}

/// What the chronicle writes down of some blocks.
fn listed(blocks: &[Pos]) -> Vec<[i32; 3]> {
    blocks.iter().map(|p| [p.0, p.1, p.2]).collect()
}

/// A plan cycle's farm planning: finds water, grows the farm if it's time, and keeps its fence
/// in step with it.
pub(super) fn tend(state: &mut ColonyState, view: &WorldView) {
    state.peak_bots = state.peak_bots.max(state.bots.len());
    if !state.resume_plots.is_empty() && state.resume_farm.is_none() {
        // The grid an earlier run laid out.
        let plots = std::mem::take(&mut state.resume_plots);
        let room = std::mem::take(&mut state.resume_room);
        let farm = state.farm.get_or_insert_with(|| Farm::new(Vec::new()));
        farm.plots = plots;
        farm.room = room;
        farm.fence_stale = true;
    }
    if let Some(farm) = &mut state.farm {
        farm.claims.expire();
    }
    look_for_water(state, view);
    grow(state, view);
    fence(state, view);
}

/// Keeps a place to fill buckets in mind while the farm has a use for one.
fn look_for_water(state: &mut ColonyState, view: &WorldView) {
    let Some(from) = state.farm.as_ref().and_then(Farm::middle) else {
        return;
    };
    let Some(farm) = &state.farm else { return };
    let needed = farm.plots.len() < plots_wanted(state.peak_bots) || farm.plots.iter().any(|&c| !is_watered(view, c));
    let good = |p: Pos| is_water_source(view.block(p.0, p.1, p.2)) && !farm.resting(p);
    if !needed || farm.water.is_some_and(|p| good(p) || !view.is_chunk_loaded(p.0, p.2)) {
        return;
    }
    if farm.water.is_none() && farm.water_searched.is_some_and(|at| at.elapsed() < SEARCH_PAUSE) {
        return;
    }
    let found = find_water(state, view, from);
    if found.is_none() {
        log::debug!("No water to fill a bucket from within {WATER_SEARCH} blocks of the farm; staying with the field there is");
    }
    let farm = state.farm.as_mut().unwrap();
    farm.water = found;
    farm.water_searched = Some(Instant::now());
}

/// Adds a step to the farm if the town has outgrown it and what's there is planted: a plot of
/// the grid once there's a bucket and water to fill it, until then more of the shore.
fn grow(state: &mut ColonyState, view: &WorldView) {
    let Some(table) = state.square.map(|s| s.table) else {
        return;
    };
    let Some(farm) = &state.farm else { return };
    let wanted = plots_wanted(state.peak_bots);
    let outgrown = farm.plots.len() < wanted;
    if !outgrown || !farm.planted(view) {
        return;
    }
    let bucket = state.held(Material::Bucket) + state.held(Material::WaterBucket) > 0;
    if bucket && farm.water.is_some() && farm.site_searched.is_none_or(|at| at.elapsed() >= SEARCH_PAUSE) {
        match next_plot(state, view, table) {
            Some((site, room)) => {
                add_plot(state, view, table, site, room);
                return;
            }
            None => {
                log::debug!("No level ground for another plot near town; growing the starter field instead");
                state.farm.as_mut().unwrap().site_searched = Some(Instant::now());
            }
        }
    }
    let farm = state.farm.as_ref().unwrap();
    if farm.soil.is_empty() || farm.all_soil().count() >= wanted * PLOT_CROPS {
        return;
    }
    let added = extend_starter(state, view);
    if added.is_empty() {
        return;
    }
    let farm = state.farm.as_mut().unwrap();
    farm.soil.extend(added);
    farm.fence_stale = true;
    chronicle::event_with(
        "farm_grown",
        format!("The field by the water grows to {} blocks of soil", farm.soil.len()),
        farm.soil.first().copied(),
        serde_json::json!({"soil": listed(&farm.soil)}),
    );
}

fn add_plot(state: &mut ColonyState, view: &WorldView, table: Pos, site: Pos, room: Vec<Pos>) {
    let farm = state.farm.as_mut().unwrap();
    let first = farm.plots.is_empty();
    farm.plots.push(site);
    // What was kept free before still is, but for where the new plot went.
    for p in room {
        if !farm.room.contains(&p) {
            farm.room.push(p);
        }
    }
    let plots = &farm.plots;
    farm.room.retain(|r| plots.iter().all(|c| (c.0 - r.0).abs().max((c.2 - r.2).abs()) >= PLOT_PITCH));
    farm.fence_stale = true;
    chronicle::event_with(
        "farm_plot",
        format!("Laying out farm plot #{} at {} {} {}: 9x9 round a block of water", farm.plots.len(), site.0, site.1, site.2),
        Some(site),
        serde_json::json!({"room": listed(&farm.room)}),
    );
    if first {
        // A drop-off chest in the fence line, on the side facing town, clear of its gate.
        let mut line: Vec<(i32, i32)> = fence_line(site).collect();
        line.sort_by_key(|&(x, z)| ((x - table.0).pow(2) + (z - table.2).pow(2), x, z));
        let chest = line
            .into_iter()
            .filter(|&(x, z)| (2..PLOT_REACH).contains(&(x - site.0).abs().min((z - site.2).abs())))
            .find_map(|(x, z)| depot_site(view, state, x, z, site.1, table.1));
        if let Some(chest) = chest {
            state.depot_sites.push(chest);
        }
    }
}

/// The columns of the fence line round the plot at `center`.
fn fence_line((x, _, z): Pos) -> impl Iterator<Item = (i32, i32)> {
    let r = PLOT_REACH + 1;
    (-r..=r)
        .flat_map(move |dx| (-r..=r).map(move |dz| (dx, dz)))
        .filter(move |(dx, dz)| dx.abs().max(dz.abs()) == r)
        .map(move |(dx, dz)| (x + dx, z + dz))
}

/// Where a fence or a bot stands in a column near soil at height `y`: on the ground, taking no
/// notice of a fence that's already there. Not in water.
fn footing(view: &WorldView, x: i32, z: i32, low: i32, high: i32) -> Option<i32> {
    (low..=high)
        .rev()
        .find(|&y| {
            let ground = view.block(x, y - 1, z);
            let here = view.block(x, y, z);
            (is_open(here) || is_fence(here)) && is_support(ground) && !is_fence(ground)
        })
        .filter(|&y| !is_water(view.block(x, y, z)))
}

/// Every fence block the farm should have: a ring round the starter field, and the lines
/// between and round the plots. Each has a way in: the field a gate facing the square, each
/// plot a gap to every neighbour level with it and a gate on the outside.
fn fence_posts(state: &ColonyState, view: &WorldView, table: Pos) -> Vec<Pos> {
    let Some(farm) = &state.farm else {
        return Vec::new();
    };
    let is_chest = |x: i32, z: i32| state.depot_sites.iter().chain(state.depots.keys()).any(|d| (d.0, d.2) == (x, z));
    let walkable = |x: i32, z: i32, foot: i32| !is_chest(x, z) && is_open_above(view, (x, foot, z));
    let mut posts: Vec<Pos> = Vec::new();
    if let Some((min, max)) = bounds(&farm.soil) {
        let low = farm.soil.iter().map(|s| s.1).min().unwrap_or(0);
        let high = farm.soil.iter().map(|s| s.1).max().unwrap_or(0);
        let gap = facing((min.0 + max.0) / 2, (min.1 + max.1) / 2, table);
        let foot = |x: i32, z: i32| footing(view, x, z, low - 1, high + 1);
        let ring = schematic::fence_ring(min, max, gap);
        // The gate goes where a bot can walk through it: the middle of the side facing the
        // square, or the walkable cell of that side nearest it.
        let (x0, z0, x1, z1) = (min.0 - 1, min.1 - 1, max.0 + 1, max.1 + 1);
        let side: Vec<(i32, i32)> = match gap {
            Facing::North => (x0 + 1..x1).map(|x| (x, z0)).collect(),
            Facing::South => (x0 + 1..x1).map(|x| (x, z1)).collect(),
            Facing::West => (z0 + 1..z1).map(|z| (x0, z)).collect(),
            Facing::East => (z0 + 1..z1).map(|z| (x1, z)).collect(),
        };
        let middle = side.iter().copied().find(|c| !ring.contains(c));
        let gate = side
            .iter()
            .copied()
            .filter(|&(x, z)| foot(x, z).is_some_and(|y| walkable(x, z, y)))
            .min_by_key(|&(x, z)| middle.map_or(0, |m| (x - m.0).abs() + (z - m.1).abs()))
            .or(middle);
        posts.extend(
            ring.into_iter()
                .chain(middle)
                .filter(|&c| Some(c) != gate)
                .filter_map(|(x, z)| Some((x, foot(x, z)?, z))),
        );
    }

    let mut line: Vec<Pos> = Vec::new();
    let mut open: HashSet<(i32, i32)> = HashSet::new();
    for &center in &farm.plots {
        let (x, y, z) = center;
        for (cx, cz) in fence_line(center) {
            if !line.iter().any(|p| (p.0, p.2) == (cx, cz))
                && let Some(foot) = footing(view, cx, cz, y - 1, y + 3)
            {
                line.push((cx, foot, cz));
            }
        }
        // The way through each side: across the fence line and onto the ground beyond, never
        // more than a block up or down at a time.
        let way = |(dx, dz): (i32, i32), along: i32| -> Option<(i32, i32)> {
            let at = |d: i32| (x + dx * d + dz * along, z + dz * d + dx * along);
            let (gate, beyond) = (at(PLOT_REACH + 1), at(PLOT_REACH + 2));
            let through = footing(view, gate.0, gate.1, y, y + 2)?;
            let on = footing(view, beyond.0, beyond.1, through - 1, through + 1)?;
            (walkable(gate.0, gate.1, through) && walkable(beyond.0, beyond.1, on)).then_some(gate)
        };
        // Nearest the middle of the side first.
        let gate = |side: (i32, i32)| [0, 1, -1, 2, -2, 3, -3, 4, -4].into_iter().find_map(|along| way(side, along));
        let mut sides = [(1, 0), (-1, 0), (0, 1), (0, -1)];
        sides.sort_by_key(|(dx, dz)| (x + dx * PLOT_PITCH - table.0).pow(2) + (z + dz * PLOT_PITCH - table.2).pow(2));
        let (shared, outer): (Vec<_>, Vec<_>) = sides
            .into_iter()
            .partition(|(dx, dz)| farm.plots.iter().any(|c| (c.0, c.2) == (x + dx * PLOT_PITCH, z + dz * PLOT_PITCH)));
        open.extend(shared.into_iter().filter_map(gate));
        open.extend(outer.into_iter().find_map(gate));
    }
    posts.extend(line.into_iter().filter(|p| !open.contains(&(p.0, p.2))));
    // Nor over a drop-off chest's site, which the crafter may not have filled yet, nor on soil,
    // nor in or against a building: earlier versions let the two overlap.
    posts.retain(|p| {
        !is_chest(p.0, p.2) && !farm.covers(p.0, p.2, 0) && !state.has_building_near((p.0, p.2), (p.0, p.2), 1)
    });
    posts.sort_unstable();
    posts.dedup();
    posts
}

fn is_open_above(view: &WorldView, (x, y, z): Pos) -> bool {
    is_open(view.block(x, y + 1, z))
}

/// The side of a place that faces `target`.
fn facing(x: i32, z: i32, target: Pos) -> Facing {
    let (dx, dz) = (target.0 - x, target.2 - z);
    if dx.abs() >= dz.abs() {
        if dx > 0 { Facing::East } else { Facing::West }
    } else if dz > 0 {
        Facing::South
    } else {
        Facing::North
    }
}

/// Keeps the farm's one fence in step with the farm. When the farm has grown its posts are
/// planned afresh, and any post standing where none should be (the old ring, now in the middle
/// of the field, or one a builder set just as the plan changed) is taken down.
fn fence(state: &mut ColonyState, view: &WorldView) {
    let existing = state.plots.iter().position(|p| p.kind == Building::FarmFence);
    let house_done = state.plots.iter().any(|p| p.kind == Building::House && p.finished);
    let (Some(farm), Some(square)) = (&state.farm, state.square) else {
        return;
    };
    if existing.is_none() && !house_done {
        return;
    }
    // The rectangles the farm's fences stand in, with their heights.
    let mut areas: Vec<(Pos, Pos)> = farm
        .plots
        .iter()
        .map(|&(x, y, z)| ((x - PLOT_REACH - 1, y, z - PLOT_REACH - 1), (x + PLOT_REACH + 1, y + 3, z + PLOT_REACH + 1)))
        .collect();
    if let Some((min, max)) = bounds(&farm.soil) {
        let (low, high) = farm.soil.iter().fold((i32::MAX, i32::MIN), |(l, h), s| (l.min(s.1), h.max(s.1)));
        areas.push(((min.0 - 1, low, min.1 - 1), (max.0 + 1, high + 2, max.1 + 1)));
    }
    if !areas.iter().all(|(a, b)| {
        [(a.0, a.2), (a.0, b.2), (b.0, a.2), (b.0, b.2)].into_iter().all(|(x, z)| view.is_chunk_loaded(x, z))
    }) {
        return;
    }
    let place = |pos: Pos| Step { pos, kind: StepKind::Place(Material::Fence, None) };
    let mut steps: Vec<Step> = match existing {
        Some(i) if !farm.fence_stale => state.plots[i].steps.iter().filter(|s| s.kind != StepKind::Clear).copied().collect(),
        _ => fence_posts(state, view, square.table).into_iter().map(place).collect(),
    };
    if steps.is_empty() {
        return;
    }
    let wanted: HashSet<Pos> = steps.iter().map(|s| s.pos).collect();
    let mut stray: HashSet<Pos> = HashSet::new();
    for (a, b) in areas {
        for x in a.0..=b.0 {
            for z in a.2..=b.2 {
                for y in a.1..=b.1 {
                    if is_fence(view.block(x, y, z)) && !wanted.contains(&(x, y, z)) {
                        stray.insert((x, y, z));
                    }
                }
            }
        }
    }
    let stale = farm.fence_stale;
    let origin = steps.iter().fold(steps[0].pos, |m, s| (m.0.min(s.pos.0), m.1.min(s.pos.1), m.2.min(s.pos.2)));
    let posts = steps.len();
    let mut stray: Vec<Pos> = stray.into_iter().collect();
    stray.sort_unstable();
    steps.extend(stray.iter().map(|&pos| Step { pos, kind: StepKind::Clear }));
    let to_do = steps.iter().any(|s| !s.is_done(view));
    if stale && to_do {
        chronicle::event(
            "farm_fenced",
            format!("Planning the farm's fence: {posts} posts, {} old ones to take down", stray.len()),
            Some(origin),
        );
    }
    match existing {
        Some(i) => {
            let plot = &mut state.plots[i];
            plot.origin = origin;
            plot.steps = steps;
            // Knocked-over posts are left be, as with any building, unless the plan changed.
            plot.finished = if stale { !to_do } else { plot.finished && stray.is_empty() };
        }
        None if to_do => state.plots.push(Plot {
            number: state.plots.iter().map(|p| p.number).max().unwrap_or(0) + 1,
            kind: Building::FarmFence,
            style: Style::Grid,
            origin,
            steps,
            scaffold: Vec::new(),
            claims: Claims::default(),
            finished: false,
            resume: None,
        }),
        None => {}
    }
    state.farm.as_mut().unwrap().fence_stale = false;
}

/// How many buckets the farm has a use for: one a farmer, while there are plots to water or
/// still to come.
pub(super) fn buckets_wanted(state: &ColonyState) -> u32 {
    let farmers = state.role_count(Role::Farmer) as u32;
    match &state.farm {
        Some(farm) if farm.water.is_some() || !farm.plots.is_empty() => farmers,
        _ => 0,
    }
}

/// What the farm asks of the board, and what else it's short of.
#[derive(Default)]
pub(super) struct FarmPosts {
    pub jobs: Vec<Posting>,
    pub hoe: bool,
}

/// The farm's jobs: water and levelling first, then harvest, planting and tilling. Soil is
/// only tilled once there are seeds to plant in it, so seeds are gathered (from grass) until
/// there are enough for every bare block, and no more: a full field replants from its harvest.
pub(super) fn post(state: &mut ColonyState, view: &WorldView, hoe_around: bool) -> FarmPosts {
    let mut out = FarmPosts::default();
    let seeds = state.stock(Material::Seeds) + carried(state, "wheat_seeds");
    let dirt: u32 = state
        .bots
        .values()
        .filter(|b| b.role == Role::Farmer)
        .flat_map(|b| &b.carrying)
        .filter(|(name, _)| *name == "dirt")
        .map(|&(_, n)| n)
        .sum();
    let (empty, full) = (state.held(Material::Bucket), state.held(Material::WaterBucket));
    let hungry = short_of_food(state);
    let Some(farm) = &mut state.farm else {
        state.dirt_wanted = false;
        return out;
    };
    farm.harvest = true;
    let mut work = farm.work(view);
    let count = |work: &[FarmJob], f: fn(&FarmJob) -> bool| work.iter().filter(|j| f(j)).count();
    let bare = count(&work, |j| matches!(j, FarmJob::Till(_) | FarmJob::Plant(_)));
    // Enough put by: ripe wheat keeps where it stands. New soil still gets its seeds from it.
    farm.harvest = hungry || (seeds as usize) < bare;
    if !farm.harvest {
        work.retain(|j| !matches!(j, FarmJob::Harvest(_)));
    }
    let holes = count(&work, |j| matches!(j, FarmJob::PlaceWater(_)));
    let dips = count(&work, |j| matches!(j, FarmJob::FillIn(_)));
    let bumps = count(&work, |j| matches!(j, FarmJob::Shave(_)));
    if holes > full as usize
        && let Some(source) = farm.water
    {
        work.push(FarmJob::FillBucket(source));
    }
    out.hoe = !hoe_around && work.iter().any(|j| matches!(j, FarmJob::Till(_)));
    if (seeds as usize) < bare
        && let Some(middle) = farm.middle()
    {
        out.jobs.push((JobKind::GatherSeeds, middle, 3, None, None));
    }
    let farm = state.farm.as_ref().unwrap();
    state.dirt_wanted = dips > 0;
    // The bumps' dirt fills the dips; when that's not enough, some is dug near by.
    if dips > dirt as usize
        && bumps == 0
        && let Some(pit) = find_dirt(state, view)
    {
        work.push(FarmJob::DigDirt(pit));
    }
    work.sort_by_key(|&j| (farm.claims.owner(j.soil()).is_none(), farm.resting(j.soil()), j.urgency()));
    work.truncate(FARM_JOBS);
    for job in work {
        let blocked = match job {
            FarmJob::Plant(_) | FarmJob::Till(_) if seeds == 0 => {
                Some("no seeds to plant: none in the stockpile or pockets; gathering them from grass".to_string())
            }
            FarmJob::Till(_) => (!hoe_around).then(|| "needs a hoe: none in the stockpile".to_string()),
            FarmJob::FillIn(_) => (dirt == 0).then(|| "needs dirt: no farmer carries any; digging some".to_string()),
            FarmJob::FillBucket(_) => (empty == 0).then(|| "needs a bucket: none in the stockpile; a craft job is posted".to_string()),
            FarmJob::PlaceWater(_) => (full == 0).then(|| "waiting for a full bucket".to_string()),
            _ => None,
        };
        out.jobs.push((JobKind::Farm(job), job.soil(), job.urgency(), blocked, farm.claims.owner(job.soil())));
    }
    out
}

/// Ground to dig for the dirt a plot's dips need, near the newest plot but off it and off
/// everything else in town. Never lower than what's round it, so no pit gets deeper.
fn find_dirt(state: &ColonyState, view: &WorldView) -> Option<Pos> {
    let farm = state.farm.as_ref()?;
    let center = *farm.plots.last()?;
    let top = |x: i32, z: i32| ground(view, x, z, center.1);
    for r in PLOT_REACH + 3..=PLOT_REACH + 20 {
        for a in -r..=r {
            for (dx, dz) in [(a, -r), (a, r), (-r, a), (r, a)] {
                let (x, z) = (center.0 + dx, center.2 + dz);
                let Some(y) = top(x, z) else { continue };
                if is_tillable(view.block(x, y, z))
                    && is_clear_cover(view.block(x, y + 1, z))
                    && [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().all(|(ox, oz)| top(x + ox, z + oz).is_some_and(|n| n <= y))
                    && !farm.resting((x, y, z))
                    && !farm.reserves(x, z, 1)
                    && !state.is_taken(x, z, 1)
                    && !state.protects((x, z), (x, z))
                {
                    return Some((x, y, z));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests;
