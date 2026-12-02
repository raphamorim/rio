//! The window chrome in the terminal's own colors: the header bar, tabs
//! and window take the terminal's background and foreground, so the
//! titlebar and the terminal read as one surface. The accent stays the
//! desktop's. Rebuilt whenever the colors change.

use gtk::gdk;
use rio_backend::config::Config;
use std::cell::RefCell;

/// Layout that doesn't depend on the colors.
const BASE: &str = "
window.rio-translucent { background-color: transparent; }

/* The titlebar and the terminal are one surface. */
.rio-header {
    background-color: @headerbar_bg_color;
    color: @headerbar_fg_color;
    min-height: 40px;
    padding: 0 6px;
}
.rio-header:backdrop { background-color: @headerbar_backdrop_color; }
.rio-header:backdrop > splitbutton,
.rio-header:backdrop > menubutton { filter: opacity(0.6); }

/* Tabs live in the header bar: no bar of their own. */
.rio-header tabbar .box,
tabbar.rio-tabs .box {
    background: none;
    box-shadow: none;
}
.rio-header tabbar tabbox {
    padding-top: 0;
    padding-bottom: 0;
}

/* A lone tab has no close button. Collapsed rather than faded:
   libadwaita fades it itself, and a faded one is still clickable. */
tabbar.rio-single-tab .tab-close-button {
    min-width: 0;
    min-height: 0;
    margin: 0;
    padding: 0;
    border: none;
    opacity: 0;
}
tabbar.rio-single-tab .tab-close-button > image {
    -gtk-icon-size: 1px;
    min-width: 0;
    min-height: 0;
}

/* The search bar floats over the terminal, as a card. */
searchbar.rio-search > revealer > box {
    margin: 8px 12px;
    padding: 6px 6px 6px 10px;
    border: none;
    border-radius: 12px;
    background-color: @popover_bg_color;
    color: @popover_fg_color;
    box-shadow: 0 2px 8px 2px rgba(0, 0, 0, 0.25), 0 0 0 1px rgba(0, 0, 0, 0.08);
}
searchbar.rio-search entry { min-width: 220px; }

/* Splits: a hairline, not a handle. */
paned.rio-split > separator {
    min-width: 1px;
    min-height: 1px;
    background-color: alpha(@headerbar_fg_color, 0.15);
}
";

thread_local! {
    static PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

/// Style the chrome after `config`'s colors.
pub fn apply(config: &Config) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let css = format!("{}{BASE}", colors(config));
    PROVIDER.with(|cell| {
        let mut cell = cell.borrow_mut();
        let provider = cell.get_or_insert_with(|| {
            let provider = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            provider
        });
        // `load_from_string` replaced it in GTK 4.12, past the 4.6 baseline.
        #[allow(deprecated)]
        provider.load_from_data(&css);
    });
}

fn colors(config: &Config) -> String {
    let colors = &config.colors;
    let bg = colors.background.0;
    let fg = colors.foreground;
    let alpha = config.window.opacity.clamp(0.0, 1.0);
    // Tinted 6% toward the foreground: the chrome sits a step above the
    // terminal without a border between them.
    let raised = mix(bg, fg, 0.06);
    format!(
        "
@define-color window_bg_color {bg_css};
@define-color window_fg_color {fg_css};
@define-color view_bg_color {bg_css};
@define-color view_fg_color {fg_css};
@define-color headerbar_bg_color {header_css};
@define-color headerbar_backdrop_color {header_css};
@define-color headerbar_fg_color {fg_css};
@define-color headerbar_border_color {fg_css};
@define-color headerbar_shade_color transparent;
",
        bg_css = rgba(bg, 1.0),
        fg_css = rgba(fg, 1.0),
        header_css = rgba(raised, alpha),
    )
}

fn rgba(c: [f32; 4], alpha: f32) -> String {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "rgba({}, {}, {}, {alpha:.3})",
        byte(c[0]),
        byte(c[1]),
        byte(c[2])
    )
}

fn mix(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        1.0,
    ]
}
