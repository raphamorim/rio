#![allow(dead_code)]

use log::{LevelFilter, Log, Metadata, Record};

struct Logger;

static LOGGER: Logger = Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    #[cfg(not(web_platform))]
    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "{:5} {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }

    #[cfg(web_platform)]
    fn log(&self, record: &Record) {
        use log::Level;
        use web_sys::console;
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{}: {}", record.target(), record.args()).into();
        match record.level() {
            Level::Error => console::error_1(&line),
            Level::Warn => console::warn_1(&line),
            Level::Info => console::info_1(&line),
            Level::Debug => console::log_1(&line),
            Level::Trace => console::debug_1(&line),
        }
    }

    fn flush(&self) {}
}

pub fn init() {
    #[cfg(not(web_platform))]
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.split(',').rev().find_map(|d| d.trim().parse().ok()))
        .unwrap_or(LevelFilter::Info);
    #[cfg(web_platform)]
    let level = LevelFilter::Info;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(level));
}
