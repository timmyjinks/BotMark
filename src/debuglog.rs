//! Logging: the terminal shows what it always has (info and up, or what `RUST_LOG` asks for),
//! and a debug file records everything BotMark itself logs at debug level and up, so a run can
//! be looked into afterwards: what each bot was doing, carrying and failing at. The file is
//! started afresh each run; the colony log (`chronicle`) is the one that keeps history.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};
use simple_logger::SimpleLogger;

struct Logger {
    console: SimpleLogger,
    file: Option<Mutex<BufWriter<File>>>,
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.console.enabled(metadata) || (self.file.is_some() && for_file(metadata))
    }

    fn log(&self, record: &Record) {
        if self.console.enabled(record.metadata()) {
            self.console.log(record);
        }
        if let Some(file) = &self.file
            && for_file(record.metadata())
        {
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
            let (h, m, s) = ((ms / 3_600_000) % 24, (ms / 60_000) % 60, (ms / 1000) % 60);
            let mut file = file.lock().unwrap();
            let _ = writeln!(file, "{h:02}:{m:02}:{s:02}.{:03}Z {:<5} {}", ms % 1000, record.level(), record.args());
        }
    }

    fn flush(&self) {
        if let Some(file) = &self.file {
            let _ = file.lock().unwrap().flush();
        }
    }
}

/// BotMark's own lines at debug and up; not the libraries' chatter.
fn for_file(metadata: &Metadata) -> bool {
    metadata.level() <= LevelFilter::Debug && metadata.target().starts_with("botmark")
}

/// Starts logging to the terminal, and to `path` too unless it's `None`.
pub fn init(path: Option<&Path>) {
    let console = SimpleLogger::new().with_level(LevelFilter::Info).env();
    let file = path.and_then(|path| match File::create(path) {
        Ok(file) => Some(Mutex::new(BufWriter::new(file))),
        Err(e) => {
            eprintln!("Couldn't create the debug log {}: {e}", path.display());
            None
        }
    });
    let max = if file.is_some() { console.max_level().max(LevelFilter::Debug) } else { console.max_level() };
    log::set_boxed_logger(Box::new(Logger { console, file })).unwrap();
    log::set_max_level(max);
}

/// Writes out what's buffered; called every second and on the way out.
pub fn flush() {
    log::logger().flush();
}
