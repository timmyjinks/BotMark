//! The colony's job board, RimWorld style. Each plan cycle the colony posts the concrete jobs
//! the town needs right now (fell this tree, dig that block, craft twelve stairs, empty that
//! drop-off chest), and bots take them. A bot's role decides which kinds of work it looks at
//! first: a crafter takes craft jobs, then hauls, then fells trees; a builder builds, then
//! crafts what it's waiting for, and so on. So when a role's own work runs dry or is stuck,
//! its bots cover for the others instead of standing about.
//!
//! One bot holds a job at a time. A job that fails rests a while before it is offered again,
//! longer each time, and after too many failures it is left alone (and shown as failed) rather
//! than retried forever. Jobs that can't be done yet say why, so the control panel shows what
//! the town is waiting for.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::colony::{BuildJob, FarmJob, Role, StepKind};
use crate::pathfind::Pos;
use crate::recipes::{Material, Ore};

/// A claim on a board-only job (crafting, hauling, stations) lapses unless renewed this often.
/// World jobs (trees, quarry, plots, farm) keep the colony's own claims and their timeout.
const RESERVATION: Duration = Duration::from_secs(60);
/// After this many failures in a row a job is left alone.
pub const MAX_FAILURES: u32 = 5;
/// Failures are forgotten this long after the last one, in case the world changed meanwhile.
const FORGIVE: Duration = Duration::from_secs(600);
/// A bot looks at no more than this many jobs when choosing, nearest and most urgent first.
const CANDIDATES: usize = 16;

/// A kind of work. Roles rank these; jobs belong to one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum WorkType {
    Construct,
    Craft,
    Mine,
    Farm,
    Chop,
    Haul,
}

impl WorkType {
    /// Also the order work of equal priority is taken in.
    pub const ALL: [Self; 6] = [Self::Construct, Self::Craft, Self::Mine, Self::Farm, Self::Chop, Self::Haul];

    pub fn name(self) -> &'static str {
        match self {
            Self::Construct => "construct",
            Self::Craft => "craft",
            Self::Mine => "mine",
            Self::Farm => "farm",
            Self::Chop => "chop",
            Self::Haul => "haul",
        }
    }

    fn order(self) -> usize {
        Self::ALL.iter().position(|w| *w == self).unwrap_or(0)
    }
}

/// How a role ranks a kind of work: 1 first, 4 last, `None` never. One table per role, to tune
/// here. Everyone hauls at 3, so full drop-off chests always get emptied, and most roles fell
/// trees as a last resort, since wood is what the town runs on.
pub fn priority(role: Role, work: WorkType) -> Option<u8> {
    use WorkType::*;
    let table: &[(WorkType, u8)] = match role {
        Role::Lumberjack => &[(Chop, 1), (Haul, 3), (Craft, 4), (Construct, 4)],
        Role::Miner => &[(Mine, 1), (Haul, 3), (Chop, 4)],
        Role::Farmer => &[(Farm, 1), (Haul, 3), (Chop, 4)],
        Role::Crafter => &[(Craft, 1), (Haul, 3), (Chop, 4)],
        // A builder waiting for stairs makes them itself when nobody else does.
        Role::Builder => &[(Construct, 1), (Craft, 3), (Haul, 3), (Mine, 4), (Chop, 4)],
        Role::Hauler => &[(Haul, 1), (Construct, 4), (Chop, 4)],
    };
    table.iter().find(|(w, _)| *w == work).map(|&(_, p)| p)
}

/// The work a role is for, whose tools its bots carry and ask for.
pub fn primary(role: Role) -> WorkType {
    match role {
        Role::Lumberjack => WorkType::Chop,
        Role::Miner => WorkType::Mine,
        Role::Farmer => WorkType::Farm,
        Role::Crafter => WorkType::Craft,
        Role::Builder => WorkType::Construct,
        Role::Hauler => WorkType::Haul,
    }
}

/// How a bot ranks a job: its role's priority for the work, the work's place in the column
/// order, blocked or not, urgency, distance. Lower is better.
type Rank = (u8, usize, bool, u8, i64);

/// One concrete thing to do.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum JobKind {
    /// Fell the tree with its trunk at this block.
    Chop(Pos),
    /// Dig this block of the quarry.
    Mine(Pos),
    /// Till, plant or harvest a block of the farm, or level and water a new plot of it.
    Farm(FarmJob),
    /// Break grass near the field for seeds.
    GatherSeeds,
    /// Place or clear one block of a building.
    Build(BuildJob),
    /// Empty this drop-off chest into the stockpile.
    Haul(Pos),
    /// Make this many of a material for the stockpile.
    Craft(Material, u32),
    /// Put down a crafting table, chest or furnace here, at the square or a worksite.
    Station(Pos, Material),
    /// Mine this ore, which shows in or near a quarry tunnel.
    MineOre(Pos, Ore),
    /// Make this many of a material in the furnace, for the stockpile.
    Smelt(Material, u32),
    /// Put a torch here: in a quarry tunnel (mine work) or by a house door (construction).
    Torch(Pos, WorkType),
}

/// What identifies a job across plan cycles: its kind and place, not its details (such as how
/// many stairs are still wanted).
pub type JobKey = (u8, Pos, u32);

impl JobKind {
    pub fn key(&self) -> JobKey {
        const NOWHERE: Pos = (0, 0, 0);
        match *self {
            Self::Chop(p) => (0, p, 0),
            Self::Mine(p) => (1, p, 0),
            Self::Farm(job) => (2, job.soil(), 0),
            Self::GatherSeeds => (3, NOWHERE, 0),
            Self::Build(job) => (4, job.step.pos, job.plot),
            Self::Haul(p) => (5, p, 0),
            Self::Craft(m, _) => (6, NOWHERE, m as u32),
            Self::Station(p, m) => (7, p, m as u32),
            Self::MineOre(p, _) => (8, p, 0),
            Self::Smelt(m, _) => (9, NOWHERE, m as u32),
            Self::Torch(p, _) => (10, p, 0),
        }
    }

    pub fn work(&self) -> WorkType {
        match self {
            Self::Chop(_) => WorkType::Chop,
            Self::Mine(_) | Self::MineOre(..) => WorkType::Mine,
            Self::Farm(_) | Self::GatherSeeds => WorkType::Farm,
            Self::Build(_) => WorkType::Construct,
            Self::Haul(_) => WorkType::Haul,
            Self::Craft(..) | Self::Station(..) | Self::Smelt(..) => WorkType::Craft,
            Self::Torch(_, work) => *work,
        }
    }

    /// Whether the colony's own claims (trees, quarry, plots, farm) hold this job, rather than
    /// the board.
    pub fn is_world_job(&self) -> bool {
        matches!(self, Self::Chop(_) | Self::Mine(_) | Self::MineOre(..) | Self::Farm(_) | Self::Build(_))
    }

    /// The job in plain words, for the panel and the log.
    pub fn describe(&self) -> String {
        let at = |p: Pos| format!("{} {} {}", p.0, p.1, p.2);
        let name = |m: Material| m.label();
        match *self {
            Self::Chop(p) => format!("fell the tree at {}", at(p)),
            Self::Mine(p) => format!("dig the quarry at {}", at(p)),
            Self::Farm(FarmJob::Till(p)) => format!("till the soil at {}", at(p)),
            Self::Farm(FarmJob::Plant(p)) => format!("plant seeds at {}", at(p)),
            Self::Farm(FarmJob::Harvest(p)) => format!("harvest the wheat at {}", at(p)),
            Self::Farm(FarmJob::Shave(p)) => format!("level a farm plot: dig off the bump at {}", at(p)),
            Self::Farm(FarmJob::FillIn(p)) => format!("level a farm plot: fill the dip at {} with dirt", at(p)),
            Self::Farm(FarmJob::DigDirt(p)) => format!("dig dirt for a farm plot at {}", at(p)),
            Self::Farm(FarmJob::DigHole(p)) => format!("dig the water hole of the farm plot at {}", at(p)),
            Self::Farm(FarmJob::FillBucket(p)) => format!("fill a bucket with water at {}", at(p)),
            Self::Farm(FarmJob::PlaceWater(p)) => format!("pour water into the farm plot at {}", at(p)),
            Self::GatherSeeds => "gather seeds from grass".into(),
            Self::Build(job) => match job.step.kind {
                StepKind::Clear => format!("clear {} for building #{}", at(job.step.pos), job.plot),
                StepKind::Place(m, _) => format!("place {} at {} for building #{}", name(m), at(job.step.pos), job.plot),
            },
            Self::Haul(p) => format!("empty the drop-off chest at {}", at(p)),
            Self::Craft(m, n) => format!("craft {n} {}", name(m)),
            Self::Station(p, m) => format!("put down a {} at {}", name(m), at(p)),
            Self::MineOre(p, ore) => format!("mine the {} ore at {}", ore.name(), at(p)),
            Self::Smelt(m, n) => format!("smelt {n} {}", name(m)),
            Self::Torch(p, _) => format!("put a torch at {}", at(p)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub kind: JobKind,
    pub pos: Pos,
    /// Lower is more urgent, among jobs a bot ranks the same.
    pub urgency: u8,
    /// Why nobody can do it right now, if that's known: a missing material or tool.
    pub blocked: Option<String>,
    claim: Option<(u32, Instant)>,
    seen: bool,
}

impl Job {
    pub fn claimed_by(&self) -> Option<u32> {
        self.claim.filter(|&(_, at)| at.elapsed() < RESERVATION).map(|(bot, _)| bot)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    Open,
    Claimed,
    /// Failed lately; waiting out its pause.
    Resting,
    /// Waiting for something, such as a material none of the stockpile has.
    Blocked,
    /// Failed too often; left alone.
    Failed,
}

impl JobState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Claimed => "claimed",
            Self::Resting => "resting",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
        }
    }
}

/// How long a job rests after `strikes` failures in a row: 15s, 30s, 60s, up to 5 minutes.
pub fn pause(strikes: u32) -> Duration {
    Duration::from_secs((15u64 << strikes.saturating_sub(1).min(5)).min(300))
}

#[derive(Default)]
pub struct Board {
    jobs: Vec<Job>,
    next_id: u64,
    /// Failures in a row per job, and when the last one was.
    strikes: HashMap<JobKey, (u32, Instant)>,
}

impl Board {
    /// Starts a plan cycle: jobs not posted again before `finish_posting` are gone.
    pub fn begin_posting(&mut self) {
        for job in &mut self.jobs {
            job.seen = false;
        }
        self.strikes.retain(|_, (_, at)| at.elapsed() < FORGIVE);
    }

    /// Posts a job, or updates it if it's already up. `owner` is the colony's own claim on a
    /// world job; for board jobs pass `None` and the board's claim stands.
    pub fn post(&mut self, kind: JobKind, pos: Pos, urgency: u8, blocked: Option<String>, owner: Option<u32>) {
        let key = kind.key();
        let world = kind.is_world_job();
        match self.jobs.iter_mut().find(|j| j.kind.key() == key) {
            Some(job) => {
                // What it waited for has come: failing without it counts for nothing now.
                if job.blocked.is_some() && blocked.is_none() {
                    self.strikes.remove(&key);
                }
                job.kind = kind;
                job.pos = pos;
                job.urgency = urgency;
                job.blocked = blocked;
                job.seen = true;
                if world {
                    job.claim = owner.map(|bot| (bot, Instant::now()));
                }
            }
            None => {
                self.next_id += 1;
                self.jobs.push(Job {
                    id: self.next_id,
                    kind,
                    pos,
                    urgency,
                    blocked,
                    claim: owner.map(|bot| (bot, Instant::now())),
                    seen: true,
                });
            }
        }
    }

    /// Ends a plan cycle: what wasn't posted again isn't needed any more.
    pub fn finish_posting(&mut self) {
        self.jobs.retain(|j| j.seen);
    }

    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }

    pub fn get(&self, key: JobKey) -> Option<&Job> {
        self.jobs.iter().find(|j| j.kind.key() == key)
    }

    pub fn strikes(&self, key: JobKey) -> u32 {
        self.strikes.get(&key).map_or(0, |&(n, _)| n)
    }

    /// Whether the job failed lately and is waiting out its pause.
    pub fn resting(&self, key: JobKey) -> bool {
        self.strikes.get(&key).is_some_and(|&(n, at)| at.elapsed() < pause(n))
    }

    /// Whether the job failed too often to be tried again for now.
    pub fn given_up(&self, key: JobKey) -> bool {
        self.strikes(key) >= MAX_FAILURES
    }

    pub fn state(&self, job: &Job) -> JobState {
        let key = job.kind.key();
        if self.given_up(key) {
            JobState::Failed
        } else if job.claimed_by().is_some() {
            JobState::Claimed
        } else if self.resting(key) {
            JobState::Resting
        } else if job.blocked.is_some() {
            JobState::Blocked
        } else {
            JobState::Open
        }
    }

    /// The jobs `bot`, in `role`, would take, best first: by how its role ranks the work, then
    /// jobs that aren't blocked, then the most urgent, then the nearest. Jobs others hold, and
    /// ones resting or given up on, aren't offered. Blocked ones are, last, since the bot may
    /// carry what they wait for.
    pub fn candidates(&self, bot: u32, role: Role, from: (f64, f64, f64)) -> Vec<Job> {
        let mut ranked: Vec<(Rank, &Job)> = self
            .jobs
            .iter()
            .filter(|j| j.claimed_by().is_none_or(|owner| owner == bot))
            .filter(|j| !self.resting(j.kind.key()) && !self.given_up(j.kind.key()))
            .filter_map(|j| {
                let work = j.kind.work();
                let rank = priority(role, work)?;
                let (dx, dy, dz) = (from.0 - f64::from(j.pos.0), from.1 - f64::from(j.pos.1), from.2 - f64::from(j.pos.2));
                let distance = (dx * dx + dy * dy * 4.0 + dz * dz) as i64;
                Some(((rank, work.order(), j.blocked.is_some(), j.urgency, distance), j))
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().take(CANDIDATES).map(|(_, j)| j.clone()).collect()
    }

    /// Takes the job for `bot`; false if another bot has it or it isn't on the board.
    pub fn claim(&mut self, key: JobKey, bot: u32) -> bool {
        let Some(job) = self.jobs.iter_mut().find(|j| j.kind.key() == key) else {
            return false;
        };
        if job.claimed_by().is_some_and(|owner| owner != bot) {
            return false;
        }
        job.claim = Some((bot, Instant::now()));
        true
    }

    /// Keeps `bot`'s claim alive while it works.
    pub fn refresh(&mut self, key: JobKey, bot: u32) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.kind.key() == key)
            && job.claimed_by() == Some(bot)
        {
            job.claim = Some((bot, Instant::now()));
        }
    }

    /// Whether `bot` holds the job.
    pub fn holds(&self, key: JobKey, bot: u32) -> bool {
        self.get(key).is_some_and(|j| j.claimed_by() == Some(bot))
    }

    /// Lets go of the job, whoever holds it.
    pub fn release(&mut self, key: JobKey) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.kind.key() == key) {
            job.claim = None;
        }
    }

    /// The job worked: it starts again with a clean slate.
    pub fn succeed(&mut self, key: JobKey) {
        self.release(key);
        self.strikes.remove(&key);
    }

    /// The job failed: it rests, longer each time. Returns the failures in a row.
    pub fn fail(&mut self, key: JobKey) -> u32 {
        self.release(key);
        let strikes = self.strikes(key) + 1;
        self.strikes.insert(key, (strikes, Instant::now()));
        strikes
    }

    /// A bot left: its claims go.
    pub fn forget(&mut self, bot: u32) {
        for job in &mut self.jobs {
            if job.claim.is_some_and(|(owner, _)| owner == bot) {
                job.claim = None;
            }
        }
    }

    #[cfg(test)]
    pub fn backdate_strikes(&mut self, key: JobKey, by: Duration) {
        if let Some((_, at)) = self.strikes.get_mut(&key) {
            *at -= by;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board_with(kinds: &[(JobKind, Pos)]) -> Board {
        let mut board = Board::default();
        board.begin_posting();
        for &(kind, pos) in kinds {
            board.post(kind, pos, 2, None, None);
        }
        board.finish_posting();
        board
    }

    #[test]
    fn roles_rank_their_own_work_first_and_everyone_hauls() {
        for role in Role::ALL {
            assert_eq!(priority(role, primary(role)), Some(1), "{role:?}");
            assert!(priority(role, WorkType::Haul).is_some(), "{role:?} hauls");
        }
        assert_eq!(priority(Role::Miner, WorkType::Craft), None);
        assert!(priority(Role::Builder, WorkType::Craft) < priority(Role::Builder, WorkType::Chop));
    }

    #[test]
    fn posting_again_keeps_the_job_and_unposted_jobs_go() {
        let tree = JobKind::Chop((5, 64, 5));
        let craft = JobKind::Craft(Material::WoodenStairs, 12);
        let mut board = board_with(&[(tree, (5, 64, 5)), (craft, (0, 64, 0))]);
        let id = board.get(craft.key()).unwrap().id;
        board.begin_posting();
        // Fewer stairs wanted now: the same job, updated.
        board.post(JobKind::Craft(Material::WoodenStairs, 4), (0, 64, 0), 2, None, None);
        board.finish_posting();
        assert_eq!(board.jobs().len(), 1);
        let job = board.get(craft.key()).unwrap();
        assert_eq!((job.id, job.kind), (id, JobKind::Craft(Material::WoodenStairs, 4)));
    }

    #[test]
    fn one_bot_holds_a_job_and_world_claims_follow_the_colony() {
        let haul = JobKind::Haul((9, 64, 9));
        let mut board = board_with(&[(haul, (9, 64, 9))]);
        assert!(board.claim(haul.key(), 1));
        assert!(board.claim(haul.key(), 1));
        assert!(!board.claim(haul.key(), 2));
        assert!(board.candidates(2, Role::Hauler, (0.0, 64.0, 0.0)).is_empty());
        // Reposting a board job keeps its claim.
        board.begin_posting();
        board.post(haul, (9, 64, 9), 2, None, None);
        board.finish_posting();
        assert!(board.holds(haul.key(), 1));
        board.release(haul.key());
        assert!(board.claim(haul.key(), 2));
        // A world job's claim is whatever the colony says.
        let tree = JobKind::Chop((1, 64, 1));
        board.post(tree, (1, 64, 1), 2, None, Some(7));
        assert_eq!(board.get(tree.key()).unwrap().claimed_by(), Some(7));
        board.post(tree, (1, 64, 1), 2, None, None);
        assert_eq!(board.get(tree.key()).unwrap().claimed_by(), None);
    }

    #[test]
    fn bots_pick_by_role_then_urgency_then_distance() {
        let near_tree = JobKind::Chop((2, 64, 0));
        let far_tree = JobKind::Chop((40, 64, 0));
        let craft = JobKind::Craft(Material::WoodenDoor, 1);
        let haul = JobKind::Haul((30, 64, 0));
        let board = board_with(&[(far_tree, (40, 64, 0)), (near_tree, (2, 64, 0)), (craft, (60, 64, 0)), (haul, (30, 64, 0))]);
        let here = (0.0, 64.0, 0.0);
        let kinds = |role| board.candidates(1, role, here).into_iter().map(|j| j.kind).collect::<Vec<_>>();
        assert_eq!(kinds(Role::Lumberjack), vec![near_tree, far_tree, haul, craft]);
        // The crafter crafts first however far, then hauls, then chops.
        assert_eq!(kinds(Role::Crafter), vec![craft, haul, near_tree, far_tree]);
        // Miners never craft.
        assert!(!kinds(Role::Miner).contains(&craft));
    }

    #[test]
    fn blocked_jobs_come_after_ones_that_can_be_done() {
        let mut board = Board::default();
        let a = JobKind::Craft(Material::WoodenStairs, 8);
        let b = JobKind::Craft(Material::Planks, 8);
        board.post(a, (0, 64, 0), 1, Some("no wood".into()), None);
        board.post(b, (50, 64, 0), 3, None, None);
        let first = &board.candidates(1, Role::Crafter, (0.0, 64.0, 0.0))[0];
        assert_eq!(first.kind, b);
        assert_eq!(board.state(board.get(a.key()).unwrap()), JobState::Blocked);
    }

    #[test]
    fn failed_jobs_rest_longer_each_time_then_are_given_up() {
        let haul = JobKind::Haul((9, 64, 9));
        let mut board = board_with(&[(haul, (9, 64, 9))]);
        assert!(board.claim(haul.key(), 1));
        assert_eq!(board.fail(haul.key()), 1);
        let job = board.get(haul.key()).unwrap().clone();
        assert_eq!(board.state(&job), JobState::Resting);
        assert!(board.candidates(1, Role::Hauler, (0.0, 64.0, 0.0)).is_empty());
        // Once the pause is over it is offered again.
        board.backdate_strikes(haul.key(), pause(1));
        assert_eq!(board.candidates(1, Role::Hauler, (0.0, 64.0, 0.0)).len(), 1);
        assert!(pause(3) > pause(2) && pause(40) == Duration::from_secs(300));
        for _ in 1..MAX_FAILURES {
            board.fail(haul.key());
        }
        board.backdate_strikes(haul.key(), Duration::from_secs(301));
        assert_eq!(board.state(&job), JobState::Failed);
        assert!(board.candidates(1, Role::Hauler, (0.0, 64.0, 0.0)).is_empty());
        // Success wipes the slate.
        board.succeed(haul.key());
        assert_eq!(board.state(&job), JobState::Open);
    }

    #[test]
    fn failures_while_blocked_are_forgotten_once_the_job_can_be_done() {
        let craft = JobKind::Craft(Material::StonePickaxe, 1);
        let mut board = Board::default();
        board.post(craft, (0, 64, 0), 1, Some("needs 3 cobblestone".into()), None);
        for _ in 0..MAX_FAILURES {
            board.fail(craft.key());
        }
        board.begin_posting();
        board.post(craft, (0, 64, 0), 1, None, None);
        board.finish_posting();
        assert_eq!(board.state(board.get(craft.key()).unwrap()), JobState::Open);
    }

    #[test]
    fn a_leaving_bot_drops_its_claims() {
        let haul = JobKind::Haul((9, 64, 9));
        let mut board = board_with(&[(haul, (9, 64, 9))]);
        board.claim(haul.key(), 3);
        board.forget(3);
        assert!(board.claim(haul.key(), 4));
    }
}
