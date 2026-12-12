use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

struct Logger {
    level: LevelFilter,
    file: Option<Mutex<File>>,
    start: Instant,
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let elapsed = self.start.elapsed();
        let (secs, micros) = (elapsed.as_secs(), elapsed.subsec_micros());
        let level = record.level();
        let color = match level {
            Level::Error => "31",
            Level::Warn => "33",
            Level::Info => "32",
            Level::Debug => "34",
            Level::Trace => "35",
        };
        let _ = writeln!(
            std::io::stdout().lock(),
            "\x1b[2m[{secs}.{micros:06}s]\x1b[0m \x1b[{color}m{level:>5}\x1b[0m \x1b[2m{}:\x1b[0m {}",
            record.target(),
            record.args()
        );
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(
                    file,
                    "[{secs}.{micros:06}s] {level:>5} {}:{}: {}",
                    record.file().unwrap_or("?"),
                    record.line().unwrap_or(0),
                    record.args()
                );
            }
        }
    }

    fn flush(&self) {
        let _ = std::io::stdout().flush();
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = file.flush();
            }
        }
    }
}

pub fn init(level: LevelFilter, file: Option<File>) -> Result<(), log::SetLoggerError> {
    log::set_boxed_logger(Box::new(Logger {
        level,
        file: file.map(Mutex::new),
        start: Instant::now(),
    }))?;
    log::set_max_level(level);
    Ok(())
}
