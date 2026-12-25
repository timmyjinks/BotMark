//! The colony's chronicle: a persistent record of what happened to the town (founded, chests
//! placed, quarries and fields laid out, buildings started and finished) plus a summary of the
//! town every minute. It is appended to a JSON-lines file, one object per line, so it survives
//! restarts and can be read with `jq` or any script. Roles aren't recorded: they're handed out
//! from moment to moment and say little about how the town is doing.
//!
//! It is also how a restarted colony picks up where it left off: the town square, its buildings,
//! the farm and the quarry are read back (`previous_town`), for the same server. The rest
//! (stockpile, roles) isn't restored; the world itself holds what matters of it.
//!
//! Lock order: the colony may call in here while holding its own lock; nothing in here ever
//! takes the colony's lock.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::pathfind::Pos;
use crate::schematic::{Building, Facing, Style};

/// Events kept in memory for the control panel, including ones read back from earlier runs.
const RECENT: usize = 300;

/// Buildings further than this from a town's square aren't counted as the town's.
const TOWN_RADIUS: i32 = 160;

#[derive(Default)]
struct Chronicle {
    file: Option<File>,
    recent: VecDeque<Value>,
    /// The events of earlier runs that were played on this run's server, oldest first.
    history: Vec<Value>,
}

static CHRONICLE: Mutex<Chronicle> =
    Mutex::new(Chronicle { file: None, recent: VecDeque::new(), history: Vec::new() });

/// A building that was planned in an earlier run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlannedBuilding {
    pub kind: Building,
    /// The north-west corner at floor level.
    pub floor: Pos,
    pub front: Facing,
    /// How it's laid out. Buildings from before the grid have no style written down and are
    /// cottages.
    pub style: Style,
}

/// A quarry an earlier run was working: its layout and how many tunnels it had laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedQuarry {
    pub start: (i32, i32),
    pub top: i32,
    pub dir: (i32, i32),
    pub side: (i32, i32),
    pub depth: i32,
    pub arms: i32,
}

/// A tunnel dug in a quarry, as the log has it: which one (0 is the gallery), the column it began
/// on and how many columns long it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedTunnel {
    pub arm: i32,
    pub from: (i32, i32),
    pub length: i32,
}

/// The town an earlier run left behind: its square, what it hadn't finished building, and the
/// quarry it was working, if it hadn't given it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Town {
    pub origin: Pos,
    pub table: Pos,
    pub chest_sites: [Pos; 4],
    pub unfinished: Vec<PlannedBuilding>,
    /// Everything already built there, with its number, so the colony keeps counting from it,
    /// keeps off its ground and doesn't put another building on top of it.
    pub finished: Vec<(PlannedBuilding, u32)>,
    /// The field: its water and, from builds that write it down, its soil. Without the soil the
    /// field is found again from the farmland around the water.
    pub farm: Option<(Pos, Vec<Pos>)>,
    /// The farm's grid plots, by the water in the middle of each, in the order they were laid
    /// out, and the places kept free for more.
    pub farm_plots: Vec<Pos>,
    pub farm_room: Vec<Pos>,
    pub quarry: Option<SavedQuarry>,
    /// Quarries shut down in earlier runs, with the tunnels dug in them, so a new one isn't dug
    /// through them.
    pub old_quarries: Vec<(SavedQuarry, Vec<SavedTunnel>)>,
    /// Drop-off chests placed out at the quarry and the field, newest last, so a resumed quarry
    /// keeps its chest and the miners don't haul every load back to the square.
    pub depots: Vec<Pos>,
}

fn pair_of(v: &Value) -> Option<(i32, i32)> {
    let a = v.as_array()?;
    let n = |i: usize| a.get(i)?.as_i64().and_then(|n| i32::try_from(n).ok());
    Some((n(0)?, n(1)?))
}

/// The quarry the latest quarry event leaves open: the last one opened or picked up, with as
/// many tunnels as were laid out in it since; none if it was given up.
fn saved_quarry(event: &Value) -> Option<SavedQuarry> {
    let q = &event["quarry"];
    let num = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
    Some(SavedQuarry {
        start: pair_of(&q["start"])?,
        top: num(&q["top"])?,
        dir: pair_of(&q["dir"])?,
        side: pair_of(&q["side"])?,
        depth: num(&q["depth"])?,
        arms: num(&event["arms"]).unwrap_or(0),
    })
}

/// The tunnels dug in the quarry that the event at `retired` shut down: all those logged since it
/// was opened, over however many runs.
fn tunnels_before(history: &[Value], retired: usize) -> Vec<SavedTunnel> {
    let opened = history[..retired].iter().rposition(|e| e["type"] == "quarry_opened").unwrap_or(0);
    history[opened..retired]
        .iter()
        .filter(|e| e["type"] == "quarry_extended")
        .filter_map(|e| {
            // Older builds wrote the number and length only in the message: "... tunnel N (L long) ...".
            let mut words = e["message"].as_str().unwrap_or("").split("tunnel ").nth(1).unwrap_or("").split([' ', '(']);
            let arm = words.next().and_then(|n| n.parse().ok());
            let length = words.find(|w| !w.is_empty()).and_then(|n| n.parse().ok());
            let num = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
            let at = pos_of(&e["at"])?;
            Some(SavedTunnel {
                arm: num(&e["arms"]).map(|n| n - 1).or(arm)?,
                from: (at.0, at.2),
                length: num(&e["length"]).or(length)?,
            })
        })
        .collect()
}

fn quarry_from(history: &[Value], near: impl Fn(Pos) -> bool) -> Option<SavedQuarry> {
    let i = history
        .iter()
        .rposition(|e| matches!(e["type"].as_str(), Some("quarry_opened" | "quarry_resumed" | "quarry_retired")))?;
    let event = &history[i];
    // The latest word on it was that it shut down: there's nothing to pick up.
    if event["type"] == "quarry_retired" {
        return None;
    }
    let num = |v: &Value| v.as_i64().and_then(|n| i32::try_from(n).ok());
    let mut saved = saved_quarry(event)?;
    if !near((saved.start.0, saved.top, saved.start.1)) {
        return None;
    }
    for later in &history[i + 1..] {
        // Older builds wrote only "... tunnel N ..." in the message; tunnel N makes N + 1 arms.
        let from_message = || {
            let message = later["message"].as_str()?;
            let n = message.split("tunnel ").nth(1)?.split(' ').next()?;
            n.parse::<i32>().ok().map(|n| n + 1)
        };
        if later["type"] == "quarry_extended"
            && let Some(arms) = num(&later["arms"]).or_else(from_message)
        {
            saved.arms = saved.arms.max(arms);
        }
    }
    Some(saved)
}

fn pos_of(v: &Value) -> Option<Pos> {
    let a = v.as_array()?;
    let n = |i: usize| a.get(i)?.as_i64().and_then(|n| i32::try_from(n).ok());
    Some((n(0)?, n(1)?, n(2)?))
}

/// The square an event describes: in full if it says, else worked out from the table, which
/// sits in the middle of the 7x7 square with the four chests diagonally two blocks from it.
fn square_of(event: &Value) -> Option<(Pos, Pos, [Pos; 4])> {
    if let Some(square) = event.get("square") {
        let sites = square["chest_sites"].as_array()?;
        let site = |i: usize| sites.get(i).and_then(pos_of);
        return Some((pos_of(&square["origin"])?, pos_of(&square["table"])?, [site(0)?, site(1)?, site(2)?, site(3)?]));
    }
    let (x, y, z) = pos_of(&event["at"])?;
    Some(((x - 3, y, z - 3), (x, y, z), [(x - 2, y, z - 2), (x + 2, y, z - 2), (x - 2, y, z + 2), (x + 2, y, z + 2)]))
}

fn planned_of(event: &Value) -> Option<PlannedBuilding> {
    Some(PlannedBuilding {
        kind: Building::from_name(event["kind"].as_str()?)?,
        floor: pos_of(&event["floor"])?,
        front: Facing::from_name(event["front"].as_str()?)?,
        style: event["style"].as_str().and_then(Style::from_name).unwrap_or(Style::Cottage),
    })
}

/// Reads the town an earlier run on this server left: its latest town square, every house,
/// workshop and storage hut planned near it in any run (finished or not), its field and
/// quarries. Fences go with the field and are laid out again round it.
fn town_from(history: &[Value]) -> Option<Town> {
    let square = history
        .iter()
        .rev()
        .find(|e| matches!(e["type"].as_str(), Some("town_square" | "town_resumed")))?;
    let (origin, table, chest_sites) = square_of(square)?;
    let near = |p: Pos| (p.0 - table.0).abs() <= TOWN_RADIUS && (p.2 - table.2).abs() <= TOWN_RADIUS;
    let finished: Vec<Pos> = history
        .iter()
        .filter(|e| e["type"] == "building_finished")
        .filter_map(|e| pos_of(&e["at"]))
        .collect();
    let mut unfinished: Vec<PlannedBuilding> = Vec::new();
    let mut built: Vec<(PlannedBuilding, u32)> = Vec::new();
    for event in history.iter().filter(|e| matches!(e["type"].as_str(), Some("building_laid_out" | "building_resumed"))) {
        let Some(planned) = planned_of(event) else {
            continue;
        };
        if planned.kind == Building::FarmFence || !near(planned.floor) {
            continue;
        }
        if finished.contains(&planned.floor) {
            if !built.iter().any(|(b, _)| b.floor == planned.floor) {
                let number = event["number"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
                built.push((planned, number));
            }
        } else if !unfinished.iter().any(|b| b.floor == planned.floor) {
            unfinished.push(planned);
        }
    }
    let blocks = |v: &Value| -> Vec<Pos> { v.as_array().map(|a| a.iter().filter_map(pos_of).collect()).unwrap_or_default() };
    let farm = history.iter().rposition(|e| e["type"] == "farm_laid_out").and_then(|i| {
        let water = pos_of(&history[i]["at"])?;
        // The field as it had grown to since, if it did.
        let grown = history[i + 1..].iter().rev().find(|e| e["type"] == "farm_grown");
        near(water).then(|| (water, blocks(&grown.unwrap_or(&history[i])["soil"])))
    });
    let mut farm_plots: Vec<Pos> = Vec::new();
    let mut farm_room: Vec<Pos> = Vec::new();
    for event in history.iter().filter(|e| e["type"] == "farm_plot") {
        if let Some(at) = pos_of(&event["at"]).filter(|&at| near(at) && !farm_plots.contains(&at)) {
            farm_plots.push(at);
            farm_room = blocks(&event["room"]);
        }
    }
    let quarry = quarry_from(history, near);
    let old_quarries = history
        .iter()
        .enumerate()
        .filter(|(_, e)| e["type"] == "quarry_retired")
        .filter_map(|(i, e)| Some((saved_quarry(e)?, tunnels_before(history, i))))
        .collect();
    let mut depots: Vec<Pos> = Vec::new();
    for at in history.iter().filter(|e| e["type"] == "dropoff_chest").filter_map(|e| pos_of(&e["at"])) {
        let near_enough = (at.0 - table.0).abs() <= 2 * TOWN_RADIUS && (at.2 - table.2).abs() <= 2 * TOWN_RADIUS;
        if near_enough {
            depots.retain(|d| *d != at);
            depots.push(at);
        }
    }
    Some(Town { origin, table, chest_sites, unfinished, finished: built, farm, farm_plots, farm_room, quarry, old_quarries, depots })
}

/// The town an earlier run on this server left behind, if the chronicle knows one.
pub fn previous_town() -> Option<Town> {
    town_from(&CHRONICLE.lock().unwrap().history)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Opens (or creates) the chronicle file, reads back the latest events of earlier runs for the
/// control panel, and records that a new run started.
pub fn open(path: &Path, run: Value) {
    let mut chronicle = CHRONICLE.lock().unwrap();
    if let Ok(existing) = File::open(path) {
        // Which server each earlier run played on: a town on another server isn't ours.
        let mut server = Value::Null;
        for line in BufReader::new(existing).lines().map_while(Result::ok) {
            if let Ok(entry) = serde_json::from_str::<Value>(&line)
                && entry["type"] != "summary"
            {
                if entry["type"] == "start" {
                    server = entry["run"]["server"].clone();
                }
                if server == run["server"] {
                    chronicle.history.push(entry.clone());
                }
                push_recent(&mut chronicle.recent, entry);
            }
        }
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            log::info!("Recording the colony's history in {}", path.display());
            chronicle.file = Some(file);
        }
        Err(e) => log::error!("Couldn't open the colony log {}: {e}", path.display()),
    }
    drop(chronicle);
    write(json!({"type": "start", "message": "BotMark started", "run": run}));
}

fn push_recent(recent: &mut VecDeque<Value>, entry: Value) {
    if recent.len() == RECENT {
        recent.pop_front();
    }
    recent.push_back(entry);
}

/// Stamps an entry with the time, keeps it for the panel unless it's a summary, and appends it
/// to the file if there is one.
fn write(mut entry: Value) {
    entry["time"] = json!(now());
    let mut chronicle = CHRONICLE.lock().unwrap();
    if entry["type"] != "summary" {
        push_recent(&mut chronicle.recent, entry.clone());
    }
    if let Some(file) = chronicle.file.as_mut()
        && let Err(e) = writeln!(file, "{entry}")
    {
        log::warn!("Couldn't write to the colony log: {e}");
        chronicle.file = None;
    }
}

/// Logs something that happened to the town and records it. `kind` is a short machine-readable
/// tag such as `building_finished`; `at` is where it happened, if anywhere.
pub fn event(kind: &str, message: String, at: Option<(i32, i32, i32)>) {
    log::info!("{message}");
    let mut entry = json!({"type": kind, "message": message});
    if let Some((x, y, z)) = at {
        entry["at"] = json!([x, y, z]);
    }
    write(entry);
}

/// Like `event`, with more fields for the entry, e.g. what a restart needs to pick it up again.
pub fn event_with(kind: &str, message: String, at: Option<(i32, i32, i32)>, fields: Value) {
    log::info!("{message}");
    let mut entry = json!({"type": kind, "message": message});
    if let Some((x, y, z)) = at {
        entry["at"] = json!([x, y, z]);
    }
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            entry[key] = value;
        }
    }
    write(entry);
}

/// Records the minutely summary of the town.
pub fn summary(mut summary: Value) {
    summary["type"] = json!("summary");
    write(summary);
}

/// Records that BotMark is stopping, so runs can be told apart in the file.
pub fn stop() {
    write(json!({"type": "stop", "message": "BotMark stopped"}));
}

/// The latest events, oldest first, for the control panel.
pub fn recent() -> Vec<Value> {
    CHRONICLE.lock().unwrap().recent.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_and_reads_back_events_but_not_summaries() {
        let dir = std::env::temp_dir().join(format!("botmark-chronicle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("colony-log.jsonl");
        std::fs::write(&path, "{\"type\":\"building_finished\",\"message\":\"House #1 finished\",\"time\":1}\nnot json\n{\"type\":\"summary\",\"time\":2}\n").unwrap();
        open(&path, json!({"bots": 3}));
        event("test_event", "chronicle test event".into(), Some((1, 2, 3)));
        summary(json!({"bots": 3, "message": "chronicle test summary"}));
        stop();

        // Other tests share the chronicle and may write to it meanwhile: look only at ours.
        let ours = |e: &Value| {
            ["House #1 finished", "BotMark started", "chronicle test event", "chronicle test summary", "BotMark stopped"]
                .contains(&e["message"].as_str().unwrap_or_default())
        };
        let kinds: Vec<String> = recent().into_iter().filter(ours).map(|e| e["type"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["building_finished", "start", "test_event", "stop"]);
        let lines: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(ours)
            .collect();
        let kinds: Vec<&str> = lines.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["building_finished", "start", "test_event", "summary", "stop"]);
        assert_eq!(lines[2]["at"], json!([1, 2, 3]));
        assert!(lines[2]["time"].as_u64().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_back_the_latest_town_and_its_unfinished_buildings() {
        let laid = |kind: &str, floor: [i32; 3]| json!({"type": "building_laid_out", "kind": kind, "floor": floor, "front": "South"});
        let history = vec![
            // An older town, then the latest one 30 blocks away.
            json!({"type": "town_square", "at": [0, 64, 0]}),
            laid("House", [-3, 64, -13]),
            laid("House", [-3, 64, 7]),
            laid("FarmFence", [10, 64, 10]),
            json!({"type": "building_finished", "at": [-3, 64, 7]}),
            // Missing a facing: can't be rebuilt, so skipped.
            json!({"type": "building_laid_out", "kind": "House", "floor": [5, 64, 5]}),
            laid("House", [500, 64, 500]),
            json!({"type": "town_square", "square": {"origin": [27, 64, -3], "table": [30, 64, 0], "chest_sites": [[28, 64, -2], [32, 64, -2], [28, 64, 2], [32, 64, 2]]}}),
            json!({"type": "building_resumed", "kind": "House", "floor": [-3, 64, -13], "front": "South"}),
        ];
        let town = town_from(&history).unwrap();
        assert_eq!(town.table, (30, 64, 0));
        assert_eq!(town.chest_sites[3], (32, 64, 2));
        // The unfinished house is the only one carried over, once.
        assert_eq!(town.unfinished, vec![PlannedBuilding { kind: Building::House, floor: (-3, 64, -13), front: Facing::South, style: Style::Cottage }]);
        // The finished one is kept too, as built, so nothing goes up on top of it.
        assert_eq!(town.finished, vec![(PlannedBuilding { kind: Building::House, floor: (-3, 64, 7), front: Facing::South, style: Style::Cottage }, 0)]);
        assert_eq!(town.farm, None);
        // A town square without the full layout is worked out from its table.
        let (origin, _, sites) = square_of(&json!({"at": [10, 64, 10]})).unwrap();
        assert_eq!((origin, sites[0]), ((7, 64, 7), (8, 64, 8)));
        assert!(town_from(&[]).is_none());
        assert_eq!(town.quarry, None);

        // A quarry opened, then grown: it comes back with its tunnels. Given up: it doesn't.
        let mut history = history;
        // A field, with its soil written down, comes back as it was.
        history.push(json!({"type": "farm_laid_out", "at": [20, 62, 4], "soil": [[21, 62, 4], [22, 62, 4]]}));
        assert_eq!(town_from(&history).unwrap().farm, Some(((20, 62, 4), vec![(21, 62, 4), (22, 62, 4)])));
        assert!(town_from(&history).unwrap().farm_plots.is_empty());
        // Grown since, and with a grid of plots laid out: all of it comes back, each plot once.
        history.push(json!({"type": "farm_grown", "at": [21, 62, 4], "soil": [[21, 62, 4], [22, 62, 4], [23, 62, 4]]}));
        history.push(json!({"type": "farm_plot", "at": [60, 63, 0], "room": [[70, 63, 0], [60, 63, 10]]}));
        history.push(json!({"type": "farm_plot", "at": [70, 64, 0], "room": [[60, 63, 10]]}));
        history.push(json!({"type": "farm_plot", "at": [60, 63, 0], "room": [[60, 63, 10]]}));
        history.push(json!({"type": "farm_plot", "at": [900, 63, 0], "room": []}));
        let farmed = town_from(&history).unwrap();
        assert_eq!(farmed.farm, Some(((20, 62, 4), vec![(21, 62, 4), (22, 62, 4), (23, 62, 4)])));
        assert_eq!(farmed.farm_plots, vec![(60, 63, 0), (70, 64, 0)]);
        assert_eq!(farmed.farm_room, vec![(60, 63, 10)]);
        let layout = json!({"start": [40, 10], "top": 60, "dir": [1, 0], "side": [0, 1], "depth": 20});
        history.push(json!({"type": "quarry_opened", "quarry": layout}));
        history.push(json!({"type": "quarry_extended", "arms": 3, "at": [62, 41, 9], "message": "Quarry dug out; extending it with tunnel 2 (12 long) at height 41"}));
        history.push(json!({"type": "quarry_resumed", "quarry": layout, "arms": 3}));
        history.push(json!({"type": "quarry_extended", "arms": 5, "at": [66, 41, 9], "length": 7}));
        let quarry = town_from(&history).unwrap().quarry.unwrap();
        assert_eq!((quarry.start, quarry.top, quarry.dir, quarry.side, quarry.depth, quarry.arms), ((40, 10), 60, (1, 0), (0, 1), 20, 5));
        history.push(json!({"type": "dropoff_chest", "at": [41, 60, 8]}));
        history.push(json!({"type": "dropoff_chest", "at": [9000, 60, 8]}));
        assert_eq!(town_from(&history).unwrap().depots, vec![(41, 60, 8)]);
        history.push(json!({"type": "quarry_retired", "quarry": layout, "arms": 13, "reach": 24}));
        let town = town_from(&history).unwrap();
        assert_eq!(town.quarry, None);
        assert_eq!(town.old_quarries.len(), 1);
        // Only the tunnels really dug come back with it, from every run that worked on it.
        assert_eq!(town.old_quarries[0].0.start, (40, 10));
        let tunnels = vec![
            SavedTunnel { arm: 2, from: (62, 9), length: 12 },
            SavedTunnel { arm: 4, from: (66, 9), length: 7 },
        ];
        assert_eq!(town.old_quarries[0].1, tunnels);
    }
}
