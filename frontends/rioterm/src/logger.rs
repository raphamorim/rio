use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

struct Logger {
    level: LevelFilter,
    file: Option<Mutex<File>>,
    start: Instant,
    color: bool,
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let level = if is_rio(metadata.target()) {
            self.level
        } else {
            self.level.min(LevelFilter::Warn)
        };
        metadata.level() <= level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let elapsed = self.start.elapsed();
        let (secs, micros) = (elapsed.as_secs(), elapsed.subsec_micros());
        let level = record.level();
        let message = record.args().to_string();

        let line = if self.color {
            let color = match level {
                Level::Error => "31",
                Level::Warn => "33",
                Level::Info => "32",
                Level::Debug => "34",
                Level::Trace => "35",
            };
            format!(
                "\x1b[2m[{secs}.{micros:06}s]\x1b[0m \x1b[{color}m{level:>5}\x1b[0m \x1b[2m{}:\x1b[0m {message}\n",
                record.target()
            )
        } else {
            format!(
                "[{secs}.{micros:06}s] {level:>5} {}: {message}\n",
                record.target()
            )
        };
        let _ = std::io::stdout().lock().write_all(line.as_bytes());

        if let Some(file) = &self.file {
            let line = format!(
                "[{secs}.{micros:06}s] {level:>5} {}:{}: {message}\n",
                record.file().unwrap_or("?"),
                record.line().unwrap_or(0)
            );
            let _ = file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        let _ = std::io::stdout().flush();
    }
}

fn is_rio(target: &str) -> bool {
    let krate = target.split("::").next().unwrap_or(target);
    krate == "rio"
        || krate.starts_with("rio_")
        || matches!(krate, "sugarloaf" | "teletypewriter" | "corcovado")
}

pub fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("{info}\n{}", std::backtrace::Backtrace::force_capture());
        previous(info);
    }));
}

pub fn init(level: LevelFilter, file: Option<File>) -> Result<(), log::SetLoggerError> {
    let color = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    log::set_boxed_logger(Box::new(Logger {
        level,
        file: file.map(Mutex::new),
        start: Instant::now(),
        color,
    }))?;
    log::set_max_level(level);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_rio;

    #[test]
    fn rio_targets() {
        for target in [
            "rio",
            "rio::screen",
            "rio_window::platform_impl",
            "sugarloaf::font",
            "teletypewriter",
            "corcovado::poll",
        ] {
            assert!(is_rio(target), "{target}");
        }
        for target in [
            "wgpu_core::device",
            "naga::back",
            "zbus",
            "riot",
            "sugarloaf_extra",
        ] {
            assert!(!is_rio(target), "{target}");
        }
    }
}
