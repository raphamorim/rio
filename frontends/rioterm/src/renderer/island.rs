// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.
//
// island.rs was originally retired from boo editor
// which is licensed under MIT license.

use crate::context::ContextManager;
use crate::renderer::helpers::spring::Spring;
use rio_backend::event::{EventProxy, ProgressReport, ProgressState};
use rio_backend::sugarloaf::text::DrawOpts;
use rio_backend::sugarloaf::{Attributes, Sugarloaf};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::time::{Duration, Instant};

pub const ISLAND_HEIGHT: f32 = 38.0;
const PROGRESS_BAR_HEIGHT: f32 = 3.0;

/// A bar with no report for this long is dismissed.
pub const PROGRESS_BAR_TIMEOUT: Duration = Duration::from_secs(15);
/// One sweep of the indeterminate block across the window.
const PROGRESS_BOUNCE_MS: u128 = 1200;
/// Indeterminate block length, in percent of the window width.
const PROGRESS_BOUNCE_LEN: f32 = 25.0;
/// How long the bar takes to ease into a new length or position.
const PROGRESS_EASE_SECS: f32 = 0.2;
const TITLE_FONT_SIZE: f32 = 12.0;

const TAB_PADDING_X: f32 = 27.0;
const TAB_GAP: f32 = 6.0;
const TAB_INSET_Y: f32 = 7.0;
const TAB_RADIUS: f32 = 6.0;
const TITLE_ELLIPSIS: char = '…';
/// Bell dot for tabs that rang while in the background, and the gap
/// between it and the tab title. A dot, not a glyph: the UI text layer
/// resolves one font per run, so a bell glyph exists only where an
/// emoji font is installed and resolvable, while a dot renders
/// identically everywhere. Drawn at rect order 1: the tab backgrounds
/// are submitted at order 0 AFTER the title pass, so a same-order dot
/// would be painted over and invisible in every multi-tab strip.
const BELL_DOT_SIZE: f32 = 6.0;
const BELL_DOT_ORDER: u8 = 1;
const BELL_GAP: f32 = 4.0;
const DRAG_THRESHOLD: f32 = 4.0;
const DRAG_ANIMATION_LENGTH: f32 = 0.15;
const DRAG_MAX_DT: f32 = 0.05;
const ISLAND_MARGIN_RIGHT: f32 = 8.0;

/// Color picker constants
const PICKER_SWATCH_SIZE: f32 = 18.0;
const PICKER_SWATCH_GAP: f32 = 4.0;
const PICKER_PADDING: f32 = 6.0;
const PICKER_INPUT_HEIGHT: f32 = 26.0;
const PICKER_INPUT_FONT_SIZE: f32 = 12.0;
const PICKER_INPUT_MARGIN_TOP: f32 = 8.0;
const PICKER_TOP_PADDING: f32 = 4.0;
const PICKER_HEIGHT: f32 = PICKER_TOP_PADDING
    + PICKER_SWATCH_SIZE
    + PICKER_PADDING * 2.0
    + PICKER_INPUT_MARGIN_TOP
    + PICKER_INPUT_HEIGHT
    + PICKER_PADDING;
const PICKER_COLORS: [[f32; 4]; 6] = [
    // red
    [0.86, 0.26, 0.27, 1.0],
    // orange
    [0.90, 0.57, 0.22, 1.0],
    // yellow
    [0.85, 0.78, 0.25, 1.0],
    // green
    [0.34, 0.70, 0.38, 1.0],
    // blue
    [0.30, 0.55, 0.85, 1.0],
    // purple
    [0.68, 0.40, 0.80, 1.0],
];

/// Left margin on macOS to account for traffic light buttons
#[cfg(target_os = "macos")]
const ISLAND_MARGIN_LEFT_MACOS: f32 = 76.0;

const CLOSE_MARGIN_RIGHT: f32 = 14.0;
const CLOSE_GLYPH_HALF: f32 = 3.5;
const CLOSE_MIN_ISLAND_WIDTH: f32 = 64.0;
const CLOSE_HOVER_HALF: f32 = 10.0;
const CLOSE_HOVER_CORNER_RADIUS: f32 = 5.0;
const CLOSE_HIT_HALF_WIDTH: f32 = 10.0;
const CLOSE_ALPHA_IDLE: f32 = 0.55;
const CLOSE_ALPHA_HOVER: f32 = 0.95;
const CLOSE_STROKE_WIDTH: f32 = 1.2;
const INACTIVE_CUSTOM_MUTE: f32 = 0.55;

/// Strip width kept free after the last tab for the new-tab button.
const NEW_TAB_SLOT_WIDTH: f32 = 32.0;
const NEW_TAB_HALF: f32 = 12.0;
const NEW_TAB_GLYPH_HALF: f32 = 5.0;
/// Minimize, maximize and close, drawn where the system's title bar has them
/// when the strip stands in for it on Windows.
pub const WINDOW_BUTTON_WIDTH: f32 = 46.0;
const WINDOW_BUTTON_GLYPH_HALF: f32 = 5.0;
const WINDOW_BUTTON_STROKE_WIDTH: f32 = 1.0;
const WINDOW_BUTTON_CLOSE_HOVER: [f32; 4] = [0.77, 0.17, 0.11, 1.0];
/// The window icon at the left end of that strip, and the room it takes.
#[cfg(target_os = "windows")]
pub const WINDOW_ICON_SIZE: f32 = 16.0;
#[cfg(target_os = "windows")]
pub const WINDOW_ICON_X: f32 = 12.0;
#[cfg(not(target_os = "macos"))]
pub const WINDOW_ICON_SLOT_WIDTH: f32 = 36.0;
/// Strip kept free of tabs before the window buttons, to drag the window by.
const WINDOW_DRAG_WIDTH: f32 = 40.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum WindowButton {
    Minimize,
    Maximize,
    Close,
}

const WINDOW_BUTTONS: [WindowButton; 3] = [
    WindowButton::Minimize,
    WindowButton::Maximize,
    WindowButton::Close,
];
const WINDOW_BUTTONS_WIDTH: f32 = WINDOW_BUTTON_WIDTH * WINDOW_BUTTONS.len() as f32;

/// The window button at `x`, in a strip of `strip_width` (both logical).
fn window_button_at(strip_width: f32, x: f32) -> Option<WindowButton> {
    let offset = x - (strip_width - WINDOW_BUTTONS_WIDTH);
    (offset >= 0.0)
        .then(|| WINDOW_BUTTONS.get((offset / WINDOW_BUTTON_WIDTH) as usize))
        .flatten()
        .copied()
}

/// How far the default inactive title sits from the background toward
/// white (dark themes) or black (light themes).
const INACTIVE_TITLE_ALPHA: f32 = 0.65;

struct TabDrag {
    // Index of the dragged tab, follows the tab as it reorders.
    tab_index: usize,
    // Mouse x at press (unscaled), for the drag threshold.
    press_x: f32,
    // press_x − tab_left_x, keeps the grab point under the cursor.
    grab_offset: f32,
    // Latest unscaled mouse x.
    current_x: f32,
    // True once movement exceeded `DRAG_THRESHOLD`.
    started: bool,
}

fn fit_title_to_width<'a>(
    sugarloaf: &mut Sugarloaf,
    title: &'a str,
    max_width: f32,
) -> Cow<'a, str> {
    let attrs = Attributes::default();
    fit_title_with_widths(title, max_width, |c| {
        sugarloaf.char_advance(c, attrs, TITLE_FONT_SIZE)
    })
}

fn fit_title_with_widths<'a>(
    title: &'a str,
    max_width: f32,
    mut char_width: impl FnMut(char) -> f32,
) -> Cow<'a, str> {
    let suffix_width = char_width(TITLE_ELLIPSIS);

    // `truncate_ix` tracks the last byte offset at which the prefix so
    // far still has room for the suffix. Updated before adding the next
    // char's width so the moment we detect overflow we already know
    // where to cut.
    let mut accumulated: f32 = 0.0;
    let mut truncate_ix: usize = 0;
    for (ix, c) in title.char_indices() {
        if accumulated + suffix_width <= max_width {
            truncate_ix = ix;
        }
        accumulated += char_width(c);
        if accumulated > max_width {
            let mut out = String::with_capacity(truncate_ix + TITLE_ELLIPSIS.len_utf8());
            out.push_str(&title[..truncate_ix]);
            out.push(TITLE_ELLIPSIS);
            return Cow::Owned(out);
        }
    }
    Cow::Borrowed(title)
}

#[derive(Clone, Copy, PartialEq)]
pub struct TabStripLayout {
    pub left_margin: f32,
    pub tab_width: f32,
    pub tabs_width: f32,
}

/// Compute the tab strip layout from the physical window width.
/// `max_tab_width` comes from `navigation.max-tab-width` (logical px).
/// `left_margin` and `reserved_right` are the logical widths kept free of
/// tabs at each end (`Island::left_margin`, `Island::reserved_right`).
pub fn tab_strip_layout(
    window_width: f32,
    scale_factor: f32,
    num_tabs: usize,
    max_tab_width: f32,
    left_margin: f32,
    reserved_right: f32,
) -> TabStripLayout {
    let available_width = (window_width / scale_factor)
        - ISLAND_MARGIN_RIGHT
        - left_margin
        - reserved_right;
    let tab_width =
        (available_width / num_tabs.max(1) as f32).clamp(0.0, max_tab_width.max(0.0));
    TabStripLayout {
        left_margin,
        tab_width,
        tabs_width: tab_width * num_tabs as f32,
    }
}

struct IslandFills {
    inactive: [f32; 4],
    active: [f32; 4],
    outline: Option<[f32; 4]>,
    close_hover: [f32; 4],
}

#[inline]
fn is_light(bg: [f32; 4]) -> bool {
    0.2126 * bg[0] + 0.7152 * bg[1] + 0.0722 * bg[2] > 0.5
}

/// Inactive title color when `colors.tabs` is unset: a muted tone of the
/// window background, readable on it whether the theme is dark or light.
fn default_inactive_text_color(bg: [f32; 4]) -> [f32; 4] {
    let tone = if is_light(bg) { 0.0 } else { 1.0 };
    let mut color = over(bg, [tone, tone, tone, INACTIVE_TITLE_ALPHA]);
    color[3] = 1.0;
    color
}

fn island_fills(bg: [f32; 4]) -> IslandFills {
    if is_light(bg) {
        IslandFills {
            inactive: [0.0, 0.0, 0.0, 0.08],
            active: [1.0, 1.0, 1.0, 0.92],
            outline: Some([0.0, 0.0, 0.0, 0.14]),
            close_hover: [0.0, 0.0, 0.0, 0.09],
        }
    } else {
        IslandFills {
            inactive: [1.0, 1.0, 1.0, 0.08],
            active: [1.0, 1.0, 1.0, 0.18],
            outline: None,
            close_hover: [1.0, 1.0, 1.0, 0.14],
        }
    }
}

#[inline]
fn over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let a = src[3];
    [
        src[0] * a + dst[0] * (1.0 - a),
        src[1] * a + dst[1] * (1.0 - a),
        src[2] * a + dst[2] * (1.0 - a),
        dst[3],
    ]
}

#[allow(clippy::too_many_arguments)]
fn draw_island(
    sugarloaf: &mut Sugarloaf,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    fill: [f32; 4],
    outline: Option<[f32; 4]>,
    punch: Option<[f32; 4]>,
    order: u8,
) {
    match outline {
        Some(ring) => {
            sugarloaf.rounded_rect(None, x, y, w, h, ring, 0.05, radius, order);
            let fw = (w - 2.0).max(0.0);
            let fh = (h - 2.0).max(0.0);
            let fr = (radius - 1.0).clamp(0.0, fw.min(fh) / 2.0);
            if let Some(bg) = punch {
                sugarloaf.rounded_rect(
                    None,
                    x + 1.0,
                    y + 1.0,
                    fw,
                    fh,
                    bg,
                    0.05,
                    fr,
                    order,
                );
            }
            sugarloaf.rounded_rect(None, x + 1.0, y + 1.0, fw, fh, fill, 0.05, fr, order);
        }
        None => sugarloaf.rounded_rect(None, x, y, w, h, fill, 0.05, radius, order),
    }
}

#[inline]
fn island_rect(slot_x: f32, tab_width: f32) -> (f32, f32, f32, f32, f32) {
    let x = slot_x + TAB_GAP / 2.0;
    let w = (tab_width - TAB_GAP).max(0.0);
    let y = TAB_INSET_Y;
    let h = ISLAND_HEIGHT - TAB_INSET_Y * 2.0;
    let radius = TAB_RADIUS.min(w / 2.0).min(h / 2.0);
    (x, y, w, h, radius)
}

/// How much width a lone tab's title may occupy, in logical pixels.
///
/// `window_width` is physical, as `render` receives it, while everything
/// drawn is logical, the same conversion `tab_strip_layout` makes.
#[inline]
fn single_title_budget(window_width: f32, scale_factor: f32, left_margin: f32) -> f32 {
    ((window_width / scale_factor)
        - left_margin
        - ISLAND_MARGIN_RIGHT
        - TAB_PADDING_X * 2.0)
        .max(0.0)
}

/// Where a lone tab's title starts: centred on the strip, but never far
/// enough left to sit under the traffic lights on macOS. Physical in,
/// logical out, as above.
#[inline]
fn single_title_x(
    window_width: f32,
    scale_factor: f32,
    text_width: f32,
    left_margin: f32,
) -> f32 {
    (((window_width / scale_factor) - text_width) / 2.0).max(left_margin + TAB_PADDING_X)
}

#[inline]
fn close_button_center(island_x: f32, island_w: f32) -> Option<f32> {
    (island_w >= CLOSE_MIN_ISLAND_WIDTH)
        .then_some(island_x + island_w - CLOSE_MARGIN_RIGHT)
}

#[inline]
fn close_button_center_x(layout: &TabStripLayout, tab_index: usize) -> Option<f32> {
    let slot_x = layout.left_margin + tab_index as f32 * layout.tab_width;
    let (ix, _, iw, _, _) = island_rect(slot_x, layout.tab_width);
    close_button_center(ix, iw)
}

#[inline]
pub fn close_button_hit(
    layout: &TabStripLayout,
    tab_index: usize,
    x_unscaled: f32,
) -> bool {
    close_button_center_x(layout, tab_index)
        .is_some_and(|cx| (x_unscaled - cx).abs() <= CLOSE_HIT_HALF_WIDTH)
}

/// Center of the new-tab button, right after the last tab.
#[inline]
fn new_tab_button_center_x(layout: &TabStripLayout) -> f32 {
    layout.left_margin + layout.tabs_width + NEW_TAB_SLOT_WIDTH / 2.0
}

#[inline]
pub fn new_tab_button_hit(layout: &TabStripLayout, x_unscaled: f32) -> bool {
    (x_unscaled - new_tab_button_center_x(layout)).abs() <= NEW_TAB_HALF
}

fn draw_new_tab_button(
    sugarloaf: &mut Sugarloaf,
    cx: f32,
    color: [f32; 4],
    hover_fill: Option<[f32; 4]>,
) {
    let cy = ISLAND_HEIGHT / 2.0;
    if let Some(fill) = hover_fill {
        sugarloaf.rounded_rect(
            None,
            cx - NEW_TAB_HALF,
            cy - NEW_TAB_HALF,
            NEW_TAB_HALF * 2.0,
            NEW_TAB_HALF * 2.0,
            fill,
            0.05,
            TAB_RADIUS,
            1,
        );
    }
    let r = NEW_TAB_GLYPH_HALF;
    let alpha = if hover_fill.is_some() {
        CLOSE_ALPHA_HOVER
    } else {
        CLOSE_ALPHA_IDLE
    };
    let color = [color[0], color[1], color[2], color[3] * alpha];
    for (x1, y1, x2, y2) in [(cx - r, cy, cx + r, cy), (cx, cy - r, cx, cy + r)] {
        sugarloaf.line(x1, y1, x2, y2, CLOSE_STROKE_WIDTH, 0.0, color, 2);
    }
}

fn draw_close_button(
    sugarloaf: &mut Sugarloaf,
    cx: f32,
    color: [f32; 4],
    hover: bool,
    order: u8,
) {
    let cy = ISLAND_HEIGHT / 2.0;
    let r = CLOSE_GLYPH_HALF;
    let alpha = if hover {
        CLOSE_ALPHA_HOVER
    } else {
        CLOSE_ALPHA_IDLE
    };
    let color = [color[0], color[1], color[2], color[3] * alpha];
    sugarloaf.line(
        cx - r,
        cy - r,
        cx + r,
        cy + r,
        CLOSE_STROKE_WIDTH,
        0.0,
        color,
        order,
    );
    sugarloaf.line(
        cx - r,
        cy + r,
        cx + r,
        cy - r,
        CLOSE_STROKE_WIDTH,
        0.0,
        color,
        order,
    );
}

/// Fill percentage drawn for a report, or `None` for the bouncing block.
/// Pause without a value reads as complete; Set and Error without one bounce.
fn progress_fill(state: ProgressState, value: Option<u8>) -> Option<f32> {
    match (state, value) {
        (ProgressState::Indeterminate | ProgressState::Remove, _) => None,
        (_, Some(v)) => Some(v as f32),
        (ProgressState::Pause, None) => Some(100.0),
        (_, None) => None,
    }
}

/// Left edge of the bouncing block, in percent of the window width, at
/// `elapsed` into the bounce. Eases in and out at each end.
fn bounce_x(elapsed: Duration) -> f32 {
    let ms = elapsed.as_millis() % (2 * PROGRESS_BOUNCE_MS);
    let t = ms as f32 / PROGRESS_BOUNCE_MS as f32;
    let t = if t <= 1.0 { t } else { 2.0 - t };
    t * t * (3.0 - 2.0 * t) * (100.0 - PROGRESS_BOUNCE_LEN)
}

pub struct Island {
    pub hide_if_single: bool,
    /// Cap on tab width in logical px (`navigation.max-tab-width`).
    pub max_tab_width: f32,
    /// `navigation.new-tab-button`
    pub new_tab_button: bool,
    /// `colors.tabs`; `None` derives it from the window background.
    pub inactive_text_color: Option<[f32; 4]>,
    pub active_text_color: [f32; 4],
    /// Current progress bar state
    progress_state: Option<ProgressState>,
    /// Current progress value (0-100)
    progress_value: Option<u8>,
    /// When the bar started bouncing. Kept while it keeps bouncing, so the
    /// animation phase is not yanked back to zero by repeated identical
    /// OSC 9;4 reports (issue #1509).
    progress_started_at: Option<Instant>,
    /// Last time we saw an OSC 9;4 report — bumped on every report, used by
    /// the stale-bar dismissal timer. Decoupled from `progress_started_at`
    /// for the same reason.
    progress_last_seen: Option<Instant>,
    /// Dismissed (OSC 9;4;0 or timeout): the state is kept until the bar has
    /// eased down to nothing, so it leaves gradually instead of blinking off.
    progress_exiting: bool,
    /// Target bar length in percent of the window width.
    progress_len_target: f32,
    /// Offset of the drawn length from `progress_len_target`, eased to zero.
    progress_len: Spring,
    /// Offset of the drawn left edge from where the state puts it, eased to
    /// zero.
    progress_x: Spring,
    /// Timestamp of the last progress spring advance, for per-frame dt.
    progress_last_frame: Instant,
    /// Progress bar color
    pub progress_bar_color: [f32; 4],
    /// Progress bar error color
    pub progress_bar_error_color: [f32; 4],
    /// Which tab has the color picker open (None = closed)
    color_picker_tab: Option<usize>,
    /// Current rename input text while picker is open
    rename_input: String,
    /// Caret blink timer
    rename_caret_time: Instant,
    /// In-progress tab drag (reorder by dragging)
    drag: Option<TabDrag>,
    /// Per-tab x-offset springs: displaced tabs sliding into their slot
    /// and the released tab settling after a drag. Keyed by tab index.
    slide_springs: FxHashMap<usize, Spring>,
    /// Timestamp of the last spring advance, for per-frame dt.
    last_anim_frame: Instant,
    /// Cursor is over the active island's close button — draws the
    /// hover backdrop. Updated on every cursor move by `Screen`.
    close_hover: bool,
    /// Cursor is over the new-tab button, tracked like `close_hover`.
    new_tab_hover: bool,
    /// The strip is the window's title bar and draws its buttons.
    pub window_buttons: bool,
    /// The maximize button restores the window instead.
    pub window_maximized: bool,
    window_button_hover: Option<WindowButton>,
}

impl Island {
    pub fn new(
        inactive_text_color: Option<[f32; 4]>,
        active_text_color: [f32; 4],
        hide_if_single: bool,
        max_tab_width: f32,
        new_tab_button: bool,
    ) -> Self {
        Self {
            hide_if_single,
            max_tab_width,
            new_tab_button,
            inactive_text_color,
            active_text_color,
            progress_state: None,
            progress_value: None,
            progress_started_at: None,
            progress_last_seen: None,
            progress_exiting: false,
            progress_len_target: 0.0,
            progress_len: Spring::new(),
            progress_x: Spring::new(),
            progress_last_frame: Instant::now(),
            // Default progress bar color (blue-ish)
            progress_bar_color: [0.3, 0.6, 1.0, 1.0],
            // Default error color (red-ish)
            progress_bar_error_color: [1.0, 0.3, 0.3, 1.0],
            color_picker_tab: None,
            rename_input: String::new(),
            rename_caret_time: Instant::now(),
            drag: None,
            slide_springs: FxHashMap::default(),
            last_anim_frame: Instant::now(),
            close_hover: false,
            new_tab_hover: false,
            window_buttons: false,
            window_maximized: false,
            window_button_hover: None,
        }
    }

    /// Set whether the cursor hovers the active island's close button.
    /// Returns true when the state changed (the caller redraws).
    pub fn set_close_hover(&mut self, hover: bool) -> bool {
        let changed = self.close_hover != hover;
        self.close_hover = hover;
        changed
    }

    /// Same as `set_close_hover`, for the new-tab button.
    pub fn set_new_tab_hover(&mut self, hover: bool) -> bool {
        let changed = self.new_tab_hover != hover;
        self.new_tab_hover = hover;
        changed
    }

    /// Same as `set_close_hover`, for the window button at logical `x`.
    pub fn set_window_button_hover(&mut self, strip_width: f32, x: Option<f32>) -> bool {
        let hover = x
            .filter(|_| self.window_buttons)
            .and_then(|x| window_button_at(strip_width, x));
        let changed = self.window_button_hover != hover;
        self.window_button_hover = hover;
        changed
    }

    /// Logical width at the left end of the strip that tabs don't use: the
    /// traffic lights on macOS, the window icon when the strip has it.
    #[inline]
    pub fn left_margin(&self) -> f32 {
        #[cfg(target_os = "macos")]
        let margin = ISLAND_MARGIN_LEFT_MACOS;
        #[cfg(not(target_os = "macos"))]
        let margin = if self.window_buttons {
            WINDOW_ICON_SLOT_WIDTH
        } else {
            0.0
        };
        margin
    }

    /// Logical width at the right end of the strip that tabs don't use.
    #[inline]
    pub fn reserved_right(&self) -> f32 {
        self.new_tab_slot_width() + self.window_buttons_width()
    }

    #[inline]
    pub fn new_tab_slot_width(&self) -> f32 {
        if self.new_tab_button {
            NEW_TAB_SLOT_WIDTH
        } else {
            0.0
        }
    }

    #[inline]
    fn window_buttons_width(&self) -> f32 {
        if self.window_buttons {
            WINDOW_DRAG_WIDTH + WINDOW_BUTTONS_WIDTH
        } else {
            0.0
        }
    }

    /// Draw the window buttons, if the strip has them, over `bg`.
    pub fn render_window_buttons(
        &self,
        sugarloaf: &mut Sugarloaf,
        strip_width: f32,
        bg: [f32; 4],
    ) {
        if !self.window_buttons {
            return;
        }
        let tone = if is_light(bg) { 0.0 } else { 1.0 };
        let cy = ISLAND_HEIGHT / 2.0;
        let r = WINDOW_BUTTON_GLYPH_HALF;
        for (i, button) in WINDOW_BUTTONS.into_iter().enumerate() {
            let x = strip_width - WINDOW_BUTTONS_WIDTH + i as f32 * WINDOW_BUTTON_WIDTH;
            let cx = x + WINDOW_BUTTON_WIDTH / 2.0;
            let hovered = self.window_button_hover == Some(button);
            let mut color = [tone, tone, tone, 0.9];
            if hovered {
                let fill = if button == WindowButton::Close {
                    color = [1.0; 4];
                    WINDOW_BUTTON_CLOSE_HOVER
                } else {
                    island_fills(bg).close_hover
                };
                sugarloaf.rect(
                    None,
                    x,
                    0.0,
                    WINDOW_BUTTON_WIDTH,
                    ISLAND_HEIGHT,
                    fill,
                    0.0,
                    1,
                );
            }
            let mut line = |x1: f32, y1: f32, x2: f32, y2: f32| {
                sugarloaf.line(x1, y1, x2, y2, WINDOW_BUTTON_STROKE_WIDTH, 0.0, color, 2);
            };
            match button {
                WindowButton::Minimize => line(cx - r, cy, cx + r, cy),
                WindowButton::Maximize => {
                    // Restore: a smaller square with another one behind it.
                    let inset = if self.window_maximized { 2.0 } else { 0.0 };
                    let (left, top) = (cx - r, cy - r + inset);
                    let (right, bottom) = (cx + r - inset, cy + r);
                    line(left, top, right, top);
                    line(right, top, right, bottom);
                    line(right, bottom, left, bottom);
                    line(left, bottom, left, top);
                    if self.window_maximized {
                        line(left + inset, cy - r, cx + r, cy - r);
                        line(cx + r, cy - r, cx + r, bottom - inset);
                    }
                }
                WindowButton::Close => {
                    line(cx - r, cy - r, cx + r, cy + r);
                    line(cx - r, cy + r, cx + r, cy - r);
                }
            }
        }
    }

    /// Whether a lone tab is drawn as a centred title instead of a tab.
    #[inline]
    pub fn lone_title(&self, num_tabs: usize) -> bool {
        num_tabs == 1 && !self.new_tab_button
    }

    pub fn update_colors(
        &mut self,
        inactive_text_color: Option<[f32; 4]>,
        active_text_color: [f32; 4],
    ) {
        self.inactive_text_color = inactive_text_color;
        self.active_text_color = active_text_color;
    }

    /// Update the progress bar state from an OSC 9;4 report.
    ///
    /// The drawn bar eases from wherever it is toward the new report, so
    /// appearing, value changes, state switches and dismissal never pop.
    /// `progress_last_seen` is bumped on every (non-Remove) report so the
    /// stale-bar dismissal timer keeps the bar alive while the TUI is
    /// actively reporting. `progress_started_at` is kept while the bar
    /// keeps bouncing, so a TUI sending the same `OSC 9;4;3` every 100 ms
    /// (issue #1509) doesn't yank the animation phase back to zero.
    pub fn set_progress_report(&mut self, report: ProgressReport) {
        if report.state == ProgressState::Remove {
            self.begin_progress_exit();
            return;
        }

        let now = Instant::now();
        self.wake_progress_clock(now);
        self.progress_last_seen = Some(now);
        self.progress_exiting = false;
        self.progress_state = Some(report.state);
        self.progress_value = report.progress;

        match progress_fill(report.state, report.progress) {
            Some(fill) => {
                if let Some(started_at) = self.progress_started_at.take() {
                    self.progress_x.position +=
                        bounce_x(now.saturating_duration_since(started_at));
                }
                self.retarget_progress_len(fill);
            }
            None => {
                self.progress_started_at.get_or_insert(now);
                self.retarget_progress_len(PROGRESS_BOUNCE_LEN);
            }
        }
    }

    /// Move the length target while keeping the drawn length where it is,
    /// so the bar eases into the new length. Motion away from the new target
    /// is dropped, so a dismissed bar never grows on before it shrinks.
    fn retarget_progress_len(&mut self, target: f32) {
        let len = &mut self.progress_len;
        len.position += self.progress_len_target - target;
        if len.position * len.velocity > 0.0 {
            len.velocity = 0.0;
        }
        self.progress_len_target = target;
    }

    /// Restart the frame clock when the bar was idle, so the first frame of
    /// a new animation doesn't count the idle time.
    fn wake_progress_clock(&mut self, now: Instant) {
        if !self.progress_animating() {
            self.progress_last_frame = now;
        }
    }

    /// Start easing the bar down to nothing. Idempotent: a repeated dismissal
    /// (or the timeout firing every frame) must not restart the animation.
    fn begin_progress_exit(&mut self) {
        if self.progress_state.is_some() && !self.progress_exiting {
            self.wake_progress_clock(Instant::now());
            self.progress_exiting = true;
            self.retarget_progress_len(0.0);
        }
    }

    fn clear_progress(&mut self) {
        self.progress_state = None;
        self.progress_value = None;
        self.progress_started_at = None;
        self.progress_last_seen = None;
        self.progress_exiting = false;
        self.progress_len_target = 0.0;
        self.progress_len.reset();
        self.progress_x.reset();
    }

    fn progress_animating(&self) -> bool {
        self.progress_started_at.is_some()
            || self.progress_exiting
            || self.progress_len.position != 0.0
            || self.progress_x.position != 0.0
    }

    /// Check if the island needs continuous rendering (for animations)
    pub fn needs_redraw(&self) -> bool {
        // A held drag doesn't need continuous frames: the floating tab
        // only moves on CursorMoved (which requests its own redraws);
        // only the slide springs animate between input events.
        self.progress_animating() || !self.slide_springs.is_empty()
    }

    /// Arm a tab drag at mouse press. The drag only `started`s once the
    /// pointer moves past `DRAG_THRESHOLD`.
    pub fn start_drag(&mut self, tab_index: usize, grab_offset: f32, x: f32) {
        self.drag = Some(TabDrag {
            tab_index,
            press_x: x,
            grab_offset,
            current_x: x,
            started: false,
        });
    }

    /// Feed a mouse move into the armed drag. Returns `true` once the
    /// drag is active (threshold exceeded).
    pub fn update_drag(&mut self, x: f32) -> bool {
        match self.drag.as_mut() {
            Some(drag) => {
                drag.current_x = x;
                if !drag.started && (x - drag.press_x).abs() > DRAG_THRESHOLD {
                    drag.started = true;
                }
                drag.started
            }
            None => false,
        }
    }

    /// Whether a drag is armed or active.
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Index of the dragged tab, if a drag is active.
    pub fn drag_index(&self) -> Option<usize> {
        self.drag
            .as_ref()
            .filter(|d| d.started)
            .map(|d| d.tab_index)
    }

    /// Left edge of the floating (dragged) tab, clamped to the tabs
    /// region (`left_margin..left_margin + tabs_width`) — the empty
    /// chrome beyond the last slot is not a valid drop area.
    fn drag_floating_left(&self, layout: &TabStripLayout) -> Option<f32> {
        let drag = self.drag.as_ref().filter(|d| d.started)?;
        let left = drag.current_x - drag.grab_offset;
        // `.max(0.0)` keeps the clamp range valid (min ≤ max) even if a
        // pathologically narrow window makes tabs_width < tab_width.
        let max_left =
            layout.left_margin + (layout.tabs_width - layout.tab_width).max(0.0);
        Some(left.clamp(layout.left_margin, max_left))
    }

    /// Center x of the floating tab — the reference point that decides
    /// which slot the drag targets.
    pub fn drag_center(&self, layout: &TabStripLayout) -> Option<f32> {
        self.drag_floating_left(layout)
            .map(|left| left + layout.tab_width / 2.0)
    }

    /// Finish a drag: seed a settle spring from the floating position
    /// into the slot so the tab slides into place.
    pub fn end_drag(&mut self, layout: &TabStripLayout) {
        if let (Some(floating_left), Some(drag)) = (
            self.drag_floating_left(layout),
            self.drag.as_ref().filter(|d| d.started),
        ) {
            let slot_x = layout.left_margin + drag.tab_index as f32 * layout.tab_width;
            let offset = floating_left - slot_x;
            if offset.abs() > 0.01 {
                let spring = self
                    .slide_springs
                    .entry(drag.tab_index)
                    .or_insert_with(Spring::new);
                spring.position = offset;
            }
        }
        self.drag = None;
    }

    /// Drop an armed/active drag without any settle animation.
    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    /// New index of tab `i` after the tab at `from` rotated to `to`.
    fn remap_index(i: usize, from: usize, to: usize) -> usize {
        if i == from {
            to
        } else if from < to && i > from && i <= to {
            i - 1
        } else if to < from && i >= to && i < from {
            i + 1
        } else {
            i
        }
    }

    /// Re-key all per-tab-index state after the tab at `from` moved to
    /// `to` (rotate semantics, matching
    /// `ContextManager::move_current_tab_to`), then seed slide springs
    /// on the displaced tabs so they animate into their new slot.
    pub fn remap_tab_move(&mut self, from: usize, to: usize, tab_width: f32) {
        if from == to {
            return;
        }

        self.slide_springs = self
            .slide_springs
            .drain()
            .map(|(i, v)| (Self::remap_index(i, from, to), v))
            .collect();
        if let Some(picker) = self.color_picker_tab {
            self.color_picker_tab = Some(Self::remap_index(picker, from, to));
        }
        if let Some(ref mut drag) = self.drag {
            drag.tab_index = Self::remap_index(drag.tab_index, from, to);
        }

        // Displaced tabs shifted one slot away from `from` toward `to`'s
        // side; seed (or accumulate into) a spring so each one starts at
        // its old x and slides to the new slot. The moved tab itself ends
        // at `to`, which both ranges exclude — while dragging it floats,
        // and on a keyboard move it jumps (no old position to animate
        // from that wouldn't fight the selection change).
        let (range, delta) = if from < to {
            // Tabs at from+1..=to moved left by one: now at from..to.
            (from..to, tab_width)
        } else {
            // Tabs at to..from moved right by one: now at to+1..=from.
            (to + 1..from + 1, -tab_width)
        };
        for i in range {
            let spring = self.slide_springs.entry(i).or_insert_with(Spring::new);
            spring.position += delta;
        }
    }

    /// Re-key per-tab state after tabs `a` and `b` swapped places —
    /// `ContextManager::move_current_to_prev/next` semantics, which swap
    /// (including the wrap-around end-to-end case) instead of rotating.
    /// Adjacent swaps get slide springs; wrap-around jumps don't (a
    /// full-bar slide reads as glitch, not motion).
    pub fn remap_tab_swap(&mut self, a: usize, b: usize, tab_width: f32) {
        if a == b {
            return;
        }

        let swap_key = |i: usize| {
            if i == a {
                b
            } else if i == b {
                a
            } else {
                i
            }
        };
        self.slide_springs = self
            .slide_springs
            .drain()
            .map(|(i, v)| (swap_key(i), v))
            .collect();
        if let Some(picker) = self.color_picker_tab {
            self.color_picker_tab = Some(swap_key(picker));
        }

        if a.abs_diff(b) == 1 {
            let delta = (b as f32 - a as f32) * tab_width;
            let spring = self.slide_springs.entry(a).or_insert_with(Spring::new);
            spring.position += delta;
            let spring = self.slide_springs.entry(b).or_insert_with(Spring::new);
            spring.position -= delta;
        }
    }

    /// Check if the progress bar should be auto-dismissed due to timeout.
    /// Uses `progress_last_seen` (heartbeat), not `progress_started_at`, so
    /// a long-running TUI that keeps reporting stays visible.
    fn check_progress_timeout(&mut self) {
        if let Some(last_seen) = self.progress_last_seen {
            if last_seen.elapsed() >= PROGRESS_BAR_TIMEOUT {
                self.begin_progress_exit();
            }
        }
    }

    /// Advance the progress animation to `now` and return the state plus the
    /// drawn span (left edge, length) in percent of the window width.
    fn progress_span(&mut self, now: Instant) -> Option<(ProgressState, f32, f32)> {
        self.check_progress_timeout();

        let dt = now
            .saturating_duration_since(self.progress_last_frame)
            .as_secs_f32()
            .min(DRAG_MAX_DT);
        self.progress_last_frame = now;
        self.progress_len.update(dt, PROGRESS_EASE_SECS);
        self.progress_x.update(dt, PROGRESS_EASE_SECS);
        if self.progress_exiting && self.progress_len.position == 0.0 {
            self.clear_progress();
        }
        let state = self.progress_state?;

        // Phase is anchored to `progress_started_at` (kept while bouncing);
        // using `progress_last_seen` here would freeze the block at position
        // 0 for any TUI that heartbeats its OSC 9;4;3 faster than the bounce.
        // (Issue #1509.)
        let x = self
            .progress_started_at
            .map_or(0.0, |t| bounce_x(now.saturating_duration_since(t)))
            + self.progress_x.position;
        let len = self.progress_len_target + self.progress_len.position;
        let left = x.max(0.0);
        let right = (x + len).min(100.0);
        Some((state, left, (right - left).max(0.0)))
    }

    /// Render the progress bar below the tab strip, or at the top when hidden.
    fn render_progress_bar(
        &mut self,
        sugarloaf: &mut Sugarloaf,
        window_width: f32,
        scale_factor: f32,
        y_position: f32,
    ) {
        let Some((state, left, len)) = self.progress_span(Instant::now()) else {
            return;
        };
        if len <= 0.0 {
            return;
        }

        let width = window_width / scale_factor;

        // Determine color based on state
        let color = match state {
            ProgressState::Error => self.progress_bar_error_color,
            _ => self.progress_bar_color,
        };

        sugarloaf.rect(
            None,
            width * left / 100.0,
            y_position,
            width * len / 100.0,
            PROGRESS_BAR_HEIGHT,
            color,
            0.0,
            0,
        );
    }

    /// Get the height of the island
    #[inline]
    pub fn height(&self) -> f32 {
        ISLAND_HEIGHT
    }

    /// Render tabs using equal-width layout
    #[inline]
    pub fn render(
        &mut self,
        sugarloaf: &mut Sugarloaf,
        dimensions: (f32, f32, f32),
        context_manager: &ContextManager<EventProxy>,
        bg_color: [f32; 4],
    ) {
        let (window_width, _window_height, scale_factor) = dimensions;
        let num_tabs = context_manager.len();
        let current_tab_index = context_manager.current_index();

        // Immediate-mode: no cached ids to hide. If we early-return
        // without drawing, the tabs just don't appear this frame.
        if self.hide_if_single && num_tabs == 1 {
            // No tab strip — drop any leftover drag/slide state so
            // `needs_redraw` doesn't keep frames alive for invisible
            // tabs.
            self.drag = None;
            self.slide_springs.clear();
            self.render_progress_bar(sugarloaf, window_width, scale_factor, 0.0);
            return;
        }

        // A lone tab cannot be reordered. A drag can only start with two or
        // more tabs, but one can outlive the second tab (its shell exits
        // mid-drag), and that would leave the lone tab floating.
        if num_tabs == 1 {
            self.drag = None;
            self.slide_springs.clear();
        }

        // A reorder that didn't come from this drag (tab closed via
        // shell exit, keyboard move) breaks the drag.tab_index ==
        // current_index invariant — drop the drag instead of floating
        // a phantom tab over the wrong slot.
        if self
            .drag
            .as_ref()
            .is_some_and(|d| d.tab_index != current_tab_index)
        {
            self.drag = None;
        }

        // Advance the slide springs (drag-reorder animation) by this
        // frame's dt; settled springs drop out of the map.
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_anim_frame)
            .as_secs_f32()
            .min(DRAG_MAX_DT);
        self.last_anim_frame = now;
        self.slide_springs
            .retain(|_, s| s.update(dt, DRAG_ANIMATION_LENGTH));

        let layout = tab_strip_layout(
            window_width,
            scale_factor,
            num_tabs,
            self.max_tab_width,
            self.left_margin(),
            self.reserved_right(),
        );
        let TabStripLayout {
            left_margin,
            tab_width,
            ..
        } = layout;

        // Starting from left edge (with margin on macOS for traffic lights)
        let mut x_position = left_margin;

        // Active drag: the dragged tab is skipped in the slot loop and
        // drawn floating (after the loop, on a higher layer) instead.
        let drag_index = self.drag_index();
        let floating_left = self.drag_floating_left(&layout);

        // Adaptive island fills, derived from the effective window bg
        // each frame so OSC 11 and theme changes stay coherent. The
        // strip itself keeps the plain window background — the islands
        // float directly on it, with no strip tint or border lines.
        let fills = island_fills(bg_color);
        let inactive_text_color = self
            .inactive_text_color
            .unwrap_or_else(|| default_inactive_text_color(bg_color));

        // Render each tab
        for tab_index in 0..num_tabs {
            // The dragged tab floats — drawn after the loop instead.
            if Some(tab_index) == drag_index {
                x_position += tab_width;
                continue;
            }

            let is_active = tab_index == current_tab_index;

            // Slot position plus any slide-spring offset (tab still
            // animating into its slot after a reorder).
            let tab_x = x_position
                + self
                    .slide_springs
                    .get(&tab_index)
                    .map_or(0.0, |s| s.position);

            // Get title for this tab, then truncate with a trailing
            // ellipsis so overflowing titles can't bleed into the next
            // tab or past the left edge (issue #1508).
            let raw_title = self.get_title_for_tab(context_manager, tab_index);
            if raw_title.is_empty() {
                x_position += tab_width;
                continue;
            }
            // Without the new-tab button, a lone tab has nothing to be
            // distinguished from, so it gets no island at all: just its
            // title, centred across the strip. That leaves the width of the
            // window to spend on the title, and no fill to carry a custom
            // colour, which moves to the text.
            let single = self.lone_title(num_tabs);
            // The window buttons narrow the strip that title is centred on.
            let title_strip_width =
                window_width - self.window_buttons_width() * scale_factor;

            let text_color = if single {
                match context_manager.custom_color(tab_index) {
                    Some(mut custom) => {
                        custom[3] = 1.0;
                        custom
                    }
                    None => self.active_text_color,
                }
            } else if is_active {
                self.active_text_color
            } else {
                inactive_text_color
            };

            let title_opts = DrawOpts {
                font_size: TITLE_FONT_SIZE,
                color: color_u8(text_color),
                ..DrawOpts::default()
            };

            // The bell mark is its own text run: the UI text layer resolves
            // a single font per draw from the run's first char, so gluing it
            // onto the title would shape the whole title in the emoji font.
            let bell = context_manager.bell(tab_index);
            let bell_width = if bell { BELL_DOT_SIZE + BELL_GAP } else { 0.0 };

            let max_text_width = if single {
                single_title_budget(title_strip_width, scale_factor, left_margin)
                    - bell_width
            } else {
                tab_width - TAB_PADDING_X * 2.0 - bell_width
            }
            .max(0.0);
            let title = fit_title_to_width(sugarloaf, &raw_title, max_text_width);

            // UI text always paints in a final pass above every rect,
            // so the floating tab's opaque background can't occlude
            // titles passing underneath it — skip a title once the
            // floating tab intrudes past the slot's text padding (the
            // widest a centered title can reach).
            let hidden_by_drag = floating_left.is_some_and(|fl| {
                let overlap = (tab_x + tab_width).min(fl + tab_width) - tab_x.max(fl);
                overlap > TAB_PADDING_X
            });

            if !hidden_by_drag {
                // Measure → centre → draw. Immediate mode, no cached
                // text_id bookkeeping. The bell mark and the title are
                // centred as one group.
                let text_width =
                    sugarloaf.text_mut().measure(&title, &title_opts) + bell_width;
                let text_x = if single {
                    single_title_x(
                        title_strip_width,
                        scale_factor,
                        text_width,
                        left_margin,
                    )
                } else {
                    tab_x + (tab_width - text_width) / 2.0
                };
                let text_y = (ISLAND_HEIGHT / 2.0) - (TITLE_FONT_SIZE / 2.);
                if bell {
                    // Centered on the title's lowercase body, not the strip:
                    // the em box hangs from `text_y` with its optical middle
                    // about two thirds down, so a strip-centered dot rides
                    // visibly high next to lowercase titles.
                    let dot_y =
                        text_y + TITLE_FONT_SIZE * (2.0 / 3.0) - BELL_DOT_SIZE / 2.0;
                    sugarloaf.rounded_rect(
                        None,
                        text_x,
                        dot_y,
                        BELL_DOT_SIZE,
                        BELL_DOT_SIZE,
                        text_color,
                        0.0,
                        BELL_DOT_SIZE / 2.0,
                        BELL_DOT_ORDER,
                    );
                }
                sugarloaf.text_mut().draw(
                    text_x + bell_width,
                    text_y,
                    &title,
                    &title_opts,
                );
            }

            // Nothing is drawn behind a lone title.
            if single {
                x_position += tab_width;
                continue;
            }

            // Rounded island for this tab. A custom color (picker /
            // color-automation) becomes the island fill: the active
            // tab keeps it vivid while inactive siblings are muted
            // toward the strip — a white "active" overlay would
            // bleach custom colors to pastel on light themes, so the
            // hierarchy is carried by the mute instead.
            let (ix, iy, iw, ih, radius) = island_rect(tab_x, tab_width);
            let fill = match context_manager.custom_color(tab_index) {
                Some(mut custom) => {
                    if !is_active {
                        custom[3] *= INACTIVE_CUSTOM_MUTE;
                    }
                    custom
                }
                None => {
                    if is_active {
                        fills.active
                    } else {
                        fills.inactive
                    }
                }
            };
            draw_island(
                sugarloaf,
                ix,
                iy,
                iw,
                ih,
                radius,
                fill,
                fills.outline,
                Some(bg_color),
                0,
            );

            if is_active {
                if let Some(cx) = close_button_center(ix, iw) {
                    if self.close_hover {
                        sugarloaf.rounded_rect(
                            None,
                            cx - CLOSE_HOVER_HALF,
                            ISLAND_HEIGHT / 2.0 - CLOSE_HOVER_HALF,
                            CLOSE_HOVER_HALF * 2.0,
                            CLOSE_HOVER_HALF * 2.0,
                            fills.close_hover,
                            0.05,
                            CLOSE_HOVER_CORNER_RADIUS,
                            1,
                        );
                    }
                    draw_close_button(
                        sugarloaf,
                        cx,
                        self.active_text_color,
                        self.close_hover,
                        2,
                    );
                }
            }

            // Move to next tab position
            x_position += tab_width;
        }

        if self.new_tab_button {
            draw_new_tab_button(
                sugarloaf,
                new_tab_button_center_x(&layout),
                self.active_text_color,
                self.new_tab_hover.then_some(fills.close_hover),
            );
        }

        self.render_window_buttons(sugarloaf, window_width / scale_factor, bg_color);

        // Draw the floating (dragged) tab above the slot tabs.
        if let (Some(drag_idx), Some(floating_x)) = (drag_index, floating_left) {
            let (ix, iy, iw, ih, radius) = island_rect(floating_x, tab_width);

            // Soft elevation: a slightly inflated dark halo behind the
            // lifted island so it reads as floating over the strip.
            sugarloaf.rounded_rect(
                None,
                ix - 2.0,
                iy - 1.0,
                iw + 4.0,
                ih + 3.0,
                [0.0, 0.0, 0.0, 0.18],
                0.05,
                radius + 2.0,
                11,
            );

            let fill = match context_manager.custom_color(drag_idx) {
                Some(mut custom) => {
                    custom[3] = 1.0;
                    custom
                }
                None => {
                    let mut base = bg_color;
                    base[3] = 1.0;
                    over(base, fills.active)
                }
            };
            draw_island(
                sugarloaf,
                ix,
                iy,
                iw,
                ih,
                radius,
                fill,
                fills.outline,
                None,
                11,
            );

            if let Some(cx) = close_button_center(ix, iw) {
                draw_close_button(sugarloaf, cx, self.active_text_color, false, 12);
            }

            let raw_title = self.get_title_for_tab(context_manager, drag_idx);
            if !raw_title.is_empty() {
                let max_text_width = (tab_width - TAB_PADDING_X * 2.0).max(0.0);
                let title = fit_title_to_width(sugarloaf, &raw_title, max_text_width);
                let title_opts = DrawOpts {
                    font_size: TITLE_FONT_SIZE,
                    color: color_u8(self.active_text_color),
                    ..DrawOpts::default()
                };
                let ui = sugarloaf.text_mut();
                let text_width = ui.measure(&title, &title_opts);
                let text_x = floating_x + (tab_width - text_width) / 2.0;
                let text_y = (ISLAND_HEIGHT / 2.0) - (TITLE_FONT_SIZE / 2.);
                ui.draw(text_x, text_y, &title, &title_opts);
            }
        }

        // Render color picker if open
        if let Some(picker_tab) = self.color_picker_tab {
            if picker_tab < num_tabs {
                let picker_tab_x = left_margin + picker_tab as f32 * tab_width;
                let selected = context_manager.custom_color(picker_tab);
                self.render_color_picker(sugarloaf, picker_tab_x, tab_width, selected);
            }
        }

        // Render the progress bar below the island
        self.render_progress_bar(sugarloaf, window_width, scale_factor, ISLAND_HEIGHT);
    }

    /// Toggle the color picker for a given tab index
    pub fn toggle_color_picker(
        &mut self,
        tab_index: usize,
        current_title: &str,
        context_manager: &mut ContextManager<EventProxy>,
    ) {
        if self.color_picker_tab == Some(tab_index) {
            self.apply_rename(context_manager);
            self.color_picker_tab = None;
        } else {
            self.color_picker_tab = Some(tab_index);
            // Initialize rename input with custom title or current displayed title
            self.rename_input = context_manager
                .custom_title(tab_index)
                .map(str::to_string)
                .unwrap_or_else(|| current_title.to_string());
            self.rename_caret_time = Instant::now();
        }
    }

    /// Close the color picker, applying any pending rename
    pub fn close_color_picker(
        &mut self,
        context_manager: &mut ContextManager<EventProxy>,
    ) {
        if self.color_picker_tab.is_some() {
            self.apply_rename(context_manager);
        }
        self.color_picker_tab = None;
    }

    /// Dismiss the picker WITHOUT committing a pending rename. Used when the
    /// tab set changes underneath it (e.g. a tab close), where the anchored
    /// index may no longer point at the same tab.
    pub fn dismiss_color_picker(&mut self) {
        self.color_picker_tab = None;
    }

    /// Apply the rename input as a custom title for the current picker tab
    fn apply_rename(&mut self, context_manager: &mut ContextManager<EventProxy>) {
        if let Some(tab) = self.color_picker_tab {
            let trimmed = self.rename_input.trim().to_string();
            let title = (!trimmed.is_empty()).then_some(trimmed);
            context_manager.set_custom_title(tab, title);
        }
    }

    /// Handle keyboard input while the color picker (with rename field) is open.
    /// Returns true if input was consumed.
    /// Handle one key event for the rename input. The caller
    /// (`has_key_wait`'s `Modal::IslandRename` arm) already verified
    /// the picker is open via `active_modal` and consumes the event
    /// unconditionally, so there is nothing to return.
    pub fn handle_rename_input(
        &mut self,
        key_event: &rio_window::event::KeyEvent,
        context_manager: &mut ContextManager<EventProxy>,
    ) {
        use rio_window::event::ElementState;
        use rio_window::keyboard::{Key, NamedKey};

        if key_event.state != ElementState::Pressed {
            return; // consume release events too
        }

        match &key_event.logical_key {
            Key::Named(NamedKey::Escape) => {
                // Cancel — discard input, close picker
                self.color_picker_tab = None;
            }
            Key::Named(NamedKey::Enter) => {
                // Confirm — apply rename and close
                self.apply_rename(context_manager);
                self.color_picker_tab = None;
            }
            Key::Named(NamedKey::Backspace) => {
                self.rename_input.pop();
                self.rename_caret_time = Instant::now();
            }
            _ => {
                if let Some(text) = key_event.text.as_ref() {
                    self.append_rename_text(text.as_str());
                }
            }
        }
    }

    /// Append committed or typed text to the rename input, applying
    /// the shared overlay input policy (`is_printable_text`) so the
    /// key path and the IME commit path can never drift. Returns
    /// whether text was actually appended (same contract as
    /// `CommandPalette::append_query`).
    pub fn append_rename_text(&mut self, text: &str) -> bool {
        if self.color_picker_tab.is_none() || !crate::renderer::is_printable_text(text) {
            return false;
        }
        self.rename_input.push_str(text);
        self.rename_caret_time = Instant::now();
        true
    }

    /// Check if a click hits a color swatch in the picker.
    /// Returns true if the click was consumed.
    pub fn handle_color_picker_click(
        &mut self,
        mouse_x: f32,
        mouse_y: f32,
        scale_factor: f32,
        window_width: f32,
        num_tabs: usize,
        context_manager: &mut ContextManager<EventProxy>,
    ) -> bool {
        let picker_tab = match self.color_picker_tab {
            Some(t) => t,
            None => return false,
        };

        let mouse_x_unscaled = mouse_x / scale_factor;
        let mouse_y_unscaled = mouse_y / scale_factor;

        // Compute the same tab layout as render()
        let TabStripLayout {
            left_margin,
            tab_width,
            ..
        } = tab_strip_layout(
            window_width,
            scale_factor,
            num_tabs,
            self.max_tab_width,
            self.left_margin(),
            self.reserved_right(),
        );
        let tab_x = left_margin + picker_tab as f32 * tab_width;

        // Picker is rendered just below the island
        let picker_y = ISLAND_HEIGHT;

        // Check if click is within picker vertical range
        if mouse_y_unscaled < picker_y || mouse_y_unscaled > picker_y + PICKER_HEIGHT {
            // Click outside picker — apply rename and close
            self.apply_rename(context_manager);
            self.color_picker_tab = None;
            return false;
        }

        // Total picker width — N color swatches + 1 reset swatch
        let slot_count = PICKER_COLORS.len() + 1;
        let total_swatches_width = slot_count as f32 * PICKER_SWATCH_SIZE
            + (slot_count - 1) as f32 * PICKER_SWATCH_GAP;
        let picker_start_x = tab_x + (tab_width - total_swatches_width) / 2.0;

        // Check each swatch
        let swatch_y = picker_y + PICKER_PADDING + PICKER_TOP_PADDING;
        let swatch_y_end = swatch_y + PICKER_SWATCH_SIZE;
        for (i, color) in PICKER_COLORS.iter().enumerate() {
            let swatch_x =
                picker_start_x + i as f32 * (PICKER_SWATCH_SIZE + PICKER_SWATCH_GAP);
            if mouse_x_unscaled >= swatch_x
                && mouse_x_unscaled <= swatch_x + PICKER_SWATCH_SIZE
                && mouse_y_unscaled >= swatch_y
                && mouse_y_unscaled <= swatch_y_end
            {
                context_manager.set_custom_color(picker_tab, Some(*color));
                self.apply_rename(context_manager);
                self.color_picker_tab = None;
                return true;
            }
        }

        // Reset swatch — clears any custom color for this tab
        let reset_x = picker_start_x
            + PICKER_COLORS.len() as f32 * (PICKER_SWATCH_SIZE + PICKER_SWATCH_GAP);
        if mouse_x_unscaled >= reset_x
            && mouse_x_unscaled <= reset_x + PICKER_SWATCH_SIZE
            && mouse_y_unscaled >= swatch_y
            && mouse_y_unscaled <= swatch_y_end
        {
            context_manager.set_custom_color(picker_tab, None);
            self.apply_rename(context_manager);
            self.color_picker_tab = None;
            return true;
        }

        // Clicked in picker area but not on a swatch
        true
    }

    /// Render the color picker dropdown below a tab
    fn render_color_picker(
        &mut self,
        sugarloaf: &mut Sugarloaf,
        tab_x: f32,
        tab_width: f32,
        selected_color: Option<[f32; 4]>,
    ) {
        let padding = PICKER_PADDING;
        let bg_y = ISLAND_HEIGHT;

        // Compute total swatches width to derive the consistent inner content width
        // N color swatches + 1 reset swatch
        let slot_count = PICKER_COLORS.len() + 1;
        let total_swatches_width = slot_count as f32 * PICKER_SWATCH_SIZE
            + (slot_count - 1) as f32 * PICKER_SWATCH_GAP;
        let inner_width = total_swatches_width;
        let bg_width = inner_width + padding * 2.0;
        let bg_x = tab_x + (tab_width - bg_width) / 2.0;
        let content_x = bg_x + padding;

        // Background
        sugarloaf.rounded_rect(
            None,
            bg_x,
            bg_y,
            bg_width,
            PICKER_HEIGHT,
            [0.15, 0.15, 0.15, 1.0],
            0.0,
            4.0,
            10,
        );

        // Swatches — aligned to content_x
        let swatch_y = bg_y + padding + PICKER_TOP_PADDING;
        for (i, color) in PICKER_COLORS.iter().enumerate() {
            let sx = content_x + i as f32 * (PICKER_SWATCH_SIZE + PICKER_SWATCH_GAP);
            let is_selected = selected_color == Some(*color);

            // Draw white border behind selected swatch
            if is_selected {
                let border = 2.0;
                sugarloaf.rounded_rect(
                    None,
                    sx - border,
                    swatch_y - border,
                    PICKER_SWATCH_SIZE + border * 2.0,
                    PICKER_SWATCH_SIZE + border * 2.0,
                    [1.0, 1.0, 1.0, 1.0],
                    0.0,
                    4.0,
                    10,
                );
            }

            sugarloaf.rounded_rect(
                None,
                sx,
                swatch_y,
                PICKER_SWATCH_SIZE,
                PICKER_SWATCH_SIZE,
                *color,
                0.0,
                3.0,
                10,
            );
        }

        // Reset swatch — neutral box with a diagonal slash, selected when no color is set
        let reset_x = content_x
            + PICKER_COLORS.len() as f32 * (PICKER_SWATCH_SIZE + PICKER_SWATCH_GAP);
        let reset_selected = selected_color.is_none();
        if reset_selected {
            let border = 2.0;
            sugarloaf.rounded_rect(
                None,
                reset_x - border,
                swatch_y - border,
                PICKER_SWATCH_SIZE + border * 2.0,
                PICKER_SWATCH_SIZE + border * 2.0,
                [1.0, 1.0, 1.0, 1.0],
                0.0,
                4.0,
                10,
            );
        }
        sugarloaf.rounded_rect(
            None,
            reset_x,
            swatch_y,
            PICKER_SWATCH_SIZE,
            PICKER_SWATCH_SIZE,
            [0.22, 0.22, 0.22, 1.0],
            0.0,
            3.0,
            10,
        );
        let slash_inset = 3.0;
        sugarloaf.line(
            reset_x + slash_inset,
            swatch_y + PICKER_SWATCH_SIZE - slash_inset,
            reset_x + PICKER_SWATCH_SIZE - slash_inset,
            swatch_y + slash_inset,
            1.5,
            0.0,
            [0.86, 0.26, 0.27, 1.0],
            10,
        );

        // Rename text input — same left/right edge as swatches
        let input_y = swatch_y + PICKER_SWATCH_SIZE + PICKER_INPUT_MARGIN_TOP;
        let input_x = content_x;
        let input_width = inner_width;

        // Input background
        sugarloaf.rounded_rect(
            None,
            input_x,
            input_y,
            input_width,
            PICKER_INPUT_HEIGHT,
            [0.10, 0.10, 0.10, 1.0],
            0.0,
            3.0,
            10,
        );

        let text_inset = 6.0;
        let text_x = input_x + text_inset;
        let max_text_width = input_width - text_inset * 2.0;
        let text_y = input_y + (PICKER_INPUT_HEIGHT - PICKER_INPUT_FONT_SIZE) / 2.0;

        let text_color = if self.rename_input.is_empty() {
            [0.45, 0.45, 0.45, 1.0]
        } else {
            [0.93, 0.93, 0.93, 1.0]
        };
        let rename_opts = DrawOpts {
            font_size: PICKER_INPUT_FONT_SIZE,
            color: color_u8(text_color),
            ..DrawOpts::default()
        };

        // Determine visible text: trim from the front if it overflows.
        let display_text: String = if self.rename_input.is_empty() {
            "Tab title...".to_string()
        } else {
            let input = self.rename_input.as_str();
            let chars: Vec<char> = input.chars().collect();
            let ui = sugarloaf.text_mut();
            let mut start = 0;
            let full_width = ui.measure(input, &rename_opts);
            if full_width > max_text_width {
                let mut lo = 0;
                let mut hi = chars.len();
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let substr: String = chars[mid..].iter().collect();
                    let w = ui.measure(&substr, &rename_opts);
                    if w > max_text_width {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                start = lo;
            }
            chars[start..].iter().collect()
        };

        let rendered_width =
            sugarloaf
                .text_mut()
                .draw(text_x, text_y, &display_text, &rename_opts);
        let rendered_width = if self.rename_input.is_empty() {
            0.0
        } else {
            rendered_width
        };

        // Blinking caret
        let elapsed = self.rename_caret_time.elapsed().as_millis();
        let show_caret = (elapsed / 500).is_multiple_of(2);
        if show_caret {
            let caret_x = text_x + rendered_width;
            if caret_x <= input_x + input_width {
                sugarloaf.rect(
                    None,
                    caret_x,
                    input_y + 4.0,
                    1.5,
                    PICKER_INPUT_HEIGHT - 8.0,
                    [0.93, 0.93, 0.93, 1.0],
                    0.0,
                    10,
                );
            }
        }
    }

    /// Whether the color picker is currently open
    pub fn is_color_picker_open(&self) -> bool {
        self.color_picker_tab.is_some()
    }

    /// Get the title text for a specific tab index: the one displayed
    /// chain, shared with the native titlebar.
    fn get_title_for_tab(
        &self,
        context_manager: &ContextManager<EventProxy>,
        tab_index: usize,
    ) -> String {
        context_manager.displayed_title_for_tab(tab_index)
    }
}

#[inline]
fn color_u8(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0].clamp(0.0, 1.0) * 255.0) as u8,
        (c[1].clamp(0.0, 1.0) * 255.0) as u8,
        (c[2].clamp(0.0, 1.0) * 255.0) as u8,
        (c[3].clamp(0.0, 1.0) * 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn island_geometry_invariants() {
        const {
            assert!(TAB_INSET_Y * 2.0 < ISLAND_HEIGHT);
            assert!(CLOSE_MARGIN_RIGHT + CLOSE_HIT_HALF_WIDTH < CLOSE_MIN_ISLAND_WIDTH);
            assert!(CLOSE_HOVER_HALF * 2.0 <= ISLAND_HEIGHT - TAB_INSET_Y * 2.0);
        }
    }

    /// The regression that shipped: `window_width` is physical while draws
    /// are logical, so centring on it put the title off the right edge of a
    /// 2x display and nothing appeared at all.
    #[test]
    fn single_title_is_centred_in_logical_pixels() {
        // 1600 physical at 2x is an 800pt strip, so a 100pt title starts at
        // 350, not at 750 (which would be centred on the physical width and
        // sit past the right edge).
        let x = single_title_x(1600.0, 2.0, 100.0, 0.0);
        assert_eq!(x, 350.0);
        assert!(x + 100.0 <= 800.0, "title must stay on screen: {x}");

        // At 1x the two agree, which is why this only showed up on retina.
        assert_eq!(single_title_x(800.0, 1.0, 100.0, 0.0), 350.0);
    }

    #[test]
    fn single_title_never_reaches_under_the_traffic_lights() {
        let margin = 76.0;
        // A title wider than the strip would centre at a negative x.
        let x = single_title_x(1600.0, 2.0, 900.0, margin);
        assert_eq!(x, margin + TAB_PADDING_X);
    }

    #[test]
    fn single_title_budget_leaves_both_margins() {
        // 800pt strip, no left margin: full width less the right margin and
        // the padding on each side.
        assert_eq!(
            single_title_budget(1600.0, 2.0, 0.0),
            800.0 - ISLAND_MARGIN_RIGHT - TAB_PADDING_X * 2.0
        );
        // The macOS left margin comes off the top of that.
        assert_eq!(
            single_title_budget(1600.0, 2.0, 76.0),
            800.0 - 76.0 - ISLAND_MARGIN_RIGHT - TAB_PADDING_X * 2.0
        );
        // A window too narrow to hold any text yields no budget, not a
        // negative one that would underflow the truncation.
        assert_eq!(single_title_budget(100.0, 2.0, 76.0), 0.0);
    }

    /// A lone title gets far more room than a tab slot would give it, which
    /// is the point of dropping the island.
    #[test]
    fn single_title_budget_beats_a_tab_slot() {
        let slot =
            tab_strip_layout(1600.0, 2.0, 1, 240.0, test_island().left_margin(), 0.0)
                .tab_width;
        let slot_budget = (slot - TAB_PADDING_X * 2.0).max(0.0);
        assert!(
            single_title_budget(1600.0, 2.0, 0.0) > slot_budget,
            "expected more than a slot's {slot_budget}"
        );
    }

    #[test]
    fn island_rect_insets_slot_and_clamps_radius() {
        // Slot at x=100, width 180 → island inset by half the gap on
        // each side and TAB_INSET_Y vertically.
        let (x, y, w, h, radius) = island_rect(100.0, 180.0);
        assert_eq!(x, 100.0 + TAB_GAP / 2.0);
        assert_eq!(y, TAB_INSET_Y);
        assert_eq!(w, 180.0 - TAB_GAP);
        assert_eq!(h, ISLAND_HEIGHT - TAB_INSET_Y * 2.0);
        assert_eq!(radius, TAB_RADIUS);

        let (_, _, w, h, radius) = island_rect(0.0, 4.0);
        assert_eq!(w, 0.0);
        assert_eq!(radius, 0.0);
        assert!(radius <= h / 2.0);
    }

    #[test]
    fn island_fills_adapt_to_background_luminance() {
        let dark = island_fills([0.06, 0.05, 0.06, 1.0]);
        let light = island_fills([0.98, 0.98, 0.97, 1.0]);
        // Dark themes lighten the islands (white overlays); light
        // themes recess inactive cards (black overlay) and elevate the
        // active one (near-opaque white).
        assert_eq!(dark.inactive[0], 1.0);
        assert_eq!(light.inactive[0], 0.0);
        // The active step must stay well above the inactive step —
        // sub-10% deltas disappear on laptop panels.
        assert!(dark.active[3] >= dark.inactive[3] + 0.1);
        // On light themes the active island must read as the brighter,
        // elevated card: a strong white overlay against the recessed
        // black-tinted inactive fill.
        assert_eq!(light.active[0], 1.0);
        assert!(light.active[3] >= 0.8);
        // White overlays can't brighten a near-white bg, so light
        // themes must carry the card silhouette with an outline ring;
        // dark themes get by on shade steps alone.
        assert!(light.outline.is_some());
        assert!(dark.outline.is_none());
    }

    #[test]
    fn over_composites_source_over_destination() {
        let dst = [0.2, 0.4, 0.6, 1.0];
        let out = over(dst, [1.0, 1.0, 1.0, 0.25]);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] - 0.55).abs() < 1e-6);
        assert!((out[2] - 0.7).abs() < 1e-6);
        assert_eq!(out[3], 1.0);
        // Zero-alpha source is a no-op; full-alpha replaces.
        assert_eq!(over(dst, [0.9, 0.1, 0.3, 0.0]), dst);
        assert_eq!(over(dst, [0.9, 0.1, 0.3, 1.0]), [0.9, 0.1, 0.3, 1.0]);
    }

    #[test]
    fn test_island_initialization() {
        let inactive_color = [0.5, 0.5, 0.5, 1.0];
        let active_color = [0.9, 0.9, 0.9, 1.0];

        let island = Island::new(Some(inactive_color), active_color, true, 240.0, true);

        assert_eq!(island.inactive_text_color, Some(inactive_color));
        assert_eq!(island.active_text_color, active_color);
        assert!(island.hide_if_single);
    }

    #[test]
    fn test_island_height() {
        let island = Island::new(None, [1.0, 1.0, 1.0, 1.0], false, 240.0, true);
        assert_eq!(island.height(), ISLAND_HEIGHT);
    }

    fn test_island() -> Island {
        Island::new(None, [0.9, 0.9, 0.9, 1.0], false, 240.0, true)
    }

    #[test]
    fn progress_first_report_seeds_started_and_seen() {
        let mut island = test_island();
        island.set_progress_report(ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        });
        assert!(island.progress_started_at.is_some());
        assert!(island.progress_last_seen.is_some());
        assert_eq!(island.progress_state, Some(ProgressState::Indeterminate));
    }

    #[test]
    fn progress_repeated_same_state_keeps_started_at_stable() {
        // Issue #1509: a TUI that heartbeats `OSC 9;4;3` (or any same-state
        // report) must NOT restart the indeterminate animation phase, or the
        // pulsing block snaps back to the left edge on every report.
        let mut island = test_island();
        island.set_progress_report(ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        });
        let first_started = island.progress_started_at.unwrap();
        let first_seen = island.progress_last_seen.unwrap();

        // Sleep so a subsequent Instant::now() is observably later — the
        // started_at field must stay equal while last_seen advances.
        std::thread::sleep(std::time::Duration::from_millis(15));
        island.set_progress_report(ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        });

        assert_eq!(
            island.progress_started_at,
            Some(first_started),
            "started_at must not move on a same-state heartbeat"
        );
        assert!(
            island.progress_last_seen.unwrap() > first_seen,
            "last_seen must advance on every report"
        );
    }

    #[test]
    fn progress_bounce_restarts_only_when_it_comes_back() {
        let mut island = test_island();
        island.set_progress_report(ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        });
        let first = island.progress_started_at.unwrap();

        island.set_progress_report(ProgressReport {
            state: ProgressState::Set,
            progress: Some(50),
        });
        assert!(
            island.progress_started_at.is_none(),
            "a fill does not bounce"
        );

        std::thread::sleep(std::time::Duration::from_millis(15));
        island.set_progress_report(ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        });
        assert!(
            island.progress_started_at.unwrap() > first,
            "bouncing again starts the sweep from the left edge"
        );
    }

    #[test]
    fn progress_value_without_percentage_matches_the_state() {
        assert_eq!(progress_fill(ProgressState::Set, Some(40)), Some(40.0));
        assert_eq!(progress_fill(ProgressState::Error, Some(40)), Some(40.0));
        assert_eq!(progress_fill(ProgressState::Pause, None), Some(100.0));
        assert_eq!(progress_fill(ProgressState::Error, None), None);
        assert_eq!(progress_fill(ProgressState::Set, None), None);
        assert_eq!(progress_fill(ProgressState::Indeterminate, Some(30)), None);
    }

    #[test]
    fn bounce_eases_across_and_back_without_drift() {
        let ms = std::time::Duration::from_millis;
        let far = 100.0 - PROGRESS_BOUNCE_LEN;
        assert_eq!(bounce_x(ms(0)), 0.0);
        assert_eq!(bounce_x(ms(PROGRESS_BOUNCE_MS as u64)), far);
        assert_eq!(bounce_x(ms(2 * PROGRESS_BOUNCE_MS as u64)), 0.0);
        assert_eq!(bounce_x(ms(300)), bounce_x(ms(2100)));
        assert!(bounce_x(ms(120)) < far * 0.1);
        let day = std::time::Duration::from_secs(86_400);
        assert_eq!(bounce_x(day + ms(600)), bounce_x(ms(600)));
    }

    /// Run frames 16ms apart for `ms` and return the last drawn span.
    fn step(island: &mut Island, ms: u64) -> Option<(f32, f32)> {
        let mut span = None;
        for _ in 0..ms.div_ceil(16) {
            let now = island.progress_last_frame + std::time::Duration::from_millis(16);
            span = island.progress_span(now).map(|(_, x, len)| (x, len));
        }
        span
    }

    fn report(island: &mut Island, state: ProgressState, progress: Option<u8>) {
        island.set_progress_report(ProgressReport { state, progress });
    }

    #[test]
    fn progress_fill_eases_in_and_between_values() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(80));
        let (_, len) = step(&mut island, 16).unwrap();
        assert!(len > 0.0 && len < 40.0, "grows in from nothing: {len}");
        let (_, len) = step(&mut island, 800).unwrap();
        assert!((len - 80.0).abs() < 0.1, "settles at the value: {len}");
        assert!(!island.needs_redraw());

        report(&mut island, ProgressState::Set, Some(20));
        let (_, len) = step(&mut island, 16).unwrap();
        assert!(len > 50.0, "eases toward the new value: {len}");
        let (_, len) = step(&mut island, 800).unwrap();
        assert!((len - 20.0).abs() < 0.1, "{len}");
    }

    #[test]
    fn progress_state_switch_keeps_the_fill() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(80));
        step(&mut island, 800);

        report(&mut island, ProgressState::Error, Some(80));
        let (_, len) = step(&mut island, 16).unwrap();
        assert!(
            (len - 80.0).abs() < 0.1,
            "Set -> Error keeps the bar: {len}"
        );

        report(&mut island, ProgressState::Error, None);
        assert!(island.progress_started_at.is_some());
        let (_, len) = step(&mut island, 16).unwrap();
        assert!(len > 60.0, "eases down to the block: {len}");
        let (_, len) = step(&mut island, 800).unwrap();
        assert!((len - PROGRESS_BOUNCE_LEN).abs() < 0.1, "{len}");
    }

    #[test]
    fn progress_bounce_to_fill_slides_back_to_the_edge() {
        let mut island = test_island();
        report(&mut island, ProgressState::Indeterminate, None);
        step(&mut island, 800);
        let ago = std::time::Duration::from_millis(600);
        island.progress_started_at = Some(Instant::now() - ago);
        let before = bounce_x(ago);

        report(&mut island, ProgressState::Set, Some(50));
        let (x, _) = step(&mut island, 16).unwrap();
        assert!(x > before / 2.0, "slides instead of jumping: {x}");
        let (x, len) = step(&mut island, 800).unwrap();
        assert_eq!(x, 0.0);
        assert!((len - 50.0).abs() < 0.1, "{len}");
    }

    #[test]
    fn progress_dismissed_mid_grow_only_shrinks() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(100));
        let (_, mut prev) = step(&mut island, 48).unwrap();
        report(&mut island, ProgressState::Remove, None);
        assert!(island.needs_redraw());
        while let Some((_, len)) = step(&mut island, 16) {
            assert!(len <= prev + 0.5, "grew after dismissal: {prev} -> {len}");
            prev = len;
        }
        assert!(island.progress_state.is_none());
        assert!(!island.needs_redraw());
    }

    #[test]
    fn progress_report_mid_exit_eases_back_from_where_it_is() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(80));
        step(&mut island, 800);
        report(&mut island, ProgressState::Remove, None);
        let (_, shrinking) = step(&mut island, 64).unwrap();
        assert!(shrinking > 5.0 && shrinking < 75.0, "{shrinking}");

        report(&mut island, ProgressState::Set, Some(80));
        assert!(!island.progress_exiting);
        let (_, len) = step(&mut island, 16).unwrap();
        assert!(
            len > shrinking / 2.0,
            "no snap to zero: {shrinking} -> {len}"
        );
        let (_, len) = step(&mut island, 800).unwrap();
        assert!((len - 80.0).abs() < 0.1, "{len}");

        report(&mut island, ProgressState::Indeterminate, None);
        let started = island.progress_started_at.unwrap();
        report(&mut island, ProgressState::Remove, None);
        step(&mut island, 32);
        report(&mut island, ProgressState::Indeterminate, None);
        assert_eq!(island.progress_started_at, Some(started));
    }

    #[test]
    fn progress_times_out_into_the_shrink() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(50));
        step(&mut island, 800);
        island.progress_last_seen = Some(
            Instant::now() - PROGRESS_BAR_TIMEOUT - std::time::Duration::from_millis(1),
        );
        step(&mut island, 16);
        assert!(island.progress_exiting);
        step(&mut island, 800);
        assert!(island.progress_state.is_none());
    }

    /// Each char = 1.0 wide, including the ellipsis. Easy arithmetic.
    fn fixed_unit_width(_c: char) -> f32 {
        1.0
    }

    fn rendered_width(s: &str, char_width: impl FnMut(char) -> f32) -> f32 {
        s.chars().map(char_width).sum()
    }

    #[test]
    fn title_fits_is_returned_unchanged() {
        assert_eq!(
            fit_title_with_widths("hello", 10.0, fixed_unit_width),
            "hello"
        );
        assert_eq!(fit_title_with_widths("hi", 2.0, fixed_unit_width), "hi");
    }

    #[test]
    fn title_that_fits_borrows_without_allocating() {
        // Confirms the zero-allocation "no truncation" hot path: when the
        // full title fits, the returned Cow must stay Borrowed so the
        // render loop doesn't allocate a new String every frame.
        let out = fit_title_with_widths("ok", 10.0, fixed_unit_width);
        assert!(
            matches!(out, Cow::Borrowed(_)),
            "expected borrowed, got {out:?}"
        );
    }

    #[test]
    fn title_zero_budget_returns_ellipsis() {
        // Historically this was short-circuited to return the full title;
        // now it falls through the loop and returns "…" consistently with
        // tiny-but-positive budgets.
        assert_eq!(fit_title_with_widths("abc", 0.0, fixed_unit_width), "…");
    }

    #[test]
    fn title_overflow_gets_ellipsized_and_fits_budget() {
        // "hello world" budgeted at 5 → best we can do without exceeding
        // is "hell" (4) + "…" (1) = 5. Anything more overflows.
        let out = fit_title_with_widths("hello world", 5.0, fixed_unit_width);
        assert_eq!(out, "hell…");
        assert!(
            rendered_width(&out, fixed_unit_width) <= 5.0,
            "truncated width {} must be ≤ budget 5",
            rendered_width(&out, fixed_unit_width)
        );
    }

    #[test]
    fn title_respects_budget_with_wide_chars() {
        // Mixed widths: 'W' = 2.0, others (including ellipsis) = 1.0.
        // Title "WxWxW", budget 4.0. Walk:
        // ix=0 W: before add, 0+1(suffix) ≤ 4 → truncate_ix=0; accum→2
        // ix=1 x: 2+1 ≤ 4 → truncate_ix=1; accum→3
        // ix=2 W: 3+1 ≤ 4 → truncate_ix=2; accum→5; 5>4 → cut.
        // Output: title[..2] + "…" = "Wx…", width 2+1+1 = 4 ≤ 4 ✓
        let widths = |c: char| if c == 'W' { 2.0 } else { 1.0 };
        let out = fit_title_with_widths("WxWxW", 4.0, widths);
        assert_eq!(out, "Wx…");
        assert!(rendered_width(&out, widths) <= 4.0);
    }

    #[test]
    fn title_truncation_preserves_utf8_boundaries() {
        // Each emoji/char = 2.0 wide; ellipsis = 2.0.
        // Title "🎟🎟🎟" = 6.0. Budget 4.0 → one emoji + "…" = 4.0 ≤ 4 ✓.
        // Crucial: the byte index we cut at must be on a UTF-8 boundary.
        let w = |_c: char| 2.0;
        let out = fit_title_with_widths("🎟🎟🎟", 4.0, w);
        assert_eq!(out, "🎟…");
        assert!(out.chars().count() == 2, "{out:?} should be 2 graphemes");
    }

    #[test]
    fn title_budget_smaller_than_ellipsis_still_returns_ellipsis() {
        // Budget 0.5 < ellipsis_width 1.0: first char overflows, prefix is
        // empty, we return just "…" so the user at least sees *something*
        // indicating truncation rather than a blank tab label.
        let out = fit_title_with_widths("abc", 0.5, fixed_unit_width);
        assert_eq!(out, "…");
    }

    #[test]
    fn title_empty_input_returned_as_is() {
        assert_eq!(fit_title_with_widths("", 10.0, fixed_unit_width), "");
    }

    #[test]
    fn title_exact_fit_not_truncated() {
        // Title "abcd" = 4.0, budget 4.0 → fits exactly, no truncation.
        assert_eq!(fit_title_with_widths("abcd", 4.0, fixed_unit_width), "abcd");
    }

    #[test]
    fn tab_strip_layout_geometry() {
        // 1000 physical px @ 2x scale → 500 logical px window. Slots
        // stay below the cap here, so the math matches the old
        // fill-the-strip layout.
        let layout =
            tab_strip_layout(1000.0, 2.0, 4, 240.0, test_island().left_margin(), 0.0);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(layout.left_margin, ISLAND_MARGIN_LEFT_MACOS);
            assert_eq!(layout.tab_width, (500.0 - 8.0 - 76.0) / 4.0);
            assert_eq!(layout.tabs_width, layout.tab_width * 4.0);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(layout.left_margin, 0.0);
            assert_eq!(layout.tab_width, 123.0);
            assert_eq!(layout.tabs_width, 492.0);
        }
        // Zero tabs clamps the divisor.
        assert!(tab_strip_layout(
            1000.0,
            2.0,
            0,
            240.0,
            test_island().left_margin(),
            0.0
        )
        .tab_width
        .is_finite());
    }

    #[test]
    fn tab_strip_layout_caps_slot_width() {
        let layout =
            tab_strip_layout(3000.0, 2.0, 2, 240.0, test_island().left_margin(), 0.0);
        assert_eq!(layout.tab_width, 240.0);
        assert_eq!(layout.tabs_width, 480.0);

        // The cap is configurable via navigation.max-tab-width.
        let layout =
            tab_strip_layout(3000.0, 2.0, 2, 280.0, test_island().left_margin(), 0.0);
        assert_eq!(layout.tab_width, 280.0);
        assert_eq!(layout.tabs_width, 560.0);
        // The tabs region ends well before the 1500 logical px strip.
        assert!(layout.left_margin + layout.tabs_width < 1500.0);

        // Pathologically narrow window: width clamps at 0 instead of
        // going negative.
        let layout =
            tab_strip_layout(10.0, 2.0, 4, 240.0, test_island().left_margin(), 0.0);
        assert_eq!(layout.tab_width, 0.0);
        assert_eq!(layout.tabs_width, 0.0);
    }

    #[test]
    fn new_tab_button_stays_on_screen_and_clear_of_the_tabs() {
        let island = test_island();
        for num_tabs in [1, 2, 4, 20] {
            let layout = tab_strip_layout(
                1600.0,
                2.0,
                num_tabs,
                240.0,
                island.left_margin(),
                island.reserved_right(),
            );
            let cx = new_tab_button_center_x(&layout);
            let tabs_right = layout.left_margin + layout.tabs_width;
            assert!(cx - NEW_TAB_HALF > tabs_right, "{num_tabs} tabs");
            assert!(cx + NEW_TAB_HALF <= 800.0, "{num_tabs} tabs");

            assert!(new_tab_button_hit(&layout, cx));
            assert!(!new_tab_button_hit(&layout, tabs_right));
            assert!(!new_tab_button_hit(&layout, cx + NEW_TAB_HALF + 1.0));
            assert!(!close_button_hit(&layout, num_tabs - 1, cx));
        }
    }

    #[test]
    fn window_buttons_sit_at_the_right_end_clear_of_the_strip() {
        assert_eq!(window_button_at(800.0, 799.0), Some(WindowButton::Close));
        assert_eq!(window_button_at(800.0, 753.0), Some(WindowButton::Maximize));
        assert_eq!(window_button_at(800.0, 662.0), Some(WindowButton::Minimize));
        assert_eq!(window_button_at(800.0, 661.0), None);
        assert_eq!(window_button_at(800.0, 800.0), None);

        let mut island = test_island();
        // Not the title bar: nothing to hover.
        assert!(!island.set_window_button_hover(800.0, Some(799.0)));
        island.window_buttons = true;
        assert!(island.set_window_button_hover(800.0, Some(799.0)));
        assert!(island.set_window_button_hover(800.0, None));

        // Full of tabs, there is still room to drag the window by.
        let layout = tab_strip_layout(
            800.0,
            1.0,
            20,
            240.0,
            island.left_margin(),
            island.reserved_right(),
        );
        let new_tab_right = new_tab_button_center_x(&layout) + NEW_TAB_HALF;
        assert!(new_tab_right + WINDOW_DRAG_WIDTH <= 800.0 - WINDOW_BUTTONS_WIDTH);
    }

    #[test]
    fn lone_tab_is_a_title_only_without_the_new_tab_button() {
        let mut island = test_island();
        assert!(!island.lone_title(1));
        island.new_tab_button = false;
        assert!(island.lone_title(1));
        assert!(!island.lone_title(2));
    }

    /// WCAG contrast of the default inactive title on its own island.
    #[test]
    fn default_inactive_title_is_readable_on_dark_and_light() {
        fn luminance(c: [f32; 4]) -> f32 {
            let lin = |v: f32| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
        }
        for bg in [
            [0.0, 0.0, 0.0, 1.0],
            [0.06, 0.05, 0.06, 1.0],
            [0.16, 0.16, 0.21, 1.0],
            [0.98, 0.98, 0.97, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        ] {
            let title = luminance(default_inactive_text_color(bg));
            let island = luminance(over(bg, island_fills(bg).inactive));
            let contrast = (title.max(island) + 0.05) / (title.min(island) + 0.05);
            assert!(contrast >= 4.5, "{contrast} on {bg:?}");
        }
    }

    #[test]
    fn remap_tab_move_forward_rotates_indices() {
        // Move tab 1 → 3: tabs 2 and 3 shift left by one.
        assert_eq!(Island::remap_index(1, 1, 3), 3);
        assert_eq!(Island::remap_index(2, 1, 3), 1);
        assert_eq!(Island::remap_index(3, 1, 3), 2);
        assert_eq!(Island::remap_index(0, 1, 3), 0);
        assert_eq!(Island::remap_index(4, 1, 3), 4);
    }

    #[test]
    fn remap_tab_move_backward_rotates_indices() {
        // Move tab 3 → 0: tabs 0, 1, 2 shift right by one.
        assert_eq!(Island::remap_index(3, 3, 0), 0);
        assert_eq!(Island::remap_index(0, 3, 0), 1);
        assert_eq!(Island::remap_index(1, 3, 0), 2);
        assert_eq!(Island::remap_index(2, 3, 0), 3);
        assert_eq!(Island::remap_index(4, 3, 0), 4);
    }

    #[test]
    fn remap_tab_move_carries_picker_and_springs() {
        let mut island = test_island();
        island.color_picker_tab = Some(3);

        // Tab 1 → 3 (rotate): the open picker shifts 3 → 2. Per-tab colors
        // and titles now live on the tab in ContextManager (see
        // context::test::test_custom_color_* / test_custom_title_*), so they
        // no longer need remapping here.
        island.remap_tab_move(1, 3, 100.0);
        assert_eq!(island.color_picker_tab, Some(2));

        // Displaced tabs (now at 1 and 2) got slide springs of +width.
        assert_eq!(island.slide_springs.len(), 2);
        assert_eq!(island.slide_springs.get(&1).unwrap().position, 100.0);
        assert_eq!(island.slide_springs.get(&2).unwrap().position, 100.0);
    }

    #[test]
    fn drag_threshold_gates_start() {
        let mut island = test_island();
        island.start_drag(0, 10.0, 50.0);
        assert!(island.is_dragging());
        assert_eq!(island.drag_index(), None, "not started below threshold");
        assert!(!island.update_drag(52.0));
        assert!(island.update_drag(58.0), "8px exceeds threshold");
        assert_eq!(island.drag_index(), Some(0));
        island.cancel_drag();
        assert!(!island.is_dragging());
    }

    fn test_layout() -> TabStripLayout {
        TabStripLayout {
            left_margin: 0.0,
            tab_width: 100.0,
            tabs_width: 400.0,
        }
    }

    #[test]
    fn close_button_anchors_to_island_right_edge() {
        // Full-width slot: slot 1 spans 180..360, island 183..354, so
        // the button centers at 354 - CLOSE_MARGIN_RIGHT.
        let layout = TabStripLayout {
            left_margin: 0.0,
            tab_width: 180.0,
            tabs_width: 360.0,
        };
        let cx = close_button_center_x(&layout, 1).unwrap();
        assert_eq!(
            cx,
            180.0 + TAB_GAP / 2.0 + (180.0 - TAB_GAP) - CLOSE_MARGIN_RIGHT
        );
        // The whole forgiving hit box stays inside the island.
        assert!(cx + CLOSE_HIT_HALF_WIDTH <= 360.0 - TAB_GAP / 2.0);

        // Narrow islands (many tabs) drop the button — no hit box, so
        // rendering and click handling agree via the shared helper.
        let narrow = TabStripLayout {
            left_margin: 0.0,
            tab_width: 60.0,
            tabs_width: 600.0,
        };
        assert_eq!(close_button_center_x(&narrow, 3), None);
    }

    #[test]
    fn close_hit_box_clears_the_title_budget() {
        // A max-width centered title on slot 0 ends at
        // slot_right - TAB_PADDING_X; the close hit box must start at
        // or after that point, or clicking visible title glyphs would
        // close the tab.
        let layout = TabStripLayout {
            left_margin: 0.0,
            tab_width: 180.0,
            tabs_width: 360.0,
        };
        let cx = close_button_center_x(&layout, 0).unwrap();
        let title_max_right = layout.tab_width - TAB_PADDING_X;
        assert!(cx - CLOSE_HIT_HALF_WIDTH >= title_max_right);
    }

    #[test]
    fn drag_center_clamps_to_strip() {
        let mut island = test_island();
        // Tab 0 grabbed 10px from its left edge, tabs region spans
        // 0..400 with 100-wide slots.
        island.start_drag(0, 10.0, 50.0);
        island.update_drag(200.0); // started
        let center = island.drag_center(&test_layout()).unwrap();
        assert_eq!(center, 190.0 + 50.0);

        // Dragged far right: floating left clamps to 300, center 350.
        island.update_drag(1000.0);
        assert_eq!(island.drag_center(&test_layout()), Some(350.0));

        // Far left: clamps to 0, center 50.
        island.update_drag(-500.0);
        assert_eq!(island.drag_center(&test_layout()), Some(50.0));
    }

    #[test]
    fn end_drag_seeds_settle_spring() {
        let mut island = test_island();
        island.start_drag(2, 0.0, 200.0);
        island.update_drag(250.0); // floating left = 250, slot x = 200
        island.end_drag(&test_layout());
        assert!(!island.is_dragging());
        let spring = island.slide_springs.get(&2).unwrap();
        assert_eq!(spring.position, 50.0);
    }

    #[test]
    fn progress_remove_shrinks_out_then_clears_all_progress_state() {
        let mut island = test_island();
        report(&mut island, ProgressState::Set, Some(50));
        step(&mut island, 800);
        report(&mut island, ProgressState::Remove, None);

        // Still on screen and still animating: the bar retracts gradually
        // instead of blinking off.
        assert_eq!(island.progress_state, Some(ProgressState::Set));
        assert!(island.progress_exiting);
        assert!(island.needs_redraw());

        // Once the shrink-out has run its course everything is dropped.
        assert!(step(&mut island, 800).is_none());
        assert!(island.progress_state.is_none());
        assert!(island.progress_value.is_none());
        assert!(island.progress_started_at.is_none());
        assert!(island.progress_last_seen.is_none());
        assert!(!island.progress_exiting);
        assert!(!island.needs_redraw());
    }
}
