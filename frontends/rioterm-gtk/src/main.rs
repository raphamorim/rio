//! Rio as a GTK 4 / libadwaita app.
//!
//! The terminal is rio-vt (state machine, PTY driver, input encoding),
//! drawn by rio-grid into Sugarloaf's CPU renderer, on a frame the
//! terminal widget hands GTK as textures. Around it, GNOME's own pieces:
//! an `AdwApplicationWindow` with `AdwTabBar` tabs. Settings come from
//! Rio's config file.

mod bindings;
mod config;
mod dialog;
mod dmabuf;
mod hints;
mod input;
mod panes;
mod render;
mod session;
mod shared;
mod style;
mod terminal;
mod vi;
mod window;

use adw::prelude::*;
use gtk::{gio, glib};
use std::rc::Rc;

const APP_ID: &str = "com.rioterm.RioGtk";

fn main() -> glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let app = adw::Application::builder()
        .application_id(APP_ID)
        // Each launch opens a window in the running instance.
        .flags(gio::ApplicationFlags::empty())
        .build();

    let shared: Rc<std::cell::OnceCell<Rc<shared::Shared>>> = Rc::default();
    app.connect_startup({
        let shared = shared.clone();
        move |app| {
            let config = config::load();
            session::setup_environment(&config);
            let _ = shared.set(shared::Shared::start(config));
            window::install(app);
        }
    });
    app.connect_activate(move |app| {
        if let Some(shared) = shared.get() {
            window::Window::open(app, shared);
        }
    });
    app.run()
}
