#![allow(dead_code)]

use log::{LevelFilter, Log, Metadata, Record};

struct Logger;

static LOGGER: Logger = Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{:5} {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
        #[cfg(web_platform)]
        web_sys::console::log_1(&line.into());
        #[cfg(not(web_platform))]
        eprintln!("{line}");
    }

    fn flush(&self) {}
}

pub fn init() {
    #[cfg(not(web_platform))]
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(LevelFilter::Info);
    #[cfg(web_platform)]
    let level = LevelFilter::Info;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(level));
}
