/*
    Crosswords -> Rio's grid manager

    |----------------------------------|
    |-$-bash:-echo-1-------------------|
    |-1--------------------------------|
    |----------------------------------|
    |----------------------------------|
    |----------------------------------|
    |----------------------------------|
    |----------------------------------|

// Crosswords (mod.rs) was originally taken from https://github.com/alacritty/alacritty/blob/e35e5ad14fce8456afdd89f2b392b9924bb27471/alacritty_terminal/src/term/mod.rs
// which is licensed under Apache 2.0 license.
*/

pub mod attr;
pub mod formatter;
mod frame_clock;
pub mod grid;
pub mod pos;
pub mod search;
pub mod semantic;
pub mod square;
pub mod style;
pub mod vi_mode;

use crate::ansi::graphics::Graphics;
use crate::ansi::graphics::KittyPlacement;
use crate::ansi::graphics::UpdateQueues;
use crate::ansi::mode::NamedMode;
use crate::ansi::mode::NamedPrivateMode;
use crate::ansi::mode::PrivateMode;
use crate::ansi::sixel;
use crate::ansi::ProtectedMode;
use crate::ansi::{
    mode::Mode as AnsiMode, ClearMode, CursorShape, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, TabulationClearMode,
};
use crate::clipboard::ClipboardType;
use crate::config::colors::{self, ColorRgb};
use crate::crosswords::colors::term::TermColors;
use crate::crosswords::grid::{Dimensions, Grid, GridSquare, Scroll};
use crate::crosswords::square::{CellFlags, Wide};
use crate::event::WindowId;
use crate::event::{EventListener, RioEvent, ScrollDamage, TerminalDamage};
use crate::performer::handler::Handler;
use crate::performer::parser::Params;
use crate::selection::{Selection, SelectionRange, SelectionType};
use crate::simd_utf8;
use attr::*;
use base64::{engine::general_purpose, Engine as _};
use bitflags::bitflags;
use grid::row::Row;
use log::{debug, info, trace, warn};
use pos::{
    Boundary, CharsetIndex, Column, Cursor, CursorState, Direction, Line, Pos, Side,
};
use rio_graphics::{GraphicData, MAX_GRAPHIC_DIMENSIONS};
use square::{Hyperlink, LineLength, Square};
use std::mem;
use std::ops::{Index, IndexMut, Range};
use std::option::Option;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use vi_mode::{ViModeCursor, ViMotion};

pub type NamedColor = colors::NamedColor;

pub const MIN_COLUMNS: usize = 2;
pub const MIN_LINES: usize = 1;

// Max. number of graphics stored in a single cell.
// const MAX_GRAPHICS_PER_CELL: usize = 20;

/// Longest a synchronized update (mode 2026) may hold presentation. Every
/// BSU re-arms it.
pub const SYNC_UPDATE_TIMEOUT: crate::time::Duration =
    crate::time::Duration::from_millis(1000);

bitflags! {
     #[derive(Debug, Copy, Clone)]
     pub struct Mode: u32 {
        const NONE                    = 0;
        const SHOW_CURSOR             = 1;
        const APP_CURSOR              = 1 << 1;
        const APP_KEYPAD              = 1 << 2;
        const MOUSE_REPORT_CLICK      = 1 << 3;
        const BRACKETED_PASTE         = 1 << 4;
        const SGR_MOUSE               = 1 << 5;
        const MOUSE_MOTION            = 1 << 6;
        const LINE_WRAP               = 1 << 7;
        const LINE_FEED_NEW_LINE      = 1 << 8;
        const ORIGIN                  = 1 << 9;
        const INSERT                  = 1 << 10;
        const FOCUS_IN_OUT            = 1 << 11;
        const ALT_SCREEN              = 1 << 12;
        const MOUSE_DRAG              = 1 << 13;
        const UTF8_MOUSE              = 1 << 14;
        const ALTERNATE_SCROLL        = 1 << 15;
        const VI                      = 1 << 16;
        const URGENCY_HINTS           = 1 << 17;
        const DISAMBIGUATE_ESC_CODES  = 1 << 18;
        const REPORT_EVENT_TYPES      = 1 << 19;
        const REPORT_ALTERNATE_KEYS   = 1 << 20;
        const REPORT_ALL_KEYS_AS_ESC  = 1 << 21;
        const REPORT_ASSOCIATED_TEXT  = 1 << 22;
        const MOUSE_REPORT_X10        = 1 << 23;
        /// DEC private mode 2027: grapheme cluster processing. Shared
        /// across main/alt screens (the mode lives on the terminal,
        /// not the grid), matching contour.
        const GRAPHEME_CLUSTER        = 1 << 24;
        /// DEC private mode 2026: synchronized output. While set, bytes
        /// still reach the grid but the renderer holds the last frame.
        const SYNC_UPDATE             = 1 << 25;
        /// DEC private mode 69 (DECLRMM): `CSI Pl ; Pr s` sets the left
        /// and right margins instead of saving the cursor.
        const LEFT_RIGHT_MARGIN       = 1 << 26;
        const MOUSE_MODE = Self::MOUSE_REPORT_CLICK.bits() | Self::MOUSE_MOTION.bits() | Self::MOUSE_DRAG.bits() | Self::MOUSE_REPORT_X10.bits();
        const KITTY_KEYBOARD_PROTOCOL = Self::DISAMBIGUATE_ESC_CODES.bits()
                                      | Self::REPORT_EVENT_TYPES.bits()
                                      | Self::REPORT_ALTERNATE_KEYS.bits()
                                      | Self::REPORT_ALL_KEYS_AS_ESC.bits()
                                      | Self::REPORT_ASSOCIATED_TEXT.bits();
        const ANY                    = u32::MAX;

        const SIXEL_DISPLAY             = 1 << 28;
        const SIXEL_PRIV_PALETTE        = 1 << 29;
        const SIXEL_CURSOR_TO_THE_RIGHT = 1 << 31;
    }
}

/// The state of the [`Mode`] and [`PrivateMode`].
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
enum ModeState {
    /// The mode is not supported.
    NotSupported = 0,
    /// The mode is currently set.
    Set = 1,
    /// The mode is currently not set.
    Reset = 2,
}

impl From<bool> for ModeState {
    fn from(value: bool) -> Self {
        if value {
            Self::Set
        } else {
            Self::Reset
        }
    }
}

impl Default for Mode {
    fn default() -> Mode {
        Mode::SHOW_CURSOR
            | Mode::LINE_WRAP
            | Mode::ALTERNATE_SCROLL
            | Mode::URGENCY_HINTS
            | Mode::SIXEL_PRIV_PALETTE
    }
}

impl From<KeyboardModes> for Mode {
    fn from(value: KeyboardModes) -> Self {
        let mut mode = Self::empty();
        mode.set(
            Mode::DISAMBIGUATE_ESC_CODES,
            value.contains(KeyboardModes::DISAMBIGUATE_ESC_CODES),
        );
        mode.set(
            Mode::REPORT_EVENT_TYPES,
            value.contains(KeyboardModes::REPORT_EVENT_TYPES),
        );
        mode.set(
            Mode::REPORT_ALTERNATE_KEYS,
            value.contains(KeyboardModes::REPORT_ALTERNATE_KEYS),
        );
        mode.set(
            Mode::REPORT_ALL_KEYS_AS_ESC,
            value.contains(KeyboardModes::REPORT_ALL_KEYS_AS_ESC),
        );
        mode.set(
            Mode::REPORT_ASSOCIATED_TEXT,
            value.contains(KeyboardModes::REPORT_ASSOCIATED_TEXT),
        );
        mode
    }
}

/// Terminal damage information collected since the last [`Term::reset_damage`] call.
#[derive(Debug)]
pub enum TermDamage<'a> {
    /// The entire terminal is damaged.
    Full,

    /// Iterator over damaged lines in the terminal.
    Partial(TermDamageIterator<'a>),
}

/// Iterator over the terminal's viewport damaged lines.
#[derive(Clone, Debug)]
pub struct TermDamageIterator<'a> {
    line_damage: std::slice::Iter<'a, LineDamage>,
    display_offset: usize,
}

impl<'a> TermDamageIterator<'a> {
    pub fn new(line_damage: &'a [LineDamage], display_offset: usize) -> Self {
        let num_lines = line_damage.len();
        // Filter out invisible damage.
        let line_damage = &line_damage[..num_lines.saturating_sub(display_offset)];
        Self {
            display_offset,
            line_damage: line_damage.iter(),
        }
    }
}

impl Iterator for TermDamageIterator<'_> {
    type Item = LineDamage;

    fn next(&mut self) -> Option<Self::Item> {
        self.line_damage.find_map(|line| {
            line.is_damaged()
                .then_some(LineDamage::new(line.line + self.display_offset, true))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LineDamage {
    /// Line number.
    pub line: usize,
    /// Whether this line is damaged.
    pub damaged: bool,
}

impl LineDamage {
    #[inline]
    pub fn new(line: usize, damaged: bool) -> Self {
        Self { line, damaged }
    }

    #[inline]
    pub fn undamaged(line: usize) -> Self {
        Self {
            line,
            damaged: false,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.damaged = false;
    }

    #[inline]
    pub fn is_damaged(&self) -> bool {
        self.damaged
    }

    #[inline]
    pub fn mark_damaged(&mut self) {
        self.damaged = true;
    }
}

#[derive(Debug, Clone)]
struct TermDamageState {
    /// Hint whether terminal should be damaged entirely regardless of the actual damage changes.
    full: bool,

    /// Information about damage on terminal lines.
    lines: Vec<LineDamage>,

    /// Where the rendered cursor was when the last frame was consumed:
    /// the vi cursor in vi mode, the terminal cursor otherwise.
    last_cursor: Pos,

    /// Rows of one scroll region moved since damage was last reset, in
    /// viewport rows.
    scroll: Option<ScrollDamage>,

    /// The display offset the last snapshot's rows and the moves
    /// recorded since account for. A snapshot taken at another offset
    /// copies every row.
    view_offset: usize,

    /// The moves `reset` consumed and no snapshot has applied yet.
    rotation: Rotation,
}

/// What a snapshot owes the rows it holds for moves already reported.
#[derive(Debug, Clone, Copy, Default)]
enum Rotation {
    #[default]
    None,
    Rotate(ScrollDamage),
    /// Moves that don't add up to one rotation: copy every row.
    Lost,
}

impl Rotation {
    fn absorb(&mut self, scroll: ScrollDamage) {
        *self = match *self {
            Rotation::None => Rotation::Rotate(scroll),
            Rotation::Rotate(mut held)
                if held.start == scroll.start && held.end == scroll.end =>
            {
                held.delta += scroll.delta;
                if held.delta.unsigned_abs() as usize >= held.end - held.start {
                    Rotation::Lost
                } else {
                    Rotation::Rotate(held)
                }
            }
            _ => Rotation::Lost,
        };
    }
}

impl TermDamageState {
    fn new(num_lines: usize) -> Self {
        let lines = (0..num_lines).map(LineDamage::undamaged).collect();

        Self {
            full: true,
            lines,
            last_cursor: Default::default(),
            scroll: None,
            rotation: Rotation::None,
            view_offset: 0,
        }
    }

    #[inline]
    fn resize(&mut self, num_lines: usize) {
        // Reset point, so old cursor won't end up outside of the viewport.
        self.last_cursor = Default::default();
        self.full = true;
        self.scroll = None;
        self.rotation = Rotation::None;

        self.lines.clear();
        self.lines.reserve(num_lines);
        for line in 0..num_lines {
            self.lines.push(LineDamage::undamaged(line));
        }
    }

    /// Damage a line
    #[inline]
    fn damage_line(&mut self, line: usize) {
        self.lines[line].mark_damaged();
    }

    /// Reset information about terminal damage.
    fn reset(&mut self) {
        self.full = false;
        self.lines.iter_mut().for_each(|line| line.reset());
        if let Some(scroll) = self.scroll.take() {
            self.rotation.absorb(scroll);
        }
    }

    /// Every move not yet applied to a snapshot, reported or not.
    fn take_rotation(&mut self) -> Rotation {
        if let Some(scroll) = self.scroll.take() {
            self.rotation.absorb(scroll);
        }
        std::mem::take(&mut self.rotation)
    }
}

#[derive(Debug, Clone)]
struct TabStops {
    tabs: Vec<bool>,
}

/// Default tab interval, corresponding to terminfo `it` value.
const INITIAL_TABSTOPS: usize = 8;

impl TabStops {
    #[inline]
    fn new(columns: usize) -> TabStops {
        TabStops {
            tabs: (0..columns).map(|i| i % INITIAL_TABSTOPS == 0).collect(),
        }
    }

    /// Remove all tabstops.
    #[inline]
    fn clear_all(&mut self) {
        unsafe {
            ptr::write_bytes(self.tabs.as_mut_ptr(), 0, self.tabs.len());
        }
    }

    /// Increase tabstop capacity.
    #[inline]
    fn resize(&mut self, columns: usize) {
        let mut index = self.tabs.len();
        self.tabs.resize_with(columns, || {
            let is_tabstop = index.is_multiple_of(INITIAL_TABSTOPS);
            index += 1;
            is_tabstop
        });
    }
}

impl Index<Column> for TabStops {
    type Output = bool;

    fn index(&self, index: Column) -> &bool {
        &self.tabs[index.0]
    }
}

impl IndexMut<Column> for TabStops {
    fn index_mut(&mut self, index: Column) -> &mut bool {
        self.tabs.index_mut(index.0)
    }
}

/// Terminal version for escape sequence reports.
///
/// This returns the current terminal version as a unique number based on rio's
/// semver version. The different versions are padded to ensure that a higher semver version will
/// always report a higher version number.
fn version_number(mut version: &str) -> usize {
    if let Some(separator) = version.rfind('-') {
        version = &version[..separator];
    }

    let mut version_number = 0;

    let semver_versions = version.split('.');
    for (i, semver_version) in semver_versions.rev().enumerate() {
        let semver_number = semver_version.parse::<usize>().unwrap_or(0);
        version_number += usize::pow(100, i as u32) * semver_number;
    }

    version_number
}

/// Codepoints the narrow run scanner skips without a lookup, eight at a
/// time.
const LATIN_LANES: usize = 8;

/// The printable codepoints up to U+00FF: the two ranges `0x20..=0x7E`
/// and `0xA0..=0xFF`. Exactly the codepoints below U+0100 whose width
/// is one (the rest are controls with no width), and none of them ever
/// continues a grapheme cluster, so a run scanner can take them with no
/// width or class lookup. Pinned against the width table by a test.
#[inline]
fn is_latin_printable(cp: u32) -> bool {
    cp.wrapping_sub(0x20) <= 0x7E - 0x20 || cp.wrapping_sub(0xA0) <= 0xFF - 0xA0
}

/// Whether a codepoint of class `next` would continue the grapheme
/// cluster of a cell that holds exactly one codepoint of class `prev`,
/// freshly written. Inside a bulk run that is the only shape the
/// previous cell can have, so this pair test is the whole mode-2027
/// break decision; `try_cluster_append` does the same against a real
/// cell, marks and all.
#[inline]
fn continues_fresh_cell(prev: u8, next: u8) -> bool {
    use crate::grapheme_lut::{is_break_lut, start_state};
    let mut state = start_state(prev);
    !is_break_lut(prev, next, &mut state)
}

/// True when (`base`, `vs`) appears in Unicode's `emoji-variation-sequences.txt`,
/// i.e. `vs` (U+FE0F or U+FE0E) is defined to have an effect on this base.
/// Equivalent to kitty's `is_emoji_presentation_base` guard — the
/// actual widen/narrow decision is then
/// gated on the current cell's `Wide` state by the callers.
pub(crate) fn vs_is_valid_base(base: char, vs: char) -> bool {
    use rio_grapheme_width::emoji::Presentation;
    let mut buf = [0u8; 8];
    let n1 = base.encode_utf8(&mut buf).len();
    let n2 = vs.encode_utf8(&mut buf[n1..]).len();
    // SAFETY: two valid chars written consecutively remain valid UTF-8.
    let s = unsafe { core::str::from_utf8_unchecked(&buf[..n1 + n2]) };
    // `for_grapheme` returns `Some(explicit)` iff the sequence is in
    // VARIATION_MAP (forked from wezterm's emoji-variation-sequences.txt).
    Presentation::for_grapheme(s).1.is_some()
}

/// Whether `cps`, printed at the cursor, would land in a single cell
/// under the current clustering mode. This is the terminal's half of a
/// Glyph Protocol grapheme query (spec §5.3): it replays the decision
/// [`Crosswords::input`] makes for each codepoint, without touching
/// the grid. After the base, each codepoint either joins the cell, is
/// dropped (neither joins nor splits), or opens a new cell, which
/// fails the check:
///
/// - No width at all (a control): `input` ignores it. Dropped.
/// - Mode 2027 on, above Latin-1, no UAX #29 break: joins. An invalid
///   variation selector is ignored instead, and leaves the break state
///   untouched. Latin-1 never continues a cluster (the scalar and bulk
///   writers agree on that).
/// - Otherwise, zero width: mode 2027 drops it (the cluster rules just
///   said it starts a new cluster, and a mark with no base has nothing
///   to ride); legacy attaches it wcwidth-style. Either way, no split.
/// - Otherwise, a width: a new cell.
///
/// The base itself must open a cell: a zero-width or control codepoint
/// has none of its own.
pub(crate) fn grapheme_fits_one_cell(cps: &[char], clustering: bool) -> bool {
    use crate::codepoint_width::codepoint_width;
    use crate::grapheme_lut::{class_of, is_break_lut, start_state};

    let Some((&base, rest)) = cps.split_first() else {
        return false;
    };
    if !matches!(codepoint_width(base as u32), Some(w) if w > 0) {
        return false;
    }
    let mut prev = class_of(base);
    let mut state = start_state(prev);
    let mut last_cp = base;
    for &c in rest {
        let Some(width) = codepoint_width(c as u32) else {
            continue;
        };
        if clustering && c > '\u{FF}' {
            let class = class_of(c);
            // `try_cluster_append` rebuilds the state from the cell's
            // contents each time, so a codepoint it doesn't store
            // leaves no trace: probe on a copy, keep it only when
            // stored.
            let mut probe = state;
            if !is_break_lut(prev, class, &mut probe) {
                if matches!(c, '\u{FE0E}' | '\u{FE0F}') && !vs_is_valid_base(last_cp, c) {
                    continue;
                }
                state = probe;
                prev = class;
                last_cp = c;
                continue;
            }
        }
        if width == 0 {
            continue;
        }
        return false;
    }
    true
}

// Max size of the window title stack.
const TITLE_STACK_MAX_DEPTH: usize = 4096;

// Max size of the keyboard modes.
const KEYBOARD_MODE_STACK_MAX_DEPTH: usize = 8;

/// Where parser replies go when the PTY has a writer thread; see
/// [`Crosswords::set_reply_sink`].
pub struct ReplySink(pub Box<dyn Fn(String) + Send>);

#[derive(Debug)]
enum ReplyTarget {
    Custom(ReplySink),
    #[cfg(feature = "pty")]
    Writer(corcovado::channel::Sender<crate::event::Msg>),
}

impl std::ops::Deref for ReplySink {
    type Target = dyn Fn(String) + Send;
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl std::fmt::Debug for ReplySink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplySink")
    }
}

#[derive(Debug)]
pub struct Crosswords<U>
where
    U: EventListener,
{
    active_charset: CharsetIndex,
    mode: Mode,
    pub vi_mode_cursor: ViModeCursor,
    semantic_escape_chars: String,
    pub grid: Grid<Square>,
    inactive_grid: Grid<Square>,
    scroll_region: Range<Line>,
    /// The left and right margins (DECSLRM), as the columns between them
    /// (end exclusive). The whole width unless DECLRMM is set. Shared by
    /// both screens.
    horizontal_margins: Range<usize>,
    /// Where a parser reply (DA, DSR, DECRQM and the like) goes the
    /// moment it is produced, when the PTY has a writer thread; see
    /// [`Self::set_reply_sink`]. Without one, replies are events.
    reply_sink: Option<ReplyTarget>,
    /// Whether the PTY's reader compresses the history once the output
    /// has paused; see [`Self::set_compress_when_quiet`]. Shared with the
    /// reader, which looks at it without the terminal's lock.
    compress_when_quiet: Arc<AtomicBool>,
    /// LNM (mode 20) as the PTY's writer thread reads it, without the
    /// terminal's lock: the owner's keys are sent with a line feed after
    /// each carriage return while it's set; see [`Self::linefeed_mode_flag`].
    linefeed_mode: Arc<AtomicBool>,
    /// The configured palette, so a color query is answered here with
    /// the program's override or the configured color, without a trip
    /// to the owner of the terminal. Unset for an embedder that keeps
    /// its palette to itself; the query then goes out as an event.
    default_colors: Option<crate::config::colors::term::List>,
    /// Queries only the owner of the terminal can answer (the
    /// clipboard, the text area in pixels, a color when no palette was
    /// given) that went out as events and are not answered yet. While
    /// one is outstanding every reply goes the same way, so a program
    /// using one reply as a fence for another sees them in the order
    /// it asked.
    ui_queries_pending: u32,
    tabs: TabStops,
    event_proxy: U,
    pub selection: Option<Selection>,
    pub colors: TermColors,
    pub title: String,
    damage: TermDamageState,
    pub graphics: Graphics,
    /// Per-session registry of glyphs registered over Glyph Protocol
    /// (APC `25a1`). `None` until a program in this session actually
    /// uses the protocol, so terminals that never see a Glyph
    /// Protocol message pay zero cost — no Arc allocation, no
    /// per-frame attach call. Lazily initialised by `glyph_register`.
    /// Two tabs can register conflicting glyphs for the same
    /// codepoint; each `Crosswords` owns its own registry once
    /// initialised.
    #[cfg(feature = "graphics")]
    pub glyph_registry: Option<rio_graphics::glyph::glyph_registry::GlyphRegistry>,
    pub cursor_shape: CursorShape,
    pub default_cursor_shape: CursorShape,
    pub blinking_cursor: bool,
    /// Whether the cursor blinks by default: what `CSI 0 SP q` and a
    /// reset go back to, with `default_cursor_shape`.
    pub default_blinking_cursor: bool,
    /// The user chose the default blink, so mode 12 (`?12h`/`?12l`) is
    /// ignored: a program using it could otherwise stop
    /// the blink for good, mode 12 having no way back to the default.
    /// DECSCUSR, which has one, still applies.
    ignore_blink_mode: bool,
    /// Whether the cursor still follows the defaults: no program chose a
    /// style since the last `CSI 0 SP q` or reset. Only then does a new
    /// default (a config reload) change the cursor on screen, so a
    /// reload doesn't undo a program's insert-mode beam.
    cursor_is_default: bool,
    pub window_id: WindowId,
    pub route_id: usize,
    title_stack: Vec<String>,
    pub current_directory: Option<std::path::PathBuf>,

    /// Whether a `TerminalDamaged` event is already in flight to the renderer.
    /// Set by PTY thread before sending; cleared by renderer after extracting damage.
    pub damage_event_in_flight: bool,

    /// When the last BSU of the active synchronized update arrived.
    pub sync_update_started: Option<crate::time::Instant>,
    frame_callbacks_enabled: bool,
    cancelled_frame_wakeup: bool,
    pending_frame_callback: Option<u32>,
    frame_clock: Option<Box<frame_clock::FrameClock>>,
    /// Whether the embedder handles OSC 7501. Off by default: until an
    /// embedder opts in, the support query goes unanswered (so programs
    /// don't believe in a protocol nobody acts on) and reports are
    /// dropped here instead of waking the embedder for nothing.
    program_status_enabled: bool,
    /// Keyboard focus as the host last reported it. To the program a pane
    /// in a background tab or split is unfocused, so hosts report their
    /// own pane switches too. Read when a program enables focus events.
    focused: bool,
    /// Whether an OSC 7501 report arrived since the last full reset.
    /// Until one does, prompts and resets send no program-status events,
    /// so terminals that never use the protocol never wake the embedder
    /// for it.
    program_status_seen: bool,
    /// Whether the frontend answers Glyph Protocol grapheme queries
    /// (`q;grapheme=`). Only a host that shapes the cluster the way
    /// it draws it can answer, so this is off until one opts in, and
    /// both the `cap=grapheme` advertisement and the
    /// `reason=unsupported` reply follow it.
    glyph_grapheme_query: bool,
    /// Glyph Protocol payload formats accepted; see
    /// [`Self::set_glyph_formats`].
    glyph_formats: &'static [crate::ansi::glyph_protocol::GlyphFormat],

    /// When the running shell command started its output (OSC 133 `C`),
    /// so `D` can report how long it ran. `None` between commands.
    command_started_at: Option<crate::time::Instant>,

    /// What DECRQM callers see after a full reset: the
    /// consumer-configured default for grapheme clustering (mode
    /// 2027). On by default; embedders serving legacy wcwidth
    /// consumers flip it
    /// via [`set_grapheme_clustering`](Self::set_grapheme_clustering).
    grapheme_clustering_default: bool,

    // The stack for the keyboard modes.
    modify_other_keys: u8,
    keyboard_mode_stack: [u8; KEYBOARD_MODE_STACK_MAX_DEPTH],
    keyboard_mode_idx: usize,
    inactive_keyboard_mode_stack: [u8; KEYBOARD_MODE_STACK_MAX_DEPTH],
    inactive_keyboard_mode_idx: usize,
}

/// The focus event a program asked for with DECSET 1004: CSI I when
/// focused, CSI O when not.
pub fn focus_report(focused: bool) -> &'static str {
    if focused {
        "\x1b[I"
    } else {
        "\x1b[O"
    }
}

impl<U: EventListener> Crosswords<U> {
    pub fn new<D: Dimensions>(
        dimensions: D,
        cursor_shape: CursorShape,
        event_proxy: U,
        window_id: WindowId,
        route_id: usize,
        scrollback_history_limit: usize,
    ) -> Crosswords<U> {
        let cols = dimensions.columns();
        let rows = dimensions.screen_lines();
        let grid = Grid::new(rows, cols, scrollback_history_limit);
        let alt = Grid::new(rows, cols, 0);

        let scroll_region = Line(0)..Line(rows as i32);
        let semantic_escape_chars = String::from(",│`|:\"' ()[]{}<>\t\0");
        let term_colors = TermColors::default();
        // Regex used for the default URL hint.
        let _url_regex: &str = "(ipfs:|ipns:|magnet:|mailto:|gemini://|gopher://|https://|http://|news:|file:|git://|ssh:|ftp://)\
                         [^\u{0000}-\u{001F}\u{007F}-\u{009F}<>\"\\s{-}\\^⟨⟩`\\\\]+";

        Crosswords {
            vi_mode_cursor: ViModeCursor::new(grid.cursor.pos),
            semantic_escape_chars,
            selection: None,
            grid,
            inactive_grid: alt,
            active_charset: CharsetIndex::default(),
            scroll_region,
            horizontal_margins: 0..cols,
            reply_sink: None,
            compress_when_quiet: Arc::new(AtomicBool::new(false)),
            linefeed_mode: Arc::new(AtomicBool::new(false)),
            default_colors: None,
            ui_queries_pending: 0,
            event_proxy,
            colors: term_colors,
            title: String::from(""),
            tabs: TabStops::new(cols),
            mode: Mode::SHOW_CURSOR
                | Mode::LINE_WRAP
                | Mode::ALTERNATE_SCROLL
                | Mode::URGENCY_HINTS
                | Mode::GRAPHEME_CLUSTER,
            grapheme_clustering_default: true,
            damage: TermDamageState::new(rows),
            graphics: Graphics::new(&dimensions),
            #[cfg(feature = "graphics")]
            glyph_registry: None,
            default_cursor_shape: cursor_shape,
            cursor_shape,
            blinking_cursor: false,
            default_blinking_cursor: false,
            ignore_blink_mode: false,
            cursor_is_default: true,
            window_id,
            route_id,
            title_stack: Default::default(),
            current_directory: None,
            damage_event_in_flight: false,
            sync_update_started: None,
            frame_callbacks_enabled: false,
            cancelled_frame_wakeup: false,
            pending_frame_callback: None,
            frame_clock: None,
            program_status_enabled: false,
            focused: false,
            program_status_seen: false,
            glyph_grapheme_query: false,
            glyph_formats: crate::ansi::glyph_protocol::GlyphFormat::ALL,
            command_started_at: None,
            modify_other_keys: 0,
            keyboard_mode_stack: Default::default(),
            keyboard_mode_idx: 0,
            inactive_keyboard_mode_stack: Default::default(),
            inactive_keyboard_mode_idx: 0,
        }
    }

    /// Only a host that drives frame opportunities can advertise callbacks.
    pub fn set_frame_callbacks_enabled(&mut self, enabled: bool) {
        self.frame_callbacks_enabled = enabled;
        if !enabled {
            self.pending_frame_callback = None;
            self.frame_clock = None;
            self.cancelled_frame_wakeup = false;
        }
    }

    /// The PTY driver must schedule a snapshot even for a request with
    /// no cell changes. Hold it behind synchronized output like damage.
    pub fn frame_callback_pending(&self) -> bool {
        self.pending_frame_callback.is_some()
    }

    /// Cancellation can arrive after the PTY queued a callback-only wakeup.
    pub fn frame_wakeup_pending(&self) -> bool {
        self.frame_callback_pending() || self.cancelled_frame_wakeup
    }

    #[inline]
    pub fn acknowledge_damage_event(&mut self) {
        self.damage_event_in_flight = false;
        self.cancelled_frame_wakeup = false;
    }

    pub fn frame_callback_deadline(&self) -> Option<crate::time::Instant> {
        self.frame_clock.as_ref()?.deadline
    }

    pub fn frame_needs_snapshot(&self) -> bool {
        self.frame_callback_pending() && self.frame_callback_deadline().is_none()
    }

    /// A snapshot from a host observing every display opportunity.
    pub fn schedule_frame_callback(
        &mut self,
        at: crate::time::Instant,
        interval_us: u32,
    ) -> Option<crate::time::Instant> {
        self.schedule_callback_at(at, interval_us, true, None)
    }

    /// Event-driven hosts may have no further redraw until the reply.
    /// Never extrapolate a long stall from these samples. The optional
    /// pair holds the predicted redraw instant and observed display ticks
    /// since the previous sample (0 unknown, 3 or more saturated).
    pub fn schedule_event_frame_callback(
        &mut self,
        at: crate::time::Instant,
        interval_us: u32,
        target: Option<(crate::time::Instant, u8)>,
    ) -> Option<crate::time::Instant> {
        self.schedule_callback_at(at, interval_us, false, target)
    }

    fn schedule_callback_at(
        &mut self,
        at: crate::time::Instant,
        interval_us: u32,
        independent: bool,
        target: Option<(crate::time::Instant, u8)>,
    ) -> Option<crate::time::Instant> {
        if !self.frame_callback_pending() || self.synchronized_output() {
            return None;
        }
        let deadline =
            self.frame_clock
                .as_mut()?
                .schedule(at, interval_us, independent, target);
        if deadline.is_none() {
            self.frame_ready();
        }
        deadline
    }

    /// Timer events can race replacement, cancellation and a new sync hold.
    pub fn dispatch_frame_callback(&mut self, now: crate::time::Instant) {
        if let Some((id, _)) = self.take_due_frame(now, false) {
            self.send_frame_ready(id);
        }
    }

    /// On-demand hosts may rearm their single timer for a bounded recovery
    /// window. A fresh snapshot replaces that window. Never queue replies.
    pub fn dispatch_event_frame_callback(
        &mut self,
        now: crate::time::Instant,
    ) -> Option<crate::time::Instant> {
        let (id, next) = self.take_due_frame(now, true)?;
        self.send_frame_ready(id);
        next
    }

    fn take_due_frame(
        &mut self,
        now: crate::time::Instant,
        recover: bool,
    ) -> Option<(u32, Option<crate::time::Instant>)> {
        let clock = self.frame_clock.as_mut()?;
        if let Some(at) = clock.deadline {
            if now < at {
                return None;
            }
            clock.timer_fired(now);
        } else if !recover || !clock.recovery_due(now) {
            return None;
        }
        if self.pending_frame_callback.is_none() || self.synchronized_output() {
            self.frame_clock.as_mut()?.stop_recovery();
            return None;
        }
        let id = self.pending_frame_callback.take()?;
        let clock = self.frame_clock.as_mut()?;
        clock.delivered(crate::time::Instant::now());
        let next = if recover {
            clock.arm_recovery(now)
        } else {
            None
        };
        Some((id, next))
    }

    /// The writer can append directly only after draining its inbox and
    /// checking the UI query fence under the same terminal lock.
    #[cfg(feature = "pty")]
    pub(crate) fn dispatch_writer_frame(
        &mut self,
        now: crate::time::Instant,
        recover: bool,
    ) -> (Option<u32>, Option<crate::time::Instant>) {
        let Some((id, next)) = self.take_due_frame(now, recover) else {
            return (None, None);
        };
        if self.ui_queries_pending == 0
            && matches!(self.reply_sink, Some(ReplyTarget::Writer(_)))
        {
            (Some(id), next)
        } else {
            self.send_frame_ready(id);
            (None, next)
        }
    }

    fn send_frame_ready(&mut self, id: u32) {
        #[cfg(feature = "pty")]
        if let Some(ReplyTarget::Writer(tx)) = &self.reply_sink {
            if self.ui_queries_pending == 0 {
                let _ = tx.send(crate::event::Msg::FrameReady(id));
                return;
            }
        }
        let reply = crate::event::FrameReply(id);
        if self.reply_sink.is_none() {
            self.event_proxy
                .send_frame_ready(self.route_id, self.window_id, reply);
        } else {
            // Custom sinks and ordered UI events take ownership.
            self.reply(reply.into_string());
        }
    }

    /// Immediate fallback for hosts without a cadence estimate.
    pub fn frame_ready(&mut self) {
        if !self.synchronized_output() && self.frame_needs_snapshot() {
            if let Some(id) = self.pending_frame_callback.take() {
                if let Some(clock) = &mut self.frame_clock {
                    clock.delivered(crate::time::Instant::now());
                }
                self.send_frame_ready(id);
            }
        }
    }

    /// Configure the default for grapheme cluster processing (DEC
    /// private mode 2027): applied immediately and restored by RIS. A
    /// program's DECSET/DECRST still wins at runtime. Defaults to
    /// enabled; consumers whose renderers or downstream protocols
    /// assume legacy wcwidth cell layout can turn it off.
    /// Opt in to OSC 7501 program status: answer the support query and
    /// send reports and lifecycle events to the listener.
    pub fn set_program_status_enabled(&mut self, enabled: bool) {
        self.program_status_enabled = enabled;
    }

    /// Opt in to Glyph Protocol grapheme queries: the `s` reply lists
    /// `cap=grapheme` and `q;grapheme=` is forwarded to the listener
    /// as [`RioEvent::GlyphProtocolGraphemeQuery`]. The listener MUST
    /// answer every forwarded query, since clients pipeline them and
    /// wait for replies in order, and pass the answer back like the
    /// other queries it answers, so the replies behind it keep their
    /// place.
    pub fn set_glyph_grapheme_query(&mut self, enabled: bool) {
        self.glyph_grapheme_query = enabled;
    }

    /// The Glyph Protocol payload formats this terminal accepts, for a
    /// frontend that draws registered glyphs itself and draws only
    /// some. Every format by default; none switches the protocol off.
    pub fn set_glyph_formats(
        &mut self,
        formats: &'static [crate::ansi::glyph_protocol::GlyphFormat],
    ) {
        self.glyph_formats = formats;
    }

    pub fn set_grapheme_clustering(&mut self, enabled: bool) {
        self.grapheme_clustering_default = enabled;
        self.mode.set(Mode::GRAPHEME_CLUSTER, enabled);
    }

    /// Everything on screen changed. No event goes out from here: the
    /// thread draining the PTY announces whatever damage a burst left
    /// once, at its end, so a scroll or a clear in the middle of output
    /// does not wake the UI thread a second time. A viewport change
    /// made from the UI thread asks for its own render, see
    /// [`Self::scroll_display`].
    pub fn mark_fully_damaged(&mut self) {
        self.damage.full = true;
    }

    /// Ask the owner of the terminal to render. For a change made
    /// outside the PTY thread's parse path, a viewport scroll or a
    /// selection from the UI, since no burst follows to announce it.
    pub fn request_render(&self) {
        self.event_proxy
            .send_event(RioEvent::RenderRoute(self.route_id), self.window_id);
    }

    #[inline]
    pub fn is_fully_damaged(&self) -> bool {
        self.damage.full
    }

    #[must_use]
    pub fn damage(&mut self) -> TermDamage<'_> {
        // Ensure the entire terminal is damaged after entering insert mode.
        // Leaving is handled in the ansi handler.
        if self.mode.contains(Mode::INSERT) {
            self.mark_fully_damaged();
        }

        let cursor = self.rendered_cursor_pos();
        let previous_cursor = mem::replace(&mut self.damage.last_cursor, cursor);

        if self.damage.full || self.damage.scroll.is_some() {
            return TermDamage::Full;
        }

        // Add information about old cursor position and new one if they are not the same, so we
        // cover everything that was produced by `Term::input`.
        if self.damage.last_cursor != previous_cursor {
            // Damage the line the previous cursor was on. The lines are
            // the active area's rows; in vi mode the cursor can be on a
            // scrollback row, which has no line here and is skipped.
            if let Ok(line) = usize::try_from(previous_cursor.row.0) {
                if line < self.damage.lines.len() {
                    self.damage.damage_line(line);
                }
            }
        }

        // Always damage current cursor.
        // self.damage_cursor();

        // NOTE: damage which changes all the content when the display offset is non-zero (e.g.
        // scrolling) is handled via full damage.
        let display_offset = self.grid.display_offset();
        TermDamage::Partial(TermDamageIterator::new(&self.damage.lines, display_offset))
    }

    /// The grid position of the cursor a renderer draws: the vi cursor
    /// in vi mode, the terminal cursor otherwise. The row may be in
    /// scrollback in vi mode.
    fn rendered_cursor_pos(&self) -> Pos {
        if self.mode.contains(Mode::VI) {
            self.vi_mode_cursor.pos
        } else {
            self.grid.cursor.pos
        }
    }

    /// Peek damage event based on current damage state. A cursor move
    /// is partial damage, not cursor-only: a renderer that shapes the
    /// cursor cell as a run of its own rebuilds the row it left and the
    /// row it is on, from the rows it already holds.
    pub fn peek_damage_event(&self) -> Option<TerminalDamage> {
        if self.damage.full {
            Some(TerminalDamage::Full)
        } else if let Some(scroll) = self.damage.scroll {
            Some(TerminalDamage::Scroll(scroll))
        } else if self.damage.lines.iter().any(|line| line.is_damaged())
            || self.damage.last_cursor != self.rendered_cursor_pos()
        {
            Some(TerminalDamage::Partial)
        } else {
            None
        }
    }

    /// Consume the frame's damage, to be called before the snapshot
    /// that draws it. The consumer snapshots the cursor along with the
    /// rows, so the position is painted once this frame is consumed;
    /// without recording it `peek_damage_event` would report the move
    /// forever. A cursor move marks no row: the row it left and the row
    /// it is on did not change, and a renderer that shapes the cursor
    /// cell as a run of its own rebuilds both from the rows it holds.
    #[inline]
    pub fn reset_damage(&mut self) {
        if self.damage.full {
            self.damage.view_offset = self.grid.display_offset();
        }
        self.damage.reset();
        self.damage.last_cursor = self.rendered_cursor_pos();
    }

    /// Whether a synchronized update (mode 2026) is active, during which
    /// the renderer should keep presenting the previous frame.
    #[inline]
    pub fn synchronized_output(&self) -> bool {
        self.mode.contains(Mode::SYNC_UPDATE)
    }

    /// When the active synchronized update expires, if one is active.
    #[inline]
    pub fn sync_update_deadline(&self) -> Option<crate::time::Instant> {
        if !self.synchronized_output() {
            return None;
        }
        self.sync_update_started
            .map(|started| started + SYNC_UPDATE_TIMEOUT)
    }

    /// Whether the active synchronized update has outlived its deadline.
    #[inline]
    pub fn sync_update_expired(&self, now: crate::time::Instant) -> bool {
        self.sync_update_deadline()
            .is_some_and(|deadline| deadline <= now)
    }

    /// End the active synchronized update, if any.
    #[inline]
    pub fn end_sync_update(&mut self) {
        self.mode.remove(Mode::SYNC_UPDATE);
        self.sync_update_started = None;
    }

    #[inline]
    pub fn display_offset(&self) -> usize {
        self.grid.display_offset()
    }

    #[inline]
    pub fn clear_saved_history(&mut self) {
        self.clear_screen(ClearMode::Saved);
    }

    /// Scroll so the previous (`forward = false`) or next prompt row
    /// starts at the top of the viewport. Prompts come from OSC 133
    /// marks; a run of consecutive prompt rows counts as one prompt.
    pub fn scroll_to_prompt(&mut self, forward: bool) {
        use crate::crosswords::grid::row::SemanticPrompt;

        let display_offset = self.grid.display_offset() as i32;
        let history = self.grid.history_size() as i32;
        let screen_lines = self.grid.screen_lines() as i32;
        let top = -display_offset;

        // The stored row's mark: a compressed row keeps it, read
        // without decoding.
        let mark = |line: i32| self.grid.raw.semantic_prompt(Line(line));
        let is_prompt_start = |line: i32| match mark(line) {
            SemanticPrompt::Prompt => true,
            SemanticPrompt::PromptContinuation => {
                line == -history || mark(line - 1) == SemanticPrompt::None
            }
            SemanticPrompt::None => false,
        };

        let target = if forward {
            (top + 1..screen_lines).find(|line| is_prompt_start(*line))
        } else {
            (-history..top).rev().find(|line| is_prompt_start(*line))
        };

        if let Some(line) = target {
            let new_offset = (-line).max(0);
            self.scroll_display(Scroll::Delta(new_offset - display_offset));
        }
    }

    #[inline]
    pub fn scroll_display(&mut self, scroll: Scroll) {
        let old_display_offset = self.grid.display_offset();
        self.grid.scroll_display(scroll);
        self.event_proxy
            .send_event(RioEvent::MouseCursorDirty, self.window_id);

        self.clamp_vi_cursor_to_viewport();
        self.vi_mode_recompute_selection();

        // Damage everything if display offset changed. This is a
        // viewport operation from the UI thread, so no PTY drain will
        // announce the damage; ask for the render here.
        if old_display_offset != self.grid.display_offset() {
            self.mark_fully_damaged();
            self.request_render();
            // Scrolling changes image positions on screen
            if !self.graphics.kitty_placements.is_empty() {
                self.graphics.kitty_graphics_dirty = true;
            }
        }
    }

    /// Lines ever evicted off the scrollback ring (see
    /// `Grid::lines_evicted`).
    #[inline]
    pub fn lines_evicted(&self) -> u64 {
        self.grid.lines_evicted()
    }

    #[inline]
    pub fn bottommost_line(&self) -> Line {
        self.grid.bottommost_line()
    }

    /// Keeps the vi cursor on a row and column the viewport shows. The
    /// viewport runs from the display offset into scrollback to the
    /// bottom row of the grid minus that offset.
    fn clamp_vi_cursor_to_viewport(&mut self) {
        let viewport_top = Line(-(self.grid.display_offset() as i32));
        let viewport_bottom = viewport_top + self.grid.bottommost_line();
        let pos = &mut self.vi_mode_cursor.pos;
        pos.row = std::cmp::max(std::cmp::min(pos.row, viewport_bottom), viewport_top);
        pos.col = std::cmp::min(pos.col, self.grid.last_column());
    }

    #[inline]
    pub fn colors(&self) -> &TermColors {
        &self.colors
    }

    /// Get queues to update graphic data. If both queues are empty, it returns
    /// `None`.
    #[inline]
    pub fn graphics_take_queues(&mut self) -> Option<UpdateQueues> {
        self.graphics.take_queues()
    }

    #[inline]
    pub fn send_graphics_updates(&mut self) {
        if self.graphics.has_pending_updates() {
            if let Some(queues) = self.graphics.take_queues() {
                self.event_proxy.send_event(
                    RioEvent::UpdateGraphics {
                        route_id: self.route_id,
                        queues,
                    },
                    self.window_id,
                );
            }
        }
    }

    #[inline]
    pub fn exit(&mut self)
    where
        U: EventListener,
    {
        self.event_proxy
            .send_event(RioEvent::CloseTerminal(self.route_id), self.window_id);
    }

    pub fn resize<S: Dimensions>(&mut self, size: S) {
        let old_cols = self.grid.columns();
        let old_lines = self.grid.screen_lines();
        let num_cols = size.columns();
        let num_lines = size.screen_lines();

        if old_cols == num_cols && old_lines == num_lines {
            // Same grid, but the cell size may still have changed (a
            // font or DPI change that kept cols/rows constant). Keep
            // the graphics cell metrics and placements in sync so
            // cell-sized images keep tracking the grid.
            if self.graphics.cell_width != size.square_width()
                || self.graphics.cell_height != size.square_height()
            {
                self.end_sync_update();
                self.graphics.resize(&size);
                let cell_w = self.graphics.cell_width.round() as usize;
                let cell_h = self.graphics.cell_height.round() as usize;
                if cell_w > 0 && cell_h > 0 {
                    for p in self.graphics.kitty_placements.values_mut() {
                        let (iw, ih) = self
                            .graphics
                            .kitty_images
                            .get(&p.image_id)
                            .map(|s| (s.data.width, s.data.height))
                            .unwrap_or((0, 0));
                        p.rescale(iw, ih, cell_w, cell_h);
                    }
                    for p in self
                        .graphics
                        .kitty_inactive_screen
                        .kitty_placements
                        .values_mut()
                    {
                        let (iw, ih) = self
                            .graphics
                            .kitty_inactive_screen
                            .kitty_images
                            .get(&p.image_id)
                            .map(|s| (s.data.width, s.data.height))
                            .unwrap_or((0, 0));
                        p.rescale(iw, ih, cell_w, cell_h);
                    }
                    if !self.graphics.kitty_placements.is_empty()
                        || !self
                            .graphics
                            .kitty_inactive_screen
                            .kitty_placements
                            .is_empty()
                    {
                        self.graphics.kitty_graphics_dirty = true;
                    }
                }
            }
            info!("Crosswords::resize dimensions unchanged");
            return;
        }
        self.end_sync_update();
        // Move vi mode cursor with the content.
        let history_size = self.history_size();
        let mut delta = num_lines as i32 - old_lines as i32;
        let min_delta =
            std::cmp::min(0, num_lines as i32 - self.grid.cursor.pos.row.0 - 1);

        delta = std::cmp::min(std::cmp::max(delta, min_delta), history_size as i32);
        self.vi_mode_cursor.pos.row += delta;

        // Image placements (kitty and sixel/iTerm2) anchor at absolute
        // rows. A column reflow moves content to different rows, so ask
        // each grid to record an exact old-row to new-row mapping while
        // it reflows, but only when that grid's screen actually has
        // placements; tracking costs a Vec sized to the ring. Vertical
        // resizes never move content in absolute row space and produce
        // no remap.
        let active_has_placements = !self.graphics.kitty_placements.is_empty()
            || !self.graphics.atlas_placements.is_empty();
        let inactive_has_placements = !self
            .graphics
            .kitty_inactive_screen
            .kitty_placements
            .is_empty()
            || !self
                .graphics
                .kitty_inactive_screen
                .atlas_placements
                .is_empty();

        let is_alt = self.mode.contains(Mode::ALT_SCREEN);
        self.grid.track_reflow_remap = active_has_placements;
        self.inactive_grid.track_reflow_remap = inactive_has_placements;
        self.grid.resize(!is_alt, num_lines, num_cols);
        self.inactive_grid.resize(is_alt, num_lines, num_cols);
        self.grid.track_reflow_remap = false;
        self.inactive_grid.track_reflow_remap = false;
        let active_remap = self.grid.reflow_remap.take();
        let inactive_remap = self.inactive_grid.reflow_remap.take();

        // Invalidate selection and tabs only when necessary.
        if old_cols != num_cols {
            self.selection = None;

            // Recreate tabs list.
            self.tabs.resize(num_cols);
        } else if let Some(selection) = self.selection.take() {
            let max_lines = std::cmp::max(num_lines, old_lines) as i32;
            let range = Line(0)..Line(max_lines);
            self.selection = selection.rotate(&self.grid, &range, -delta);
        }

        self.clamp_vi_cursor_to_viewport();

        // Reset scrolling region and margins.
        self.scroll_region = Line(0)..Line(self.grid.screen_lines() as i32);
        self.reset_horizontal_margins();

        // Resize damage information.
        self.damage.resize(num_lines);

        // Update size information for graphics.
        self.graphics.resize(&size);

        // Rescale overlay placements for the new cell size (cell-sized
        // placements track the grid; native-size ones keep their pixel
        // dimensions). Active and inactive screens both get the
        // treatment so alt-screen images aren't stale on swap-back.
        let cell_w = self.graphics.cell_width.round() as usize;
        let cell_h = self.graphics.cell_height.round() as usize;
        if cell_w > 0 && cell_h > 0 {
            for p in self.graphics.kitty_placements.values_mut() {
                let (iw, ih) = self
                    .graphics
                    .kitty_images
                    .get(&p.image_id)
                    .map(|s| (s.data.width, s.data.height))
                    .unwrap_or((0, 0));
                p.rescale(iw, ih, cell_w, cell_h);
            }
            for p in self
                .graphics
                .kitty_inactive_screen
                .kitty_placements
                .values_mut()
            {
                let (iw, ih) = self
                    .graphics
                    .kitty_inactive_screen
                    .kitty_images
                    .get(&p.image_id)
                    .map(|s| (s.data.width, s.data.height))
                    .unwrap_or((0, 0));
                p.rescale(iw, ih, cell_w, cell_h);
            }
        }

        // Re-anchor placements through the exact reflow row mapping:
        // each one moves to wherever its anchor row's content landed.
        // Kitty placements on a dropped row stay put (they float and
        // get culled off screen); sixel/iTerm2 placements are grid
        // content and are destroyed, along with any that a truncation
        // pushed past the ring end.
        if let Some(remap) = &active_remap {
            let max_abs =
                self.grid.lines_evicted() as i64 + self.grid.total_lines() as i64;
            for p in self.graphics.kitty_placements.values_mut() {
                if let Some(abs) = remap.remap_abs(p.dest_row) {
                    p.dest_row = abs;
                }
            }
            let before = self.graphics.atlas_placements.len();
            self.graphics.atlas_placements.retain_mut(|p| {
                match remap.remap_abs(p.abs_row) {
                    Some(abs) if abs < max_abs => {
                        p.abs_row = abs;
                        true
                    }
                    _ => false,
                }
            });
            if self.graphics.atlas_placements.len() != before {
                self.graphics.recount_atlas_keys();
                self.send_graphics_updates();
            }
        }
        if let Some(remap) = &inactive_remap {
            let max_abs = self.inactive_grid.lines_evicted() as i64
                + self.inactive_grid.total_lines() as i64;
            let inactive = &mut self.graphics.kitty_inactive_screen;
            for p in inactive.kitty_placements.values_mut() {
                if let Some(abs) = remap.remap_abs(p.dest_row) {
                    p.dest_row = abs;
                }
            }
            let before = inactive.atlas_placements.len();
            inactive
                .atlas_placements
                .retain_mut(|p| match remap.remap_abs(p.abs_row) {
                    Some(abs) if abs < max_abs => {
                        p.abs_row = abs;
                        true
                    }
                    _ => false,
                });
            if inactive.atlas_placements.len() != before {
                self.graphics.recount_inactive_atlas_keys();
                self.send_graphics_updates();
            }
        }

        // The renderer only refreshes its placement snapshot when it
        // sees the dirty flag, and resize invalidates positions even
        // when no placement field changed (history and viewport moved).
        if active_has_placements || inactive_has_placements {
            self.graphics.kitty_graphics_dirty = true;
        }
        self.expire_atlas_placements();
    }

    /// Toggle the vi mode.
    #[inline]
    pub fn toggle_vi_mode(&mut self)
    where
        U: EventListener,
    {
        self.mode ^= Mode::VI;

        if self.mode.contains(Mode::VI) {
            let display_offset = self.grid.display_offset() as i32;
            if self.grid.cursor.pos.row > self.grid.bottommost_line() - display_offset {
                // Move cursor to top-left if terminal cursor is not visible.
                let pos = Pos::new(Line(-display_offset), Column(0));
                self.vi_mode_cursor.pos = pos;
            } else {
                // Reset vi mode cursor position to match primary cursor.
                self.vi_mode_cursor.pos = self.grid.cursor.pos;
            }
        }

        // Update UI about cursor blinking state changes.
        self.event_proxy
            .send_event(RioEvent::CursorBlinkingChange, self.window_id);
    }

    /// Update the active selection to match the vi mode cursor position.
    #[inline]
    fn vi_mode_recompute_selection(&mut self) {
        // Require vi mode to be active.
        if !self.mode.contains(Mode::VI) {
            return;
        }

        // Update only if non-empty selection is present.
        if let Some(selection) = self.selection.as_mut().filter(|s| !s.is_empty()) {
            selection.update(self.vi_mode_cursor.pos, Side::Left);
            selection.include_all();
        }
    }

    #[inline]
    pub fn vi_motion(&mut self, motion: ViMotion)
    where
        U: EventListener,
    {
        // Require vi mode to be active.
        if !self.mode.contains(Mode::VI) {
            return;
        }

        // Move cursor.
        self.vi_mode_cursor = self.vi_mode_cursor.motion(self, motion);
        self.vi_mode_recompute_selection();
    }

    /// Move vi cursor to a point in the grid.
    #[inline]
    pub fn vi_goto_pos(&mut self, pos: Pos)
    where
        U: EventListener,
    {
        // Move viewport to make pos visible.
        self.scroll_to_pos(pos);

        // Move vi cursor to the pos.
        self.vi_mode_cursor.pos = pos;

        self.vi_mode_recompute_selection();
    }

    /// Scroll display to point if it is outside of viewport.
    #[inline]
    pub fn scroll_to_pos(&mut self, pos: Pos)
    where
        U: EventListener,
    {
        let display_offset = self.grid.display_offset() as i32;
        let screen_lines = self.grid.screen_lines() as i32;

        if pos.row < -display_offset {
            let lines = pos.row + display_offset;
            self.scroll_display(Scroll::Delta(-lines.0));
        } else if pos.row >= (screen_lines - display_offset) {
            let lines = pos.row + display_offset - screen_lines + 1i32;
            self.scroll_display(Scroll::Delta(-lines.0));
        }
    }

    /// Jump to the end of a wide cell.
    pub fn expand_wide(&self, mut pos: Pos, direction: Direction) -> Pos {
        use crate::crosswords::square::Wide;
        let wide = self.grid[pos.row][pos.col].wide();

        match direction {
            Direction::Right if matches!(wide, Wide::LeadingSpacer) => {
                pos.col = Column(1);
                pos.row += 1;
            }
            Direction::Right if matches!(wide, Wide::Wide) => {
                pos.col = std::cmp::min(pos.col + 1, self.grid.last_column());
            }
            Direction::Left if matches!(wide, Wide::Wide | Wide::Spacer) => {
                if matches!(wide, Wide::Spacer) {
                    pos.col -= 1;
                }

                let prev = pos.sub(&self.grid, Boundary::Grid, 1);
                if matches!(self.grid[prev].wide(), Wide::LeadingSpacer) {
                    pos = prev;
                }
            }
            _ => (),
        }

        pos
    }

    #[inline]
    pub fn semantic_escape_chars(&self) -> &str {
        &self.semantic_escape_chars
    }

    #[inline]
    pub fn wrapline(&mut self) {
        if !self.mode.contains(Mode::LINE_WRAP) {
            return;
        }

        // A row wraps onto the next only at the screen's edge, not at a
        // right margin short of it.
        if self.grid.cursor.pos.col == self.grid.last_column() {
            self.grid.cursor_cell().set_wrapline(true);
        }

        let semantic = self.grid.semantic;
        if self.grid.cursor.pos.row + 1 >= self.scroll_region.end {
            self.index();
        } else {
            self.damage_cursor();
            self.grid.cursor.pos.row += 1;
        }

        self.grid.cursor.pos.col = Column(self.horizontal_margins.start);
        self.grid.cursor.should_wrap = false;
        self.damage_cursor();

        if semantic.content != crate::crosswords::square::SemanticContent::Output {
            self.grid.semantic = semantic;
            if semantic.content == crate::crosswords::square::SemanticContent::Prompt
                || !semantic.clear_eol
            {
                let row = self.grid.cursor.pos.row;
                self.grid.header_mut(row).set_semantic_prompt(
                    crate::crosswords::grid::row::SemanticPrompt::PromptContinuation,
                );
            }
        }
    }

    #[inline]
    fn semantic_line_feed(&mut self) {
        use crate::crosswords::square::SemanticContent;

        let state = &mut self.grid.semantic;
        if state.content == SemanticContent::Output {
            return;
        }
        if state.clear_eol {
            state.content = SemanticContent::Output;
            state.clear_eol = false;
        } else {
            let row = self.grid.cursor.pos.row;
            self.grid.header_mut(row).set_semantic_prompt(
                crate::crosswords::grid::row::SemanticPrompt::PromptContinuation,
            );
        }
    }

    pub fn history_size(&self) -> usize {
        self.grid
            .total_lines()
            .saturating_sub(self.grid.screen_lines())
    }

    /// Compress cold scrollback: history rows above the viewport, packed a
    /// block of rows at a time (byte planes, LZ4; about 25-30x smaller on
    /// real output; a block that LZ4 can't shrink is stored raw). Reading
    /// a compressed row decodes its block; changing one makes it plain
    /// again. Nothing else changes: text, snapshots, search and selection
    /// read the same.
    ///
    /// What reads decode: a snapshot, a copy or a search decodes into a
    /// scratch freed when it returns; other reads (what's drawn, vi
    /// motions) fill the blocks' caches, which stay until a call here
    /// drops them (scrolling back through history leaves them to the
    /// owner's next pass), except that a pass in steps (`max_blocks`)
    /// keeps the block just above the viewport decoded.
    /// A column resize decodes all the history to reflow it, and leaves it
    /// plain until this is called again.
    ///
    /// `max_blocks` bounds the work (`None`: all of it); the result says
    /// whether more is left, so an embedder can call it again while idle
    /// until it returns false. Call it once output has been quiet for a
    /// moment, and again after something read the history (a snapshot,
    /// a search) to drop the decoded copies. The rows the ring keeps past
    /// the history for a later grow (up to 1,000) are compressed too, and
    /// counted by [`history_memory`](Self::history_memory).
    pub fn compress_history(&mut self, max_blocks: Option<usize>) -> bool {
        // Both screens: the primary one is inactive under an alt-screen
        // program (the alt screen has no history).
        // One screen's after the other's, so a limited call does at most
        // about its limit.
        self.grid.compress_history(max_blocks)
            || self.inactive_grid.compress_history(max_blocks)
    }

    /// How much of the primary screen's history is compressed, and its
    /// memory.
    pub fn history_memory(&self) -> grid::compress::HistoryMemory {
        if self.mode.contains(Mode::ALT_SCREEN) {
            self.inactive_grid.history_memory()
        } else {
            self.grid.history_memory()
        }
    }

    /// How many blocks of history reads decoded, ever (both screens): what
    /// to look at to see whether a read (a scroll back, a search) left
    /// decoded copies, which [`compress_history`](Self::compress_history)
    /// drops.
    pub fn history_decodes(&self) -> u64 {
        self.grid.history_decodes() + self.inactive_grid.history_decodes()
    }

    /// Have the PTY's reader compress the history, outside the viewport, a
    /// block at a time, once nothing has woken it for a second (output, a
    /// resize). Off by default. It works while no one else has the
    /// terminal, so a frame or a flood is never waited for.
    pub fn set_compress_when_quiet(&mut self, on: bool) {
        self.compress_when_quiet.store(on, Ordering::Relaxed);
    }

    /// LNM as the PTY's writer thread reads it, kept up to date wherever the
    /// mode changes. In LNM, xterm's Return key sends CR LF; like Ghostty,
    /// the writer does that for every carriage return it writes (see
    /// `performer::Writer`).
    #[cfg(feature = "pty")]
    pub(crate) fn linefeed_mode_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.linefeed_mode)
    }

    #[inline]
    fn sync_linefeed_mode(&self) {
        self.linefeed_mode.store(
            self.mode.contains(Mode::LINE_FEED_NEW_LINE),
            Ordering::Relaxed,
        );
    }

    /// The flag behind [`set_compress_when_quiet`](Self::set_compress_when_quiet),
    /// for the reader.
    #[cfg(feature = "pty")]
    pub(crate) fn compress_when_quiet_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.compress_when_quiet)
    }

    /// Route parser replies to the PTY's writer thread instead of the
    /// event loop: each reply is handed to `sink` the moment the parser
    /// produces it, so it keeps its place among everything else bound
    /// for the PTY and is answered without crossing to the UI thread
    /// and back. None by default: an embedder that feeds bytes itself
    /// and has no PTY thread receives each reply as a `PtyWrite` event.
    pub fn set_reply_sink(&mut self, sink: Option<ReplySink>) {
        self.reply_sink = sink.map(ReplyTarget::Custom);
    }

    #[cfg(feature = "pty")]
    pub(crate) fn set_reply_writer(
        &mut self,
        writer: corcovado::channel::Sender<crate::event::Msg>,
    ) {
        self.reply_sink = Some(ReplyTarget::Writer(writer));
    }

    /// The configured palette, for answering color queries here; see
    /// `dynamic_color_sequence`. Set at creation and whenever the
    /// configuration changes it.
    pub fn set_default_colors(&mut self, colors: crate::config::colors::term::List) {
        self.default_colors = Some(colors);
    }

    /// Answer the program: handed to the PTY's writer, or sent as an
    /// event for the owner of the terminal to write. While a query the
    /// owner answers is outstanding, the event path keeps the order
    /// between the two: the reply takes the owner's queue behind the
    /// query, and counts as one more thing the owner has to pass back,
    /// so the fence stays up until it has and no reply made here in
    /// the meantime overtakes it.
    fn reply(&mut self, text: String) {
        match &self.reply_sink {
            Some(ReplyTarget::Custom(sink)) if self.ui_queries_pending == 0 => sink(text),
            #[cfg(feature = "pty")]
            Some(ReplyTarget::Writer(tx)) if self.ui_queries_pending == 0 => {
                let _ = tx.send(crate::event::Msg::Input(std::borrow::Cow::Owned(
                    text.into_bytes(),
                )));
            }
            Some(_) => {
                self.ui_query_sent();
                self.event_proxy
                    .send_event(RioEvent::PtyWrite(self.route_id, text), self.window_id)
            }
            None => self
                .event_proxy
                .send_event(RioEvent::PtyWrite(self.route_id, text), self.window_id),
        }
    }

    /// A query only the owner of the terminal can answer went out as
    /// an event: the clipboard, the text area in pixels, or a color
    /// when no palette was given. Its answer comes back through the
    /// owner's queue, so until [`Self::ui_query_answered`] says it has
    /// every reply takes that queue too, and a reply the program sends
    /// behind the query as a fence, in the same write or a later one,
    /// is answered after it. The color queries are answered here
    /// whenever the palette is known so the common fence idiom never
    /// leaves the PTY's threads.
    fn ui_query_sent(&mut self) {
        self.ui_queries_pending = self.ui_queries_pending.saturating_add(1);
    }

    /// The owner answered, or declined, one outstanding query, or
    /// passed back one reply that was routed through it; what it sent
    /// is queued for the PTY ahead of any reply made from here on.
    /// Called by the PTY's writer thread when that reaches it.
    pub fn ui_query_answered(&mut self) {
        self.ui_queries_pending = self.ui_queries_pending.saturating_sub(1);
    }

    /// Damage the entire line at the cursor position
    #[inline]
    pub fn damage_cursor_line(&mut self) {
        let cursor_line = self.grid.cursor.pos.row.0 as usize;
        self.damage_line(cursor_line);
    }

    /// Damage an entire line
    #[inline]
    pub fn damage_line(&mut self, line: usize) {
        self.damage.damage_line(line);
    }

    /// The cursor changed how it looks: DECTCEM showed or hid it, or
    /// DECSCUSR or the blinking mode changed its shape or blinking. A
    /// burst that does nothing else has to wake the renderer like any
    /// other, which the line damage does; the event that announces the
    /// change reaches the UI but marks nothing to draw, and goes to the
    /// focused terminal rather than this one. The cursor row shapes
    /// differently with the cursor on it, but it did not change: a
    /// renderer that shapes the cursor cell as a run of its own rebuilds
    /// it from the row it already holds, as for a cursor move, so no row
    /// is copied.
    fn damage_cursor_appearance(&mut self) {
        self.damage_cursor_line();
    }

    /// Show the cursor as `shape`, blinking or not, damaging it only if
    /// that is a change.
    fn show_cursor_style(&mut self, shape: CursorShape, blinking: bool) {
        if shape != self.cursor_shape || blinking != self.blinking_cursor {
            self.cursor_shape = shape;
            self.blinking_cursor = blinking;
            self.damage_cursor_appearance();
        }
    }

    /// Set the default cursor style, from the config. The cursor on
    /// screen takes it only while it follows the defaults: a style a
    /// program chose (an insert-mode beam) stays until it selects the
    /// default again, which then is the new one. `blinking` unset is a
    /// steady cursor that programs are free to make blink; set, it is
    /// the default and mode 12 is ignored.
    pub fn set_default_cursor_style(
        &mut self,
        shape: CursorShape,
        blinking: Option<bool>,
    ) {
        self.default_cursor_shape = shape;
        self.default_blinking_cursor = blinking.unwrap_or(false);
        self.ignore_blink_mode = blinking.is_some();
        let blinking = self.default_blinking_cursor;
        if self.cursor_is_default {
            self.show_cursor_style(shape, blinking);
        }
    }

    /// Mark the visible rows of `range` for the next snapshot. A
    /// selection or a highlight paints over rows without changing
    /// their content, so nothing else would copy them again. Both the
    /// row bits and the line damage are set: the bits pick the rows,
    /// the line damage makes the frame a partial one.
    pub fn damage_range_rows(&mut self, range: &SelectionRange) {
        let display_offset = self.grid.display_offset() as i32;
        let last_visible = self.grid.screen_lines() as i32 - 1;
        let start = (range.start.row.0 + display_offset).max(0);
        let end = (range.end.row.0 + display_offset).min(last_visible);
        for viewport_line in start..=end {
            // The stored bit: a compressed row stays compressed.
            self.grid
                .raw
                .set_dirty(Line(viewport_line - display_offset), true);
            self.damage.damage_line(viewport_line as usize);
        }
    }

    #[inline]
    pub fn damage_cursor(&mut self) {
        self.damage_cursor_line();

        // self.event_proxy.send_event(
        // RioEvent::TerminalDamaged {
        // route_id: self.route_id,
        // damage: TerminalDamage::CursorOnly(self.grid.cursor.pos.line, None),
        // },
        // self.window_id,
        // );
    }

    #[inline]
    pub fn damage_cursor_blink(&mut self) {
        // Only damage cursor for blink if cursor is visible and blinking is enabled
        let cursor_state = self.cursor();
        if cursor_state.is_visible() {
            // Use line-based damage for cursor blinking
            self.damage_cursor_line();

            // self.event_proxy.send_event(
            // RioEvent::TerminalDamaged {
            // route_id: self.route_id,
            // damage: TerminalDamage::CursorOnly,
            // },
            // self.window_id,
            // );
        }
    }

    /// Check if any rendering is actually needed
    #[inline]
    pub fn needs_render(&self) -> bool {
        // Always render if fully damaged
        if self.is_fully_damaged() {
            return true;
        }

        // Check if there's any partial damage
        if self.damage.scroll.is_some()
            || self.damage.lines.iter().any(|line| line.is_damaged())
        {
            return true;
        }

        // No rendering needed if no damage
        false
    }

    #[inline]
    fn scroll_down_relative(&mut self, origin: Line, mut lines: usize) {
        debug!(
            "Scrolling down relative: origin={}, lines={}",
            origin, lines
        );

        lines = std::cmp::min(
            lines,
            (self.scroll_region.end - self.scroll_region.start).0 as usize,
        );
        lines = std::cmp::min(lines, (self.scroll_region.end - origin).0 as usize);

        let region = origin..self.scroll_region.end;

        if self.has_horizontal_margins() {
            self.scroll_rect(region, lines, false);
            return;
        }

        // Scroll selection.
        self.selection = self
            .selection
            .take()
            .and_then(|s| s.rotate(&self.grid, &region, -(lines as i32)));

        // Scroll vi mode cursor. The region can reach below a viewport
        // scrolled into history, so the cursor stops at the viewport's
        // bottom row rather than the region's.
        let viewport_bottom =
            self.grid.bottommost_line() - self.grid.display_offset() as i32;
        let line = &mut self.vi_mode_cursor.pos.row;
        if region.start <= *line && region.end > *line {
            *line = std::cmp::min(*line + lines, region.end - 1);
            *line = std::cmp::min(*line, viewport_bottom);
        }

        // Scroll between origin and bottom
        self.grid.sync_template_style();
        let offset = self.grid.display_offset();
        let moved = self.grid.scroll_down_unmarked(&region, lines);
        self.damage_scroll(&region, -(lines as i32), moved, offset);
        // Partial-region scrolls move grid-plane images with their
        // content (kitty placements float and are not adjusted).
        self.shift_atlas_placements_in_region(&region, lines as i64);
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    pub fn scroll_up_relative(&mut self, origin: Line, mut lines: usize) {
        lines = std::cmp::min(
            lines,
            (self.scroll_region.end - self.scroll_region.start).0 as usize,
        );

        let region = origin..self.scroll_region.end;

        if self.has_horizontal_margins() {
            self.scroll_rect(region, lines, true);
            return;
        }

        // Scroll selection.
        if self.selection.is_some() {
            self.selection = self
                .selection
                .take()
                .and_then(|s| s.rotate(&self.grid, &region, lines as i32));
        }

        self.grid.sync_template_style();
        let pinned_offset = self.grid.display_offset();
        let moved = self.grid.scroll_up_unmarked(&region, lines);

        // Scroll vi mode cursor.
        let viewport_top = Line(-(self.grid.display_offset() as i32));
        let top = if region.start == 0 {
            viewport_top
        } else {
            region.start
        };
        let line = &mut self.vi_mode_cursor.pos.row;
        if (top <= *line) && region.end > *line {
            *line = std::cmp::max(*line - lines, top);
        }
        self.damage_scroll(&region, lines as i32, moved, pinned_offset);
        if !self.graphics.kitty_placements.is_empty() {
            // Placements whose rows all scrolled off the ring expire,
            // like kitty: the image data survives for future
            // placements, the placement itself dies with its content.
            let base = self.grid.lines_evicted() as i64;
            self.graphics
                .kitty_placements
                .retain(|_, p| p.dest_row + p.rows as i64 > base);
            self.graphics.kitty_graphics_dirty = true;
        }
        // Grid-plane images follow their content through region
        // scrolls; kitty placements float and are not adjusted.
        if region.start.0 == 0 {
            if (region.end.0 as usize) < self.grid.screen_lines() {
                // History grew under the fixed bottom rows.
                self.shift_atlas_placements_below(region.end, lines as i64);
            }
            // In-region content keeps its absolute rows (they moved
            // into history), so nothing else to do.
        } else {
            self.shift_atlas_placements_in_region(&region, -(lines as i64));
        }
        self.expire_atlas_placements();
    }

    /// Scroll the rectangle of `region`'s rows between the left and
    /// right margins up (or down) by `lines`, blanking the rows this
    /// vacates. The cells outside the margins stay, so this is no row
    /// rotation: it copies cells, never feeds scrollback, and damages
    /// the region's rows.
    fn scroll_rect(&mut self, region: Range<Line>, lines: usize, up: bool) {
        let Range {
            start: left,
            end: right,
        } = self.horizontal_margins;
        let lines = lines.min((region.end - region.start).0 as usize);
        if lines == 0 {
            return;
        }

        self.grid.sync_template_style();
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);

        // Wide chars cut by a margin can't move as a whole: blank them.
        for row in region.start.0..region.end.0 {
            self.split_wide_seam(Line(row), left, blank);
            self.split_wide_seam(Line(row), right, blank);
        }

        // The span of one row, held while it's written over another:
        // one buffer for every row moved.
        let mut span = Vec::with_capacity(right - left);
        let n = lines as i32;
        if up {
            for dst in region.start.0..region.end.0 - n {
                self.copy_row_span(Line(dst + n), Line(dst), left, right, &mut span);
            }
        } else {
            for dst in (region.start.0 + n..region.end.0).rev() {
                self.copy_row_span(Line(dst - n), Line(dst), left, right, &mut span);
            }
        }
        let vacated = if up {
            region.end.0 - n..region.end.0
        } else {
            region.start.0..region.start.0 + n
        };
        let columns = self.grid.columns();
        for row in vacated {
            let line = Line(row);
            let wrapline = self.grid[line][Column(columns - 1)].wrapline();
            let mut row = self.grid.row_mut(line);
            row.fill_cells(left, right, blank);
            row.or_has_styles(blank.carries_style());
            if right == columns && wrapline {
                // The flag lives on the last cell, which then counts as
                // written (the row's tail past `occ` holds only fill).
                if let Some(last) = row.last_mut() {
                    last.set_wrapline(true);
                }
            }
        }

        if self
            .selection
            .as_ref()
            .is_some_and(|s| s.intersects_range(region.clone()))
        {
            self.selection = None;
        }
        self.damage_region(&region);
        self.clip_atlas_placements(region.start.0, region.end.0, left, right);
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    /// Copy the cells `left..right` of row `src` over the same cells of
    /// row `dst`, keeping the WRAPLINE bit of `dst`'s last cell. `span`
    /// holds the cells in between; its contents are the caller's to
    /// ignore.
    fn copy_row_span(
        &mut self,
        src: Line,
        dst: Line,
        left: usize,
        right: usize,
        span: &mut Vec<Square>,
    ) {
        use crate::crosswords::grid::marks::MarkList;
        use crate::crosswords::grid::row::RowFlags;
        let columns = self.grid.columns();
        let src_row = self.grid.row(src);
        span.clear();
        span.extend_from_slice(&src_row.cells()[left..right]);
        // (Collecting nothing doesn't allocate: a row without marks costs
        // no heap.)
        let marks: Vec<(usize, MarkList)> = src_row
            .marks()
            .iter()
            .filter(|(c, _)| (left..right).contains(c))
            .map(|(c, list)| (c, MarkList::from_slice(list)))
            .collect();
        let src_header = src_row.header();
        let src_prompt = src_header.semantic_prompt();
        let has_extras = src_header.has_extras();
        let has_styles = src_header.has_styles();
        let placeholder = src_header.flags() & RowFlags::KITTY_VIRTUAL_PLACEHOLDER;

        let mut row = self.grid.row_mut(dst);
        {
            let (header, row_cells) = row.header_and_cells();
            let wrapline = row_cells[columns - 1].wrapline();
            row_cells[left..right].copy_from_slice(span);
            if right == columns {
                row_cells[columns - 1].set_wrapline(wrapline);
                header.set_fill_tail(true);
            }
            header.or_has_extras(has_extras);
            header.or_has_styles(has_styles);
            header.insert_flags(placeholder);
            // The row now holds cells of both rows.
            header.set_semantic_prompt(header.semantic_prompt().combine(src_prompt));
            header.set_occ(header.occ().max(right));
            header.set_dirty(true);
        }
        // Marks: only touch the row's table entry when there is
        // something to clear or to set.
        if !marks.is_empty() || row.as_ref().has_marks() {
            let row_marks = row.marks();
            row_marks.clear_range(left, right);
            for (col, list) in marks {
                row_marks.set(col, list);
            }
        }
    }

    /// Record that the rows of `region` moved up by `delta` lines,
    /// down when negative, as a move of viewport rows, with the display
    /// offset at `before` until then. A move that is not one rotation of
    /// one range damages the rows instead.
    fn damage_scroll(
        &mut self,
        region: &Range<Line>,
        delta: i32,
        moved: bool,
        before: usize,
    ) {
        if self.damage.full {
            return;
        }
        if before != self.damage.view_offset {
            self.mark_fully_damaged();
            return;
        }
        let offset = self.grid.display_offset();
        self.damage.view_offset = offset;
        if !moved {
            self.damage_region(region);
            return;
        }
        let screen = self.grid.screen_lines();
        let (start, end, delta) = if delta > 0 && region.start.0 == 0 && before != 0 {
            let slid = delta - (offset - before) as i32;
            if region.end.0 as usize + before < screen {
                // A fixed row below the region is on screen: the rows
                // above it slid while it stayed.
                self.mark_fully_damaged();
                return;
            }
            (0, screen, slid)
        } else {
            let start = region.start.0 as usize + offset;
            if start >= screen {
                return;
            }
            (start, (region.end.0 as usize + offset).min(screen), delta)
        };
        let scroll = match &mut self.damage.scroll {
            None => self
                .damage
                .scroll
                .insert(ScrollDamage { start, end, delta }),
            Some(scroll) if scroll.start == start && scroll.end == end => {
                scroll.delta += delta;
                scroll
            }
            Some(_) => {
                self.damage_view_rows(start, end);
                return;
            }
        };
        if scroll.delta.unsigned_abs() as usize >= end - start {
            self.damage.scroll = None;
            self.damage_view_rows(start, end);
        }
    }

    fn damage_view_rows(&mut self, start: usize, end: usize) {
        if start == 0 && end == self.grid.screen_lines() {
            self.mark_fully_damaged();
            return;
        }
        let offset = self.grid.display_offset() as i32;
        for y in start..end {
            // The stored bit: a compressed row stays compressed.
            self.grid.raw.set_dirty(Line(y as i32 - offset), true);
            self.damage.damage_line(y);
        }
    }

    fn damage_region(&mut self, region: &Range<Line>) {
        if region.start.0 == 0 && region.end.0 as usize == self.grid.screen_lines() {
            self.mark_fully_damaged();
            return;
        }
        self.grid.mark_region_dirty(region);
        for line in region.start.0..region.end.0 {
            self.damage.damage_line(line as usize);
        }
    }

    /// Drop sixel/iTerm2 placements whose rows all scrolled off the
    /// ring; the key recount frees images that lost their last
    /// placement (pixel store and GPU texture).
    fn expire_atlas_placements(&mut self) {
        if self.graphics.atlas_placements.is_empty() {
            return;
        }
        let base = self.grid.lines_evicted() as i64;
        let before = self.graphics.atlas_placements.len();
        self.graphics
            .atlas_placements
            .retain(|p| p.abs_row + p.rows as i64 > base);
        if self.graphics.atlas_placements.len() != before {
            self.graphics.recount_atlas_keys();
            self.graphics.kitty_graphics_dirty = true;
            self.send_graphics_updates();
        }
    }

    /// Clip sixel/iTerm2 placements against a cell-aligned hole in
    /// visible screen coordinates (DEC semantics: text and erasure
    /// remove exactly the covered image cells; the surviving pieces
    /// keep referencing the same texture with adjusted crops).
    pub fn clip_atlas_placements(
        &mut self,
        screen_row_start: i32,
        screen_row_end: i32,
        col_start: usize,
        col_end: usize,
    ) {
        if self.graphics.atlas_placements.is_empty() {
            return;
        }
        let base = self.grid.lines_evicted() as i64 + self.history_size() as i64;
        let hr0 = base + screen_row_start as i64;
        let hr1 = base + screen_row_end as i64;

        let old = std::mem::take(&mut self.graphics.atlas_placements);
        let mut next: Vec<crate::ansi::graphics::AtlasPlacement> =
            Vec::with_capacity(old.len());
        let mut changed = false;
        for placement in old {
            match placement.subtract_rect(hr0, hr1, col_start, col_end, &mut next) {
                None => next.push(placement),
                Some(()) => changed = true,
            }
        }
        self.graphics.atlas_placements = next;
        if changed {
            self.graphics.recount_atlas_keys();
            self.graphics.kitty_graphics_dirty = true;
            self.send_graphics_updates();
        }
    }

    /// Shift sixel/iTerm2 placements with a partial scroll region
    /// (DECSTBM): content inside the region moves by `delta` rows and
    /// clips at the region boundary, exactly like text; content
    /// outside is untouched. Full-screen scrolls never come here;
    /// absolute anchoring already handles them.
    fn shift_atlas_placements_in_region(
        &mut self,
        region: &std::ops::Range<Line>,
        delta: i64,
    ) {
        if self.graphics.atlas_placements.is_empty() {
            return;
        }
        let base = self.grid.lines_evicted() as i64 + self.history_size() as i64;
        let r0 = base + region.start.0 as i64;
        let r1 = base + region.end.0 as i64;

        let old = std::mem::take(&mut self.graphics.atlas_placements);
        let mut next: Vec<crate::ansi::graphics::AtlasPlacement> =
            Vec::with_capacity(old.len());
        let mut changed = false;
        for placement in old {
            let p_r0 = placement.abs_row;
            let p_r1 = placement.abs_row + placement.rows as i64;
            if p_r1 <= r0 || p_r0 >= r1 {
                next.push(placement);
                continue;
            }
            changed = true;
            // Pieces outside the region stay put.
            placement.subtract_rect(r0, r1, 0, usize::MAX, &mut next);
            // The piece inside shifts, then clips at the region bounds.
            let ir0 = p_r0.max(r0);
            let ir1 = p_r1.min(r1);
            let inside = placement.slice(
                ir0,
                ir1,
                placement.col,
                placement.col + placement.columns,
            );
            let shifted_r0 = (inside.abs_row + delta).max(r0);
            let shifted_r1 = (inside.abs_row + delta + inside.rows as i64).min(r1);
            if shifted_r1 > shifted_r0 {
                // Clip in the pre-shift frame, then translate.
                let mut clipped = inside.slice(
                    shifted_r0 - delta,
                    shifted_r1 - delta,
                    inside.col,
                    inside.col + inside.columns,
                );
                clipped.abs_row += delta;
                next.push(clipped);
            }
        }
        self.graphics.atlas_placements = next;
        if changed {
            self.graphics.recount_atlas_keys();
            self.graphics.kitty_graphics_dirty = true;
            self.send_graphics_updates();
        }
    }

    /// A top-anchored partial scroll region grows history while the
    /// rows below the region stay visually fixed, which advances
    /// their absolute coordinates. Shift placements on those rows
    /// (splitting any placement straddling the boundary) so they stay
    /// glued to their fixed content.
    fn shift_atlas_placements_below(&mut self, boundary: Line, delta: i64) {
        if self.graphics.atlas_placements.is_empty() {
            return;
        }
        // The boundary in the space placements were anchored in,
        // BEFORE this scroll grew history by `delta`.
        let base = self.grid.lines_evicted() as i64 + self.history_size() as i64 - delta;
        let b = base + boundary.0 as i64;

        let old = std::mem::take(&mut self.graphics.atlas_placements);
        let mut next: Vec<crate::ansi::graphics::AtlasPlacement> =
            Vec::with_capacity(old.len());
        let mut changed = false;
        for placement in old {
            let p_r0 = placement.abs_row;
            let p_r1 = placement.abs_row + placement.rows as i64;
            if p_r1 <= b {
                next.push(placement);
                continue;
            }
            changed = true;
            if p_r0 < b {
                next.push(placement.slice(
                    p_r0,
                    b,
                    placement.col,
                    placement.col + placement.columns,
                ));
            }
            let mut below = placement.slice(
                p_r0.max(b),
                p_r1,
                placement.col,
                placement.col + placement.columns,
            );
            below.abs_row += delta;
            next.push(below);
        }
        self.graphics.atlas_placements = next;
        if changed {
            self.graphics.recount_atlas_keys();
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline(always)]
    pub fn write_at_cursor(&mut self, c: char) {
        let c = self.grid.cursor.charsets[self.active_charset].map(c);
        self.grid.sync_template_style();
        let template = self.cell_template();
        let template = self.bind_glyph(c, template);
        self.write_cell(c, template);
    }

    /// Glyph Protocol §6.3: a block codepoint printed while it has a
    /// registration keeps that registration. The cell carries its
    /// version in its extras (with the template's hyperlink, if any), so
    /// registering or clearing the codepoint later changes only text
    /// printed after it. Cells sharing a registration share one interned
    /// extras slot, and the extras mark-and-sweep is what tells the
    /// registry which replaced registrations are still shown.
    #[cfg(feature = "graphics")]
    fn bind_glyph(
        &mut self,
        c: char,
        mut template: crate::crosswords::square::Square,
    ) -> crate::crosswords::square::Square {
        if !crate::ansi::glyph_protocol::in_registration_block(c as u32) {
            return template;
        }
        let cp = c as u32;
        let Some(version) = self
            .glyph_registry
            .as_ref()
            .and_then(|registry| registry.bind(cp))
        else {
            return template;
        };
        // The common case, a cell with nothing else in its extras, is
        // answered by the print cache.
        let plain = template.extras_id().is_none();
        if plain {
            if let Some(id) = self.grid.extras_table.glyph_only(cp, version) {
                template.set_extras_id(Some(id));
                return template;
            }
        }
        let mut extras = template
            .extras_id()
            .and_then(|id| self.grid.extras_table.get(id))
            .cloned()
            .unwrap_or_default();
        extras.glyph = Some(version);
        let id = self.grid.alloc_extras(extras);
        if id != 0 {
            template.set_extras_id(Some(id));
            if plain {
                self.grid.extras_table.set_glyph_only(cp, version, id);
            }
        }
        template
    }

    #[cfg(not(feature = "graphics"))]
    #[inline]
    fn bind_glyph(
        &mut self,
        _c: char,
        template: crate::crosswords::square::Square,
    ) -> crate::crosswords::square::Square {
        template
    }

    /// Whether printed block codepoints need binding, so the bulk print
    /// paths, which write a whole run from one template, must hand them
    /// to the scalar writer.
    #[inline]
    fn binds_glyphs(&self) -> bool {
        #[cfg(feature = "graphics")]
        {
            self.glyph_registry.is_some()
        }
        #[cfg(not(feature = "graphics"))]
        {
            false
        }
    }

    /// Drop the replaced registrations no cell shows any more, on either
    /// screen, scrollback included (spec §9). Sweeps the extras tables
    /// first so only cells that still exist count.
    #[cfg(feature = "graphics")]
    fn reclaim_glyphs(&mut self) {
        let Some(registry) = self.glyph_registry.clone() else {
            return;
        };
        self.grid.reclaim_extras();
        self.inactive_grid.reclaim_extras();
        let mut in_use: rustc_hash::FxHashSet<u32> = Default::default();
        in_use.extend(self.grid.extras_table.glyph_versions());
        in_use.extend(self.inactive_grid.extras_table.glyph_versions());
        registry.retain_retired(|version| in_use.contains(&version));
    }

    /// Write an already-charset-mapped `c` into the cursor cell, taking a
    /// prebuilt `template` (a `Square` carrying the cursor's style / extras /
    /// flags with a zero codepoint). Split out of `write_at_cursor` so a
    /// print run (`input_str`) hoists the charset map and template build out
    /// of its per-cell loop; the write is then a single packed store, and the
    /// cursor cell is resolved once (not twice) in the common narrow case.
    #[inline]
    /// Clear the wide pair that a cell boundary before `col` would
    /// split, plus the cross-row links a mutation at that boundary
    /// severs: each
    /// range mutation names the exact seams it cuts, O(1) per seam,
    /// instead of sweeping the row afterwards.
    ///
    /// `col` may equal `columns`, meaning the boundary to the right of
    /// the final cell — that clears stale pre-wrap padding
    /// (`LeadingSpacer`) so a shift can't drag it into the interior.
    ///
    /// A cleared cell takes `blank` but keeps WRAPLINE: the flag marks
    /// the logical line for reflow and lives on the row's last cell,
    /// which the mutation never targeted.
    fn split_wide_seam(
        &mut self,
        line: Line,
        col: usize,
        blank: crate::crosswords::square::Square,
    ) {
        use crate::crosswords::square::Wide;
        let columns = self.grid.columns();

        // Boundary right of the final cell.
        if col >= columns {
            let last = Column(columns - 1);
            if matches!(self.grid[line][last].wide(), Wide::LeadingSpacer) {
                self.grid[line][last].set_wide(Wide::Narrow);
            }
            return;
        }

        // A wide char at column 0 pairs with a `LeadingSpacer` closing
        // the previous row; a mutation reaching columns 0/1 severs
        // that link. Mirrors `write_cell`'s revert (including its
        // history-row reach when line 0 scrolled something out).
        if col <= 1
            && matches!(self.grid[line][Column(0)].wide(), Wide::Wide)
            && line != self.grid.topmost_line()
        {
            let last = self.grid.last_column();
            // Read first: taking the row to change decompresses it.
            if matches!(self.grid[line - 1i32][last].wide(), Wide::LeadingSpacer) {
                self.grid[line - 1i32][last].set_wide(Wide::Narrow);
                if line.0 > 0 {
                    self.damage.damage_line((line.0 - 1) as usize);
                }
            }
        }
        if col == 0 {
            return;
        }

        // Interior boundary: splitting between col-1 and col cuts a
        // pair whose lead sits at col-1. Erasing half a wide char
        // erases the whole char (the xterm convention).
        if matches!(self.grid[line][Column(col - 1)].wide(), Wide::Wide) {
            self.clear_pair_preserving_wrapline(line, col - 1, blank);
        }
    }

    /// Whether the plain erases (ED, EL, ECH) spare protected cells: when
    /// ISO protection (SPA) was selected last on this screen.
    #[inline]
    fn erases_spare_protected(&self) -> bool {
        self.grid.protected_mode == ProtectedMode::Iso
    }

    /// Selective erase (DECSED, DECSEL) of `left..right` on `line`: each
    /// run of unprotected cells is cleared to `blank` as ED and EL clear
    /// theirs, and protected cells (DECSCA 1) keep their content and
    /// attributes. A wide character's second half goes with its first,
    /// so a pair is erased or kept whole.
    fn selective_erase_cells(
        &mut self,
        line: Line,
        left: usize,
        right: usize,
        blank: crate::crosswords::square::Square,
    ) {
        let mut col = left;
        while col < right {
            // The next run of unprotected cells, found with one look at
            // the row.
            let (start, end) = {
                let cells = self.grid.row(line).cells();
                // A spacer is protected with its character.
                let protected = |col: usize| {
                    if cells[col].is_spacer() && col > 0 && cells[col - 1].is_wide() {
                        cells[col - 1].is_protected()
                    } else {
                        cells[col].is_protected()
                    }
                };
                let start = (col..right).find(|&c| !protected(c)).unwrap_or(right);
                let end = (start..right).find(|&c| protected(c)).unwrap_or(right);
                (start, end)
            };
            if start == right {
                return;
            }
            col = end;
            self.split_wide_seam(line, start, blank);
            self.split_wide_seam(line, end, blank);
            let mut row = self.grid.row_mut(line);
            row.or_has_styles(blank.carries_style());
            row.fill_cells(start, end, blank);
            self.clip_atlas_placements(line.0, line.0 + 1, start, end);
        }
    }

    /// Clear both halves of the wide pair with its lead at `col`,
    /// keeping each cell's WRAPLINE bit.
    fn clear_pair_preserving_wrapline(
        &mut self,
        line: Line,
        col: usize,
        blank: crate::crosswords::square::Square,
    ) {
        let columns = self.grid.columns();
        for c in col..(col + 2).min(columns) {
            let cell = &mut self.grid[line][Column(c)];
            let wrapline = cell.wrapline();
            *cell = blank;
            if wrapline {
                cell.set_wrapline(true);
            }
        }
    }

    /// The row no longer soft-wraps into the one below it. An edit of
    /// its cells (ICH, DCH, and DECIC and DECDC per row) leaves the text
    /// it wrapped with something else, and a reflow would otherwise join
    /// lines that were never one. An edit that ends at a right margin
    /// doesn't reach the last cell, where the flag lives, so it's cleared
    /// here; one to the screen's edge overwrites that cell itself.
    /// A leading spacer only exists for a wide character that wrapped, so
    /// it goes with the flag.
    fn reset_row_wrap(&mut self, line: Line) {
        use crate::crosswords::square::Wide;
        if !self.grid.row(line).last().is_some_and(|c| c.wrapline()) {
            return;
        }
        if let Some(cell) = self.grid.row_mut(line).last_mut() {
            cell.set_wrapline(false);
            if matches!(cell.wide(), Wide::LeadingSpacer) {
                cell.set_wide(Wide::Narrow);
            }
        }
    }

    /// ICH on one row: insert `count` blanks at `col`, shifting the
    /// cells before `right` (the right margin, exclusive) right and
    /// dropping what passes it. Blanks take the current background
    /// (BCE).
    fn insert_cells_in_row(
        &mut self,
        line: Line,
        col: usize,
        right: usize,
        count: usize,
    ) {
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);

        // Ensure inserting within the margins.
        let count = std::cmp::min(count, right - col);
        let num_cells = right - (col + count);

        self.damage.damage_line(line.0 as usize);
        self.split_wide_seam(line, col, blank);
        self.split_wide_seam(line, right, blank);
        // The last shifted cell lands on the margin's final column; if
        // it is a wide lead its spacer will not survive the shift, so
        // clear the pair up front.
        if num_cells > 0 {
            let last_src = col + num_cells - 1;
            if matches!(
                self.grid[line][Column(last_src)].wide(),
                crate::crosswords::square::Wide::Wide
            ) {
                self.clear_pair_preserving_wrapline(line, last_src, blank);
            }
        }

        let mut row = self.grid.row_mut(line);
        row.or_has_styles(blank.carries_style());
        row.insert_cells(col, right, count, blank);
        if right < self.grid.columns() {
            self.reset_row_wrap(line);
        }
    }

    /// DCH on one row: delete `count` cells at `col`, shifting the
    /// cells before `right` (the right margin, exclusive) left and
    /// filling the gap before it with blanks that take the current
    /// background (BCE).
    fn delete_cells_in_row(
        &mut self,
        line: Line,
        col: usize,
        right: usize,
        count: usize,
    ) {
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);

        // Ensure deleting within the margins.
        let count = std::cmp::min(count, right - col);

        self.damage.damage_line(line.0 as usize);
        self.split_wide_seam(line, col, blank);
        self.split_wide_seam(line, col + count, blank);
        self.split_wide_seam(line, right, blank);
        let mut row = self.grid.row_mut(line);
        row.or_has_styles(blank.carries_style());
        row.delete_cells(col, right, count, blank);
        if right < self.grid.columns() {
            self.reset_row_wrap(line);
        }
    }

    /// The left and right margins back at the screen's edges.
    #[inline]
    fn reset_horizontal_margins(&mut self) {
        self.horizontal_margins = 0..self.grid.columns();
    }

    /// Whether the left and right margins (DECSLRM) are narrower than
    /// the screen.
    #[inline]
    fn has_horizontal_margins(&self) -> bool {
        self.horizontal_margins.start != 0
            || self.horizontal_margins.end != self.grid.columns()
    }

    /// Whether the cursor is between the left and right margins.
    #[inline]
    fn cursor_in_horizontal_margins(&self) -> bool {
        self.horizontal_margins
            .contains(&self.grid.cursor.pos.col.0)
    }

    /// The column printing wraps before: the right margin, or the
    /// screen's edge for a cursor right of the margin.
    #[inline]
    fn right_limit(&self) -> usize {
        self.right_limit_at(self.grid.cursor.pos.col.0)
    }

    /// The column moving left stops at: the left margin, or the screen's
    /// edge for a cursor left of the margin.
    #[inline]
    fn left_limit(&self) -> usize {
        if self.grid.cursor.pos.col.0 >= self.horizontal_margins.start {
            self.horizontal_margins.start
        } else {
            0
        }
    }

    /// Move the cursor to `line` and `col`, or keep its row or column
    /// where either is `None`. In origin mode both count from the
    /// margins' top-left and stay within them.
    fn cursor_set(&mut self, line: Option<Line>, col: Option<Column>) {
        let ((y_offset, max_y), (x_offset, max_x)) = if self.mode.contains(Mode::ORIGIN) {
            (
                (self.scroll_region.start, self.scroll_region.end - 1),
                (
                    self.horizontal_margins.start,
                    self.horizontal_margins.end - 1,
                ),
            )
        } else {
            (
                (Line(0), self.grid.bottommost_line()),
                (0, self.grid.columns() - 1),
            )
        };

        self.damage_cursor();
        if let Some(line) = line {
            self.grid.cursor.pos.row =
                std::cmp::max(std::cmp::min(line + y_offset, max_y), Line(0));
        }
        if let Some(col) = col {
            self.grid.cursor.pos.col = Column(std::cmp::min(col.0 + x_offset, max_x));
        }
        self.damage_cursor();
        self.grid.cursor.should_wrap = false;
    }

    /// Move the cursor to the left margin on its row (column one without
    /// margins) and drop a pending wrap, as IL and DL do in xterm (DEC
    /// STD 070).
    fn cursor_to_left_margin(&mut self) {
        self.damage_cursor();
        self.grid.cursor.pos.col = Column(self.horizontal_margins.start);
        self.grid.cursor.should_wrap = false;
        self.damage_cursor();
    }

    /// [`Self::right_limit`] for a cursor at `col`.
    #[inline]
    fn right_limit_at(&self, col: usize) -> usize {
        if col < self.horizontal_margins.end {
            self.horizontal_margins.end
        } else {
            self.grid.columns()
        }
    }

    /// Apply a per-row shift to every row of the scrolling region, for
    /// DECIC, DECDC, DECBI and DECFI. Nothing happens when the cursor is
    /// outside the top and bottom margins or the left and right ones.
    /// Image cells from `col` to the right margin stop showing their
    /// slices, as with ICH and DCH.
    fn shift_region_columns(
        &mut self,
        col: usize,
        mut shift: impl FnMut(&mut Self, Line, usize),
    ) {
        let region = self.scroll_region.clone();
        if !region.contains(&self.grid.cursor.pos.row)
            || !self.cursor_in_horizontal_margins()
        {
            return;
        }
        self.grid.cursor.should_wrap = false;
        let right = self.horizontal_margins.end;
        for line in region.start.0..region.end.0 {
            shift(self, Line(line), right);
        }
        self.clip_atlas_placements(region.start.0, region.end.0, col, right);
    }

    /// Append `c` to the cluster of the cell most recently written at
    /// the cursor (legacy zero-width semantics: `saturating_sub`
    /// column math, so a mark at column 0 targets column 0).
    /// `true` when `c` was stored on the cell; `false` when it was
    /// dropped (no base, or the cell is at its mark cap), so callers
    /// can skip width changes that would describe a codepoint the cell
    /// does not hold.
    fn attach_to_prev_cell(&mut self, c: char) -> bool {
        /// Most combining marks one cell keeps; later ones are dropped.
        /// Bounds the memory one cell can hold (`e` U+0301 `ESC[65535b`).
        /// No script stacks anywhere near this many marks on one base.
        const MAX_ZEROWIDTH_PER_CELL: usize = 64;

        let mut column = self.grid.cursor.pos.col;
        if !self.grid.cursor.should_wrap {
            column.0 = column.saturating_sub(1);
        }

        let row = self.grid.cursor.pos.row;
        // One walk to the row for the read and the write.
        let mut line = self.grid.row_mut(row);
        let mut cell = line[column];
        if matches!(cell.wide(), Wide::Spacer) {
            column.0 = column.saturating_sub(1);
            cell = line[column];
        }

        // A bg-only cell has no base character to attach to.
        if !matches!(
            cell.content_tag(),
            crate::crosswords::square::ContentTag::Codepoint
        ) {
            return false;
        }
        let fresh = !cell.has_grapheme();
        // One lookup of the row's marks for the cap and the push.
        let marks = line.marks();
        if !fresh && marks.get(column.0).len() >= MAX_ZEROWIDTH_PER_CELL {
            return false;
        }
        marks.push(column.0, c, fresh);
        line[column].insert_cell_flag(CellFlags::GRAPHEME);
        // The attach mutated an already-painted cell and the input
        // paths return without touching the write-path damage
        // bookkeeping: record it here or the renderer never
        // repaints the row (stale glyphs until a full redraw).
        self.damage.damage_line(row.0 as usize);
        true
    }

    /// Mode-2027 cluster continuation. `true` means `c` was consumed:
    /// appended to the previous cell's cluster (possibly widening it),
    /// or deliberately ignored (an invalid variation
    /// selector). `false` means a grapheme break:
    /// the caller writes `c` through the normal paths.
    ///
    /// There is no cross-call segmentation state. Any no-break
    /// sequence accumulates into a single cell, so everything the
    /// break rules can look behind at, an emoji ZWJ run (GB11),
    /// regional-indicator parity (GB12/13), an Indic conjunct chain
    /// (GB9c), is exactly the previous cell's contents, and the
    /// `BreakState` is rebuilt from them (a handful of codepoints).
    /// Cursor movement, clears, scrolling, and screen switches
    /// invalidate a cluster automatically: whatever cell precedes the
    /// cursor *is* the truth, with no reset hooks to forget.
    fn try_cluster_append(&mut self, c: char, width: usize) -> bool {
        use crate::grapheme_lut::{class_of, is_break_lut, start_state};

        let row = self.grid.cursor.pos.row;
        let Some((base_col, cell)) = self.prev_cell() else {
            return false;
        };
        if !matches!(
            cell.content_tag(),
            crate::crosswords::square::ContentTag::Codepoint
        ) {
            return false;
        }
        let base = cell.c();
        if base == '\0' {
            // Never-written cell: nothing to continue.
            return false;
        }

        // Reconstruct the segmentation state from the cluster itself.
        // Flat-table hops: one class lookup per
        // codepoint and one transition index per step, no rule chain.
        let mut prev = class_of(base);
        let mut state = start_state(prev);
        let mut last_cp = base;
        if cell.has_grapheme() {
            for &attached in self.grid.row(row).marks().get(base_col) {
                let class = class_of(attached);
                let _ = is_break_lut(prev, class, &mut state);
                prev = class;
                last_cp = attached;
            }
        }
        if is_break_lut(prev, class_of(c), &mut state) {
            return false;
        }

        // Joined. Decide the width effect: variation selectors flip a valid
        // base's width and are otherwise ignored outright; any other
        // width-bearing continuation makes the whole cluster wide
        // (the base already contributed one column); zero-width
        // continuations change nothing.
        // The mark is stored first and the width follows only when it
        // was: a dropped codepoint (cell at its mark cap) must not
        // leave the cell widened for a modifier it does not hold, or
        // the break state rebuilt from the cell would not match what
        // was drawn.
        // A codepoint that would widen a cell with no room to grow (the
        // last column, with autowrap off) is dropped: kept, the cell would
        // hold a grapheme wider than itself.
        let widens = match c {
            '\u{FE0F}' => vs_is_valid_base(last_cp, c),
            '\u{FE0E}' => false,
            _ => width > 0,
        };
        if widens && self.no_room_to_widen() {
            return true;
        }
        match c {
            '\u{FE0F}' => {
                // A selector modifies the codepoint immediately before
                // it, so validity is judged against the *last* codepoint
                // of the cluster, not its base. The width helpers are
                // no-ops when the cell is already in the target state.
                if vs_is_valid_base(last_cp, c) && self.attach_to_prev_cell(c) {
                    self.widen_prev_cell();
                }
                // Invalid selector: ignore. The cell is untouched, so
                // the reconstructed state next time is identical.
            }
            '\u{FE0E}' => {
                if vs_is_valid_base(last_cp, c) && self.attach_to_prev_cell(c) {
                    self.narrow_prev_cell();
                }
            }
            _ if width == 0 => {
                self.attach_to_prev_cell(c);
            }
            _ => {
                if self.attach_to_prev_cell(c) {
                    self.widen_prev_cell();
                }
            }
        }
        true
    }

    fn write_cell(&mut self, c: char, template: crate::crosswords::square::Square) {
        use crate::crosswords::square::{Square, Wide};

        // DEC semantics: printing into a cell covered by a sixel or iTerm2
        // image clips exactly that cell out of the placement. One branch
        // when no images exist.
        if !self.graphics.atlas_placements.is_empty() {
            let pos = self.grid.cursor.pos;
            self.clip_atlas_placements(
                pos.row.0,
                pos.row.0 + 1,
                pos.col.0,
                pos.col.0 + 1,
            );
        }

        let has_extras = template.extras_id().is_some();
        let styled = template.carries_style();
        let cursor_square = self.grid.cursor_square();

        // Fast path: overwriting a narrow cell. One resolve, one packed store.
        if !matches!(cursor_square.wide(), Wide::Wide | Wide::Spacer) {
            *cursor_square = Square::from_template(template, c);
            if has_extras || styled {
                let row = self.grid.cursor.pos.row;
                self.grid.header_mut(row).or_has_extras(has_extras);
                self.grid.header_mut(row).or_has_styles(styled);
            }
            return;
        }

        // Slow path: overwriting a wide char / spacer needs neighbour cleanup.
        let wide = matches!(cursor_square.wide(), Wide::Wide);
        let point = self.grid.cursor.pos;
        if wide && point.col < self.grid.last_column() {
            // The orphaned spacer stays a blank but drops the protection
            // it took from the pair, so a selective erase reaches it.
            let spacer = &mut self.grid[point.row][point.col + 1];
            spacer.set_wide(Wide::Narrow);
            spacer.set_protected(false);
        } else if point.col > 0 {
            self.grid[point.row][point.col - 1].clear();
        }
        // Remove leading spacers.
        if point.col <= 1 && point.row != self.grid.topmost_line() {
            let column = self.grid.last_column();
            // Read first: taking the row to change decompresses it.
            let prev = point.row - 1i32;
            if matches!(self.grid[prev][column].wide(), Wide::LeadingSpacer) {
                self.grid[prev][column].set_wide(Wide::Narrow);
            }
        }

        *self.grid.cursor_cell() = Square::from_template(template, c);
        if has_extras || styled {
            let row = self.grid.cursor.pos.row;
            self.grid.header_mut(row).or_has_extras(has_extras);
            self.grid.header_mut(row).or_has_styles(styled);
        }
    }

    /// Write one non-zero-width codepoint at the cursor with scalar wrap,
    /// placeholder and wide-pair handling; fallback for the run writers.
    fn write_codepoint_cell(&mut self, cp: u32, c: char, width: u8) {
        if self.grid.cursor.should_wrap {
            self.wrapline();
        }

        let columns = self.grid.columns();

        // Kitty placeholder bookkeeping: cp can't be ASCII here (parser
        // routes ASCII through `input_str`) but the placeholder lives at
        // U+10EEEE, so the check is still needed.
        if cp == crate::ansi::kitty_virtual::PLACEHOLDER as u32 {
            let row = self.grid.cursor.pos.row;
            self.grid.header_mut(row).insert_flags(
                crate::crosswords::grid::row::RowFlags::KITTY_VIRTUAL_PLACEHOLDER,
            );
        }

        // A one-column grid can never hold a wide pair, and the wrap-for-room
        // branch below cannot create room on it: wrapping lands back on
        // column 0, which is still the last column. Drop the glyph and leave
        // a blank narrow cell, rather
        // than running the Spacer off the end of the row. Embedders are
        // entitled to such a grid: drag-resize and tiling layouts produce
        // them transiently.
        let (c, width) = if width == 2 && columns < 2 {
            (' ', 1)
        } else {
            (c, width)
        };

        if width == 2 {
            if self.grid.cursor.pos.col + 1 >= columns {
                if self.mode.contains(Mode::LINE_WRAP) {
                    self.write_wrap_padding(true);
                    self.wrapline();
                } else {
                    self.grid.cursor.should_wrap = true;
                    return;
                }
            }

            self.write_at_cursor(c);
            self.grid
                .cursor_cell()
                .set_wide(crate::crosswords::square::Wide::Wide);
            self.grid.cursor.pos.col += 1;
            self.write_at_cursor(' ');
            self.grid
                .cursor_cell()
                .set_wide(crate::crosswords::square::Wide::Spacer);
        } else {
            self.write_at_cursor(c);
        }

        let cursor_line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(cursor_line);

        if self.grid.cursor.pos.col + 1 < columns {
            self.grid.cursor.pos.col += 1;
        } else {
            self.grid.cursor.should_wrap = true;
        }
    }

    /// Bulk-write a run of width-1 codepoints, mirroring the ASCII bulk
    /// path in `input_ascii_str`: one destination scan, packed stores,
    /// cursor and damage updated per row chunk instead of per codepoint.
    fn write_narrow_run(
        &mut self,
        template: crate::crosswords::square::Square,
        template_has_extras: bool,
        cps: &[u32],
    ) {
        let mut idx = 0;
        while idx < cps.len() {
            if self.grid.cursor.should_wrap {
                self.wrapline();
            }

            let columns = self.grid.columns();
            let cursor_col = self.grid.cursor.pos.col.0;
            let remaining = columns.saturating_sub(cursor_col);
            if remaining == 0 {
                for &cp in &cps[idx..] {
                    let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                    self.write_codepoint_cell(cp, c, 1);
                }
                return;
            }

            let take = (cps.len() - idx).min(remaining);
            let mut wrote_bulk = false;
            {
                let line = self.grid.cursor.pos.row;
                let mut row = self.grid.row_mut(line);
                let cells = &mut row[Column(cursor_col)..Column(cursor_col + take)];
                let needs_cleanup = cells
                    .iter()
                    .fold(false, |acc, c| acc | c.needs_wide_cleanup());
                if !needs_cleanup {
                    for (cell, &cp) in cells.iter_mut().zip(&cps[idx..idx + take]) {
                        let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                        *cell =
                            crate::crosswords::square::Square::from_template(template, c);
                    }
                    if template_has_extras {
                        row.set_has_extras(true);
                    }
                    if template.carries_style() {
                        row.set_has_styles(true);
                    }
                    wrote_bulk = true;
                }
            }

            if wrote_bulk {
                let end = cursor_col + take;
                if end < columns {
                    self.grid.cursor.pos.col = Column(end);
                } else {
                    self.grid.cursor.pos.col = Column(columns - 1);
                    self.grid.cursor.should_wrap = true;
                }
                let row = self.grid.cursor.pos.row;
                self.damage.damage_line(row.0 as usize);
            } else {
                for &cp in &cps[idx..idx + take] {
                    let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                    self.write_codepoint_cell(cp, c, 1);
                }
            }
            idx += take;
        }
    }

    /// Bulk-write a run of width-2 codepoints as (wide, spacer) cell pairs.
    /// Pairs never split across rows; the end-of-row leading-spacer case
    /// defers to the scalar writer.
    fn write_wide_run(
        &mut self,
        template: crate::crosswords::square::Square,
        template_has_extras: bool,
        cps: &[u32],
    ) {
        use crate::crosswords::square::{Square, Wide};

        let mut spacer = Square::from_template(template, ' ');
        spacer.set_wide(Wide::Spacer);

        let mut idx = 0;
        while idx < cps.len() {
            if self.grid.cursor.should_wrap {
                self.wrapline();
            }

            let columns = self.grid.columns();
            let cursor_col = self.grid.cursor.pos.col.0;
            let remaining = columns.saturating_sub(cursor_col);
            if remaining < 2 {
                let cp = cps[idx];
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                self.write_codepoint_cell(cp, c, 2);
                idx += 1;
                continue;
            }

            let take = (cps.len() - idx).min(remaining / 2);
            let mut wrote_bulk = false;
            {
                let line = self.grid.cursor.pos.row;
                let mut row = self.grid.row_mut(line);
                let cells = &mut row[Column(cursor_col)..Column(cursor_col + take * 2)];
                let needs_cleanup = cells
                    .iter()
                    .fold(false, |acc, c| acc | c.needs_wide_cleanup());
                if !needs_cleanup {
                    for (pair, &cp) in cells
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(&cps[idx..idx + take])
                    {
                        let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                        let mut wide = Square::from_template(template, c);
                        wide.set_wide(Wide::Wide);
                        pair[0] = wide;
                        pair[1] = spacer;
                    }
                    if template_has_extras {
                        row.set_has_extras(true);
                    }
                    if template.carries_style() {
                        row.set_has_styles(true);
                    }
                    wrote_bulk = true;
                }
            }

            if wrote_bulk {
                let end = cursor_col + take * 2;
                if end < columns {
                    self.grid.cursor.pos.col = Column(end);
                } else {
                    self.grid.cursor.pos.col = Column(columns - 1);
                    self.grid.cursor.should_wrap = true;
                }
                let row = self.grid.cursor.pos.row;
                self.damage.damage_line(row.0 as usize);
                idx += take;
            } else {
                for &cp in &cps[idx..idx + take] {
                    let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                    self.write_codepoint_cell(cp, c, 2);
                }
                idx += take;
            }
        }
    }

    /// Build the cursor's current style/extras/flags into a zero-codepoint
    /// `Square` template for `write_cell`.
    #[inline]
    fn cell_template(&self) -> crate::crosswords::square::Square {
        let mut t = crate::crosswords::square::Square::default();
        t.set_style_id(self.grid.cursor.template.style_id());
        t.set_extras_id(self.grid.cursor.template.extras_id());
        t.set_cell_flags(self.grid.cursor.template.cell_flags());
        let content = self.grid.semantic.content;
        if content != crate::crosswords::square::SemanticContent::Output {
            t.set_semantic_content(content);
        }
        t
    }

    /// The column of the cell most recently written at the cursor: the
    /// cursor column itself while a pending wrap holds the cursor past
    /// the edge, otherwise the column before it, stepping over a wide
    /// pair's spacer to its lead. `None` when no such cell exists.
    fn prev_cell_col(&self) -> Option<usize> {
        self.prev_cell().map(|(col, _)| col)
    }

    /// [`Self::prev_cell_col`] and the cell there, from one walk to the row.
    #[inline(always)]
    fn prev_cell(&self) -> Option<(usize, crate::crosswords::square::Square)> {
        let col = self.grid.cursor.pos.col.0;
        let col = if self.grid.cursor.should_wrap {
            col
        } else {
            col.checked_sub(1)?
        };
        let row = self.grid.cursor.pos.row;
        let cells = &self.grid[row];
        let cell = cells[Column(col)];
        if matches!(cell.wide(), Wide::Spacer) {
            let col = col.checked_sub(1)?;
            Some((col, cells[Column(col)]))
        } else {
            Some((col, cell))
        }
    }

    /// Whether the narrow cell before the cursor can't be widened: it's in
    /// the last column, and with autowrap off it can't move to the next
    /// row either.
    fn no_room_to_widen(&self) -> bool {
        !self.mode.contains(Mode::LINE_WRAP)
            && self.prev_cell_col().is_some_and(|col| {
                col + 1 >= self.right_limit_at(col)
                    && matches!(
                        self.grid[self.grid.cursor.pos.row][Column(col)].wide(),
                        Wide::Narrow
                    )
            })
    }

    /// Widen the narrow cell preceding the cursor into a wide pair,
    /// handling the row-edge wrap. Shared by VS16 promotion and
    /// mode-2027 cluster continuation (a width-bearing codepoint
    /// joining a narrow cluster makes the whole cluster wide).
    #[inline(never)]
    fn widen_prev_cell(&mut self) {
        let columns = self.grid.columns();
        // No wide pair fits on one column, so leave the base narrow: the
        // wrap branch below would place the trailing Spacer at column 1 of
        // the new row, off the end of it.
        if columns < 2 {
            return;
        }
        let row = self.grid.cursor.pos.row;
        let Some((base_col, base)) = self.prev_cell() else {
            return;
        };
        if !matches!(base.wide(), Wide::Narrow) {
            return;
        }

        let spacer_col = base_col + 1;
        let limit = self.right_limit_at(base_col);
        if spacer_col >= limit {
            // Base is at the final column → no room for a Spacer on this
            // row. Mirror kitty's `move_widened_char_past_multiline_chars`
            // (screen.c): turn
            // the trailing cell into a `LeadingSpacer` (signals "wide char
            // continues on next line"), wrap, and re-place the wide base
            // on the new row, preserving the original cell's style,
            // extras and marks (combining chars attached before VS16).
            // At a right margin the cell is left a plain blank, and the
            // base moves to the left margin, where margins one column
            // apart leave no room for it either.
            if !self.mode.contains(Mode::LINE_WRAP) || self.horizontal_margins.len() < 2 {
                return;
            }

            // Snapshot the base cell — `write_at_cursor` below replaces
            // it with a fresh `Square` and would otherwise lose the
            // codepoint, style, and extras_id we want to move.
            let base_snapshot = self.grid[row][Column(base_col)];
            let base_marks = if base_snapshot.has_grapheme() {
                self.grid.row_mut(row).marks().remove(base_col)
            } else {
                Default::default()
            };

            self.grid.cursor.pos.col = Column(base_col);
            self.grid.cursor.should_wrap = false;
            self.write_wrap_padding(limit == columns);

            self.wrapline();

            let new_row = self.grid.cursor.pos.row;
            let left = self.grid.cursor.pos.col.0;
            let mut moved = base_snapshot;
            moved.set_wide(Wide::Wide);
            self.grid[new_row][Column(left)] = moved;
            self.grid.row_mut(new_row).marks().set(left, base_marks);
            // IndexMut doesn't maintain the row hints; without them,
            // reclaim would sweep this cell's live slots.
            if moved.extras_id().is_some() {
                self.grid.header_mut(new_row).set_has_extras(true);
            }
            if moved.carries_style() {
                self.grid.header_mut(new_row).set_has_styles(true);
            }

            self.grid.cursor.pos.col = Column(left + 1);
            self.write_at_cursor(' ');
            self.grid.cursor_cell().set_wide(Wide::Spacer);

            if left + 2 < self.right_limit() {
                self.grid.cursor.pos.col = Column(left + 2);
            } else {
                self.grid.cursor.should_wrap = true;
            }

            self.damage.damage_line(row.0 as usize);
            self.damage.damage_line(new_row.0 as usize);
            return;
        }

        self.grid
            .cell_mut(row, Column(base_col))
            .set_wide(Wide::Wide);

        self.grid.cursor.pos.col = Column(spacer_col);
        self.grid.cursor.should_wrap = false;
        self.write_at_cursor(' ');
        self.grid.cursor_cell().set_wide(Wide::Spacer);

        if spacer_col + 1 < limit {
            self.grid.cursor.pos.col = Column(spacer_col + 1);
        } else {
            self.grid.cursor.should_wrap = true;
        }

        self.damage.damage_line(row.0 as usize);
    }

    /// Write the `LeadingSpacer` padding that closes the row when a wide
    /// char does not fit. Padding is not content, so it never takes the
    /// pen's protection: a selective erase always reaches it, even after
    /// the pair it belonged to is broken or moved to another row. It is a
    /// `LeadingSpacer` only at the screen's edge (`leading`): one at a
    /// right margin doesn't lead into the next row.
    fn write_wrap_padding(&mut self, leading: bool) {
        self.write_at_cursor(' ');
        let cell = self.grid.cursor_cell();
        if leading {
            cell.set_wide(crate::crosswords::square::Wide::LeadingSpacer);
        }
        cell.set_protected(false);
    }

    /// Shrink the wide pair preceding the cursor back to a narrow cell,
    /// clearing its spacer and retracting the cursor. No-op unless a
    /// wide pair is there. Validity-free counterpart of
    /// [`widen_prev_cell`]: VS15 demotion (via `apply_emoji_vs15`,
    /// which gates on the base) and mode-2027 cluster continuation
    /// (which gates on the cluster's last codepoint) share it.
    fn narrow_prev_cell(&mut self) {
        let row = self.grid.cursor.pos.row;
        let cursor_col = self.grid.cursor.pos.col.0;
        let should_wrap = self.grid.cursor.should_wrap;

        let (base_col, spacer_col) = if should_wrap {
            if cursor_col == 0 {
                return;
            }
            (cursor_col - 1, cursor_col)
        } else {
            if cursor_col < 2 {
                return;
            }
            (cursor_col - 2, cursor_col - 1)
        };

        if !matches!(self.grid[row][Column(base_col)].wide(), Wide::Wide) {
            return;
        }

        self.grid
            .cell_mut(row, Column(base_col))
            .set_wide(Wide::Narrow);
        *self.grid.cell_mut(row, Column(spacer_col)) = Square::default();

        self.grid.cursor.pos.col = Column(spacer_col);
        self.grid.cursor.should_wrap = false;

        self.damage.damage_line(row.0 as usize);
    }

    /// Read the hyperlink (if any) for the cell at `(line, col)`.
    /// Looks up the cell's `extras_id` in the per-grid extras table.
    /// Used by hint matching (`find_hyperlink_matches`) to locate
    /// clickable OSC 8 link spans on screen.
    #[inline]
    pub fn cell_hyperlink(&self, line: Line, col: Column) -> Option<Hyperlink> {
        let cell = &self.grid[line][col];
        if !cell.has_hyperlink() {
            return None;
        }
        let extras_id = cell.extras_id()?;
        self.grid
            .extras_table
            .get(extras_id)
            .and_then(|e| e.hyperlink.clone())
    }

    /// Read the cell's `extras_id` if it carries a hyperlink. Cheaper
    /// than `cell_hyperlink` for span scans because it returns just the
    /// 16-bit id; matching consecutive cells is then a u16 compare.
    #[inline]
    pub fn cell_hyperlink_id(&self, line: Line, col: Column) -> Option<u16> {
        let cell = &self.grid[line][col];
        if !cell.has_hyperlink() {
            return None;
        }
        cell.extras_id()
    }

    #[inline]
    pub fn visible_rows(&self) -> Vec<Row<Square>> {
        let mut buf = Vec::with_capacity(self.grid.screen_lines());
        self.fill_visible_rows(&mut buf);
        buf
    }

    /// Copy the visible rows marked dirty into `dst`, or every visible
    /// row when `damage` is full or the buffers are the wrong size,
    /// marking each copied row dirty for the renderer, and resolve
    /// their styles into `row_styles`.
    ///
    /// When rows of a scroll region moved since the last snapshot, and
    /// this one is not full, `dst` and `row_styles` are rotated the same
    /// way first and only the rows the move exposed, plus dirty ones,
    /// are copied. The rotation is returned: a renderer that keeps
    /// per-row output for `dst` rotates it too, or rebuilds every row.
    pub fn snapshot_visible(
        &mut self,
        damage: &crate::event::TerminalDamage,
        dst: &mut Vec<Row<Square>>,
        row_styles: &mut Vec<Vec<crate::crosswords::style::Style>>,
        extras: &mut rustc_hash::FxHashMap<u16, crate::crosswords::square::Extras>,
    ) -> Option<ScrollDamage> {
        use crate::event::TerminalDamage;
        let (start, end) = self.visible_line_bounds();
        let count = (end - start) as usize;
        let view_offset =
            std::mem::replace(&mut self.damage.view_offset, self.grid.display_offset());
        let scroll = match self.damage.take_rotation() {
            Rotation::None => None,
            Rotation::Rotate(scroll)
                if view_offset == self.grid.display_offset() && scroll.end <= count =>
            {
                Some(scroll)
            }
            Rotation::Rotate(_) | Rotation::Lost => {
                return self.snapshot_all(start, end, dst, row_styles, extras);
            }
        };

        let needs_full = matches!(damage, TerminalDamage::Full)
            || dst.len() != count
            || row_styles.len() != count
            || view_offset != self.grid.display_offset();

        // Styles are resolved to values per copied row, so the snapshot
        // holds no style ids at all: sweeps reusing ids, table growth,
        // and grid swaps can't affect rows copied on earlier frames.
        if needs_full {
            return self.snapshot_all(start, end, dst, row_styles, extras);
        }

        if let Some(scroll) = scroll {
            scroll.rotate(dst);
            scroll.rotate(row_styles);
            for y in scroll.exposed() {
                // The stored bit: a compressed row stays compressed.
                self.grid.raw.set_dirty(Line(start + y as i32), true);
            }
        }

        // One walk over the viewport: a dirty row is copied and its bit
        // cleared as it is passed. A Noop/CursorOnly frame normally has
        // nothing to copy, but rows written after the damage event was
        // consumed (e.g. a graphics insert racing a redraw) still carry
        // their bit and are copied here, so the snapshot can't go stale.
        #[allow(clippy::needless_range_loop)]
        for y in 0..count {
            let row_idx = start + y as i32;
            // The stored bit: a compressed row read through the grid is
            // its decoded copy, and writing through it decompresses it.
            if !self.grid.raw.is_dirty(Line(row_idx)) {
                continue;
            }
            let src = self.grid.row(Line(row_idx));
            dst[y].copy_from_ref(src);
            dst[y].set_dirty(true);
            self.grid.resolve_row_styles(src, &mut row_styles[y]);
            self.refresh_row_extras(src, extras);
            self.grid.raw.set_dirty(Line(row_idx), false);
        }
        scroll
    }

    /// Copy every visible row, `start..end` in grid lines.
    fn snapshot_all(
        &mut self,
        start: i32,
        end: i32,
        dst: &mut Vec<Row<Square>>,
        row_styles: &mut Vec<Vec<crate::crosswords::style::Style>>,
        extras: &mut rustc_hash::FxHashMap<u16, crate::crosswords::square::Extras>,
    ) -> Option<ScrollDamage> {
        let count = (end - start) as usize;
        // Output that scrolls a screen or more between frames lands
        // here on every frame. The rows already in `dst`
        // keep their buffers: `copy_from` writes into them, and only
        // slots that do not exist yet allocate.
        dst.truncate(count);
        dst.reserve(count - dst.len());
        row_styles.resize_with(count, Vec::new);
        extras.clear();
        for (i, row_idx) in (start..end).enumerate() {
            let src = self.grid.row(Line(row_idx));
            match dst.get_mut(i) {
                Some(row) => row.copy_from_ref(src),
                None => dst.push(Row::from_ref(src)),
            }
            dst[i].set_dirty(true);
            self.grid.resolve_row_styles(src, &mut row_styles[i]);
            self.refresh_row_extras(src, extras);
            self.grid.raw.set_dirty(Line(row_idx), false);
        }
        None
    }

    /// Insert (overwriting) every extras id referenced by `row`'s
    /// cells into `extras`. Live slots are immutable under interning
    /// (writers copy-on-write into fresh ids), so an overwrite here only
    /// ever swaps which immutable content a row's ids resolve to.
    fn refresh_row_extras(
        &self,
        row: crate::crosswords::grid::view::RowRef<'_, Square>,
        extras: &mut rustc_hash::FxHashMap<u16, crate::crosswords::square::Extras>,
    ) {
        if !row.has_extras() {
            return;
        }
        for sq in row {
            if let Some(id) = sq.extras_id_checked() {
                if let Some(live) = self.grid.extras_table.get(id) {
                    extras.insert(id, live.clone());
                }
            }
        }
    }

    /// Half-open grid line range currently on screen, as `(start, end)`.
    ///
    /// This is the full screen height offset by the scrollback position, and
    /// deliberately has nothing to do with `scroll_region`: DECSTBM bounds
    /// where scrolling happens, not what is displayed. Both were once read
    /// from `scroll_region`, so an app that narrowed it (vim, less, htop,
    /// tmux, man) lost rows off the snapshot.
    #[inline]
    fn visible_line_bounds(&self) -> (i32, i32) {
        let scroll = self.display_offset() as i32;
        (-scroll, self.grid.screen_lines() as i32 - scroll)
    }

    /// Copy the visible viewport into `dst` in place. Reuses both the
    /// outer `Vec`'s capacity and each inner `Row`'s `Vec<Square>`
    /// allocation (via [`Row::copy_from`]) so the renderer's frame
    /// buffer doesn't reallocate every frame at steady state.
    #[inline]
    pub fn fill_visible_rows(&self, dst: &mut Vec<Row<Square>>) {
        let (start, end) = self.visible_line_bounds();
        let count = (end - start) as usize;

        // Copy each visible row into the matching slot. Excess slots
        // get truncated; missing ones get pushed (with a fresh `Row`
        // each — first-frame allocation only).
        for (i, row_idx) in (start..end).enumerate() {
            let src = self.grid.row(Line(row_idx));
            if let Some(dst_row) = dst.get_mut(i) {
                dst_row.copy_from_ref(src);
            } else {
                dst.push(Row::from_ref(src));
            }
        }
        if dst.len() > count {
            dst.truncate(count);
        }
    }

    /// Get terminal dimensions
    #[inline]
    pub fn columns(&self) -> usize {
        self.grid.columns()
    }

    /// Get terminal screen lines
    #[inline]
    pub fn screen_lines(&self) -> usize {
        self.grid.screen_lines()
    }

    fn deccolm(&mut self)
    where
        U: EventListener,
    {
        // Setting 132 column font makes no sense, but run the other side effects.
        // Reset DECLRMM and the margins, then clear the scrolling region.
        self.mode.remove(Mode::LEFT_RIGHT_MARGIN);
        self.reset_horizontal_margins();
        self.set_scrolling_region(1, None);

        // Clear grid.
        self.grid.sync_template_style();
        self.grid.reset_region(..);
        self.mark_fully_damaged();
    }

    /// The active xterm `modifyOtherKeys` level, or `None` when disabled.
    ///
    /// Set by `CSI > 4 ; n m`. An embedder that encodes key events needs this
    /// to know whether the application wants keys like ctrl+enter reported as
    /// `CSI 27 ; …` rather than as their legacy control bytes.
    #[inline]
    pub fn modify_other_keys(&self) -> Option<u8> {
        (self.modify_other_keys > 0).then_some(self.modify_other_keys)
    }

    /// The kitty keyboard protocol flags currently in effect, i.e. the top of
    /// the mode stack. This is the same value the terminal reports back to the
    /// application, so an embedder encoding key events itself does not have to
    /// rebuild the flag byte out of [`Mode`] bits and keep that bit order in
    /// sync by hand.
    #[inline]
    pub fn keyboard_mode(&self) -> KeyboardModes {
        KeyboardModes::from_bits_truncate(
            self.keyboard_mode_stack[self.keyboard_mode_idx],
        )
    }

    /// Tell the terminal whether it has keyboard focus. Returns the
    /// report the program is owed, CSI I (gained) or CSI O (lost), when
    /// this is a change and the program asked for focus events (DECSET
    /// 1004); the host writes it on its input path, so it keeps its order
    /// against the keys typed around it. A terminal starts unfocused. To
    /// a program, a pane in a background tab or split is unfocused, so
    /// hosts call this for their own pane switches as well as for the
    /// window.
    #[must_use]
    pub fn set_focus(&mut self, focused: bool) -> Option<&'static str> {
        if self.focused == focused {
            return None;
        }
        self.focused = focused;
        self.mode
            .contains(Mode::FOCUS_IN_OUT)
            .then(|| focus_report(focused))
    }

    /// The focus report for the current state, for a host answering
    /// [`RioEvent::FocusReport`] under the terminal lock.
    pub fn focus_report(&self) -> &'static str {
        focus_report(self.focused)
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The colors Sixel images share, which the next one starts from
    /// (with private ones off, `CSI ? 1070 l`). For a terminal rebuilt
    /// from a snapshot, which has no way to carry them.
    pub fn sixel_palette(&self) -> Option<&[ColorRgb]> {
        self.graphics.sixel_shared_palette.as_deref()
    }

    /// Set the colors the next Sixel image starts from
    /// ([`Crosswords::sixel_palette`]).
    pub fn set_sixel_palette(&mut self, palette: Option<Vec<ColorRgb>>) {
        self.graphics.sixel_shared_palette = palette;
    }

    #[inline]
    pub fn cursor(&self) -> CursorState {
        let mut content = self.cursor_shape;
        let vi_mode = self.mode.contains(Mode::VI);
        let scroll = self.display_offset() as i32;
        // The spacer check reads the grid, so it looks at the grid
        // position before the row is shifted into viewport coordinates:
        // in vi mode the cursor can be on a scrollback row.
        let mut pos = self.rendered_cursor_pos();
        if matches!(self.grid[pos].wide(), Wide::Spacer) {
            pos.col -= 1;
        }
        if vi_mode {
            if scroll > 0 {
                pos.row += scroll;
            }
        } else if scroll != 0 {
            content = CursorShape::Hidden;
        }

        // If the cursor is hidden then set content as hidden
        if !vi_mode && !self.mode.contains(Mode::SHOW_CURSOR) {
            content = CursorShape::Hidden;
        }

        CursorState { pos, content }
    }

    /// CUU, CUD, CNL and CPL: move the cursor by `delta` rows, relative
    /// to where it is (never through `goto`, which adds the origin-mode
    /// offset to an absolute row). Like xterm, the move stops at the
    /// scroll region's top margin when the cursor starts at or below it,
    /// and at the bottom margin when it starts at or above it, whether
    /// or not origin mode is set; otherwise at the screen's edge.
    fn move_vertically(&mut self, delta: i32, col: Column) {
        let row = self.grid.cursor.pos.row;
        let (top, bottom) = if delta < 0 {
            let top = self.scroll_region.start;
            (if row >= top { top } else { Line(0) }, row)
        } else {
            let bottom = self.scroll_region.end - 1;
            let bottom = if row <= bottom {
                bottom
            } else {
                self.grid.bottommost_line()
            };
            (row, bottom)
        };

        self.damage_cursor();
        // (Not `clamp`, which panics if a stale row were past `bottom`.)
        self.grid.cursor.pos.row = (row + delta).min(bottom).max(top);
        self.grid.cursor.pos.col = std::cmp::min(col, self.grid.last_column());
        self.damage_cursor();
        self.grid.cursor.should_wrap = false;
    }

    pub fn swap_alt(&mut self) {
        self.pending_frame_callback = None;
        self.frame_clock = None;
        self.cancelled_frame_wakeup = false;
        if !self.mode.contains(Mode::ALT_SCREEN) {
            // Set alt screen cursor to the current primary screen cursor.
            self.inactive_grid.cursor = self.grid.cursor.clone();

            // Style ids are local to a grid's table too: the cloned
            // template carries a primary-table id, so force the
            // `sync_template_style` below to re-intern `pending_style`
            // (the id-independent value) into the alt table.
            self.inactive_grid.cursor.style_dirty = true;

            // Extras ids are local to a grid's table. If the template
            // carries a hyperlink (OSC 8 open across the screen
            // switch), re-intern it into the alt table; a foreign id
            // would resolve against the wrong table on every cell the
            // alt screen writes.
            if let Some(id) = self.inactive_grid.cursor.template.extras_id() {
                let hyperlink = self
                    .grid
                    .extras_table
                    .get(id)
                    .and_then(|extras| extras.hyperlink.clone());
                let new_id = hyperlink.map(|hyperlink| {
                    self.inactive_grid
                        .alloc_extras(crate::crosswords::square::Extras {
                            hyperlink: Some(hyperlink),
                            ..Default::default()
                        })
                });
                self.inactive_grid
                    .cursor
                    .template
                    .set_extras_id(new_id.filter(|&id| id != 0));
            }

            self.inactive_grid.semantic = Default::default();
            // The alt screen starts with no protection selected.
            self.inactive_grid.protected_mode = ProtectedMode::Off;

            // Drop information about the primary screens saved cursor.
            self.grid.saved_cursor = self.grid.cursor.clone();
            self.grid.saved_origin = self.mode.contains(Mode::ORIGIN);

            // Reset alternate screen contents.
            self.inactive_grid.sync_template_style();
            self.inactive_grid.reset_region(..);

            // The alt screen starts blank: sixel/iTerm2 placements
            // stashed from a previous alt session die with its
            // contents (DEC grid-plane semantics; kitty state
            // intentionally persists per screen).
            let stale = &mut self.graphics.kitty_inactive_screen;
            if !stale.atlas_placements.is_empty() {
                let keys: Vec<u64> = stale.atlas_key_refs.keys().copied().collect();
                {
                    let mut removals = self.graphics.texture_operations.lock();
                    removals.extend(keys.iter().copied());
                }
                stale.atlas_placements.clear();
                stale.atlas_key_refs.clear();
                // The bytes go back to the budget with the textures.
                self.graphics.untrack_atlas_keys(&keys);
                self.send_graphics_updates();
            }
        }

        mem::swap(
            &mut self.keyboard_mode_stack,
            &mut self.inactive_keyboard_mode_stack,
        );
        mem::swap(
            &mut self.keyboard_mode_idx,
            &mut self.inactive_keyboard_mode_idx,
        );

        // Each screen has its own kitty keyboard stack; `mode` mirrors
        // the active screen's top entry, so follow the swap.
        let flags = self.keyboard_mode_stack[self.keyboard_mode_idx];
        self.mode &= !Mode::KITTY_KEYBOARD_PROTOCOL;
        self.mode |= Mode::from(KeyboardModes::from_bits_truncate(flags));

        mem::swap(&mut self.grid, &mut self.inactive_grid);
        self.mode ^= Mode::ALT_SCREEN;
        // Leaving the alt screen restores the cursor saved on entering it
        // (the primary's own, which nothing moved), origin mode with it:
        // an alt-screen program's DECOM doesn't outlive it.
        if !self.mode.contains(Mode::ALT_SCREEN) {
            self.mode.set(Mode::ORIGIN, self.grid.saved_origin);
        }
        self.selection = None;
        // The vi cursor may be on a scrollback row the alt screen does
        // not have, or below a primary viewport scrolled into history.
        self.clamp_vi_cursor_to_viewport();

        // Swap kitty graphics state per screen so each screen owns its
        // own image cache, placements, number map, and virtual placements.
        // (Marks the overlay layer dirty as a side effect so the renderer
        // rebuilds against the new active screen.)
        if self.graphics.swap_kitty_screen_state() {
            self.send_graphics_updates();
        }
        self.mark_fully_damaged();
    }

    #[inline]
    pub fn mark_line_damaged(&mut self, line: Line) {
        let line_idx = line.0 as usize;
        self.damage.damage_line(line_idx);
    }

    pub fn selection_to_string(&self) -> Option<String> {
        self.selection_text()
    }

    fn selection_text(&self) -> Option<String> {
        let selection_range = self.selection.as_ref().and_then(|s| s.to_range(self))?;
        let SelectionRange { start, end, .. } = selection_range;

        let mut res = String::new();

        match self.selection.as_ref() {
            Some(Selection {
                ty: SelectionType::Block,
                ..
            }) => {
                for line in (start.row.0..end.row.0).map(Line::from) {
                    res +=
                        &self.line_to_string(line, start.col..end.col, start.col.0 != 0);
                    res += "\n";
                }

                res += &self.line_to_string(end.row, start.col..end.col, true);
            }
            Some(Selection {
                ty: SelectionType::Lines,
                ..
            }) => {
                res = self.bounds_text(start, end, true);
            }
            _ => {
                res = self.bounds_to_string(start, end);
            }
        }

        Some(res)
    }

    pub fn bounds_to_string(&self, start: Pos, end: Pos) -> String {
        self.bounds_text(start, end, false)
    }

    /// [`bounds_to_string`](Self::bounds_to_string), ending in a newline
    /// with `newline`: put in before the buffer gives back its spare room,
    /// which appending it after would take again (and double).
    fn bounds_text(&self, start: Pos, end: Pos, newline: bool) -> String {
        // About half a row of text per row.
        let rows = (end.row.0 - start.row.0).max(0) as usize + 1;
        let mut text = String::with_capacity(rows * (self.grid.columns() / 2 + 1));
        let mut blank_cells: usize = 0;
        let last_col = self.grid.last_column();

        for line in (start.row.0..=end.row.0).map(Line::from) {
            let start_col = if line == start.row {
                start.col
            } else {
                Column(0)
            };
            let end_col = if line == end.row { end.col } else { last_col };

            // Carry buffered blank cells across wrap continuations only.
            // Without this, `aaa \n aaa"` (where row N wraps into N+1) would
            // collapse the cross-row gap from two spaces to one.
            let is_wrap_continuation =
                line.0 > start.row.0 && self.grid[line - 1i32][last_col].wrapline();
            if !is_wrap_continuation {
                blank_cells = 0;
            }

            // The row goes straight into `text`, which it leaves as it was
            // unless it has content.
            let had_content = self.append_cells(
                &mut text,
                line,
                start_col..end_col,
                line == end.row,
                &mut blank_cells,
            );

            if !had_content {
                // A blank row is one line break; trailing ones are trimmed
                // below.
                text.push('\n');
                continue;
            }

            let cur_wraps = self.grid[line][last_col].wrapline();
            if end_col >= last_col && !cur_wraps {
                text.push('\n');
                blank_cells = 0;
            }
        }

        // Trailing blank rows, and the last row's line break. (No cell
        // holds a line break, so every trailing one is one of those.)
        text.truncate(text.trim_end_matches('\n').len());
        if newline {
            text.push('\n');
        }
        formatter::shrink_slack(&mut text);
        text
    }

    /// Convert a single line in the grid to a String. Used by Block selection;
    /// trailing blank cells are dropped. No trailing newline is appended —
    /// the caller controls row separation.
    fn line_to_string(
        &self,
        line: Line,
        cols: Range<Column>,
        include_wrapped_wide: bool,
    ) -> String {
        let mut text = String::new();
        let mut blank_cells = 0;
        self.append_cells(
            &mut text,
            line,
            cols,
            include_wrapped_wide,
            &mut blank_cells,
        );
        text
    }

    /// Append cells from a single line to `text`, buffering blank cells
    /// (`\0` and trailing spaces) so that:
    /// - `\0` cells inside a run of content become real spaces
    /// - trailing blanks at end of the run are dropped (caller decides
    ///   whether to flush them via the `blank_cells` accumulator)
    ///
    /// Returns true if the line emitted any non-blank content.
    fn append_cells(
        &self,
        text: &mut String,
        line: Line,
        mut cols: Range<Column>,
        include_wrapped_wide: bool,
        blank_cells: &mut usize,
    ) -> bool {
        let mut had_content = false;
        let grid_line = self.grid.row(line);
        let line_length = std::cmp::min(grid_line.line_length(), cols.end + 1);

        // Include wide char when trailing spacer is selected.
        if cols.start < self.grid.columns()
            && matches!(grid_line[cols.start].wide(), Wide::Spacer)
        {
            cols.start -= 1;
        }

        let mut tab_mode = false;
        let cells = &grid_line[..];
        let mut next = cols.start.0;
        while next < line_length.0 {
            // Most cells are narrow ASCII with nothing attached: their
            // bytes in one go (blanks buffered, as below).
            if !tab_mode {
                let run = formatter::ascii_text_run(
                    text,
                    &cells[next..line_length.0],
                    blank_cells,
                    &mut had_content,
                );
                next += run;
                if next == line_length.0 {
                    break;
                }
            }
            let column = Column(next);
            next += 1;
            let cell = &grid_line[column];

            // Skip over cells until next tab-stop once a tab was found.
            if tab_mode {
                if self.tabs[column] || cell.c() != '\0' {
                    tab_mode = false;
                } else {
                    continue;
                }
            }

            if cell.c() == '\t' {
                tab_mode = true;
            }

            if matches!(cell.wide(), Wide::Spacer | Wide::LeadingSpacer) {
                continue;
            }

            let c = cell.c();
            let has_extras = cell.has_extras() || cell.has_grapheme();

            // Buffer blank cells. They only get emitted as real spaces if a
            // non-blank cell follows (on this row or a wrap continuation).
            if !has_extras && (c == '\0' || c == ' ') {
                *blank_cells += 1;
                continue;
            }

            for _ in 0..*blank_cells {
                text.push(' ');
            }
            *blank_cells = 0;

            text.push(c);
            if cell.has_grapheme() {
                text.extend(grid_line.marks.get(column.0));
            }
            had_content = true;
        }

        // If wide char is not part of the selection, but leading spacer is, include it.
        // The wide character went on to the next row.
        if line_length == self.grid.columns()
            && line_length.0 >= 2
            && matches!(grid_line[line_length - 1].wide(), Wide::LeadingSpacer)
            && include_wrapped_wide
            && line < self.grid.bottommost_line()
        {
            for _ in 0..*blank_cells {
                text.push(' ');
            }
            *blank_cells = 0;
            text.push(self.grid[line + 1i32][Column(0)].c());
            had_content = true;
        }

        had_content
    }

    #[inline]
    fn set_keyboard_mode(&mut self, mode: u8, apply: KeyboardModesApplyBehavior) {
        // println!("{:?}", mode);
        let active_mode = self.keyboard_mode_stack[self.keyboard_mode_idx];
        let new_mode = match apply {
            KeyboardModesApplyBehavior::Replace => mode,
            KeyboardModesApplyBehavior::Union => active_mode | mode,
            KeyboardModesApplyBehavior::Difference => active_mode & !mode,
        };
        info!("Setting keyboard mode to {new_mode:?}");
        self.keyboard_mode_stack[self.keyboard_mode_idx] = new_mode;

        // Sync self.mode with keyboard_mode_stack
        self.mode &= !Mode::KITTY_KEYBOARD_PROTOCOL;
        self.mode |= Mode::from(KeyboardModes::from_bits_truncate(new_mode));
    }

    /// Find the beginning of the current line across linewraps.
    pub fn row_search_left(&self, mut point: Pos) -> Pos {
        while point.row > self.grid.topmost_line()
            && self.grid[point.row - 1i32][self.grid.last_column()].wrapline()
        {
            point.row -= 1;
        }

        point.col = Column(0);

        point
    }

    /// Find the end of the current line across linewraps.
    pub fn row_search_right(&self, mut point: Pos) -> Pos {
        while point.row + 1 < self.grid.screen_lines()
            && self.grid[point.row][self.grid.last_column()].wrapline()
        {
            point.row += 1;
        }

        point.col = self.grid.last_column();

        point
    }
}

impl<U: EventListener> Crosswords<U> {
    /// Ids of graphics still displayed (atlas placements + kitty).
    fn collect_used_graphic_ids(&mut self) -> std::collections::HashSet<u64> {
        self.graphics.collect_active_graphic_ids()
    }

    fn cleanup_unused_kitty_images(&mut self) {
        // Collect all currently used graphic IDs from the grid
        let used_ids = self.collect_used_graphic_ids();

        // Convert to u32 for kitty_images map
        let used_kitty_ids: std::collections::HashSet<u32> =
            used_ids.iter().map(|&id| id as u32).collect();

        // Delete images not in use
        self.graphics
            .delete_kitty_images(|id, _| !used_kitty_ids.contains(id));
    }
}

/// The answer to an OSC 4, 10, 11 or 12 color query: `prefix` is the
/// query's own leading parameters, each channel is repeated to the
/// 16 bit form programs expect.
fn color_reply(prefix: &str, color: ColorRgb, terminator: &str) -> String {
    format!(
        "\x1b]{};rgb:{1:02x}{1:02x}/{2:02x}{2:02x}/{3:02x}{3:02x}{4}",
        prefix, color.r, color.g, color.b, terminator
    )
}

impl<U: EventListener> Handler for Crosswords<U> {
    #[inline]
    fn set_mode(&mut self, mode: AnsiMode) {
        let mode = match mode {
            AnsiMode::Named(mode) => mode,
            AnsiMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {} in set_mode", mode);
                return;
            }
        };

        trace!("Setting public mode: {:?}", mode);
        match mode {
            NamedMode::Insert => self.mode.insert(Mode::INSERT),
            NamedMode::LineFeedNewLine => {
                self.mode.insert(Mode::LINE_FEED_NEW_LINE);
                self.sync_linefeed_mode();
            }
        }
    }

    #[inline]
    fn unset_mode(&mut self, mode: AnsiMode) {
        let mode = match mode {
            AnsiMode::Named(mode) => mode,
            AnsiMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {} in unset_mode", mode);
                return;
            }
        };

        trace!("Setting public mode: {:?}", mode);
        match mode {
            NamedMode::Insert => {
                self.mode.remove(Mode::INSERT);
                self.mark_fully_damaged();
            }
            NamedMode::LineFeedNewLine => {
                self.mode.remove(Mode::LINE_FEED_NEW_LINE);
                self.sync_linefeed_mode();
            }
        }
    }

    #[inline]
    fn report_mode(&mut self, mode: AnsiMode) {
        trace!("Reporting mode {mode:?}");
        let state = match mode {
            AnsiMode::Named(mode) => match mode {
                NamedMode::Insert => self.mode.contains(Mode::INSERT).into(),
                NamedMode::LineFeedNewLine => {
                    self.mode.contains(Mode::LINE_FEED_NEW_LINE).into()
                }
            },
            AnsiMode::Unknown(_) => ModeState::NotSupported,
        };

        self.reply(format!("\x1b[{};{}$y", mode.raw(), state as u8,));
    }

    #[inline]
    fn set_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,

            // SixelDisplay
            PrivateMode::Unknown(80) => {
                self.mode.insert(Mode::SIXEL_DISPLAY);
                return;
            }

            // SixelPrivateColorRegisters
            PrivateMode::Unknown(1070) => {
                self.mode.insert(Mode::SIXEL_PRIV_PALETTE);
                return;
            }

            // SixelCursorToTheRight
            PrivateMode::Unknown(8452) => {
                self.mode.insert(Mode::SIXEL_CURSOR_TO_THE_RIGHT);
                return;
            }

            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {} in set_private_mode", mode);
                return;
            }
        };

        trace!("Setting private mode: {:?}", mode);
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.insert(Mode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if !self.mode.contains(Mode::ALT_SCREEN) {
                    self.swap_alt();
                }
            }
            NamedPrivateMode::ShowCursor => {
                if !self.mode.contains(Mode::SHOW_CURSOR) {
                    self.mode.insert(Mode::SHOW_CURSOR);
                    self.damage_cursor_appearance();
                }
            }
            NamedPrivateMode::CursorKeys => self.mode.insert(Mode::APP_CURSOR),
            // Mouse protocols are mutually exclusive.
            NamedPrivateMode::ReportX10MouseClicks => {
                self.mode.remove(Mode::MOUSE_MODE);
                self.mode.insert(Mode::MOUSE_REPORT_X10);
                self.event_proxy
                    .send_event(RioEvent::MouseCursorDirty, self.window_id);
            }
            NamedPrivateMode::ReportMouseClicks => {
                self.mode.remove(Mode::MOUSE_MODE);
                self.mode.insert(Mode::MOUSE_REPORT_CLICK);
                self.event_proxy
                    .send_event(RioEvent::MouseCursorDirty, self.window_id);
            }
            NamedPrivateMode::ReportCellMouseMotion => {
                self.mode.remove(Mode::MOUSE_MODE);
                self.mode.insert(Mode::MOUSE_DRAG);
                self.event_proxy
                    .send_event(RioEvent::MouseCursorDirty, self.window_id);
            }
            NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(Mode::MOUSE_MODE);
                self.mode.insert(Mode::MOUSE_MOTION);
                self.event_proxy
                    .send_event(RioEvent::MouseCursorDirty, self.window_id);
            }
            NamedPrivateMode::ReportFocusInOut => {
                // The program learns where it stands right away: one
                // started in a background pane would otherwise believe
                // it is focused until the user looks away from it. A
                // repeat of the enable, as editors send after a shell
                // escape, is not news.
                if !self.mode.contains(Mode::FOCUS_IN_OUT) {
                    self.mode.insert(Mode::FOCUS_IN_OUT);
                    self.event_proxy.send_event(
                        RioEvent::FocusReport(self.route_id, self.focused),
                        self.window_id,
                    );
                }
            }
            NamedPrivateMode::BracketedPaste => self.mode.insert(Mode::BRACKETED_PASTE),
            // Mouse encodings are mutually exclusive.
            NamedPrivateMode::SgrMouse => {
                self.mode.remove(Mode::UTF8_MOUSE);
                self.mode.insert(Mode::SGR_MOUSE);
            }
            NamedPrivateMode::Utf8Mouse => {
                self.mode.remove(Mode::SGR_MOUSE);
                self.mode.insert(Mode::UTF8_MOUSE);
            }
            NamedPrivateMode::AlternateScroll => self.mode.insert(Mode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.insert(Mode::LINE_WRAP),
            NamedPrivateMode::Origin => {
                // Setting or resetting DECOM homes the cursor (vttest;
                // xterm and kitty do the same): to the region's
                // top-left while it's set, the screen's once it's reset.
                self.mode.insert(Mode::ORIGIN);
                self.goto(Line(0), Column(0));
            }
            NamedPrivateMode::LeftRightMarginMode => {
                self.mode.insert(Mode::LEFT_RIGHT_MARGIN)
            }
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor if !self.ignore_blink_mode => {
                if !self.blinking_cursor {
                    self.blinking_cursor = true;
                    self.damage_cursor_appearance();
                }
                self.event_proxy
                    .send_event(RioEvent::CursorBlinkingChange, self.window_id);
            }
            NamedPrivateMode::BlinkingCursor => {}
            NamedPrivateMode::GraphemeCluster => self.mode.insert(Mode::GRAPHEME_CLUSTER),
            NamedPrivateMode::SyncUpdate => {
                self.mode.insert(Mode::SYNC_UPDATE);
                self.sync_update_started = Some(crate::time::Instant::now());
            }
        }
    }

    #[inline]
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,

            // SixelDisplay
            PrivateMode::Unknown(80) => {
                self.mode.remove(Mode::SIXEL_DISPLAY);
                return;
            }

            // SixelPrivateColorRegisters
            PrivateMode::Unknown(1070) => {
                self.graphics.sixel_shared_palette = None;
                self.mode.remove(Mode::SIXEL_PRIV_PALETTE);
                return;
            }

            // SixelCursorToTheRight
            PrivateMode::Unknown(8452) => {
                self.mode.remove(Mode::SIXEL_CURSOR_TO_THE_RIGHT);
                return;
            }

            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {} in unset_private_mode", mode);
                return;
            }
        };

        trace!("Unsetting private mode: {:?}", mode);
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.remove(Mode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if self.mode.contains(Mode::ALT_SCREEN) {
                    self.swap_alt();
                }
            }
            NamedPrivateMode::ShowCursor => {
                if self.mode.contains(Mode::SHOW_CURSOR) {
                    self.mode.remove(Mode::SHOW_CURSOR);
                    self.damage_cursor_appearance();
                }
            }
            NamedPrivateMode::CursorKeys => self.mode.remove(Mode::APP_CURSOR),
            // The mouse protocols are one setting, so resetting any of them
            // turns reporting off. There is no protocol underneath to fall
            // back to: setting one already cleared the others.
            NamedPrivateMode::ReportX10MouseClicks
            | NamedPrivateMode::ReportMouseClicks
            | NamedPrivateMode::ReportCellMouseMotion
            | NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(Mode::MOUSE_MODE);
                self.event_proxy
                    .send_event(RioEvent::MouseCursorDirty, self.window_id);
            }
            NamedPrivateMode::ReportFocusInOut => self.mode.remove(Mode::FOCUS_IN_OUT),
            NamedPrivateMode::BracketedPaste => self.mode.remove(Mode::BRACKETED_PASTE),
            NamedPrivateMode::SgrMouse => self.mode.remove(Mode::SGR_MOUSE),
            NamedPrivateMode::Utf8Mouse => self.mode.remove(Mode::UTF8_MOUSE),
            NamedPrivateMode::AlternateScroll => self.mode.remove(Mode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.remove(Mode::LINE_WRAP),
            NamedPrivateMode::Origin => {
                self.mode.remove(Mode::ORIGIN);
                self.goto(Line(0), Column(0));
            }
            NamedPrivateMode::LeftRightMarginMode => {
                // The margins go back to the screen edges with the mode.
                self.mode.remove(Mode::LEFT_RIGHT_MARGIN);
                self.reset_horizontal_margins();
            }
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor if !self.ignore_blink_mode => {
                if self.blinking_cursor {
                    self.blinking_cursor = false;
                    self.damage_cursor_appearance();
                }
                self.event_proxy
                    .send_event(RioEvent::CursorBlinkingChange, self.window_id);
            }
            NamedPrivateMode::BlinkingCursor => {}
            NamedPrivateMode::GraphemeCluster => self.mode.remove(Mode::GRAPHEME_CLUSTER),
            NamedPrivateMode::SyncUpdate => self.end_sync_update(),
        }
    }

    #[inline]
    fn report_private_mode(&mut self, mode: PrivateMode) {
        info!("Reporting private mode {mode:?}");
        let state = match mode {
            PrivateMode::Named(mode) => match mode {
                NamedPrivateMode::CursorKeys => {
                    self.mode.contains(Mode::APP_CURSOR).into()
                }
                NamedPrivateMode::Origin => self.mode.contains(Mode::ORIGIN).into(),
                NamedPrivateMode::LeftRightMarginMode => {
                    self.mode.contains(Mode::LEFT_RIGHT_MARGIN).into()
                }
                NamedPrivateMode::LineWrap => self.mode.contains(Mode::LINE_WRAP).into(),
                NamedPrivateMode::BlinkingCursor => self.blinking_cursor.into(),
                NamedPrivateMode::ShowCursor => {
                    self.mode.contains(Mode::SHOW_CURSOR).into()
                }
                NamedPrivateMode::ReportX10MouseClicks => {
                    self.mode.contains(Mode::MOUSE_REPORT_X10).into()
                }
                NamedPrivateMode::ReportMouseClicks => {
                    self.mode.contains(Mode::MOUSE_REPORT_CLICK).into()
                }
                NamedPrivateMode::ReportCellMouseMotion => {
                    self.mode.contains(Mode::MOUSE_DRAG).into()
                }
                NamedPrivateMode::ReportAllMouseMotion => {
                    self.mode.contains(Mode::MOUSE_MOTION).into()
                }
                NamedPrivateMode::ReportFocusInOut => {
                    self.mode.contains(Mode::FOCUS_IN_OUT).into()
                }
                NamedPrivateMode::Utf8Mouse => {
                    self.mode.contains(Mode::UTF8_MOUSE).into()
                }
                NamedPrivateMode::SgrMouse => self.mode.contains(Mode::SGR_MOUSE).into(),
                NamedPrivateMode::AlternateScroll => {
                    self.mode.contains(Mode::ALTERNATE_SCROLL).into()
                }
                NamedPrivateMode::UrgencyHints => {
                    self.mode.contains(Mode::URGENCY_HINTS).into()
                }
                NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                    self.mode.contains(Mode::ALT_SCREEN).into()
                }
                NamedPrivateMode::BracketedPaste => {
                    self.mode.contains(Mode::BRACKETED_PASTE).into()
                }
                NamedPrivateMode::GraphemeCluster => {
                    if self.mode.contains(Mode::GRAPHEME_CLUSTER) {
                        ModeState::Set
                    } else {
                        ModeState::Reset
                    }
                }
                NamedPrivateMode::SyncUpdate => {
                    self.mode.contains(Mode::SYNC_UPDATE).into()
                }
                NamedPrivateMode::ColumnMode => ModeState::NotSupported,
            },
            PrivateMode::Unknown(_) => ModeState::NotSupported,
        };

        self.reply(format!("\x1b[?{};{}$y", mode.raw(), state as u8,));
    }

    #[inline]
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        debug!(
            "Requested write of escape sequence for color code {}: color[{}]",
            prefix, index
        );

        // The program's own override first, then the configured color.
        // The cursor color is reported only when the program set it.
        let color = match self.colors()[index] {
            Some(color) => Some(ColorRgb::from_color_arr(color)),
            None if index == NamedColor::Cursor as usize => return,
            None => self
                .default_colors
                .map(|colors| ColorRgb::from_color_arr(colors[index])),
        };
        if let Some(color) = color {
            self.reply(color_reply(&prefix, color, terminator));
            return;
        }

        // No palette here: the owner of the terminal answers.
        let terminator = terminator.to_owned();
        self.ui_query_sent();
        self.event_proxy.send_event(
            RioEvent::ColorRequest(
                self.route_id,
                index,
                Arc::new(move |color| color_reply(&prefix, color, &terminator)),
            ),
            self.window_id,
        );
    }

    #[inline]
    fn goto(&mut self, line: Line, col: Column) {
        trace!("Going to: line={}, col={}", line, col);
        self.cursor_set(Some(line), Some(col));
    }

    #[inline]
    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.active_charset = index;
    }

    #[inline]
    fn move_forward(&mut self, cols: Column) {
        // CUF stops at the right margin, unless the cursor is already
        // right of it.
        let limit = Column(self.right_limit() - 1);
        let last_column = std::cmp::min(self.grid.cursor.pos.col + cols, limit);

        let cursor_line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(cursor_line);

        self.grid.cursor.pos.col = last_column;
        self.grid.cursor.should_wrap = false;
    }

    #[inline]
    fn move_backward(&mut self, cols: Column) {
        // CUB stops at the left margin, unless the cursor is already
        // left of it.
        let column = self
            .grid
            .cursor
            .pos
            .col
            .saturating_sub(cols.0)
            .max(self.left_limit());

        let cursor_line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(cursor_line);

        self.grid.cursor.pos.col = Column(column);
        self.grid.cursor.should_wrap = false;
    }

    #[inline]
    fn move_backward_tabs(&mut self, count: u16) {
        trace!("Moving backward {} tabs", count);

        // In origin mode CBT stops at the left margin.
        let limit = if self.mode.contains(Mode::ORIGIN) {
            self.horizontal_margins.start
        } else {
            0
        };
        for _ in 0..count {
            let col = self.grid.cursor.pos.col.0;
            if col <= limit {
                break;
            }
            // The tab stop before the cursor, or the first column when
            // there's none. Moving drops a pending wrap, as any cursor
            // move back does.
            let stop = (limit..col)
                .rev()
                .find(|&i| self.tabs[Column(i)])
                .unwrap_or(limit);
            self.grid.cursor.pos.col = Column(stop);
            self.grid.cursor.should_wrap = false;
        }

        let line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(line);
    }

    #[inline]
    fn goto_line(&mut self, line: Line) {
        self.cursor_set(Some(line), None)
    }

    #[inline]
    fn goto_col(&mut self, col: Column) {
        self.cursor_set(None, Some(col))
    }

    #[inline]
    fn decaln(&mut self) {
        // Reset the margins, origin mode and the cursor first, as xterm
        // does.
        self.scroll_region = Line(0)..Line(self.grid.screen_lines() as i32);
        self.reset_horizontal_margins();
        self.mode.remove(Mode::ORIGIN);
        self.cursor_set(Some(Line(0)), Some(Column(0)));

        for line in (0..self.grid.screen_lines()).map(Line::from) {
            for column in 0..self.grid.columns() {
                let cell = &mut self.grid[line][Column(column)];
                *cell = Square::default();
                cell.set_c('E');
            }
        }

        self.mark_fully_damaged();
    }

    #[inline]
    fn move_up(&mut self, rows: usize) {
        self.move_vertically(-(rows as i32), self.grid.cursor.pos.col);
    }

    #[inline]
    fn move_down(&mut self, rows: usize) {
        self.move_vertically(rows as i32, self.grid.cursor.pos.col);
    }

    #[inline]
    fn move_down_and_cr(&mut self, rows: usize) {
        self.move_vertically(rows as i32, self.grid.cursor.pos.col);
        self.carriage_return();
    }

    #[inline]
    fn move_up_and_cr(&mut self, lines: usize) {
        self.move_vertically(-(lines as i32), self.grid.cursor.pos.col);
        self.carriage_return();
    }

    #[inline]
    fn scroll_up(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_up_relative(origin, lines);
    }

    #[inline]
    fn delete_lines(&mut self, lines: usize) {
        let origin = self.grid.cursor.pos.row;
        let lines = std::cmp::min(self.grid.screen_lines() - origin.0 as usize, lines);

        if lines > 0
            && self.scroll_region.contains(&origin)
            && self.cursor_in_horizontal_margins()
        {
            self.scroll_up_relative(origin, lines);
            self.cursor_to_left_margin();
        }
    }

    #[inline]
    fn push_title(&mut self) {
        trace!("Pushing '{:?}' onto title stack", self.title);

        if self.title_stack.len() >= TITLE_STACK_MAX_DEPTH {
            let removed = self.title_stack.remove(0);
            trace!(
                "Removing '{:?}' from bottom of title stack that exceeds its maximum depth",
                removed
            );
        }

        self.title_stack.push(self.title.clone());
    }

    #[inline]
    fn pop_title(&mut self) {
        trace!("Attempting to pop title from stack...");

        if let Some(popped) = self.title_stack.pop() {
            trace!("Title '{:?}' popped from stack", popped);
            self.set_title(Some(popped));
        }
    }

    #[inline]
    fn erase_chars(&mut self, count: Column) {
        let start = self.grid.cursor.pos.col;
        let end = std::cmp::min(start + count, Column(self.grid.columns()));

        // Cleared cells have current background color set.
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);
        let line = self.grid.cursor.pos.row;
        self.damage.damage_line(line.0 as usize);
        if self.erases_spare_protected() {
            self.selective_erase_cells(line, start.0, end.0, blank);
        } else {
            self.split_wide_seam(line, start.0, blank);
            self.split_wide_seam(line, end.0, blank);
            let mut row = self.grid.row_mut(line);
            row.or_has_styles(blank.carries_style());
            row.fill_cells(start.0, end.0, blank);
            self.clip_atlas_placements(line.0, line.0 + 1, start.0, end.0);
        }
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    fn delete_chars(&mut self, count: usize) {
        if !self.cursor_in_horizontal_margins() {
            return;
        }
        // Editing the row drops a pending wrap, as in xterm.
        self.grid.cursor.should_wrap = false;
        let right = self.horizontal_margins.end;
        let start = self.grid.cursor.pos.col.0;
        let line = self.grid.cursor.pos.row;
        self.delete_cells_in_row(line, start, right, count);
        // Image cells in the shifted tail stop showing their slices
        // (placement-model approximation, like other placement-based
        // terminals).
        self.clip_atlas_placements(line.0, line.0 + 1, start, right);
    }

    #[inline]
    fn scroll_down(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_down_relative(origin, lines);
    }

    #[inline]
    fn insert_blank_lines(&mut self, lines: usize) {
        let origin = self.grid.cursor.pos.row;
        if lines > 0
            && self.scroll_region.contains(&origin)
            && self.cursor_in_horizontal_margins()
        {
            self.scroll_down_relative(origin, lines);
            self.cursor_to_left_margin();
        }
    }

    #[inline]
    fn insert_blank(&mut self, count: usize) {
        // Editing the row drops a pending wrap, as in xterm, even with
        // the cursor outside the margins.
        self.grid.cursor.should_wrap = false;
        if !self.cursor_in_horizontal_margins() {
            return;
        }
        let right = self.horizontal_margins.end;
        let source = self.grid.cursor.pos.col.0;
        let line = self.grid.cursor.pos.row;
        self.insert_cells_in_row(line, source, right, count);
        // Placement-model approximation: image cells from the insert
        // point to the right margin stop showing their slices.
        self.clip_atlas_placements(line.0, line.0 + 1, source, right);
    }

    #[inline]
    fn insert_columns(&mut self, count: usize) {
        let col = self.grid.cursor.pos.col.0;
        self.shift_region_columns(col, |cw, line, right| {
            cw.insert_cells_in_row(line, col, right, count)
        });
    }

    #[inline]
    fn delete_columns(&mut self, count: usize) {
        let col = self.grid.cursor.pos.col.0;
        self.shift_region_columns(col, |cw, line, right| {
            cw.delete_cells_in_row(line, col, right, count)
        });
    }

    #[inline]
    fn back_index(&mut self) {
        self.grid.cursor.should_wrap = false;
        let left = self.horizontal_margins.start;
        if self.grid.cursor.pos.col.0 == left {
            self.insert_columns(1);
        } else if self.grid.cursor.pos.col.0 > 0 {
            self.grid.cursor.pos.col -= 1;
            self.damage_cursor();
        }
    }

    #[inline]
    fn forward_index(&mut self) {
        self.grid.cursor.should_wrap = false;
        let Range {
            start: left,
            end: right,
        } = self.horizontal_margins;
        if self.grid.cursor.pos.col.0 + 1 == right {
            // Scrolling the region left drops its left-most column, not
            // the one under the cursor.
            self.shift_region_columns(left, |cw, line, right| {
                cw.delete_cells_in_row(line, left, right, 1)
            });
        } else if self.grid.cursor.pos.col < self.grid.last_column() {
            self.grid.cursor.pos.col += 1;
            self.damage_cursor();
        }
    }

    #[inline]
    fn reverse_index(&mut self) {
        // If cursor is at the top. Outside the left and right margins it
        // neither scrolls nor moves.
        if self.grid.cursor.pos.row == self.scroll_region.start {
            // Scrolling leaves the cursor where it is, pending wrap
            // included, as SD does.
            if self.cursor_in_horizontal_margins() {
                self.scroll_down(1);
            }
        } else {
            // Moving up drops a pending wrap, as CUU does.
            self.grid.cursor.should_wrap = false;
            self.damage_cursor();
            self.grid.cursor.pos.row =
                std::cmp::max(self.grid.cursor.pos.row - 1, Line(0));
            self.damage_cursor();
        }
    }

    #[inline]
    fn reset_state(&mut self) {
        self.pending_frame_callback = None;
        self.frame_clock = None;
        self.cancelled_frame_wakeup = false;
        if self.mode.contains(Mode::ALT_SCREEN) {
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
        }
        self.active_charset = Default::default();
        self.cursor_is_default = true;
        self.cursor_shape = self.default_cursor_shape;
        self.blinking_cursor = self.default_blinking_cursor;
        self.grid.reset();
        self.inactive_grid.reset();
        self.scroll_region = Line(0)..Line(self.grid.screen_lines() as i32);
        self.reset_horizontal_margins();
        self.tabs = TabStops::new(self.grid.columns());
        self.title_stack = Vec::new();
        self.modify_other_keys = 0;
        self.keyboard_mode_stack = [0; KEYBOARD_MODE_STACK_MAX_DEPTH];
        self.inactive_keyboard_mode_stack = [0; KEYBOARD_MODE_STACK_MAX_DEPTH];
        self.keyboard_mode_idx = 0;
        self.inactive_keyboard_mode_idx = 0;
        if !self.title.is_empty() {
            self.title = String::from("");
            self.event_proxy.send_event(
                RioEvent::Title(self.route_id, String::new()),
                self.window_id,
            );
        }
        self.selection = None;
        self.vi_mode_cursor = Default::default();
        self.keyboard_mode_stack = Default::default();
        self.inactive_keyboard_mode_stack = Default::default();

        // Clear all graphics on full reset (both screens, kitty and
        // sixel/iTerm2) and dispatch the queued texture removals.
        self.graphics.clear_all_kitty_state();
        self.send_graphics_updates();
        // Glyph Protocol §6.4: a full reset clears every registration.
        // Both screens and the scrollback were just erased, so no text
        // shows a replaced one either.
        #[cfg(feature = "graphics")]
        if let Some(registry) = self.glyph_registry.as_ref() {
            registry.reset();
        }

        // Preserve vi mode across resets.
        self.mode &= Mode::VI;
        self.sync_update_started = None;
        self.mode.insert(Mode::default());
        self.mode
            .set(Mode::GRAPHEME_CLUSTER, self.grapheme_clustering_default);
        self.sync_linefeed_mode();

        self.event_proxy
            .send_event(RioEvent::CursorBlinkingChange, self.window_id);
        // A running command survives the reset: a program that ends
        // with RIS still gets its `D` from the shell afterwards.
        // RIS drops every OSC 7501 record (DECSTR does not).
        if std::mem::take(&mut self.program_status_seen) {
            self.event_proxy.send_event(
                RioEvent::ProgramStatus(crate::event::ProgramStatusEvent::Reset),
                self.window_id,
            );
        }
        self.mark_fully_damaged();
    }

    #[inline]
    fn terminal_attribute(&mut self, attr: Attr) {
        trace!("Setting attribute: {:?}", attr);
        use crate::crosswords::style::{StyleFlags, UnderlineKind};
        match attr {
            Attr::Foreground(color) => self.grid.update_template_style(|s| s.fg = color),
            Attr::Background(color) => self.grid.update_template_style(|s| s.bg = color),
            Attr::UnderlineColor(color) => self
                .grid
                .update_template_style(|s| s.underline_color = color),
            Attr::Reset => self
                .grid
                .set_template_style(crate::crosswords::style::Style::default()),
            Attr::Reverse => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::INVERSE)),
            Attr::CancelReverse => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::INVERSE)),
            Attr::Bold => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::BOLD)),
            Attr::CancelBold => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::BOLD)),
            Attr::Dim => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::DIM)),
            Attr::CancelBoldDim => self.grid.update_template_style(|s| {
                s.flags.remove(StyleFlags::BOLD | StyleFlags::DIM)
            }),
            Attr::Italic => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::ITALIC)),
            Attr::CancelItalic => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::ITALIC)),
            Attr::Underline => self.grid.update_template_style(|s| {
                s.flags.set_underline(Some(UnderlineKind::Single))
            }),
            Attr::DoubleUnderline => self.grid.update_template_style(|s| {
                s.flags.set_underline(Some(UnderlineKind::Double))
            }),
            Attr::Undercurl => self.grid.update_template_style(|s| {
                s.flags.set_underline(Some(UnderlineKind::Curly))
            }),
            Attr::DottedUnderline => self.grid.update_template_style(|s| {
                s.flags.set_underline(Some(UnderlineKind::Dotted))
            }),
            Attr::DashedUnderline => self.grid.update_template_style(|s| {
                s.flags.set_underline(Some(UnderlineKind::Dashed))
            }),
            Attr::BlinkSlow => self.grid.update_template_style(|s| {
                s.flags.remove(StyleFlags::ALL_BLINK);
                s.flags.insert(StyleFlags::SLOW_BLINK);
            }),
            Attr::BlinkFast => self.grid.update_template_style(|s| {
                s.flags.remove(StyleFlags::ALL_BLINK);
                s.flags.insert(StyleFlags::RAPID_BLINK);
            }),
            Attr::CancelBlink => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::ALL_BLINK)),
            Attr::CancelUnderline => self
                .grid
                .update_template_style(|s| s.flags.set_underline(None)),
            Attr::Hidden => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::HIDDEN)),
            Attr::CancelHidden => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::HIDDEN)),
            Attr::Strike => self
                .grid
                .update_template_style(|s| s.flags.insert(StyleFlags::STRIKEOUT)),
            Attr::CancelStrike => self
                .grid
                .update_template_style(|s| s.flags.remove(StyleFlags::STRIKEOUT)),
            // _ => {
            // warn!("Term got unhandled attr: {:?}", attr);
            // }
        }
    }

    fn set_title(&mut self, title: Option<String>) {
        let title = title.unwrap_or_default();
        if title != self.title {
            self.title = title;
            self.event_proxy.send_event(
                RioEvent::Title(self.route_id, self.title.clone()),
                self.window_id,
            );
        }
    }

    fn set_progress_report(&mut self, report: crate::event::ProgressReport) {
        self.event_proxy
            .send_event(RioEvent::ProgressReport(report), self.window_id);
    }

    fn set_program_status(&mut self, status: crate::event::ProgramStatus) {
        if !self.program_status_enabled {
            return;
        }
        self.program_status_seen = true;
        self.event_proxy.send_event(
            RioEvent::ProgramStatus(crate::event::ProgramStatusEvent::Report(status)),
            self.window_id,
        );
    }

    fn report_frame_callback_support(&mut self) {
        if self.frame_callbacks_enabled {
            self.reply("\x1b]8635;frame;v1\x1b\\".into());
        }
    }

    fn frame_callback(&mut self, id: Option<u32>) {
        if self.frame_callbacks_enabled {
            if id.is_some() {
                self.cancelled_frame_wakeup = false;
            } else if self.frame_callback_pending() {
                self.cancelled_frame_wakeup = self.damage_event_in_flight;
            }
            if id.is_some() {
                self.frame_clock
                    .get_or_insert_with(Default::default)
                    .requested(crate::time::Instant::now());
            } else {
                self.frame_clock = None;
            }
            self.pending_frame_callback = id;
        }
    }

    fn report_program_status_support(&mut self, terminator: &str) {
        if !self.program_status_enabled {
            return;
        }
        // The reply only ever carries this fixed list, never anything a
        // program reported (the spec forbids echoing report contents).
        let text = format!(
            "\x1b]7501;{}{terminator}",
            crate::event::PROGRAM_STATUS_QUERY_REPLY
        );
        self.reply(text);
    }

    fn prompt_start(&mut self) {
        // A running command stays open across `A`: a program that
        // draws prompts of its own (a shell on an `ssh` host, a nested
        // shell) must not make the shell's eventual `D` go unreported.
        // Its own `C`/`D` pairs restart and close the clock as usual.
        if !self.program_status_seen {
            return;
        }
        self.event_proxy.send_event(
            RioEvent::ProgramStatus(crate::event::ProgramStatusEvent::PromptStart),
            self.window_id,
        );
    }

    fn command_start(&mut self) {
        // A repeated `C` restarts the clock: the latest output mark is
        // the one whose `D` will follow.
        self.command_started_at = Some(crate::time::Instant::now());
    }

    fn command_end(&mut self, exit_status: Option<i32>) {
        // Without a `C` there is no command to report: the shell is
        // closing a command line it never ran, or marks only ends.
        let Some(started) = self.command_started_at.take() else {
            return;
        };
        self.event_proxy.send_event(
            RioEvent::CommandFinished {
                route_id: self.route_id,
                exit_status,
                duration: started.elapsed(),
            },
            self.window_id,
        );
    }

    fn set_current_directory(&mut self, path: Option<std::path::PathBuf>) {
        trace!("Setting working directory {:?}", path);
        if self.current_directory == path {
            return;
        }
        self.current_directory = path;
        self.event_proxy.send_event(
            RioEvent::CurrentDirectoryChanged(self.route_id),
            self.window_id,
        );
    }

    fn set_semantic_mark(&mut self, mark: crate::crosswords::semantic::SemanticMark) {
        use crate::crosswords::grid::row::SemanticPrompt;
        use crate::crosswords::semantic::SemanticMark;
        use crate::crosswords::square::SemanticContent;

        if matches!(
            mark,
            SemanticMark::FreshLine
                | SemanticMark::Prompt {
                    fresh_line: true,
                    ..
                }
        ) && (self.grid.cursor.pos.col != Column(0) || self.grid.cursor.should_wrap)
        {
            self.carriage_return();
            self.index();
        }

        let row = self.grid.cursor.pos.row;
        let state = &mut self.grid.semantic;
        match mark {
            SemanticMark::FreshLine => {}
            SemanticMark::Prompt { kind, .. } => {
                state.content = SemanticContent::Prompt;
                state.clear_eol = false;
                state.seen = true;
                self.grid.header_mut(row).set_semantic_prompt(kind);
            }
            SemanticMark::Input { until_eol } => {
                state.content = SemanticContent::Input;
                state.clear_eol = until_eol;
            }
            SemanticMark::Output => {
                state.content = SemanticContent::Output;
                state.clear_eol = false;
                let row_ref = self.grid.row(row);
                if row_ref.semantic_prompt() != SemanticPrompt::None
                    && (self.grid.cursor.pos.col == Column(0)
                        || row_ref.iter().all(|cell| {
                            cell.semantic_content() == SemanticContent::Output
                        }))
                {
                    self.grid
                        .header_mut(row)
                        .set_semantic_prompt(SemanticPrompt::None);
                }
                if let Some((prompt, _)) = self.prompt_start_at_or_above(row) {
                    self.grid.header_mut(prompt).insert_flags(
                        crate::crosswords::grid::row::RowFlags::COMMAND_START,
                    );
                }
            }
            SemanticMark::CommandEnd => {
                state.content = SemanticContent::Output;
                state.clear_eol = false;
            }
        }
    }

    #[inline]
    fn set_cursor_style(&mut self, style: Option<CursorShape>, blinking: bool) {
        // `CSI 0 SP q` is the default style, blinking included; the
        // parameter's own parity says nothing there.
        match style {
            None => {
                self.cursor_is_default = true;
                self.show_cursor_style(
                    self.default_cursor_shape,
                    self.default_blinking_cursor,
                );
            }
            Some(shape) => {
                self.cursor_is_default = false;
                self.show_cursor_style(shape, blinking);
            }
        }
        self.event_proxy
            .send_event(RioEvent::CursorBlinkingChange, self.window_id);
    }

    #[inline]
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        // OSC 50 `CursorShape=`: a program's choice, like DECSCUSR.
        self.cursor_is_default = false;
        self.show_cursor_style(shape, self.blinking_cursor);
    }

    #[inline]
    fn set_keypad_application_mode(&mut self) {
        trace!("Setting keypad application mode");
        self.mode.insert(Mode::APP_KEYPAD);
    }

    #[inline]
    fn unset_keypad_application_mode(&mut self) {
        trace!("Unsetting keypad application mode");
        self.mode.remove(Mode::APP_KEYPAD);
    }

    /// Store data into clipboard.
    #[inline]
    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        let clipboard_type = match clipboard {
            b'c' => ClipboardType::Clipboard,
            b'p' | b's' => ClipboardType::Selection,
            _ => return,
        };

        if let Some(bytes) = crate::simd_base64::decode(base64) {
            if let Ok(text) = simd_utf8::from_utf8_to_string(&bytes) {
                self.event_proxy.send_event(
                    RioEvent::ClipboardStore(clipboard_type, text),
                    self.window_id,
                );
            }
        }
    }

    #[inline]
    fn configure_charset(
        &mut self,
        index: pos::CharsetIndex,
        charset: pos::StandardCharset,
    ) {
        trace!("Configuring charset {:?} as {:?}", index, charset);
        self.grid.cursor.charsets[index] = charset;
    }

    #[inline(never)]
    fn input(&mut self, c: char) {
        // A Glyph Protocol registration does NOT change a codepoint's
        // logical width: the cell layout stays consistent with system
        // `wcwidth` so the cursor / selection / copy never desync with a
        // width-unaware consumer (a shell line editor, etc.). The
        // declared `width` is honoured purely at render time, where the
        // glyph overflows into the following cell(s) in pixels.
        let width = match crate::codepoint_width::codepoint_width(c as u32) {
            Some(w) => w as usize,
            None => return,
        };

        // Mode 2027: try to continue the previous cell's grapheme
        // cluster first. On a break (or nothing to continue) fall
        // through to the legacy paths: zero-width codepoints attach
        // wcwidth-style, everything else writes a fresh cell.
        //
        // Codepoints <= 0xFF never continue a cluster (the only
        // UAX29 rule this waives is Prepend x
        // Latin-1, which the bulk ASCII writer already waives; this
        // keeps scalar and bulk agreeing regardless of how the parser
        // chunks the stream) and are the common case, so that check
        // goes first.
        // A kitty image placeholder is a cell of its own: the marks
        // after it carry the image position, so it never continues a
        // cluster even where the break rules would let it.
        if c > '\u{FF}'
            && c != crate::ansi::kitty_virtual::PLACEHOLDER
            && self.mode.contains(Mode::GRAPHEME_CLUSTER)
            && self.try_cluster_append(c, width)
        {
            return;
        }

        // Handle zero-width characters.
        if width == 0 {
            // Mode 2027: the cluster path above is the only legitimate
            // attach. Reaching here means there was no base to join:
            // a column-0 orphan, an empty or bg-only previous cell.
            // Attaching wcwidth-style would contradict the boundary
            // the mode just computed, so drop the codepoint.
            if self.mode.contains(Mode::GRAPHEME_CLUSTER) {
                return;
            }
            // Legacy (clustering opted out or reset by the program):
            // attach the zero-width codepoint without touching the
            // base cell's width, exactly wcwidth semantics. Variation
            // selector width effects live only in the mode-2027
            // cluster path: a width the application cannot predict
            // desyncs every wcwidth-based redraw (tmux positions its
            // cursor from its own per-codepoint math and leaves stray
            // cells behind whenever the terminal disagrees).
            //
            // Selectors only attach after an emoji base; anywhere else
            // they are presentation noise and would pollute the cell's
            // extras (copy, serialize, round-trip) for no render effect.
            if matches!(c, '\u{FE0F}' | '\u{FE0E}') {
                let emoji_base = self.prev_cell_col().is_some_and(|col| {
                    let cell = self.grid[self.grid.cursor.pos.row][Column(col)];
                    matches!(
                        cell.content_tag(),
                        crate::crosswords::square::ContentTag::Codepoint
                    ) && crate::grapheme_lut::class_of(cell.c())
                        == rio_unicode::grapheme::GraphemeClass::ExtPic as u8
                });
                if !emoji_base {
                    return;
                }
            }
            self.attach_to_prev_cell(c);
            return;
        }

        if self.grid.cursor.should_wrap {
            self.wrapline();
        }

        let columns = self.grid.columns();
        if self.mode.contains(Mode::INSERT)
            && self.grid.cursor.pos.col + width < columns
            && self.cursor_in_horizontal_margins()
        {
            let line = self.grid.cursor.pos.row;
            let col = self.grid.cursor.pos.col.0;
            let right = self.horizontal_margins.end;
            if right < columns {
                // As ICH: a wide char the shift cuts at the right margin
                // goes blank.
                if col + width < right {
                    self.insert_cells_in_row(line, col, right, width);
                }
            } else {
                self.grid.row_mut(line).insert_cells(
                    col,
                    right,
                    width,
                    Square::default(),
                );
            }
        }

        // Set the per-row kitty placeholder flag so the renderer can
        // skip the U+10EEEE scan on rows that don't have any.
        if c == crate::ansi::kitty_virtual::PLACEHOLDER {
            let line = self.grid.cursor.pos.row;
            self.grid.header_mut(line).insert_flags(
                crate::crosswords::grid::row::RowFlags::KITTY_VIRTUAL_PLACEHOLDER,
            );
        }

        // A one-column grid can never hold a wide pair, and the
        // wrap-for-room branch below cannot create room on it: wrapping
        // lands back on column 0, still the last column, and the Spacer
        // write runs off the end of the row. Drop the glyph for a blank
        // narrow cell, matching `write_codepoint_cell` on the same
        // degenerate size.
        // The same goes for left and right margins one column apart.
        let mut right = self.right_limit();
        let (c, width) = if width == 2 && right - self.horizontal_margins.start < 2 {
            (' ', 1)
        } else {
            (c, width)
        };

        if width == 1 {
            self.write_at_cursor(c);
        } else {
            if self.grid.cursor.pos.col + 1 >= right {
                if self.mode.contains(Mode::LINE_WRAP) {
                    // Insert placeholder before wide char if glyph does not
                    // fit in this row. Mark it as LeadingSpacer post-write,
                    // at the screen's edge only: one at a right margin
                    // doesn't lead into the next row.
                    self.write_wrap_padding(right == columns);
                    self.wrapline();
                    right = self.right_limit();
                } else {
                    // Prevent out of bounds crash when linewrapping is disabled.
                    self.grid.cursor.should_wrap = true;
                    return;
                }
            }

            // Wide character itself.
            self.write_at_cursor(c);
            self.grid.cursor_cell().set_wide(Wide::Wide);

            // Spacer cell after it.
            self.grid.cursor.pos.col += 1;
            self.write_at_cursor(' ');
            self.grid.cursor_cell().set_wide(Wide::Spacer);
        }

        // Mark cursor line as damaged for partial rendering
        let cursor_line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(cursor_line);

        if self.grid.cursor.pos.col + 1 < right {
            self.grid.cursor.pos.col += 1;
        } else {
            self.grid.cursor.should_wrap = true;
        }
    }

    fn input_codepoints(&mut self, codepoints: &[u32]) {
        // Insert mode falls back: cell-rotation is per-char and the cost of
        // bulk-handling it correctly outweighs the win. Non-ASCII charsets
        // fall back too: decode runs can carry ASCII that needs mapping.
        // Without auto-wrap a wide codepoint at the last column is
        // dropped, so the previous cell is not always the previous
        // codepoint and the run scanner's pair test does not hold;
        // the scalar path owns that mode, and so it does left and right
        // margins, which wrap short of the screen's edge. A single-shift
        // charset or a status display would each need a gate here too;
        // the terminal has none of them today.
        let active = self.grid.cursor.charsets[self.active_charset];
        if self.mode.contains(Mode::INSERT)
            || !self.mode.contains(Mode::LINE_WRAP)
            || self.has_horizontal_margins()
            || active != crate::crosswords::pos::StandardCharset::Ascii
        {
            for &cp in codepoints {
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                self.input(c);
            }
            return;
        }

        // Mode 2027 decides cell layout per codepoint against the
        // previous cell. The bulk writers below stay exact under it:
        // the first codepoint of a run is checked against the real
        // previous cell by the scalar path, and inside a run the
        // previous cell is always the previous codepoint written
        // fresh, so the break test on the pair is the whole test. A
        // continuation ends the run and takes the scalar path, which
        // owns the join.
        let clustering = self.mode.contains(Mode::GRAPHEME_CLUSTER);
        use crate::grapheme_lut::class_of;
        use rio_unicode::grapheme::GraphemeClass;
        const OTHER: u8 = GraphemeClass::Other as u8;
        const PREPEND: u8 = GraphemeClass::Prepend as u8;

        // Registered glyphs keep their system `wcwidth` here (see the
        // note in `input`); the declared width is a render-time hint
        // only, applied as pixel overflow in the renderer.
        let table = crate::codepoint_width::width_table();

        // Image placements can clip cells, which the scalar writer owns.
        if !self.graphics.atlas_placements.is_empty() {
            for &cp in codepoints {
                let width = match crate::codepoint_width::width_in(table, cp) {
                    Some(w) => w,
                    None => continue,
                };
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                if width == 0 || clustering {
                    self.input(c);
                } else {
                    self.write_codepoint_cell(cp, c, width);
                }
            }
            return;
        }

        self.grid.sync_template_style();
        let template = self.cell_template();
        let template_has_extras = template.extras_id().is_some();
        // A block codepoint that may bind to a registration needs a cell
        // template of its own, so it leaves the bulk run.
        let binds = self.binds_glyphs();

        let mut i = 0;
        let n = codepoints.len();
        while i < n {
            let cp = codepoints[i];
            let width = match crate::codepoint_width::width_in(table, cp) {
                Some(w) => w,
                None => {
                    i += 1;
                    continue;
                }
            };

            if width == 0 {
                // Combining marks, VS15/VS16. Defer to scalar `input` which
                // owns the emoji-presentation flip and grapheme-extension
                // logic (attaches to preceding cell rather than writing a
                // new one).
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                self.input(c);
                i += 1;
                continue;
            }

            if cp == crate::ansi::kitty_virtual::PLACEHOLDER as u32
                || (binds && crate::ansi::glyph_protocol::in_registration_block(cp))
            {
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                self.write_codepoint_cell(cp, c, width);
                i += 1;
                continue;
            }

            // The first codepoint of a run may continue the cluster in
            // the cell before the cursor, which can hold marks and a
            // break state the run scanner cannot see. Codepoints up to
            // U+00FF never continue a cluster, as in `input`.
            if clustering && cp > 0xFF {
                let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
                if self.try_cluster_append(c, width as usize) {
                    i += 1;
                    continue;
                }
            }

            // Maximal run of same-width codepoints that each start a
            // new cluster, written in bulk. Inside the run the previous
            // cell is always the previous codepoint written fresh, so
            // the pair test is the whole break decision. Printable
            // Latin-1 is width one and never continues a cluster, so a
            // narrow run skips over it eight codepoints at a time with
            // no lookups; letters above U+00FF are class Other, which
            // continues nothing but a Prepend, so they cost one class
            // lookup and no transition. Codepoints up to U+00FF need no
            // class of their own until something above follows them.
            let mut j = i + 1;
            let mut prev_class: Option<u8> = None;
            while j < n {
                if width == 1 && is_latin_printable(codepoints[j]) {
                    j += 1;
                    while j + LATIN_LANES <= n
                        && codepoints[j..j + LATIN_LANES]
                            .iter()
                            .fold(true, |all, &cp| all & is_latin_printable(cp))
                    {
                        j += LATIN_LANES;
                    }
                    while j < n && is_latin_printable(codepoints[j]) {
                        j += 1;
                    }
                    prev_class = None;
                    if j == n {
                        break;
                    }
                }
                let next = codepoints[j];
                if next == crate::ansi::kitty_virtual::PLACEHOLDER as u32
                    || (binds && crate::ansi::glyph_protocol::in_registration_block(next))
                    || crate::codepoint_width::width_in(table, next) != Some(width)
                {
                    break;
                }
                if clustering && next > 0xFF {
                    let next_class = class_of(char::from_u32(next).unwrap_or('\u{FFFD}'));
                    let prev = prev_class.unwrap_or_else(|| {
                        class_of(char::from_u32(codepoints[j - 1]).unwrap_or('\u{FFFD}'))
                    });
                    if next_class == OTHER {
                        if prev == PREPEND {
                            break;
                        }
                    } else if continues_fresh_cell(prev, next_class) {
                        break;
                    }
                    prev_class = Some(next_class);
                } else {
                    prev_class = None;
                }
                j += 1;
            }

            if width == 1 {
                self.write_narrow_run(template, template_has_extras, &codepoints[i..j]);
            } else {
                self.write_wide_run(template, template_has_extras, &codepoints[i..j]);
            }
            i = j;
        }
    }

    fn input_str(&mut self, s: &str) {
        if !s.is_ascii() {
            for c in s.chars() {
                self.input(c);
            }
            return;
        }
        self.input_ascii_str(s);
    }

    fn input_ascii_str(&mut self, s: &str) {
        // Fast path: ASCII printable runs are the common case (vim redraws,
        // log tails, prompt rendering). Side-step the per-char `input()`
        // dispatch which does width lookup, wide-char/zero-width checks,
        // kitty placeholder bookkeeping, and per-byte wrap branching.
        // The caller guarantees `s` is ASCII; charset mapping, insert
        // mode and left and right margins still defer to the scalar path.
        debug_assert!(s.is_ascii());
        let active = self.grid.cursor.charsets[self.active_charset];
        if active != crate::crosswords::pos::StandardCharset::Ascii
            || self.mode.contains(Mode::INSERT)
            || self.has_horizontal_margins()
        {
            for c in s.chars() {
                self.input(c);
            }
            return;
        }

        // The cursor template (colors + flags) is constant across a printable
        // run, and ASCII needs no charset map — build the cell template once
        // and write each cell as a single packed store.
        self.grid.sync_template_style();
        let template = self.cell_template();
        // Two per-run invariants, hoisted out of the cell loop below: whether
        // any image placement could clip a cell, and whether the template
        // carries extras (so `has_extras` is set once for the whole run).
        let has_atlas = !self.graphics.atlas_placements.is_empty();
        let template_has_extras = template.extras_id().is_some();

        let bytes = s.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() {
            if self.grid.cursor.should_wrap {
                if !self.mode.contains(Mode::LINE_WRAP) {
                    // LINE_WRAP off: cursor is parked on the last column and
                    // each new char overwrites that cell. Defer to scalar
                    // `input()` for those exact semantics.
                    for c in s[idx..].chars() {
                        self.input(c);
                    }
                    return;
                }
                self.wrapline();
            }

            let columns = self.grid.columns();
            let cursor_col = self.grid.cursor.pos.col.0;
            let remaining_in_row = columns.saturating_sub(cursor_col);
            if remaining_in_row == 0 {
                for c in s[idx..].chars() {
                    self.input(c);
                }
                return;
            }

            let take = (bytes.len() - idx).min(remaining_in_row);

            // Bulk fill: when no image can clip this run, classify the target
            // cells and, if none needs wide-char cleanup, store the whole run
            // as `template | codepoint`. Splitting the scan from the fill lets
            // the compiler vectorize both, versus the branchy per-cell path.
            let mut wrote_bulk = false;
            if !has_atlas {
                let line = self.grid.cursor.pos.row;
                let mut row = self.grid.row_mut(line);
                let cells = &mut row[Column(cursor_col)..Column(cursor_col + take)];
                // Branchless fold; an early-exit any() does not vectorize.
                let needs_cleanup = cells
                    .iter()
                    .fold(false, |acc, c| acc | c.needs_wide_cleanup());
                if !needs_cleanup {
                    let src = &bytes[idx..idx + take];
                    for (cell, &b) in cells.iter_mut().zip(src) {
                        *cell = crate::crosswords::square::Square::from_template(
                            template, b as char,
                        );
                    }
                    if template_has_extras {
                        row.set_has_extras(true);
                    }
                    if template.carries_style() {
                        row.set_has_styles(true);
                    }
                    wrote_bulk = true;
                }
            }

            if wrote_bulk {
                // The run wrote columns `cursor_col ..= cursor_col + take - 1`.
                // A full row means park on the last column with a pending wrap;
                // otherwise advance past the last written cell.
                let end = cursor_col + take;
                if end < columns {
                    self.grid.cursor.pos.col = Column(end);
                } else {
                    self.grid.cursor.pos.col = Column(columns - 1);
                    self.grid.cursor.should_wrap = true;
                }
            } else {
                for i in 0..take {
                    let c = bytes[idx + i] as char;
                    self.write_cell(c, template);
                    if self.grid.cursor.pos.col + 1 < columns {
                        self.grid.cursor.pos.col += 1;
                    } else {
                        self.grid.cursor.should_wrap = true;
                        break;
                    }
                }
            }

            let row = self.grid.cursor.pos.row;
            self.damage.damage_line(row.0 as usize);
            idx += take;
        }
    }

    #[inline]
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        match intermediate {
            None => {
                trace!("Reporting primary device attributes");
                // 62: VT220, 4: sixel, 6: selective erase, 21:
                // horizontal scrolling (DECIC, DECDC, DECBI, DECFI),
                // 22: ANSI color, 52: clipboard access via OSC 52
                // (probed by tcell and others before enabling
                // clipboard writes).
                let text = String::from("\x1b[?62;4;6;21;22;52c");
                self.reply(text);
            }
            Some('>') => {
                trace!("Reporting secondary device attributes");
                let version = version_number(env!("CARGO_PKG_VERSION"));
                let text = format!("\x1b[>0;{version};1c");
                self.reply(text);
            }
            _ => debug!("Unsupported device attributes intermediate"),
        }
    }

    #[inline]
    fn report_version(&mut self) {
        trace!("Reporting terminal version (XTVERSION)");
        let version = env!("CARGO_PKG_VERSION");
        let text = format!("\x1bP>|Rio {version}\x1b\\");
        self.reply(text);
    }

    #[inline]
    fn set_modify_other_keys(&mut self, level: u8) {
        self.modify_other_keys = level;
    }

    #[inline]
    fn report_keyboard_mode(&mut self) {
        let current_mode = self.keyboard_mode_stack[self.keyboard_mode_idx];
        let text = format!("\x1b[?{current_mode}u");
        self.reply(text);
    }

    #[inline]
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.keyboard_mode_idx = self.keyboard_mode_idx.wrapping_add(1);
        if self.keyboard_mode_idx >= KEYBOARD_MODE_STACK_MAX_DEPTH {
            self.keyboard_mode_idx %= KEYBOARD_MODE_STACK_MAX_DEPTH;
        }
        self.keyboard_mode_stack[self.keyboard_mode_idx] = mode.bits();

        // Sync self.mode with keyboard_mode_stack
        self.mode &= !Mode::KITTY_KEYBOARD_PROTOCOL;
        self.mode |= Mode::from(mode);
    }

    #[inline]
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        // If popping more modes than we have, just clear the stack.
        if usize::from(to_pop) >= KEYBOARD_MODE_STACK_MAX_DEPTH {
            self.keyboard_mode_stack.fill(KeyboardModes::NO_MODE.bits());
            self.keyboard_mode_idx = 0;
            self.mode &= !Mode::KITTY_KEYBOARD_PROTOCOL;
            return;
        }
        for _ in 0..to_pop {
            self.keyboard_mode_stack[self.keyboard_mode_idx] =
                KeyboardModes::NO_MODE.bits();
            self.keyboard_mode_idx = self.keyboard_mode_idx.wrapping_sub(1);
            if self.keyboard_mode_idx >= KEYBOARD_MODE_STACK_MAX_DEPTH {
                self.keyboard_mode_idx %= KEYBOARD_MODE_STACK_MAX_DEPTH;
            }
        }

        // Sync self.mode with keyboard_mode_stack
        let current_mode = self.keyboard_mode_stack[self.keyboard_mode_idx];
        self.mode &= !Mode::KITTY_KEYBOARD_PROTOCOL;
        self.mode |= Mode::from(KeyboardModes::from_bits_truncate(current_mode));
    }

    #[inline]
    fn set_keyboard_mode(
        &mut self,
        mode: KeyboardModes,
        apply: KeyboardModesApplyBehavior,
    ) {
        self.set_keyboard_mode(mode.bits(), apply);
    }

    #[inline]
    fn device_status(&mut self, arg: usize) {
        trace!("Reporting device status: {}", arg);
        match arg {
            5 => {
                let text = String::from("\x1b[0n");
                self.reply(text);
            }
            6 => {
                let pos = self.grid.cursor.pos;
                let text = format!("\x1b[{};{}R", pos.row + 1, pos.col + 1);
                self.reply(text);
            }
            _ => debug!("unknown device status query: {}", arg),
        };
    }

    #[inline]
    fn linefeed(&mut self) {
        self.index();

        if self.mode.contains(Mode::LINE_FEED_NEW_LINE) {
            self.carriage_return();
        }
    }

    #[inline]
    fn backspace(&mut self) {
        if self.grid.cursor.pos.col.0 > self.left_limit() {
            let line = self.grid.cursor.pos.row.0 as usize;
            self.grid.cursor.pos.col -= 1;
            self.grid.cursor.should_wrap = false;
            self.damage.damage_line(line);
        }
    }

    #[inline]
    fn clear_screen(&mut self, mode: ClearMode) {
        if self.erases_spare_protected() && mode != ClearMode::Saved {
            return self.selective_clear_screen(mode);
        }
        self.grid.sync_template_style();
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);

        let screen_lines = self.grid.screen_lines();

        match mode {
            ClearMode::Above => {
                let cursor = self.grid.cursor.pos;

                // If clearing more than one line.
                if cursor.row > 1 {
                    // Fully clear all lines before the current line.
                    self.grid.reset_region(..cursor.row);
                }

                // Clear up to the current column in the current line.
                let end = std::cmp::min(cursor.col + 1, Column(self.grid.columns()));
                self.split_wide_seam(cursor.row, 0, blank);
                self.split_wide_seam(cursor.row, end.0, blank);
                let mut row = self.grid.row_mut(cursor.row);
                row.or_has_styles(blank.carries_style());
                row.fill_cells(0, end.0, blank);

                let range = Line(0)..=cursor.row;
                self.selection =
                    self.selection.take().filter(|s| !s.intersects_range(range));

                let columns = self.grid.columns();
                self.clip_atlas_placements(0, cursor.row.0, 0, columns);
                self.clip_atlas_placements(cursor.row.0, cursor.row.0 + 1, 0, end.0);
            }
            ClearMode::Below => {
                let cursor = self.grid.cursor.pos;
                self.split_wide_seam(cursor.row, cursor.col.0, blank);
                let columns = self.grid.columns();
                let mut row = self.grid.row_mut(cursor.row);
                row.or_has_styles(blank.carries_style());
                row.fill_cells(cursor.col.0, columns, blank);

                if (cursor.row.0 as usize) < screen_lines - 1 {
                    self.grid.reset_region((cursor.row + 1)..);
                }

                let range = cursor.row..Line(screen_lines as i32);
                self.selection =
                    self.selection.take().filter(|s| !s.intersects_range(range));

                let columns = self.grid.columns();
                self.clip_atlas_placements(
                    cursor.row.0,
                    cursor.row.0 + 1,
                    cursor.col.0,
                    columns,
                );
                self.clip_atlas_placements(
                    cursor.row.0 + 1,
                    screen_lines as i32,
                    0,
                    columns,
                );
            }
            ClearMode::All => {
                if self.mode.contains(Mode::ALT_SCREEN) {
                    self.grid.reset_region(..);
                    let columns = self.grid.columns();
                    self.clip_atlas_placements(0, screen_lines as i32, 0, columns);
                } else {
                    // The viewport scrolls into history below; atlas
                    // placements are absolutely anchored and follow
                    // their content into scrollback untouched.
                    let old_offset = self.grid.display_offset();

                    self.grid.clear_viewport();

                    // Compute number of lines scrolled by clearing the viewport.
                    let lines = self.grid.display_offset().saturating_sub(old_offset);

                    self.vi_mode_cursor.pos.row = (self.vi_mode_cursor.pos.row - lines)
                        .grid_clamp(&self.grid, Boundary::Grid);
                }

                self.selection = None;
            }
            ClearMode::Saved if self.history_size() > 0 => {
                self.grid.clear_history();
                self.expire_atlas_placements();

                self.vi_mode_cursor.pos.row = self
                    .vi_mode_cursor
                    .pos
                    .row
                    .grid_clamp(&self.grid, Boundary::Cursor);

                self.selection = self
                    .selection
                    .take()
                    .filter(|s| !s.intersects_range(..Line(0)));
            }
            // We have no history to clear.
            ClearMode::Saved => (),
        }

        // Mark affected lines as damaged based on clear mode
        match mode {
            ClearMode::Above => {
                let cursor_row = self.grid.cursor.pos.row.0 as usize;
                for line in 0..=cursor_row {
                    self.damage.damage_line(line);
                }
            }
            ClearMode::Below => {
                let cursor_row = self.grid.cursor.pos.row.0 as usize;
                for line in cursor_row..screen_lines {
                    self.damage.damage_line(line);
                }
            }
            ClearMode::All | ClearMode::Saved => {
                self.mark_fully_damaged();
            }
        }
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        match mode {
            TabulationClearMode::Current => {
                self.tabs[self.grid.cursor.pos.col] = false;
            }
            TabulationClearMode::All => {
                self.tabs.clear_all();
            }
        }
    }

    #[inline]
    fn index(&mut self) {
        // Moving down drops a pending wrap, as in xterm: a character
        // written after it lands in the last column of the new row
        // rather than wrapping to the row after.
        self.grid.cursor.should_wrap = false;
        let next = self.grid.cursor.pos.row + 1;
        if next == self.scroll_region.end {
            // At the bottom margin but outside the left and right ones,
            // the cursor neither scrolls nor moves.
            if self.cursor_in_horizontal_margins() {
                self.scroll_up_relative(self.scroll_region.start, 1);
            }
        } else if next < self.grid.screen_lines() {
            self.damage_cursor();
            self.grid.cursor.pos.row += 1;
            self.damage_cursor();
        }
        self.semantic_line_feed();
    }

    #[inline]
    fn set_horizontal_tabstop(&mut self) {
        self.tabs[self.grid.cursor.pos.col] = true;
    }

    #[inline]
    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        // OSC 8 hyperlinks live in `Grid::extras_table` after the cell
        // repack. Setting one allocates a side-table slot holding the
        // Hyperlink and stores its id on the cursor template, so every
        // subsequent cell write picks up the id via
        // `write_at_cursor`'s `template_extras_id` propagation.
        //
        // Extras slots are not reference-counted by design; a slot
        // lives until the cadence-driven `reclaim_extras` mark-and-sweep
        // finds no cell referencing it (bounded drift, see
        // `ExtrasTable::should_reclaim`). Ref-counting would free slots
        // sooner but requires Clone/Drop hooks on `Square`, taxing row
        // drops and template copies even when no extras exist; the
        // sweep costs nothing unless extras are actually allocated.
        match hyperlink {
            Some(hl) => {
                let id = self.grid.alloc_extras(crate::crosswords::square::Extras {
                    hyperlink: Some(hl),
                    ..Default::default()
                });
                self.grid.cursor.template.set_extras_id(Some(id));
                self.grid
                    .cursor
                    .template
                    .insert_cell_flag(crate::crosswords::square::CellFlags::HYPERLINK);
            }
            None => {
                self.grid.cursor.template.set_extras_id(None);
                self.grid
                    .cursor
                    .template
                    .remove_cell_flag(crate::crosswords::square::CellFlags::HYPERLINK);
            }
        }
    }

    /// Set the indexed color value.
    #[inline]
    fn set_color(&mut self, index: usize, color: ColorRgb) {
        // Damage terminal if the color changed and it's not the cursor.
        let color_arr = color.to_arr();

        if index != NamedColor::Cursor as usize && self.colors[index] != Some(color_arr) {
            self.mark_fully_damaged();
        }

        self.colors[index] = Some(color_arr);
        self.event_proxy.send_event(
            RioEvent::ColorChange(self.route_id, index, Some(color)),
            self.window_id,
        );
    }

    #[inline]
    fn reset_color(&mut self, index: usize) {
        // Damage terminal if the color changed and it's not the cursor.
        if index != NamedColor::Cursor as usize && self.colors[index].is_some() {
            self.mark_fully_damaged();
        }

        self.colors[index] = None;
        self.event_proxy.send_event(
            RioEvent::ColorChange(self.route_id, index, None),
            self.window_id,
        );
    }

    #[inline]
    fn bell(&mut self) {
        self.event_proxy
            .send_event(RioEvent::Bell(self.route_id), self.window_id);
    }

    #[inline]
    fn desktop_notification(&mut self, title: String, body: String) {
        self.event_proxy.send_event(
            RioEvent::DesktopNotification { title, body },
            self.window_id,
        );
    }

    #[inline]
    fn substitute(&mut self) {
        warn!("[unimplemented] Substitute");
    }

    #[inline]
    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        let clipboard_type = match clipboard {
            b'c' => ClipboardType::Clipboard,
            b'p' | b's' => ClipboardType::Selection,
            _ => return,
        };

        let terminator = terminator.to_owned();

        self.ui_query_sent();

        self.event_proxy.send_event(
            RioEvent::ClipboardLoad(
                self.route_id,
                clipboard_type,
                Arc::new(move |text| {
                    let base64 = general_purpose::STANDARD.encode(text);
                    format!("\x1b]52;{};{}{}", clipboard as char, base64, terminator)
                }),
            ),
            self.window_id,
        );
    }

    #[inline]
    fn put_tab(&mut self, mut count: u16) {
        // A tab after the last column is the same as a linebreak.
        if self.grid.cursor.should_wrap {
            self.wrapline();
            return;
        }

        // Tabs stop at the right margin; a cursor right of it stays put.
        let limit = self.horizontal_margins.end;
        while self.grid.cursor.pos.col < limit && count != 0 {
            count -= 1;

            let c = self.grid.cursor.charsets[self.active_charset].map('\t');
            let cell = self.grid.cursor_square();
            if cell.c() == '\0' {
                cell.set_c(c);
                // The cell changed even if the cursor stays put, as it
                // does on the last column.
                let row = self.grid.cursor.pos.row.0 as usize;
                self.damage.damage_line(row);
            }

            loop {
                if (self.grid.cursor.pos.col + 1) == limit {
                    break;
                }

                self.grid.cursor.pos.col += 1;

                if self.tabs[self.grid.cursor.pos.col] {
                    break;
                }
            }
        }
    }

    #[inline]
    fn carriage_return(&mut self) {
        // To the left margin, unless the cursor is left of it (in
        // origin mode, always).
        let left = self.horizontal_margins.start;
        let new_col =
            if self.mode.contains(Mode::ORIGIN) || self.grid.cursor.pos.col.0 >= left {
                left
            } else {
                0
            };
        let row = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(row);
        self.grid.cursor.pos.col = Column(new_col);
        self.grid.cursor.should_wrap = false;
    }

    #[inline]
    fn move_forward_tabs(&mut self, count: u16) {
        trace!("Moving forward {} tabs", count);
        // CHT stops at the right margin, like HT.
        let num_cols = self.right_limit();
        for _ in 0..count {
            let mut col = self.grid.cursor.pos.col;

            if col == num_cols - 1 {
                break;
            }

            for i in col.0 + 1..num_cols {
                col = Column(i);
                if self.tabs[col] {
                    break;
                }
            }

            self.grid.cursor.pos.col = col;
        }

        let line = self.grid.cursor.pos.row.0 as usize;
        self.damage.damage_line(line);
    }

    #[inline]
    fn save_cursor_position(&mut self) {
        self.grid.saved_cursor = self.grid.cursor.clone();
        self.grid.saved_origin = self.mode.contains(Mode::ORIGIN);
    }

    #[inline]
    fn restore_cursor_position(&mut self) {
        trace!("Restoring cursor position");

        self.damage_cursor();
        self.grid.cursor = self.grid.saved_cursor.clone();
        // DECRC restores origin mode with the cursor (off when nothing
        // was saved), so a restored position is read as it was saved.
        self.mode.set(Mode::ORIGIN, self.grid.saved_origin);
        self.damage_cursor();
    }

    #[inline]
    fn clear_line(&mut self, mode: LineClearMode) {
        if self.erases_spare_protected() {
            return self.selective_clear_line(mode);
        }
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);
        let point = self.grid.cursor.pos;
        let should_wrap = self.grid.cursor.should_wrap;

        let (left, right) = match mode {
            LineClearMode::Right if should_wrap => return,
            LineClearMode::Right => (point.col, Column(self.grid.columns())),
            LineClearMode::Left => (Column(0), point.col + 1),
            LineClearMode::All => (Column(0), Column(self.grid.columns())),
        };

        self.damage.damage_line(point.row.0 as usize);

        // A seam needs a wide cell (or a leading spacer) at the first or last
        // column or beside a boundary: one read of those cells rules out the
        // common row (all narrow) before the seams are looked at one by one.
        let seam = {
            let cells = &self.grid[point.row];
            let last = cells.len() - 1;
            let not_narrow = |c: usize| !matches!(cells[Column(c)].wide(), Wide::Narrow);
            not_narrow(0)
                || not_narrow(last)
                || not_narrow(left.0.saturating_sub(1).min(last))
                || not_narrow(right.0.saturating_sub(1).min(last))
        };
        if seam {
            self.split_wide_seam(point.row, left.0, blank);
            self.split_wide_seam(point.row, right.0, blank);
        }
        let mut row = self.grid.row_mut(point.row);
        row.or_has_styles(blank.carries_style());
        row.fill_cells(left.0, right.0, blank);
        let range = self.grid.cursor.pos.row..=self.grid.cursor.pos.row;
        self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
        self.clip_atlas_placements(point.row.0, point.row.0 + 1, left.0, right.0);
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    fn set_protected_mode(&mut self, mode: ProtectedMode) {
        self.grid
            .cursor
            .template
            .set_protected(mode != ProtectedMode::Off);
        // Stopping to protect leaves the last kind as it was.
        if mode != ProtectedMode::Off {
            self.grid.protected_mode = mode;
        }
    }

    #[inline]
    fn selective_clear_line(&mut self, mode: LineClearMode) {
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);
        let point = self.grid.cursor.pos;

        let (left, right) = match mode {
            LineClearMode::Right if self.grid.cursor.should_wrap => return,
            LineClearMode::Right => (point.col.0, self.grid.columns()),
            LineClearMode::Left => (0, point.col.0 + 1),
            LineClearMode::All => (0, self.grid.columns()),
        };

        self.damage.damage_line(point.row.0 as usize);
        self.selective_erase_cells(point.row, left, right, blank);
        let range = point.row..=point.row;
        self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    fn selective_clear_screen(&mut self, mode: ClearMode) {
        // The saved lines hold no protection: ED 3 and DECSED 3 are one.
        if mode == ClearMode::Saved {
            self.clear_screen(mode);
            return;
        }
        self.grid.sync_template_style();
        let bg = self.grid.template_style().bg;
        let blank = self.grid.blank_with_bg(bg);
        let columns = self.grid.columns();
        let screen_lines = self.grid.screen_lines() as i32;
        let cursor = self.grid.cursor.pos;

        // Unlike ED, nothing scrolls into history: the protected cells
        // stay where they are.
        let (rows, first, last) = match mode {
            ClearMode::Above => (0..cursor.row.0, None, Some(cursor.col.0 + 1)),
            ClearMode::Below => {
                (cursor.row.0 + 1..screen_lines, Some(cursor.col.0), None)
            }
            ClearMode::All => (0..screen_lines, None, None),
            ClearMode::Saved => unreachable!(),
        };
        if let Some(left) = first {
            self.selective_erase_cells(cursor.row, left, columns, blank);
        }
        for line in rows.clone() {
            self.selective_erase_cells(Line(line), 0, columns, blank);
        }
        if let Some(right) = last {
            self.selective_erase_cells(cursor.row, 0, right.min(columns), blank);
        }

        let damaged = match mode {
            ClearMode::Above => 0..cursor.row.0 + 1,
            ClearMode::Below => cursor.row.0..screen_lines,
            _ => rows,
        };
        for line in damaged.clone() {
            self.damage.damage_line(line as usize);
        }
        let range = Line(damaged.start)..Line(damaged.end);
        self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
        if !self.graphics.kitty_placements.is_empty() {
            self.graphics.kitty_graphics_dirty = true;
        }
    }

    #[inline]
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        // Fallback to the last line as default.
        let bottom = bottom.unwrap_or_else(|| self.grid.screen_lines());

        if top >= bottom {
            warn!("Invalid scrolling region: ({};{})", top, bottom);
            return;
        }

        // Bottom should be included in the range, but range end is not
        // usually included. One option would be to use an inclusive
        // range, but instead we just let the open range end be 1
        // higher.
        let start = Line(top as i32 - 1);
        let end = Line(bottom as i32);

        debug!("Setting scrolling region: ({};{})", start, end);

        let screen_lines = Line(self.grid.screen_lines() as i32);
        self.scroll_region.start = std::cmp::min(start, screen_lines);
        self.scroll_region.end = std::cmp::min(end, screen_lines);
        self.goto(Line(0), Column(0));
    }

    #[inline]
    fn left_right_margin_mode(&self) -> bool {
        self.mode.contains(Mode::LEFT_RIGHT_MARGIN)
    }

    #[inline]
    fn set_left_and_right_margins(&mut self, left: usize, right: Option<usize>) {
        if !self.mode.contains(Mode::LEFT_RIGHT_MARGIN) {
            return;
        }
        // A right margin left out, zero or past the screen is its edge.
        let columns = self.grid.columns();
        let right = right.filter(|&right| right <= columns).unwrap_or(columns);
        let left = left.max(1);
        if left >= right {
            warn!("Invalid left and right margins: ({};{})", left, right);
            return;
        }

        debug!("Setting left and right margins: ({};{})", left, right);
        self.horizontal_margins = left - 1..right;
        self.goto(Line(0), Column(0));
    }

    #[inline]
    fn text_area_size_pixels(&mut self) {
        debug!("text_area_size_pixels");
        self.ui_query_sent();
        self.event_proxy.send_event(
            RioEvent::TextAreaSizeRequest(
                self.route_id,
                Arc::new(move |window_size| {
                    let height = window_size.height;
                    let width = window_size.width;
                    format!("\x1b[4;{height};{width}t")
                }),
            ),
            self.window_id,
        );
    }

    #[inline]
    fn cells_size_pixels(&mut self) {
        // https://terminalguide.namepad.de/seq/csi_st-16/
        let text = format!(
            "\x1b[6;{};{}t",
            self.graphics.cell_height, self.graphics.cell_width
        );
        debug!("cells_size_pixels {:?}", text);
        self.reply(text);
    }

    #[inline]
    fn text_area_size_chars(&mut self) {
        let text = format!(
            "\x1b[8;{};{}t",
            self.grid.screen_lines(),
            self.grid.columns()
        );
        debug!("text_area_size_chars {:?}", text);
        self.reply(text);
    }

    #[inline]
    fn graphics_attribute(&mut self, pi: u16, pa: u16) {
        // From Xterm documentation:
        //
        // CSI ? Pi ; Pa ; Pv S
        //
        // Pi = 1 -> item is number of color registers.
        // Pi = 2 -> item is Sixel graphics geometry (in pixels).
        // Pi = 3 -> item is ReGIS graphics geometry (in pixels).
        //
        // Pa = 1 -> read attribute.
        // Pa = 2 -> reset to default.
        // Pa = 3 -> set to value in Pv.
        // Pa = 4 -> read the maximum allowed value.
        //
        // Pv is ignored by xterm except when setting (Pa == 3).
        // Pv = n <- A single integer is used for color registers.
        // Pv = width ; height <- Two integers for graphics geometry.
        //
        // xterm replies with a control sequence of the same form:
        //
        // CSI ? Pi ; Ps ; Pv S
        //
        // where Ps is the status:
        // Ps = 0 <- success.
        // Ps = 1 <- error in Pi.
        // Ps = 2 <- error in Pa.
        // Ps = 3 <- failure.
        //
        // On success, Pv represents the value read or set.

        fn generate_response(pi: u16, ps: u16, pv: &[usize]) -> String {
            use std::fmt::Write;
            let mut text = format!("\x1b[?{pi};{ps}");
            for item in pv {
                let _ = write!(&mut text, ";{item}");
            }
            text.push('S');
            text
        }

        let (ps, pv) = match pi {
            1 => {
                match pa {
                    1 => (0, &[sixel::MAX_COLOR_REGISTERS][..]), // current value is always the
                    // maximum
                    2 => (3, &[][..]), // Report unsupported
                    3 => (3, &[][..]), // Report unsupported
                    4 => (0, &[sixel::MAX_COLOR_REGISTERS][..]),
                    _ => (2, &[][..]), // Report error in Pa
                }
            }

            2 => {
                match pa {
                    1 => {
                        self.ui_query_sent();
                        self.event_proxy.send_event(
                            RioEvent::TextAreaSizeRequest(
                                self.route_id,
                                Arc::new(move |window_size| {
                                    let width = window_size.width;
                                    let height = window_size.height;
                                    let graphic_dimensions = [
                                        std::cmp::min(
                                            width as usize,
                                            MAX_GRAPHIC_DIMENSIONS[0],
                                        ),
                                        std::cmp::min(
                                            height as usize,
                                            MAX_GRAPHIC_DIMENSIONS[1],
                                        ),
                                    ];

                                    let (ps, pv) = (0, &graphic_dimensions[..]);
                                    generate_response(pi, ps, pv)
                                }),
                            ),
                            self.window_id,
                        );
                        return;
                    }
                    2 => (3, &[][..]), // Report unsupported
                    3 => (3, &[][..]), // Report unsupported
                    4 => (0, &MAX_GRAPHIC_DIMENSIONS[..]),
                    _ => (2, &[][..]), // Report error in Pa
                }
            }

            3 => {
                (1, &[][..]) // Report error in Pi (ReGIS unknown)
            }

            _ => {
                (1, &[][..]) // Report error in Pi
            }
        };

        self.reply(generate_response(pi, ps, pv));
    }

    #[inline]
    fn sixel_graphic_start(&mut self, params: &Params) {
        // A copy: the shared one changes only once the image is whole.
        let palette = if self.mode.contains(Mode::SIXEL_PRIV_PALETTE) {
            None
        } else {
            self.graphics.sixel_shared_palette.clone()
        };
        self.graphics.sixel_parser = Some(Box::new(sixel::Parser::new(params, palette)));
    }

    #[inline]
    fn is_sixel_graphic_active(&self) -> bool {
        self.graphics.sixel_parser.is_some()
    }

    #[inline]
    fn sixel_graphic_put(&mut self, byte: u8) -> Result<(), sixel::Error> {
        if let Some(parser) = &mut self.graphics.sixel_parser {
            parser.put(byte)
        } else {
            self.sixel_graphic_reset();
            Err(sixel::Error::NonExistentParser)
        }
    }

    #[inline]
    fn sixel_graphic_reset(&mut self) {
        self.graphics.sixel_parser = None;
    }

    #[inline]
    fn sixel_graphic_finish(&mut self) {
        let parser = self.graphics.sixel_parser.take();
        if let Some(parser) = parser {
            match parser.finish() {
                // Sixel uses None to indicate traditional Sixel cursor behavior
                Ok((graphic, palette)) => {
                    self.insert_graphic(graphic, Some(palette), None)
                }
                Err(err) => warn!("Failed to parse Sixel data: {}", err),
            }
        } else {
            warn!("Failed to sixel_graphic_finish");
        }
    }

    #[inline]
    fn insert_graphic(
        &mut self,
        graphic: GraphicData,
        palette: Option<Vec<ColorRgb>>,
        cursor_movement: Option<u8>,
    ) {
        debug!(
            "insert_graphic called: id={}, {}x{}, format={:?}, cursor_movement={:?}",
            graphic.id.get(),
            graphic.width,
            graphic.height,
            graphic.color_type,
            cursor_movement
        );
        let cell_width = self.graphics.cell_width as usize;
        let cell_height = self.graphics.cell_height as usize;

        // Headless embedders never report cell dimensions; without this
        // guard the row-fill loop below would `step_by(0)` and panic.
        if cell_width == 0 || cell_height == 0 {
            return;
        }

        // Store last palette if we receive a new one, and it is shared.
        if let Some(palette) = palette {
            if !self.mode.contains(Mode::SIXEL_PRIV_PALETTE) {
                self.graphics.sixel_shared_palette = Some(palette);
            }
        }

        // Compute display dimensions without CPU pixel resampling.
        // The GPU will scale the original texture to these dimensions.
        let view_width = cell_width * self.grid.columns();
        let view_height = cell_height * self.grid.screen_lines();
        let (display_w, display_h) = graphic.compute_display_dimensions(
            cell_width,
            cell_height,
            view_width,
            view_height,
        );

        if display_w > MAX_GRAPHIC_DIMENSIONS[0] || display_h > MAX_GRAPHIC_DIMENSIONS[1]
        {
            debug!(
                "insert_graphic: display dimensions too large {}x{}, max is {:?}",
                display_w, display_h, MAX_GRAPHIC_DIMENSIONS
            );
            return;
        }

        let width = display_w as u16;
        let height = display_h as u16;

        if width == 0 || height == 0 {
            debug!("insert_graphic: zero width or height, aborting");
            return;
        }

        let mut graphic = graphic;
        graphic.display_width = Some(display_w);
        graphic.display_height = Some(display_h);

        // Calculate bytes for this graphic
        let graphic_bytes = graphic.pixels.len();

        debug!(
            "insert_graphic: image needs {} bytes, current total: {}/{}",
            graphic_bytes, self.graphics.total_bytes, self.graphics.total_limit
        );

        // Only scan the grid for used IDs when eviction is actually needed
        if self.graphics.total_bytes + graphic_bytes > self.graphics.total_limit {
            let used_ids = self.collect_used_graphic_ids();
            debug!(
                "insert_graphic: {} images currently in use in grid, need eviction",
                used_ids.len()
            );

            if !self.graphics.evict_images(graphic_bytes, &used_ids) {
                warn!(
                    "Failed to evict enough images for {} bytes, image may not display",
                    graphic_bytes
                );
                // Continue anyway - let it fail gracefully rather than silently dropping
            }
        }

        let graphic_id = self.graphics.next_id();

        debug!("insert_graphic: assigned new id {}", graphic_id.0);

        // Track this graphic's memory usage
        self.graphics.track_graphic(graphic_id, graphic_bytes);

        // If SIXEL_DISPLAY is disabled, the start of the graphic is the
        // cursor position, and the grid can be scrolled if the graphic is
        // larger than the screen. The cursor is moved to the next line
        // after the graphic.
        //
        // If it is disabled, the graphic starts at (0, 0), the grid is never
        // scrolled, and the cursor position is unmodified.

        let scrolling = !self.mode.contains(Mode::SIXEL_DISPLAY);

        // For "don't move the cursor" placements, the fill loop below
        // still linefeeds through the image rows (which drops a pending
        // wrap); the position and pending wrap are restored afterwards.
        let saved_cursor = self.grid.cursor.pos;
        let saved_wrap = self.grid.cursor.should_wrap;

        let leftmost = if scrolling {
            self.grid.cursor.pos.col.0
        } else {
            0
        };

        // Anchor of the image's top row in the stable absolute space,
        // captured before the fill loop scrolls anything. DECSDM
        // (no scrolling) draws from the screen's top-left instead.
        let anchor_abs_row = self.grid.lines_evicted() as i64
            + self.history_size() as i64
            + if scrolling {
                self.grid.cursor.pos.row.0 as i64
            } else {
                0
            };

        // Advance through the image's rows: damage each covered row and
        // scroll as the image grows past the bottom margin. The
        // placement below carries the pixels; cells stay untouched
        // (DEC semantics are enforced by placement clipping instead).
        for (top, offset_y) in (0..).zip((0..height).step_by(cell_height)) {
            let line = if scrolling {
                self.grid.cursor.pos.row
            } else {
                // Check if the image is beyond the screen limit.
                if top >= self.grid.screen_lines() as i32 {
                    break;
                }

                Line(top)
            };

            self.mark_line_damaged(line);

            if scrolling && offset_y < height.saturating_sub(cell_height as u16) {
                self.index();
            }
        }

        // Handle cursor movement based on cursor_movement parameter:
        // - None: Sixel (traditional behavior - move to next line after image)
        // - Some(0): Kitty C=0 (cursor stays on last row of image)
        // - Some(1): Kitty C=1 (cursor doesn't move at all)
        // Display width in cells, from the size actually drawn (the
        // requested display size, not the source pixel size).
        let graphic_columns = (width as usize).div_ceil(cell_width);

        match cursor_movement {
            None => {
                // Sixel: the fill loop left the cursor on the image's
                // last row; the column follows DEC STD 070 (image start
                // column), or mode 8452 (first column right of the
                // image). This matches foot, xterm and contour.
                if scrolling {
                    let col = if self.mode.contains(Mode::SIXEL_CURSOR_TO_THE_RIGHT) {
                        (leftmost + graphic_columns).min(self.grid.columns() - 1)
                    } else {
                        leftmost
                    };
                    self.grid.cursor.pos.col = Column(col);
                    self.grid.cursor.should_wrap = false;
                }
            }
            Some(1) => {
                // Don't move the cursor at all (kitty C=1, and the
                // OSC 1337 doNotMoveCursor=1 extension). The fill
                // loop advanced through the image rows; put the
                // cursor back where the image was requested, waiting
                // to wrap if it was.
                self.grid.cursor.pos = saved_cursor;
                self.grid.cursor.should_wrap = saved_wrap;
            }
            Some(2) => {
                // OSC 1337 inline image: iTerm2 leaves the cursor on
                // the image's last row, in the first column after the
                // image.
                if scrolling {
                    let col = (leftmost + graphic_columns).min(self.grid.columns() - 1);
                    self.grid.cursor.pos.col = Column(col);
                    self.grid.cursor.should_wrap = false;
                }
            }
            Some(_) => {
                // Legacy/unknown values: last row, image start column.
                if scrolling {
                    self.grid.cursor.pos.col = Column(leftmost);
                    self.grid.cursor.should_wrap = false;
                }
            }
        }

        // Record the placement: the single source of truth for where
        // this image lives on the grid. Cell fills above remain only
        // until the extras-based path is removed.
        {
            let key = rio_graphics::atlas_image_key(graphic_id.get());
            let placement_columns = (width as usize).div_ceil(cell_width);
            let placement_rows = (height as usize).div_ceil(cell_height);

            // A new image overwrites what it covers, like text does:
            // clip existing placements against its rect so a fully
            // covered predecessor drops (the recount below frees its
            // texture).
            if !self.graphics.atlas_placements.is_empty() {
                let old = std::mem::take(&mut self.graphics.atlas_placements);
                let mut next = Vec::with_capacity(old.len());
                for placement in old {
                    if placement
                        .subtract_rect(
                            anchor_abs_row,
                            anchor_abs_row + placement_rows as i64,
                            leftmost,
                            leftmost + placement_columns,
                            &mut next,
                        )
                        .is_none()
                    {
                        next.push(placement);
                    }
                }
                self.graphics.atlas_placements = next;
            }

            self.graphics
                .atlas_placements
                .push(crate::ansi::graphics::AtlasPlacement {
                    image_key: key,
                    abs_row: anchor_abs_row,
                    col: leftmost,
                    columns: placement_columns,
                    rows: placement_rows,
                    src_x: 0,
                    src_y: 0,
                    src_width: width as u32,
                    src_height: height as u32,
                    total_width: width as u32,
                    total_height: height as u32,
                    insert_cell_w: cell_width as u16,
                    insert_cell_h: cell_height as u16,
                });
            self.graphics.recount_atlas_keys();
            self.graphics.kitty_graphics_dirty = true;
        }

        // Add the graphic data to the pending queue.
        debug!(
            "insert_graphic: adding to pending queue, graphic_id={}, final size={}x{}",
            graphic_id.0, width, height
        );
        self.graphics.pending.push(GraphicData {
            id: graphic_id,
            ..graphic
        });

        // Send graphics update event
        debug!("insert_graphic: sending graphics updates");
        self.send_graphics_updates();
    }

    #[inline]
    fn store_graphic(&mut self, graphic: GraphicData) {
        // a=t: Store graphic without displaying.
        // No GPU upload here — pixel data is sent to GPU when a=p placement arrives.
        let image_id = graphic.id.get() as u32;
        debug!(
            "Storing kitty graphic: id={}, {}x{}",
            image_id, graphic.width, graphic.height
        );
        // Retransmission of an id with live placements: refresh their
        // grid footprint against the new dimensions and push the new
        // pixels so the display updates without a re-place.
        let has_placements = self
            .graphics
            .kitty_placements
            .keys()
            .any(|(id, _)| *id == image_id)
            || self
                .graphics
                .kitty_virtual_placements
                .keys()
                .any(|(id, _)| *id == image_id);
        let image_width = graphic.width;
        let image_height = graphic.height;
        self.graphics.store_kitty_image(image_id, None, graphic);

        if has_placements {
            self.refresh_placements_for_image(image_id, image_width, image_height);
            self.ensure_kitty_upload(image_id);
        }
        self.send_graphics_updates();
    }

    fn kitty_transmit_and_display(
        &mut self,
        graphic_data: GraphicData,
        placement: crate::ansi::kitty_graphics_protocol::PlacementRequest,
    ) {
        let image_id = graphic_data.id.get() as u32;
        debug!(
            "Kitty transmit+display: id={}, {}x{}",
            image_id, graphic_data.width, graphic_data.height
        );

        // `a=T` + `U=1` is what `kitten icat --unicode-placeholder`
        // emits: combined transmit+place where the placement is virtual.
        // Route to the virtual-placement path so only metadata is
        // registered (the application emits U+10EEEE cells itself).
        // Like the a=t path, a retransmission with live placements of
        // this id must refresh them against the new dimensions.
        let image_width = graphic_data.width;
        let image_height = graphic_data.height;

        if placement.virtual_placement {
            self.graphics
                .store_kitty_image(image_id, None, graphic_data);
            self.refresh_placements_for_image(image_id, image_width, image_height);
            self.ensure_kitty_upload(image_id);
            self.place_virtual_graphic(placement);
            return;
        }

        // Store takes ownership and sets transmit_time.
        self.graphics
            .store_kitty_image(image_id, None, graphic_data);
        self.refresh_placements_for_image(image_id, image_width, image_height);

        // Place as overlay — handles GPU upload internally.
        self.place_kitty_overlay(image_id, &placement);
    }

    #[inline]
    fn place_graphic(
        &mut self,
        placement: crate::ansi::kitty_graphics_protocol::PlacementRequest,
    ) -> bool {
        debug!(
            "Kitty graphics placement: image_id={}, x={}, y={}, columns={}, rows={}, virtual={}",
            placement.image_id,
            placement.x,
            placement.y,
            placement.columns,
            placement.rows,
            placement.virtual_placement,
        );

        // `a=p` always references a previously transmitted image; per
        // the kitty spec placing an unknown id is ENOENT, which the
        // dispatcher reports from this return value. This covers
        // virtual placements too — registering placeholder metadata
        // for an image that does not exist would render nothing while
        // telling the client everything worked.
        let image_id = placement.image_id;
        if self.graphics.get_kitty_image(image_id).is_none() {
            warn!(
                "Attempted to place non-existent kitty graphic: id={}",
                placement.image_id
            );
            return false;
        }

        // `U=1` → virtual placement: store metadata, the application
        // emits U+10EEEE placeholder cells itself. The renderer scans
        // visible cells and composites the image at those positions.
        if placement.virtual_placement {
            // `a=t` defers the GPU upload to the placement; without it
            // the placeholder cells stay blank (the `a=t` + `a=p,U=1`
            // sequence snacks.image and yazi emit).
            self.ensure_kitty_upload(image_id);
            self.place_virtual_graphic(placement);
            return true;
        }

        // Direct placement: use overlay path
        self.place_kitty_overlay(image_id, &placement);
        true
    }

    #[inline]
    fn delete_graphics(
        &mut self,
        delete: crate::ansi::kitty_graphics_protocol::DeleteRequest,
    ) {
        debug!(
            "Kitty graphics delete: action={}, image_id={}, x={}, y={}, z_index={}",
            delete.action as char, delete.image_id, delete.x, delete.y, delete.z_index
        );

        let mut overlay_changed = false;

        match delete.action {
            b'a' | b'A' => {
                // "All placements visible on screen": virtual (U=1)
                // placements are not visible by themselves and survive,
                // as do the images they keep alive (kitty's
                // clear_filter_func skips virtual refs).
                overlay_changed = !self.graphics.kitty_placements.is_empty();
                self.graphics.kitty_placements.clear();

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'i' | b'I' => {
                let image_id_to_match = delete.image_id;
                // Delete overlay and virtual placements for this image
                let before = self.graphics.kitty_placements.len()
                    + self.graphics.kitty_virtual_placements.len();
                if delete.placement_id != 0 {
                    self.graphics
                        .kitty_placements
                        .remove(&(image_id_to_match, delete.placement_id));
                    self.graphics
                        .kitty_virtual_placements
                        .remove(&(image_id_to_match, delete.placement_id));
                } else {
                    self.graphics
                        .kitty_placements
                        .retain(|k, _| k.0 != image_id_to_match);
                    self.graphics
                        .kitty_virtual_placements
                        .retain(|k, _| k.0 != image_id_to_match);
                }
                overlay_changed = self.graphics.kitty_placements.len()
                    + self.graphics.kitty_virtual_placements.len()
                    != before;

                if delete.delete_data {
                    self.graphics
                        .delete_kitty_images(|id, _| *id == image_id_to_match);
                }
            }
            b'c' | b'C' => {
                let cursor_pos = self.grid.cursor.pos;
                // Delete overlays intersecting cursor
                let col = cursor_pos.col.0;
                let abs_row = self.grid.lines_evicted() as i64
                    + self.history_size() as i64
                    + cursor_pos.row.0 as i64;
                let before = self.graphics.kitty_placements.len();
                self.graphics.kitty_placements.retain(|_, p| {
                    !(p.dest_col <= col
                        && col < p.dest_col + p.columns as usize
                        && p.dest_row <= abs_row
                        && abs_row < p.dest_row + p.rows as i64)
                });
                overlay_changed = self.graphics.kitty_placements.len() != before;

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'p' | b'P' => {
                if delete.x > 0 && delete.y > 0 {
                    let col = Column((delete.x - 1) as usize);
                    let row = Line((delete.y - 1) as i32);
                    // Delete overlays at position
                    let abs_row = self.grid.lines_evicted() as i64
                        + self.history_size() as i64
                        + row.0 as i64;
                    let c = col.0;
                    let before = self.graphics.kitty_placements.len();
                    self.graphics.kitty_placements.retain(|_, p| {
                        !(p.dest_col <= c
                            && c < p.dest_col + p.columns as usize
                            && p.dest_row <= abs_row
                            && abs_row < p.dest_row + p.rows as i64)
                    });
                    overlay_changed = self.graphics.kitty_placements.len() != before;
                }

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'x' | b'X' => {
                if delete.x > 0 {
                    let col = Column((delete.x - 1) as usize);
                    let c = col.0;
                    let before = self.graphics.kitty_placements.len();
                    self.graphics.kitty_placements.retain(|_, p| {
                        !(p.dest_col <= c && c < p.dest_col + p.columns as usize)
                    });
                    overlay_changed = self.graphics.kitty_placements.len() != before;
                }

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'y' | b'Y' => {
                if delete.y > 0 {
                    let row = Line((delete.y - 1) as i32);
                    let abs_row = self.grid.lines_evicted() as i64
                        + self.history_size() as i64
                        + row.0 as i64;
                    let before = self.graphics.kitty_placements.len();
                    self.graphics.kitty_placements.retain(|_, p| {
                        !(p.dest_row <= abs_row && abs_row < p.dest_row + p.rows as i64)
                    });
                    overlay_changed = self.graphics.kitty_placements.len() != before;
                }

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'z' | b'Z' => {
                let z = delete.z_index;
                let before = self.graphics.kitty_placements.len();
                self.graphics.kitty_placements.retain(|_, p| p.z_index != z);
                overlay_changed = self.graphics.kitty_placements.len() != before;

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'n' | b'N' => {
                // Delete by image number — look up image_id from the
                // number map. Prefer the canonical `I=` channel
                // (`delete.image_number`), but fall back to `image_id`
                // for older clients that shove the number into `i=`.
                let lookup_number = if delete.image_number > 0 {
                    delete.image_number
                } else {
                    delete.image_id
                };
                if let Some(&image_id) =
                    self.graphics.kitty_image_numbers.get(&lookup_number)
                {
                    let before = self.graphics.kitty_placements.len()
                        + self.graphics.kitty_virtual_placements.len();
                    if delete.placement_id != 0 {
                        self.graphics
                            .kitty_placements
                            .remove(&(image_id, delete.placement_id));
                        self.graphics
                            .kitty_virtual_placements
                            .remove(&(image_id, delete.placement_id));
                    } else {
                        self.graphics
                            .kitty_placements
                            .retain(|k, _| k.0 != image_id);
                        self.graphics
                            .kitty_virtual_placements
                            .retain(|k, _| k.0 != image_id);
                    }
                    overlay_changed = self.graphics.kitty_placements.len()
                        + self.graphics.kitty_virtual_placements.len()
                        != before;

                    if delete.delete_data {
                        self.graphics.delete_kitty_images(|id, _| *id == image_id);
                    }
                }
            }
            b'q' | b'Q' => {
                // Delete at cell position with z-index filter
                if delete.x > 0 && delete.y > 0 {
                    let col = Column((delete.x - 1) as usize);
                    let row = Line((delete.y - 1) as i32);
                    // Delete overlays at position with z-index filter
                    let z = delete.z_index;
                    let abs_row = self.grid.lines_evicted() as i64
                        + self.history_size() as i64
                        + row.0 as i64;
                    let c = col.0;
                    let before = self.graphics.kitty_placements.len();
                    self.graphics.kitty_placements.retain(|_, p| {
                        !(p.z_index == z
                            && p.dest_col <= c
                            && c < p.dest_col + p.columns as usize
                            && p.dest_row <= abs_row
                            && abs_row < p.dest_row + p.rows as i64)
                    });
                    overlay_changed = self.graphics.kitty_placements.len() != before;
                }

                if delete.delete_data {
                    self.cleanup_unused_kitty_images();
                }
            }
            b'r' | b'R' => {
                // Delete by image ID range [x..y]
                let range_start = delete.x;
                let range_end = delete.y;
                if range_start > 0 && range_end >= range_start {
                    let before = self.graphics.kitty_placements.len()
                        + self.graphics.kitty_virtual_placements.len();
                    self.graphics
                        .kitty_placements
                        .retain(|k, _| k.0 < range_start || k.0 > range_end);
                    self.graphics
                        .kitty_virtual_placements
                        .retain(|k, _| k.0 < range_start || k.0 > range_end);
                    overlay_changed = self.graphics.kitty_placements.len()
                        + self.graphics.kitty_virtual_placements.len()
                        != before;

                    if delete.delete_data {
                        self.graphics.delete_kitty_images(|id, _| {
                            *id >= range_start && *id <= range_end
                        });
                    }
                }
            }
            _ => {
                debug!(
                    "Kitty graphics delete mode '{}' not implemented",
                    delete.action as char
                );
            }
        }

        if overlay_changed {
            self.graphics.kitty_graphics_dirty = true;
            // Placement-only deletes produce no cell damage, and the
            // damage event is what drives a repaint; without this a
            // deleted image stays visible until unrelated output.
            self.mark_fully_damaged();
        }
        self.send_graphics_updates();
    }

    #[inline]
    fn kitty_graphics_response(&mut self, response: String) {
        // Send response back to the terminal
        self.reply(response);
    }

    #[inline]
    fn xtgettcap_response(&mut self, response: String) {
        self.reply(response);
    }

    #[inline]
    fn glyph_protocol_response(&mut self, response: String) {
        self.reply(response);
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    fn glyph_register(
        &mut self,
        cp: u32,
        payload: crate::ansi::glyph_protocol::GlyphPayload,
        width: u8,
        layout: rio_graphics::glyph_layout::GlyphLayout,
    ) -> Result<(), crate::ansi::glyph_protocol::RegisterError> {
        use crate::ansi::glyph_protocol::{
            in_registration_block, GlyphPayload, RegisterError,
        };
        use rio_graphics::glyph::glyf_decode;
        use rio_graphics::glyph::glyph_registry::{
            GlyphRegistry, RegisterRejection, StoredPayload, MAX_RETIRED,
        };

        // Block check first: callers that bypass the wire parser (direct
        // API, tests) still get the rejection without accidentally
        // allocating the registry on a doomed request.
        if !in_registration_block(cp) {
            return Err(RegisterError::OutOfNamespace);
        }

        // Translate a glyf_decode error into the protocol's defined
        // `reason=` codes.
        fn translate(err: glyf_decode::DecodeError) -> RegisterError {
            match err {
                glyf_decode::DecodeError::Composite => {
                    RegisterError::CompositeUnsupported
                }
                glyf_decode::DecodeError::Hinted => RegisterError::HintingUnsupported,
                glyf_decode::DecodeError::Malformed => RegisterError::MalformedPayload,
                glyf_decode::DecodeError::TooLarge => RegisterError::OutlineTooLarge,
            }
        }

        // §8.2: a container's outlines must sum to at most
        // MAX_DECODED_POINTS. Peeks each record header, no decoding.
        fn container_budget(glyphs: &[Vec<u8>]) -> Result<(), RegisterError> {
            let mut total = 0usize;
            for glyf in glyphs {
                total += glyf_decode::peek_point_count(glyf).map_err(translate)?;
                if total > glyf_decode::MAX_DECODED_POINTS {
                    return Err(RegisterError::OutlineTooLarge);
                }
            }
            Ok(())
        }

        // Validate the monochrome `glyf` payload at register time so a
        // bad outline produces a clear error response. For COLR
        // containers, structural validation stays render-time only:
        // re-decoding every carried outline (up to 1024 per
        // registration) on the hot register path costs more than it
        // saves, and the parser already catches the common-case
        // malformation. A structurally-broken COLR payload manifests
        // as tofu at first render rather than a register-time error;
        // that's the accepted trade-off. The one register-time check
        // containers do get is the §8.2 decoded-size budget, because
        // it exists precisely to stop hostile payloads from reaching
        // the decoder's allocations.
        let (stored, upm) = match payload {
            GlyphPayload::Glyf { glyf, upm } => {
                glyf_decode::decode(&glyf).map_err(translate)?;
                (StoredPayload::Glyf { glyf }, upm)
            }
            GlyphPayload::ColrV0 { container, upm } => {
                container_budget(&container.glyphs)?;
                (
                    StoredPayload::ColrV0 {
                        glyphs: container.glyphs,
                        colr: container.colr,
                        cpal: container.cpal,
                    },
                    upm,
                )
            }
            GlyphPayload::ColrV1 { container, upm } => {
                container_budget(&container.glyphs)?;
                (
                    StoredPayload::ColrV1 {
                        glyphs: container.glyphs,
                        colr: container.colr,
                        cpal: container.cpal,
                    },
                    upm,
                )
            }
            // Parsed and bounded by the wire parser. The viewBox is the
            // glyph's extent, so `upm` only has to be non-zero.
            GlyphPayload::Vector { glyph } => (StoredPayload::Vector { glyph }, 1000),
        };

        // Lazily allocate the registry — idle terminals that never see
        // Glyph Protocol traffic stay at `None` and pay nothing per
        // frame. The first allocation fires `GlyphProtocolInstalled`
        // so the frontend can wire the registry into the font library
        // exactly once per session.
        // §9: replaced registrations text still shows are bounded. Past
        // the bound, a registration that adds a glyph (anything but the
        // current one again) first finds out which are really still
        // shown, and if all of them are, is refused until text using
        // them is gone. Any new glyph counts, not only one that replaces
        // a shown one: it can be printed and then cleared, and `c` can't
        // be refused. The sweep costs one walk of the cells with extras,
        // like other requests that touch the scrollback (ED 3J), so it
        // isn't rate limited: a client that keeps asking after
        // `no_space` pays for it in time, and gets the space as soon as
        // it frees it.
        if self.glyph_registry.as_ref().is_some_and(|r| {
            r.retired_len() >= MAX_RETIRED
                && !r.is_current(cp, &stored, upm, width, &layout)
        }) {
            self.reclaim_glyphs();
            if self
                .glyph_registry
                .as_ref()
                .is_some_and(|r| r.retired_len() >= MAX_RETIRED)
            {
                return Err(RegisterError::NoSpace);
            }
        }
        let was_uninitialised = self.glyph_registry.is_none();
        let registry = self.glyph_registry.get_or_insert_with(GlyphRegistry::new);

        let result = match registry.register(cp, stored, upm, width, layout) {
            Ok(()) => Ok(()),
            Err(RegisterRejection::OutOfNamespace) => {
                // Unreachable given the block check above, but the
                // registry double-checks so the defence exists.
                Err(RegisterError::OutOfNamespace)
            }
        };

        if was_uninitialised && result.is_ok() {
            let registry = registry.clone();
            self.event_proxy.send_event(
                RioEvent::GlyphProtocolInstalled {
                    route_id: self.route_id,
                    registry,
                },
                self.window_id,
            );
            // The renderer only has the registry once the frontend handles
            // that event, and text printed in between draws as nothing
            // until its row repaints. Repaint once, here, so it can't
            // stay that way; later registrations change nothing on
            // screen and don't.
            self.mark_fully_damaged();
        }

        // No repaint: text already printed keeps the registration it was
        // printed with (§6.3), so registering changes nothing on screen.
        result
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    fn glyph_clear(&mut self, cp: Option<u32>) {
        // Nothing to clear if nothing was ever registered.
        let Some(registry) = self.glyph_registry.as_ref() else {
            return;
        };
        match cp {
            None => registry.clear_all(),
            Some(cp) => registry.clear_one(cp),
        }
        // No repaint: text already printed keeps the registration it was
        // printed with (§6.3); clearing only affects text printed after.
    }

    fn glyph_formats(&self) -> &'static [crate::ansi::glyph_protocol::GlyphFormat] {
        self.glyph_formats
    }

    fn glyph_grapheme_query_enabled(&self) -> bool {
        self.glyph_grapheme_query
    }

    fn glyph_query_grapheme(&mut self, cps: Vec<char>) {
        // The cell layout is the terminal's half of the answer: the
        // frontend can't see the mode, and a cluster split across
        // cells is never drawn as one unit however the font shapes it.
        let one_cell =
            grapheme_fits_one_cell(&cps, self.mode.contains(Mode::GRAPHEME_CLUSTER));
        // The font half only the frontend has, so it is answered like
        // `glyph_query` and fences the replies behind it.
        self.ui_query_sent();
        self.event_proxy.send_event(
            RioEvent::GlyphProtocolGraphemeQuery {
                route_id: self.route_id,
                cps,
                one_cell,
            },
            self.window_id,
        );
    }

    fn glyph_query(&mut self, cp: u32) {
        // Defer to the frontend: only it has access to both the per-
        // route registry and the FontLibrary, so only it can compute
        // the System / Glossary / Both bits accurately. The frontend
        // formats the reply and answers it like the other queries only
        // it can answer, so the replies behind it keep their place.
        self.ui_query_sent();
        self.event_proxy.send_event(
            RioEvent::GlyphProtocolQuery {
                route_id: self.route_id,
                cp,
            },
            self.window_id,
        );
    }

    #[inline]
    fn kitty_chunking_state_mut(
        &mut self,
    ) -> Option<&mut crate::ansi::kitty_graphics_protocol::KittyGraphicsState> {
        Some(&mut self.graphics.kitty_chunking_state)
    }
}

pub struct CrosswordsSize {
    pub columns: usize,
    pub screen_lines: usize,
    pub width: u32,
    pub height: u32,
    pub square_width: u32,
    pub square_height: u32,
}

impl CrosswordsSize {
    pub fn new(columns: usize, screen_lines: usize) -> Self {
        Self {
            columns,
            screen_lines,
            width: 0,
            height: 0,
            square_width: 0,
            square_height: 0,
        }
    }

    pub fn new_with_dimensions(
        columns: usize,
        screen_lines: usize,
        width: u32,
        height: u32,
        square_width: u32,
        square_height: u32,
    ) -> Self {
        Self {
            columns,
            screen_lines,
            width,
            height,
            square_width,
            square_height,
        }
    }
}

impl Dimensions for CrosswordsSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }

    fn square_width(&self) -> f32 {
        self.square_width as f32
    }

    fn square_height(&self) -> f32 {
        self.square_height as f32
    }
}

impl<T: EventListener> Dimensions for Crosswords<T> {
    #[inline]
    fn columns(&self) -> usize {
        self.grid.columns()
    }

    #[inline]
    fn screen_lines(&self) -> usize {
        self.grid.screen_lines()
    }

    #[inline]
    fn total_lines(&self) -> usize {
        self.grid.total_lines()
    }

    fn square_width(&self) -> f32 {
        self.graphics.cell_width
    }

    fn square_height(&self) -> f32 {
        self.graphics.cell_height
    }
}

// Additional Crosswords methods (not part of Handler trait)
impl<U: EventListener> Crosswords<U> {
    /// Place a kitty image as an overlay (not in grid cells).
    /// Used for a=T (transmit+display) and a=p (place stored image).
    fn place_kitty_overlay(
        &mut self,
        image_id: u32,
        placement: &crate::ansi::kitty_graphics_protocol::PlacementRequest,
    ) {
        let (image_width, image_height, transmit_time) =
            match self.graphics.get_kitty_image(image_id) {
                Some(s) => (s.data.width, s.data.height, s.transmission_time),
                None => {
                    warn!("place_kitty_overlay: image {} not found", image_id);
                    return;
                }
            };
        if image_width == 0 || image_height == 0 {
            return;
        }

        let cell_width = self.graphics.cell_width.round() as usize;
        let cell_height = self.graphics.cell_height.round() as usize;

        if cell_width == 0 || cell_height == 0 {
            return;
        }

        // Resolve the source rectangle (kitty `x=`/`y=`/`w=`/`h=`)
        // against the image. The crop is what gets displayed; it
        // never affects where the placement lands. Both crop and
        // display size are re-resolved at render time, so these
        // values only drive the grid footprint (spans and cursor
        // movement). A crop fully outside the image still stores the
        // placement — it renders nothing and occupies no cells, and
        // can become visible after a retransmission with larger
        // dimensions.
        let (display_w, display_h) = match crate::ansi::graphics::resolve_source_rect(
            placement.x,
            placement.y,
            placement.width,
            placement.height,
            image_width,
            image_height,
        ) {
            Some((_, _, source_width, source_height)) => {
                crate::ansi::graphics::kitty_display_size(
                    source_width,
                    source_height,
                    placement.columns,
                    placement.rows,
                    cell_width,
                    cell_height,
                )
            }
            None => (0, 0),
        };

        if display_w > MAX_GRAPHIC_DIMENSIONS[0] || display_h > MAX_GRAPHIC_DIMENSIONS[1]
        {
            return;
        }

        // Memory is managed in store_kitty_image (eviction happens there)

        // Per the kitty spec a placement always renders at the cursor
        // position; `x=`/`y=` select the source rectangle within the
        // image, never the destination cell.
        let dest_col = self.grid.cursor.pos.col.0;
        let cursor_row = self.grid.cursor.pos.row.0;
        // Absolute row in the stable space: lines ever evicted off the
        // ring + current history + screen-relative row. Stays glued to
        // content even after scrollback saturates.
        let dest_row = self.grid.lines_evicted() as i64
            + self.history_size() as i64
            + cursor_row as i64;

        // kitty spec the `X=`/`Y=` sub-cell offset must be smaller
        // than the cell size. The stored value stays raw (a later cell
        // size change re-clamps at read time without losing the
        // original); these clamped copies only drive span derivation.
        let cell_x_offset = (placement.cell_x_offset as usize).min(cell_width - 1);
        let cell_y_offset = (placement.cell_y_offset as usize).min(cell_height - 1);

        // Compute cell-based size.
        //
        // the trick is the sub-cell offset shifts the image
        // within its first cell, so it can spill into one extra
        // row/column. Include it so cursor movement and row occupation
        // cover the full image. An invisible placement (degenerate
        // crop) occupies no cells at all.
        let (columns, rows) = if display_w == 0 || display_h == 0 {
            (0, 0)
        } else {
            let columns = if placement.columns > 0 {
                placement.columns
            } else {
                (display_w + cell_x_offset).div_ceil(cell_width) as u32
            };
            let rows = if placement.rows > 0 {
                placement.rows
            } else {
                (display_h + cell_y_offset).div_ceil(cell_height) as u32
            };
            (columns, rows)
        };

        // Create overlay placement.
        //
        // Per kitty spec, when the client doesn't supply `p=` (or sends
        // p=0) the terminal must allocate a unique internal placement_id
        // so multiple placements of the same image don't collide. Without
        // this, two `kitten icat` invocations referencing the same
        // image_id would both store at key (image_id, 0) and only the
        // last one would survive.
        let placement_id = if placement.placement_id == 0 {
            self.graphics.allocate_internal_placement_id()
        } else {
            placement.placement_id
        };
        let kitty_placement = KittyPlacement {
            image_id,
            placement_id,
            source_x: placement.x,
            source_y: placement.y,
            source_width: placement.width,
            source_height: placement.height,
            dest_col,
            dest_row,
            columns,
            rows,
            requested_columns: placement.columns,
            requested_rows: placement.rows,
            pixel_width: display_w as u32,
            pixel_height: display_h as u32,
            cell_x_offset: placement.cell_x_offset,
            cell_y_offset: placement.cell_y_offset,
            z_index: placement.z_index,
            transmit_time,
        };

        self.graphics
            .kitty_placements
            .insert((image_id, placement_id), kitty_placement);
        self.graphics.kitty_graphics_dirty = true;

        self.graphics.queue_kitty_upload(image_id);
        self.send_graphics_updates();

        // Handle cursor movement per kitty spec
        match placement.cursor_movement {
            0 => {
                // C=0: Move cursor to after the image
                self.advance_cursor_past_placement(dest_col, columns, rows);
            }
            1 => {
                // C=1: Don't move cursor
            }
            _ => {
                // Default: treat as C=0
                self.advance_cursor_past_placement(dest_col, columns, rows);
            }
        }
    }

    /// Refresh the grid footprint of every live placement of an image
    /// after its pixel data changed dimensions.
    pub fn refresh_placements_for_image(
        &mut self,
        image_id: u32,
        image_width: usize,
        image_height: usize,
    ) {
        let cell_w = self.graphics.cell_width.round() as usize;
        let cell_h = self.graphics.cell_height.round() as usize;
        for ((id, _), p) in self.graphics.kitty_placements.iter_mut() {
            if *id == image_id {
                p.rescale(image_width, image_height, cell_w, cell_h);
            }
        }
        // A virtual placement keeps its source rect; if the new pixels
        // no longer cover it, fall back to the whole image rather than
        // rendering nothing at the placeholder cells.
        for ((id, _), vp) in self.graphics.kitty_virtual_placements.iter_mut() {
            if *id == image_id
                && (vp.x as usize >= image_width || vp.y as usize >= image_height)
            {
                vp.x = 0;
                vp.y = 0;
                vp.width = 0;
                vp.height = 0;
            }
        }
    }

    /// Queue the stored pixels of `image_id` for the GPU unless the
    /// texture already holds them. Returns whether an upload was queued.
    fn ensure_kitty_upload(&mut self, image_id: u32) -> bool {
        if self.graphics.queue_kitty_upload(image_id) {
            self.graphics.kitty_graphics_dirty = true;
            self.send_graphics_updates();
            true
        } else {
            false
        }
    }

    /// Move the cursor past a placement (`C=0`): linefeed once per
    /// occupied row so the whole image scrolls into view, then land on
    /// the image's last row at the first column after it, clamped to
    /// the grid edge. An invisible placement (zero span) leaves the
    /// cursor untouched.
    fn advance_cursor_past_placement(
        &mut self,
        dest_col: usize,
        columns: u32,
        rows: u32,
    ) {
        if rows == 0 {
            return;
        }
        for _ in 0..rows {
            self.index();
        }
        if self.grid.cursor.pos.row.0 > 0 {
            self.grid.cursor.pos.row -= 1;
        }
        let col = (dest_col + columns as usize).min(self.grid.columns() - 1);
        self.grid.cursor.pos.col = Column(col);
        // Any cursor repositioning discards a pending wrap, otherwise
        // the next printed character wraps a row below the intended
        // caption position.
        self.grid.cursor.should_wrap = false;
    }

    /// Register a virtual placement (kitty graphics `a=p,U=1`).
    ///
    /// Per the spec, this command only declares metadata — it does NOT
    /// write any cells. The application (e.g. `kitten icat
    /// --unicode-placeholder`, see kitty's `kittens/icat/transmit.go:221`)
    /// emits the U+10EEEE placeholder cells itself as ordinary text right
    /// after this APC. The renderer scans visible cells for U+10EEEE,
    /// decodes the image_id from the foreground color and the row/col
    /// indices from the combining-mark diacritics (kitty_virtual::*), and
    /// looks up the metadata stored here to know which image to composite.
    fn place_virtual_graphic(
        &mut self,
        placement: crate::ansi::kitty_graphics_protocol::PlacementRequest,
    ) {
        use crate::ansi::graphics::VirtualPlacement;

        debug!(
            "Virtual placement: image_id={}, placement_id={}, columns={}, rows={}",
            placement.image_id, placement.placement_id, placement.columns, placement.rows
        );

        let vp = VirtualPlacement {
            image_id: placement.image_id,
            placement_id: placement.placement_id,
            columns: placement.columns,
            rows: placement.rows,
            x: placement.x,
            y: placement.y,
            width: placement.width,
            height: placement.height,
        };
        self.graphics
            .kitty_virtual_placements
            .insert((placement.image_id, placement.placement_id), vp);
        self.graphics.kitty_graphics_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crosswords::pos::{Column, Line, Pos, Side};
    use crate::crosswords::CrosswordsSize;
    use crate::event::VoidListener;

    /// Event-capturing listener for tests that assert on emitted
    /// `RioEvent`s. One definition; four tests used to carry
    /// byte-identical local copies.
    #[derive(Clone)]
    struct TestListener {
        events: std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>,
    }

    impl EventListener for TestListener {
        fn send_event(&self, event: RioEvent, _id: WindowId) {
            self.events.borrow_mut().push(event);
        }
    }

    fn make_crosswords() -> Crosswords<VoidListener> {
        let size = CrosswordsSize::new(4, 4);
        let window_id = crate::event::WindowId::from(0);
        Crosswords::new(size, CursorShape::Block, VoidListener {}, window_id, 0, 10)
    }

    /// A snapshot as a frontend takes it.
    fn snap<T: EventListener>(
        cw: &mut Crosswords<T>,
        damage: &crate::event::TerminalDamage,
        rows: &mut Vec<Row<Square>>,
        row_styles: &mut Vec<Vec<crate::crosswords::style::Style>>,
        extras: &mut rustc_hash::FxHashMap<u16, crate::crosswords::square::Extras>,
    ) {
        cw.snapshot_visible(damage, rows, row_styles, extras);
    }

    /// A 20x4 terminal on `route_id` that records the events it sends.
    #[allow(clippy::type_complexity)]
    fn make_crosswords_with_events(
        route_id: usize,
    ) -> (
        Crosswords<TestListener>,
        std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>,
    ) {
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let cw = Crosswords::new(
            CrosswordsSize::new(20, 4),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            crate::event::WindowId::from(0),
            route_id,
            10,
        );
        (cw, events)
    }

    /// The `(route_id, exit_status)` of every finished command reported.
    fn finished_commands(
        events: &std::cell::RefCell<Vec<RioEvent>>,
    ) -> Vec<(usize, Option<i32>)> {
        events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                RioEvent::CommandFinished {
                    route_id,
                    exit_status,
                    ..
                } => Some((*route_id, *exit_status)),
                _ => None,
            })
            .collect()
    }

    #[derive(Clone, Default)]
    struct ReplyRecorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl EventListener for ReplyRecorder {
        fn send_event(&self, event: RioEvent, _: crate::event::WindowId) {
            if let RioEvent::PtyWrite(_, text) = event {
                self.0.lock().unwrap().push(text);
            }
        }
    }

    #[test]
    fn focus_is_reported_only_while_the_program_asks() {
        let (mut cw, events) = make_crosswords_with_events(7);
        // Enable replies, as (route, focused) the host answers with.
        let replies = |events: &std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>| {
            events
                .borrow()
                .iter()
                .filter_map(|e| match e {
                    RioEvent::FocusReport(route, focused) => Some((*route, *focused)),
                    RioEvent::PtyWrite(..) => panic!("focus never rides PtyWrite"),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut parser = crate::performer::handler::Processor::default();

        // Without the mode, focus is tracked but nothing is owed.
        assert_eq!(cw.set_focus(true), None);
        assert_eq!(cw.set_focus(false), None);
        assert!(replies(&events).is_empty(), "{:?}", events.borrow());

        // Enabling the mode asks the host to reply with the current state
        // (unfocused); then a repeat of the enable is not news, a repeat
        // of the state says nothing, and a change hands the host the
        // report to write.
        parser.advance(&mut cw, b"\x1b[?1004h\x1b[?1004h");
        assert_eq!(replies(&events), vec![(7, false)]);
        assert_eq!(cw.focus_report(), "\x1b[O");
        assert_eq!(cw.set_focus(false), None);
        assert_eq!(cw.set_focus(true), Some("\x1b[I"));
        assert_eq!(cw.focus_report(), "\x1b[I");

        // Enabling again after a disable, while focused, says so.
        parser.advance(&mut cw, b"\x1b[?1004l\x1b[?1004h");
        assert_eq!(replies(&events), vec![(7, false), (7, true)]);

        parser.advance(&mut cw, b"\x1b[?1004l");
        assert_eq!(cw.set_focus(false), None);
    }

    #[test]
    fn osc_7501_is_silent_until_the_embedder_opts_in() {
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut cw = Crosswords::new(
            CrosswordsSize::new(4, 4),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();

        // No reply to the query, no report, and no lifecycle events.
        parser.advance(&mut cw, b"\x1b]7501;?\x07");
        parser.advance(&mut cw, b"\x1b]7501;state=working\x07");
        parser.advance(&mut cw, b"\x1b]133;A\x07\x1bc");

        assert!(
            !events.borrow().iter().any(|e| matches!(
                e,
                RioEvent::ProgramStatus(_) | RioEvent::PtyWrite(..)
            )),
            "{:?}",
            events.borrow()
        );
    }

    /// OSC 133 `C` then `D` reports one finished command with its
    /// status and how long it ran; a `D` with no `C` before it reports
    /// nothing, and a full reset in between does not lose the command.
    #[test]
    fn osc_133_command_finished_events() {
        let (mut cw, events) = make_crosswords_with_events(7);
        let mut parser = crate::performer::handler::Processor::default();

        parser.advance(&mut cw, b"\x1b]133;D;0\x07");
        assert!(
            finished_commands(&events).is_empty(),
            "D without C reports nothing"
        );

        parser.advance(&mut cw, b"\x1b]133;C\x07out\r\n\x1b]133;D;3\x07");
        assert_eq!(finished_commands(&events), vec![(7, Some(3))]);

        // Repeating `D` does not report the same command twice.
        parser.advance(&mut cw, b"\x1b]133;D;3\x07");
        assert_eq!(finished_commands(&events).len(), 1);

        // No status, and an option in its place, are both "none".
        parser.advance(&mut cw, b"\x1b]133;C\x07\x1b]133;D\x07");
        parser.advance(&mut cw, b"\x1b]133;C\x07\x1b]133;D;aid=1\x07");
        assert_eq!(
            finished_commands(&events),
            vec![(7, Some(3)), (7, None), (7, None)]
        );

        // A program that ends with a full reset is still reported.
        parser.advance(&mut cw, b"\x1b]133;C\x07\x1bc\x1b]133;D;0\x07");
        assert_eq!(finished_commands(&events).len(), 4);
        assert_eq!(finished_commands(&events)[3], (7, Some(0)));
    }

    /// A command still open at the next prompt: `N` terminates it and
    /// reports it with no status, and a later lone `D` is not taken
    /// for it. `A` leaves it open, so a prompt drawn by a program the
    /// command runs does not lose the command's own `D`.
    #[test]
    fn osc_133_new_prompt_closes_an_unfinished_command() {
        let (mut cw, events) = make_crosswords_with_events(0);
        let mut parser = crate::performer::handler::Processor::default();

        parser.advance(&mut cw, b"\x1b]133;C\x07\x1b]133;N\x07$ ");
        assert_eq!(finished_commands(&events), vec![(0, None)]);
        parser.advance(&mut cw, b"\x1b]133;D;1\x07");
        assert_eq!(finished_commands(&events).len(), 1);

        parser.advance(&mut cw, b"\x1b]133;C\x07\x1b]133;A\x07$ \x1b]133;D;130\x07");
        assert_eq!(finished_commands(&events)[1], (0, Some(130)));
        assert_eq!(finished_commands(&events).len(), 2);

        // `N` with nothing open is just a prompt.
        parser.advance(&mut cw, b"\x1b]133;N\x07$ ");
        assert_eq!(finished_commands(&events).len(), 2);
    }

    #[test]
    fn grapheme_one_cell_follows_mode_2027() {
        let family = [
            '\u{1F468}',
            '\u{200D}',
            '\u{1F469}',
            '\u{200D}',
            '\u{1F467}',
        ];
        let brazil = ['\u{1F1E7}', '\u{1F1F7}'];
        let thumbs_tone = ['\u{1F44D}', '\u{1F3FD}'];
        let e_acute = ['e', '\u{301}'];

        // Mode 2027 on: no-break sequences stay in one cell.
        assert!(grapheme_fits_one_cell(&family, true));
        assert!(grapheme_fits_one_cell(&brazil, true));
        assert!(grapheme_fits_one_cell(&thumbs_tone, true));
        assert!(grapheme_fits_one_cell(&e_acute, true));
        assert!(grapheme_fits_one_cell(&['\u{231A}', '\u{FE0E}'], true));
        // Two flags are two clusters; so are two letters.
        assert!(!grapheme_fits_one_cell(
            &['\u{1F1E7}', '\u{1F1F7}', '\u{1F1E7}', '\u{1F1F7}'],
            true
        ));
        assert!(!grapheme_fits_one_cell(&['a', 'b'], true));
        assert!(!grapheme_fits_one_cell(&['e', '\u{301}', 'x'], true));
        // A mark with no base, and nothing at all, have no cell.
        assert!(!grapheme_fits_one_cell(&['\u{301}'], true));
        assert!(!grapheme_fits_one_cell(&[], true));
        // An invalid selector is ignored, not a split.
        assert!(grapheme_fits_one_cell(&['a', '\u{FE0F}', '\u{301}'], true));
        // What `input` drops neither joins nor splits: a zero-width
        // codepoint after a break, and a control.
        assert!(grapheme_fits_one_cell(&['a', '\u{200B}'], true));
        assert!(grapheme_fits_one_cell(&['a', '\u{7}'], true));
        assert!(grapheme_fits_one_cell(&['a', '\u{7}'], false));

        // Legacy: only zero-width codepoints attach.
        assert!(!grapheme_fits_one_cell(&family, false));
        assert!(!grapheme_fits_one_cell(&brazil, false));
        assert!(grapheme_fits_one_cell(&e_acute, false));
        assert!(grapheme_fits_one_cell(&['\u{1F44D}', '\u{FE0F}'], false));
    }

    /// `grapheme_fits_one_cell` must agree with what `input` really
    /// does: print each sequence at the start of a fresh line and
    /// check whether the cursor moved past the first cell only.
    #[test]
    fn grapheme_one_cell_matches_input() {
        use crate::performer::handler::Handler;
        let cases: &[&[char]] = &[
            &[
                '\u{1F468}',
                '\u{200D}',
                '\u{1F469}',
                '\u{200D}',
                '\u{1F467}',
            ],
            &['\u{1F1E7}', '\u{1F1F7}'],
            &['\u{1F1E7}', '\u{1F1F7}', '\u{1F1E6}', '\u{1F1F7}'],
            &['\u{1F44D}', '\u{1F3FD}'],
            &['\u{1F44D}', '\u{FE0F}'],
            &['\u{231A}', '\u{FE0E}'],
            &['e', '\u{301}'],
            &['e', '\u{301}', 'x'],
            &['a', 'b'],
            &['a', '\u{FE0F}', '\u{301}'],
            &['a', '\u{200B}'],
            &['a', '\u{200D}', 'b'],
            &['\u{915}', '\u{94D}', '\u{937}'],
            &['\u{1100}', '\u{1161}', '\u{11A8}'],
        ];
        for clustering in [true, false] {
            for &cps in cases {
                let (mut cw, _) = make_crosswords_with_events(0);
                cw.set_grapheme_clustering(clustering);
                for &c in cps {
                    cw.input(c);
                }
                let first = cw.grid[Line(0)][Column(0)];
                let cell_cols = if first.wide() == Wide::Wide { 2 } else { 1 };
                let printed_one_cell = cw.grid.cursor.pos.col.0 == cell_cols;
                assert_eq!(
                    grapheme_fits_one_cell(cps, clustering),
                    printed_one_cell,
                    "{cps:?} clustering={clustering}"
                );
            }
        }
    }

    /// The `q`/`s` replies a session wrote back to its PTY.
    fn pty_writes(events: &std::cell::RefCell<Vec<RioEvent>>) -> Vec<String> {
        events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                RioEvent::PtyWrite(_, s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_25a1_followed_by_a_semicolon_is_glyph_protocol() {
        // As DEC structures control strings these are all `APC 2`;
        // only a command string starting `5a1;` is ours (§3.1), so the
        // others get no Glyph Protocol reply.
        let (mut cw, events) = make_crosswords_with_events(3);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1s\x1b\\");
        parser.advance(&mut cw, b"\x1b_25a1\x1b\\");
        parser.advance(&mut cw, b"\x1b_25a10;s\x1b\\");
        assert!(pty_writes(&events).is_empty());
        parser.advance(&mut cw, b"\x1b_25a1;s\x1b\\");
        assert_eq!(pty_writes(&events).len(), 1);
    }

    #[test]
    fn glyph_protocol_offers_only_the_formats_the_host_draws() {
        use crate::ansi::glyph_protocol::GlyphFormat;
        let (mut cw, events) = make_crosswords_with_events(3);
        cw.set_glyph_formats(&[GlyphFormat::Vg]);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;s\x1b\\");
        // No `fmt` is `glyf`, which this host doesn't draw.
        parser.advance(&mut cw, b"\x1b_25a1;r;cp=100000;AAAA\x1b\\");
        assert_eq!(
            pty_writes(&events),
            vec![
                "\x1b_25a1;s;fmt=vg\x1b\\".to_string(),
                "\x1b_25a1;r;cp=100000;status=1;reason=unsupported_format\x1b\\"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn glyph_protocol_is_off_for_a_host_that_draws_no_format() {
        // Nothing answers, so a client's `s` + DA1 probe finds no
        // support (§3.4), and nothing is registered or asked.
        let (mut cw, events) = make_crosswords_with_events(3);
        cw.set_glyph_formats(&[]);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;s\x1b\\");
        parser.advance(&mut cw, b"\x1b_25a1;q;cp=100000\x1b\\");
        parser.advance(
            &mut cw,
            b"\x1b_25a1;r;cp=100000;fmt=vg;vb=0 0 1 1;fill=nonzero,fg:M0 0h1v1z\x1b\\",
        );
        parser.advance(&mut cw, b"\x1b_25a1;c\x1b\\");
        assert!(events.borrow().is_empty(), "{:?}", events.borrow());
        #[cfg(feature = "graphics")]
        assert!(cw.glyph_registry.is_none());
    }

    #[test]
    fn grapheme_query_is_unsupported_until_the_host_opts_in() {
        let (mut cw, events) = make_crosswords_with_events(3);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;s\x1b\\");
        parser.advance(&mut cw, b"\x1b_25a1;q;grapheme=1f468,200d,1f469\x1b\\");
        assert_eq!(
            pty_writes(&events),
            vec![
                "\x1b_25a1;s;fmt=glyf,colrv0,colrv1,vg\x1b\\".to_string(),
                "\x1b_25a1;q;grapheme=1f468,200d,1f469;reason=unsupported\x1b\\"
                    .to_string(),
            ]
        );
        assert!(!events
            .borrow()
            .iter()
            .any(|e| matches!(e, RioEvent::GlyphProtocolGraphemeQuery { .. })));
    }

    #[test]
    fn grapheme_query_reaches_the_host_with_the_cell_layout() {
        let (mut cw, events) = make_crosswords_with_events(3);
        cw.set_glyph_grapheme_query(true);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;s\x1b\\");
        assert_eq!(
            pty_writes(&events),
            vec!["\x1b_25a1;s;fmt=glyf,colrv0,colrv1,vg;cap=grapheme\x1b\\".to_string()]
        );

        let family = b"\x1b_25a1;q;grapheme=1f468,200d,1f469\x1b\\";
        parser.advance(&mut cw, family);
        // Mode 2027 off: the ZWJ sequence would split across cells.
        parser.advance(&mut cw, b"\x1b[?2027l");
        parser.advance(&mut cw, family);

        let queries: Vec<(usize, Vec<char>, bool)> = events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                RioEvent::GlyphProtocolGraphemeQuery {
                    route_id,
                    cps,
                    one_cell,
                } => Some((*route_id, cps.clone(), *one_cell)),
                _ => None,
            })
            .collect();
        let cps = vec!['\u{1F468}', '\u{200D}', '\u{1F469}'];
        assert_eq!(queries, vec![(3, cps.clone(), true), (3, cps, false)]);
    }

    #[test]
    fn malformed_query_gets_a_reply() {
        let (mut cw, events) = make_crosswords_with_events(0);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;q\x1b\\");
        parser.advance(&mut cw, b"\x1b_25a1;q;cp=zz\x1b\\");
        assert_eq!(
            pty_writes(&events),
            vec!["\x1b_25a1;q;reason=malformed_query\x1b\\".to_string(); 2]
        );
    }

    #[test]
    fn frame_callback_recovery_rechecks_pending_and_sync() {
        for case in ["idle", "late", "cancel", "sync", "snapshot"] {
            let (mut cw, events) = make_crosswords_with_events(7);
            let mut parser = crate::performer::handler::Processor::default();
            cw.set_frame_callbacks_enabled(true);
            let t = crate::time::Instant::now();
            let ms = crate::time::Duration::from_millis;
            parser.advance(&mut cw, b"\x1b]8635;frame;request;1\x07");
            let first = cw.schedule_event_frame_callback(t, 16000, None).unwrap();
            let recovery = cw.dispatch_event_frame_callback(first).unwrap();
            assert_eq!(recovery, t + ms(29));
            if case != "idle" {
                parser.advance(&mut cw, b"\x1b]8635;frame;request;2\x07");
                assert!(cw.frame_needs_snapshot());
            }
            match case {
                "cancel" => parser.advance(&mut cw, b"\x1b]8635;frame;cancel\x07"),
                "sync" => parser.advance(&mut cw, b"\x1b[?2026h"),
                "snapshot" => {
                    assert!(
                        cw.schedule_event_frame_callback(t + ms(20), 16000, None)
                            .unwrap()
                            > recovery
                    );
                }
                _ => {}
            }
            let now = if case == "late" { t + ms(64) } else { recovery };
            assert!(cw.dispatch_event_frame_callback(now).is_none());
            assert_eq!(pty_writes(&events), ["\x1b]8635;frame;ready;1\x1b\\"]);
            assert_eq!(
                cw.frame_callback_pending(),
                matches!(case, "late" | "sync" | "snapshot")
            );
        }
    }

    #[test]
    fn frame_callback_deadlines_recheck_the_live_slot() {
        let (mut cw, events) = make_crosswords_with_events(7);
        let mut parser = crate::performer::handler::Processor::default();
        cw.set_frame_callbacks_enabled(true);
        parser.advance(
            &mut cw,
            b"\x1b]8635;frame;timing;?\x07\x1b]8635;frame;timed;1\x07",
        );
        assert!(!cw.frame_callback_pending());
        let request = b"\x1b]8635;frame;request;1\x07";
        let t = crate::time::Instant::now();
        parser.advance(&mut cw, request);
        let at = cw.schedule_frame_callback(t, 16000).unwrap();
        cw.dispatch_frame_callback(t);
        cw.frame_ready();
        assert!(pty_writes(&events).is_empty());
        parser.advance(&mut cw, b"\x1b]8635;frame;cancel\x07");
        cw.dispatch_frame_callback(at);
        parser.advance(&mut cw, request);
        let at = cw.schedule_frame_callback(t, 16000).unwrap();
        parser.advance(&mut cw, b"\x1b]8635;frame;request;2\x07");
        cw.dispatch_frame_callback(at);
        assert!(pty_writes(&events).is_empty());
        let at = cw.schedule_frame_callback(at, 16000).unwrap();
        parser.advance(&mut cw, b"\x1b[?2026h");
        cw.dispatch_frame_callback(at);
        assert!(cw.frame_needs_snapshot());
        parser.advance(&mut cw, b"\x1b[?2026l");
        cw.schedule_frame_callback(at, 0);
        cw.dispatch_frame_callback(at);
        assert_eq!(pty_writes(&events), ["\x1b]8635;frame;ready;2\x1b\\"]);
    }

    #[test]
    fn frame_callback_is_negotiated_coalesced_and_held() {
        let (mut cw, events) = make_crosswords_with_events(7);
        let mut parser = crate::performer::handler::Processor::default();
        let probe = b"\x1b]8635;frame;?\x1b\\";
        let request = b"\x1b]8635;frame;request;1\x07";
        parser.advance(&mut cw, probe);
        parser.advance(&mut cw, request);
        assert!(!cw.frame_callback_pending());
        assert!(pty_writes(&events).is_empty());

        cw.set_frame_callbacks_enabled(true);
        parser.advance(&mut cw, b"\x1b[?2026h");
        parser.advance(&mut cw, probe);
        parser.advance(&mut cw, request);
        for byte in b"\x1b]8635;frame;request;4294967295\x1b\\" {
            parser.advance(&mut cw, std::slice::from_ref(byte));
        }
        let support = "\x1b]8635;frame;v1\x1b\\";
        cw.frame_ready();
        assert_eq!(pty_writes(&events), [support]);
        assert!(cw.frame_callback_pending());
        parser.advance(&mut cw, b"\x1b[?2026l");
        assert_eq!(pty_writes(&events), [support]);
        cw.frame_ready();
        cw.frame_ready();
        assert_eq!(
            pty_writes(&events),
            [support, "\x1b]8635;frame;ready;4294967295\x1b\\"]
        );
        assert!(!cw.frame_callback_pending());
    }

    #[test]
    fn frame_callback_rejects_bad_tokens_and_clears_on_exit() {
        let (mut cw, events) = make_crosswords_with_events(7);
        let mut parser = crate::performer::handler::Processor::default();
        cw.set_frame_callbacks_enabled(true);
        for id in [
            "",
            "0",
            "01",
            "+1",
            "-1",
            "4294967296",
            "1;2",
            "3a",
            "12345678901",
        ] {
            parser.advance(
                &mut cw,
                format!("\x1b]8635;frame;request;{id}\x07").as_bytes(),
            );
            assert!(!cw.frame_callback_pending(), "{id}");
        }
        for cancel in [
            "\x1b]8635;frame;cancel\x07",
            "\x1bc",
            "\x1b[?1049h",
            "\x1b[?1049l",
        ] {
            parser.advance(&mut cw, b"\x1b]8635;frame;request;42\x07");
            assert!(cw.frame_callback_pending());
            parser.advance(&mut cw, cancel.as_bytes());
            assert!(!cw.frame_callback_pending());
            cw.frame_ready();
        }
        assert!(pty_writes(&events).is_empty());
    }

    #[test]
    fn osc_7501_program_status_events() {
        use crate::event::{BlockedKind, ProgramState, ProgramStatusEvent};

        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut cw = Crosswords::new(
            CrosswordsSize::new(4, 4),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.set_program_status_enabled(true);
        let mut parser = crate::performer::handler::Processor::default();

        // Query (BEL-terminated), a report (ST-terminated), a rejected
        // report, a new prompt, and a full reset.
        // Before any report, prompts and resets are silent.
        parser.advance(&mut cw, b"\x1b]133;A\x07\x1bc");
        parser.advance(&mut cw, b"\x1b]7501;?\x07");
        parser.advance(
            &mut cw,
            b"\x1b]7501;state=blocked:kind=question:app=claude-code\x1b\\",
        );
        // Repeats are delivered: only the embedder knows its records.
        parser.advance(
            &mut cw,
            b"\x1b]7501;state=blocked:kind=question:app=claude-code\x07",
        );
        parser.advance(&mut cw, b"\x1b]7501;state=bogus\x07");
        // `Ax` is not a prompt mark; `A;aid=1` and `N` are.
        parser.advance(&mut cw, b"\x1b]133;Ax\x07");
        parser.advance(&mut cw, b"\x1b]133;A;aid=1\x07");
        parser.advance(&mut cw, b"\x1b]133;N\x07");
        parser.advance(&mut cw, b"\x1bc");
        // The reset clears the flag: the next prompt is silent again.
        parser.advance(&mut cw, b"\x1b]133;A\x07");

        let seen: Vec<RioEvent> = events
            .borrow_mut()
            .drain(..)
            .filter(|e| matches!(e, RioEvent::ProgramStatus(_) | RioEvent::PtyWrite(..)))
            .collect();
        assert_eq!(seen.len(), 6, "{seen:?}");
        assert!(matches!(
            &seen[0],
            RioEvent::PtyWrite(_, t) if *t == format!(
                "\x1b]7501;{}\x07",
                crate::event::PROGRAM_STATUS_QUERY_REPLY
            )
        ));
        match &seen[1] {
            RioEvent::ProgramStatus(ProgramStatusEvent::Report(r)) => {
                assert_eq!(r.state, ProgramState::Blocked);
                assert_eq!(r.kind, Some(BlockedKind::Question));
                assert_eq!(r.app.as_deref(), Some("claude-code"));
            }
            other => panic!("expected a report, got {other:?}"),
        }
        let report = |e: &RioEvent| match e {
            RioEvent::ProgramStatus(ProgramStatusEvent::Report(r)) => Some(r.clone()),
            _ => None,
        };
        assert_eq!(report(&seen[2]), report(&seen[1]), "the repeat arrives");
        assert!(matches!(
            seen[3],
            RioEvent::ProgramStatus(ProgramStatusEvent::PromptStart)
        ));
        assert!(matches!(
            seen[4],
            RioEvent::ProgramStatus(ProgramStatusEvent::PromptStart)
        ));
        assert!(matches!(
            seen[5],
            RioEvent::ProgramStatus(ProgramStatusEvent::Reset)
        ));
    }

    #[test]
    fn decrqm_reports_sync_update_state() {
        let replies = ReplyRecorder::default();
        let mut cw = Crosswords::new(
            CrosswordsSize::new(4, 4),
            CursorShape::Block,
            replies.clone(),
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();

        parser.advance(&mut cw, b"\x1b[?2026$p");
        parser.advance(&mut cw, b"\x1b[?2026h\x1b[?2026$p");
        parser.advance(&mut cw, b"\x1b[?2026l\x1b[?2026$p");

        assert_eq!(
            *replies.0.lock().unwrap(),
            vec!["\x1b[?2026;2$y", "\x1b[?2026;1$y", "\x1b[?2026;2$y"]
        );
    }

    #[test]
    fn sync_update_deadline_is_armed_by_every_bsu() {
        let mut cw = make_crosswords();
        assert!(cw.sync_update_deadline().is_none());

        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        let deadline = cw.sync_update_deadline().expect("armed by BSU");
        assert!(deadline > crate::time::Instant::now() + SYNC_UPDATE_TIMEOUT / 2);

        let past = crate::time::Instant::now()
            .checked_sub(SYNC_UPDATE_TIMEOUT * 2)
            .unwrap();
        cw.sync_update_started = Some(past);
        assert!(cw.sync_update_deadline().unwrap() <= crate::time::Instant::now());

        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        assert!(
            cw.sync_update_deadline().unwrap() > crate::time::Instant::now(),
            "a BSU inside an active update re-arms the deadline"
        );

        cw.end_sync_update();
        assert!(cw.sync_update_deadline().is_none());
        assert!(!cw.synchronized_output());
    }

    #[test]
    fn sync_update_mode_tracks_bsu_esu_and_ends_on_resize_and_reset() {
        let mut cw = make_crosswords();
        assert!(!cw.synchronized_output());

        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        assert!(cw.synchronized_output());
        assert!(cw.sync_update_started.is_some());
        cw.unset_private_mode(NamedPrivateMode::SyncUpdate.into());
        assert!(!cw.synchronized_output());
        assert!(cw.sync_update_started.is_none());

        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        cw.resize(CrosswordsSize::new(4, 4));
        assert!(
            cw.synchronized_output(),
            "a resize that changes nothing does not end the update"
        );
        cw.resize(CrosswordsSize::new_with_dimensions(4, 4, 32, 64, 8, 16));
        assert!(
            !cw.synchronized_output(),
            "a cell size change ends the update"
        );
        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        cw.resize(CrosswordsSize::new(6, 4));
        assert!(!cw.synchronized_output(), "resize ends the update");
        assert!(cw.sync_update_started.is_none());

        cw.set_private_mode(NamedPrivateMode::SyncUpdate.into());
        cw.reset_state();
        assert!(!cw.synchronized_output(), "RIS ends the update");
        assert!(cw.sync_update_started.is_none());
    }

    /// A 5x5 terminal fed `input`; returns it with the cursor's row and
    /// column (screen rows, 0-based).
    fn cursor_after(input: &[u8]) -> (Crosswords<VoidListener>, (i32, usize)) {
        let size = CrosswordsSize::new(5, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw =
            Crosswords::new(size, CursorShape::Block, VoidListener {}, window_id, 0, 10);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, input);
        let pos = cw.grid.cursor.pos;
        (cw, (pos.row.0, pos.col.0))
    }

    // CUU/CUD/CNL/CPL against the scroll region, as xterm does it: the
    // move stops at a margin the cursor starts inside of, origin mode or
    // not.

    #[test]
    fn cuu_stops_at_the_top_margin_from_inside_the_region() {
        // Region rows 2-4 (1-based), cursor on row 3.
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[3;1HA\x1b[5A");
        assert_eq!(pos, (1, 1));
    }

    #[test]
    fn cuu_above_the_region_reaches_the_screen_top() {
        let (_, pos) = cursor_after(b"\x1b[3;5r\x1b[2;1H\x1b[10A");
        assert_eq!(pos, (0, 0));
    }

    #[test]
    fn cuu_below_the_region_stops_at_its_top_margin() {
        // xterm: at or below the top margin is enough.
        let (_, pos) = cursor_after(b"\x1b[2;3r\x1b[5;1H\x1b[10A");
        assert_eq!(pos, (1, 0));
    }

    #[test]
    fn cud_stops_at_the_bottom_margin_from_inside_the_region() {
        let (_, pos) = cursor_after(b"\x1b[1;3rA\x1b[10B");
        assert_eq!(pos, (2, 1));
    }

    #[test]
    fn cud_below_the_region_reaches_the_screen_bottom() {
        let (_, pos) = cursor_after(b"\x1b[1;3r\x1b[4;1H\x1b[10B");
        assert_eq!(pos, (4, 0));
    }

    #[test]
    fn cud_above_the_region_stops_at_its_bottom_margin() {
        let (_, pos) = cursor_after(b"\x1b[3;4r\x1b[1;1H\x1b[10B");
        assert_eq!(pos, (3, 0));
    }

    #[test]
    fn cuu_cud_without_a_region_clamp_to_the_screen() {
        assert_eq!(cursor_after(b"\x1b[3;3H\x1b[9A").1, (0, 2));
        assert_eq!(cursor_after(b"\x1b[3;3H\x1b[9B").1, (4, 2));
        assert_eq!(cursor_after(b"\x1b[3;3H\x1b[1A").1, (1, 2));
        assert_eq!(cursor_after(b"\x1b[3;3H\x1b[1B").1, (3, 2));
    }

    #[test]
    fn decom_homes_the_cursor() {
        // Set: to the region's top-left.
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[3;3H\x1b[?6h");
        assert_eq!(pos, (1, 0));
        // Reset: to the screen's.
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[2;3H\x1b[?6l");
        assert_eq!(pos, (0, 0));
    }

    #[test]
    fn cuu_cud_in_origin_mode_move_relative_to_the_cursor() {
        // Region rows 2-4; origin mode homes the cursor to row 2 (index
        // 1). One row down is index 2: the move is relative, so the
        // region's offset isn't added to it a second time.
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[B");
        assert_eq!(pos, (2, 0));
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[3;1H\x1b[A");
        assert_eq!(pos, (2, 0));
        // And neither leaves the region.
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[10B");
        assert_eq!(pos, (3, 0));
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[3;1H\x1b[10A");
        assert_eq!(pos, (1, 0));
    }

    #[test]
    fn cnl_cpl_clamp_like_cuu_cud_and_return_to_column_one() {
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[1;3H\x1b[E");
        assert_eq!(pos, (2, 0));
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[3;3H\x1b[10F");
        assert_eq!(pos, (1, 0));
        let (_, pos) = cursor_after(b"\x1b[2;4r\x1b[2;3H\x1b[10E");
        assert_eq!(pos, (3, 0));
    }

    #[test]
    fn cuu_cud_reset_the_pending_wrap() {
        for (input, row) in [
            (&b"\x1b[3;1HABCDE\x1b[A"[..], 1),
            (b"\x1b[3;1HABCDE\x1b[B", 3),
        ] {
            let (mut cw, pos) = cursor_after(input);
            assert_eq!(pos, (row, 4));
            assert!(!cw.grid.cursor.should_wrap);
            cw.input('X');
            assert_eq!(cw.grid[Line(row)][Column(4)].c(), 'X');
            assert_eq!(cw.grid.cursor.pos.row, Line(row));
        }
    }

    // LF, VT, FF, IND, NEL and RI drop a pending wrap, as in xterm; RI at
    // the top of the region scrolls instead and keeps it.

    #[test]
    fn line_feeds_and_ri_reset_the_pending_wrap() {
        for (input, pos) in [
            (&b"\x1b[3;1HABCDE\n"[..], (3, 4)),
            (b"\x1b[3;1HABCDE\x0b", (3, 4)),
            (b"\x1b[3;1HABCDE\x0c", (3, 4)),
            (b"\x1b[3;1HABCDE\x1bD", (3, 4)),
            (b"\x1b[3;1HABCDE\x1bE", (3, 0)),
            (b"\x1b[3;1HABCDE\x1bM", (1, 4)),
            // On the bottom row the line feed scrolls.
            (b"\x1b[5;1HABCDE\n", (4, 4)),
        ] {
            let (mut cw, at) = cursor_after(input);
            assert_eq!(at, pos, "{:?}", String::from_utf8_lossy(input));
            assert!(!cw.grid.cursor.should_wrap);
            cw.input('X');
            assert_eq!(cw.grid[Line(pos.0)][Column(pos.1)].c(), 'X');
            assert_eq!(cw.grid.cursor.pos.row, Line(pos.0));
        }
        // A line feed leaves the row it left alone: it doesn't wrap.
        let (cw, _) = cursor_after(b"\x1b[3;1HABCDE\nX");
        assert!(!cw.grid[Line(2)][Column(4)].wrapline());
    }

    #[test]
    fn lnm_makes_lf_vt_and_ff_return_the_carriage_but_not_ind() {
        for (input, pos) in [
            (&b"\x1b[20h\x1b[2;3H\n"[..], (2, 0)),
            (b"\x1b[20h\x1b[2;3H\x0b", (2, 0)),
            (b"\x1b[20h\x1b[2;3H\x0c", (2, 0)),
            (b"\x1b[20h\x1b[2;3H\x1bD", (2, 2)),
            (b"\x1b[20h\x1b[20l\x1b[2;3H\n", (2, 2)),
            // With a pending wrap too.
            (b"\x1b[20h\x1b[3;1HABCDE\n", (3, 0)),
        ] {
            let (_, at) = cursor_after(input);
            assert_eq!(at, pos, "{:?}", String::from_utf8_lossy(input));
        }
    }

    #[test]
    fn il_and_dl_return_to_column_one_and_drop_the_pending_wrap() {
        for input in [&b"\x1b[3;1HABCDE\x1b[L"[..], b"\x1b[3;1HABCDE\x1b[M"] {
            let (mut cw, pos) = cursor_after(input);
            assert_eq!(pos, (2, 0));
            assert!(!cw.grid.cursor.should_wrap);
            cw.input('X');
            assert_eq!(cw.grid[Line(2)][Column(0)].c(), 'X');
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(1)));
        }
        // From the middle of a row.
        let (cw, pos) = cursor_after(b"\x1b[2;4Hab\x1b[2L");
        assert_eq!(pos, (1, 0));
        assert_eq!(cw.grid[Line(3)][Column(3)].c(), 'a');
        let (_, pos) = cursor_after(b"\x1b[2;4H\x1b[M");
        assert_eq!(pos, (1, 0));
        // Outside the scroll region they do nothing, the cursor included.
        for input in [
            &b"\x1b[2;3r\x1b[5;1HABCDE\x1b[L"[..],
            b"\x1b[2;3r\x1b[5;1HABCDE\x1b[M",
        ] {
            let (cw, pos) = cursor_after(input);
            assert_eq!(pos, (4, 4));
            assert!(cw.grid.cursor.should_wrap);
            assert_eq!(cw.grid[Line(4)][Column(0)].c(), 'A');
        }
    }

    #[test]
    fn ri_at_the_top_of_the_region_scrolls_and_keeps_the_pending_wrap() {
        let (mut cw, pos) = cursor_after(b"\x1b[2;4r\x1b[2;1HABCDE\x1bM");
        assert_eq!(pos, (1, 4));
        assert!(cw.grid.cursor.should_wrap);
        assert_eq!(cw.grid[Line(2)][Column(0)].c(), 'A');
        cw.input('X');
        assert_eq!(cw.grid[Line(2)][Column(0)].c(), 'X');
    }

    #[test]
    fn a_line_feed_at_the_bottom_of_the_region_scrolls_and_drops_the_pending_wrap() {
        // Rows 2 and 3 (0-based 1 and 2) are the region; the cursor waits to
        // wrap on its last row.
        for (input, pos) in [
            (&b"\x1b[2;3r\x1b[3;1HABCDE\n"[..], (2, 4)),
            (b"\x1b[2;3r\x1b[3;1HABCDE\x1bD", (2, 4)),
            // LNM returns the carriage, IND still doesn't.
            (b"\x1b[20h\x1b[2;3r\x1b[3;1HABCDE\n", (2, 0)),
            (b"\x1b[20h\x1b[2;3r\x1b[3;1HABCDE\x1bD", (2, 4)),
            // NEL always does.
            (b"\x1b[2;3r\x1b[3;1HABCDE\x1bE", (2, 0)),
        ] {
            let (mut cw, at) = cursor_after(input);
            assert_eq!(at, pos, "{:?}", String::from_utf8_lossy(input));
            assert!(!cw.grid.cursor.should_wrap);
            // The region scrolled once: its first row went, ABCDE is above.
            assert_eq!(cw.grid[Line(1)][Column(0)].c(), 'A');
            cw.input('X');
            assert_eq!(cw.grid[Line(pos.0)][Column(pos.1)].c(), 'X');
            assert_eq!(cw.grid.cursor.pos.row, Line(pos.0));
        }
    }

    #[test]
    fn a_line_feed_outside_the_region_moves_down_and_drops_the_pending_wrap() {
        // Below the region: down one row, no scrolling.
        let (cw, pos) = cursor_after(b"\x1b[1;2r\x1b[3;1HABCDE\n");
        assert_eq!(pos, (3, 4));
        assert!(!cw.grid.cursor.should_wrap);
        // On the bottom row of the screen, below the region: stays, and the
        // pending wrap is dropped (the next character overwrites the last
        // column).
        let (mut cw, pos) = cursor_after(b"\x1b[1;2r\x1b[5;1HABCDE\n");
        assert_eq!(pos, (4, 4));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(4)][Column(4)].c(), 'X');
        assert_eq!(cw.grid[Line(4)][Column(0)].c(), 'A');
    }

    #[test]
    fn ri_above_the_region_moves_up_and_drops_the_pending_wrap() {
        let (cw, pos) = cursor_after(b"\x1b[3;4r\x1b[2;1HABCDE\x1bM");
        assert_eq!(pos, (0, 4));
        assert!(!cw.grid.cursor.should_wrap);
        // On the first screen row, above the region: nothing to move to.
        let (mut cw, pos) = cursor_after(b"\x1b[3;4r\x1b[1;1HABCDE\x1bM");
        assert_eq!(pos, (0, 4));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(0)][Column(4)].c(), 'X');
    }

    #[test]
    fn a_line_feed_with_wraparound_off_has_no_pending_wrap_to_drop() {
        let (mut cw, pos) = cursor_after(b"\x1b[?7l\x1b[3;1HABCDEFG\n");
        assert_eq!(pos, (3, 4));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(3)][Column(4)].c(), 'X');
        assert!(!cw.grid[Line(2)][Column(4)].wrapline());
    }

    #[test]
    fn a_line_feed_on_the_alt_screen_drops_the_pending_wrap_too() {
        let (mut cw, pos) = cursor_after(b"\x1b[?1049h\x1b[3;1HABCDE\n");
        assert_eq!(pos, (3, 4));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(3)][Column(4)].c(), 'X');
    }

    #[test]
    fn il_and_dl_with_a_zero_or_huge_count() {
        // An explicit 0 counts as 1, as in xterm.
        let (cw, pos) = cursor_after(b"\x1b[2;4Hab\x1b[0L");
        assert_eq!(pos, (1, 0));
        assert_eq!(cw.grid[Line(2)][Column(3)].c(), 'a');
        let (_, pos) = cursor_after(b"\x1b[2;4H\x1b[0M");
        assert_eq!(pos, (1, 0));
        // More lines than the region has blanks what's left and still
        // returns to column one.
        let (cw, pos) = cursor_after(b"\x1b[1;1HAB\x1b[3;3H\x1b[99L");
        assert_eq!(pos, (2, 0));
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), 'A');
        assert!(cw.grid[Line(2)][Column(2)].is_default());
        let (cw, pos) = cursor_after(b"\x1b[1;1HAB\x1b[3;3H\x1b[99M");
        assert_eq!(pos, (2, 0));
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), 'A');
    }

    #[test]
    fn il_and_dl_inside_a_narrow_region_drop_the_pending_wrap() {
        let (mut cw, pos) = cursor_after(b"\x1b[2;4r\x1b[3;1HABCDE\x1b[L");
        assert_eq!(pos, (2, 0));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(2)][Column(0)].c(), 'X');
        // The row below got what was on the cursor's row.
        assert_eq!(cw.grid[Line(3)][Column(0)].c(), 'A');
    }

    #[test]
    fn the_writers_copy_of_lnm_follows_the_mode() {
        let flag = |input: &[u8]| {
            let (cw, _) = cursor_after(input);
            let seen = cw
                .linefeed_mode_flag()
                .load(std::sync::atomic::Ordering::Relaxed);
            // Always what the mode says.
            assert_eq!(seen, cw.mode.contains(Mode::LINE_FEED_NEW_LINE));
            seen
        };
        assert!(!flag(b""));
        assert!(flag(b"\x1b[20h"));
        assert!(!flag(b"\x1b[20h\x1b[20l"));
        // RIS, and a reset of other modes, are what they are.
        assert!(!flag(b"\x1b[20h\x1bc"));
        assert!(flag(b"\x1b[20h\x1b[4h\x1b[4l"));
        assert!(flag(b"\x1b[20h\x1b[?1049h\x1b[?1049l"));
    }

    #[test]
    fn text_wrapping_off_the_bottom_row_still_scrolls_once() {
        let (cw, pos) = cursor_after(b"\x1b[5;1HABCDEFGH");
        assert_eq!(pos, (4, 3));
        assert_eq!(cw.grid[Line(3)][Column(0)].c(), 'A');
        assert!(cw.grid[Line(3)][Column(4)].wrapline());
        assert_eq!(cw.grid[Line(4)][Column(0)].c(), 'F');
    }

    // DECSC saves origin mode with the cursor and DECRC restores it, as in
    // xterm and kitty.

    #[test]
    fn decrc_restores_origin_mode() {
        let (cw, _) = cursor_after(b"\x1b[?6h\x1b7\x1b[?6l\x1b8");
        assert!(cw.mode().contains(Mode::ORIGIN));
        let (cw, _) = cursor_after(b"\x1b7\x1b[?6h\x1b8");
        assert!(!cw.mode().contains(Mode::ORIGIN));
    }

    #[test]
    fn decrc_without_a_save_turns_origin_mode_off() {
        let (cw, pos) = cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[2;2H\x1b8");
        assert!(!cw.mode().contains(Mode::ORIGIN));
        assert_eq!(pos, (0, 0));
    }

    #[test]
    fn decrc_reads_the_restored_position_as_saved() {
        // Saved at the top-left in origin mode with no region; a region
        // set afterwards doesn't move where restoring puts the cursor,
        // and the next CUP is in the region's rows.
        let (mut cw, pos) = cursor_after(b"\x1b[?6h\x1b7\x1b[2;4r\x1b8");
        assert_eq!(pos, (0, 0));
        cw.input('X');
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), 'X');
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[1;1H");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(0)));
    }

    #[test]
    fn each_screen_saves_its_own_origin_mode() {
        // Entering the alt screen saves the primary's cursor, origin mode
        // included; leaving restores it, whatever the program did.
        let (cw, _) = cursor_after(b"\x1b[?1049h\x1b[?6h\x1b[?1049l");
        assert!(!cw.mode().contains(Mode::ORIGIN));
        let (cw, pos) =
            cursor_after(b"\x1b[2;4r\x1b[?6h\x1b[2;2H\x1b[?1049h\x1b[?6l\x1b[?1049l");
        assert!(cw.mode().contains(Mode::ORIGIN));
        assert_eq!(pos, (2, 1));
        // The alt screen's DECSC doesn't touch the primary's.
        let (cw, _) =
            cursor_after(b"\x1b[?6h\x1b7\x1b[?1049h\x1b[?6l\x1b7\x1b[?1049l\x1b8");
        assert!(cw.mode().contains(Mode::ORIGIN));
    }

    #[test]
    fn reset_forgets_the_saved_origin_mode() {
        let (cw, _) = cursor_after(b"\x1b[?6h\x1b7\x1bc\x1b8");
        assert!(!cw.mode().contains(Mode::ORIGIN));
    }

    // Each screen has its own kitty keyboard flags stack (as in kitty);
    // what `mode()` reports must follow the active one.

    #[test]
    fn alt_screen_switch_follows_its_own_kitty_flags() {
        let size = CrosswordsSize::new(5, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw =
            Crosswords::new(size, CursorShape::Block, VoidListener {}, window_id, 0, 10);
        let mut parser = crate::performer::handler::Processor::default();
        let kitty = |cw: &Crosswords<VoidListener>| {
            (cw.mode() & Mode::KITTY_KEYBOARD_PROTOCOL).bits()
        };

        // Primary: disambiguate.
        parser.advance(&mut cw, b"\x1b[>1u");
        assert_eq!(kitty(&cw), Mode::DISAMBIGUATE_ESC_CODES.bits());

        // The alt screen starts with no flags.
        parser.advance(&mut cw, b"\x1b[?1049h");
        assert_eq!(kitty(&cw), 0);
        assert_eq!(cw.keyboard_mode(), KeyboardModes::NO_MODE);

        // Alt: disambiguate + event types.
        parser.advance(&mut cw, b"\x1b[>3u");
        assert_eq!(
            kitty(&cw),
            (Mode::DISAMBIGUATE_ESC_CODES | Mode::REPORT_EVENT_TYPES).bits()
        );

        // Back on the primary: its flags, not the alt screen's.
        parser.advance(&mut cw, b"\x1b[?1049l");
        assert_eq!(kitty(&cw), Mode::DISAMBIGUATE_ESC_CODES.bits());
        assert_eq!(cw.keyboard_mode(), KeyboardModes::DISAMBIGUATE_ESC_CODES);

        // And the alt screen kept its own.
        parser.advance(&mut cw, b"\x1b[?1049h");
        assert_eq!(
            kitty(&cw),
            (Mode::DISAMBIGUATE_ESC_CODES | Mode::REPORT_EVENT_TYPES).bits()
        );
    }

    #[test]
    fn swap_alt_reinterns_cursor_style_into_alt_table() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();

        // Pad the primary table so the carried style's id differs from
        // what a fresh alt-table intern will assign; a foreign id would
        // then resolve to the default fallback instead of the carried
        // style.
        for r in 1..4 {
            cw.terminal_attribute(Attr::Background(AnsiColor::Spec(ColorRgb {
                r,
                g: 0,
                b: 0,
            })));
            cw.input('x');
        }
        let red = AnsiColor::Spec(ColorRgb {
            r: 200,
            g: 10,
            b: 10,
        });
        cw.terminal_attribute(Attr::Background(red));
        cw.input('x');

        cw.swap_alt();

        // The alt cursor template must resolve, in the ALT table, to the
        // style value carried over from the primary screen.
        let style = cw.grid.style_of(&cw.grid.cursor.template);
        assert_eq!(style.bg, red);
        // And the cleared alt cells were stamped with a local id too.
        let sq = cw.grid[Line(0)][Column(0)];
        assert_eq!(cw.grid.style_of(&sq).bg, red);
    }

    // A full snapshot used to clone every visible row into a fresh Vec,
    // one allocation per row per frame while output scrolls. The rows
    // already held by the snapshot keep their buffers across it.
    #[test]
    fn full_snapshot_reuses_the_row_buffers() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let lines = cw.grid.screen_lines();
        let mut rows = Vec::new();
        let mut row_styles = Vec::new();
        let mut extras = rustc_hash::FxHashMap::default();
        for line in 0..lines {
            cw.input_str(&format!("{line}\r\n"));
        }
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        assert_eq!(rows.len(), lines);
        let buffers: Vec<*const Square> = rows.iter().map(|r| r.inner.as_ptr()).collect();
        let text = |rows: &Vec<Row<Square>>| -> Vec<char> {
            rows[0].inner.iter().map(|c| c.c()).collect()
        };
        let first = text(&rows);

        for line in lines..2 * lines {
            cw.input_str(&format!("{line}\r\n"));
        }
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        let after: Vec<*const Square> = rows.iter().map(|r| r.inner.as_ptr()).collect();
        assert_eq!(buffers, after, "a full snapshot reallocated its rows");
        assert!(rows.iter().all(|r| r.dirty()));
        // The reused buffers carry the new content, not the old.
        assert_ne!(text(&rows), first);
    }

    #[test]
    fn snapshot_resolves_styles_per_row() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        use crate::crosswords::style::Style;
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut rows = Vec::new();
        let mut row_styles = Vec::new();
        let mut extras = rustc_hash::FxHashMap::default();

        let red = AnsiColor::Spec(ColorRgb { r: 250, g: 0, b: 0 });
        cw.terminal_attribute(Attr::Background(red));
        cw.input('x');
        let damage = cw.peek_damage_event().unwrap();
        snap(&mut cw, &damage, &mut rows, &mut row_styles, &mut extras);
        cw.reset_damage();
        assert_eq!(row_styles.len(), rows.len());
        assert_eq!(row_styles[0][0].bg, red);
        assert_eq!(row_styles[0][1].bg, Style::default().bg);

        // Rows copied on earlier frames hold resolved values, so table
        // mutations between frames cannot retint them: only the row the
        // new style landed on changes.
        let blue = AnsiColor::Spec(ColorRgb { r: 0, g: 0, b: 250 });
        cw.goto(Line(1), Column(0));
        cw.terminal_attribute(Attr::Background(blue));
        cw.input('z');
        let damage = cw.peek_damage_event().unwrap();
        snap(&mut cw, &damage, &mut rows, &mut row_styles, &mut extras);
        cw.reset_damage();
        assert_eq!(row_styles[0][0].bg, red);
        assert_eq!(row_styles[1][0].bg, blue);

        // An instance switch arrives as Full damage and re-resolves
        // everything against the newly active grid's table.
        cw.swap_alt();
        let damage = cw.peek_damage_event().unwrap();
        assert!(matches!(damage, TerminalDamage::Full));
        snap(&mut cw, &damage, &mut rows, &mut row_styles, &mut extras);
        cw.reset_damage();
        // The alt screen was cleared with the carried blue bg template.
        assert_eq!(row_styles[0][0].bg, blue);
    }

    // The copy resolves the styles of the rows it copies into values,
    // so a frontend reads them as soon as the copy returns.
    #[test]
    fn snapshot_styles_are_resolved_by_the_copy() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        use crate::crosswords::style::Style;
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut rows = Vec::new();
        let mut row_styles = Vec::new();
        let mut extras = rustc_hash::FxHashMap::default();
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        let red = AnsiColor::Spec(ColorRgb { r: 250, g: 0, b: 0 });
        cw.terminal_attribute(Attr::Background(red));
        cw.input_str("xy");
        let damage = cw.peek_damage_event().unwrap();
        cw.snapshot_visible(&damage, &mut rows, &mut row_styles, &mut extras);
        assert_eq!(row_styles[0][0].bg, red);
        assert_eq!(row_styles[0][1].bg, red);
        assert_eq!(row_styles[0][2], Style::default());
    }

    // DECTCEM alone is a change the renderer has to see: the frame is
    // a partial one, and like a cursor move it copies no row, since no
    // row changed. Repeating the state it is already in is not news.
    #[test]
    fn hiding_or_showing_the_cursor_is_damage() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.input_str("ab");
        cw.goto(Line(2), Column(1));
        cw.reset_damage();
        for row in 0..cw.grid.screen_lines() {
            cw.grid.header_mut(Line(row as i32)).set_dirty(false);
        }
        let dirty = |cw: &Crosswords<VoidListener>| -> Vec<i32> {
            (0..cw.grid.screen_lines() as i32)
                .filter(|&row| cw.grid.header(Line(row)).dirty())
                .collect()
        };

        parser.advance(&mut cw, b"\x1b[?25l");
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
        assert!(dirty(&cw).is_empty(), "no row changed, none is copied");
        cw.reset_damage();

        parser.advance(&mut cw, b"\x1b[?25l");
        assert_eq!(cw.peek_damage_event(), None, "already hidden");

        parser.advance(&mut cw, b"\x1b[?25h");
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
        assert!(dirty(&cw).is_empty());
    }

    // DECSCUSR and the blinking mode are the same kind of change: alone
    // in a burst (fish's vi mode switching to a beam on insert) they are
    // a frame for the terminal that sent them, which a UI-side redraw of
    // the focused terminal would miss in a split. Repeating the current
    // style is not news.
    #[test]
    fn changing_the_cursor_style_is_damage() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.input_str("ab");
        cw.reset_damage();
        for row in 0..cw.grid.screen_lines() {
            cw.grid.header_mut(Line(row as i32)).set_dirty(false);
        }
        let dirty = |cw: &Crosswords<VoidListener>| -> bool {
            (0..cw.grid.screen_lines() as i32)
                .any(|row| cw.grid.header(Line(row)).dirty())
        };
        let mut style = |cw: &mut Crosswords<VoidListener>, seq: &[u8]| {
            parser.advance(cw, seq);
            let damage = cw.peek_damage_event();
            assert!(!dirty(cw), "no row changed, none is copied");
            cw.reset_damage();
            damage
        };

        // Steady beam, then the same again.
        assert_eq!(style(&mut cw, b"\x1b[6 q"), Some(TerminalDamage::Partial));
        assert_eq!(cw.cursor_shape, CursorShape::Beam);
        assert_eq!(style(&mut cw, b"\x1b[6 q"), None, "already a steady beam");
        // Blinking only.
        assert_eq!(style(&mut cw, b"\x1b[5 q"), Some(TerminalDamage::Partial));
        assert_eq!(style(&mut cw, b"\x1b[?12l"), Some(TerminalDamage::Partial));
        assert_eq!(style(&mut cw, b"\x1b[?12l"), None, "already steady");
        assert_eq!(style(&mut cw, b"\x1b[?12h"), Some(TerminalDamage::Partial));
        // Shape only, back to a block.
        assert_eq!(style(&mut cw, b"\x1b[1 q"), Some(TerminalDamage::Partial));
        assert_eq!(cw.cursor_shape, CursorShape::Block);
    }

    // `CSI 0 SP q` is the default style, blinking included: an editor
    // restoring it on exit gives back the configured
    // blink, not a steady cursor.
    #[test]
    fn the_default_cursor_style_includes_its_blink() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.set_default_cursor_style(CursorShape::Underline, Some(true));
        assert_eq!(
            (cw.cursor_shape, cw.blinking_cursor),
            (CursorShape::Underline, true)
        );
        parser.advance(&mut cw, b"\x1b[6 q");
        assert_eq!(
            (cw.cursor_shape, cw.blinking_cursor),
            (CursorShape::Beam, false)
        );
        parser.advance(&mut cw, b"\x1b[0 q");
        assert_eq!(
            (cw.cursor_shape, cw.blinking_cursor),
            (CursorShape::Underline, true)
        );
        // A reset goes back to the defaults too.
        parser.advance(&mut cw, b"\x1b[2 q\x1bc");
        assert_eq!(
            (cw.cursor_shape, cw.blinking_cursor),
            (CursorShape::Underline, true)
        );
    }

    // With no blink configured the cursor is steady, and programs may
    // make it blink: mode 12 is obeyed.
    #[test]
    fn unconfigured_blinking_is_steady_and_follows_mode_12() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.set_default_cursor_style(CursorShape::Block, None);
        assert!(!cw.blinking_cursor, "steady by default");
        parser.advance(&mut cw, b"\x1b[?12h");
        assert!(cw.blinking_cursor, "mode 12 is obeyed");
        parser.advance(&mut cw, b"\x1b[?12l");
        assert!(!cw.blinking_cursor);
        parser.advance(&mut cw, b"\x1b[1 q\x1b[0 q");
        assert!(!cw.blinking_cursor, "the default is steady");
    }

    // A configured blink is the default and mode 12 is ignored: mode 12
    // has no way back to the default. DECSCUSR, which has one, still applies.
    #[test]
    fn a_configured_blink_ignores_mode_12() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.set_default_cursor_style(CursorShape::Block, Some(false));
        assert!(!cw.blinking_cursor);
        cw.reset_damage();
        parser.advance(&mut cw, b"\x1b[?12h");
        assert!(!cw.blinking_cursor, "mode 12 is ignored");
        assert_eq!(cw.peek_damage_event(), None, "nothing changed");
        parser.advance(&mut cw, b"\x1b[1 q");
        assert!(cw.blinking_cursor, "DECSCUSR still applies");
        parser.advance(&mut cw, b"\x1b[0 q");
        assert!(!cw.blinking_cursor, "back to the configured steady cursor");

        cw.set_default_cursor_style(CursorShape::Block, Some(true));
        assert!(
            cw.blinking_cursor,
            "following the defaults, it takes the new one"
        );
        parser.advance(&mut cw, b"\x1b[?12l");
        assert!(cw.blinking_cursor, "mode 12 is ignored either way");
    }

    // A new default (a config reload) shows only while the cursor follows
    // the defaults: a program's chosen style stays until it
    // selects the default, which is then the new one.
    #[test]
    fn a_new_default_leaves_a_programs_cursor_alone() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[6 q");
        cw.reset_damage();
        cw.set_default_cursor_style(CursorShape::Underline, Some(false));
        assert_eq!(
            cw.cursor_shape,
            CursorShape::Beam,
            "the program's beam stays"
        );
        assert_eq!(cw.peek_damage_event(), None, "nothing on screen changed");
        parser.advance(&mut cw, b"\x1b[0 q");
        assert_eq!(cw.cursor_shape, CursorShape::Underline);
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
        cw.reset_damage();
        // Following the defaults again, the next one shows right away.
        cw.set_default_cursor_style(CursorShape::Block, Some(false));
        assert_eq!(cw.cursor_shape, CursorShape::Block);
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
    }

    // OSC 50 `CursorShape=` changes the shape like DECSCUSR, so it is
    // damage too.
    #[test]
    fn osc_50_cursor_shape_is_damage() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.reset_damage();
        parser.advance(&mut cw, b"\x1b]50;CursorShape=1\x07");
        assert_eq!(cw.cursor_shape, CursorShape::Beam);
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
        cw.reset_damage();
        parser.advance(&mut cw, b"\x1b]50;CursorShape=1\x07");
        assert_eq!(cw.peek_damage_event(), None, "already a beam");
    }

    // A cursor move is a frame, for the cursor itself, and copies no
    // row: the row it left and the row it is on did not change. A
    // renderer that breaks runs at the cursor rebuilds both from the
    // rows it already holds. Every way of moving the cursor behaves so.
    #[test]
    fn a_cursor_move_is_a_frame_that_copies_no_row() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        cw.input_str("ab");
        cw.goto(Line(2), Column(0));
        cw.input_str("cd");
        cw.goto(Line(2), Column(1));
        cw.reset_damage();
        let mut rows = Vec::new();
        let mut row_styles = Vec::new();
        let mut extras = rustc_hash::FxHashMap::default();
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        for row in &mut rows {
            row.set_dirty(false);
        }

        // A tab is not among them: it writes into the cell it crosses.
        let moves: [(&str, &[u8]); 9] = [
            ("CUP", b"\x1b[1;2H"),
            ("CUD", b"\x1b[B"),
            ("CUU", b"\x1b[A"),
            ("CUF", b"\x1b[C"),
            ("CUB", b"\x1b[D"),
            ("CHA", b"\x1b[3G"),
            ("VPA", b"\x1b[3d"),
            ("CR", b"\r"),
            ("BS", b"\x1b[5G\x08"),
        ];
        for (name, bytes) in moves {
            let before = cw.grid.cursor.pos;
            parser.advance(&mut cw, bytes);
            assert_ne!(cw.grid.cursor.pos, before, "{name} moved the cursor");
            assert_eq!(
                cw.peek_damage_event(),
                Some(TerminalDamage::Partial),
                "{name} is a frame"
            );
            cw.reset_damage();
            snap(
                &mut cw,
                &TerminalDamage::Partial,
                &mut rows,
                &mut row_styles,
                &mut extras,
            );
            assert!(rows.iter().all(|row| !row.dirty()), "{name} copied a row");
            assert_eq!(cw.peek_damage_event(), None, "{name} was consumed");
        }
    }

    // A reverse scroll moves the vi cursor down with the region's rows.
    // With the viewport scrolled into history the region reaches below
    // the viewport, and the cursor must not follow it off screen.
    #[test]
    fn a_reverse_scroll_keeps_the_vi_cursor_in_a_scrolled_viewport() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        for line in 0..8 {
            parser.advance(&mut cw, format!("{line}\r\n").as_bytes());
        }
        cw.toggle_vi_mode();
        // Four lines shown, two in scrollback: rows -2 to 1.
        cw.scroll_display(Scroll::Delta(2));
        cw.vi_goto_pos(Pos::new(Line(1), Column(0)));
        assert_eq!(cw.display_offset(), 2);

        // Insert two lines at the top of the active area.
        parser.advance(&mut cw, b"\x1b[1;1H\x1b[2L");
        assert_eq!(cw.display_offset(), 2, "the viewport did not move");
        assert_eq!(
            cw.vi_mode_cursor.pos.row,
            Line(1),
            "the bottom row of the viewport, not of the region"
        );
        let cursor = cw.cursor();
        assert_eq!(cursor.pos.row, Line(3), "drawn on the last viewport row");
    }

    // The alt screen has no scrollback and the primary viewport may be
    // scrolled into it. A screen swap brings the vi cursor onto a row
    // the new viewport shows, in both directions.
    #[test]
    fn a_screen_swap_keeps_the_vi_cursor_in_the_viewport() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        for line in 0..8 {
            parser.advance(&mut cw, format!("{line}\r\n").as_bytes());
        }
        cw.toggle_vi_mode();
        cw.scroll_display(Scroll::Delta(3));
        cw.vi_goto_pos(Pos::new(Line(-3), Column(2)));
        assert_eq!(cw.display_offset(), 3);

        parser.advance(&mut cw, b"\x1b[?1049h");
        assert!(cw.mode().contains(Mode::ALT_SCREEN));
        assert_eq!(cw.history_size(), 0);
        assert_eq!(cw.vi_mode_cursor.pos, Pos::new(Line(0), Column(2)));
        assert_eq!(cw.cursor().pos, Pos::new(Line(0), Column(2)));

        // Back on the primary screen the viewport is still rows -3 to 0.
        cw.vi_goto_pos(Pos::new(Line(3), Column(1)));
        parser.advance(&mut cw, b"\x1b[?1049l");
        assert!(!cw.mode().contains(Mode::ALT_SCREEN));
        assert_eq!(cw.display_offset(), 3);
        assert_eq!(cw.vi_mode_cursor.pos, Pos::new(Line(0), Column(1)));
        assert_eq!(cw.cursor().pos, Pos::new(Line(3), Column(1)));
    }

    // A tab on the last column writes the tab into the cell and leaves
    // the cursor where it is, so the cell change itself has to be the
    // damage: there is no cursor move to carry the frame.
    #[test]
    fn a_tab_on_the_last_column_is_damage() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        let last = cw.grid.columns();
        parser.advance(&mut cw, format!("\x1b[1;{last}H").as_bytes());
        assert_eq!(cw.grid.cursor.pos.col, Column(last - 1));
        cw.reset_damage();
        assert!(cw.peek_damage_event().is_none());

        parser.advance(&mut cw, b"\t");
        assert_eq!(cw.grid.cursor.pos.col, Column(last - 1), "no move");
        assert_eq!(cw.grid[Line(0)][Column(last - 1)].c(), '\t');
        assert!(cw.peek_damage_event().is_some(), "the cell changed");
    }

    // A scroll in a region anchored at the top goes through history,
    // so a viewport scrolled back grows its offset and keeps showing
    // the same scrollback rows. The fixed rows below the region keep
    // their grid index and so move down the screen without changing;
    // the region's damage does not cover them, the frame must be full.
    #[test]
    fn a_top_anchored_region_scroll_in_a_scrolled_viewport_is_full_damage() {
        use crate::event::TerminalDamage;
        let mut cw = Crosswords::new(
            CrosswordsSize::new(12, 5),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            40,
        );
        let mut parser = crate::performer::handler::Processor::default();
        for i in 0..9 {
            parser.advance(&mut cw, format!("L{i}\r\n").as_bytes());
        }
        parser.advance(&mut cw, b"Lx");
        cw.scroll_display(Scroll::Delta(1));
        assert_eq!(cw.display_offset(), 1);
        let mut rows = Vec::new();
        let mut row_styles = Vec::new();
        let mut extras = rustc_hash::FxHashMap::default();
        cw.reset_damage();
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        let text = |rows: &[Row<Square>]| -> Vec<String> {
            rows.iter()
                .map(|r| r.inner.iter().map(|s| s.c()).collect::<String>())
                .map(|s| s.trim_end_matches(['\0', ' ']).to_string())
                .collect()
        };
        assert_eq!(text(&rows), ["L4", "L5", "L6", "L7", "L8"]);

        // Region rows 1 to 2, fixed rows 3 to 5; a linefeed at the
        // region's bottom scrolls it.
        parser.advance(&mut cw, b"\x1b[1;2r\x1b[2;1H\n");
        assert_eq!(cw.display_offset(), 2, "the pin absorbed the scroll");
        let peeked = cw.peek_damage_event();
        assert_eq!(peeked, Some(TerminalDamage::Full));

        cw.reset_damage();
        snap(
            &mut cw,
            &peeked.unwrap(),
            &mut rows,
            &mut row_styles,
            &mut extras,
        );
        let mut fresh = Vec::new();
        let mut fresh_styles = Vec::new();
        let mut fresh_extras = rustc_hash::FxHashMap::default();
        snap(
            &mut cw,
            &TerminalDamage::Full,
            &mut fresh,
            &mut fresh_styles,
            &mut fresh_extras,
        );
        // The scrollback rows stay, the region shows its new blank row,
        // and the fixed row below it moved down by one.
        assert_eq!(text(&fresh), ["L4", "L5", "L6", "", "L7"]);
        assert_eq!(text(&rows), text(&fresh), "the kept snapshot is current");
    }

    // The legacy damage iterator names the line the cursor left. In vi
    // mode that cursor can be on a scrollback row, which has no line
    // of its own in the damage state; it must not be indexed.
    #[test]
    fn the_legacy_damage_handles_a_vi_cursor_that_left_scrollback() {
        fn lines(cw: &mut Crosswords<VoidListener>) -> Vec<usize> {
            match cw.damage() {
                TermDamage::Partial(it) => it.map(|l| l.line).collect(),
                TermDamage::Full => panic!("a cursor move is partial damage"),
            }
        }
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        for line in 0..8 {
            parser.advance(&mut cw, format!("{line}\r\n").as_bytes());
        }
        assert!(cw.history_size() >= 3);
        cw.toggle_vi_mode();
        // Four screen lines, three in scrollback: rows -3 to 0 are shown.
        cw.scroll_display(Scroll::Delta(3));
        cw.vi_goto_pos(Pos::new(Line(-3), Column(0)));
        let _ = cw.damage();
        cw.reset_damage();
        assert_eq!(cw.damage.last_cursor, Pos::new(Line(-3), Column(0)));

        // Leaving a scrollback row names nothing: it has no line.
        cw.vi_goto_pos(Pos::new(Line(0), Column(0)));
        assert_eq!(cw.display_offset(), 3, "the viewport did not move");
        assert_eq!(lines(&mut cw), Vec::<usize>::new());
        cw.reset_damage();

        // Leaving an active row names it, as the viewport line it is on.
        cw.vi_goto_pos(Pos::new(Line(-1), Column(0)));
        assert_eq!(cw.display_offset(), 3, "the viewport did not move");
        assert_eq!(lines(&mut cw), vec![3], "grid row 0 is viewport line 3");
    }

    // The cursor a renderer draws sits on the left half of a wide
    // character. In vi mode with the viewport scrolled, the vi cursor
    // is on a scrollback row; the spacer check has to read that row,
    // not the active-area row at the same viewport index.
    #[test]
    fn a_vi_cursor_on_a_wide_spacer_in_scrollback_moves_left() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, "中x\r\n".as_bytes());
        for _ in 0..7 {
            parser.advance(&mut cw, b"ab\r\n");
        }
        let history = cw.history_size();
        assert!(history >= 5);
        let wide_line = Line(-(history as i32));
        assert_eq!(cw.grid[wide_line][Column(0)].c(), '中');
        assert!(matches!(cw.grid[wide_line][Column(1)].wide(), Wide::Spacer));
        assert_eq!(
            cw.grid[Line(0)][Column(1)].c(),
            'b',
            "the active row under it is plain"
        );

        cw.toggle_vi_mode();
        cw.scroll_display(Scroll::Delta(history as i32));
        assert_eq!(cw.display_offset(), history);
        cw.vi_goto_pos(Pos::new(wide_line, Column(1)));
        assert_eq!(cw.display_offset(), history, "the viewport did not move");

        let cursor = cw.cursor();
        assert_eq!(cursor.pos.row, Line(0), "shown on the top viewport row");
        assert_eq!(
            cursor.pos.col,
            Column(0),
            "drawn on the wide character, not its spacer"
        );
    }

    #[test]
    fn a_region_scroll_down_damages_only_the_region() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[2;3r\x1b[2;1H");
        cw.reset_damage();
        for row in 0..cw.grid.screen_lines() {
            cw.grid.header_mut(Line(row as i32)).set_dirty(false);
        }

        parser.advance(&mut cw, b"\x1bM");
        assert_eq!(
            cw.peek_damage_event(),
            Some(TerminalDamage::Scroll(crate::event::ScrollDamage {
                start: 1,
                end: 3,
                delta: -1
            }))
        );
        assert!(!cw.grid.header(Line(0)).dirty());
        assert!(
            cw.grid.header(Line(1)).dirty(),
            "the row the scroll cleared"
        );
        assert!(
            !cw.grid.header(Line(2)).dirty(),
            "moved rows keep their own bit"
        );
        assert!(!cw.grid.header(Line(3)).dirty());

        parser.advance(&mut cw, b"\x1b[r\x1b[1;1H");
        cw.reset_damage();
        parser.advance(&mut cw, b"\x1bM");
        assert_eq!(
            cw.peek_damage_event(),
            Some(TerminalDamage::Scroll(crate::event::ScrollDamage {
                start: 0,
                end: 4,
                delta: -1
            }))
        );
        let (mut rows, mut styles, mut extras) = (
            vec![Row::new(4); 4],
            vec![Vec::new(); 4],
            rustc_hash::FxHashMap::default(),
        );
        cw.reset_damage();
        let rotation = cw.snapshot_visible(
            &TerminalDamage::Partial,
            &mut rows,
            &mut styles,
            &mut extras,
        );
        assert_eq!(rotation, None);
        assert!(rows.iter().all(|row| row.dirty()), "every row copied");

        parser.advance(&mut cw, b"\x1bM\x1bM\x1bM\x1bM");
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Full));
    }

    #[test]
    fn a_pending_scroll_needs_a_render() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"a\r\nb\r\nc\r\nd");
        cw.reset_damage();
        assert!(!cw.needs_render());
        parser.advance(&mut cw, b"\x1bD");
        assert!(matches!(
            cw.peek_damage_event(),
            Some(crate::event::TerminalDamage::Scroll(_))
        ));
        assert!(cw.needs_render());
    }

    #[test]
    fn a_full_screen_linefeed_rotates_the_snapshot() {
        use crate::event::{ScrollDamage, TerminalDamage};
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"a\r\nb\r\nc\r\nd");
        let (mut rows, mut styles, mut extras) =
            (Vec::new(), Vec::new(), rustc_hash::FxHashMap::default());
        cw.reset_damage();
        cw.snapshot_visible(&TerminalDamage::Full, &mut rows, &mut styles, &mut extras);
        rows.iter_mut().for_each(|row| row.set_dirty(false));

        parser.advance(&mut cw, b"\r\ne");
        let damage = cw.peek_damage_event().unwrap();
        let scroll = ScrollDamage {
            start: 0,
            end: 4,
            delta: 1,
        };
        assert_eq!(damage, TerminalDamage::Scroll(scroll));
        cw.reset_damage();
        assert_eq!(cw.peek_damage_event(), None);
        let rotation = cw.snapshot_visible(&damage, &mut rows, &mut styles, &mut extras);
        assert_eq!(rotation, Some(scroll));
        let text: Vec<char> = rows.iter().map(|row| row.inner[0].c()).collect();
        assert_eq!(text, ['b', 'c', 'd', 'e']);
        let dirty: Vec<bool> = rows.iter().map(|row| row.dirty()).collect();
        assert_eq!(dirty, [false, false, false, true]);
    }

    #[test]
    fn scrolls_add_up_until_a_screen_or_a_viewport_in_history() {
        use crate::event::{ScrollDamage, TerminalDamage};
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[4;1H");
        cw.reset_damage();
        cw.snapshot_visible(
            &TerminalDamage::Full,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut Default::default(),
        );

        parser.advance(&mut cw, b"\n\n");
        cw.reset_damage();
        parser.advance(&mut cw, b"\x1b[1;1H\x1bM\x1b[4;1H\n\n");
        assert_eq!(
            cw.peek_damage_event(),
            Some(TerminalDamage::Scroll(ScrollDamage {
                start: 0,
                end: 4,
                delta: 1,
            }))
        );
        parser.advance(&mut cw, b"\n\n\n");
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Full));

        let (mut rows, mut styles, mut extras) =
            (Vec::new(), Vec::new(), rustc_hash::FxHashMap::default());
        cw.reset_damage();
        cw.snapshot_visible(&TerminalDamage::Full, &mut rows, &mut styles, &mut extras);
        cw.scroll_display(Scroll::Delta(2));
        cw.reset_damage();
        cw.snapshot_visible(&TerminalDamage::Full, &mut rows, &mut styles, &mut extras);
        parser.advance(&mut cw, b"\n");
        assert_eq!(
            cw.peek_damage_event(),
            Some(TerminalDamage::Scroll(ScrollDamage {
                start: 0,
                end: 4,
                delta: 0,
            })),
            "the viewport in history keeps its rows"
        );
    }

    // Marking a range marks the rows of it that are on screen, as rows
    // to copy and as a partial frame; the part in scrollback is left
    // alone.
    #[test]
    fn damage_range_rows_marks_the_visible_rows() {
        use crate::event::TerminalDamage;
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        for _ in 0..6 {
            parser.advance(&mut cw, b"x\r\n");
        }
        assert!(
            cw.history_size() >= 2,
            "the rows above scrolled into history"
        );
        cw.reset_damage();
        for row in -2..cw.grid.screen_lines() as i32 {
            cw.grid.header_mut(Line(row)).set_dirty(false);
        }
        let range = SelectionRange::new(
            Pos::new(Line(-1), Column(0)),
            Pos::new(Line(1), Column(2)),
            false,
        );
        cw.damage_range_rows(&range);
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Partial));
        assert!(
            !cw.grid.header(Line(-1)).dirty(),
            "scrollback is not on screen"
        );
        assert!(cw.grid.header(Line(0)).dirty());
        assert!(cw.grid.header(Line(1)).dirty());
        assert!(!cw.grid.header(Line(2)).dirty());

        // Scrolled back one line, the same range is one row lower on
        // screen and its scrollback row is now visible.
        cw.scroll_display(Scroll::Delta(1));
        cw.reset_damage();
        for row in -2..cw.grid.screen_lines() as i32 {
            cw.grid.header_mut(Line(row)).set_dirty(false);
        }
        cw.damage_range_rows(&range);
        assert!(cw.grid.header(Line(-1)).dirty());
        assert!(cw.grid.header(Line(0)).dirty());
        assert!(cw.grid.header(Line(1)).dirty());
        assert!(!cw.grid.header(Line(2)).dirty());
    }

    /// xorshift64*, enough randomness for an operation mix and a seed
    /// that reproduces a failure.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len() as u64) as usize]
        }
    }

    /// One random burst of terminal input, or a host action, applied
    /// to `cw`. Returns a description for the failure message.
    fn random_burst<T: EventListener>(
        cw: &mut Crosswords<T>,
        parser: &mut crate::performer::handler::Processor,
        rng: &mut Rng,
    ) -> String {
        let cols = cw.grid.columns() as u64;
        let lines = cw.grid.screen_lines() as u64;
        match rng.below(40) {
            0 => {
                let delta = rng.below(7) as i32 - 3;
                cw.scroll_display(Scroll::Delta(delta));
                return format!("scroll_display({delta})");
            }
            1 if rng.below(4) == 0 => {
                let c = 6 + rng.below(20) as usize;
                let r = 3 + rng.below(6) as usize;
                cw.resize(CrosswordsSize::new(c, r));
                return format!("resize({c}x{r})");
            }
            _ => {}
        }
        let mut bytes = String::new();
        let ops = 1 + rng.below(6);
        for _ in 0..ops {
            let op: String = match rng.below(28) {
                0..=5 => {
                    let n = 1 + rng.below(10);
                    (0..n)
                        .map(|_| {
                            rng.pick(&[
                                "a", "b", "Z", "9", " ", " ", "é", "中", "e\u{301}", "~",
                            ])
                        })
                        .collect()
                }
                6 => "\r\n".into(),
                7 => format!("\x1b[{};{}H", 1 + rng.below(lines), 1 + rng.below(cols)),
                8 => format!(
                    "\x1b[{}{}",
                    1 + rng.below(3),
                    rng.pick(&["A", "B", "C", "D"])
                ),
                9 => format!("\x1b[{}{}", 1 + rng.below(3), rng.pick(&["L", "M"])),
                10 => format!("\x1b[{}{}", 1 + rng.below(4), rng.pick(&["@", "P", "X"])),
                11 => rng.pick(&["\x1b[K", "\x1b[1K", "\x1b[2K"]).into(),
                12 => rng
                    .pick(&["\x1b[J", "\x1b[1J", "\x1b[2J", "\x1b[3J"])
                    .into(),
                13 => rng.pick(&["\x1bM", "\x1bD", "\x1bE"]).into(),
                14 => {
                    // Top-anchored regions take the history path with
                    // fixed rows below them, so they come up often.
                    let top = if rng.below(2) == 0 {
                        1
                    } else {
                        1 + rng.below(lines.max(2) - 1)
                    };
                    let bottom = top + 1 + rng.below(lines - top);
                    if rng.below(3) == 0 {
                        "\x1b[r".into()
                    } else {
                        format!("\x1b[{top};{bottom}r")
                    }
                }
                15 => rng
                    .pick(&[
                        "\x1b[0m",
                        "\x1b[1m",
                        "\x1b[4m",
                        "\x1b[7m",
                        "\x1b[31m",
                        "\x1b[44m",
                        "\x1b[38;2;10;20;30m",
                        "\x1b[48;5;200m",
                        "\x1b[39m",
                        "\x1b[49m",
                    ])
                    .into(),
                16 => rng.pick(&["\x1b[?1049h", "\x1b[?1049l"]).into(),
                17 => rng.pick(&["\x1b[?25l", "\x1b[?25h"]).into(),
                18 => format!("\x1b[{}{}", 1 + rng.below(3), rng.pick(&["S", "T"])),
                19 => format!(
                    "\x1b]8;;http://example/{}\x1b\\link\x1b]8;;\x1b\\",
                    rng.below(5)
                ),
                20 => rng.pick(&["\x1b[?7l", "\x1b[?7h"]).into(),
                21 => "\x1b#8".into(),
                22 => rng.pick(&["\t", "\x08", "\x08\x08"]).into(),
                23 => format!("\x1b[{}b", 1 + rng.below(5)),
                24 => rng
                    .pick(&["\x1b[4h", "\x1b[4l", "\x1b[?6h", "\x1b[?6l"])
                    .into(),
                25 => rng
                    .pick(&["\x1b[1\"q", "\x1b[0\"q", "\x1bV", "\x1bW"])
                    .into(),
                26 => rng
                    .pick(&[
                        "\x1b[?K", "\x1b[?1K", "\x1b[?2K", "\x1b[?J", "\x1b[?1J",
                        "\x1b[?2J",
                    ])
                    .into(),
                _ => rng.pick(&["\x1b7", "\x1b8"]).into(),
            };
            bytes.push_str(&op);
        }
        parser.advance(cw, bytes.as_bytes());
        bytes.escape_debug().to_string()
    }

    fn assert_occ_contract<T: EventListener>(cw: &Crosswords<T>, context: &str) {
        for (i, row) in cw.grid.raw.rows().enumerate() {
            if let Some(last) = row.cells().last() {
                assert!(
                    row.fill_tail()
                        || !(GridSquare::is_fill(last) && *last != Square::default()),
                    "row {i}: ends in fill without the fill_tail hint: {context}"
                );
            }
            let occ = row.occ().min(row.cells().len());
            let tail = &row.cells()[occ..];
            let Some(first) = tail.first() else { continue };
            let split = tail.iter().position(|c| c != first).unwrap_or(tail.len());
            assert!(
                tail[split..].iter().all(|c| *c == Square::default()),
                "row {i}: cells past occ {} are not one fill then defaults: {context}",
                row.occ()
            );
        }
    }

    #[test]
    fn occ_contract_holds_after_random_bursts() {
        for seed in 1..=80u64 {
            let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03));
            let mut cw = Crosswords::new(
                CrosswordsSize::new(12, 5),
                CursorShape::Block,
                VoidListener {},
                crate::event::WindowId::from(0),
                0,
                40,
            );
            let mut parser = crate::performer::handler::Processor::default();
            for burst in 0..400 {
                let what = random_burst(&mut cw, &mut parser, &mut rng);
                assert_occ_contract(&cw, &format!("seed {seed}, burst {burst}: {what}"));
            }
        }
    }

    fn small_term(
        cols: usize,
    ) -> (
        Crosswords<VoidListener>,
        crate::performer::handler::Processor,
    ) {
        let cw = Crosswords::new(
            CrosswordsSize::new(cols, 3),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        (cw, crate::performer::handler::Processor::default())
    }

    #[test]
    fn default_erases_keep_occ_exact() {
        let cases: &[(&[u8], usize)] = &[
            (b"abcdef\x1b[K", 6),
            (b"abcdef\x1b[1;3H\x1b[K", 2),
            (b"abcdef\x1b[1;3H\x1b[2K", 0),
            (b"abcdef\x1b[1;3H\x1b[J", 2),
            (b"abcdef\x1b[1;5H\x1b[9X", 4),
            (b"abcdef\x1b[1;5H\x1b[1X", 6),
            (b"abcdef\x1b[1;3H\x1b[2P", 4),
            (b"abcdef\x1b[1;3H\x1b[2@", 8),
            (b"ab\x1b[1;6H\x1b[2@", 2),
        ];
        for (input, occ) in cases {
            let (mut cw, mut parser) = small_term(10);
            parser.advance(&mut cw, input);
            assert_eq!(
                cw.grid.header(Line(0)).occ(),
                *occ,
                "{}",
                String::from_utf8_lossy(input).escape_debug()
            );
            assert_occ_contract(&cw, "deterministic");
        }
    }

    /// Row `y` of `cw` as text, a never-written or erased cell as `.`.
    fn row_text(cw: &Crosswords<VoidListener>, y: i32) -> String {
        cw.grid[Line(y)][..]
            .iter()
            .map(|c| if c.c() == '\0' { '.' } else { c.c() })
            .collect()
    }

    /// `input` typed into a five-column, three-row terminal, then the
    /// first row as text (`.` for an erased cell).
    fn first_row_after(input: &str) -> String {
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, input.as_bytes());
        row_text(&cw, 0)
    }

    #[test]
    fn protection_survives_compressed_scrollback() {
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, b"ab\x1b[1\"qc\x1b[0\"qde\r\n\n\n\n\n");
        assert!(cw.grid.history_size() > 0);
        let history_row = Line(-(cw.grid.history_size() as i32));
        let before: Vec<bool> = (0..5)
            .map(|x| cw.grid[history_row][Column(x)].is_protected())
            .collect();
        assert_eq!(before, [false, false, true, false, false]);
        cw.compress_history(None);
        let after: Vec<bool> = (0..5)
            .map(|x| cw.grid[history_row][Column(x)].is_protected())
            .collect();
        assert_eq!(after, before);
    }

    #[test]
    fn spa_protects_cells_from_every_erase() {
        let write = "\x1b[1;1Hab\x1bVc\x1bWde\x1b[1;1H";
        // Plain EL, ECH and ED spare the protected cell, as DECSEL does.
        assert_eq!(first_row_after(&format!("{write}\x1b[2K")), "..c..");
        assert_eq!(first_row_after(&format!("{write}\x1b[K")), "..c..");
        assert_eq!(
            first_row_after(&format!("{write}\x1b[1;5H\x1b[1K")),
            "..c.."
        );
        assert_eq!(first_row_after(&format!("{write}\x1b[5X")), "..c..");
        assert_eq!(first_row_after(&format!("{write}\x1b[J")), "..c..");
        assert_eq!(
            first_row_after(&format!("{write}\x1b[1;5H\x1b[1J")),
            "..c.."
        );
        assert_eq!(first_row_after(&format!("{write}\x1b[2J")), "..c..");
        // Without SPA (DECSCA alone) they erase it.
        let dec = "\x1b[1;1Hab\x1b[1\"qc\x1b[0\"qde\x1b[1;1H";
        assert_eq!(first_row_after(&format!("{dec}\x1b[2K")), ".....");
        assert_eq!(first_row_after(&format!("{dec}\x1b[5X")), ".....");
        assert_eq!(first_row_after(&format!("{dec}\x1b[2J")), ".....");
    }

    #[test]
    fn iso_protection_outlives_its_area_until_decsca_or_a_reset() {
        let write = "ab\x1bVc\x1bWde\x1b[1;1H";
        // EPA stops protecting new cells, not sparing the old ones.
        assert_eq!(first_row_after(&format!("{write}\x1b[2K")), "..c..");
        // DECSCA 0 only stops the pen too.
        assert_eq!(
            first_row_after(&format!("{write}\x1b[0\"q\x1b[2K")),
            "..c.."
        );
        // DECSCA 1 makes the protection DEC's, which plain erases ignore.
        assert_eq!(
            first_row_after(&format!("{write}\x1b[1\"q\x1b[0\"q\x1b[2K")),
            "....."
        );
        // A reset forgets it.
        assert_eq!(
            first_row_after(&format!("{write}\x1bc\x1b[1;1Habcde\x1b[1;1H\x1b[2K")),
            "....."
        );
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, b"\x1bVa");
        assert!(cw.grid.protected_mode == crate::ansi::ProtectedMode::Iso);
        parser.advance(&mut cw, b"\x1bc");
        assert!(cw.grid.protected_mode == crate::ansi::ProtectedMode::Off);
        assert!(!cw.grid.cursor.template.is_protected());
    }

    #[test]
    fn iso_protection_is_per_screen() {
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, b"\x1b[1;1H\x1bVab\x1bW\x1b[?1049h\x1b[1;1H");
        // The alt screen starts with none selected: a DEC pen's cells
        // there fall to a plain erase.
        parser.advance(&mut cw, b"\x1b[1\"qxy\x1b[0\"q\x1b[1;1H\x1b[2K");
        assert_eq!(row_text(&cw, 0), ".....");
        // Back on the primary screen, its protection is as it was.
        parser.advance(&mut cw, b"\x1b[?1049l\x1b[1;1H\x1b[2K");
        assert_eq!(row_text(&cw, 0), "ab...");
        // And a second visit to the alt screen starts unselected again.
        parser.advance(
            &mut cw,
            b"\x1b[?1049h\x1bVz\x1bW\x1b[?1049l\x1b[?1049h\x1b[1\"qz\x1b[0\"q\x1b[1;1H\x1b[2K",
        );
        assert_eq!(row_text(&cw, 0), ".....");
    }

    #[test]
    fn erases_that_are_not_ed_or_el_ignore_protection() {
        // DECALN, DECCOLM, the alt screen's entry and a scroll are not
        // erases of the kind protection guards against.
        for input in [
            "\x1bVabc\x1bW\x1b#8",
            "\x1bVabc\x1bW\x1b[?3h",
            "\x1bVabc\x1bW\x1b[1;1H\x1b[L",
        ] {
            let row = first_row_after(input);
            assert!(!row.contains('a') && !row.contains('b'), "{input:?}: {row}");
        }
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, b"\x1bVabc\x1bW\x1b#8");
        assert_eq!(row_text(&cw, 0), "EEEEE");
        assert!(!cw.grid[Line(0)][Column(0)].is_protected());
    }

    #[test]
    fn plain_ed_under_iso_protection_keeps_the_screen_in_place() {
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, b"ab\x1bVc\x1bWde\x1b[2J");
        assert_eq!(row_text(&cw, 0), "..c..");
        // (Plain ED 2 scrolls the screen into history; this one can't,
        // or the protected cell would be in two places.)
        assert_eq!(cw.grid.history_size(), 0);
    }

    #[test]
    fn erase_chars_under_iso_protection_keeps_a_protected_pair_whole() {
        let (mut cw, mut parser) = small_term(6);
        parser.advance(&mut cw, "a\x1bV\u{4e2d}\x1bWb\x1b[1;3H\x1b[X".as_bytes());
        let row = row_cells(&cw, 0);
        assert_eq!((row[1].c(), row[1].wide()), ('\u{4e2d}', Wide::Wide));
        assert_eq!(row[2].wide(), Wide::Spacer);
        parser.advance(&mut cw, b"\x1b[1;1H\x1b[6X");
        assert_eq!(row_cells(&cw, 0)[0].c(), '\0');
        assert_eq!(row_cells(&cw, 0)[1].c(), '\u{4e2d}');
    }

    /// The screens other terminals' selective erase tests use: "A" on
    /// the first row, "123456789" on the second with an `X` that
    /// protects over its sixth cell, the cursor then at column 4 or 8.
    fn selective_screen(cols: usize, rows: usize, erase: &str) -> Vec<String> {
        let mut cw = new_term(cols, rows);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(
            &mut cw,
            format!("A\r\n123456789\x1b[2;6H\x1b[1\"qX\x1b[0\"q{erase}").as_bytes(),
        );
        (0..rows as i32).map(|y| row_text(&cw, y)).collect()
    }

    #[test]
    fn selective_erase_of_a_screen_keeps_the_protected_cell() {
        assert_eq!(
            selective_screen(10, 5, "\x1b[2;4H\x1b[?J"),
            [
                "A.........",
                "123..X....",
                "..........",
                "..........",
                ".........."
            ]
        );
        assert_eq!(
            selective_screen(10, 3, "\x1b[2;8H\x1b[?1J"),
            ["..........", ".....X..9.", ".........."]
        );
        assert_eq!(
            selective_screen(10, 5, "\x1b[2;4H\x1b[?2J"),
            [
                "..........",
                ".....X....",
                "..........",
                "..........",
                ".........."
            ]
        );
        // Plain erases don't.
        assert_eq!(selective_screen(10, 5, "\x1b[2;4H\x1b[J")[1], "123.......");
    }

    #[test]
    fn selective_erase_of_a_line_keeps_the_protected_cell() {
        assert_eq!(selective_screen(10, 2, "\x1b[2;4H\x1b[?K")[1], "123..X....");
        assert_eq!(
            selective_screen(10, 2, "\x1b[2;4H\x1b[?1K")[1],
            "....5X789."
        );
        assert_eq!(
            selective_screen(10, 2, "\x1b[2;4H\x1b[?2K")[1],
            ".....X...."
        );
        assert_eq!(selective_screen(10, 2, "\x1b[2;4H\x1b[2K")[1], "..........");
        // The first row is out of reach of EL.
        assert_eq!(
            selective_screen(10, 2, "\x1b[2;4H\x1b[?2K")[0],
            "A........."
        );
    }

    #[test]
    fn decsel_erases_only_unprotected_cells() {
        let line = "ab\x1b[1\"qCD\x1b[0\"qef";
        let cases: &[(&str, &str)] = &[
            ("\x1b[1G\x1b[?2K", "..CD......"),
            ("\x1b[4G\x1b[?K", "abCD......"),
            ("\x1b[5G\x1b[?1K", "..CD.f...."),
            // Plain EL erases protected cells too.
            ("\x1b[1G\x1b[2K", ".........."),
            ("\x1b[4G\x1b[K", "abC......."),
        ];
        for (erase, want) in cases {
            let (mut cw, mut parser) = small_term(10);
            parser.advance(&mut cw, format!("{line}{erase}").as_bytes());
            assert_eq!(row_text(&cw, 0), *want, "{}", erase.escape_debug());
            assert_occ_contract(&cw, erase);
        }
    }

    #[test]
    fn decsed_erases_only_unprotected_cells() {
        let rows = "\x1b[1;1Hab\x1b[1\"qP\x1b[0\"qcd\
                    \x1b[2;1Hab\x1b[1\"qP\x1b[0\"qcd\
                    \x1b[3;1Hab\x1b[1\"qP\x1b[0\"qcd\x1b[2;4H";
        let cases: &[(&str, [&str; 3])] = &[
            ("\x1b[?J", ["abPcd", "abP..", "..P.."]),
            ("\x1b[?1J", ["..P..", "..P.d", "abPcd"]),
            ("\x1b[?2J", ["..P..", "..P..", "..P.."]),
            // Plain ED erases protected cells too.
            ("\x1b[J", ["abPcd", "abP..", "....."]),
            ("\x1b[2J", [".....", ".....", "....."]),
        ];
        for (erase, want) in cases {
            let (mut cw, mut parser) = small_term(5);
            parser.advance(&mut cw, format!("{rows}{erase}").as_bytes());
            let got: Vec<String> = (0..3).map(|y| row_text(&cw, y)).collect();
            assert_eq!(got, *want, "{}", erase.escape_debug());
            assert_occ_contract(&cw, erase);
        }
        // Selective erase of the whole screen leaves it in place.
        let (mut cw, mut parser) = small_term(5);
        parser.advance(&mut cw, format!("{rows}\x1b[?2J").as_bytes());
        assert_eq!(cw.grid.history_size(), 0);
    }

    #[test]
    fn selective_erase_keeps_protected_attributes_and_wide_pairs() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(
            &mut cw,
            "\x1b[1\"q\x1b[31mX\x1b[0m\x1b[0\"qy\x1b[1G\x1b[?2K".as_bytes(),
        );
        let x = cw.grid[Line(0)][Column(0)];
        assert_eq!(x.c(), 'X');
        assert!(x.is_protected());
        assert_eq!(
            cw.grid.style_of(&x).fg,
            crate::config::colors::AnsiColor::Named(
                crate::config::colors::NamedColor::Red
            )
        );
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');

        // A pair is erased or kept whole, from either half.
        let (mut cw, mut parser) = small_term(10);
        parser.advance(
            &mut cw,
            "a\x1b[1\"q\u{4e2d}\x1b[0\"q\u{4e2d}b\x1b[5G\x1b[?1K".as_bytes(),
        );
        let row = row_cells(&cw, 0);
        assert_eq!(row[0].c(), '\0');
        assert_eq!((row[1].c(), row[1].wide()), ('\u{4e2d}', Wide::Wide));
        assert_eq!(row[2].wide(), Wide::Spacer);
        assert_eq!((row[3].c(), row[3].wide()), ('\0', Wide::Narrow));
        assert_eq!((row[4].c(), row[4].wide()), ('\0', Wide::Narrow));
        assert_eq!(row[5].c(), 'b');
        assert_occ_contract(&cw, "wide pairs");

        // Written over, a protected pair's first half leaves its second
        // a blank that a selective erase reaches.
        let (mut cw, mut parser) = small_term(10);
        parser.advance(
            &mut cw,
            "\x1b[1\"q\x1b[41m\u{4e2d}\x1b[0m\x1b[0\"q\x1b[1Gx\x1b[?2K".as_bytes(),
        );
        assert_eq!(row_text(&cw, 0), "..........");
        assert_occ_contract(&cw, "overwritten pair");

        // A protected pair that wrapped, then is written over, erased,
        // or cut loose by DCH, leaves the padding that closed the
        // previous row a blank that a selective erase reaches.
        for split in [
            "\x1b[2;1Hx",
            "\x1b[2;1H\x1b[X",
            "\x1b[1;1H\x1b[P",
            "\x1b[2;1H\x1b[L",
        ] {
            let (mut cw, mut parser) = small_term(10);
            let input = format!("\x1b[10G\x1b[1\"q\u{4e2d}\x1b[0\"q{split}\x1b[?2J");
            parser.advance(&mut cw, input.as_bytes());
            assert_eq!(row_text(&cw, 0), "..........", "{}", input.escape_debug());
            assert_occ_contract(&cw, "wrapped pair");
        }

        // VS15 narrows a protected pair that wrapped; its padding is
        // still erased.
        let (mut cw, mut parser) = small_term(10);
        parser.advance(
            &mut cw,
            "\x1b[?2027h\x1b[10G\x1b[1\"q\u{231a}\x1b[0\"q\u{fe0e}\x1b[?2J".as_bytes(),
        );
        assert_eq!(row_text(&cw, 0), "..........");
        assert_occ_contract(&cw, "narrowed wrapped pair");
    }

    #[test]
    fn character_protection_is_part_of_the_pen() {
        let cases: &[(&str, bool)] = &[
            ("\x1b[1\"qA", true),
            // SGR 0 leaves it.
            ("\x1b[1\"q\x1b[0mA", true),
            ("\x1b[1\"q\x1b[2\"qA", false),
            ("\x1b[1\"q\x1b[\"qA", false),
            // An invalid one is ignored.
            ("\x1b[1\"q\x1b[3\"qA", true),
            // DECSC and DECRC save and restore it.
            ("\x1b[1\"q\x1b7\x1b[0\"q\x1b8A", true),
            ("\x1b7\x1b[1\"q\x1b8A", false),
            // RIS resets it.
            ("\x1b[1\"q\x1bcA", false),
            // Written over, a protected cell takes the pen's.
            ("\x1b[1\"qB\x1b[0\"q\x1b[1GA", false),
        ];
        for (input, protected) in cases {
            let (mut cw, mut parser) = small_term(10);
            parser.advance(&mut cw, input.as_bytes());
            let a = cw.grid[Line(0)][Column(0)];
            assert_eq!(a.c(), 'A', "{}", input.escape_debug());
            assert_eq!(a.is_protected(), *protected, "{}", input.escape_debug());
        }
    }

    fn row_cells(cw: &Crosswords<VoidListener>, y: i32) -> Vec<Square> {
        cw.grid[Line(y)].to_vec()
    }

    #[test]
    fn colored_erase_is_fill_trimmed_on_shrink_and_extended_on_grow() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(&mut cw, b"ab\x1b[44m\x1b[K\x1b[0m\r\n");
        assert_eq!(cw.grid.header(Line(0)).occ(), 2);
        let original = row_cells(&cw, 0);
        assert!(original[2..].iter().all(|c| c.is_bg_only()));

        assert!(assert_shrink_paths_agree(&cw, 9, "colored erase"));
        cw.resize(CrosswordsSize::new(9, 3));
        assert_eq!(cw.grid.history_size(), 0);
        assert!(!cw.grid[Line(0)][Column(8)].wrapline());
        assert_eq!(row_cells(&cw, 0), original[..9].to_vec());

        cw.resize(CrosswordsSize::new(10, 3));
        assert_eq!(row_cells(&cw, 0), original);
    }

    #[test]
    fn colored_line_that_wraps_round_trips_its_fill() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(&mut cw, b"abcdefg\x1b[44m\x1b[K\x1b[0m\r\n");
        let original = row_cells(&cw, 0);

        assert_shrink_paths_agree(&cw, 5, "wrapping colored line");
        cw.resize(CrosswordsSize::new(5, 3));
        assert!(cw.grid[Line(0)][Column(4)].wrapline());
        let continuation = row_cells(&cw, 1);
        assert_eq!(continuation[0].c(), 'f');
        assert_eq!(continuation[1].c(), 'g');
        assert!(continuation[2..].iter().all(|c| c.is_bg_only()));

        cw.resize(CrosswordsSize::new(10, 3));
        assert_eq!(row_cells(&cw, 0), original);
    }

    #[test]
    fn rows_reset_with_a_colored_template_take_the_same_shrink_on_both_paths() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(&mut cw, b"x\x1b[44m\r\n\r\n\r\n\r\n\x1b[0mab");
        let rows_before = grid_cells(&cw).len();
        assert!(assert_shrink_paths_agree(&cw, 9, "template reset rows"));
        cw.resize(CrosswordsSize::new(9, 3));
        assert_eq!(grid_cells(&cw).len(), rows_before);
    }

    #[test]
    fn alt_screen_grow_extends_a_filled_row() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(&mut cw, b"\x1b[?1049h\x1b[44m\x1b[2J\x1b[0mhi");
        cw.resize(CrosswordsSize::new(12, 3));
        let fill = cw.grid[Line(1)][Column(0)];
        assert!(GridSquare::is_fill(&fill) && fill != Square::default());
        assert_eq!(cw.grid[Line(1)][Column(11)], fill);
        assert_eq!(cw.grid[Line(0)][Column(11)], cw.grid[Line(0)][Column(9)]);
    }

    #[test]
    fn editing_a_row_inside_the_margins_ends_its_soft_wrap() {
        for edit in ["\x1b[@", "\x1b[P", "\x1b['}", "\x1b['~"] {
            let (mut cw, mut parser) = small_term(10);
            parser.advance(&mut cw, b"abcdefghijkl");
            assert!(cw.grid[Line(0)][Column(9)].wrapline());
            parser.advance(&mut cw, b"\x1b[?69h\x1b[2;5s\x1b[1;3H");
            parser.advance(&mut cw, edit.as_bytes());
            assert!(!cw.grid[Line(0)][Column(9)].wrapline(), "{edit:?}");
        }
    }

    #[test]
    fn delete_chars_past_line_end_keeps_cells_left_of_cursor() {
        let (mut cw, mut parser) = small_term(10);
        parser.advance(&mut cw, b"abcdefghij\x1b[1;6H\x1b[50P");
        let text: String = (0..10).map(|x| cw.grid[Line(0)][Column(x)].c()).collect();
        assert_eq!(text, "abcde\0\0\0\0\0");
        assert_eq!(cw.grid.header(Line(0)).occ(), 5);
    }

    #[test]
    fn shrink_with_stale_occ_and_empty_tail_matches_full_reflow() {
        let (mut fast, mut parser_a) = small_term(10);
        let (mut full, mut parser_b) = small_term(10);
        for cw_parser in [(&mut fast, &mut parser_a), (&mut full, &mut parser_b)] {
            let (cw, parser) = cw_parser;
            parser.advance(cw, b"abc\r\nde\r\nf");
            cw.grid.header_mut(Line(0)).set_occ(10);
        }
        assert!(assert_shrink_paths_agree(&fast, 9, "stale occ"));
        fast.resize(CrosswordsSize::new(9, 3));
        full.resize(CrosswordsSize::new(9, 3));
        assert_eq!(grid_cells(&fast), grid_cells(&full));
        assert_eq!(fast.grid.header(Line(0)).occ(), 9);
    }

    #[test]
    fn shrink_after_default_erase_takes_fast_path() {
        let (mut cw, mut parser) = small_term(10);
        for i in 0..20 {
            parser.advance(&mut cw, format!("ln{i}\x1b[K\r\n").as_bytes());
        }
        assert!(cw.grid.raw.rows().all(|row| row.occ() <= 9));
        let before = grid_cells(&cw);
        cw.resize(CrosswordsSize::new(9, 3));
        let after = grid_cells(&cw);
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(&after) {
            assert_eq!(&b[..9], &a[..]);
        }
    }

    fn grid_rows(grid: &Grid<Square>) -> Vec<Vec<Square>> {
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        (top..=bottom).map(|y| grid[Line(y)].to_vec()).collect()
    }

    fn assert_shrink_paths_agree<T: EventListener>(
        cw: &Crosswords<T>,
        columns: usize,
        context: &str,
    ) -> bool {
        let reflow = !cw.mode.contains(Mode::ALT_SCREEN);
        let lines = cw.grid.screen_lines();
        let fast_eligible = cw.grid.raw.rows().all(|row| {
            row.occ() <= columns
                || row.cells().get(columns..).is_none_or(|tail| {
                    tail.iter().all(|c| GridSquare::is_empty(c) || c.is_fill())
                })
        });
        let mut fast = cw.grid.clone();
        let mut full = cw.grid.clone();
        fast.track_reflow_remap = false;
        full.track_reflow_remap = true;
        fast.resize(reflow, lines, columns);
        full.resize(reflow, lines, columns);
        let (fr, ur) = (grid_rows(&fast), grid_rows(&full));
        if fr != ur {
            let show = |r: &Vec<Square>| -> String {
                r.iter()
                    .map(|c| {
                        if c.is_bg_only() {
                            'B'
                        } else if c.style_id_checked().unwrap_or(0) != 0 && c.c() == '\0'
                        {
                            'S'
                        } else if c.c() == '\0' {
                            '.'
                        } else {
                            c.c()
                        }
                    })
                    .collect::<String>()
                    + if r.last().is_some_and(|c| c.wrapline()) {
                        "~"
                    } else {
                        ""
                    }
            };
            let before = grid_rows(&cw.grid);
            panic!(
                "paths differ ({} vs {} rows): {context}\nbefore:\n{}\nfast:\n{}\nfull:\n{}",
                fr.len(),
                ur.len(),
                before.iter().map(show).collect::<Vec<_>>().join("\n"),
                fr.iter().map(show).collect::<Vec<_>>().join("\n"),
                ur.iter().map(show).collect::<Vec<_>>().join("\n"),
            );
        }
        assert_eq!(fast.cursor.pos, full.cursor.pos, "{context}");
        assert_eq!(
            fast.cursor.should_wrap, full.cursor.should_wrap,
            "{context}"
        );
        assert_eq!(fast.display_offset(), full.display_offset(), "{context}");
        assert_eq!(fast.saved_cursor.pos, full.saved_cursor.pos, "{context}");
        fast_eligible
    }

    fn grid_cells<T: EventListener>(cw: &Crosswords<T>) -> Vec<Vec<Square>> {
        let top = cw.grid.topmost_line().0;
        let bottom = cw.grid.bottommost_line().0;
        (top..=bottom).map(|y| cw.grid[Line(y)].to_vec()).collect()
    }

    #[test]
    fn shrink_fast_path_matches_full_reflow() {
        let mut fast_hits = 0;
        for seed in 1..=80u64 {
            let mut rng_a = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut rng_b = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let make = || {
                Crosswords::new(
                    CrosswordsSize::new(16, 6),
                    CursorShape::Block,
                    VoidListener {},
                    crate::event::WindowId::from(0),
                    0,
                    40,
                )
            };
            let (mut fast, mut full) = (make(), make());
            let mut parser_a = crate::performer::handler::Processor::default();
            let mut parser_b = crate::performer::handler::Processor::default();
            for burst in 0..120 {
                let what = random_burst(&mut fast, &mut parser_a, &mut rng_a);
                random_burst(&mut full, &mut parser_b, &mut rng_b);
                let cols = fast.grid.columns();
                if cols < 3 {
                    continue;
                }
                let context = format!("seed {seed}, burst {burst}: {what}");
                fast_hits +=
                    assert_shrink_paths_agree(&fast, cols - 1, &context) as usize;
                let lines = fast.grid.screen_lines();
                fast.resize(CrosswordsSize::new(cols - 1, lines));
                full.resize(CrosswordsSize::new(cols - 1, lines));
                assert_eq!(grid_cells(&fast), grid_cells(&full), "{context}");
                assert_occ_contract(&fast, &context);
            }
        }
        assert!(fast_hits > 0);
    }

    // The snapshot a frontend keeps across frames, copying only the
    // rows the damage names, must equal one taken from scratch after
    // every burst. Any operation that changes a visible row without
    // marking it shows up here as a stale row, with the seed and the
    // burst that did it.
    #[test]
    fn an_incremental_snapshot_matches_a_fresh_one_after_random_bursts() {
        use crate::event::TerminalDamage;
        let mut rotations = 0;
        for seed in 1..=60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut cw = Crosswords::new(
                CrosswordsSize::new(12, 5),
                CursorShape::Block,
                VoidListener {},
                crate::event::WindowId::from(0),
                0,
                40,
            );
            let mut parser = crate::performer::handler::Processor::default();
            let mut rows = Vec::new();
            let mut row_styles = Vec::new();
            let mut extras = rustc_hash::FxHashMap::default();
            let mut history: std::collections::VecDeque<String> =
                std::collections::VecDeque::new();
            let mut previous: Vec<Vec<Square>> = Vec::new();
            for burst in 0..400 {
                let what = random_burst(&mut cw, &mut parser, &mut rng);
                history.push_back(what);
                if history.len() > 4 {
                    history.pop_front();
                }
                // What the burst itself marked.
                let full_before = cw.is_fully_damaged();
                let offset = cw.display_offset() as i32;
                let dirty_before: Vec<bool> = (0..cw.grid.screen_lines() as i32)
                    .map(|y| cw.grid.header(Line(y - offset)).dirty())
                    .collect();
                // The frontends' order: peek, consume, copy.
                let peeked = cw.peek_damage_event();
                let damage = peeked.unwrap_or(TerminalDamage::Noop);
                cw.reset_damage();
                let rotation =
                    cw.snapshot_visible(&damage, &mut rows, &mut row_styles, &mut extras);
                if let Some(rotation) = rotation {
                    assert!(
                        matches!(damage, TerminalDamage::Scroll(_)),
                        "a rotation the peek did not report: seed {seed}, burst {burst}"
                    );
                    rotation.rotate(&mut previous);
                    rotations += 1;
                }
                let exposed =
                    |y: usize| rotation.is_some_and(|r| r.exposed().contains(&y));

                let mut fresh_rows = Vec::new();
                let mut fresh_styles = Vec::new();
                let mut fresh_extras = rustc_hash::FxHashMap::default();
                snap(
                    &mut cw,
                    &TerminalDamage::Full,
                    &mut fresh_rows,
                    &mut fresh_styles,
                    &mut fresh_extras,
                );

                let context = || {
                    format!(
                        "seed {seed}, burst {burst}, damage {damage:?}, last bursts {:?}",
                        history
                    )
                };
                // A burst that changed what is on screen must have been
                // one the reader announces: the snapshot path above
                // copies dirty rows even on a quiet frame, but the
                // renderer is only woken when the peek says so.
                let fresh_cells: Vec<Vec<Square>> =
                    fresh_rows.iter().map(|row| row.inner.to_vec()).collect();
                if fresh_cells != previous {
                    assert!(
                        peeked.is_some(),
                        "the screen changed and no damage was reported: {}",
                        context()
                    );
                }
                // Every row that changed carried its own mark, or the
                // frame was full.
                for (y, fresh) in fresh_cells.iter().enumerate() {
                    if previous.get(y) != Some(fresh) {
                        assert!(
                            full_before || dirty_before[y] || exposed(y),
                            "row {y} changed without a mark: {}",
                            context()
                        );
                    }
                }
                previous = fresh_cells;
                assert_eq!(rows.len(), fresh_rows.len(), "{}", context());
                for (y, (kept, fresh)) in rows.iter().zip(&fresh_rows).enumerate() {
                    assert_eq!(kept.inner, fresh.inner, "row {y} cells: {}", context());
                    assert_eq!(
                        (
                            kept.has_styles(),
                            kept.has_extras(),
                            kept.kitty_virtual_placeholder()
                        ),
                        (
                            fresh.has_styles(),
                            fresh.has_extras(),
                            fresh.kitty_virtual_placeholder()
                        ),
                        "row {y} flags: {}",
                        context()
                    );
                    assert_eq!(
                        row_styles[y],
                        fresh_styles[y],
                        "row {y} styles: {}",
                        context()
                    );
                    for sq in &fresh.inner {
                        if let Some(id) = sq.extras_id_checked() {
                            assert_eq!(
                                extras.get(&id),
                                fresh_extras.get(&id),
                                "row {y} extras {id}: {}",
                                context()
                            );
                        }
                    }
                }
            }
        }
        assert!(rotations > 100, "only {rotations} snapshots rotated");
    }

    #[test]
    fn style_sweep_bounds_table_under_unique_style_churn() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();

        // Overwrite one cell with tens of thousands of distinct styles;
        // only a handful stay referenced, so the sweep must keep the
        // table well below the number of styles ever interned.
        let total = 40_000u32;
        for i in 0..total {
            cw.goto(Line(0), Column(0));
            cw.terminal_attribute(Attr::Background(AnsiColor::Spec(ColorRgb {
                r: (i & 0xFF) as u8,
                g: ((i >> 8) & 0xFF) as u8,
                b: ((i >> 16) & 0xFF) as u8,
            })));
            cw.input('x');
        }
        assert!(
            cw.grid.styles().len() < 35_000,
            "sweep never reclaimed ids: table has {} entries after {} interns",
            cw.grid.styles().len(),
            total,
        );

        // The last style written is still live and resolves correctly.
        let last = total - 1;
        let sq = cw.grid[Line(0)][Column(0)];
        assert_eq!(
            cw.grid.style_of(&sq).bg,
            AnsiColor::Spec(ColorRgb {
                r: (last & 0xFF) as u8,
                g: ((last >> 8) & 0xFF) as u8,
                b: ((last >> 16) & 0xFF) as u8,
            }),
        );
    }

    #[test]
    fn styled_write_sets_row_hint() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();
        cw.input('a');
        assert!(!cw.grid.header(Line(0)).has_styles());

        cw.terminal_attribute(Attr::Background(AnsiColor::Spec(ColorRgb {
            r: 1,
            g: 2,
            b: 3,
        })));
        cw.input('b');
        assert!(cw.grid.header(Line(0)).has_styles());
        assert!(!cw.grid.header(Line(1)).has_styles());
    }

    #[test]
    fn wide_wrap_carries_row_hint_to_next_row() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();
        cw.terminal_attribute(Attr::Background(AnsiColor::Spec(ColorRgb {
            r: 9,
            g: 9,
            b: 9,
        })));
        // Styled wide char at the last column wraps the base onto the
        // next row; the hint must travel with it.
        cw.goto(Line(0), Column(3));
        cw.input('你');
        assert!(cw.grid.header(Line(1)).has_styles());
    }

    #[test]
    fn styled_blank_fills_flag_rows_and_bg_only_fills_do_not() {
        use crate::config::colors::{AnsiColor, NamedColor};
        let mut cw = make_crosswords();

        // Truecolor / palette backgrounds erase via bg-only cells, which
        // carry no style id: the hint must stay clear.
        cw.terminal_attribute(Attr::Background(AnsiColor::Indexed(42)));
        cw.erase_chars(Column(2));
        assert!(!cw.grid.header(Line(0)).has_styles());

        // Special named backgrounds fall back to an interned style, so
        // the fill must flag the row.
        cw.terminal_attribute(Attr::Background(AnsiColor::Named(NamedColor::DimRed)));
        cw.goto(Line(1), Column(0));
        cw.erase_chars(Column(2));
        assert!(cw.grid.header(Line(1)).has_styles());
    }

    #[test]
    fn scrolled_styled_rows_keep_hint_in_history() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();
        let teal = AnsiColor::Spec(ColorRgb { r: 0, g: 90, b: 90 });
        cw.terminal_attribute(Attr::Background(teal));
        cw.input('x');
        cw.terminal_attribute(Attr::Reset);

        // Scroll the styled row into history; the flag must travel with
        // it so the sweep keeps its id live.
        for _ in 0..8 {
            cw.goto(Line(3), Column(0));
            cw.index();
        }
        cw.grid.reclaim_styles();
        assert!(cw.grid.styles().iter().any(|s| s.bg == teal));
    }

    #[test]
    fn unstyled_session_never_flags_rows() {
        let mut cw = make_crosswords();
        for _ in 0..3 {
            cw.input('a');
            cw.index();
        }
        let styled_rows = cw.grid.raw.rows().filter(|r| r.has_styles()).count();
        assert_eq!(styled_rows, 0);
        // And the sweep over such a grid frees nothing and trips no
        // skip-contract assertion.
        let len = cw.grid.styles().len();
        cw.grid.reclaim_styles();
        assert_eq!(cw.grid.styles().len(), len);
    }

    #[test]
    fn sweep_keeps_styles_through_column_reflow() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();
        let purple = AnsiColor::Spec(ColorRgb {
            r: 120,
            g: 0,
            b: 200,
        });
        cw.terminal_attribute(Attr::Background(purple));
        for _ in 0..4 {
            cw.input('x');
        }
        cw.terminal_attribute(Attr::Reset);

        // Reflow to narrower and back: styled cells splice across rows,
        // and the conservative row hints must keep their ids live
        // through both sweeps.
        cw.resize(CrosswordsSize::new(2, 4));
        cw.grid.reclaim_styles();
        assert!(cw.grid.styles().iter().any(|s| s.bg == purple));

        cw.resize(CrosswordsSize::new(4, 4));
        cw.grid.reclaim_styles();
        let found = cw.grid.raw.rows().any(|row| {
            row.cells()
                .iter()
                .any(|sq| !sq.is_bg_only() && cw.grid.style_of(sq).bg == purple)
        });
        assert!(found, "reflowed styled cells lost their style after sweeps");
    }

    #[test]
    fn sweep_keeps_styles_of_rows_cached_by_a_shrink() {
        use crate::config::colors::{AnsiColor, ColorRgb};
        let mut cw = make_crosswords();

        // Style the bottom row, then move the cursor to the top and
        // reset the SGR state so no cursor template keeps the style
        // alive on its own.
        let green = AnsiColor::Spec(ColorRgb {
            r: 0,
            g: 200,
            b: 50,
        });
        cw.goto(Line(3), Column(0));
        cw.terminal_attribute(Attr::Background(green));
        cw.input('x');
        cw.terminal_attribute(Attr::Reset);
        cw.goto(Line(0), Column(0));
        cw.input('y');

        // Shrinking the window drops the bottom rows into Storage's
        // hidden cache (content intact, re-exposed verbatim by a later
        // grow), so the sweep must keep their style ids live.
        cw.resize(CrosswordsSize::new(4, 2));
        cw.grid.reclaim_styles();
        assert!(
            cw.grid.styles().iter().any(|s| s.bg == green),
            "sweep freed a style still referenced by a cached row",
        );

        // Growing back keeps the row (visible or in history) with its
        // style still resolving against the swept table.
        cw.resize(CrosswordsSize::new(4, 4));
        let found = cw.grid.raw.rows().any(|row| {
            row.cells()
                .iter()
                .any(|sq| !sq.is_bg_only() && cw.grid.style_of(sq).bg == green)
        });
        assert!(found, "cached row lost its style across shrink/grow");
    }

    #[test]
    fn terminal_attributes_preserve_blink_kind() {
        use crate::crosswords::style::StyleFlags;

        let mut cw = make_crosswords();
        cw.terminal_attribute(Attr::BlinkSlow);
        let style = cw.grid.template_style();
        assert!(style.flags.contains(StyleFlags::SLOW_BLINK));
        assert!(!style.flags.contains(StyleFlags::RAPID_BLINK));

        cw.terminal_attribute(Attr::BlinkFast);
        let style = cw.grid.template_style();
        assert!(!style.flags.contains(StyleFlags::SLOW_BLINK));
        assert!(style.flags.contains(StyleFlags::RAPID_BLINK));

        cw.terminal_attribute(Attr::CancelBlink);
        let style = cw.grid.template_style();
        assert!(!style.flags.intersects(StyleFlags::ALL_BLINK));

        // And the flags survive interning when a glyph is written.
        cw.terminal_attribute(Attr::BlinkSlow);
        cw.input('x');
        let sq = cw.grid[Line(0)][Column(0)];
        assert!(cw.grid.style_of(&sq).flags.contains(StyleFlags::SLOW_BLINK));
    }

    // Minimum-valid simple glyph: one contour, one on-curve point.
    #[cfg(feature = "graphics")]
    fn minimal_glyf_bytes() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours
        v.extend_from_slice(&[0u8; 8]); // bounding box
        v.extend_from_slice(&0u16.to_be_bytes()); // endPtsOfContours[0]
        v.extend_from_slice(&0u16.to_be_bytes()); // instructionLength
        v.push(0x01); // flags: on-curve, no shorts
        v.extend_from_slice(&0i16.to_be_bytes()); // x delta
        v.extend_from_slice(&0i16.to_be_bytes()); // y delta
        v
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    fn glyf_payload(
        bytes: Vec<u8>,
        upm: u16,
    ) -> crate::ansi::glyph_protocol::GlyphPayload {
        crate::ansi::glyph_protocol::GlyphPayload::Glyf { glyf: bytes, upm }
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    fn registry_contains(cw: &Crosswords<VoidListener>, cp: u32) -> bool {
        cw.glyph_registry.as_ref().is_some_and(|r| r.contains(cp))
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    fn registry_len(cw: &Crosswords<VoidListener>) -> usize {
        cw.glyph_registry.as_ref().map_or(0, |r| r.len())
    }

    #[test]
    fn semantic_prompt_marks_and_navigation() {
        use crate::crosswords::grid::row::SemanticPrompt;
        use crate::crosswords::semantic::SemanticMark;

        let mut cw = make_crosswords();
        // Three prompts, each followed by two lines of output. The
        // 4-row screen pushes earlier prompts into scrollback.
        for _ in 0..3 {
            cw.set_semantic_mark(SemanticMark::Prompt {
                kind: SemanticPrompt::Prompt,
                fresh_line: false,
            });
            cw.set_semantic_mark(SemanticMark::CommandEnd);
            cw.index();
            cw.index();
            cw.index();
        }
        assert_eq!(cw.grid.history_size(), 6);
        assert_eq!(
            cw.grid.header(Line(-6)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
        assert_eq!(
            cw.grid.header(Line(-3)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
        assert_eq!(
            cw.grid.header(Line(0)).semantic_prompt(),
            SemanticPrompt::Prompt
        );

        cw.scroll_to_prompt(false);
        assert_eq!(cw.display_offset(), 3);
        cw.scroll_to_prompt(false);
        assert_eq!(cw.display_offset(), 6);
        // No prompt further up: stays put.
        cw.scroll_to_prompt(false);
        assert_eq!(cw.display_offset(), 6);

        cw.scroll_to_prompt(true);
        assert_eq!(cw.display_offset(), 3);
        cw.scroll_to_prompt(true);
        assert_eq!(cw.display_offset(), 0);
        cw.scroll_to_prompt(true);
        assert_eq!(cw.display_offset(), 0);
    }

    #[test]
    fn semantic_prompt_run_counts_as_one() {
        use crate::crosswords::grid::row::SemanticPrompt;

        let mut cw = make_crosswords();
        for _ in 0..6 {
            cw.index();
        }
        // A two-row prompt: continuation directly below the start.
        cw.grid
            .header_mut(Line(-3))
            .set_semantic_prompt(SemanticPrompt::Prompt);
        cw.grid
            .header_mut(Line(-2))
            .set_semantic_prompt(SemanticPrompt::PromptContinuation);

        cw.scroll_to_prompt(false);
        assert_eq!(cw.display_offset(), 3);
        cw.scroll_to_prompt(false);
        assert_eq!(cw.display_offset(), 3);
    }

    #[test]
    fn shell_integration_oscs_dispatch_from_raw_bytes() {
        use crate::crosswords::grid::row::SemanticPrompt;
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        // A prompt mark, a full A/B/C/D cycle with options, and an
        // iTerm2 SetUserVar (not implemented, must be ignored without
        // disturbing the marks), bell-terminated like shells emit them.
        let bytes = b"]133;A;aid=1prompt]133;Bcmd
]133;Cout
]133;D;0]1337;SetUserVar=foo=aGVsbG8=";
        processor.advance(&mut cw, bytes);

        assert_eq!(
            cw.grid.header(Line(0)).semantic_prompt(),
            SemanticPrompt::Prompt
        );
        assert_eq!(
            cw.grid.header(Line(1)).semantic_prompt(),
            SemanticPrompt::None
        );
    }

    #[test]
    fn grid_iterator_survives_stale_positions() {
        let mut cw = make_crosswords();
        for _ in 0..6 {
            cw.index();
        }
        // Every row has the grid's width (the storage's pages have one),
        // so a walk reaches the end of the history.
        let start = Pos::new(Line(-3), Column(0));
        let _ = cw.grid.iter_from(start).count();

        // A stale position beyond the grid's history must end the
        // iteration instead of panicking.
        let stale = Pos::new(Line(-40), Column(0));
        assert_eq!(cw.grid.iter_from(stale).count(), 0);
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_registry_is_none_until_first_register() {
        let cw = make_crosswords();
        assert!(cw.glyph_registry.is_none());
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_register_populates_registry() {
        let mut cw = make_crosswords();

        let glyf = minimal_glyf_bytes();
        // U+100000 is the first codepoint of the registration block.
        let res = Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(glyf, 1000),
            1,
            Default::default(),
        );
        assert!(res.is_ok());
        assert!(cw.glyph_registry.is_some());
        assert!(registry_contains(&cw, 0x10_0000));
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_answers_an_unsupported_format() {
        let (mut cw, events) = make_crosswords_with_events(2);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b_25a1;r;cp=100003;fmt=woff2;AAAA\x1b\\");
        assert_eq!(
            pty_writes(&events),
            vec![
                "\x1b_25a1;r;cp=100003;status=1;reason=unsupported_format\x1b\\"
                    .to_string()
            ]
        );
        assert!(cw.glyph_registry.is_none());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_registers_a_vector_glyph_from_the_wire() {
        let (mut cw, events) = make_crosswords_with_events(2);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(
            &mut cw,
            // A clip, a gradient fill and a butt/miter stroke: everything
            // in the grammar survives the APC framing (no `;` inside).
            b"\x1b_25a1;r;cp=100002;fmt=vg;vb=0,0,24,24;clip=1,nonzero:M0 0h12v24H0Z|fill=nonzero,rad(9 9 0 12 12 10 m 1 0 0 1 0 0 / 0 fg / 1 #e5534b80):M4 4h16v16H4Z|stroke=2/butt/miter,#e5534bff:M6 12h12\x1b\\",
        );
        assert_eq!(
            pty_writes(&events),
            vec!["\x1b_25a1;r;cp=100002;status=0\x1b\\".to_string()]
        );
        let stored = cw.glyph_registry.as_ref().unwrap().get(0x10_0002).unwrap();
        assert!(matches!(
            &*stored.payload,
            rio_graphics::glyph::glyph_registry::StoredPayload::Vector { glyph }
                if glyph.layers.len() == 3
        ));
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn full_reset_clears_glyph_registrations() {
        let mut cw = make_crosswords();
        Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(minimal_glyf_bytes(), 1000),
            1,
            Default::default(),
        )
        .unwrap();
        assert!(registry_contains(&cw, 0x10_0000));
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1bc");
        assert!(!registry_contains(&cw, 0x10_0000));
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_register_rejects_outside_the_block() {
        use crate::ansi::glyph_protocol::RegisterError;
        let mut cw = make_crosswords();

        // 'a', a Nerd Fonts icon in the basic PUA, PUA-A, and PUA-B past
        // the block: all refused, and the registry is never allocated.
        for cp in [0x61, 0xE0A0, 0xF_0000, 0x10_0400] {
            let res = Handler::glyph_register(
                &mut cw,
                cp,
                glyf_payload(minimal_glyf_bytes(), 1000),
                1,
                Default::default(),
            );
            assert_eq!(res, Err(RegisterError::OutOfNamespace));
        }
        assert!(cw.glyph_registry.is_none());
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_register_rejects_hinted_payload() {
        use crate::ansi::glyph_protocol::RegisterError;
        let mut cw = make_crosswords();

        let mut v = Vec::new();
        v.extend_from_slice(&1i16.to_be_bytes());
        v.extend_from_slice(&[0u8; 8]);
        v.extend_from_slice(&0u16.to_be_bytes()); // endPts[0]
        v.extend_from_slice(&1u16.to_be_bytes()); // instructionLength = 1
        v.push(0x00); // the instruction
        v.push(0x01); // on-curve flag
        v.extend_from_slice(&0i16.to_be_bytes());
        v.extend_from_slice(&0i16.to_be_bytes());

        let res = Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(v, 1000),
            1,
            Default::default(),
        );
        assert_eq!(res, Err(RegisterError::HintingUnsupported));
        // Decode failed before the registry was touched, so it stays
        // uninitialised.
        assert!(cw.glyph_registry.is_none());
    }

    // A simple glyph declaring `n` points in almost no wire bytes:
    // the §8.2 decode-amplification payload.
    #[cfg(feature = "graphics")]
    fn dense_glyf_bytes(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours
        v.extend_from_slice(&[0u8; 8]); // bounding box
        v.extend_from_slice(&((n - 1) as u16).to_be_bytes()); // endPts
        v.extend_from_slice(&0u16.to_be_bytes()); // instructionLength
        let flag = 0x01 | 0x08 | 0x10 | 0x20; // on-curve|repeat|x-same|y-same
        let mut left = n;
        while left > 0 {
            let run = left.min(255);
            v.push(flag);
            v.push((run - 1) as u8);
            left -= run;
        }
        v
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_register_rejects_oversized_outline() {
        use crate::ansi::glyph_protocol::RegisterError;
        use rio_graphics::glyph::glyf_decode::MAX_DECODED_POINTS;
        let mut cw = make_crosswords();

        let v = dense_glyf_bytes(MAX_DECODED_POINTS + 1);
        let res = Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(v, 1000),
            1,
            Default::default(),
        );
        assert_eq!(res, Err(RegisterError::OutlineTooLarge));
        assert!(cw.glyph_registry.is_none());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_register_rejects_container_over_budget() {
        use crate::ansi::glyph_protocol::{ColrContainer, GlyphPayload, RegisterError};
        use rio_graphics::glyph::glyf_decode::MAX_DECODED_POINTS;
        let mut cw = make_crosswords();

        // Each outline is under the per-outline budget, but together
        // they blow the per-registration budget. The budget check runs
        // before COLR validation, so junk table bytes are fine here.
        let half = MAX_DECODED_POINTS / 2 + 1;
        let container = ColrContainer {
            glyphs: vec![dense_glyf_bytes(half), dense_glyf_bytes(half)],
            colr: vec![0u8; 4],
            cpal: Vec::new(),
        };
        let res = Handler::glyph_register(
            &mut cw,
            0x10_0000,
            GlyphPayload::ColrV0 {
                container,
                upm: 1000,
            },
            1,
            Default::default(),
        );
        assert_eq!(res, Err(RegisterError::OutlineTooLarge));
        assert!(cw.glyph_registry.is_none());

        // The same total spread across outlines that stay within the
        // budget registers fine.
        let container = ColrContainer {
            glyphs: vec![
                dense_glyf_bytes(MAX_DECODED_POINTS / 2),
                dense_glyf_bytes(MAX_DECODED_POINTS / 2),
            ],
            colr: vec![0u8; 4],
            cpal: Vec::new(),
        };
        let res = Handler::glyph_register(
            &mut cw,
            0x10_0000,
            GlyphPayload::ColrV0 {
                container,
                upm: 1000,
            },
            1,
            Default::default(),
        );
        assert!(res.is_ok());
        assert!(registry_contains(&cw, 0x10_0000));
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_clear_before_any_register_is_noop() {
        let mut cw = make_crosswords();
        Handler::glyph_clear(&mut cw, None);
        // No panic, registry still absent.
        assert!(cw.glyph_registry.is_none());
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_clear_all_wipes_registry() {
        let mut cw = make_crosswords();
        Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(minimal_glyf_bytes(), 1000),
            1,
            Default::default(),
        )
        .unwrap();
        Handler::glyph_register(
            &mut cw,
            0x10_0001,
            glyf_payload(minimal_glyf_bytes(), 1000),
            1,
            Default::default(),
        )
        .unwrap();
        assert_eq!(registry_len(&cw), 2);

        Handler::glyph_clear(&mut cw, None);
        // Clear-all empties the registry but leaves the Arc in place,
        // since a program that cleared once will likely register again.
        assert_eq!(registry_len(&cw), 0);
        assert!(cw.glyph_registry.is_some());
    }

    #[cfg(feature = "graphics")]
    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_width_does_not_change_layout() {
        use crate::crosswords::square::Wide;
        let mut cw = make_crosswords();

        // A width=2 registration must NOT reserve two cells: the
        // declared width is a render-time hint only, so the logical
        // layout stays consistent with system wcwidth (1 for the block). This
        // keeps the cursor / selection / copy in sync with width-unaware
        // consumers; the glyph overflows into the next cell in pixels at
        // render time.
        Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(minimal_glyf_bytes(), 1000),
            2,
            Default::default(),
        )
        .unwrap();
        Handler::input(&mut cw, '\u{100000}');

        let row = cw.grid.cursor.pos.row;
        assert!(matches!(cw.grid[row][Column(0)].wide(), Wide::Narrow));
        assert_eq!(
            cw.grid.cursor.pos.col,
            Column(1),
            "registered glyph advances the cursor by one cell"
        );
    }

    /// The registration the cell at (line, col) was printed with.
    #[cfg(feature = "graphics")]
    fn bound_version<U: EventListener>(
        cw: &Crosswords<U>,
        line: i32,
        col: usize,
    ) -> Option<u32> {
        let sq = cw.grid[Line(line)][Column(col)];
        sq.extras_id()
            .and_then(|id| cw.grid.extras_table.get(id))
            .and_then(|extras| extras.glyph)
    }

    #[cfg(feature = "graphics")]
    fn register_upm<U: EventListener>(cw: &mut Crosswords<U>, cp: u32, upm: u16) {
        // Same outline, different upm: a different registration.
        Handler::glyph_register(
            cw,
            cp,
            glyf_payload(minimal_glyf_bytes(), upm),
            1,
            Default::default(),
        )
        .unwrap();
    }

    #[cfg(feature = "graphics")]
    fn current_version(cw: &Crosswords<VoidListener>, cp: u32) -> u32 {
        cw.glyph_registry.as_ref().unwrap().get(cp).unwrap().version
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_binds_registrations_when_printed() {
        // Spec §6.3: a cell keeps the registration it was printed with.
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        let first = current_version(&cw, 0x10_0000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());

        cw.reset_damage();
        register_upm(&mut cw, 0x10_0000, 2048);
        let second = current_version(&cw, 0x10_0000);
        // Registering changes nothing on screen, so nothing repaints
        // (only the first registration does, see below).
        assert!(!cw.is_fully_damaged());
        parser.advance(&mut cw, "\u{100000}".as_bytes());

        Handler::glyph_clear(&mut cw, Some(0x10_0000));
        assert!(!cw.is_fully_damaged());
        parser.advance(&mut cw, "\u{100000}".as_bytes());

        assert_eq!(bound_version(&cw, 0, 0), Some(first));
        assert_eq!(bound_version(&cw, 0, 1), Some(second));
        // Printed with nothing registered: nothing to bind.
        assert_eq!(bound_version(&cw, 0, 2), None);
        // The text is the codepoint either way.
        for col in 0..3 {
            assert_eq!(cw.grid[Line(0)][Column(col)].c(), '\u{100000}');
        }
        let registry = cw.glyph_registry.as_ref().unwrap();
        assert!(registry.get_version(first).is_some());
        assert!(registry.get_version(second).is_some());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_first_registration_repaints_once() {
        // The renderer gets the registry through an event; one repaint
        // covers text printed before it arrives.
        let mut cw = make_crosswords();
        cw.reset_damage();
        register_upm(&mut cw, 0x10_0000, 1000);
        assert!(cw.is_fully_damaged());
        cw.reset_damage();
        register_upm(&mut cw, 0x10_0001, 1000);
        assert!(!cw.is_fully_damaged());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_text_printed_before_a_registration_stays_unbound() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0001, 1000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        register_upm(&mut cw, 0x10_0000, 1000);
        assert_eq!(bound_version(&cw, 0, 0), None);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_binds_inside_a_bulk_print_run() {
        // The bulk writers fill a run from one template; block
        // codepoints leave the run so each gets its own binding.
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        register_upm(&mut cw, 0x10_0001, 1000);
        let a = current_version(&cw, 0x10_0000);
        let b = current_version(&cw, 0x10_0001);
        parser.advance(&mut cw, "\u{e9}\u{100000}\u{100001}\u{e8}".as_bytes());
        assert_eq!(bound_version(&cw, 0, 0), None);
        assert_eq!(bound_version(&cw, 0, 1), Some(a));
        assert_eq!(bound_version(&cw, 0, 2), Some(b));
        assert_eq!(bound_version(&cw, 0, 3), None);
        assert_eq!(cw.grid[Line(0)][Column(3)].c(), '\u{e8}');
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_binding_keeps_hyperlinks_and_marks() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        let version = current_version(&cw, 0x10_0000);
        // Inside an OSC 8 link, then a combining mark on the same cell.
        parser.advance(&mut cw, b"\x1b]8;;https://example.com\x1b\\");
        parser.advance(&mut cw, "\u{100000}\u{301}".as_bytes());
        let sq = cw.grid[Line(0)][Column(0)];
        let extras = cw.grid.extras_table.get(sq.extras_id().unwrap()).unwrap();
        assert_eq!(extras.glyph, Some(version));
        assert_eq!(
            extras.hyperlink.as_ref().unwrap().uri(),
            "https://example.com"
        );
        assert_eq!(cw.grid.marks_at(Pos::new(Line(0), Column(0))), ['\u{301}']);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_print_cache_shares_one_slot_and_only_for_plain_cells() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        let version = current_version(&cw, 0x10_0000);
        let id = |cw: &Crosswords<VoidListener>, col| {
            cw.grid[Line(0)][Column(col)].extras_id()
        };
        // Plain, linked, plain: the plain cells share one slot, the
        // linked one keeps its link.
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        parser.advance(&mut cw, b"\x1b]8;;https://example.com\x1b\\");
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        parser.advance(&mut cw, b"\x1b]8;;\x1b\\");
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        assert_eq!(id(&cw, 0), id(&cw, 2));
        assert_ne!(id(&cw, 0), id(&cw, 1));
        let linked = cw.grid.extras_table.get(id(&cw, 1).unwrap()).unwrap();
        assert_eq!(linked.glyph, Some(version));
        assert!(linked.hyperlink.is_some());
        let plain = cw.grid.extras_table.get(id(&cw, 2).unwrap()).unwrap();
        assert_eq!(plain.glyph, Some(version));
        assert!(plain.hyperlink.is_none());

        // A new registration is a miss.
        register_upm(&mut cw, 0x10_0000, 2048);
        let second = current_version(&cw, 0x10_0000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        assert_eq!(bound_version(&cw, 0, 3), Some(second));
        assert_eq!(bound_version(&cw, 0, 2), Some(version));
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_print_cache_forgets_slots_the_sweep_frees() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        let version = current_version(&cw, 0x10_0000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        let freed = cw.grid[Line(0)][Column(0)].extras_id().unwrap();
        // Overwrite it, sweep, and give its slot to a link.
        parser.advance(&mut cw, b"\rx");
        cw.grid.reclaim_extras();
        parser.advance(
            &mut cw,
            b"\r\x1b]8;;https://example.com\x1b\\y\x1b]8;;\x1b\\",
        );
        assert_eq!(cw.grid[Line(0)][Column(0)].extras_id(), Some(freed));
        // Printing the glyph again must not reuse the link's slot.
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        assert_eq!(bound_version(&cw, 0, 1), Some(version));
        let sq = cw.grid[Line(0)][Column(1)];
        let extras = cw.grid.extras_table.get(sq.extras_id().unwrap()).unwrap();
        assert!(extras.hyperlink.is_none());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_overwritten_text_releases_its_registration() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        let first = current_version(&cw, 0x10_0000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        register_upm(&mut cw, 0x10_0000, 2048);
        assert_eq!(cw.glyph_registry.as_ref().unwrap().retired_len(), 1);
        // The only cell showing the first registration is overwritten.
        parser.advance(&mut cw, b"\rx");
        cw.reclaim_glyphs();
        let registry = cw.glyph_registry.as_ref().unwrap();
        assert!(registry.get_version(first).is_none());
        assert_eq!(registry.retired_len(), 0);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_bounds_the_registrations_text_keeps_alive() {
        // §9: replace and print a registration until MAX_RETIRED old ones
        // are still on screen. The next is refused with `no_space` until
        // the text using them is gone.
        use crate::ansi::glyph_protocol::RegisterError;
        use rio_graphics::glyph::glyph_registry::MAX_RETIRED;
        let size = CrosswordsSize::new(80, 24);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            100,
        );
        let mut parser = crate::performer::handler::Processor::default();
        for upm in 1..=MAX_RETIRED as u16 + 1 {
            register_upm(&mut cw, 0x10_0000, upm);
            parser.advance(&mut cw, "\u{100000}".as_bytes());
        }
        let registry = cw.glyph_registry.clone().unwrap();
        assert_eq!(registry.retired_len(), MAX_RETIRED);
        let over = |cw: &mut Crosswords<VoidListener>| {
            Handler::glyph_register(
                cw,
                0x10_0000,
                glyf_payload(minimal_glyf_bytes(), 9999),
                1,
                Default::default(),
            )
        };
        assert_eq!(over(&mut cw), Err(RegisterError::NoSpace));
        // Every one of them is still shown.
        assert_eq!(registry.retired_len(), MAX_RETIRED);

        // A new codepoint is refused too, since it could be printed and
        // cleared; the current one sent again adds nothing and succeeds.
        assert_eq!(
            Handler::glyph_register(
                &mut cw,
                0x10_0001,
                glyf_payload(minimal_glyf_bytes(), 1000),
                1,
                Default::default(),
            ),
            Err(RegisterError::NoSpace)
        );
        register_upm(&mut cw, 0x10_0000, MAX_RETIRED as u16 + 1);
        assert_eq!(registry.retired_len(), MAX_RETIRED);

        // Overwrite the text that used them (all of it is on screen: 1025
        // cells in 80 columns), and the space is back right away.
        parser.advance(&mut cw, b"\x1b[H");
        parser.advance(&mut cw, " ".repeat(80 * 14).as_bytes());
        assert_eq!(over(&mut cw), Ok(()));
        assert_eq!(registry.retired_len(), 1);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_bound_holds_when_clearing_retires() {
        // Register, print, clear: every round retires one more glyph text
        // shows, through `c` rather than a replacing `r`. The bound still
        // has to stop it.
        use crate::ansi::glyph_protocol::RegisterError;
        use rio_graphics::glyph::glyph_registry::MAX_RETIRED;
        // Every glyph printed stays on screen or in the scrollback.
        let mut cw = Crosswords::new(
            CrosswordsSize::new(80, 24),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            100,
        );
        let mut parser = crate::performer::handler::Processor::default();
        let mut refused = false;
        for round in 0..2 * MAX_RETIRED {
            let registered = Handler::glyph_register(
                &mut cw,
                0x10_0000,
                glyf_payload(minimal_glyf_bytes(), 1000 + round as u16),
                1,
                Default::default(),
            );
            if registered == Err(RegisterError::NoSpace) {
                refused = true;
                break;
            }
            registered.unwrap();
            parser.advance(&mut cw, "\u{100000}".as_bytes());
            Handler::glyph_clear(&mut cw, Some(0x10_0000));
        }
        let retired = cw.glyph_registry.as_ref().unwrap().retired_len();
        assert!(retired <= MAX_RETIRED, "{retired} retired");
        assert!(refused);
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_full_reset_drops_retired_registrations() {
        let mut cw = make_crosswords();
        let mut parser = crate::performer::handler::Processor::default();
        register_upm(&mut cw, 0x10_0000, 1000);
        parser.advance(&mut cw, "\u{100000}".as_bytes());
        register_upm(&mut cw, 0x10_0000, 2048);
        let registry = cw.glyph_registry.clone().unwrap();
        assert_eq!(registry.retired_len(), 1);
        parser.advance(&mut cw, b"\x1bc");
        assert_eq!(registry.retired_len(), 0);
        assert!(registry.is_empty());
    }

    #[cfg(feature = "graphics")]
    #[test]
    fn glyph_protocol_clear_one_leaves_others_intact() {
        let mut cw = make_crosswords();
        Handler::glyph_register(
            &mut cw,
            0x10_0000,
            glyf_payload(minimal_glyf_bytes(), 1000),
            1,
            Default::default(),
        )
        .unwrap();
        Handler::glyph_register(
            &mut cw,
            0x10_0001,
            glyf_payload(minimal_glyf_bytes(), 1000),
            1,
            Default::default(),
        )
        .unwrap();

        Handler::glyph_clear(&mut cw, Some(0x10_0000));
        assert!(!registry_contains(&cw, 0x10_0000));
        assert!(registry_contains(&cw, 0x10_0001));
    }

    #[test]
    fn a_long_history_survives_a_reflow_there_and_back_and_frees_its_pages() {
        use crate::performer::handler::Processor;
        let before = crate::crosswords::grid::buffer::live_pages();
        {
            let mut cw = Crosswords::new(
                CrosswordsSize::new(20, 5),
                CursorShape::Block,
                VoidListener {},
                crate::event::WindowId::from(0),
                0,
                40_000,
            );
            let mut parser = Processor::default();
            let mut buf = String::new();
            for i in 0..30_000 {
                buf.push_str(&format!("{i:06} abcdefghijklmnopqrstuvwxyz\r\n"));
            }
            parser.advance(&mut cw, buf.as_bytes());
            let text = |cw: &Crosswords<VoidListener>| -> Vec<String> {
                let top = -(cw.grid.history_size() as i32);
                (top..cw.grid.screen_lines() as i32)
                    .map(|l| {
                        let row = &cw.grid[Line(l)];
                        (0..cw.grid.columns())
                            .map(|c| row[Column(c)].c())
                            .collect::<String>()
                    })
                    .collect()
            };
            // More pages than a reflow reads through without holding some back.
            assert!(cw.grid.history_size() > 128 * 256);
            let original = text(&cw);
            cw.resize(CrosswordsSize::new(30, 5));
            assert_ne!(text(&cw), original);
            cw.resize(CrosswordsSize::new(20, 5));
            assert_eq!(text(&cw), original);
        }
        assert_eq!(
            crate::crosswords::grid::buffer::live_pages(),
            before,
            "every page of the reflow is dropped with the terminal"
        );
    }

    /// A grow within the pages' room reflows the rows where they are; the
    /// terminal it leaves is the one the copying reflow leaves, for rows of
    /// every length, wide cells, marks, styles, fills and prompts.
    #[test]
    fn a_grow_reflowed_in_place_matches_the_copying_reflow() {
        use crate::crosswords::grid::storage::{FORCE_COPYING_REFLOW, IN_PLACE_REFLOWS};
        use crate::performer::handler::Processor;

        fn run(copying: bool) -> (Vec<Vec<String>>, usize) {
            FORCE_COPYING_REFLOW.with(|f| f.set(copying));
            IN_PLACE_REFLOWS.with(|n| n.set(0));
            let before = crate::crosswords::grid::buffer::live_pages();
            let mut cw = Crosswords::new(
                CrosswordsSize::new(40, 10),
                CursorShape::Block,
                VoidListener {},
                crate::event::WindowId::from(0),
                0,
                3000,
            );
            let mut parser = Processor::default();
            let mut seed = 0x2545_F491_4F6C_DD1Du64;
            let mut next = |n: usize| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % n as u64) as usize
            };
            let mut buf = String::new();
            for i in 0..900 {
                if next(9) == 0 {
                    buf.push_str("\x1b]133;A\x1b\\");
                }
                if next(7) == 0 {
                    buf.push_str(&format!("\x1b[48;5;{}m", next(200)));
                }
                if next(11) == 0 {
                    buf.push_str("\x1b[1;31m");
                }
                let len = [0, 1, 5, 39, 40, 41, 70, 79, 80, 81, 120, 190][next(12)];
                buf.push_str(&format!("{i} "));
                for _ in 0..len {
                    match next(14) {
                        0 => buf.push('\u{4e16}'),
                        1 => buf.push_str("e\u{301}"),
                        2 => buf.push_str("\u{1F468}\u{200D}\u{1F469}"),
                        _ => buf.push((b'a' + next(26) as u8) as char),
                    }
                }
                if next(6) == 0 {
                    buf.push_str("\x1b[K");
                }
                buf.push_str("\x1b[0m\r\n");
            }
            parser.advance(&mut cw, buf.as_bytes());
            let snapshot = |cw: &Crosswords<VoidListener>| -> Vec<String> {
                let top = -(cw.grid.history_size() as i32);
                let mut out = vec![format!(
                    "{:?} {} {} {}",
                    cw.grid.cursor.pos,
                    cw.grid.cursor.should_wrap,
                    cw.grid.display_offset(),
                    cw.grid.history_size()
                )];
                for l in top..cw.grid.screen_lines() as i32 {
                    let row = cw.grid.row(Line(l));
                    let mut line =
                        format!("{:?} {:?}|", row.flags(), row.semantic_prompt());
                    for c in 0..cw.grid.columns() {
                        line.push_str(&format!("{:?}", row[Column(c)]));
                        let marks = row.marks().get(c);
                        if !marks.is_empty() {
                            line.push_str(&format!("{marks:?}"));
                        }
                    }
                    out.push(line);
                }
                out
            };
            let mut steps = Vec::new();
            // The first grow has no room (new pages with some); the next ones
            // are within it, then a shrink and a grow back.
            for columns in [50, 52, 55, 56, 40, 42, 44, 40, 45] {
                cw.resize(CrosswordsSize::new(columns, 10));
                assert!(cw.grid.raw.pages_are_dense(), "{columns} columns");
                steps.push(snapshot(&cw));
            }
            let n = IN_PLACE_REFLOWS.with(|n| n.get());
            FORCE_COPYING_REFLOW.with(|f| f.set(false));
            drop(cw);
            assert_eq!(
                crate::crosswords::grid::buffer::live_pages(),
                before,
                "the pages a reflow in place leaves are all given back"
            );
            (steps, n)
        }

        let (copied, none) = run(true);
        let (in_place, some) = run(false);
        assert_eq!(none, 0);
        assert!(some >= 3, "the grows within the room ran in place: {some}");
        assert_eq!(copied.len(), in_place.len());
        for (step, (a, b)) in copied.iter().zip(&in_place).enumerate() {
            assert_eq!(a.len(), b.len(), "step {step}: rows");
            for (row, (x, y)) in a.iter().zip(b).enumerate() {
                assert_eq!(x, y, "step {step}, row {row}");
            }
        }
    }

    #[test]
    fn scrolling_a_full_history_gives_blank_lines_without_growing_the_pages() {
        use crate::performer::handler::Processor;
        let mut cw = Crosswords::new(
            CrosswordsSize::new(40, 5),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            300,
        );
        let mut parser = Processor::default();
        let feed = |cw: &mut Crosswords<VoidListener>,
                    parser: &mut Processor,
                    from: usize,
                    to: usize| {
            let mut buf = String::new();
            for i in from..to {
                buf.push_str(&format!("line {i} xxxxxxxxxxxx\r\n"));
            }
            parser.advance(cw, buf.as_bytes());
        };
        feed(&mut cw, &mut parser, 0, 2000);
        let pages = crate::crosswords::grid::buffer::live_pages();
        feed(&mut cw, &mut parser, 2000, 20_000);
        assert!(
            crate::crosswords::grid::buffer::live_pages() <= pages + 1,
            "pages of evicted rows are given back as the new ones fill"
        );
        // The oldest history rows are the latest ones that fit, in order.
        let first = cw.grid.history_size();
        assert_eq!(first, 300);
        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = &cw.grid[Line(line)];
            (0..40).map(|c| row[Column(c)].c()).collect::<String>()
        };
        assert!(
            text(&cw, -300).starts_with("line 19696"),
            "{}",
            text(&cw, -300)
        );
        assert!(text(&cw, -1).starts_with("line 19995"), "{}", text(&cw, -1));
        // The line under the cursor came in blank.
        assert!(text(&cw, 4).chars().all(|c| c == '\0'));

        // With a background set, a line that scrolls in is that colour.
        parser.advance(&mut cw, b"\x1b[44m");
        feed(&mut cw, &mut parser, 20_000, 20_010);
        let last = Line(4);
        let template_style = cw.grid.cursor.template.style_id();
        assert_ne!(template_style, crate::crosswords::style::DEFAULT_STYLE_ID);
        assert_eq!(cw.grid[last][Column(0)].style_id(), template_style);
        assert_eq!(cw.grid[last][Column(39)].style_id(), template_style);
        assert!(cw.grid.header(last).has_styles());
    }

    #[test]
    fn scroll_up() {
        let size = CrosswordsSize::new(1, 10);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        for i in 0..10 {
            cw.grid[Line(i)][Column(0)].set_c(i as u8 as char);
        }

        cw.grid.scroll_up(&(Line(0)..Line(10)), 2);

        assert_eq!(cw.grid[Line(0)][Column(0)].c(), '\u{2}');
        assert_eq!(cw.grid.header(Line(0)).occ(), 1);
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\u{3}');
        assert_eq!(cw.grid.header(Line(1)).occ(), 1);
        assert_eq!(cw.grid[Line(2)][Column(0)].c(), '\u{4}');
        assert_eq!(cw.grid.header(Line(2)).occ(), 1);
        assert_eq!(cw.grid[Line(3)][Column(0)].c(), '\u{5}');
        assert_eq!(cw.grid.header(Line(3)).occ(), 1);
        assert_eq!(cw.grid[Line(4)][Column(0)].c(), '\u{6}');
        assert_eq!(cw.grid.header(Line(4)).occ(), 1);
        assert_eq!(cw.grid[Line(5)][Column(0)].c(), '\u{7}');
        assert_eq!(cw.grid.header(Line(5)).occ(), 1);
        assert_eq!(cw.grid[Line(6)][Column(0)].c(), '\u{8}');
        assert_eq!(cw.grid.header(Line(6)).occ(), 1);
        assert_eq!(cw.grid[Line(7)][Column(0)].c(), '\u{9}');
        assert_eq!(cw.grid.header(Line(7)).occ(), 1);
        assert_eq!(cw.grid[Line(8)][Column(0)].c(), '\0'); // was 0.
        assert_eq!(cw.grid.header(Line(8)).occ(), 0);
        assert_eq!(cw.grid[Line(9)][Column(0)].c(), '\0'); // was 1.
        assert_eq!(cw.grid.header(Line(9)).occ(), 0);
    }

    #[test]
    fn test_linefeed() {
        let size = CrosswordsSize::new(1, 1);
        let window_id = crate::event::WindowId::from(0);

        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        assert_eq!(cw.grid.total_lines(), 1);

        cw.index();
        assert_eq!(cw.grid.total_lines(), 2);
    }

    #[test]
    fn test_linefeed_moving_cursor() {
        let size = CrosswordsSize::new(1, 3);

        let window_id = crate::event::WindowId::from(0);

        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let cursor = cw.cursor();
        assert_eq!(cursor.pos.col, 0);
        assert_eq!(cursor.pos.row, 0);

        cw.index();
        let cursor = cw.cursor();
        assert_eq!(cursor.pos.col, 0);
        assert_eq!(cursor.pos.row, 1);

        // Keep adding lines but keep cursor at max row
        for _ in 0..20 {
            cw.index();
        }
        let cursor = cw.cursor();
        assert_eq!(cursor.pos.col, 0);
        assert_eq!(cursor.pos.row, 2);
        assert_eq!(cw.grid.total_lines(), 22);
    }

    #[test]
    fn test_input() {
        let size = CrosswordsSize::new(5, 10);
        let window_id = crate::event::WindowId::from(0);

        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        for i in 0..4 {
            cw.grid[Line(0)][Column(i)].set_c(i as u8 as char);
        }
        cw.grid[Line(1)][Column(3)].set_c('b');

        assert_eq!(cw.grid[Line(0)][Column(0)].c(), '\u{0}');
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\u{1}');
        assert_eq!(cw.grid[Line(0)][Column(2)].c(), '\u{2}');
        assert_eq!(cw.grid[Line(0)][Column(3)].c(), '\u{3}');
        assert_eq!(cw.grid[Line(0)][Column(4)].c(), '\0');
        assert_eq!(cw.grid[Line(1)][Column(2)].c(), '\0');
        assert_eq!(cw.grid[Line(1)][Column(3)].c(), 'b');
        assert_eq!(cw.grid[Line(0)][Column(4)].c(), '\0');
    }

    /// Drive the parser with an OSC 8 hyperlink and assert that every
    /// cell in the link span carries the same `extras_id`, that the
    /// extras table holds the URI, and that cells outside the span
    /// have no hyperlink. Locks in the per-instance ExtrasTable wiring
    /// added in 2026-04-12 so future regressions in the cell repack
    /// path get caught at test time.
    #[test]
    fn osc8_hyperlink_basic() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        // Plain text, then "click" wrapped in an OSC 8, then plain "."
        // The bell-terminated form is what most shells emit.
        let bytes = b"go \x1b]8;;https://example.com\x07click\x1b]8;;\x07.";
        processor.advance(&mut cw, bytes);

        // "go " — three cells, no hyperlink.
        for col in 0..3 {
            assert!(
                cw.cell_hyperlink(Line(0), Column(col)).is_none(),
                "col {} should have no hyperlink",
                col,
            );
            assert!(cw.cell_hyperlink_id(Line(0), Column(col)).is_none());
        }

        // "click" — five cells, all sharing the same extras_id and URI.
        let id = cw
            .cell_hyperlink_id(Line(0), Column(3))
            .expect("expected hyperlink id at col 3");
        for col in 3..8 {
            assert_eq!(
                cw.cell_hyperlink_id(Line(0), Column(col)),
                Some(id),
                "col {} should share the link's extras_id",
                col,
            );
            let hl = cw.cell_hyperlink(Line(0), Column(col)).expect("hyperlink");
            assert_eq!(hl.uri(), "https://example.com");
        }

        // "." — one cell after the OSC 8 reset, no hyperlink.
        assert!(cw.cell_hyperlink(Line(0), Column(8)).is_none());
        assert!(cw.cell_hyperlink_id(Line(0), Column(8)).is_none());
    }

    /// Two distinct hyperlinks back-to-back must use *different*
    /// `extras_id`s so that consumers walking cell-by-cell can detect
    /// the boundary by id comparison.
    #[test]
    fn osc8_hyperlink_two_distinct_links_use_distinct_ids() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        let bytes = b"\x1b]8;;https://a.example\x07A\x1b]8;;\x07\
                      \x1b]8;;https://b.example\x07B\x1b]8;;\x07";
        processor.advance(&mut cw, bytes);

        let id_a = cw.cell_hyperlink_id(Line(0), Column(0));
        let id_b = cw.cell_hyperlink_id(Line(0), Column(1));
        assert!(id_a.is_some());
        assert!(id_b.is_some());
        assert_ne!(
            id_a, id_b,
            "two distinct hyperlinks must allocate distinct extras_ids",
        );

        let hl_a = cw.cell_hyperlink(Line(0), Column(0)).unwrap();
        let hl_b = cw.cell_hyperlink(Line(0), Column(1)).unwrap();
        assert_eq!(hl_a.uri(), "https://a.example");
        assert_eq!(hl_b.uri(), "https://b.example");
    }

    /// OSC 8 with no params clears the active hyperlink. Cells written
    /// after the reset must not inherit the previous link.
    #[test]
    fn osc8_hyperlink_reset_clears_template() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        // Open a hyperlink, write 'X', close it, then write 'Y'.
        processor.advance(&mut cw, b"\x1b]8;;https://example.com\x07X\x1b]8;;\x07Y");

        // X has the link.
        assert!(cw.cell_hyperlink(Line(0), Column(0)).is_some());
        // Y does not.
        assert!(
            cw.cell_hyperlink(Line(0), Column(1)).is_none(),
            "cells after the OSC 8 reset must not inherit the previous link",
        );
    }

    #[test]
    fn osc8_hyperlink_uri_keeps_semicolons() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        processor.advance(&mut cw, b"\x1b]8;;https://x.dev/a;b;\x07X\x1b]8;;\x07");

        let hl = cw.cell_hyperlink(Line(0), Column(0)).expect("hyperlink");
        assert_eq!(hl.uri(), "https://x.dev/a;b;");
    }

    #[test]
    fn osc8_hyperlink_invalid_utf8_and_empty_uri_with_id() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        processor.advance(
            &mut cw,
            b"\x1b]8;;https://a.example\x07A\
              \x1b]8;;file:///caf\xe9\x07B\
              \x1b]8;id=foo;\x07C\
              \x1b]8;;\x07D",
        );

        let a = cw.cell_hyperlink(Line(0), Column(0)).expect("hyperlink");
        assert_eq!(a.uri(), "https://a.example");
        let b = cw.cell_hyperlink(Line(0), Column(1)).expect("hyperlink");
        assert_eq!(b.uri(), "file:///caf\u{FFFD}");
        // An empty URI with an id is invalid and leaves the link open.
        let c = cw.cell_hyperlink(Line(0), Column(2)).expect("hyperlink");
        assert_eq!(c.uri(), "file:///caf\u{FFFD}");
        assert!(cw.cell_hyperlink(Line(0), Column(3)).is_none());
    }

    /// An OSC 8 over the payload budget is invalid end to end: it does
    /// not open a link, and it does not close the one already open, so
    /// the text that follows stays attributed to the open link. A link
    /// exactly at the budget still opens through the parser's param
    /// split and its fixed-buffer spill; the budget arithmetic itself
    /// is pinned by the unit test in `performer::osc`.
    #[test]
    fn osc8_oversized_hyperlink_is_ignored() {
        use crate::performer::handler::Processor;
        use crate::performer::MAX_HYPERLINK_BYTES;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        let at_limit = format!(
            "https://x.dev/{}",
            "a".repeat(MAX_HYPERLINK_BYTES - 1 - "https://x.dev/".len())
        );
        let over = format!("{at_limit}a");
        let mut input = Vec::new();
        input.extend_from_slice(b"\x1b]8;;https://a.example\x07A");
        input.extend_from_slice(format!("\x1b]8;;{over}\x07B").as_bytes());
        input.extend_from_slice(format!("\x1b]8;;{at_limit}\x07C").as_bytes());
        input.extend_from_slice(b"\x1b]8;;\x07D");
        processor.advance(&mut cw, &input);

        let a = cw.cell_hyperlink(Line(0), Column(0)).expect("hyperlink");
        assert_eq!(a.uri(), "https://a.example");
        // The oversized open is ignored: the first link stays open over
        // "B".
        let b = cw.cell_hyperlink(Line(0), Column(1)).expect("hyperlink");
        assert_eq!(b.uri(), "https://a.example");
        // Exactly at the budget: opens, with the URI intact.
        let c = cw.cell_hyperlink(Line(0), Column(2)).expect("hyperlink");
        assert_eq!(c.uri(), at_limit);
        assert!(cw.cell_hyperlink(Line(0), Column(3)).is_none());
    }

    /// OSC 8 hyperlinks span multiple lines when the parser writes a
    /// linefeed in the middle of the link. The cells on both lines
    /// should carry the same `extras_id` (modulo the cells before /
    /// after the link on those lines).
    #[test]
    fn osc8_hyperlink_spans_linefeed() {
        use crate::performer::handler::Processor;

        let size = CrosswordsSize::new(40, 5);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = Processor::default();

        // "AB\nCD" with the whole thing inside one OSC 8 link.
        processor.advance(
            &mut cw,
            b"\x1b]8;;https://example.com\x07AB\r\nCD\x1b]8;;\x07",
        );

        let id_a = cw.cell_hyperlink_id(Line(0), Column(0)).unwrap();
        let id_b = cw.cell_hyperlink_id(Line(0), Column(1)).unwrap();
        let id_c = cw.cell_hyperlink_id(Line(1), Column(0)).unwrap();
        let id_d = cw.cell_hyperlink_id(Line(1), Column(1)).unwrap();

        assert_eq!(id_a, id_b);
        assert_eq!(id_b, id_c);
        assert_eq!(id_c, id_d);

        let hl = cw.cell_hyperlink(Line(1), Column(1)).unwrap();
        assert_eq!(hl.uri(), "https://example.com");
    }

    #[test]
    fn test_damage_tracking_after_control_c() {
        let size = CrosswordsSize::new(80, 24);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Simulate fzf-like scenario: write some text
        let test_text = "fzf> search term";
        for ch in test_text.chars() {
            cw.input(ch);
        }

        // Check that input caused damage
        assert!(
            cw.peek_damage_event().is_some(),
            "Input should cause damage"
        );

        // Reset damage to simulate a render cycle completing; it records
        // the cursor position as rendered.
        cw.reset_damage();

        // Verify damage was cleared
        assert!(
            cw.peek_damage_event().is_none(),
            "Should have no damage after reset with cursor sync"
        );

        // Simulate Control+C (ETX) - this should clear the line and damage it
        // In fzf, Control+C typically clears the current line and returns to prompt
        cw.carriage_return();
        cw.clear_line(LineClearMode::Right);

        // Check that damage was registered from the clear operation
        let damage = cw.peek_damage_event();
        assert!(
            damage.is_some(),
            "Clear line operation should register damage"
        );

        // Specifically check that it's not just cursor-only damage
        match damage {
            Some(TerminalDamage::Partial)
            | Some(TerminalDamage::Full)
            | Some(TerminalDamage::Scroll(_)) => {
                // Good - line damage was registered
            }
            Some(TerminalDamage::CursorOnly) | Some(TerminalDamage::Noop) => {
                panic!(
                    "Clear line should register line damage, not just cursor movement"
                );
            }
            None => {
                panic!("Clear line should register damage");
            }
        }

        // Verify the line was actually cleared
        let cursor_line = cw.grid.cursor.pos.row;
        for col in 0..test_text.len() {
            assert_eq!(
                cw.grid[cursor_line][Column(col)].c(),
                '\0',
                "Line should be cleared after Control+C"
            );
        }
    }

    #[test]
    fn test_damage_tracking_cursor_movement() {
        let size = CrosswordsSize::new(80, 24);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Write text on multiple lines
        cw.input('A');
        cw.index();
        cw.input('B');
        cw.index();
        cw.input('C');

        // Reset damage
        cw.reset_damage();

        // Move cursor up - should damage both old and new cursor lines
        let old_line = cw.grid.cursor.pos.row;
        cw.move_up(1);
        let new_line = cw.grid.cursor.pos.row;

        // Check that damage was registered
        let damage = cw.peek_damage_event();
        assert!(damage.is_some(), "Cursor movement should register damage");

        // Verify both lines are marked as damaged
        assert_ne!(old_line, new_line, "Cursor should have moved");
    }

    #[test]
    fn test_damage_tracking_clear_operations() {
        let size = CrosswordsSize::new(80, 24);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Fill some lines with content
        for line in 0..5 {
            for col in 0..10 {
                cw.grid[Line(line)][Column(col)].set_c('X');
            }
        }

        // Reset damage
        cw.reset_damage();

        // Clear from cursor to end of line
        cw.grid.cursor.pos = Pos::new(Line(2), Column(5));
        cw.clear_line(LineClearMode::Right);

        // Check damage is registered
        let damage = cw.peek_damage_event();
        assert!(damage.is_some(), "Clear line should register damage");

        // Verify the clear operation
        for col in 5..10 {
            assert_eq!(
                cw.grid[Line(2)][Column(col)].c(),
                '\0',
                "Characters from cursor to end should be cleared"
            );
        }

        // Characters before cursor should remain
        for col in 0..5 {
            assert_eq!(
                cw.grid[Line(2)][Column(col)].c(),
                'X',
                "Characters before cursor should remain"
            );
        }
    }

    #[test]
    fn test_damage_tracking_prompt_redraw() {
        let size = CrosswordsSize::new(80, 24);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Simulate a shell prompt scenario
        let prompt = "$ ";
        for ch in prompt.chars() {
            cw.input(ch);
        }

        // User types a command
        let command = "ls -la";
        for ch in command.chars() {
            cw.input(ch);
        }

        // Reset damage (simulating a render)
        cw.reset_damage();

        // Simulate Control+C: clear line and redraw prompt
        cw.carriage_return();
        cw.clear_line(LineClearMode::Right);

        // Damage should be registered for the cleared line
        assert!(cw.peek_damage_event().is_some(), "Line clear should damage");

        // Write new prompt
        for ch in prompt.chars() {
            cw.input(ch);
        }

        // Verify prompt is displayed correctly
        assert_eq!(cw.grid[cw.grid.cursor.pos.row][Column(0)].c(), '$');
        assert_eq!(cw.grid[cw.grid.cursor.pos.row][Column(1)].c(), ' ');

        // Verify old command is cleared
        for col in 2..8 {
            assert_eq!(
                cw.grid[cw.grid.cursor.pos.row][Column(col)].c(),
                '\0',
                "Old command should be cleared"
            );
        }
    }

    // Shrinking the columns wraps the cursor's line. The blank rows
    // under the cursor take the wrap, so nothing goes to history, and
    // the cursor follows its text down, still after the last character
    // it was after. The saved cursor is only clamped to the new width,
    // not reflowed. Growing back joins the line and the cursor follows.
    #[test]
    fn cursor_and_saved_cursor_after_a_reflow() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abcdefghij");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
        assert!(cw.grid.cursor.should_wrap);
        cw.save_cursor_position();

        cw.resize(CrosswordsSize::new(5, 4));

        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len()).map(|c| row[Column(c)].c()).collect()
        };
        assert_eq!(cw.history_size(), 0, "the blank rows took the wrap");
        assert_eq!(text(&cw, 0), "abcde");
        assert!(cw.grid[Line(0)][Column(4)].wrapline());
        assert_eq!(text(&cw, 1), "fghij");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(4)));
        assert!(
            cw.grid.cursor.should_wrap,
            "still pending a wrap after the j"
        );
        assert_eq!(cw.grid.saved_cursor.pos, Pos::new(Line(0), Column(4)));

        cw.resize(CrosswordsSize::new(10, 4));
        assert_eq!(cw.history_size(), 0);
        let joined = (0..4)
            .find(|&line| cw.grid[Line(line)][Column(0)].c() == 'a')
            .expect("the line came back on screen");
        assert_eq!(text(&cw, joined), "abcdefghij");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(joined), Column(9)));
        assert!(cw.grid.cursor.should_wrap);
    }

    // The same join when the cursor is not pending a wrap: a 13 cell
    // line at 5 columns has its tail "klm" on the third row with the
    // cursor after the m. Growing to 10 joins the first two rows; the
    // tail follows with the cursor after it.
    #[test]
    fn a_rejoined_line_keeps_the_cursor_after_its_text() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abcdefghij");
        cw.resize(CrosswordsSize::new(5, 4));
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(4)));
        // Three more cells wrap onto the next row: "klm" below "fghij".
        cw.input_str("klm");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(3)));
        assert!(!cw.grid.cursor.should_wrap);

        cw.resize(CrosswordsSize::new(10, 4));
        let text = |line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
        };
        let first = (-(cw.history_size() as i32)..4)
            .find(|&line| cw.grid[Line(line)][Column(0)].c() == 'a')
            .expect("the line is somewhere");
        assert_eq!(text(first), "abcdefghij");
        assert!(cw.grid[Line(first)][Column(9)].wrapline());
        assert_eq!(text(first + 1).trim_end_matches('\0'), "klm");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(first + 1), Column(3)));
        assert!(!cw.grid.cursor.should_wrap);
        assert!(first >= 0, "the joined line is on screen, not in history");
    }

    // The cursor inside a line that wrapped, with cells still after it
    // on its row: the shrink carries the cursor with its cells to the
    // next row, and the grow moves it back onto the joined row while
    // the row below keeps the rest.
    #[test]
    fn a_cursor_inside_a_rejoined_line_lands_on_it() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abcdefghijklm");
        cw.goto(Line(0), Column(9));
        cw.resize(CrosswordsSize::new(6, 4));
        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 0, "the blank row took the wrap");
        assert_eq!(text(&cw, 0), "abcdef");
        assert_eq!(text(&cw, 1), "ghijkl");
        assert_eq!(text(&cw, 2), "m");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(3)), "on the j");

        cw.resize(CrosswordsSize::new(10, 4));
        assert_eq!(cw.history_size(), 0);
        assert_eq!(text(&cw, 0), "abcdefghij");
        assert_eq!(text(&cw, 1), "klm");
        assert_eq!(
            cw.grid.cursor.pos,
            Pos::new(Line(0), Column(9)),
            "still on the j"
        );
        assert!(!cw.grid.cursor.should_wrap);
    }

    // When the joined rows overflow the screen and the rows under the
    // cursor hold content, nothing is dropped: a grow must not destroy
    // output. The joined line goes above the screen and the cursor,
    // already on the top row, stays there; a program repositions its
    // cursor on the resize.
    #[test]
    fn a_rejoin_that_overflows_the_screen_keeps_the_bottom_row() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(6, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abcdefghijkl");
        for word in ["ooo", "ppp", "qqq"] {
            cw.carriage_return();
            cw.index();
            cw.input_str(word);
        }
        // History: abcdef. Screen: ghijkl, ooo, ppp, qqq.
        assert_eq!(cw.history_size(), 1);
        cw.goto(Line(0), Column(3));

        cw.resize(CrosswordsSize::new(10, 4));
        let text = |line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 1);
        assert_eq!(text(-1), "abcdefghij");
        assert_eq!(text(0), "kl");
        assert_eq!(text(1), "ooo");
        assert_eq!(text(2), "ppp");
        assert_eq!(text(3), "qqq", "the bottom row survived the grow");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
    }

    // Reported on #2058: a cursor in the middle of the top line, with
    // blank rows under it, when the width shrinks. The cursor cannot
    // move above the screen, so the blank rows at the bottom take the
    // wrap instead and the cursor stays on its character. Growing back
    // joins the line again under the cursor.
    #[test]
    fn a_shrink_keeps_a_top_row_cursor_on_its_character() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 3),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abcdefghij");
        cw.goto(Line(0), Column(3));
        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };

        cw.resize(CrosswordsSize::new(4, 3));
        assert_eq!(cw.history_size(), 0, "the blank rows took the wrap");
        assert_eq!(text(&cw, 0), "abcd");
        assert_eq!(text(&cw, 1), "efgh");
        assert_eq!(text(&cw, 2), "ij");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(3)));
        assert_eq!(cw.grid[cw.grid.cursor.pos].c(), 'd');

        cw.resize(CrosswordsSize::new(10, 3));
        assert_eq!(cw.history_size(), 0);
        assert_eq!(text(&cw, 0), "abcdefghij");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(3)));
        assert_eq!(cw.grid[cw.grid.cursor.pos].c(), 'd');
    }

    // Reported on #2058: a wide character before the cursor. The spacer
    // pushes the wide character down, so the row keeps one cell fewer
    // than the width, and the cursor has to move back by that many.
    #[test]
    fn a_shrink_moves_the_cursor_by_the_cells_the_row_kept() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 3),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        cw.input_str("abc\u{4e2d}def");
        cw.goto(Line(0), Column(7));
        assert_eq!(cw.grid[cw.grid.cursor.pos].c(), 'f');

        cw.resize(CrosswordsSize::new(4, 3));
        let cursor = cw.grid.cursor.pos;
        assert_eq!(cw.grid[cursor].c(), 'f', "the cursor is still on the f");
        // The rows: "abc" and a leading spacer, then the wide char with
        // "de", then "f".
        let row_of = |cw: &Crosswords<VoidListener>, c: char| -> i32 {
            (-(cw.history_size() as i32)..3)
                .find(|&line| {
                    let row = cw.grid.row(Line(line));
                    (0..row.len()).any(|col| row[Column(col)].c() == c)
                })
                .expect("the character is somewhere")
        };
        assert_eq!(row_of(&cw, 'f'), cursor.row.0);
        assert_eq!(row_of(&cw, '\u{4e2d}'), row_of(&cw, 'e'));
        assert_eq!(row_of(&cw, 'c'), row_of(&cw, '\u{4e2d}') - 1);
        assert!(matches!(
            cw.grid[Line(row_of(&cw, 'c'))][Column(3)].wide(),
            crate::crosswords::square::Wide::LeadingSpacer
        ));
    }

    // Reported on #2058: after `clear` the old output is in history
    // and the prompt is on the top row. The shrink wraps the prompt
    // line into the blank rows under it, and the grow back gives those
    // rows back blank instead of sliding the cleared output onto the
    // screen. The cursor ends after its text with no pending wrap, so
    // the next character lands on the same row.
    #[test]
    fn a_round_trip_after_clear_keeps_the_history() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();
        // `old` scrolls into history and the prompt starts on the top
        // row, as after `clear`.
        parser.advance(&mut cw, b"old\r\n\n\n\n\x1b[H$ abcdefg");
        assert_eq!(cw.history_size(), 1);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));

        cw.resize(CrosswordsSize::new(4, 4));
        cw.resize(CrosswordsSize::new(10, 4));

        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 1, "old stays cleared");
        assert_eq!(text(&cw, -1), "old");
        assert_eq!(text(&cw, 0), "$ abcdefg");
        for line in 1..4 {
            assert_eq!(text(&cw, line), "", "row {line} is blank again");
        }
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
        assert!(!cw.grid.cursor.should_wrap, "the row has a column left");
        parser.advance(&mut cw, b"h");
        assert_eq!(text(&cw, 0), "$ abcdefgh");
    }

    // A long line in history wraps too when the width shrinks, but its
    // new rows are history: they take no room from the screen and move
    // no cursor. Otherwise a fragment of the cleared output surfaced
    // right after `clear`.
    #[test]
    fn a_wrap_in_history_takes_no_room_from_the_screen() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"oldoldold1\r\n\n\n\n\x1b[H$ abcdefg");
        assert_eq!(cw.history_size(), 1);

        cw.resize(CrosswordsSize::new(4, 4));

        let text = |cw: &Crosswords<VoidListener>, line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 3, "the old line is three history rows");
        assert_eq!(text(&cw, -3), "oldo");
        assert_eq!(text(&cw, -1), "d1");
        assert_eq!(text(&cw, 0), "$ ab");
        assert_eq!(text(&cw, 1), "cdef");
        assert_eq!(text(&cw, 2), "g");
        assert_eq!(text(&cw, 3), "");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(1)));

        cw.resize(CrosswordsSize::new(10, 4));
        assert_eq!(cw.history_size(), 1);
        assert_eq!(text(&cw, -1), "oldoldold1");
        assert_eq!(text(&cw, 0), "$ abcdefg");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
    }

    // With history above and blank room below, the shrink pays with
    // the room and pushes nothing up. The grow back must then give back
    // every history row the rejoin slid onto the screen, even when the
    // rows it slid in outnumber the blank rows still left.
    #[test]
    fn a_grow_gives_back_every_row_it_slid_in_while_there_is_room() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"old1\r\nold2\r\n\n\n\n\x1b[H$ abcdefg");
        assert_eq!(cw.history_size(), 2);

        cw.resize(CrosswordsSize::new(4, 4));
        assert_eq!(cw.history_size(), 2, "the blank rows took the wrap");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(1)));
        cw.resize(CrosswordsSize::new(10, 4));

        let text = |line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 2);
        assert_eq!(text(-2), "old1");
        assert_eq!(text(-1), "old2");
        assert_eq!(text(0), "$ abcdefg");
        assert_eq!(text(1), "");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
    }

    // The other side of the rule: a screen full to the bottom has no
    // room, so the shrink pushed rows into history and the grow back
    // pulls them onto the screen again. The round trip is the identity
    // either way.
    #[test]
    fn a_round_trip_on_a_full_screen_brings_its_rows_back() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let rows = ["aaaaaaaaaa", "bbbbbbbbbb", "cccccccccc", "$ abcdefg"];
        for (i, word) in rows.iter().enumerate() {
            if i > 0 {
                cw.carriage_return();
                cw.index();
            }
            cw.input_str(word);
        }
        assert_eq!(cw.history_size(), 0);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(9)));

        cw.resize(CrosswordsSize::new(5, 4));
        assert_eq!(
            cw.history_size(),
            4,
            "every row wrapped and nothing was blank"
        );
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(4)));
        cw.resize(CrosswordsSize::new(10, 4));

        let text = |line: i32| -> String {
            let row = cw.grid.row(Line(line));
            (0..row.len())
                .map(|c| row[Column(c)].c())
                .collect::<String>()
                .trim_end_matches('\0')
                .to_string()
        };
        assert_eq!(cw.history_size(), 0, "the pushed rows came back");
        for (i, word) in rows.iter().enumerate() {
            assert_eq!(text(i as i32), *word);
        }
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(9)));
        assert!(!cw.grid.cursor.should_wrap);
    }

    // A resize that keeps the columns rotates the selection with the
    // rows it covers, through a grow that pulls history back and a
    // shrink that pushes rows into it.
    #[test]
    fn a_selection_follows_its_text_through_a_lines_only_resize() {
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 4),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            10,
        );
        for (i, word) in ["aaa", "bbb", "ccc", "ddd", "eee"].iter().enumerate() {
            if i > 0 {
                cw.carriage_return();
                cw.index();
            }
            cw.input_str(word);
        }
        assert_eq!(cw.history_size(), 1, "aaa scrolled into history");

        let mut selection = Selection::new(
            SelectionType::Simple,
            Pos::new(Line(1), Column(0)),
            Side::Left,
        );
        selection.update(Pos::new(Line(1), Column(2)), Side::Right);
        cw.selection = Some(selection);
        assert_eq!(cw.selection_to_string().as_deref(), Some("ccc"));

        cw.resize(CrosswordsSize::new(10, 6));
        assert_eq!(cw.history_size(), 0, "the grow pulled aaa back on screen");
        assert_eq!(cw.selection_to_string().as_deref(), Some("ccc"));

        cw.resize(CrosswordsSize::new(10, 3));
        assert_eq!(cw.selection_to_string().as_deref(), Some("ccc"));

        // A column change cannot be followed and drops the selection.
        cw.resize(CrosswordsSize::new(8, 3));
        assert!(cw.selection.is_none());
    }

    #[test]
    fn simple_selection_works() {
        let size = CrosswordsSize::new(5, 5);
        let window_id = crate::event::WindowId::from(0);

        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let grid = &mut term.grid;
        for i in 0..4 {
            if i == 1 {
                continue;
            }

            grid[Line(i)][Column(0)].set_c('"');

            for j in 1..4 {
                grid[Line(i)][Column(j)].set_c('a');
            }

            grid[Line(i)][Column(4)].set_c('"');
        }
        grid[Line(2)][Column(0)].set_c(' ');
        grid[Line(2)][Column(4)].set_c(' ');
        grid[Line(2)][Column(4)].set_wrapline(true);
        grid[Line(3)][Column(0)].set_c(' ');

        // Multiple lines contain an empty line.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Pos {
                row: Line(0),
                col: Column(0),
            },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(2),
                    col: Column(4),
                },
                Side::Right,
            );
        }
        // Trailing space on the wrapped row is preserved as a buffered blank
        // and only flushed if a non-blank cell follows on the continuation
        // row. Here the selection ends mid-wrap so the trailing space is dropped.
        assert_eq!(
            term.selection_to_string(),
            Some(String::from("\"aaa\"\n\n aaa"))
        );

        // A wrapline.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Pos {
                row: Line(2),
                col: Column(0),
            },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(3),
                    col: Column(4),
                },
                Side::Right,
            );
        }
        assert_eq!(
            term.selection_to_string(),
            Some(String::from(" aaa  aaa\""))
        );
    }

    #[test]
    fn line_selection_works() {
        let size = CrosswordsSize::new(5, 1);
        let window_id = crate::event::WindowId::from(0);

        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut grid: Grid<Square> = Grid::new(1, 5, 0);
        for i in 0..5 {
            grid[Line(0)][Column(i)].set_c('a');
        }
        grid[Line(0)][Column(0)].set_c('"');
        grid[Line(0)][Column(3)].set_c('"');

        mem::swap(&mut term.grid, &mut grid);

        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Pos {
                row: Line(0),
                col: Column(3),
            },
            Side::Left,
        ));
        assert_eq!(term.selection_to_string(), Some(String::from("\"aa\"a\n")));
    }

    #[test]
    fn block_selection_works() {
        let size = CrosswordsSize::new(5, 5);
        let window_id = crate::event::WindowId::from(0);

        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let grid = &mut term.grid;
        for i in 1..4 {
            grid[Line(i)][Column(0)].set_c('"');

            for j in 1..4 {
                grid[Line(i)][Column(j)].set_c('a');
            }

            grid[Line(i)][Column(4)].set_c('"');
        }
        grid[Line(2)][Column(2)].set_c(' ');
        grid[Line(2)][Column(4)].set_wrapline(true);
        grid[Line(3)][Column(4)].set_c(' ');

        term.selection = Some(Selection::new(
            SelectionType::Block,
            Pos {
                row: Line(0),
                col: Column(3),
            },
            Side::Left,
        ));

        // The same column.
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(3),
                    col: Column(3),
                },
                Side::Right,
            );
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\na\na\na")));

        // The first column.
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(3),
                    col: Column(0),
                },
                Side::Left,
            );
        }
        assert_eq!(
            term.selection_to_string(),
            Some(String::from("\n\"aa\n\"a\n\"aa"))
        );

        // The last column.
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(3),
                    col: Column(4),
                },
                Side::Right,
            );
        }
        assert_eq!(
            term.selection_to_string(),
            Some(String::from("\na\"\na\"\na"))
        );
    }

    fn make_term_for_selection(rows: usize, cols: usize) -> Crosswords<VoidListener> {
        let size = CrosswordsSize::new(cols, rows);
        let window_id = crate::event::WindowId::from(0);
        Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        )
    }

    fn select_simple(
        term: &mut Crosswords<VoidListener>,
        start: (i32, usize),
        end: (i32, usize),
    ) {
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Pos {
                row: Line(start.0),
                col: Column(start.1),
            },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(
                Pos {
                    row: Line(end.0),
                    col: Column(end.1),
                },
                Side::Right,
            );
        }
    }

    /// `\0` cells in the middle of a run of content must be emitted as ASCII
    /// spaces, not raw NULs. This is the "TUI redrew its UI and left holes"
    /// case (e.g. fullscreen apps that paint with cursor positioning).
    #[test]
    fn null_cells_inside_run_become_spaces() {
        let mut term = make_term_for_selection(1, 7);
        let grid = &mut term.grid;
        // Row layout: a, a, \0, \0, \0, b, b
        grid[Line(0)][Column(0)].set_c('a');
        grid[Line(0)][Column(1)].set_c('a');
        grid[Line(0)][Column(5)].set_c('b');
        grid[Line(0)][Column(6)].set_c('b');

        select_simple(&mut term, (0, 0), (0, 6));
        let s = term.selection_to_string().unwrap();
        assert_eq!(s, "aa   bb");
        assert!(!s.contains('\0'), "selection must not contain raw NULs");
    }

    /// Trailing `\0` and trailing spaces on a non-wrapped row must be dropped
    /// rather than padding the copy out to column width.
    #[test]
    fn trailing_blanks_on_non_wrapped_row_are_dropped() {
        let mut term = make_term_for_selection(1, 8);
        let grid = &mut term.grid;
        grid[Line(0)][Column(0)].set_c('h');
        grid[Line(0)][Column(1)].set_c('i');
        grid[Line(0)][Column(2)].set_c(' ');
        grid[Line(0)][Column(3)].set_c(' ');
        // cols 4..=7 stay as \0

        select_simple(&mut term, (0, 0), (0, 7));
        assert_eq!(term.selection_to_string(), Some(String::from("hi")));
    }

    /// Trailing blank rows in a multi-row selection must be dropped, not
    /// emitted as a run of `\n`s.
    #[test]
    fn trailing_blank_rows_are_dropped() {
        let mut term = make_term_for_selection(5, 5);
        let grid = &mut term.grid;
        grid[Line(0)][Column(0)].set_c('x');
        grid[Line(0)][Column(1)].set_c('y');
        // Rows 1..=4 are entirely \0.

        select_simple(&mut term, (0, 0), (4, 4));
        assert_eq!(term.selection_to_string(), Some(String::from("xy")));
    }

    /// Blank rows between non-blank rows must still be emitted as `\n`s, so
    /// real visual gaps in the selection are preserved.
    #[test]
    fn blank_rows_between_content_are_preserved() {
        let mut term = make_term_for_selection(5, 5);
        let grid = &mut term.grid;
        grid[Line(0)][Column(0)].set_c('a');
        // Rows 1, 2 entirely \0.
        grid[Line(3)][Column(0)].set_c('b');
        // Row 4 entirely \0.

        select_simple(&mut term, (0, 0), (4, 4));
        assert_eq!(term.selection_to_string(), Some(String::from("a\n\n\nb")));
    }

    /// A selection of whole lines ends in its newline with no spare room
    /// grown back by putting it in.
    #[test]
    fn a_lines_selection_ends_in_one_newline() {
        let mut term = make_term_for_selection(3, 40);
        for (i, c) in "hello".chars().enumerate() {
            term.grid[Line(0)][Column(i)].set_c(c);
        }
        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Pos::new(Line(0), Column(0)),
            Side::Left,
        ));
        let s = term.selection_to_string().unwrap();
        assert_eq!(s, "hello\n");
        assert!(s.capacity() - s.len() <= s.len() / 8, "{}", s.capacity());
    }

    /// More blank rows than go in at once.
    #[test]
    fn a_long_run_of_blank_rows_between_content_is_preserved() {
        for blank in [31, 32, 33, 64, 70] {
            let mut term = make_term_for_selection(blank + 2, 3);
            let grid = &mut term.grid;
            grid[Line(0)][Column(0)].set_c('a');
            grid[Line(blank as i32 + 1)][Column(1)].set_c('b');

            select_simple(&mut term, (0, 0), (blank as i32 + 1, 2));
            let want = format!("a{} b", "\n".repeat(blank + 1));
            assert_eq!(term.selection_to_string(), Some(want), "{blank}");
        }
    }

    /// When a row wraps into the next, the trailing-space buffer must carry
    /// across so the visual gap survives the round-trip through the clipboard.
    #[test]
    fn trailing_space_carries_across_wrap_continuation() {
        let mut term = make_term_for_selection(2, 5);
        let grid = &mut term.grid;
        // Row 0: "ab " with a wrap into row 1.
        grid[Line(0)][Column(0)].set_c('a');
        grid[Line(0)][Column(1)].set_c('b');
        grid[Line(0)][Column(2)].set_c(' ');
        grid[Line(0)][Column(3)].set_c(' ');
        grid[Line(0)][Column(4)].set_c(' ');
        grid[Line(0)][Column(4)].set_wrapline(true);
        // Row 1: " cd "
        grid[Line(1)][Column(0)].set_c(' ');
        grid[Line(1)][Column(1)].set_c('c');
        grid[Line(1)][Column(2)].set_c('d');
        grid[Line(1)][Column(3)].set_c(' ');
        grid[Line(1)][Column(4)].set_c(' ');

        // Trailing spaces on row 1 dropped (no further continuation), but the
        // 4 spaces between `b` and `c` must survive across the wrap.
        select_simple(&mut term, (0, 0), (1, 4));
        assert_eq!(term.selection_to_string(), Some(String::from("ab    cd")));
    }

    #[test]
    fn parse_cargo_version() {
        assert_eq!(version_number("0.0.1-nightly"), 1);
        assert_eq!(version_number("0.1.2-nightly"), 1_02);
        assert_eq!(version_number("1.2.3-nightly"), 1_02_03);
        assert_eq!(version_number("999.99.99"), 9_99_99_99);
    }

    #[test]
    fn test_cursor_damage_after_clear() {
        use crate::ansi::CursorShape;
        use crate::crosswords::CrosswordsSize;
        use crate::event::{VoidListener, WindowId};
        use crate::performer::handler::Handler;

        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Move cursor to position (1, 5) and type some text
        term.goto(Line(1), Column(5));
        for c in "hello".chars() {
            term.input(c);
        }

        // Get initial damage and reset
        {
            let _initial_damage = term.damage();
        }
        term.reset_damage();

        // Simulate `clear` command: clear screen and move cursor to home
        term.clear_screen(ClearMode::All);
        term.goto(Line(0), Column(0));

        // Verify cursor is at origin
        assert_eq!(term.grid.cursor.pos.row, Line(0));
        assert_eq!(term.grid.cursor.pos.col, Column(0));

        // Reset damage after clear
        {
            let _clear_damage = term.damage();
        }
        term.reset_damage();

        // Now type "aa" - both characters should trigger line damage
        term.input('a');

        // Check damage after first 'a' - should damage entire line 0
        let has_damage_first = {
            let damage_after_first_a = term.damage();
            match damage_after_first_a {
                TermDamage::Partial(iter) => {
                    let damaged_lines: Vec<_> = iter.collect();
                    !damaged_lines.is_empty()
                        && damaged_lines.iter().any(|line| line.line == 0)
                }
                TermDamage::Full => true,
            }
        };
        assert!(has_damage_first, "First 'a' should cause line damage");
        term.reset_damage();

        term.input('a');

        // Check damage after second 'a' - should also damage entire line 0
        let has_damage_second = {
            let damage_after_second_a = term.damage();
            match damage_after_second_a {
                TermDamage::Partial(iter) => {
                    let damaged_lines: Vec<_> = iter.collect();
                    !damaged_lines.is_empty()
                        && damaged_lines.iter().any(|line| line.line == 0)
                }
                TermDamage::Full => true,
            }
        };
        assert!(has_damage_second, "Second 'a' should cause line damage");
        term.reset_damage();

        // Verify final cursor position
        assert_eq!(term.grid.cursor.pos.row, Line(0));
        assert_eq!(term.grid.cursor.pos.col, Column(2)); // After typing "aa"
    }

    #[test]
    fn test_line_damage_approach() {
        use crate::ansi::CursorShape;
        use crate::crosswords::CrosswordsSize;
        use crate::event::{VoidListener, WindowId};

        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Reset damage to start clean
        term.reset_damage();

        // Move cursor to line 2 and damage that line
        term.goto(Line(2), Column(3));
        term.damage_cursor_line();

        let damage_result = {
            let damage = term.damage();
            match damage {
                TermDamage::Partial(iter) => {
                    let damaged_lines: Vec<_> = iter.collect();
                    damaged_lines
                        .iter()
                        .find(|line| line.line == 2)
                        .map(|line| line.damaged)
                }
                TermDamage::Full => Some(true), // Full damage
            }
        };

        // Should damage line 2
        assert_eq!(damage_result, Some(true), "Should damage line 2");
        term.reset_damage();

        // Test the general damage_line method
        term.damage_line(5);

        let damage_result_2 = {
            let damage = term.damage();
            match damage {
                TermDamage::Partial(iter) => {
                    let damaged_lines: Vec<_> = iter.collect();
                    damaged_lines
                        .iter()
                        .find(|line| line.line == 5)
                        .map(|line| line.damaged)
                }
                TermDamage::Full => Some(true),
            }
        };

        // Should damage line 5
        assert_eq!(damage_result_2, Some(true), "Should damage line 5");
    }

    /// Unit tests for keyboard mode stack functionality
    /// These tests verify the push, pop, and set operations for the keyboard mode stack
    /// which was refactored in commit 7cfd5f73a1934f641174ed3fe335b6f37cb75316
    ///
    /// Test coverage:
    /// - test_keyboard_mode_push_pop: Basic push and pop operations
    /// - test_keyboard_mode_stack_wraparound: Stack overflow protection and wraparound
    /// - test_keyboard_mode_pop_excessive: Handling of excessive pop operations
    /// - test_keyboard_mode_set_replace: Replace behavior for keyboard modes
    /// - test_keyboard_mode_set_union: Union behavior for keyboard modes
    /// - test_keyboard_mode_set_difference: Difference behavior for keyboard modes
    /// - test_keyboard_mode_report: Current mode reporting functionality
    /// - test_keyboard_mode_reset: Terminal reset behavior on keyboard stack
    /// - test_keyboard_mode_stack_underflow_protection: Stack underflow protection

    #[test]
    fn test_keyboard_mode_push_pop() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Initial state: stack should be empty with NO_MODE
        assert_eq!(
            term.keyboard_mode_stack[term.keyboard_mode_idx],
            KeyboardModes::NO_MODE.bits()
        );
        assert_eq!(term.keyboard_mode_idx, 0);

        // Push first mode using Handler trait
        Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);
        assert_eq!(term.keyboard_mode_idx, 1);
        assert_eq!(
            term.keyboard_mode_stack[1],
            KeyboardModes::DISAMBIGUATE_ESC_CODES.bits()
        );

        // Push second mode
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_EVENT_TYPES);
        assert_eq!(term.keyboard_mode_idx, 2);
        assert_eq!(
            term.keyboard_mode_stack[2],
            KeyboardModes::REPORT_EVENT_TYPES.bits()
        );

        // Pop one mode using Handler trait
        Handler::pop_keyboard_modes(&mut term, 1);
        assert_eq!(term.keyboard_mode_idx, 1);
        assert_eq!(term.keyboard_mode_stack[2], KeyboardModes::NO_MODE.bits()); // Should be cleared

        // Pop remaining mode
        Handler::pop_keyboard_modes(&mut term, 1);
        assert_eq!(term.keyboard_mode_idx, 0);
        assert_eq!(term.keyboard_mode_stack[1], KeyboardModes::NO_MODE.bits()); // Should be cleared
    }

    #[test]
    fn test_keyboard_mode_stack_wraparound() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Fill the stack to maximum depth using Handler trait
        for i in 0..KEYBOARD_MODE_STACK_MAX_DEPTH {
            Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);
            assert_eq!(
                term.keyboard_mode_idx,
                (i + 1) % KEYBOARD_MODE_STACK_MAX_DEPTH
            );
        }

        // Push one more - should wrap around
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_EVENT_TYPES);
        assert_eq!(term.keyboard_mode_idx, 1); // Should wrap to 1
        assert_eq!(
            term.keyboard_mode_stack[1],
            KeyboardModes::REPORT_EVENT_TYPES.bits()
        );
    }

    #[test]
    fn test_keyboard_mode_pop_excessive() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Push a few modes using Handler trait
        Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_EVENT_TYPES);
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_ALTERNATE_KEYS);

        // Pop more modes than exist - should clear everything
        Handler::pop_keyboard_modes(&mut term, KEYBOARD_MODE_STACK_MAX_DEPTH as u16);

        assert_eq!(term.keyboard_mode_idx, 0);
        // All modes should be cleared to NO_MODE
        for i in 0..KEYBOARD_MODE_STACK_MAX_DEPTH {
            assert_eq!(term.keyboard_mode_stack[i], KeyboardModes::NO_MODE.bits());
        }
    }

    #[test]
    fn test_keyboard_mode_set_replace() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Set initial mode using Handler trait method
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::DISAMBIGUATE_ESC_CODES,
            KeyboardModesApplyBehavior::Replace,
        );
        assert_eq!(
            term.keyboard_mode_stack[term.keyboard_mode_idx],
            KeyboardModes::DISAMBIGUATE_ESC_CODES.bits()
        );

        // Replace with different mode
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::REPORT_EVENT_TYPES,
            KeyboardModesApplyBehavior::Replace,
        );
        assert_eq!(
            term.keyboard_mode_stack[term.keyboard_mode_idx],
            KeyboardModes::REPORT_EVENT_TYPES.bits()
        );
    }

    #[test]
    fn test_keyboard_mode_set_union() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Set initial mode using Handler trait method
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::DISAMBIGUATE_ESC_CODES,
            KeyboardModesApplyBehavior::Replace,
        );

        // Add another mode using union
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::REPORT_EVENT_TYPES,
            KeyboardModesApplyBehavior::Union,
        );

        let expected = KeyboardModes::DISAMBIGUATE_ESC_CODES.bits()
            | KeyboardModes::REPORT_EVENT_TYPES.bits();
        assert_eq!(term.keyboard_mode_stack[term.keyboard_mode_idx], expected);
    }

    #[test]
    fn test_keyboard_mode_set_difference() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Set combined mode using Handler trait method
        let combined_mode =
            KeyboardModes::DISAMBIGUATE_ESC_CODES | KeyboardModes::REPORT_EVENT_TYPES;
        Handler::set_keyboard_mode(
            &mut term,
            combined_mode,
            KeyboardModesApplyBehavior::Replace,
        );

        // Remove one mode using difference
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::REPORT_EVENT_TYPES,
            KeyboardModesApplyBehavior::Difference,
        );

        assert_eq!(
            term.keyboard_mode_stack[term.keyboard_mode_idx],
            KeyboardModes::DISAMBIGUATE_ESC_CODES.bits()
        );
    }

    #[test]
    fn test_keyboard_mode_report() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let listener = VoidListener {};
        let mut term =
            Crosswords::new(size, CursorShape::Block, listener, window_id, 0, 10_000);

        // Push a mode and test reporting using Handler trait
        Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);

        // The report_keyboard_mode function sends an event through event_proxy
        // We can't easily test the exact output without mocking the event system,
        // but we can verify the current mode is correctly retrieved
        let current_mode = term.keyboard_mode_stack[term.keyboard_mode_idx];
        assert_eq!(current_mode, KeyboardModes::DISAMBIGUATE_ESC_CODES.bits());
    }

    #[test]
    fn test_keyboard_mode_reset() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Push several modes
        Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_EVENT_TYPES);
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_ALTERNATE_KEYS);

        // Reset terminal using Handler trait - use reset_state method
        term.reset_state();

        // Verify stack is reset
        assert_eq!(term.keyboard_mode_idx, 0);
        assert_eq!(term.inactive_keyboard_mode_idx, 0);
        for i in 0..KEYBOARD_MODE_STACK_MAX_DEPTH {
            assert_eq!(term.keyboard_mode_stack[i], 0);
            assert_eq!(term.inactive_keyboard_mode_stack[i], 0);
        }
    }

    #[test]
    fn test_keyboard_mode_stack_underflow_protection() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Start at index 0, try to pop using Handler trait - should wrap correctly
        assert_eq!(term.keyboard_mode_idx, 0);

        Handler::pop_keyboard_modes(&mut term, 1);

        // With wraparound logic, index should wrap to max-1
        let expected_idx = (0_usize.wrapping_sub(1)) % KEYBOARD_MODE_STACK_MAX_DEPTH;
        assert_eq!(term.keyboard_mode_idx, expected_idx);
        assert_eq!(term.keyboard_mode_stack[0], KeyboardModes::NO_MODE.bits()); // Should be cleared
    }

    #[test]
    fn test_xtversion_report() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let events = Rc::new(RefCell::new(Vec::new()));
        let listener = TestListener {
            events: events.clone(),
        };
        let mut term =
            Crosswords::new(size, CursorShape::Block, listener, window_id, 0, 10_000);

        // Call report_version using Handler trait
        Handler::report_version(&mut term);

        // Verify that a PtyWrite event was sent
        let captured_events = events.borrow();
        assert_eq!(captured_events.len(), 1, "Should have sent one event");

        // Verify the event is PtyWrite with the correct format
        match &captured_events[0] {
            RioEvent::PtyWrite(_route_id, text) => {
                // Expected format: DCS > | Rio {version} ST
                // DCS = \x1bP, ST = \x1b\\
                assert!(
                    text.starts_with("\x1bP>|Rio "),
                    "Should start with DCS>|Rio"
                );
                assert!(text.ends_with("\x1b\\"), "Should end with ST");

                // Extract version from the response
                let version = env!("CARGO_PKG_VERSION");
                let expected = format!("\x1bP>|Rio {}\x1b\\", version);
                assert_eq!(
                    text, &expected,
                    "XTVERSION response should match expected format"
                );
            }
            other => panic!("Expected PtyWrite event, got {:?}", other),
        }
    }

    #[test]
    fn set_title_emits_title_event() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            WindowId::from(0),
            7,
            10,
        );

        Handler::set_title(&mut term, Some("my title".to_string()));

        assert_eq!(term.title, "my title");
        assert!(
            events
                .borrow()
                .iter()
                .any(|e| matches!(e, RioEvent::Title(route, t) if *route == 7 && t == "my title")),
            "set_title should emit RioEvent::Title carrying its route id"
        );
    }

    #[test]
    fn reset_emits_empty_title_event_once() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            WindowId::from(0),
            7,
            10,
        );

        Handler::set_title(&mut term, Some("vim - foo.rs".to_string()));
        events.borrow_mut().clear();

        // RIS must announce the cleared title like any other change,
        // or the strip and titlebar keep the pre-reset text forever.
        Handler::reset_state(&mut term);
        let count = events
            .borrow()
            .iter()
            .filter(
                |e| matches!(e, RioEvent::Title(route, t) if *route == 7 && t.is_empty()),
            )
            .count();
        assert_eq!(count, 1);

        // A reset with no title set stays silent.
        events.borrow_mut().clear();
        Handler::reset_state(&mut term);
        assert!(events
            .borrow()
            .iter()
            .all(|e| !matches!(e, RioEvent::Title(..))));
    }

    #[test]
    fn set_current_directory_emits_event_once_per_change() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            WindowId::from(0),
            7,
            10,
        );

        let changes = || {
            events
                .borrow()
                .iter()
                .filter(
                    |e| matches!(e, RioEvent::CurrentDirectoryChanged(route) if *route == 7),
                )
                .count()
        };

        Handler::set_current_directory(&mut term, Some("/tmp/a".into()));
        Handler::set_current_directory(&mut term, Some("/tmp/a".into()));
        assert_eq!(
            changes(),
            1,
            "a repeated OSC 7 for the same directory must not re-emit"
        );
        assert_eq!(
            term.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/a"))
        );

        // Forgetting the directory is a change too, but only once.
        Handler::set_current_directory(&mut term, None);
        Handler::set_current_directory(&mut term, None);
        assert_eq!(changes(), 2, "clearing a known directory emits once");
        assert_eq!(term.current_directory, None);
    }

    #[test]
    fn bell_emits_bell_event_for_its_route() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            WindowId::from(0),
            7,
            10,
        );

        // Drive a real BEL byte through the parser rather than calling the
        // handler directly, so the C0 dispatch stays covered too.
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut term, b"\x07");

        assert!(
            events
                .borrow()
                .iter()
                .any(|e| matches!(e, RioEvent::Bell(route) if *route == 7)),
            "BEL should emit RioEvent::Bell carrying its route id"
        );
    }

    #[test]
    fn test_keyboard_mode_syncs_with_mode() {
        let size = CrosswordsSize::new(10, 10);
        let window_id = WindowId::from(0);
        let mut term = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Initially, no keyboard mode should be set
        assert!(!term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES));
        assert!(!term.mode().contains(Mode::REPORT_ALL_KEYS_AS_ESC));

        // Push DISAMBIGUATE_ESC_CODES
        Handler::push_keyboard_mode(&mut term, KeyboardModes::DISAMBIGUATE_ESC_CODES);
        assert!(
            term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES),
            "mode() should contain DISAMBIGUATE_ESC_CODES after push"
        );
        assert!(!term.mode().contains(Mode::REPORT_ALL_KEYS_AS_ESC));

        // Push REPORT_ALL_KEYS_AS_ESC (replaces previous mode at this stack level)
        Handler::push_keyboard_mode(&mut term, KeyboardModes::REPORT_ALL_KEYS_AS_ESC);
        assert!(
            term.mode().contains(Mode::REPORT_ALL_KEYS_AS_ESC),
            "mode() should contain REPORT_ALL_KEYS_AS_ESC after push"
        );
        assert!(!term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES),
            "mode() should not contain DISAMBIGUATE_ESC_CODES after pushing different mode"
        );

        // Pop back to previous level
        Handler::pop_keyboard_modes(&mut term, 1);
        assert!(
            term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES),
            "mode() should contain DISAMBIGUATE_ESC_CODES after pop"
        );
        assert!(
            !term.mode().contains(Mode::REPORT_ALL_KEYS_AS_ESC),
            "mode() should not contain REPORT_ALL_KEYS_AS_ESC after pop"
        );

        // Test set_keyboard_mode with Union
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::REPORT_EVENT_TYPES,
            KeyboardModesApplyBehavior::Union,
        );
        assert!(
            term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES),
            "mode() should still contain DISAMBIGUATE_ESC_CODES after union"
        );
        assert!(
            term.mode().contains(Mode::REPORT_EVENT_TYPES),
            "mode() should contain REPORT_EVENT_TYPES after union"
        );

        // Test set_keyboard_mode with Replace
        Handler::set_keyboard_mode(
            &mut term,
            KeyboardModes::REPORT_ALTERNATE_KEYS,
            KeyboardModesApplyBehavior::Replace,
        );
        assert!(
            term.mode().contains(Mode::REPORT_ALTERNATE_KEYS),
            "mode() should contain REPORT_ALTERNATE_KEYS after replace"
        );
        assert!(
            !term.mode().contains(Mode::DISAMBIGUATE_ESC_CODES),
            "mode() should not contain DISAMBIGUATE_ESC_CODES after replace"
        );
        assert!(
            !term.mode().contains(Mode::REPORT_EVENT_TYPES),
            "mode() should not contain REPORT_EVENT_TYPES after replace"
        );
    }

    /// Insert a small sixel graphic and verify that every cell in the
    /// image span carries the GRAPHICS flag with a valid extras_id
    /// pointing to a GraphicCell in the extras table.
    #[test]
    fn sixel_stores_placement_spanning_cells() {
        let size = CrosswordsSize::new(20, 10);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        cw.graphics.cell_width = 10.0;
        cw.graphics.cell_height = 10.0;

        let graphic = GraphicData {
            id: rio_graphics::GraphicId::new(0),
            width: 20,
            height: 20,
            pixels: vec![0u8; 20 * 20 * 4],
            color_type: rio_graphics::ColorType::Rgba,
            is_opaque: true,
            display_width: None,
            display_height: None,
            resize: None,
            transmit_time: crate::time::Instant::now(),
        };

        cw.insert_graphic(graphic, None, None);

        // One placement spanning rows 0..2 x cols 0..2; cells stay
        // untouched (placements are the single source of truth).
        assert_eq!(cw.graphics.atlas_placements.len(), 1);
        let p = &cw.graphics.atlas_placements[0];
        assert_eq!((p.abs_row, p.col, p.columns, p.rows), (0, 0, 2, 2));
        assert!(cw.grid[Line(0)][Column(0)].extras_id().is_none());
        // The placement holds the image key alive.
        assert_eq!(cw.graphics.atlas_key_refs.len(), 1);
    }

    /// An image that doesn't move the cursor (kitty `C=1`, OSC 1337
    /// `doNotMoveCursor=1`) leaves it waiting to wrap if it was, though
    /// placing it steps through the image's rows with line feeds.
    #[test]
    fn an_image_that_keeps_the_cursor_keeps_its_pending_wrap() {
        let size = CrosswordsSize::new(20, 10);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        cw.graphics.cell_width = 10.0;
        cw.graphics.cell_height = 10.0;
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[3;1H01234567890123456789");
        assert!(cw.grid.cursor.should_wrap);
        let graphic = GraphicData {
            id: rio_graphics::GraphicId::new(0),
            width: 10,
            height: 30,
            pixels: vec![0u8; 10 * 30 * 4],
            color_type: rio_graphics::ColorType::Rgba,
            is_opaque: true,
            display_width: None,
            display_height: None,
            resize: None,
            transmit_time: crate::time::Instant::now(),
        };
        cw.insert_graphic(graphic, None, Some(1));
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(19)));
        assert!(cw.grid.cursor.should_wrap);
        parser.advance(&mut cw, b"X");
        assert_eq!(cw.grid[Line(2)][Column(19)].c(), '9');
        assert_eq!(cw.grid[Line(3)][Column(0)].c(), 'X');
    }

    /// Verify that `cell_graphic()` reads the first GraphicCell back.
    #[test]
    fn insert_graphic_creates_and_replaces_placements() {
        let size = CrosswordsSize::new(20, 10);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        cw.graphics.cell_width = 10.0;
        cw.graphics.cell_height = 10.0;

        let graphic = GraphicData {
            id: rio_graphics::GraphicId::new(0),
            width: 10,
            height: 10,
            pixels: vec![0u8; 10 * 10 * 4],
            color_type: rio_graphics::ColorType::Rgba,
            is_opaque: true,
            display_width: None,
            display_height: None,
            resize: None,
            transmit_time: crate::time::Instant::now(),
        };
        cw.insert_graphic(graphic.clone(), None, Some(1));

        assert_eq!(cw.graphics.atlas_placements.len(), 1);
        let p = &cw.graphics.atlas_placements[0];
        assert_eq!((p.abs_row, p.col, p.columns, p.rows), (0, 0, 1, 1));

        // A second image fully covering the first replaces it.
        cw.grid.cursor.pos = Pos::new(Line(0), Column(0));
        cw.insert_graphic(graphic, None, Some(1));
        assert_eq!(cw.graphics.atlas_placements.len(), 1);
        assert_eq!(cw.graphics.atlas_key_refs.len(), 1);
    }

    /// Headless embedders never set `graphics.cell_width`/`cell_height`;
    /// inserting a graphic then must be a no-op instead of panicking in the
    /// row-fill loop (`step_by(0)`).
    #[test]
    fn insert_graphic_without_cell_dimensions_is_noop() {
        let size = CrosswordsSize::new(20, 10);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        let graphic = GraphicData {
            id: rio_graphics::GraphicId::new(0),
            width: 10,
            height: 10,
            pixels: vec![0u8; 10 * 10 * 4],
            color_type: rio_graphics::ColorType::Rgba,
            is_opaque: true,
            display_width: None,
            display_height: None,
            resize: None,
            transmit_time: crate::time::Instant::now(),
        };
        cw.insert_graphic(graphic, None, Some(1));
        assert!(cw.graphics.atlas_placements.is_empty());
    }

    // ------------------------------------------------------------------
    // Emoji presentation variation selectors (VS15 / VS16).
    // See `input()` + `apply_emoji_vs16` / `apply_emoji_vs15`.
    // ------------------------------------------------------------------

    fn new_term(cols: usize, rows: usize) -> Crosswords<VoidListener> {
        let size = CrosswordsSize::new(cols, rows);
        let window_id = crate::event::WindowId::from(0);
        Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        )
    }

    #[test]
    fn vs16_widens_text_presentation_emoji() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        // 🎟 (U+1F39F, EAW=N, default text presentation) then VS16.
        cw.input('\u{1F39F}');
        cw.input('\u{FE0F}');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].c(), '\u{1F39F}');
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Wide);
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Spacer);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
        assert!(!cw.grid.cursor.should_wrap);
        // VS16 still attached as combining mark to the base cell.
        assert_eq!(cw.grid.marks_at(Pos::new(row, Column(0))), &['\u{FE0F}']);
    }

    #[test]
    fn vs16_on_non_emoji_base_leaves_cell_narrow() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        cw.input('a');
        cw.input('\u{FE0F}');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].c(), 'a');
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid.cursor.pos.col, Column(1));
    }

    #[test]
    fn vs16_on_already_wide_emoji_is_noop() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        // 🤝 (U+1F91D, EAW=W, already wide).
        cw.input('\u{1F91D}');
        cw.input('\u{FE0F}');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Wide);
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Spacer);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
    }

    #[test]
    fn vs15_narrows_default_emoji() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        // 👍 (U+1F44D THUMBS UP) defaults to emoji presentation. It is
        // listed in emoji-variation-sequences.txt with a VS15 narrowing
        // sequence (unlike e.g. 🤝 U+1F91D, which has no VS entry at all).
        cw.input('\u{1F44D}');
        cw.input('\u{FE0E}');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].c(), '\u{1F44D}');
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid.cursor.pos.col, Column(1));
        assert!(!cw.grid.cursor.should_wrap);
    }

    #[test]
    fn vs15_on_non_listed_emoji_is_noop() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        // 🤝 (U+1F91D) is default-emoji but has no VS entry, so VS15
        // cannot narrow it — the grid must keep the Wide+Spacer pair.
        cw.input('\u{1F91D}');
        cw.input('\u{FE0E}');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Wide);
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Spacer);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
    }

    #[test]
    fn vs16_at_column_zero_noop() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        // VS16 with no preceding base must be ignored.
        cw.input('\u{FE0F}');
        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid.cursor.pos.col, Column(0));
    }

    /// Repairing a stranded spacer at the row's last column must keep
    /// WRAPLINE: the flag marks the logical line for reflow, and the
    /// op never targeted that cell.
    #[test]
    fn seam_repair_preserves_wrapline() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(4, 3);
        cw.input('a');
        cw.input('a');
        cw.input('\u{5BBD}'); // Wide at 2, Spacer at 3
        cw.input('b'); // wraps; WRAPLINE lands on the spacer at (0,3)
        assert!(cw.grid[Line(0)][Column(3)].wrapline());
        cw.goto(Line(0), Column(2));
        cw.erase_chars(Column(1)); // blank the lead; sweep repairs the spacer
        assert_eq!(cw.grid[Line(0)][Column(3)].wide(), Wide::Narrow);
        assert!(cw.grid[Line(0)][Column(3)].wrapline());
    }

    /// ED partial-row clears split pairs at the cursor boundary too.
    #[test]
    fn clear_screen_partial_rows_repair_seams() {
        use crate::performer::handler::Handler;
        // Above: cursor on the lead → clears [..=0], strands the spacer.
        let mut cw = new_term(6, 3);
        cw.input('\u{5BBD}'); // Wide at 0, Spacer at 1
        cw.goto(Line(0), Column(0));
        cw.clear_screen(ClearMode::Above);
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);

        // Below: cursor on the spacer → clears [2..], strands the lead.
        let mut cw = new_term(6, 3);
        cw.input('a');
        cw.input('\u{5BBD}'); // Wide at 1, Spacer at 2
        cw.goto(Line(0), Column(2));
        cw.clear_screen(ClearMode::Below);
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');
    }

    /// DCH dragging a row-final LeadingSpacer into the interior leaves
    /// meaningless padding; the sweep reverts it to narrow.
    #[test]
    fn delete_chars_normalizes_interior_leading_spacer() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(4, 3);
        cw.input('a');
        cw.input('a');
        cw.input('a');
        cw.input('\u{5BBD}'); // no room: LeadingSpacer at (0,3), pair wraps
        assert_eq!(cw.grid[Line(0)][Column(3)].wide(), Wide::LeadingSpacer);
        cw.goto(Line(0), Column(0));
        cw.delete_chars(1); // LeadingSpacer shifts to col 2
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::Narrow);
    }

    /// ECH erasing only the spacer half of a wide pair must clear the
    /// stranded lead too, mirroring `write_cell`'s overwrite cleanup.
    #[test]
    fn erase_chars_repairs_split_wide_pair() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 2);
        cw.input('\u{5BBD}'); // 宽: Wide at 0, Spacer at 1
        cw.goto(Line(0), Column(1));
        cw.erase_chars(Column(1)); // erase just the spacer
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), '\0');
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);

        // And the mirror case: erase through the lead, strand the spacer.
        let mut cw = new_term(6, 2);
        cw.input('a');
        cw.input('\u{5BBD}'); // Wide at 1, Spacer at 2
        cw.goto(Line(0), Column(0));
        cw.erase_chars(Column(2)); // erases 'a' + the lead
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(2)].c(), '\0');
    }

    /// DCH shifting a spacer into a position whose lead was deleted
    /// must not leave the orphan behind.
    #[test]
    fn delete_chars_repairs_orphaned_spacer() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 2);
        cw.input('a');
        cw.input('\u{5BBD}'); // a at 0, Wide at 1, Spacer at 2
        cw.goto(Line(0), Column(1));
        cw.delete_chars(1); // deletes the lead; spacer shifts to col 1
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');
    }

    /// ICH pushing a wide pair so its lead lands on the last column
    /// (spacer pushed off the row) must clear the stranded lead.
    #[test]
    fn insert_blank_repairs_pair_pushed_off_the_edge() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(4, 2);
        cw.goto(Line(0), Column(2));
        cw.input('\u{5BBD}'); // Wide at 2, Spacer at 3
        cw.goto(Line(0), Column(0));
        cw.insert_blank(1); // lead lands at 3, spacer falls off
        assert_eq!(cw.grid[Line(0)][Column(3)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(3)].c(), '\0');
    }

    /// ICH, DCH, DECIC and DECDC edit the row under the cursor, which
    /// drops a pending wrap; DECIC and DECDC outside the region do
    /// nothing, wrap included.
    #[test]
    fn row_edits_drop_a_pending_wrap() {
        for seq in [&b"\x1b[@"[..], b"\x1b[P", b"\x1b['}", b"\x1b['~"] {
            let mut cw = new_term(6, 3);
            let mut parser = crate::performer::handler::Processor::default();
            parser.advance(&mut cw, b"abcdef");
            assert!(cw.grid.cursor.should_wrap);
            parser.advance(&mut cw, seq);
            assert!(!cw.grid.cursor.should_wrap, "{seq:?}");
            // The next character lands in the last column, not the next row.
            parser.advance(&mut cw, b"X");
            assert_eq!(cw.grid.cursor.pos.row, Line(0), "{seq:?}");
        }

        for seq in [&b"\x1b['}"[..], b"\x1b['~"] {
            let mut cw = new_term(6, 4);
            let mut parser = crate::performer::handler::Processor::default();
            parser.advance(&mut cw, b"\x1b[3;4r\x1b[1;1Habcdef");
            assert!(cw.grid.cursor.should_wrap);
            parser.advance(&mut cw, seq);
            assert!(cw.grid.cursor.should_wrap, "{seq:?}");
        }
    }

    /// Four rows "abcdef", "ghijkl", "mnopqr", "stuvwx" on a 6x4 grid,
    /// then `seq`.
    fn columns_term(seq: &[u8]) -> Crosswords<VoidListener> {
        let mut cw = new_term(6, 4);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx");
        parser.advance(&mut cw, seq);
        cw
    }

    fn screen_text(cw: &Crosswords<VoidListener>) -> Vec<String> {
        (0..cw.grid.screen_lines() as i32)
            .map(|y| {
                (0..cw.grid.columns())
                    .map(|x| match cw.grid[Line(y)][Column(x)].c() {
                        '\0' => ' ',
                        c => c,
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn decic_inserts_columns_in_the_scrolling_region() {
        // Region rows 2..=3, cursor at row 2, column 3.
        let cw = columns_term(b"\x1b[2;3r\x1b[2;3H\x1b[2'}");
        assert_eq!(screen_text(&cw), ["abcdef", "gh  ij", "mn  op", "stuvwx"]);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(2)));
        // Occupancy follows the shift.
        assert_eq!(cw.grid.header(Line(1)).occ(), 6);

        // The default count is 1, a count of 0 is 1, and a count past
        // the right edge blanks the rest of the row.
        let cw = columns_term(b"\x1b[1;5H\x1b['}");
        assert_eq!(screen_text(&cw)[0], "abcd e");
        assert_eq!(screen_text(&cw)[3], "stuv w");
        let cw = columns_term(b"\x1b[1;5H\x1b[0'}");
        assert_eq!(screen_text(&cw)[0], "abcd e");
        let cw = columns_term(b"\x1b[1;5H\x1b[99'}");
        assert_eq!(screen_text(&cw), ["abcd  ", "ghij  ", "mnop  ", "stuv  "]);
    }

    #[test]
    fn decdc_deletes_columns_in_the_scrolling_region() {
        let cw = columns_term(b"\x1b[2;3r\x1b[3;2H\x1b[2'~");
        assert_eq!(screen_text(&cw), ["abcdef", "gjkl  ", "mpqr  ", "stuvwx"]);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(1)));

        let cw = columns_term(b"\x1b[1;2H\x1b[0'~");
        assert_eq!(screen_text(&cw)[0], "acdef ");
        let cw = columns_term(b"\x1b[1;2H\x1b[99'~");
        assert_eq!(screen_text(&cw), ["a     ", "g     ", "m     ", "s     "]);
    }

    #[test]
    fn decic_and_decdc_do_nothing_outside_the_scrolling_region() {
        let before = screen_text(&columns_term(b""));
        let cw = columns_term(b"\x1b[2;3r\x1b[1;3H\x1b[2'}\x1b[4;3H\x1b[2'~");
        assert_eq!(screen_text(&cw), before);
    }

    #[test]
    fn decic_and_decdc_fill_with_the_background_color() {
        for seq in [
            &b"\x1b[1;3H\x1b[44m\x1b[2'}"[..],
            b"\x1b[1;3H\x1b[44m\x1b[2'~",
        ] {
            let cw = columns_term(seq);
            let col = if seq.ends_with(b"}") { 2 } else { 5 };
            for y in 0..4 {
                let cell = cw.grid[Line(y)][Column(col)];
                assert!(cell.is_bg_only() && cell != Square::default());
            }
        }
    }

    #[test]
    fn decic_and_decdc_clear_split_wide_chars() {
        // DECIC pushes a wide lead onto the last column: its spacer
        // falls off, so the pair is cleared.
        let mut cw = new_term(4, 2);
        cw.goto(Line(1), Column(2));
        cw.input('\u{5BBD}');
        cw.goto(Line(0), Column(0));
        cw.insert_columns(1);
        assert_eq!(cw.grid[Line(1)][Column(3)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(1)][Column(3)].c(), '\0');

        // DECDC at the spacer of a wide char clears its lead.
        let mut cw = new_term(4, 2);
        cw.goto(Line(1), Column(0));
        cw.input('\u{5BBD}');
        cw.input('x');
        cw.goto(Line(0), Column(1));
        cw.delete_columns(1);
        assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\0');
        assert_eq!(cw.grid[Line(1)][Column(1)].c(), 'x');
    }

    #[test]
    fn decic_damages_every_row_of_the_region() {
        let mut cw = columns_term(b"\x1b[2;3r");
        cw.reset_damage();
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[2;1H\x1b['}");
        let lines: Vec<usize> = match cw.damage() {
            TermDamage::Partial(it) => it.map(|l| l.line).collect(),
            TermDamage::Full => panic!("expected partial damage"),
        };
        assert!(lines.contains(&1) && lines.contains(&2));
    }

    #[test]
    fn decbi_moves_left_or_shifts_the_region_right() {
        let cw = columns_term(b"\x1b[1;3H\x1b6");
        assert_eq!(screen_text(&cw)[0], "abcdef");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(1)));

        let cw = columns_term(b"\x1b[2;3r\x1b[2;1H\x1b6");
        assert_eq!(screen_text(&cw), ["abcdef", " ghijk", " mnopq", "stuvwx"]);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(0)));
    }

    #[test]
    fn decfi_moves_right_or_shifts_the_region_left() {
        let cw = columns_term(b"\x1b[1;3H\x1b9");
        assert_eq!(screen_text(&cw)[0], "abcdef");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(3)));

        let cw = columns_term(b"\x1b[2;3r\x1b[2;6H\x1b9");
        assert_eq!(screen_text(&cw), ["abcdef", "hijkl ", "nopqr ", "stuvwx"]);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(5)));
    }

    #[test]
    fn decbi_and_decfi_clear_pending_wrap() {
        // "stuvwx" filled row 3, so the wrap is pending at column 5.
        let cw = columns_term(b"\x1b6");
        assert!(!cw.grid.cursor.should_wrap);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(4)));

        let mut cw = columns_term(b"\x1b9");
        assert!(!cw.grid.cursor.should_wrap);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(5)));
        assert_eq!(screen_text(&cw)[0], "bcdef ");
        // The next character overwrites the last column, no wrap.
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"Z");
        assert_eq!(screen_text(&cw)[3], "tuvwxZ");
    }

    /// `columns_term` with DECLRMM set, then `seq`.
    fn margins_term(seq: &[u8]) -> Crosswords<VoidListener> {
        let mut cw = columns_term(b"\x1b[?69h");
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, seq);
        cw
    }

    #[test]
    fn csi_s_sets_left_and_right_margins_only_in_declrmm() {
        // Without DECLRMM, CSI s saves the cursor (SCOSC), with
        // parameters too.
        let cw = columns_term(b"\x1b[2;3H\x1b[2;5s\x1b[H\x1b[u");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(2)));
        assert_eq!(cw.horizontal_margins, 0..6);

        // With it, DECSLRM sets the margins and homes the cursor.
        let cw = margins_term(b"\x1b[2;3H\x1b[2;5s");
        assert_eq!(cw.horizontal_margins, 1..5);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(0)));
        // In origin mode, home is the margins' top-left.
        let cw = margins_term(b"\x1b[2;3r\x1b[?6h\x1b[2;5s");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(1)));
        // Defaults, and a right margin past the screen.
        let cw = margins_term(b"\x1b[3s");
        assert_eq!(cw.horizontal_margins, 2..6);
        let cw = margins_term(b"\x1b[2;99s");
        assert_eq!(cw.horizontal_margins, 1..6);
        let cw = margins_term(b"\x1b[2;5s\x1b[s");
        assert_eq!(cw.horizontal_margins, 0..6);
        // A left margin not left of the right one is ignored.
        for seq in [
            &b"\x1b[2;5s\x1b[3;3H\x1b[4;4s"[..],
            b"\x1b[2;5s\x1b[3;3H\x1b[5;2s",
        ] {
            let cw = margins_term(seq);
            assert_eq!(cw.horizontal_margins, 1..5);
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(2)));
        }
    }

    #[test]
    fn left_and_right_margins_reset() {
        // Resetting DECLRMM, DECCOLM, RIS and a resize.
        for seq in [&b"\x1b[?69l"[..], b"\x1b[?3h", b"\x1bc"] {
            let cw = margins_term(&[b"\x1b[2;5s", seq].concat());
            assert_eq!(cw.horizontal_margins, 0..6, "{seq:?}");
            assert!(!cw.mode.contains(Mode::LEFT_RIGHT_MARGIN), "{seq:?}");
        }
        let mut cw = margins_term(b"\x1b[2;5s");
        cw.resize(CrosswordsSize::new(8, 4));
        assert_eq!(cw.horizontal_margins, 0..8);
    }

    #[test]
    fn decrqm_reports_left_right_margin_mode() {
        let replies = ReplyRecorder::default();
        let mut cw = Crosswords::new(
            CrosswordsSize::new(4, 4),
            CursorShape::Block,
            replies.clone(),
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[?69$p\x1b[?69h\x1b[?69$p");
        assert_eq!(
            *replies.0.lock().unwrap(),
            vec!["\x1b[?69;2$y", "\x1b[?69;1$y"]
        );
    }

    #[test]
    fn printing_wraps_at_the_right_margin_to_the_left_one() {
        let cw = margins_term(b"\x1b[2;5s\x1b[1;2HXYZWVU");
        assert_eq!(screen_text(&cw)[..2], ["aXYZWf", "gVUjkl"]);
        // Wrapping at a right margin short of the screen's edge doesn't
        // join the rows.
        assert!(!cw.grid[Line(0)][Column(5)].wrapline());

        // Right of the margin, printing wraps at the screen's edge.
        let cw = margins_term(b"\x1b[2;4s\x1b[1;6HXY");
        assert_eq!(screen_text(&cw)[..2], ["abcdeX", "gYijkl"]);

        // A wide char that doesn't fit before the margin wraps whole,
        // leaving a blank.
        let cw = margins_term(b"\x1b[1;4s\x1b[1;4H\xe7\x95\x8c");
        assert_eq!(screen_text(&cw)[0], "abc ef");
        assert_ne!(cw.grid[Line(0)][Column(3)].wide(), Wide::LeadingSpacer);
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\u{754c}');
        assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Wide);
    }

    #[test]
    fn cursor_moves_stop_at_the_left_and_right_margins() {
        let col = |seq: &[u8]| margins_term(seq).grid.cursor.pos.col.0;
        // CR to the left margin, or column 0 left of it.
        assert_eq!(col(b"\x1b[2;5s\x1b[1;4H\r"), 1);
        assert_eq!(col(b"\x1b[2;5s\x1b[1;1H\r"), 0);
        // CUF, HT and CUB stop at the margins from inside them.
        assert_eq!(col(b"\x1b[2;5s\x1b[1;3H\x1b[9C"), 4);
        assert_eq!(col(b"\x1b[2;5s\x1b[1;3H\t"), 4);
        assert_eq!(col(b"\x1b[2;5s\x1b[1;4H\x1b[9D"), 1);
        assert_eq!(col(b"\x1b[2;5s\x1b[1;2H\x08"), 1);
        // From outside them, at the screen's edges.
        assert_eq!(col(b"\x1b[2;5s\x1b[1;6H\x1b[9C"), 5);
        assert_eq!(col(b"\x1b[3;5s\x1b[1;2H\x1b[9D"), 0);
    }

    #[test]
    fn origin_mode_positions_count_from_the_margins() {
        let pos = |seq: &[u8]| margins_term(seq).grid.cursor.pos;
        let base = b"\x1b[2;3r\x1b[2;5s\x1b[?6h";
        assert_eq!(
            pos(&[&base[..], b"\x1b[2;3H"].concat()),
            Pos::new(Line(2), Column(3))
        );
        assert_eq!(
            pos(&[&base[..], b"\x1b[9;9H"].concat()),
            Pos::new(Line(2), Column(4))
        );
        // CHA and VPA move only their own axis.
        assert_eq!(
            pos(&[&base[..], b"\x1b[2;3H\x1b[1G"].concat()),
            Pos::new(Line(2), Column(1))
        );
        assert_eq!(
            pos(&[&base[..], b"\x1b[2;3H\x1b[1d"].concat()),
            Pos::new(Line(1), Column(3))
        );
        // CNL and CPL go to the column CR would.
        let cnl =
            |seq: &[u8]| margins_term(&[b"\x1b[3;5s", seq].concat()).grid.cursor.pos;
        assert_eq!(cnl(b"\x1b[2;4H\x1b[E"), Pos::new(Line(2), Column(2)));
        assert_eq!(cnl(b"\x1b[2;4H\x1b[F"), Pos::new(Line(0), Column(2)));
        assert_eq!(cnl(b"\x1b[2;1H\x1b[E"), Pos::new(Line(2), Column(0)));
        assert_eq!(
            cnl(b"\x1b[?6h\x1b[2;2H\x1b[E"),
            Pos::new(Line(2), Column(2))
        );
        let cw = columns_term(b"\x1b[2;4H\x1b[E");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(2), Column(0)));

        // CHA in origin mode, margins or not, keeps the row.
        let cw = columns_term(b"\x1b[2;4r\x1b[?6h\x1b[3G");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(2)));
        // CR in origin mode goes to the left margin.
        assert_eq!(
            pos(&[&base[..], b"\x1b[2;3H\r"].concat()),
            Pos::new(Line(2), Column(1))
        );
    }

    #[test]
    fn ich_and_dch_stay_in_the_left_and_right_margins() {
        let cw = margins_term(b"\x1b[2;5s\x1b[1;3H\x1b[@");
        assert_eq!(screen_text(&cw)[0], "ab cdf");
        let cw = margins_term(b"\x1b[2;5s\x1b[1;3H\x1b[P");
        assert_eq!(screen_text(&cw)[0], "abde f");
        let cw = margins_term(b"\x1b[2;5s\x1b[1;3H\x1b[9P");
        assert_eq!(screen_text(&cw)[0], "ab   f");
        // Outside them, nothing happens.
        let before = screen_text(&columns_term(b""));
        let cw = margins_term(b"\x1b[2;5s\x1b[1;6H\x1b[@\x1b[1;1H\x1b[P");
        assert_eq!(screen_text(&cw), before);
    }

    #[test]
    fn horizontal_scrolling_stays_in_the_left_and_right_margins() {
        let cw = margins_term(b"\x1b[2;5s\x1b[1;3H\x1b['}");
        assert_eq!(screen_text(&cw), ["ab cdf", "gh ijl", "mn opr", "st uvx"]);
        let cw = margins_term(b"\x1b[2;5s\x1b[1;3H\x1b['~");
        assert_eq!(screen_text(&cw), ["abde f", "ghjk l", "mnpq r", "stvw x"]);
        // DECBI at the left margin and DECFI at the right one shift it.
        let cw = margins_term(b"\x1b[2;5s\x1b[1;2H\x1b6");
        assert_eq!(screen_text(&cw)[0], "a bcdf");
        let cw = margins_term(b"\x1b[2;5s\x1b[1;5H\x1b9");
        assert_eq!(screen_text(&cw)[0], "acde f");
        // Outside them, DECIC and DECDC do nothing.
        let before = screen_text(&columns_term(b""));
        let cw = margins_term(b"\x1b[2;5s\x1b[1;6H\x1b['}\x1b[1;1H\x1b['~");
        assert_eq!(screen_text(&cw), before);
    }

    #[test]
    fn vertical_scrolling_moves_only_the_rectangle_in_the_margins() {
        let up = ["ahijkf", "gnopql", "mtuvwr", "s    x"];
        let down = ["a    f", "gbcdel", "mhijkr", "snopqx"];
        for (seq, want) in [
            (&b"\x1b[S"[..], up),
            (b"\x1b[T", down),
            (b"\x1b[4;3H\n", up),
            (b"\x1b[1;3H\x1bM", down),
            (b"\x1b[1;3H\x1b[M", up),
            (b"\x1b[1;3H\x1b[L", down),
        ] {
            let cw = margins_term(&[b"\x1b[2;5s", seq].concat());
            assert_eq!(screen_text(&cw), want, "{seq:?}");
            assert_eq!(cw.grid.history_size(), 0, "{seq:?}");
        }
        // IL and DL from the cursor's row down, and the cursor goes to
        // the left margin.
        let cw = margins_term(b"\x1b[2;5s\x1b[2;4H\x1b[L");
        assert_eq!(screen_text(&cw), ["abcdef", "g    l", "mhijkr", "snopqx"]);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(1)));
        let cw = margins_term(b"\x1b[2;5s\x1b[2;4H\x1b[M");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(1)));

        // Outside the margins, LF at the bottom, RI at the top, IL and
        // DL do nothing.
        let before = screen_text(&columns_term(b""));
        let cw = margins_term(b"\x1b[2;5s\x1b[4;1H\n\x1b[1;6H\x1bM\x1b[L\x1b[M");
        assert_eq!(screen_text(&cw), before);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(5)));
    }

    #[test]
    fn il_and_dl_move_the_cursor_to_the_first_column() {
        for seq in [&b"\x1b[L"[..], b"\x1b[M"] {
            // From the middle of a row, and from a pending wrap.
            let cw = columns_term(&[b"\x1b[2;4H", seq].concat());
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(0)), "{seq:?}");
            let cw = columns_term(seq);
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(0)), "{seq:?}");
            assert!(!cw.grid.cursor.should_wrap, "{seq:?}");
            // Outside the scrolling region they do nothing.
            let cw = columns_term(&[b"\x1b[2;3r\x1b[4;4H", seq].concat());
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(3), Column(3)), "{seq:?}");
        }
    }

    #[test]
    fn vertical_scrolling_in_the_margins_keeps_the_row_wraps() {
        // "abcdefgh" wraps row 0 onto row 1.
        let mut cw = new_term(6, 3);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"abcdefgh\x1b[?69h\x1b[2;6s\x1b[S");
        assert!(cw.grid[Line(0)][Column(5)].wrapline());
        assert_eq!(screen_text(&cw)[..2], ["ah    ", "g     "]);
    }

    #[test]
    fn margins_clear_wide_chars_they_split() {
        // A wide char across the left margin.
        let mut cw = new_term(6, 2);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, "a\u{754c}bcd".as_bytes());
        parser.advance(&mut cw, b"\x1b[?69h\x1b[3;6s\x1b[T");
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');
        assert_eq!(screen_text(&cw), ["a     ", "   bcd"]);
    }

    #[test]
    fn a_tab_right_of_the_right_margin_stays_put() {
        let mut cw = new_term(20, 3);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, b"\x1b[?69h\x1b[3;6s\x1b[1;10H\t");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(9)));
        // Inside the margins it stops at the right one.
        parser.advance(&mut cw, b"\x1b[1;4H\t\t");
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(5)));
    }

    #[test]
    fn decaln_resets_the_margins_origin_mode_and_the_cursor() {
        let mut cw = new_term(10, 4);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(
            &mut cw,
            b"\x1b[?69h\x1b[3;6s\x1b[2;3r\x1b[?6h\x1b[2;2H\x1b#8",
        );
        assert_eq!(cw.horizontal_margins, 0..10);
        assert_eq!(cw.scroll_region, Line(0)..Line(4));
        assert!(!cw.mode.contains(Mode::ORIGIN));
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(0)));
        // (The mode itself stays set.)
        assert!(cw.mode.contains(Mode::LEFT_RIGHT_MARGIN));
    }

    #[test]
    fn a_rectangular_move_combines_the_prompt_marks_of_both_rows() {
        use crate::crosswords::grid::row::SemanticPrompt;
        let mut cw = new_term(6, 4);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(
            &mut cw,
            b"\x1b[4;1H\x1b]133;A\x07$ \x1b[?69h\x1b[3;6s\x1b[S",
        );
        let mark = |cw: &Crosswords<VoidListener>, line: i32| {
            cw.grid.header(Line(line)).semantic_prompt()
        };
        // Row 2 took the cells of row 3 and its mark; row 3 kept its own.
        assert_eq!(mark(&cw, 2), SemanticPrompt::Prompt);
        assert_eq!(mark(&cw, 3), SemanticPrompt::Prompt);
        assert_eq!(mark(&cw, 1), SemanticPrompt::None);
    }

    #[test]
    fn insert_mode_clears_a_wide_char_it_cuts_at_the_right_margin() {
        // The pair at columns 3-4 shifts across the right margin (5).
        let mut cw = new_term(8, 1);
        let mut parser = crate::performer::handler::Processor::default();
        parser.advance(&mut cw, "abc\u{754c}fg".as_bytes());
        parser.advance(&mut cw, b"\x1b[?69h\x1b[1;5s\x1b[4h\x1b[1;2Hx");
        for col in 0..8 {
            assert!(!cw.grid[Line(0)][Column(col)].is_wide(), "column {col}");
        }
        assert_eq!(screen_text(&cw), ["axbc fg "]);
    }

    /// EL to the left of the cursor erases the lead of a pair the
    /// cursor sits on; the spacer past the cleared range must go too.
    #[test]
    fn clear_line_left_repairs_stranded_spacer() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 2);
        cw.input('\u{5BBD}'); // Wide at 0, Spacer at 1
        cw.goto(Line(0), Column(0));
        cw.clear_line(LineClearMode::Left); // clears only col 0
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Narrow);
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');
    }

    /// Clearing the wide char at column 0 of a wrapped row must revert
    /// the `LeadingSpacer` closing the previous row.
    #[test]
    fn clear_line_reverts_stale_leading_spacer() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(3, 3);
        cw.input('a');
        cw.input('a');
        cw.input('\u{5BBD}'); // no room: LeadingSpacer at (0,2), pair on row 1
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::LeadingSpacer);
        cw.goto(Line(1), Column(0));
        cw.clear_line(LineClearMode::All);
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::Narrow);
    }

    #[test]
    fn vs16_at_last_column_wraps_base_to_next_row() {
        use crate::performer::handler::Handler;
        // Width 3 so that a 1-cell base at col 2 has no room for a spacer.
        let mut cw = new_term(3, 3);
        cw.input('a');
        cw.input('a');
        cw.input('\u{1F39F}');
        // Cursor at col 2 with should_wrap=true after writing base in last col.
        assert!(cw.grid.cursor.should_wrap);
        cw.input('\u{FE0F}');

        // Old row's last cell is now a LeadingSpacer signalling that a wide
        // glyph continues on the wrapped line. The base char itself moves to
        // (1, 0) marked Wide, with a Spacer at (1, 1).
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), 'a');
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), 'a');
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::LeadingSpacer);

        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\u{1F39F}');
        assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Wide);
        assert_eq!(cw.grid[Line(1)][Column(1)].wide(), Wide::Spacer);

        assert_eq!(cw.grid.cursor.pos.row, Line(1));
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
        assert!(!cw.grid.cursor.should_wrap);
    }

    /// A combining mark aimed at a bg-only cell must be dropped: those
    /// cells store color where the extras id lives, so reading an id
    /// there would clone an unrelated slot (someone's hyperlink) onto
    /// the cell, and writing one back would corrupt the color.
    #[test]
    fn combining_mark_on_bg_only_cell_is_dropped() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 3);
        // Keep an early slot id live so a garbage id would hit it.
        let link = Hyperlink::new(None::<&str>, "https://x.example");
        cw.set_hyperlink(Some(link));
        cw.input('a');
        cw.set_hyperlink(None);
        // Colored bg-only blanks.
        cw.terminal_attribute(Attr::Background(crate::config::colors::AnsiColor::Spec(
            ColorRgb { r: 0, g: 0, b: 200 },
        )));
        cw.goto(Line(1), Column(0));
        cw.erase_chars(Column(3));
        let before = cw.grid[Line(1)][Column(0)];
        assert!(!matches!(
            before.content_tag(),
            crate::crosswords::square::ContentTag::Codepoint
        ));
        // Mark lands after the blank at column 0.
        cw.goto(Line(1), Column(1));
        cw.input('\u{301}');
        let after = cw.grid[Line(1)][Column(0)];
        assert_eq!(after, before, "bg-only cell must be untouched");
        assert!(!after.has_grapheme());
    }

    /// An OSC 8 hyperlink left open across an alt-screen switch must be
    /// re-interned into the alt grid's table: extras ids are
    /// table-local, and the seeded cursor template would otherwise
    /// stamp a foreign id onto every alt-screen cell.
    fn term_2027(cols: usize, rows: usize) -> Crosswords<VoidListener> {
        use crate::ansi::mode::PrivateMode;
        use crate::performer::handler::Handler;
        let mut cw = new_term(cols, rows);
        cw.set_private_mode(PrivateMode::new(2027));
        cw
    }

    fn extras_of(cw: &Crosswords<VoidListener>, line: i32, col: usize) -> Vec<char> {
        cw.grid.marks_at(Pos::new(Line(line), Column(col))).to_vec()
    }

    /// ZWJ emoji occupy one two-cell slot under mode 2027 (GB11),
    /// and shatter into per-emoji cells without it.
    #[test]
    fn mode_2027_zwj_emoji_is_one_cluster() {
        use crate::performer::handler::Handler;
        let farmer = ['\u{1F9D1}', '\u{200D}', '\u{1F33E}'];

        let mut cw = term_2027(10, 2);
        for c in farmer {
            cw.input(c);
        }
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), '\u{1F9D1}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Spacer);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{200D}', '\u{1F33E}']);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));

        // Legacy (consumer opt-out): the trailing emoji starts its
        // own pair.
        let mut cw = new_term(10, 2);
        cw.set_grapheme_clustering(false);
        for c in farmer {
            cw.input(c);
        }
        assert_eq!(cw.grid[Line(0)][Column(2)].c(), '\u{1F33E}');
        assert_eq!(cw.grid.cursor.pos.col, Column(4));
    }

    /// Regional indicators pair up (GB12/13): two RIs form one wide
    /// cluster, the third starts a new cell.
    #[test]
    fn mode_2027_regional_indicators_pair() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        let ri = ['\u{1F1E7}', '\u{1F1F7}', '\u{1F1E6}'];
        for c in ri {
            cw.input(c);
        }
        // First pair: one wide cluster.
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{1F1F7}']);
        // Third RI: fresh narrow cell (parity even at the boundary).
        assert_eq!(cw.grid[Line(0)][Column(2)].c(), '\u{1F1E6}');
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::Narrow);
    }

    /// With autowrap off, a codepoint that would widen the last column's
    /// cell is dropped: there's no room for it to grow, nor a next row to
    /// move to. Elsewhere, or with autowrap on, it still widens.
    #[test]
    fn mode_2027_no_room_to_widen_drops_the_codepoint() {
        use crate::performer::handler::Handler;
        for (base, joins) in [('\u{2764}', '\u{FE0F}'), ('\u{1F1FA}', '\u{1F1F8}')] {
            let mut cw = term_2027(4, 2);
            cw.mode.remove(Mode::LINE_WRAP);
            for c in ['a', 'b', 'c', base, joins] {
                cw.input(c);
            }
            let cell = cw.grid[Line(0)][Column(3)];
            assert_eq!((cell.c(), cell.wide()), (base, Wide::Narrow), "{base}");
            assert!(extras_of(&cw, 0, 3).is_empty(), "{base}");
            assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\0', "{base}");

            // Not in the last column: it widens.
            let mut cw = term_2027(4, 2);
            cw.mode.remove(Mode::LINE_WRAP);
            for c in ['a', base, joins] {
                cw.input(c);
            }
            assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Wide, "{base}");
            assert_eq!(extras_of(&cw, 0, 1), [joins], "{base}");

            // With autowrap on: it moves to the next row, wide.
            let mut cw = term_2027(4, 2);
            for c in ['a', 'b', 'c', base, joins] {
                cw.input(c);
            }
            assert_eq!(cw.grid[Line(1)][Column(0)].c(), base, "{base}");
            assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Wide, "{base}");
            assert_eq!(extras_of(&cw, 1, 0), [joins], "{base}");
        }
    }

    /// CBT moves to the tab stop before the cursor, or the first column
    /// when there's none, and drops a pending wrap.
    #[test]
    fn backward_tab_drops_a_pending_wrap() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 2);
        for c in "abcdefghij".chars() {
            cw.input(c);
        }
        assert!(cw.grid.cursor.should_wrap);
        cw.move_backward_tabs(1);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(8)));
        assert!(!cw.grid.cursor.should_wrap);
        cw.input('X');
        assert_eq!(cw.grid[Line(0)][Column(8)].c(), 'X');
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\0');

        // No tab stop before it: the first column.
        cw.clear_tabs(TabulationClearMode::All);
        cw.goto(Line(1), Column(5));
        cw.move_backward_tabs(1);
        assert_eq!(cw.grid.cursor.pos, Pos::new(Line(1), Column(0)));
    }

    /// Indic conjuncts join across the linker (GB9c) and the cluster
    /// goes wide the moment a second width-bearing codepoint joins.
    #[test]
    fn mode_2027_indic_conjunct_joins() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        for c in ['\u{915}', '\u{94D}', '\u{937}'] {
            cw.input(c);
        }
        assert_eq!(cw.grid[Line(0)][Column(0)].c(), '\u{915}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{94D}', '\u{937}']);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
    }

    /// A valid emoji variation sequence widens within the cluster; an
    /// invalid selector is ignored outright rather
    /// than attached like the legacy path does.
    #[test]
    fn mode_2027_variation_selectors() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        cw.input('\u{1F39F}'); // text-presentation default, narrow
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);
        cw.input('\u{FE0F}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{FE0F}']);

        let mut cw = term_2027(10, 2);
        cw.input('a');
        cw.input('\u{FE0F}'); // 'a' is no emoji base: dropped entirely
        assert_eq!(extras_of(&cw, 0, 0), Vec::<char>::new());
        assert!(!cw.grid[Line(0)][Column(0)].has_grapheme());
        assert_eq!(cw.grid.cursor.pos.col, Column(1));
    }

    /// A skin-tone modifier (width-bearing Extend) joins its emoji
    /// without growing the already-wide cluster.
    #[test]
    fn mode_2027_skin_tone_joins() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        cw.input('\u{1F44B}');
        cw.input('\u{1F3FB}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{1F3FB}']);
        assert_eq!(cw.grid.cursor.pos.col, Column(2));
    }

    /// Plain combining marks behave as before: joined, still narrow.
    /// Plain text never joins anything.
    #[test]
    fn mode_2027_narrow_cases() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        cw.input('e');
        cw.input('\u{301}');
        cw.input('x');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{301}']);
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), 'x');
    }

    /// A width-bearing continuation arriving when the narrow cluster
    /// sits at the last column widens it through the wrap dance:
    /// LeadingSpacer stays behind, the cluster moves to the next row.
    #[test]
    fn mode_2027_cluster_widens_across_row_edge() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(3, 3);
        cw.input('a');
        cw.input('a');
        cw.input('\u{1F1E7}'); // narrow RI at the last column
        cw.input('\u{1F1F7}'); // pairs: cluster must go wide → wraps
        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::LeadingSpacer);
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\u{1F1E7}');
        assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 1, 0), ['\u{1F1F7}']);
    }

    /// The bulk decode path must route through the cluster machine:
    /// a ZWJ sequence arriving as one codepoint batch clusters the
    /// same as scalar input.
    #[test]
    fn mode_2027_bulk_codepoints_cluster() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        cw.input_codepoints(&[0x1F9D1, 0x200D, 0x1F33E, 0x61]);
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{200D}', '\u{1F33E}']);
        assert_eq!(cw.grid[Line(0)][Column(2)].c(), 'a');
        assert_eq!(cw.grid.cursor.pos.col, Column(3));
    }

    /// Reflow moves a cluster atomically: the wide pair and its
    /// attached codepoints survive shrink-rewrap and grow-unwrap.
    #[test]
    fn mode_2027_cluster_survives_reflow() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(6, 3);
        cw.input('a');
        cw.input('b');
        for c in ['\u{1F9D1}', '\u{200D}', '\u{1F33E}'] {
            cw.input(c);
        }

        // Shrink: the cluster no longer fits after "ab" and rewraps.
        cw.resize(CrosswordsSize::new(3, 3));
        let mut found = None;
        for line in cw.grid.topmost_line().0..3 {
            for col in 0..3 {
                let cell = cw.grid[Line(line)][Column(col)];
                if cell.c() == '\u{1F9D1}' {
                    found = Some((line, col));
                }
            }
        }
        let (line, col) = found.expect("cluster base survives shrink");
        assert_eq!(cw.grid[Line(line)][Column(col)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, line, col), ['\u{200D}', '\u{1F33E}']);

        // Grow back: still one intact cluster.
        cw.resize(CrosswordsSize::new(6, 3));
        let mut found = None;
        for line in cw.grid.topmost_line().0..3 {
            for col in 0..6 {
                let cell = cw.grid[Line(line)][Column(col)];
                if cell.c() == '\u{1F9D1}' {
                    found = Some((line, col));
                }
            }
        }
        let (line, col) = found.expect("cluster base survives grow");
        assert_eq!(cw.grid[Line(line)][Column(col)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, line, col), ['\u{200D}', '\u{1F33E}']);

        // The moved cells' rows must keep the extras hint, or reclaim
        // would sweep the live slot out from under them.
        cw.grid.reclaim_extras();
        assert_eq!(extras_of(&cw, line, col), ['\u{200D}', '\u{1F33E}']);
    }

    /// Copy/serialize emits the full cluster text, and replaying that
    /// text into a fresh mode-2027 terminal reproduces the same cells.
    #[test]
    fn mode_2027_cluster_round_trips_through_text() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(10, 2);
        cw.input('a');
        for c in ['\u{1F9D1}', '\u{200D}', '\u{1F33E}'] {
            cw.input(c);
        }
        cw.input('b');

        let text = cw
            .bounds_to_string(Pos::new(Line(0), Column(0)), Pos::new(Line(0), Column(4)));
        assert_eq!(text, "a\u{1F9D1}\u{200D}\u{1F33E}b");

        let mut replay = term_2027(10, 2);
        for c in text.chars() {
            replay.input(c);
        }
        assert_eq!(replay.grid[Line(0)][Column(1)].wide(), Wide::Wide);
        assert_eq!(extras_of(&replay, 0, 1), ['\u{200D}', '\u{1F33E}']);
        assert_eq!(replay.grid[Line(0)][Column(3)].c(), 'b');
    }

    #[test]
    fn hyperlink_crosses_alt_screen_into_the_alt_table() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 3);
        let link = Hyperlink::new(None::<&str>, "https://alt.example");
        cw.set_hyperlink(Some(link.clone()));
        cw.swap_alt();
        cw.input('x');
        assert_eq!(cw.cell_hyperlink(Line(0), Column(0)), Some(link));
        cw.swap_alt();
    }

    fn partial_damage_lines(cw: &mut Crosswords<VoidListener>) -> Vec<usize> {
        match cw.damage() {
            TermDamage::Full => panic!("expected partial damage"),
            TermDamage::Partial(iter) => {
                let mut lines: Vec<usize> = iter.map(|d| d.line).collect();
                lines.sort_unstable();
                lines
            }
        }
    }

    /// A combining mark arriving in its own damage window (its base was
    /// painted and the damage consumed) must damage the base's row: the
    /// attach mutates a painted cell. This is the mechanism behind the
    /// 0.5.20 "stale glyphs until you scroll" report.
    #[test]
    fn cluster_attach_records_damage() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(8, 3);
        cw.input('e');
        cw.reset_damage(); // renderer consumed the frame with the base

        cw.input('\u{0301}');
        assert_eq!(extras_of(&cw, 0, 0), ['\u{0301}']);
        assert_eq!(partial_damage_lines(&mut cw), [0]);
    }

    /// Same contract on the legacy wcwidth path (clustering opted out):
    /// the zero-width attach predates mode 2027 and had the same gap.
    #[test]
    fn legacy_zero_width_attach_records_damage() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(8, 3);
        cw.set_grapheme_clustering(false);
        cw.input('e');
        cw.reset_damage();

        cw.input('\u{0301}');
        assert_eq!(extras_of(&cw, 0, 0), ['\u{0301}']);
        assert_eq!(partial_damage_lines(&mut cw), [0]);
    }

    /// A VS16 that widens the cluster damages the row through both the
    /// widen and the attach; the selector must also land in the extras.
    #[test]
    fn vs16_widen_records_damage() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(8, 3);
        cw.input('\u{2764}'); // text-default heart, narrow
        cw.reset_damage();

        cw.input('\u{FE0F}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{FE0F}']);
        assert!(partial_damage_lines(&mut cw).contains(&0));
    }

    /// Damage soundness: every row whose visible content changed since
    /// the last reset must be covered by the damage the terminal
    /// reports. Feeds randomized VT streams (clusters, wide chars,
    /// erases, scrolls, alt screen) and diffs full row snapshots. Bare
    /// continuation codepoints are separate chunks deliberately: an
    /// attach that lands in its own damage window is exactly the
    /// "stale glyphs until you scroll" class of bug.
    #[test]
    fn damage_covers_every_content_change() {
        use crate::performer::handler::Processor;

        const COLS: usize = 40;
        const ROWS: usize = 12;

        fn row_snapshot(
            cw: &Crosswords<VoidListener>,
        ) -> Vec<Vec<(char, u8, Vec<char>)>> {
            (0..ROWS)
                .map(|r| {
                    (0..COLS)
                        .map(|c| {
                            let sq = cw.grid[Line(r as i32)][Column(c)];
                            let zw = cw
                                .grid
                                .marks_at(Pos::new(Line(r as i32), Column(c)))
                                .to_vec();
                            (sq.c(), sq.wide() as u8, zw)
                        })
                        .collect()
                })
                .collect()
        }

        fn damaged_rows(cw: &mut Crosswords<VoidListener>) -> Vec<bool> {
            match cw.damage() {
                TermDamage::Full => vec![true; ROWS],
                TermDamage::Partial(iter) => {
                    let mut out = vec![false; ROWS];
                    for d in iter {
                        if d.line < ROWS {
                            out[d.line] = true;
                        }
                    }
                    out
                }
            }
        }

        // Deterministic LCG so failures reproduce.
        let mut state: u64 = 0x2027_5EED;
        let mut rng = move |n: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((state >> 33) as usize) % n
        };

        let chunks: &[&[u8]] = &[
            b"hello world 12345",
            b"\x1b[H",
            b"\x1b[3;7H5",
            b"\r\n",
            "你好世界".as_bytes(),
            "🧑\u{200D}🌾".as_bytes(),
            "e\u{301}".as_bytes(),
            "❤\u{FE0F}".as_bytes(),
            "👍🏻x".as_bytes(),
            // Bare continuations: attach to whatever the previous step
            // left at the cursor, inside a fresh damage window.
            "\u{301}".as_bytes(),
            "\u{200D}🌾".as_bytes(),
            "\u{FE0F}".as_bytes(),
            "🏻".as_bytes(),
            b"\x1b[K",
            b"\x1b[2K",
            b"\x1b[J",
            b"\x1b[2J",
            b"\x1b[4X",
            b"\x1b[3@",
            b"\x1b[2P",
            b"\x1b[2L",
            b"\x1b[2M",
            b"\x1b[3;9r\x1b[2S",
            b"\x1b[2T\x1b[r",
            b"\x1b[?1049h",
            b"\x1b[?1049l",
            b"\x1b[3b",
            b"\x1b[10;20Hmid",
        ];

        let mut cw: Crosswords<VoidListener> = Crosswords::new(
            CrosswordsSize::new(COLS, ROWS),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            50,
        );
        let mut parser = Processor::default();
        cw.reset_damage();
        let mut prev = row_snapshot(&cw);

        for step in 0..800 {
            for _ in 0..(1 + rng(3)) {
                let chunk = chunks[rng(chunks.len())];
                parser.advance(&mut cw, chunk);
            }
            let damaged = damaged_rows(&mut cw);
            cw.reset_damage();
            let now = row_snapshot(&cw);
            for r in 0..ROWS {
                if now[r] != prev[r] {
                    assert!(
                        damaged[r],
                        "step {step}: row {r} content changed without damage"
                    );
                }
            }
            prev = now;
        }
    }

    fn snapshot_matches_fresh(
        cw: &mut Crosswords<VoidListener>,
        rows: &mut Vec<Row<Square>>,
    ) -> Option<crate::event::ScrollDamage> {
        use crate::event::TerminalDamage;
        let damage = cw.peek_damage_event().unwrap_or(TerminalDamage::Noop);
        cw.reset_damage();
        let mut styles = vec![Vec::new(); rows.len()];
        let rotation =
            cw.snapshot_visible(&damage, rows, &mut styles, &mut Default::default());
        let mut fresh = Vec::new();
        cw.snapshot_visible(
            &TerminalDamage::Full,
            &mut fresh,
            &mut Vec::new(),
            &mut Default::default(),
        );
        for (y, (kept, fresh)) in rows.iter().zip(&fresh).enumerate() {
            assert_eq!(kept.inner, fresh.inner, "row {y}");
        }
        rows.iter_mut().for_each(|row| row.set_dirty(false));
        rotation
    }

    fn scrolled_back_term() -> Crosswords<VoidListener> {
        use crate::crosswords::grid::Scroll;
        use crate::performer::handler::Handler;
        // Small scrollback cap so the tests can sit at the boundary.
        let mut cw = Crosswords::new(
            CrosswordsSize::new(10, 6),
            CursorShape::Block,
            VoidListener {},
            crate::event::WindowId::from(0),
            0,
            40,
        );
        // Overfill scrollback so history sits at its cap.
        for i in 0..300 {
            cw.input((b'a' + (i % 26) as u8) as char);
            cw.index();
            cw.carriage_return();
        }
        cw.scroll_display(Scroll::Top);
        assert!(cw.display_offset() > 0);
        cw.reset_damage();
        cw
    }

    /// A sub-region scroll (IL/DL, scroll region not starting at the
    /// top) adds nothing to history, so it must not move a viewport
    /// pinned into scrollback. The drifted offset made
    /// `compute_index` resolve visible lines to wrong storage slots:
    /// arbitrary rows painted at arbitrary positions.
    #[test]
    fn sub_region_scroll_keeps_display_offset() {
        use crate::performer::handler::Handler;
        let mut cw = scrolled_back_term();
        let offset = cw.display_offset();

        // DL and IL at a mid-screen cursor line.
        cw.grid.cursor.pos = Pos::new(Line(2), Column(0));
        cw.delete_lines(2);
        assert_eq!(cw.display_offset(), offset, "DL moved the offset");
        cw.insert_blank_lines(2);
        assert_eq!(cw.display_offset(), offset, "IL moved the offset");
        assert!(
            cw.display_offset() <= cw.history_size(),
            "offset past available history"
        );
    }

    /// A top-anchored region scroll grows history; a viewport pinned
    /// in scrollback absorbs it (same absolute rows stay visible), so
    /// only the region lines are damaged, not the whole screen.
    #[test]
    fn pinned_viewport_absorbs_history_scroll() {
        use crate::event::{ScrollDamage, TerminalDamage};
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 6);
        for i in 0..20 {
            cw.input((b'a' + i as u8) as char);
            cw.index();
            cw.carriage_return();
        }
        cw.scroll_display(crate::crosswords::grid::Scroll::Delta(5));
        assert_eq!(cw.display_offset(), 5);
        let mut rows = Vec::new();
        snapshot_matches_fresh(&mut cw, &mut rows);

        // Region 0..5 with a fixed bottom line: rows rotate into
        // history and offset grows in lockstep while under the cap, so
        // the same rows stay on screen: a rotation by zero, no row to
        // copy.
        cw.set_scrolling_region(1, Some(5));
        cw.grid.cursor.pos = Pos::new(Line(4), Column(0));
        cw.index();
        assert_eq!(cw.display_offset(), 6, "pin did not absorb the scroll");
        assert!(cw.display_offset() <= cw.history_size());
        let still = ScrollDamage {
            start: 0,
            end: 6,
            delta: 0,
        };
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Scroll(still)));
        assert_eq!(snapshot_matches_fresh(&mut cw, &mut rows), Some(still));
    }

    /// At the history cap the pinned offset clamps and the whole
    /// scrolled-back view slides one row: the snapshot rotates every
    /// visible row by one and copies the row that came in below. With
    /// the fixed row below the region on screen, the rows above it slid
    /// while it stayed, which is full damage.
    #[test]
    fn pinned_viewport_slide_at_cap_rotates_the_view() {
        use crate::event::{ScrollDamage, TerminalDamage};
        use crate::performer::handler::Handler;
        let mut cw = scrolled_back_term();
        let cap = cw.history_size();
        assert_eq!(cw.display_offset(), cap, "expected offset pinned at cap");
        let mut rows = Vec::new();
        cw.mark_fully_damaged();
        snapshot_matches_fresh(&mut cw, &mut rows);

        cw.set_scrolling_region(1, Some(5));
        cw.grid.cursor.pos = Pos::new(Line(4), Column(0));
        cw.index();
        assert_eq!(cw.history_size(), cap, "history can no longer grow");
        assert_eq!(cw.display_offset(), cap, "offset must clamp at the cap");
        let slid = ScrollDamage {
            start: 0,
            end: 6,
            delta: 1,
        };
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Scroll(slid)));
        assert_eq!(snapshot_matches_fresh(&mut cw, &mut rows), Some(slid));
        assert_eq!(rows.iter().filter(|row| row.dirty()).count(), 0);

        cw.scroll_display(crate::crosswords::grid::Scroll::Bottom);
        cw.scroll_display(crate::crosswords::grid::Scroll::Delta(2));
        snapshot_matches_fresh(&mut cw, &mut rows);
        cw.set_scrolling_region(1, Some(3));
        cw.grid.cursor.pos = Pos::new(Line(2), Column(0));
        cw.index();
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Full));
        snapshot_matches_fresh(&mut cw, &mut rows);
    }

    /// Growing the viewport pulls rows from history; the offset must
    /// track the rows actually pulled and never exceed what remains.
    #[test]
    fn resize_clamps_pinned_display_offset() {
        let mut cw = scrolled_back_term();
        cw.resize(CrosswordsSize::new(10, 9));
        assert!(
            cw.display_offset() <= cw.history_size(),
            "grow_lines left offset {} past history {}",
            cw.display_offset(),
            cw.history_size()
        );
        cw.resize(CrosswordsSize::new(10, 4));
        assert!(cw.display_offset() <= cw.history_size());
        cw.resize(CrosswordsSize::new(7, 8));
        assert!(cw.display_offset() <= cw.history_size());
    }

    /// Consuming a frame records the cursor position it carried:
    /// without that, every subsequent peek reports the move again and
    /// each PTY drain fires a redraw event forever.
    #[test]
    fn reset_damage_quiesces_cursor_events() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 4);
        cw.reset_damage();
        assert!(cw.peek_damage_event().is_none());

        cw.input('x');
        assert!(cw.peek_damage_event().is_some());
        cw.reset_damage();
        assert!(
            cw.peek_damage_event().is_none(),
            "consumed frame keeps re-reporting the cursor"
        );
    }

    /// Mode 2027: a zero-width codepoint with no base to join (orphan
    /// at column 0) is dropped, never legacy-attached: the mode just
    /// computed a boundary and wcwidth-attaching would contradict it.
    #[test]
    fn mode_2027_orphan_zero_width_dropped() {
        use crate::ansi::mode::PrivateMode;
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 3);
        cw.set_private_mode(PrivateMode::new(2027));
        cw.input('\u{0301}');
        let cell = cw.grid[Line(0)][Column(0)];
        assert_eq!(cell.c(), '\0');
        assert!(cell.extras_id().is_none());
        assert_eq!(cw.grid.cursor.pos.col, Column(0));
    }

    /// Mode 2027: variation-selector validity is judged against the
    /// cluster's *last* codepoint, not its base: a selector modifies
    /// the character immediately before it. U+261D is a valid VS16
    /// base but the
    /// skin tone that joined after it is not, so the trailing VS16 is
    /// ignored outright.
    #[test]
    fn mode_2027_vs_validated_against_last_codepoint() {
        use crate::ansi::mode::PrivateMode;
        use crate::performer::handler::Handler;
        let mut cw = new_term(8, 3);
        cw.set_private_mode(PrivateMode::new(2027));
        cw.input('\u{261D}'); // ☝ narrow, valid VS16 base
        cw.input('\u{1F3FB}'); // skin tone: Extend, width 2 → cluster goes wide
        let col_after_modifier = cw.grid.cursor.pos.col;
        cw.input('\u{FE0F}'); // last cp is the skin tone → invalid → ignored

        let cell = cw.grid[Line(0)][Column(0)];
        assert_eq!(cell.c(), '\u{261D}');
        assert_eq!(cell.wide(), Wide::Wide);
        assert_eq!(
            cw.grid.marks_at(Pos::new(Line(0), Column(0))),
            &['\u{1F3FB}']
        );
        assert_eq!(cw.grid.cursor.pos.col, col_after_modifier);
    }

    /// DEC private mode 2027 (grapheme cluster processing): set,
    /// reset, DECRQM visibility, RIS, and cross-screen sharing. The
    /// mode is plumbing-complete here; segmentation behavior arrives
    /// with the cluster input path.
    #[test]
    fn mode_2027_plumbing() {
        use crate::ansi::mode::{NamedPrivateMode, PrivateMode};
        use crate::performer::handler::Handler;
        let mut cw = new_term(6, 3);

        // Default: set (the consumer knob below configures it).
        assert!(cw.mode().contains(Mode::GRAPHEME_CLUSTER));

        // DECRST / DECSET round-trip: the program wins at runtime.
        cw.unset_private_mode(PrivateMode::new(2027));
        assert!(!cw.mode().contains(Mode::GRAPHEME_CLUSTER));
        cw.set_private_mode(PrivateMode::new(2027));
        assert!(cw.mode().contains(Mode::GRAPHEME_CLUSTER));

        // 2027 resolves to the named mode, not Unknown.
        assert!(matches!(
            PrivateMode::new(2027),
            PrivateMode::Named(NamedPrivateMode::GraphemeCluster)
        ));

        // Shared across screens: the mode lives on the terminal.
        cw.set_private_mode(PrivateMode::new(2027));
        cw.swap_alt();
        assert!(cw.mode().contains(Mode::GRAPHEME_CLUSTER));
        cw.swap_alt();

        // RIS restores the configured default: on out of the box,
        // whatever a program had DECRST'd...
        cw.unset_private_mode(PrivateMode::new(2027));
        cw.reset_state();
        assert!(cw.mode().contains(Mode::GRAPHEME_CLUSTER));

        // ...and off for a consumer that opted out, surviving both a
        // program's DECSET and the RIS after it.
        cw.set_grapheme_clustering(false);
        assert!(!cw.mode().contains(Mode::GRAPHEME_CLUSTER));
        cw.set_private_mode(PrivateMode::new(2027));
        assert!(cw.mode().contains(Mode::GRAPHEME_CLUSTER));
        cw.reset_state();
        assert!(!cw.mode().contains(Mode::GRAPHEME_CLUSTER));
    }

    /// Identical extras content interns into one slot: the u16 id
    /// space stops being a per-occurrence budget.
    #[test]
    fn extras_intern_by_content() {
        let mut cw = new_term(10, 2);
        let extras = |glyph| crate::crosswords::square::Extras {
            glyph: Some(glyph),
            ..Default::default()
        };
        let a = cw.grid.alloc_extras(extras(1));
        let b = cw.grid.alloc_extras(extras(1));
        assert_eq!(a, b);
        let c = cw.grid.alloc_extras(extras(2));
        assert_ne!(a, c);
    }

    /// Combining marks are stored per cell on the row and take no
    /// extras slot.
    #[test]
    fn combining_marks_live_on_the_row() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 2);
        for c in ['e', '\u{301}', 'e', '\u{301}', 'e', '\u{302}'] {
            cw.input(c);
        }
        for (col, mark) in [(0, '\u{301}'), (1, '\u{301}'), (2, '\u{302}')] {
            let pos = Pos::new(Line(0), Column(col));
            assert_eq!(cw.grid.marks_at(pos), &[mark]);
            assert!(cw.grid[pos].extras_id().is_none());
        }
    }

    /// A run of combining marks on one base stops growing the cell at
    /// the cap: the extra marks are consumed, not printed as cells, and
    /// neither time nor the extras table grows with the run length.
    #[test]
    fn combining_marks_per_cell_are_capped() {
        let mut cw = new_term(10, 2);
        cw.input('e');
        for _ in 0..4096 {
            cw.input('\u{301}');
        }
        let marks = cw.grid.marks_at(Pos::new(Line(0), Column(0))).len();
        assert_eq!(marks, 64);
        // Nothing spilled into the next cell and the cursor stayed put.
        assert_eq!(cw.grid.cursor.pos.col, Column(1));
        assert_eq!(cw.grid[Line(0)][Column(1)].c(), '\0');
        // Marks live on the row, not in the extras table.
        assert!(cw.grid[Line(0)][Column(0)].extras_id().is_none());
    }

    /// A width-bearing continuation that the capped cell drops must not
    /// widen the cell either (mode 2027).
    #[test]
    fn capped_cell_is_not_widened_by_dropped_modifier() {
        let mut cw = new_term(10, 2);
        cw.mode.insert(Mode::GRAPHEME_CLUSTER);
        cw.input('e');
        for _ in 0..64 {
            cw.input('\u{301}');
        }
        cw.input('\u{1F3FB}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);
        assert_eq!(cw.grid.cursor.pos.col, Column(1));
        assert_eq!(cw.grid.marks_at(Pos::new(Line(0), Column(0))).len(), 64);
    }

    /// A combining mark typed inside an OSC 8 hyperlink must attach to
    /// its own cell only. The old in-place mutation edited the shared
    /// template slot, leaking the mark into every cell of the span —
    /// and the marked cell must keep the hyperlink.
    #[test]
    fn combining_mark_inside_hyperlink_stays_on_one_cell() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 2);
        let link = Hyperlink::new(None::<&str>, "https://example.com");
        cw.set_hyperlink(Some(link.clone()));
        cw.input('a');
        cw.input('\u{301}');
        cw.input('b');
        cw.set_hyperlink(None);

        // The marked cell carries mark + hyperlink.
        let a_id = cw.grid[Line(0)][Column(0)].extras_id().unwrap();
        let a = cw.grid.extras_table.get(a_id).unwrap();
        assert_eq!(cw.grid.marks_at(Pos::new(Line(0), Column(0))), &['\u{301}']);
        assert_eq!(a.hyperlink.as_ref(), Some(&link));

        // Its neighbor keeps the hyperlink and no mark.
        let b_id = cw.grid[Line(0)][Column(1)].extras_id().unwrap();
        let b = cw.grid.extras_table.get(b_id).unwrap();
        assert!(cw.grid.marks_at(Pos::new(Line(0), Column(1))).is_empty());
        assert_eq!(b.hyperlink.as_ref(), Some(&link));
    }

    /// The interning lookup must be purged when slots are swept, or a
    /// re-alloc of old content would return a dead slot id.
    #[test]
    fn reclaim_purges_interning_lookup() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 2);
        let content = crate::crosswords::square::Extras {
            glyph: Some(7),
            ..Default::default()
        };
        let id = cw.grid.alloc_extras(content.clone());
        cw.input('e');
        cw.grid[Line(0)][Column(0)].set_extras_id(Some(id));
        cw.grid.header_mut(Line(0)).set_has_extras(true);
        // Drop the only reference and sweep.
        cw.clear_screen(ClearMode::All);
        cw.grid.reclaim_extras();
        // Re-alloc of the same content must yield a live slot.
        let id = cw.grid.alloc_extras(content.clone());
        assert_ne!(id, 0);
        assert_eq!(cw.grid.extras_table.get(id), Some(&content));
    }

    /// A width-bearing continuation joining a cluster whose base sits
    /// at the last column widens through the row edge: the base moves
    /// to the next row as a wide pair and its earlier extras move with
    /// it.
    #[test]
    fn cluster_widen_at_last_column_preserves_base_extras() {
        use crate::performer::handler::Handler;
        let mut cw = term_2027(3, 3);
        cw.input('a');
        cw.input('a');
        cw.input('\u{261D}'); // narrow index-up at the last column
        cw.input('\u{0301}'); // combining mark joins the cluster
        assert_eq!(extras_of(&cw, 0, 2), ['\u{0301}']);

        cw.input('\u{1F3FB}'); // skin tone: width-bearing joiner, widens

        assert_eq!(cw.grid[Line(0)][Column(2)].wide(), Wide::LeadingSpacer);
        assert_eq!(cw.grid[Line(1)][Column(0)].c(), '\u{261D}');
        assert_eq!(cw.grid[Line(1)][Column(0)].wide(), Wide::Wide);
        assert_eq!(
            extras_of(&cw, 1, 0),
            ['\u{0301}', '\u{1F3FB}'],
            "extras must ride the wrap with their base"
        );
        assert_eq!(cw.grid[Line(1)][Column(1)].wide(), Wide::Spacer);
    }

    /// The measurement API must agree with what printing lays out:
    /// for a cluster printed into a fresh cell under mode 2027,
    /// `cluster_width` predicts both the codepoint count the cell
    /// absorbs (base plus extras) and its final cell width. Embedders
    /// rely on this to size cells without replaying the input path.
    #[test]
    fn cluster_width_matches_printed_layout() {
        use crate::grapheme_lut::cluster_width;
        use crate::performer::handler::Handler;
        let corpus: &[&[u32]] = &[
            &[0x61],                     // plain narrow
            &[0x4E00],                   // plain wide
            &[0x65, 0x301],              // combining mark
            &[0x2764, 0xFE0F],           // VS16 widens
            &[0x231A, 0xFE0E],           // VS15 narrows
            &[0x31, 0xFE0F, 0x20E3],     // keycap
            &[0x1F468, 0x200D, 0x1F33E], // ZWJ farmer
            &[0x1F44D, 0x1F3FB],         // skin tone
            &[0x1F1E7, 0x1F1F7],         // flag pair
            &[0x1F39F, 0xFE0F],          // text-default emoji + VS16
        ];
        for cps in corpus {
            let mut cw = term_2027(10, 3);
            for &cp in *cps {
                cw.input(char::from_u32(cp).unwrap());
            }
            let (len, width) = cluster_width(cps);
            assert_eq!(len, cps.len(), "one whole cluster: {cps:04X?}");
            assert_eq!(
                1 + extras_of(&cw, 0, 0).len(),
                len,
                "printed codepoint count: {cps:04X?}"
            );
            let printed = match cw.grid[Line(0)][Column(0)].wide() {
                Wide::Wide => 2,
                _ => 1,
            };
            assert_eq!(width, printed, "printed cell width: {cps:04X?}");
        }
    }

    /// Randomized version of the above: for arbitrary sequences over
    /// an alphabet of joiners, selectors, modifiers and bases, print
    /// exactly the codepoints `cluster_width` claims form the first
    /// cluster and demand the grid agrees on both the cell width and
    /// the cursor advance. Catches width-rule divergence the curated
    /// corpus misses (selectors after joiners, stacked modifiers).
    #[test]
    fn cluster_width_matches_printed_layout_randomized() {
        use crate::grapheme_lut::cluster_width;
        use crate::performer::handler::Handler;
        let alphabet: &[u32] = &[
            0x61, 0x31, 0x4E00, 0x301, 0x200D, 0xFE0F, 0xFE0E, 0x20E3, 0x1F468, 0x1F469,
            0x1F33E, 0x1F3FB, 0x1F1E7, 0x1F1F7, 0x2764, 0x231A, 0x1F39F, 0x2620, 0x1F3F4,
        ];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |bound: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % bound
        };
        for _ in 0..2000 {
            let cps: Vec<u32> = (0..1 + next(7))
                .map(|_| alphabet[next(alphabet.len())])
                .collect();
            // A cluster only owns a cell when its base takes one.
            if crate::codepoint_width::codepoint_width(cps[0]).unwrap_or(0) == 0 {
                continue;
            }
            let (len, width) = cluster_width(&cps);
            let mut cw = term_2027(20, 4);
            for &cp in &cps[..len] {
                cw.input(char::from_u32(cp).unwrap());
            }
            let printed = match cw.grid[Line(0)][Column(0)].wide() {
                Wide::Wide => 2,
                _ => 1,
            };
            assert_eq!(width, printed, "cell width for {cps:04X?}");
            assert_eq!(
                cw.grid.cursor.pos.col.0, width as usize,
                "cursor advance for {cps:04X?}"
            );
        }
    }

    /// Legacy widths: a selector after a non-emoji base is presentation
    /// noise and is dropped rather than attached, so copy/serialize and
    /// the extras table never carry it.
    #[test]
    fn legacy_variation_selector_dropped_off_emoji_base() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        cw.set_grapheme_clustering(false);

        cw.input('a');
        cw.input('\u{FE0F}');
        assert!(cw.grid[Line(0)][Column(0)].extras_id().is_none());
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);

        // Ordinary combining marks still attach to anything.
        cw.input('\u{0301}');
        assert_eq!(extras_of(&cw, 0, 0), ['\u{0301}']);
    }

    /// Legacy widths (clustering opted out): variation selectors attach
    /// as combining data and never change the base cell's width, pure
    /// wcwidth semantics. A width the application cannot predict
    /// desyncs every wcwidth-based redraw (tmux most of all).
    #[test]
    fn legacy_variation_selectors_never_change_width() {
        use crate::performer::handler::Handler;
        let mut cw = new_term(10, 3);
        cw.set_grapheme_clustering(false);

        // Text-default emoji + VS16: stays narrow, selector attached.
        cw.input('\u{1F39F}');
        cw.input('\u{FE0F}');
        assert_eq!(cw.grid[Line(0)][Column(0)].wide(), Wide::Narrow);
        assert_eq!(extras_of(&cw, 0, 0), ['\u{FE0F}']);
        assert_eq!(cw.grid.cursor.pos.col, Column(1));

        // Emoji-default wide char + VS15: stays wide, selector attached.
        cw.input('\u{231A}');
        cw.input('\u{FE0E}');
        assert_eq!(cw.grid[Line(0)][Column(1)].wide(), Wide::Wide);
        assert_eq!(extras_of(&cw, 0, 1), ['\u{FE0E}']);
        assert_eq!(cw.grid.cursor.pos.col, Column(3));
    }

    #[test]
    fn vs16_then_following_char_does_not_overlap() {
        use crate::performer::handler::Handler;
        // Reproduces the original vim-split-misalignment scenario: after
        // widening the text-presentation emoji, the next character must
        // land *past* the spacer, not on top of it.
        let mut cw = new_term(10, 3);
        cw.input('"');
        cw.input('\u{1F39F}');
        cw.input('\u{FE0F}');
        cw.input('"');

        let row = Line(0);
        assert_eq!(cw.grid[row][Column(0)].c(), '"');
        assert_eq!(cw.grid[row][Column(1)].c(), '\u{1F39F}');
        assert_eq!(cw.grid[row][Column(1)].wide(), Wide::Wide);
        assert_eq!(cw.grid[row][Column(2)].wide(), Wide::Spacer);
        assert_eq!(cw.grid[row][Column(3)].c(), '"');
        assert_eq!(cw.grid.cursor.pos.col, Column(4));
    }

    /// End-to-end: feed rio the exact byte sequence `kitten icat
    /// --unicode-placeholder` emits and verify the grid ends up with the
    /// expected U+10EEEE cells, fg colors, and diacritics. Reproduces
    /// the wire protocol from kitty's `kittens/icat/transmit.go:221`
    /// (`write_unicode_placeholder`) — `\e[38:2:R:G:Bm` foreground +
    /// per-cell `<U+10EEEE><row diac><col diac><high diac>` payload.
    #[test]
    fn icat_unicode_placeholder_wire_sequence_lands_in_grid() {
        use crate::ansi::kitty_virtual::{DIACRITICS, PLACEHOLDER};

        let size = CrosswordsSize::new(40, 20);
        let columns = size.columns;
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = crate::performer::handler::Processor::default();

        // 32-bit image_id with high byte non-zero (matches icat's
        // rejection-sample loop in `transmit.go:280-288`).
        let image_id: u32 = 0x0201_0203;
        let high = (image_id >> 24) & 0xFF;
        let r = (image_id >> 16) & 0xFF;
        let g = (image_id >> 8) & 0xFF;
        let b = image_id & 0xFF;

        // 1) Transmit a 1×1 RGBA pixel under the chosen image_id (we
        // don't care about the pixel data — we just need an entry in
        // `kitty_images` so the renderer's existence check passes).
        // base64("\xFF\x00\x00\xFF") = "/wAA/w==".
        let xmit = format!("\x1b_Gf=32,a=t,i={image_id},s=1,v=1;/wAA/w==\x1b\\");
        processor.advance(&mut cw, xmit.as_bytes());

        // 2) Register the virtual placement: 4 cols × 2 rows.
        let cols = 4u32;
        let rows = 2u32;
        let place = format!("\x1b_Ga=p,U=1,i={image_id},c={cols},r={rows},q=2\x1b\\");
        processor.advance(&mut cw, place.as_bytes());

        // 3) Emit the placeholder cells themselves (what icat writes
        // after the placement APC). Set fg via colon-separated SGR,
        // write `<U+10EEEE><row><col><high>` per cell.
        let id_high_diac = DIACRITICS[high as usize];
        let mut cells = format!("\x1b[38:2:{r}:{g}:{b}m");
        for (row, &row_diac) in DIACRITICS.iter().enumerate().take(rows as usize) {
            for &col_diac in DIACRITICS.iter().take(cols as usize) {
                cells.push(PLACEHOLDER);
                cells.push(row_diac);
                cells.push(col_diac);
                cells.push(id_high_diac);
            }
            if row < rows as usize - 1 {
                cells.push_str("\n\r");
            }
        }
        cells.push_str("\x1b[39m");
        processor.advance(&mut cw, cells.as_bytes());

        // Metadata stored.
        let vp = cw
            .graphics
            .kitty_virtual_placements
            .get(&(image_id, 0))
            .expect("virtual placement registered");
        assert_eq!(vp.columns, cols);
        assert_eq!(vp.rows, rows);

        // Image transmitted.
        assert!(
            cw.graphics.get_kitty_image(image_id).is_some(),
            "image was not stored under id {image_id:#X}"
        );

        // Each cell of the placement carries U+10EEEE + the right fg
        // RGB + the right two diacritics (zerowidth). The third
        // diacritic encodes image_id_high.
        let _ = columns;
        for (row, &row_diac) in DIACRITICS.iter().enumerate().take(rows as usize) {
            for (col, &col_diac) in DIACRITICS.iter().enumerate().take(cols as usize) {
                let sq = cw.grid[Line(row as i32)][Column(col)];
                assert_eq!(
                    sq.c(),
                    PLACEHOLDER,
                    "expected U+10EEEE at ({row},{col}), got {:#X}",
                    sq.c() as u32
                );
                let style = cw.grid.style_of(&sq);
                match style.fg {
                    crate::config::colors::AnsiColor::Spec(rgb) => {
                        assert_eq!(rgb.r as u32, r);
                        assert_eq!(rgb.g as u32, g);
                        assert_eq!(rgb.b as u32, b);
                    }
                    other => panic!("expected RGB fg at ({row},{col}), got {other:?}"),
                }
                let zw = cw.grid.marks_at(Pos::new(Line(row as i32), Column(col)));
                assert_eq!(
                    zw.len(),
                    3,
                    "expected 3 diacritics at ({row},{col}), got {}",
                    zw.len()
                );
                assert_eq!(zw[0], row_diac, "row diacritic mismatch at ({row},{col})");
                assert_eq!(zw[1], col_diac, "col diacritic mismatch at ({row},{col})");
                assert_eq!(
                    zw[2], id_high_diac,
                    "high diacritic mismatch at ({row},{col})"
                );
            }
        }

        // Per-row dirty flag: rows that received placeholder cells must
        // have it set; other rows must not.
        for row in 0..(rows as i32) {
            assert!(
                cw.grid.header(Line(row)).kitty_virtual_placeholder(),
                "row {row} should have kitty_virtual_placeholder = true",
            );
        }
        // A row past the placement (no placeholder cells written there).
        let past = rows as i32;
        if past < cw.grid.screen_lines() as i32 {
            assert!(
                !cw.grid.header(Line(past)).kitty_virtual_placeholder(),
                "row {past} (no placeholders) must not have the flag set",
            );
        }
    }

    /// End-to-end: yazi's kgp driver (yazi-adapter/src/drivers/kgp.rs)
    /// transmits with `a=T,C=1,U=1` and NO `c=`/`r=` grid params, sets
    /// the fg via semicolon-form RGB, and writes 2 diacritics per
    /// placeholder cell. The placement must register and the implied
    /// grid must come from the image's pixel size, not collapse to a
    /// 1×1 cell box (the 0.4.12 yazi-preview regression from #1314).
    #[test]
    #[allow(clippy::needless_range_loop)]
    fn yazi_kgp_wire_sequence_implies_grid_from_image_size() {
        use crate::ansi::kitty_virtual::{DIACRITICS, PLACEHOLDER};

        let size = CrosswordsSize::new(40, 20);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );
        let mut processor = crate::performer::handler::Processor::default();

        // yazi: id = pid % 0xffffff → 24 bits, no high-byte diacritic.
        let image_id: u32 = 0x0A12BF;
        let r = (image_id >> 16) & 0xFF;
        let g = (image_id >> 8) & 0xFF;
        let b = image_id & 0xFF;

        // Combined transmit+display, virtual, no c=/r=. 2×2 RGBA image
        // (base64 of 16 bytes of 0xFF).
        let xmit = format!(
            "\x1b_Gq=2,a=T,C=1,U=1,f=32,s=2,v=2,i={image_id},m=0;/////////////////////w==\x1b\\"
        );
        processor.advance(&mut cw, xmit.as_bytes());

        // Placeholder grid 4 cols × 2 rows, absolute cursor moves per
        // row, semicolon-form RGB fg carrying the image id.
        let cols = 4usize;
        let rows = 2usize;
        let mut cells = format!("\x1b[38;2;{r};{g};{b}m");
        for row in 0..rows {
            cells.push_str(&format!("\x1b[{};1H", row + 1));
            for col in 0..cols {
                cells.push(PLACEHOLDER);
                cells.push(DIACRITICS[row]);
                cells.push(DIACRITICS[col]);
            }
        }
        cells.push_str("\x1b[0m");
        processor.advance(&mut cw, cells.as_bytes());

        let vp = cw
            .graphics
            .kitty_virtual_placements
            .get(&(image_id, 0))
            .expect("a=T,U=1 must register a virtual placement");
        assert_eq!((vp.columns, vp.rows), (0, 0), "c=/r= omitted on the wire");
        assert!(
            cw.graphics.get_kitty_image(image_id).is_some(),
            "image stored under id {image_id:#X}"
        );

        // Placeholder cells landed with both diacritics.
        for row in 0..rows {
            let sq = cw.grid[Line(row as i32)][Column(0)];
            assert_eq!(sq.c(), PLACEHOLDER);
            let zw = cw.grid.marks_at(Pos::new(Line(row as i32), Column(0)));
            assert_eq!(zw, &[DIACRITICS[row], DIACRITICS[0]]);
        }

        // The renderer's geometry for each row's run: with the grid
        // implied from a 2×2 px image on 1×2 px cells (2 cols × 1 row),
        // row 0 is visible and drawn 1:1. Before the fix the placement
        // box collapsed to one cell and row 1 of a taller image drew
        // nothing while row 0 squeezed the whole image.
        let run = crate::ansi::kitty_virtual::PlaceholderRun {
            image_id,
            placement_id: 0,
            row: 0,
            col: 0,
            width: cols as u32,
        };
        let geom = crate::ansi::kitty_virtual::compute_run_geometry(
            &run,
            vp.columns,
            vp.rows,
            2,
            2,
            (vp.x, vp.y, vp.width, vp.height),
            1.0,
            2.0,
            0.0,
            0.0,
            0,
            0,
        )
        .expect("implied-grid run must be drawable");
        assert_eq!(geom.width, 2.0);
        assert_eq!(geom.height, 2.0);
        assert_eq!(geom.source_rect, [0.0, 0.0, 1.0, 1.0]);
    }

    /// `place_virtual_graphic` is the handler for `_Ga=p,U=1,…\e\` — the
    /// virtual-placement registration used by `kitten icat
    /// --unicode-placeholder`. Per the kitty protocol spec the command
    /// only stores metadata; the application emits the U+10EEEE
    /// placeholder cells itself as ordinary text afterwards. This test
    /// pins that contract: previously rio also auto-wrote the cells,
    /// which raced kitty's own writes and broke the rendering.
    /// `a=d,d=i` must remove virtual (U=1) placements, while `d=a`
    /// ("all visible placements") leaves them alone as kitty does.
    #[test]
    fn delete_removes_virtual_placements() {
        use crate::ansi::kitty_graphics_protocol::{DeleteRequest, PlacementRequest};

        let size = CrosswordsSize::new(40, 20);
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        let store = |cw: &mut Crosswords<VoidListener>, id: u32| {
            cw.graphics.store_kitty_image(
                id,
                None,
                GraphicData {
                    id: rio_graphics::GraphicId::new(id as u64),
                    width: 1,
                    height: 1,
                    pixels: vec![0u8; 4],
                    color_type: rio_graphics::ColorType::Rgba,
                    is_opaque: true,
                    display_width: None,
                    display_height: None,
                    resize: None,
                    transmit_time: crate::time::Instant::now(),
                },
            );
        };
        let place = |cw: &mut Crosswords<VoidListener>, id: u32, pid: u32| {
            assert!(cw.place_graphic(PlacementRequest {
                image_id: id,
                placement_id: pid,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                columns: 2,
                rows: 1,
                z_index: 0,
                virtual_placement: true,
                unicode_placeholder: 0,
                cursor_movement: 0,
                cell_x_offset: 0,
                cell_y_offset: 0,
            }));
        };
        let delete = |action: u8, image_id: u32, placement_id: u32| DeleteRequest {
            action,
            image_id,
            image_number: 0,
            placement_id,
            x: 0,
            y: 0,
            z_index: 0,
            delete_data: false,
        };

        store(&mut cw, 1);
        store(&mut cw, 2);
        place(&mut cw, 1, 5);
        place(&mut cw, 1, 6);
        place(&mut cw, 2, 5);
        assert_eq!(cw.graphics.kitty_virtual_placements.len(), 3);

        // By id and placement: only (1, 5) goes.
        cw.delete_graphics(delete(b'i', 1, 5));
        assert_eq!(cw.graphics.kitty_virtual_placements.len(), 2);
        assert!(!cw.graphics.kitty_virtual_placements.contains_key(&(1, 5)));

        // By id: the rest of image 1 goes, image 2 stays.
        cw.delete_graphics(delete(b'i', 1, 0));
        assert_eq!(cw.graphics.kitty_virtual_placements.len(), 1);
        assert!(cw.graphics.kitty_virtual_placements.contains_key(&(2, 5)));

        // Delete all visible placements: virtual ones are not visible
        // by themselves and stay.
        cw.delete_graphics(delete(b'a', 0, 0));
        assert!(cw.graphics.kitty_virtual_placements.contains_key(&(2, 5)));
    }

    #[test]
    fn place_virtual_graphic_stores_metadata_without_writing_cells() {
        use crate::ansi::kitty_graphics_protocol::PlacementRequest;

        let size = CrosswordsSize::new(40, 20);
        let columns = size.columns;
        let screen_lines = size.screen_lines as i32;
        let window_id = crate::event::WindowId::from(0);
        let mut cw = Crosswords::new(
            size,
            CursorShape::Block,
            VoidListener {},
            window_id,
            0,
            10_000,
        );

        // Virtual placements reference a transmitted image like any
        // other `a=p`; placing an unknown id is ENOENT.
        cw.graphics.store_kitty_image(
            1234,
            None,
            GraphicData {
                id: rio_graphics::GraphicId::new(1234),
                width: 1,
                height: 1,
                pixels: vec![0u8; 4],
                color_type: rio_graphics::ColorType::Rgba,
                is_opaque: true,
                display_width: None,
                display_height: None,
                resize: None,
                transmit_time: crate::time::Instant::now(),
            },
        );

        let cursor_before = cw.grid.cursor.pos;
        let placement = PlacementRequest {
            image_id: 1234,
            placement_id: 0,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            columns: 8,
            rows: 4,
            z_index: 0,
            virtual_placement: true,
            unicode_placeholder: 0,
            cursor_movement: 0,
            cell_x_offset: 0,
            cell_y_offset: 0,
        };

        assert!(cw.place_graphic(placement), "image exists, must place");

        // Metadata stored …
        let vp = cw
            .graphics
            .kitty_virtual_placements
            .get(&(1234, 0))
            .expect("virtual placement registered");
        assert_eq!(vp.image_id, 1234);
        assert_eq!(vp.columns, 8);
        assert_eq!(vp.rows, 4);

        // … but no placeholder cells written. The application is
        // responsible for emitting U+10EEEE itself; the terminal must not
        // double-write.
        for line in 0..screen_lines {
            for col in 0..columns {
                let cp = cw.grid[Line(line)][Column(col)].c();
                assert_ne!(
                    cp,
                    crate::ansi::kitty_virtual::PLACEHOLDER,
                    "unexpected U+10EEEE cell at ({line},{col})"
                );
            }
        }

        // Cursor must be untouched.
        assert_eq!(cw.grid.cursor.pos, cursor_before);
    }

    fn kitty_test_image(id: u32, width: usize, height: usize) -> GraphicData {
        GraphicData {
            id: rio_graphics::GraphicId::new(id as u64),
            width,
            height,
            pixels: vec![0u8; width * height * 4],
            color_type: rio_graphics::ColorType::Rgba,
            is_opaque: true,
            display_width: None,
            display_height: None,
            resize: None,
            transmit_time: crate::time::Instant::now(),
        }
    }

    fn virtual_request(
        image_id: u32,
        placement_id: u32,
    ) -> crate::ansi::kitty_graphics_protocol::PlacementRequest {
        crate::ansi::kitty_graphics_protocol::PlacementRequest {
            image_id,
            placement_id,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            columns: 8,
            rows: 4,
            z_index: 0,
            virtual_placement: true,
            unicode_placeholder: 0,
            cursor_movement: 0,
            cell_x_offset: 0,
            cell_y_offset: 0,
        }
    }

    fn uploaded(cw: &Crosswords<VoidListener>, image_id: u32) -> bool {
        cw.graphics.is_kitty_uploaded(image_id)
    }

    #[test]
    fn virtual_placement_uploads_pixels_once_per_image() {
        let mut cw = make_crosswords();
        // Unknown image: nothing to upload.
        assert!(!cw.ensure_kitty_upload(1234));

        // `a=t` stores without uploading; the first `a=p,U=1` queues
        // the pixels, a re-place (relayout) must not resend them.
        cw.store_graphic(kitty_test_image(1234, 1, 1));
        assert!(!uploaded(&cw, 1234));
        assert!(cw.place_graphic(virtual_request(1234, 7)));
        assert!(uploaded(&cw, 1234));
        assert!(!cw.ensure_kitty_upload(1234));
        assert!(cw.place_graphic(virtual_request(1234, 7)));
        assert!(cw.place_graphic(virtual_request(1234, 8)));
        assert!(!cw.ensure_kitty_upload(1234));

        // Deleting the placements but keeping the data leaves the
        // texture valid, so placing again does not resend either.
        cw.graphics.kitty_virtual_placements.clear();
        assert!(cw.place_graphic(virtual_request(1234, 7)));
        assert!(!cw.ensure_kitty_upload(1234));

        // A retransmission of a placed id uploads the new pixels once.
        cw.store_graphic(kitty_test_image(1234, 2, 2));
        assert!(uploaded(&cw, 1234));
        assert!(!cw.ensure_kitty_upload(1234));

        // A retransmission of an unplaced id waits for the placement.
        cw.graphics.kitty_virtual_placements.clear();
        cw.store_graphic(kitty_test_image(1234, 3, 3));
        assert!(!uploaded(&cw, 1234));
        assert!(cw.ensure_kitty_upload(1234));
    }

    #[test]
    fn transmit_and_display_virtual_uploads_once() {
        let mut cw = make_crosswords();
        cw.kitty_transmit_and_display(kitty_test_image(5, 2, 2), virtual_request(5, 1));
        assert!(uploaded(&cw, 5));
        assert!(cw.graphics.kitty_virtual_placements.contains_key(&(5, 1)));
        assert!(!cw.ensure_kitty_upload(5));
    }

    #[test]
    fn direct_placement_shares_texture_with_virtual_placement() {
        use crate::ansi::kitty_graphics_protocol::PlacementRequest;
        let mut cw = make_crosswords();
        cw.graphics.cell_width = 10.0;
        cw.graphics.cell_height = 20.0;
        cw.store_graphic(kitty_test_image(3, 10, 20));
        cw.place_graphic(PlacementRequest {
            virtual_placement: false,
            columns: 0,
            rows: 0,
            ..virtual_request(3, 1)
        });
        assert!(uploaded(&cw, 3));
        assert!(!cw.ensure_kitty_upload(3));
        cw.place_graphic(virtual_request(3, 2));
        assert!(uploaded(&cw, 3));
    }

    #[test]
    fn alt_screen_swap_reuploads_images_whose_texture_was_overwritten() {
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(1, 1, 1));
        cw.place_graphic(virtual_request(1, 1));
        cw.store_graphic(kitty_test_image(2, 1, 1));
        cw.place_graphic(virtual_request(2, 1));
        assert!(uploaded(&cw, 1) && uploaded(&cw, 2));

        // The alt screen transmits its own image 1, overwriting the
        // window-wide texture, and a never-uploaded image 2.
        cw.swap_alt();
        assert!(cw.graphics.get_kitty_image(1).is_none());
        cw.store_graphic(kitty_test_image(1, 2, 2));
        cw.place_graphic(virtual_request(1, 1));
        cw.store_graphic(kitty_test_image(2, 2, 2));
        assert!(uploaded(&cw, 1) && !uploaded(&cw, 2));

        // Back on the main screen: image 1 must be resent, image 2's
        // texture was never touched so it is still current.
        assert!(cw.graphics.swap_kitty_screen_state());
        let queued: Vec<u32> = cw
            .graphics
            .pending_images
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(queued, vec![1]);
        assert_eq!(cw.graphics.pending_images[0].1.width, 1);
        assert!(uploaded(&cw, 1) && uploaded(&cw, 2));
        cw.graphics.pending_images.clear();

        // And the alt screen's image 1 is stale again when it returns;
        // its unplaced image 2 is not resent.
        assert!(cw.graphics.swap_kitty_screen_state());
        let queued: Vec<u32> = cw
            .graphics
            .pending_images
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(queued, vec![1]);
        assert_eq!(cw.graphics.pending_images[0].1.width, 2);
        assert!(!uploaded(&cw, 2));
        cw.graphics.pending_images.clear();
        cw.graphics.kitty_virtual_placements.clear();
        cw.graphics
            .kitty_inactive_screen
            .kitty_virtual_placements
            .clear();

        // Without a placement on the incoming screen nothing is resent;
        // the record still mismatches, so a later placement uploads.
        assert!(!cw.graphics.swap_kitty_screen_state());
        assert!(cw.graphics.pending_images.is_empty());
        assert!(!uploaded(&cw, 1));
        assert!(cw.ensure_kitty_upload(1));
    }

    #[test]
    fn alt_screen_delete_still_invalidates_main_texture() {
        use crate::ansi::kitty_graphics_protocol::DeleteRequest;
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(1, 1, 1));
        cw.place_graphic(virtual_request(1, 1));
        assert!(uploaded(&cw, 1));

        // The alt screen uploads its own image 1, then deletes it with
        // its data before switching back; the texture still holds the
        // alt pixels.
        cw.swap_alt();
        cw.store_graphic(kitty_test_image(1, 2, 2));
        cw.place_graphic(virtual_request(1, 1));
        cw.delete_graphics(DeleteRequest {
            action: b'I',
            delete_data: true,
            image_id: 1,
            image_number: 0,
            placement_id: 0,
            x: 0,
            y: 0,
            z_index: 0,
        });
        assert!(cw.graphics.get_kitty_image(1).is_none());

        assert!(cw.graphics.swap_kitty_screen_state());
        assert_eq!(cw.graphics.pending_images.len(), 1);
        assert_eq!(cw.graphics.pending_images[0].1.width, 1);
        assert!(uploaded(&cw, 1));
    }

    #[test]
    fn alt_screen_retransmit_without_placement_invalidates_main_texture() {
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(1, 1, 1));
        cw.place_graphic(virtual_request(1, 1));

        // Alt uploads image 1, drops its placements, then retransmits
        // without placing: the texture holds the first alt pixels.
        cw.swap_alt();
        cw.store_graphic(kitty_test_image(1, 2, 2));
        cw.place_graphic(virtual_request(1, 1));
        cw.graphics.kitty_virtual_placements.clear();
        cw.store_graphic(kitty_test_image(1, 3, 3));
        assert!(!uploaded(&cw, 1));

        assert!(cw.graphics.swap_kitty_screen_state());
        assert_eq!(cw.graphics.pending_images.len(), 1);
        assert_eq!(cw.graphics.pending_images[0].1.width, 1);
        assert!(uploaded(&cw, 1));
    }

    #[test]
    fn cursor_delete_with_data_keeps_virtually_placed_images() {
        use crate::ansi::kitty_graphics_protocol::DeleteRequest;
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(1, 1, 1));
        cw.place_graphic(virtual_request(1, 1));
        cw.store_graphic(kitty_test_image(2, 1, 1));
        cw.delete_graphics(DeleteRequest {
            action: b'C',
            delete_data: true,
            image_id: 0,
            image_number: 0,
            placement_id: 0,
            x: 0,
            y: 0,
            z_index: 0,
        });
        assert!(cw.graphics.get_kitty_image(1).is_some());
        assert!(cw.graphics.get_kitty_image(2).is_none());
    }

    #[test]
    fn evicting_inactive_same_id_image_keeps_active_texture() {
        let mut cw = make_crosswords();
        cw.graphics.total_limit = 100_000;
        cw.store_graphic(kitty_test_image(1, 100, 100));
        cw.place_graphic(virtual_request(1, 1));
        assert!(uploaded(&cw, 1));

        cw.swap_alt();
        cw.store_graphic(kitty_test_image(1, 100, 100));
        cw.swap_alt();
        assert!(uploaded(&cw, 1));

        // Storing image 2 has to evict; the inactive image 1 goes first.
        // The texture holds the active copy, so it is neither freed nor
        // resent.
        cw.store_graphic(kitty_test_image(2, 100, 100));
        assert!(cw.graphics.kitty_inactive_screen.kitty_images.is_empty());
        assert!(cw.graphics.get_kitty_image(1).is_some());
        assert!(uploaded(&cw, 1));
        assert!(cw
            .graphics
            .texture_operations
            .lock()
            .iter()
            .all(|key| *key != rio_graphics::kitty_image_key(1)));
    }

    #[test]
    fn delete_all_keeps_virtual_placements_and_their_images() {
        use crate::ansi::kitty_graphics_protocol::{DeleteRequest, PlacementRequest};
        let mut cw = make_crosswords();
        cw.graphics.cell_width = 10.0;
        cw.graphics.cell_height = 20.0;
        cw.store_graphic(kitty_test_image(1, 10, 20));
        cw.place_graphic(virtual_request(1, 1));
        cw.store_graphic(kitty_test_image(2, 10, 20));
        cw.place_graphic(PlacementRequest {
            virtual_placement: false,
            columns: 0,
            rows: 0,
            ..virtual_request(2, 1)
        });
        assert_eq!(cw.graphics.kitty_placements.len(), 1);

        cw.delete_graphics(DeleteRequest {
            action: b'A',
            delete_data: true,
            image_id: 0,
            image_number: 0,
            placement_id: 0,
            x: 0,
            y: 0,
            z_index: 0,
        });
        assert!(cw.graphics.kitty_placements.is_empty());
        assert!(cw.graphics.kitty_virtual_placements.contains_key(&(1, 1)));
        assert!(cw.graphics.get_kitty_image(1).is_some());
        assert!(cw.graphics.get_kitty_image(2).is_none());
    }

    #[test]
    fn delete_range_covers_virtual_placements() {
        use crate::ansi::kitty_graphics_protocol::DeleteRequest;
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(5, 1, 1));
        cw.place_graphic(virtual_request(5, 1));
        cw.store_graphic(kitty_test_image(9, 1, 1));
        cw.place_graphic(virtual_request(9, 1));

        cw.delete_graphics(DeleteRequest {
            action: b'R',
            delete_data: true,
            image_id: 0,
            image_number: 0,
            placement_id: 0,
            x: 4,
            y: 6,
            z_index: 0,
        });
        assert!(!cw.graphics.kitty_virtual_placements.contains_key(&(5, 1)));
        assert!(cw.graphics.get_kitty_image(5).is_none());
        assert!(cw.graphics.kitty_virtual_placements.contains_key(&(9, 1)));
        assert!(cw.graphics.get_kitty_image(9).is_some());
    }

    #[test]
    fn deleting_image_data_sweeps_its_placements() {
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(1, 1, 1));
        cw.place_graphic(virtual_request(1, 1));
        cw.graphics.delete_kitty_images(|id, _| *id == 1);
        assert!(cw.graphics.kitty_virtual_placements.is_empty());
    }

    #[test]
    fn retransmit_resets_virtual_source_rect_outside_new_image() {
        let mut cw = make_crosswords();
        cw.store_graphic(kitty_test_image(9, 100, 100));
        let mut req = virtual_request(9, 1);
        req.x = 50;
        req.y = 10;
        req.width = 20;
        req.height = 20;
        cw.place_graphic(req);
        let mut req = virtual_request(9, 2);
        req.x = 5;
        req.width = 10;
        cw.place_graphic(req);

        cw.store_graphic(kitty_test_image(9, 20, 20));
        let stale = &cw.graphics.kitty_virtual_placements[&(9, 1)];
        assert_eq!((stale.x, stale.y, stale.width, stale.height), (0, 0, 0, 0));
        let kept = &cw.graphics.kitty_virtual_placements[&(9, 2)];
        assert_eq!((kept.x, kept.width), (5, 10));
    }

    /// DECSTBM bounds where scrolling happens, not what is on screen. Both
    /// shapes matter: `1;N` only shrinks `end`, so a fix that just zeroed
    /// `start` would pass that case while still dropping the bottom rows.
    #[test]
    fn visible_rows_ignore_the_scroll_region() {
        use crate::performer::handler::Processor;
        fn term_with_lines(rows: usize) -> (Crosswords<VoidListener>, Processor) {
            let mut term = Crosswords::new(
                CrosswordsSize::new(20, rows),
                CursorShape::Block,
                VoidListener,
                crate::event::WindowId::from(0),
                0,
                100,
            );
            let mut parser = Processor::default();
            for i in 0..rows {
                parser
                    .advance(&mut term, format!("\x1b[{};1Hline{}", i + 1, i).as_bytes());
            }
            (term, parser)
        }

        let first_row_text = |term: &Crosswords<VoidListener>| -> String {
            let rows = term.visible_rows();
            (0..5).map(|c| rows[0][Column(c)].c()).collect()
        };

        // Region narrowed at both ends: full height, no vertical shift.
        let (mut term, mut parser) = term_with_lines(10);
        parser.advance(&mut term, b"\x1b[2;8r");
        assert_eq!(term.screen_lines(), 10);
        assert_eq!(term.visible_rows().len(), 10);
        assert_eq!(first_row_text(&term), "line0");

        // Region narrowed at the bottom only, as vim does around its status
        // line: the last row must still be reported.
        let (mut term, mut parser) = term_with_lines(10);
        parser.advance(&mut term, b"\x1b[1;9r");
        assert_eq!(term.visible_rows().len(), 10);
        assert_eq!(first_row_text(&term), "line0");

        // Same on the alternate screen.
        let (mut term, mut parser) = term_with_lines(6);
        parser.advance(&mut term, b"\x1b[?1049h\x1b[1;3r");
        assert_eq!(term.visible_rows().len(), 6);

        // Scrolled into history, the viewport still spans the screen height
        // and starts one line up per scrolled line.
        let (mut term, mut parser) = term_with_lines(4);
        for i in 0..4 {
            parser.advance(&mut term, format!("\r\nscroll{i}").as_bytes());
        }
        parser.advance(&mut term, b"\x1b[2;3r");
        term.scroll_display(crate::crosswords::grid::Scroll::Delta(2));
        assert_eq!(term.display_offset(), 2);
        assert_eq!(term.visible_rows().len(), 4);
    }

    /// The flag byte an embedder needs to encode keys is the one the terminal
    /// would report; it must survive set, push and pop.
    #[test]
    fn keyboard_mode_reports_the_active_flags() {
        use crate::performer::handler::Processor;
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 3),
            CursorShape::Block,
            VoidListener,
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = Processor::default();
        assert_eq!(term.keyboard_mode(), KeyboardModes::NO_MODE);

        // CSI = 5 ; 1 u -> disambiguate + report alternate keys.
        parser.advance(&mut term, b"\x1b[=5;1u");
        assert_eq!(
            term.keyboard_mode(),
            KeyboardModes::DISAMBIGUATE_ESC_CODES | KeyboardModes::REPORT_ALTERNATE_KEYS
        );

        // Pushing a new mode shadows it, popping restores it.
        parser.advance(&mut term, b"\x1b[>1u");
        assert_eq!(term.keyboard_mode(), KeyboardModes::DISAMBIGUATE_ESC_CODES);
        parser.advance(&mut term, b"\x1b[<1u");
        assert_eq!(
            term.keyboard_mode(),
            KeyboardModes::DISAMBIGUATE_ESC_CODES | KeyboardModes::REPORT_ALTERNATE_KEYS
        );
    }

    /// `c()` alone drops combining marks, which is the trap `cell_text`
    /// exists to close. Also covers the bg-only guard: those cells reuse the
    /// extras-id bits for colour, so an unguarded lookup reads a channel as
    /// an id.
    #[test]
    fn cell_text_includes_zero_width_marks() {
        use crate::performer::handler::Processor;
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 2),
            CursorShape::Block,
            VoidListener,
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = Processor::default();
        // "e" + U+0301 COMBINING ACUTE, then "X".
        parser.advance(&mut term, "e\u{0301}X".as_bytes());

        let cell = Pos::new(Line(0), Column(0));
        assert_eq!(term.grid[cell].c(), 'e', "base char only");
        assert_eq!(
            term.grid.cell_text(cell).collect::<String>(),
            "e\u{0301}",
            "cell_text keeps the mark"
        );
        assert_eq!(
            term.grid
                .cell_text(Pos::new(Line(0), Column(1)))
                .collect::<String>(),
            "X"
        );

        // A background-only cell has no text and must not read its colour
        // bits as an extras id.
        let bg = Pos::new(Line(1), Column(0));
        term.grid[bg].set_bg_rgb(0xAA, 0xBB, 0xCC);
        assert!(term.grid[bg].is_bg_only());
        assert_eq!(
            term.grid.cell_text(bg).collect::<String>(),
            "\0",
            "bg-only cell is blank, with no marks"
        );
    }

    /// modifyOtherKeys has no Mode bit, so without this an embedder has to
    /// sniff raw PTY bytes outside the parser to find it.
    #[test]
    fn modify_other_keys_tracks_the_level() {
        use crate::performer::handler::Processor;
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 2),
            CursorShape::Block,
            VoidListener,
            crate::event::WindowId::from(0),
            0,
            10,
        );
        let mut parser = Processor::default();
        assert_eq!(term.modify_other_keys(), None);

        parser.advance(&mut term, b"\x1b[>4;2m");
        assert_eq!(term.modify_other_keys(), Some(2));

        parser.advance(&mut term, b"\x1b[>4;1m");
        assert_eq!(term.modify_other_keys(), Some(1));

        // No level, and an explicit 0, both disable it.
        parser.advance(&mut term, b"\x1b[>4m");
        assert_eq!(term.modify_other_keys(), None);
        parser.advance(&mut term, b"\x1b[>4;2m\x1b[>4;0m");
        assert_eq!(term.modify_other_keys(), None);

        // Another resource must not be mistaken for modifyOtherKeys, and an
        // out-of-range level must not reach an embedder as a level it cannot
        // interpret.
        parser.advance(&mut term, b"\x1b[>2;2m");
        assert_eq!(term.modify_other_keys(), None);
        parser.advance(&mut term, b"\x1b[>4;7m");
        assert_eq!(term.modify_other_keys(), None);

        // RIS clears it, like the other keyboard state.
        parser.advance(&mut term, b"\x1b[>4;2m");
        assert_eq!(term.modify_other_keys(), Some(2));
        parser.advance(&mut term, b"\x1bc");
        assert_eq!(term.modify_other_keys(), None);
    }
    /// A grid one column wide cannot hold a wide pair. Every path that can
    /// place or preserve one has to cope: the per-cell write, the bulk wide
    /// run, the VS16 promotion that widens an already-written cell, and the
    /// reflow that shrinks a grid under existing wide content. Before this
    /// was handled the first two panicked out of bounds and the last looped
    /// forever, growing the new row buffer without bound.
    #[test]
    fn one_column_grid_handles_wide_glyphs() {
        use crate::performer::handler::Processor;

        let feed = |cols: usize, bytes: &[u8]| {
            let mut term = Crosswords::new(
                CrosswordsSize::new(cols, 3),
                CursorShape::Block,
                VoidListener,
                crate::event::WindowId::from(0),
                0,
                100,
            );
            Processor::default().advance(&mut term, bytes);
            term
        };

        // The reported repro: one wide char, one column. The glyph cannot be
        // represented, so it is dropped for a blank narrow cell.
        let term = feed(1, "你".as_bytes());
        let cell = term.grid[Pos::new(Line(0), Column(0))];
        assert!(!cell.is_wide(), "nothing to pair a wide cell with");
        assert!(!cell.is_spacer(), "and no orphaned Spacer either");
        assert_eq!(cell.c(), ' ');

        for cols in [1, 2] {
            feed(cols, "你好世界".as_bytes());
            feed(cols, "🦀".as_bytes());
            feed(cols, "\u{2764}\u{FE0F}".as_bytes());
            feed(cols, "你\u{0301}".as_bytes());
            feed(cols, "你\r\n好\r\n世".as_bytes());
            feed(cols, "\x1b[?1049h你好".as_bytes());
            feed(cols, "\x1b[1;2r你好".as_bytes());
        }

        // Shrinking under existing wide content, then writing, then growing.
        // Reflowing to one column destroys the wide chars, so no row should
        // come out of it still claiming to be wide or a Spacer.
        let mut term = feed(4, "你好".as_bytes());
        term.resize(CrosswordsSize::new(1, 3));
        for row in term.visible_rows() {
            let cell = row[Column(0)];
            assert!(!cell.is_wide() && !cell.is_spacer());
        }
        Processor::default().advance(&mut term, "世".as_bytes());
        term.resize(CrosswordsSize::new(4, 3));
    }

    /// The mouse protocols are one setting with four states, not four
    /// independent flags, so the last mode set wins and clears the rest.
    #[test]
    fn x10_mouse_mode_displaces_the_other_protocols() {
        use crate::performer::handler::Processor;

        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            10,
        );
        let mut parser = Processor::default();

        parser.advance(&mut term, b"\x1b[?9h");
        assert!(term.mode().contains(Mode::MOUSE_REPORT_X10));
        assert!(term.mode().intersects(Mode::MOUSE_MODE));

        // 1000 supersedes X10.
        parser.advance(&mut term, b"\x1b[?1000h");
        assert!(!term.mode().contains(Mode::MOUSE_REPORT_X10));
        assert!(term.mode().contains(Mode::MOUSE_REPORT_CLICK));

        // And X10 displaces 1000 in turn.
        parser.advance(&mut term, b"\x1b[?9h");
        assert!(term.mode().contains(Mode::MOUSE_REPORT_X10));
        assert!(!term.mode().contains(Mode::MOUSE_REPORT_CLICK));

        parser.advance(&mut term, b"\x1b[?9l");
        assert!(!term.mode().intersects(Mode::MOUSE_MODE));
    }

    /// Resetting one protocol while another is active turns reporting off
    /// rather than leaving the active one running, because the four are one
    /// setting and a reset cannot name a protocol to fall back to.
    #[test]
    fn resetting_any_mouse_protocol_clears_reporting() {
        use crate::performer::handler::Processor;

        let sequences: [&[u8]; 4] =
            [b"\x1b[?9l", b"\x1b[?1000l", b"\x1b[?1002l", b"\x1b[?1003l"];
        for reset in sequences {
            let sets: [&[u8]; 4] =
                [b"\x1b[?9h", b"\x1b[?1000h", b"\x1b[?1002h", b"\x1b[?1003h"];
            for set in sets {
                let mut term = Crosswords::new(
                    CrosswordsSize::new(10, 10),
                    CursorShape::Block,
                    VoidListener,
                    WindowId::from(0),
                    0,
                    10,
                );
                let mut parser = Processor::default();

                parser.advance(&mut term, set);
                assert!(term.mode().intersects(Mode::MOUSE_MODE));

                parser.advance(&mut term, reset);
                assert!(
                    !term.mode().intersects(Mode::MOUSE_MODE),
                    "{:?} left reporting on after {:?}",
                    String::from_utf8_lossy(reset),
                    String::from_utf8_lossy(set),
                );
            }
        }
    }

    /// DECRQM has to answer for mode 9 now that it is tracked, otherwise
    /// programs cannot tell that their request took effect.
    #[test]
    fn x10_mouse_mode_answers_decrqm() {
        use crate::performer::handler::Processor;
        use std::cell::RefCell;
        use std::rc::Rc;

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 10),
            CursorShape::Block,
            TestListener {
                events: events.clone(),
            },
            WindowId::from(0),
            0,
            10,
        );
        let mut parser = Processor::default();

        let replies = |events: &Rc<RefCell<Vec<RioEvent>>>| -> Vec<String> {
            events
                .borrow()
                .iter()
                .filter_map(|event| match event {
                    RioEvent::PtyWrite(_, text) => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };

        // Reset (2) before it is set, set (1) after.
        parser.advance(&mut term, b"\x1b[?9$p");
        assert_eq!(replies(&events), vec!["\x1b[?9;2$y".to_string()]);

        events.borrow_mut().clear();
        parser.advance(&mut term, b"\x1b[?9h\x1b[?9$p");
        assert_eq!(replies(&events), vec!["\x1b[?9;1$y".to_string()]);
    }

    // Full damage from the parser rides the one wakeup the PTY thread
    // sends per burst; it does not send a render event of its own. A
    // viewport scroll from the UI thread does, since no burst follows.
    #[test]
    fn parser_damage_sends_no_render_event_but_a_viewport_scroll_does() {
        let (mut cw, events) = make_crosswords_with_events(5);
        let renders = |events: &std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>| {
            events
                .borrow()
                .iter()
                .filter(|e| matches!(e, RioEvent::RenderRoute(_)))
                .count()
        };
        let mut parser = crate::performer::handler::Processor::default();
        // Scroll the screen, clear it, swap to the alt screen and back.
        let mut burst = Vec::new();
        for i in 0..10 {
            burst.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        burst.extend_from_slice(b"\x1b[2J\x1b[?1049h\x1b[?1049l");
        // As after the renderer's first frame: nothing is damaged yet.
        cw.reset_damage();
        parser.advance(&mut cw, &burst);
        assert!(cw.is_fully_damaged());
        assert_eq!(cw.peek_damage_event(), Some(TerminalDamage::Full));
        assert_eq!(renders(&events), 0, "the burst's wakeup carries it");

        cw.reset_damage();
        cw.scroll_display(Scroll::Delta(1));
        assert!(cw.is_fully_damaged());
        assert_eq!(renders(&events), 1, "a UI scroll asks for its render");
        cw.scroll_display(Scroll::Delta(0));
        assert_eq!(renders(&events), 1, "an unmoved viewport asks nothing");
    }

    // A query only the owner answers fences the replies behind it until
    // the owner's answer has passed: a DA sent right after the query,
    // in the same write or in a later one, is answered after it.
    #[test]
    fn a_ui_answered_query_fences_replies_until_the_owner_answers() {
        let (mut cw, events) = make_crosswords_with_events(4);
        let sunk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        cw.set_reply_sink(Some(ReplySink(Box::new({
            let sunk = std::sync::Arc::clone(&sunk);
            move |reply| sunk.lock().unwrap().push(reply)
        }))));
        let kinds = |events: &std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>| {
            events
                .borrow()
                .iter()
                .filter_map(|e| match e {
                    RioEvent::ColorRequest(..) => Some("color"),
                    RioEvent::TextAreaSizeRequest(..) => Some("size"),
                    RioEvent::ClipboardLoad(..) => Some("clipboard"),
                    RioEvent::GlyphProtocolQuery { .. } => Some("glyph"),
                    RioEvent::GlyphProtocolGraphemeQuery { .. } => Some("grapheme"),
                    RioEvent::PtyWrite(..) => Some("reply"),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut parser = crate::performer::handler::Processor::default();
        let mut queued = Vec::new();

        // Background color query, then primary DA as the fence.
        parser.advance(&mut cw, b"\x1b]11;?\x1b\\\x1b[c");
        assert_eq!(kinds(&events), vec!["color", "reply"], "in the order asked");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty(), "nothing overtook the color answer");

        // The fence arriving in a later write is covered too, and the
        // owner's answer alone does not lift the fence: the replies
        // routed through the owner are still its to pass back, and
        // until it has, a reply made here would overtake them.
        parser.advance(&mut cw, b"\x1b[c");
        assert_eq!(kinds(&events).len(), 3, "still through the owner");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty());
        cw.ui_query_answered();
        parser.advance(&mut cw, b"\x1b[c");
        assert_eq!(kinds(&events).len(), 4, "the owner still holds two");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty(), "nothing overtook the routed replies");
        cw.ui_query_answered();
        cw.ui_query_answered();
        cw.ui_query_answered();
        parser.advance(&mut cw, b"\x1b[c");
        assert_eq!(kinds(&events).len(), 4, "direct again");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued.len(), 1);

        // Every query the owner answers raises the fence: the text
        // area in pixels, the graphics geometry, the clipboard. The
        // answer and the routed DA are two things to pass back.
        for (query, kind) in [
            (&b"\x1b[14t"[..], "size"),
            (&b"\x1b[?2;1;0S"[..], "size"),
            (&b"\x1b]52;c;?\x1b\\"[..], "clipboard"),
        ] {
            queued.clear();
            let before = kinds(&events).len();
            parser.advance(&mut cw, query);
            parser.advance(&mut cw, b"\x1b[c");
            assert_eq!(kinds(&events)[before..], [kind, "reply"], "{kind}");
            queued.extend(sunk.lock().unwrap().drain(..));
            assert!(queued.is_empty(), "{kind} fences the DA behind it");
            cw.ui_query_answered();
            cw.ui_query_answered();
        }

        // So does the glyph query, which only the owner can answer.
        queued.clear();
        let before = kinds(&events).len();
        crate::performer::handler::Handler::glyph_query(&mut cw, 0x1F600);
        parser.advance(&mut cw, b"\x1b[c");
        assert_eq!(kinds(&events)[before..], ["glyph", "reply"]);
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty(), "the glyph query fences the DA behind it");
        cw.ui_query_answered();
        cw.ui_query_answered();

        // And the grapheme query, whose font half is the owner's.
        queued.clear();
        let before = kinds(&events).len();
        crate::performer::handler::Handler::glyph_query_grapheme(
            &mut cw,
            vec!['\u{1F600}'],
        );
        parser.advance(&mut cw, b"\x1b[c");
        assert_eq!(kinds(&events)[before..], ["grapheme", "reply"]);
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(
            queued.is_empty(),
            "the grapheme query fences the DA behind it"
        );
        cw.ui_query_answered();
        cw.ui_query_answered();

        // Two outstanding queries need two answers.
        queued.clear();
        parser.advance(&mut cw, b"\x1b[14t");
        parser.advance(&mut cw, b"\x1b[14t");
        cw.ui_query_answered();
        parser.advance(&mut cw, b"\x1b[c");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty(), "one answer of two does not lift it");
        cw.ui_query_answered();
        cw.ui_query_answered();
        parser.advance(&mut cw, b"\x1b[c");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued.len(), 1);

        // A direct reply before the query stays direct, and the fence
        // spans every parse behind it until the answer.
        queued.clear();
        let before = kinds(&events).len();
        parser.advance(&mut cw, b"\x1b[c\x1b]11;?\x1b\\");
        parser.advance(&mut cw, b"\x1b[6n");
        assert_eq!(kinds(&events)[before..], ["color", "reply"]);
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued.len(), 1, "the DA before the query is direct");
        assert!(queued[0].ends_with("c"));
        cw.ui_query_answered();
        cw.ui_query_answered();
    }

    // With the palette known, a color query is answered here: the
    // program's override, else the configured color; the cursor color
    // only when set. Without a palette it is the owner's to answer.
    #[test]
    fn color_queries_are_answered_here_when_the_palette_is_known() {
        use crate::config::colors::term::List;
        use crate::config::colors::Colors;
        let (mut cw, events) = make_crosswords_with_events(6);
        let sunk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        cw.set_reply_sink(Some(ReplySink(Box::new({
            let sunk = std::sync::Arc::clone(&sunk);
            move |reply| sunk.lock().unwrap().push(reply)
        }))));
        let color_requests = |events: &std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>| {
            events
                .borrow()
                .iter()
                .filter(|e| matches!(e, RioEvent::ColorRequest(..)))
                .count()
        };
        let mut parser = crate::performer::handler::Processor::default();

        // No palette: the owner answers, and the burst is fenced. The
        // owner passes back the answer and the DA routed through it.
        parser.advance(&mut cw, b"\x1b]11;?\x1b\\\x1b[c");
        assert_eq!(color_requests(&events), 1);
        let mut queued = Vec::new();
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty());
        cw.ui_query_answered();
        cw.ui_query_answered();

        let mut colors = Colors::default();
        colors.background.0 = crate::config::colors::ColorRgb {
            r: 0x11,
            g: 0x22,
            b: 0x33,
        }
        .to_arr();
        cw.set_default_colors(List::from(&colors));
        parser.advance(&mut cw, b"\x1b]11;?\x1b\\\x1b]4;1;?\x1b\\\x1b[c");
        assert_eq!(color_requests(&events), 1, "no more events");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued.len(), 3, "background, palette entry 1, DA, in order");
        assert_eq!(queued[0], "\x1b]11;rgb:1111/2222/3333\x1b\\");
        assert!(queued[1].starts_with("\x1b]4;1;rgb:"));
        assert!(queued[2].ends_with("c"));

        // The program's own override wins over the palette.
        queued.clear();
        parser.advance(&mut cw, b"\x1b]11;#445566\x1b\\\x1b]11;?\x1b\\");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued, vec!["\x1b]11;rgb:4444/5555/6666\x1b\\"]);

        // The cursor color is reported only once the program set it.
        queued.clear();
        parser.advance(&mut cw, b"\x1b]12;?\x1b\\");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert!(queued.is_empty(), "unset cursor color: no answer");
        assert_eq!(color_requests(&events), 1, "and no event either");
        parser.advance(&mut cw, b"\x1b]12;#ff0000\x1b\\\x1b]12;?\x1b\\");
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued, vec!["\x1b]12;rgb:ffff/0000/0000\x1b\\"]);
    }

    // Parser replies reach the owner of the terminal as events unless
    // a sink to the PTY is installed; then they go down the sink and
    // no event is sent.
    #[test]
    fn replies_are_events_unless_routed_through_the_pty() {
        let (mut cw, events) = make_crosswords_with_events(3);
        cw.identify_terminal(None);
        let replies = |events: &std::rc::Rc<std::cell::RefCell<Vec<RioEvent>>>| {
            events
                .borrow()
                .iter()
                .filter(|e| matches!(e, RioEvent::PtyWrite(..)))
                .count()
        };
        assert_eq!(replies(&events), 1);

        let sunk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        cw.set_reply_sink(Some(ReplySink(Box::new({
            let sunk = std::sync::Arc::clone(&sunk);
            move |reply| sunk.lock().unwrap().push(reply)
        }))));
        cw.identify_terminal(None);
        cw.report_version();
        assert_eq!(replies(&events), 1, "no event once routed");
        let mut queued = Vec::new();
        queued.extend(sunk.lock().unwrap().drain(..));
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0], "\x1b[?62;4;6;21;22;52c");
        assert!(queued[1].starts_with("\x1bP>|Rio "));
        let mut again = Vec::new();
        again.extend(sunk.lock().unwrap().drain(..));
        assert!(again.is_empty(), "the sink holds nothing more");

        cw.set_reply_sink(None);
        cw.identify_terminal(None);
        assert_eq!(replies(&events), 2, "events again once unrouted");
    }

    // The bulk codepoint path under mode 2027. Every sample is written
    // three ways, through the scalar `input`, through `input_codepoints`
    // in one call, and through the parser in byte chunks of several
    // sizes, and the grids must agree cell for cell: text, width, the
    // marks attached to each cell, the cursor, and the wrap state.
    mod bulk_codepoints_under_clustering {
        use super::*;

        const COLS: usize = 12;
        const LINES: usize = 4;

        fn term(clustering: bool, line_wrap: bool) -> Crosswords<VoidListener> {
            let mut cw = Crosswords::new(
                CrosswordsSize::new(COLS, LINES),
                CursorShape::Block,
                VoidListener {},
                crate::event::WindowId::from(0),
                0,
                20,
            );
            cw.set_grapheme_clustering(clustering);
            cw.mode.set(Mode::LINE_WRAP, line_wrap);
            cw
        }

        /// Everything about a grid that printing can change.
        fn picture(cw: &Crosswords<VoidListener>) -> Vec<String> {
            let mut out = Vec::new();
            for line in -(cw.history_size() as i32)..LINES as i32 {
                let mut row_text = String::new();
                for col in 0..COLS {
                    let cell = cw.grid[Line(line)][Column(col)];
                    let marks: String = cw
                        .grid
                        .marks_at(Pos::new(Line(line), Column(col)))
                        .iter()
                        .collect();
                    row_text.push_str(&format!(
                        "[{}{}:{:?}:{:?}]",
                        cell.c().escape_unicode(),
                        marks.escape_unicode(),
                        cell.wide(),
                        cell.cell_flags()
                    ));
                }
                row_text.push_str(&format!(
                    " wrap={}",
                    cw.grid[Line(line)].last().is_some_and(|c| c.wrapline())
                ));
                out.push(row_text);
            }
            out.push(format!(
                "cursor={:?} should_wrap={} history={}",
                cw.grid.cursor.pos,
                cw.grid.cursor.should_wrap,
                cw.history_size()
            ));
            out
        }

        /// The samples, each a sequence of separate print calls, so a
        /// call can start with a continuation of the cell before the
        /// cursor.
        fn samples() -> Vec<Vec<&'static str>> {
            vec![
                vec!["déjà vu à côté de l'hôtel, señor Núñez"],
                vec!["Съешь же ещё этих мягких булок"],
                vec!["日本語のテキスト中文字符한국어"],
                vec!["\u{1100}\u{1161}\u{11A8}\u{1100}\u{1161}"],
                vec!["नमस्ते क्षि"],
                vec!["สวัสดีครับ"],
                vec!["\u{1F44D}\u{1F3FD} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"],
                vec!["\u{1F1E7}\u{1F1F7}\u{1F1EF}\u{1F1F5}\u{1F1E7}"],
                vec!["\u{2764}\u{FE0F} \u{263A}\u{FE0E} \u{1F600}\u{1F601}\u{1F602}"],
                vec!["e\u{301}a\u{308}o\u{302}"],
                vec!["a\u{93E}b\u{93F}c"],
                vec!["abc日本def\u{1F389}xyz"],
                vec!["ab\u{10EEEE}cd\u{10EEEE}"],
                vec!["\u{1F1E7}", "\u{1F1F7}"],
                vec!["\u{1F468}", "\u{200D}\u{1F469}", "\u{200D}\u{1F467}"],
                vec!["e", "\u{301}\u{308}", "x"],
                vec!["日本語日本語", "のテ"],
                vec!["\u{1F600}", "\u{1F3FD}\u{1F600}"],
                vec!["\u{600}\u{660}\u{661}"],
                vec!["x\u{200D}y\u{200D}z"],
                vec!["ab\u{FE0F}cd\u{FE0E}"],
                vec!["\u{D4E}\u{D15} a\u{D4E}b \u{D4E}\u{D4E}\u{D15}"],
                vec!["\u{A9}\u{1F3FD} \u{AE}\u{FE0F} \u{A9}x"],
                vec!["\u{915}\u{94D}\u{937} \u{928}\u{94D}\u{924}\u{947}"],
                vec!["\u{D4E}\u{416}\u{417} \u{D4E}\u{65E5} \u{D4E}\u{10EEEE}x"],
                vec!["aaaaaaaaaa\u{1100}", "\u{65E5}\u{1100}"],
                vec![
                    "abcdefghijЖklmnopqrstuvwxyzЗ",
                    "éééééééé日ééééééé\u{AD}\u{A0}ÿ",
                ],
                vec!["\u{A9}\u{1F3FD}abcdefghij\u{AE}\u{FE0F}k"],
                vec!["aaaaaaaaaa\u{1F1E7}", "\u{65E5}\u{1F1E7}\u{1F1E7}"],
                vec!["aaaaaaaaa\u{1F468}\u{200D}", "\u{65E5}\u{1F469}"],
            ]
        }

        fn run(clustering: bool, line_wrap: bool) {
            for sample in samples() {
                let mut scalar = term(clustering, line_wrap);
                for call in &sample {
                    for c in call.chars() {
                        scalar.input(c);
                    }
                }
                let want = picture(&scalar);

                let mut bulk = term(clustering, line_wrap);
                for call in &sample {
                    let cps: Vec<u32> = call.chars().map(|c| c as u32).collect();
                    bulk.input_codepoints(&cps);
                }
                assert_eq!(
                    picture(&bulk),
                    want,
                    "bulk differs from scalar for {sample:?} (clustering={clustering}, line_wrap={line_wrap})"
                );

                for chunk in [1usize, 2, 3, 5, 7, 64] {
                    let mut parsed = term(clustering, line_wrap);
                    let mut parser = crate::performer::handler::Processor::default();
                    for call in &sample {
                        for bytes in call.as_bytes().chunks(chunk) {
                            parser.advance(&mut parsed, bytes);
                        }
                    }
                    assert_eq!(
                        picture(&parsed),
                        want,
                        "parser in {chunk} byte chunks differs from scalar for {sample:?} (clustering={clustering}, line_wrap={line_wrap})"
                    );
                }
            }
        }

        #[test]
        fn bulk_and_scalar_agree_with_clustering_on() {
            run(true, true);
        }

        // The range the narrow scanner skips without a lookup is exactly
        // the codepoints below U+0100 with width one.
        #[test]
        fn latin_printable_is_exactly_width_one_below_0x100() {
            let table = crate::codepoint_width::width_table();
            for cp in 0u32..=0xFF {
                assert_eq!(
                    is_latin_printable(cp),
                    crate::codepoint_width::width_in(table, cp) == Some(1),
                    "U+{cp:04X}"
                );
            }
            assert!(!is_latin_printable(0x100));
            assert!(!is_latin_printable(u32::MAX));
        }

        #[test]
        fn bulk_and_scalar_agree_with_clustering_off() {
            run(false, true);
        }

        // With auto-wrap off a wide codepoint at the last column is
        // dropped; the next codepoint is still judged against the real
        // last cell, in both paths.
        #[test]
        fn bulk_and_scalar_agree_without_auto_wrap() {
            run(true, false);
            run(false, false);
        }

        // A run of plain non-ASCII codepoints with clustering on: one
        // cell per codepoint, cursor after the last.
        #[test]
        fn a_non_ascii_run_lands_one_cell_per_codepoint() {
            let mut cw = term(true, true);
            let cps: Vec<u32> = "Съешь же".chars().map(|c| c as u32).collect();
            cw.input_codepoints(&cps);
            let cell = cw.grid[Line(0)][Column(0)];
            assert_eq!(cell.c(), 'С');
            assert_eq!(cw.grid[Line(0)][Column(7)].c(), 'е');
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(cps.len())));
        }

        // A run whose first codepoint continues the cell before the
        // cursor joins it, and the rest of the run is written fresh.
        #[test]
        fn a_run_starting_with_a_continuation_joins_the_previous_cell() {
            let mut cw = term(true, true);
            cw.input_codepoints(&['\u{1F1E7}' as u32]);
            cw.input_codepoints(&['\u{1F1F7}' as u32, 'o' as u32, 'k' as u32]);
            let flag = cw.grid[Line(0)][Column(0)];
            assert_eq!(flag.c(), '\u{1F1E7}');
            assert_eq!(
                cw.grid.marks_at(Pos::new(Line(0), Column(0))),
                &['\u{1F1F7}']
            );
            assert_eq!(flag.wide(), crate::crosswords::square::Wide::Wide);
            assert_eq!(cw.grid[Line(0)][Column(2)].c(), 'o');
            assert_eq!(cw.grid[Line(0)][Column(3)].c(), 'k');
            assert_eq!(cw.grid.cursor.pos, Pos::new(Line(0), Column(4)));
        }

        // Inside a run, a spacing mark after a Latin letter would join it
        // and widen the cell, so the run ends before the mark and the
        // scalar path does the join.
        #[test]
        fn a_spacing_mark_inside_a_run_ends_it_and_joins() {
            let mut cw = term(true, true);
            let cps: Vec<u32> = "ab\u{93E}cd".chars().map(|c| c as u32).collect();
            cw.input_codepoints(&cps);
            let b = cw.grid[Line(0)][Column(1)];
            assert_eq!(b.c(), 'b');
            assert_eq!(b.wide(), crate::crosswords::square::Wide::Wide);
            assert_eq!(cw.grid.marks_at(Pos::new(Line(0), Column(1))), &['\u{93E}']);
            assert_eq!(cw.grid[Line(0)][Column(3)].c(), 'c');
            assert_eq!(cw.grid[Line(0)][Column(4)].c(), 'd');
        }
    }
}
