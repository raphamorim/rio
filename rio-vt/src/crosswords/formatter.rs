// Copyright (c) 2023-present, Raphael Amorim.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Screen serialization: one walk of the grid with several emit targets.
//! Today `Plain` (text) and `Vt` (ANSI escape sequences) are implemented;
//! the enum leaves room for `Html`.
//!
//! `Vt` reproduces the terminal as a byte blob that, written to a fresh
//! terminal of the same size, renders the same thing: the classic
//! "reconnect / restore snapshot" (vt100's `contents_formatted`). Colors are
//! emitted in their ORIGINAL form (named / indexed / rgb), NOT resolved to
//! RGB, so the client applies its own palette.
//!
//! [`FormatOptions::vt`] covers the visible screen and the cursor.
//! [`FormatOptions::snapshot`] covers everything a terminal server needs to
//! hand a new client the session as it stands: the scrollback, soft-wrapped
//! lines kept soft-wrapped (so the client reflows them on resize), OSC 8
//! hyperlinks, both screens (the primary one under a running alt-screen
//! program), and the state programs set: modes, scroll region, tab stops,
//! charsets, kitty keyboard flags, the cursor's position (pending wrap
//! included), pen, style and saved position, the title and the working
//! directory, and shell integration (OSC 133): what each cell holds
//! (prompt, input or output), the prompt marks, which prompts ran a
//! command, what the shell writes next and a command still running. The
//! client gets these the way a shell would send them, so finished
//! commands' `C` and `D` reach its host too (as commands that took no
//! time).
//!
//! Not carried: palette changes (OSC 4/10/11/12; the client keeps its
//! theme) unless [`FormatOptions::palette`] asks for them,
//! the title stack, images, and what is the parser's: a half-read escape
//! sequence (`Processor::continuation`) and the character REP repeats
//! (`Processor::preceding_char`). Cells never written stay so: the
//! client's cursor steps over them, and a link around them stays one
//! link. A tab's `\t` (kept where it started, so
//! copying text gives the tab back) is written as a blank: written raw it
//! would move the client's cursor. Half of a wide character whose other
//! half is gone (inserting or deleting characters can split one) is a
//! blank in its style. A cursor waiting to wrap at the end of a row that
//! wraps on (a line feed or a restored saved cursor can leave one) keeps
//! the row's wrap where a row next to it doesn't wrap, or the saved cursor
//! is that same one. The blank a wide
//! character leaves at the end of
//! the row it didn't fit on takes the character's style and link. A
//! cursor waiting to wrap over a character the client joins to the one
//! before it when written again (the second of two regional indicators
//! in cells of their own) comes back joined: only writing that cell again
//! makes a pending wrap there. A cell joined partly with grapheme
//! clustering (mode 2027) on and partly with it off (a VS16 added to an
//! emoji with a skin tone once it was turned off) comes back without what
//! the mode it is written in drops. A soft wrap
//! flagged on the bottom row (a scroll
//! down can leave one, wrapping into nothing) is not carried: only writing
//! past the bottom sets it. A cursor waiting to wrap over a cell never
//! written comes back over a blank (ECH, which would empty it again,
//! drops the wait in other terminals).
//!
//! Shell integration that only an unusual order of marks makes isn't
//! carried either, since the client's marks come from `P` and `C`: prompt
//! content on a row with no prompt mark (the cells, or the cursor's next
//! ones), a mark with no prompt seen (input carried over a line feed), a
//! prompt that ran a command flagged where its `C` can't reach (not its
//! first row, or one with nothing of the prompt left on it), and a command
//! running with the cursor under a prompt that didn't run it (a shell that
//! sends no `D`).

use super::Crosswords;
use crate::ansi::CursorShape;
use crate::config::colors::AnsiColor;
use crate::crosswords::grid::row::SemanticPrompt;
use crate::crosswords::grid::{Dimensions, Grid, GridSquare};
use crate::crosswords::pos::{
    CharsetIndex, Charsets, Column, Line, Pos, StandardCharset,
};
use crate::crosswords::square::{ContentTag, Hyperlink, SemanticContent, Square, Wide};
use crate::crosswords::style::{Style, StyleFlags, StyleId};
use crate::crosswords::Mode;
use crate::event::EventListener;
use smallvec::SmallVec;
use std::fmt::Write as _;
use std::io;

/// How much a streaming [`Crosswords::format_to`] buffers before writing
/// to its sink: a few dozen rows of styled text, small enough to stay in
/// cache, large enough that the sink sees few writes.
const CHUNK: usize = 64 * 1024;

/// Serialization target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emit {
    /// Plain UTF-8 text, no attributes.
    Plain,
    /// VT/ANSI escape sequences (SGR + positioning): a restore snapshot.
    Vt,
}

/// Options for [`Crosswords::format`].
#[derive(Debug, Clone, Copy)]
pub struct FormatOptions {
    pub emit: Emit,
    /// Trim trailing whitespace on each row and drop trailing blank rows.
    pub trim: bool,
    /// Include the scrollback above the screen.
    pub scrollback: bool,
    /// `Vt`: write a soft-wrapped line as one line and let the client wrap
    /// it, so it stays soft-wrapped there (and reflows on resize), instead
    /// of a hard line break per row. `Plain` always joins them.
    pub unwrap: bool,
    /// `Vt`: OSC 8 around linked cells.
    pub hyperlinks: bool,
    /// `Vt`: the terminal's state after the content (see the module docs),
    /// and the primary screen under an active alt screen. Without it only
    /// the cursor's position and visibility are restored.
    pub state: bool,
    /// `Vt`: the colors programs set (OSC 4 palette entries, OSC 10/11/12
    /// foreground, background and cursor). Off in every preset: a client
    /// keeps its own theme. A checkpoint (a terminal rebuilt in place of
    /// this one, such as after a server restart) wants them.
    pub palette: bool,
}

impl FormatOptions {
    /// The visible screen as text.
    pub fn plain() -> Self {
        Self {
            emit: Emit::Plain,
            trim: true,
            scrollback: false,
            unwrap: true,
            hyperlinks: false,
            state: false,
            palette: false,
        }
    }

    /// The visible screen with its styles, and the cursor.
    pub fn vt() -> Self {
        Self {
            emit: Emit::Vt,
            trim: true,
            scrollback: false,
            unwrap: false,
            hyperlinks: false,
            state: false,
            palette: false,
        }
    }

    /// Everything a fresh terminal of the same size needs to become this
    /// one: see the module docs.
    pub fn snapshot() -> Self {
        Self {
            emit: Emit::Vt,
            trim: true,
            scrollback: true,
            unwrap: true,
            hyperlinks: true,
            state: true,
            palette: false,
        }
    }

    pub fn with_trim(mut self, on: bool) -> Self {
        self.trim = on;
        self
    }

    pub fn with_scrollback(mut self, on: bool) -> Self {
        self.scrollback = on;
        self
    }

    pub fn with_unwrap(mut self, on: bool) -> Self {
        self.unwrap = on;
        self
    }

    pub fn with_hyperlinks(mut self, on: bool) -> Self {
        self.hyperlinks = on;
        self
    }

    pub fn with_state(mut self, on: bool) -> Self {
        self.state = on;
        self
    }

    pub fn with_palette(mut self, on: bool) -> Self {
        self.palette = on;
        self
    }
}

/// The modes a snapshot restores (DECSET numbers), with their bits. Mouse
/// tracking modes are exclusive, so at most one of those is set.
const PRIVATE_MODES: &[(Mode, u16)] = &[
    (Mode::APP_CURSOR, 1),
    (Mode::LINE_WRAP, 7),
    (Mode::MOUSE_REPORT_X10, 9),
    (Mode::MOUSE_REPORT_CLICK, 1000),
    (Mode::MOUSE_DRAG, 1002),
    (Mode::MOUSE_MOTION, 1003),
    (Mode::FOCUS_IN_OUT, 1004),
    (Mode::UTF8_MOUSE, 1005),
    (Mode::SGR_MOUSE, 1006),
    (Mode::ALTERNATE_SCROLL, 1007),
    (Mode::URGENCY_HINTS, 1042),
    (Mode::BRACKETED_PASTE, 2004),
    (Mode::SYNC_UPDATE, 2026),
    (Mode::GRAPHEME_CLUSTER, 2027),
    (Mode::SIXEL_DISPLAY, 80),
    (Mode::SIXEL_PRIV_PALETTE, 1070),
    (Mode::SIXEL_CURSOR_TO_THE_RIGHT, 8452),
];

/// ANSI modes (SM/RM numbers).
const ANSI_MODES: &[(Mode, u16)] = &[(Mode::INSERT, 4), (Mode::LINE_FEED_NEW_LINE, 20)];

/// The charset slots and the intermediate that designates each.
const CHARSETS: [(CharsetIndex, char); 4] = [
    (CharsetIndex::G0, '('),
    (CharsetIndex::G1, ')'),
    (CharsetIndex::G2, '*'),
    (CharsetIndex::G3, '+'),
];

/// The slots of `charsets` that hold DEC line drawing, with their
/// designating intermediates.
fn line_drawing(charsets: &Charsets) -> impl Iterator<Item = (CharsetIndex, char)> + '_ {
    CHARSETS.into_iter().filter(|&(index, _)| {
        charsets[index] == StandardCharset::SpecialCharacterAndLineDrawing
    })
}

/// What a fresh terminal starts with (`Crosswords::new`); a snapshot sets
/// or resets the modes that differ.
fn initial_mode() -> Mode {
    Mode::SHOW_CURSOR
        | Mode::LINE_WRAP
        | Mode::ALTERNATE_SCROLL
        | Mode::URGENCY_HINTS
        | Mode::GRAPHEME_CLUSTER
}

/// The output and what the client has in effect while it's written, so an
/// SGR or OSC 8 goes out only when it changes.
struct Out<'w> {
    s: String,
    /// Where `s` goes when streaming ([`Crosswords::format_to`]): written
    /// out and cleared between rows once it holds [`CHUNK`] bytes. `None`
    /// builds the whole output in `s`.
    sink: Option<&'w mut dyn io::Write>,
    /// How full `s` gets before it goes to the sink.
    chunk: usize,
    /// The sink's first error; nothing more is written after it.
    error: Option<io::Error>,
    style: Style,
    link: Option<Hyperlink>,
    /// The style id (in the grid being written) that `style` came from,
    /// so a run of cells with one style costs an id compare per cell, not
    /// a style lookup and compare. `None` when unknown.
    style_id: Option<StyleId>,
    /// The same for `link`: the extras id it came from.
    link_id: Option<u16>,
    /// OSC 8 is written ([`FormatOptions::hyperlinks`]); without it every
    /// link is none.
    hyperlinks: bool,
    /// The rows used the client's saved cursor (DECSC), so it's set again
    /// after them even where the terminal's is as a fresh one's.
    saved_used: bool,
    /// Cells may have been made in either clustering mode (or the client
    /// has the other one): see [`Out::mode_of`].
    mixed_modes: bool,
    /// Grapheme clustering (mode 2027) in the client while rows are
    /// written; a cell made in the other mode is written in that one
    /// ([`cell_mode`]).
    clustering: bool,
    /// OSC 133 is written ([`FormatOptions::state`]): what each cell holds
    /// (prompt, input, output), the rows' prompt marks, and where commands
    /// started.
    semantic: bool,
    /// What the client's next cells hold, and whether a line feed ends its
    /// input (`I`, not `B`).
    content: SemanticContent,
    clear_eol: bool,
    /// The client's command clock runs: a `C` with no `D` after it yet.
    clock: bool,
    /// The `P` that turns the client to prompt content where its cursor
    /// is: that row's mark, which `P` sets. `None` on a row with no mark,
    /// where a `P` would give it one.
    p_kind: SemanticPrompt,
}

impl<'w> Out<'w> {
    fn new(capacity: usize, sink: Option<&'w mut dyn io::Write>) -> Out<'w> {
        Out {
            s: String::with_capacity(capacity),
            sink,
            chunk: CHUNK,
            error: None,
            style: Style::default(),
            link: None,
            style_id: None,
            link_id: None,
            hyperlinks: true,
            saved_used: false,
            mixed_modes: true,
            clustering: true,
            semantic: false,
            content: SemanticContent::Output,
            clear_eol: false,
            clock: false,
            p_kind: SemanticPrompt::None,
        }
    }

    /// Turn the client to `content` for the cells written next. Input goes
    /// as `I`, whose line feed turns back to output and marks nothing (`B`
    /// would mark the next row a continuation of the prompt); output as
    /// `D`, which reports a command the client's clock runs for as
    /// finished (a `C` here would start one, and flag the prompt above as
    /// having run it). Prompt content stays out of a row with no mark.
    #[inline]
    fn content(&mut self, content: SemanticContent) {
        if !self.semantic || content == self.content {
            return;
        }
        match content {
            SemanticContent::Output => self.end_command(),
            SemanticContent::Input => {
                self.s.push_str("\x1b]133;I\x1b\\");
                self.content = SemanticContent::Input;
                self.clear_eol = true;
            }
            SemanticContent::Prompt => self.mark(self.p_kind),
        }
    }

    /// `P`: the client's row gets mark `kind`, and prompt content follows.
    /// (`A` would tell the client's host a prompt began.)
    fn mark(&mut self, kind: SemanticPrompt) {
        self.s.push_str(match kind {
            SemanticPrompt::None => return,
            SemanticPrompt::Prompt => "\x1b]133;P\x1b\\",
            SemanticPrompt::PromptContinuation => "\x1b]133;P;k=s\x1b\\",
        });
        self.content = SemanticContent::Prompt;
        self.clear_eol = false;
    }

    /// `C`: output follows, the prompt the client's cursor is in ran a
    /// command, and the client's clock starts.
    fn command_start(&mut self) {
        self.s.push_str("\x1b]133;C\x1b\\");
        self.content = SemanticContent::Output;
        self.clear_eol = false;
        self.clock = true;
    }

    /// `D`: output follows, and the client's clock, if it runs, stops.
    fn end_command(&mut self) {
        self.s.push_str("\x1b]133;D\x1b\\");
        self.content = SemanticContent::Output;
        self.clear_eol = false;
        self.clock = false;
    }

    /// Before a line feed onto a row marked `next`: one under prompt
    /// content marks that row a continuation of the prompt, so where it
    /// has no mark, input (as `I`) first, which the line feed ends.
    fn line_feed(&mut self, next: SemanticPrompt) {
        if !self.semantic {
            return;
        }
        if self.content == SemanticContent::Prompt && next == SemanticPrompt::None {
            self.content(SemanticContent::Input);
        }
        if self.content == SemanticContent::Input && self.clear_eol {
            self.content = SemanticContent::Output;
            self.clear_eol = false;
        }
    }

    /// Streaming: write `s` to the sink and clear it once it holds a
    /// chunk. False once the sink failed (stop writing).
    #[inline]
    fn drain(&mut self) -> bool {
        if self.s.len() >= self.chunk {
            self.write_out();
        }
        self.error.is_none()
    }

    #[cold]
    fn write_out(&mut self) {
        if let Some(sink) = self.sink.as_mut() {
            if self.error.is_none() {
                if let Err(e) = sink.write_all(self.s.as_bytes()) {
                    self.error = Some(e);
                }
            }
            self.s.clear();
        }
    }

    /// Streaming: the rest of `s` to the sink, and its first error.
    fn finish(mut self) -> io::Result<()> {
        self.write_out();
        match self.error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// One of `grid`'s cells: its link, its style, then its text.
    #[inline]
    fn cell(&mut self, grid: &Grid<Square>, square: Square, pos: Pos, hyperlinks: bool) {
        self.cell_in(grid, square, pos, hyperlinks, None);
    }

    /// [`cell`](Self::cell), in clustering mode `mode` ([`cell_mode`]) if
    /// the caller knows it already.
    #[inline]
    fn cell_in(
        &mut self,
        grid: &Grid<Square>,
        square: Square,
        pos: Pos,
        hyperlinks: bool,
        mode: Option<bool>,
    ) {
        self.content(square.semantic_content());
        if hyperlinks && self.hyperlinks {
            if square.has_hyperlink() {
                let id = square.extras_id();
                if id.is_none() || id != self.link_id {
                    self.link(cell_link(grid, &square));
                    self.link_id = id;
                }
            } else if self.link.is_some() {
                self.link(None);
            }
        }
        // Background-only cells carry their color inline, not an id.
        let id = matches!(square.content_tag(), ContentTag::Codepoint)
            .then(|| square.style_id());
        if id.is_none() || id != self.style_id {
            let style = grid.style_of(&square);
            // Styles are interned: another id of the grid's is another
            // style, so there's nothing to compare.
            if self.style_id.is_some() && id.is_some() {
                write_sgr_change(&mut self.s, &self.style, &style);
                self.style = style;
            } else {
                self.style(style);
            }
            self.style_id = id;
        }
        if square.has_grapheme() {
            // Combining marks live in the row's marks, and they were
            // joined in one clustering mode or the other.
            let mode = mode.unwrap_or_else(|| self.mode_of(grid, &square, pos));
            self.text(grid, pos, mode);
        } else {
            let c = square.c();
            self.s.push(visible(c));
        }
    }

    /// The clustering mode to write a cell in ([`cell_mode`]): the
    /// client's, when every cell was made in it.
    #[inline]
    fn mode_of(&self, grid: &Grid<Square>, square: &Square, pos: Pos) -> bool {
        if self.mixed_modes {
            cell_mode(grid, square, pos, self.clustering)
        } else {
            self.clustering
        }
    }

    /// A cell's text (base and marks) written in grapheme clustering mode
    /// `mode`: switched to it around the cell where the client's differs.
    #[inline]
    fn text(&mut self, grid: &Grid<Square>, pos: Pos, mode: bool) {
        let switch = mode != self.clustering;
        if switch {
            self.s
                .push_str(if mode { "\x1b[?2027h" } else { "\x1b[?2027l" });
        }
        for c in grid.cell_text(pos) {
            self.s.push(visible(c));
        }
        if switch {
            self.s
                .push_str(if mode { "\x1b[?2027l" } else { "\x1b[?2027h" });
        }
    }

    fn style(&mut self, style: Style) {
        self.style_id = None;
        if style != self.style {
            write_sgr_change(&mut self.s, &self.style, &style);
            self.style = style;
        }
    }

    fn link(&mut self, link: Option<Hyperlink>) {
        self.link_id = None;
        let link = link.filter(|_| self.hyperlinks);
        if link == self.link {
            return;
        }
        if self.link.is_some() {
            self.s.push_str("\x1b]8;;\x1b\\");
        }
        if let Some(link) = &link {
            // Ids rio made up for a link that came without one stay
            // implicit, so the client makes up its own.
            if link.has_implicit_id() {
                let _ = write!(self.s, "\x1b]8;;{}\x1b\\", link.uri());
            } else {
                let _ = write!(self.s, "\x1b]8;id={};{}\x1b\\", link.id(), link.uri());
            }
        }
        self.link = link;
    }

    /// Back to no link and the default style.
    fn plain(&mut self) {
        self.link(None);
        self.unstyled();
    }

    /// Back to the default style, the link left as it is: what's written
    /// next sets its own, and the pen's comes last. Closed and opened
    /// again, a link made up an id for would get a new one, and be a
    /// link of its own.
    fn unstyled(&mut self) {
        self.style_id = None;
        if self.style != Style::default() {
            self.s.push_str("\x1b[0m");
            self.style = Style::default();
        }
    }
}

/// Whether `row[at]` is half of a wide character whose other half is gone:
/// a spacer with no wide character before it, or a wide character with no
/// spacer after it (the last column has no room for one).
fn broken_half(row: &[Square], at: usize) -> bool {
    let square = row[at];
    if square.is_spacer() {
        at == 0 || !row[at - 1].is_wide()
    } else if square.is_wide() {
        at + 1 >= row.len() || !row[at + 1].is_spacer()
    } else {
        false
    }
}

/// Whether the client gets a wide character at `row[at]` (on `line` of
/// `grid`) from the rows written (see `write_rows`): a wide character with
/// its second half after it, or a character it gives two columns in a
/// narrow cell with an orphaned second half after it, which it then takes.
fn written_wide(
    grid: &Grid<Square>,
    row: &[Square],
    line: i32,
    at: usize,
    clustering: bool,
) -> bool {
    let square = row[at];
    let next_spacer = at + 1 < row.len() && row[at + 1].is_spacer();
    match square.wide() {
        Wide::Wide => next_spacer,
        Wide::Narrow => {
            next_spacer
                && squeezed(grid, &square, Pos::new(Line(line), Column(at)), clustering)
        }
        _ => false,
    }
}

/// What a cell's character is written as: a cell never written is a
/// blank, and so is one holding a control character (the `\t` a tab
/// leaves where it started), which written raw would move the client's
/// cursor instead of filling the cell.
#[inline]
fn visible(c: char) -> char {
    if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) {
        ' '
    } else {
        c
    }
}

fn cell_link(grid: &Grid<Square>, square: &Square) -> Option<Hyperlink> {
    if !square.has_hyperlink() {
        return None;
    }
    grid.extras_table
        .get(square.extras_id()?)
        .and_then(|e| e.hyperlink.clone())
}

impl<U: EventListener> Crosswords<U> {
    /// Serialize the terminal using `opts`.
    pub fn format(&self, opts: FormatOptions) -> String {
        match opts.emit {
            Emit::Plain => self.format_plain(opts),
            Emit::Vt => self.format_vt(opts),
        }
    }

    /// Serialize the terminal using `opts` into `w`, a chunk at a time
    /// (about 64 KiB): the same bytes [`format`](Self::format) returns,
    /// without building them all in one `String` first (which grows to
    /// the whole output, 15 MB for a big history, and is copied each time
    /// it does). Stops at `w`'s first error and returns it. [`Emit::Plain`]
    /// is built whole, then written.
    ///
    /// The caller holds whatever guards `self` (the terminal's lock) until
    /// this returns, `w`'s writes included, so give it a sink that never
    /// waits on anyone: a `Vec<u8>` kept between snapshots (cleared, not
    /// dropped, so its capacity is reused), a file, a pipe with room. Not
    /// a client's socket: a slow client would stall the PTY reader, and
    /// the program behind it. Format under the lock, then send after
    /// releasing it, from another thread if need be.
    pub fn format_to<W: io::Write>(
        &self,
        opts: FormatOptions,
        w: &mut W,
    ) -> io::Result<()> {
        self.stream(opts, w, CHUNK)
    }

    fn stream(
        &self,
        opts: FormatOptions,
        w: &mut dyn io::Write,
        chunk: usize,
    ) -> io::Result<()> {
        match opts.emit {
            Emit::Plain => w.write_all(self.format_plain(opts).as_bytes()),
            Emit::Vt => {
                let mut out = Out::new(chunk + chunk / 4, Some(w));
                out.chunk = chunk;
                self.write_vt(&mut out, opts);
                out.finish()
            }
        }
    }

    /// [`snapshot_formatted`](Self::snapshot_formatted) into `w`, a chunk
    /// at a time: see [`format_to`](Self::format_to).
    pub fn snapshot_to<W: io::Write>(&self, w: &mut W) -> io::Result<()> {
        self.format_to(FormatOptions::snapshot(), w)
    }

    /// The visible screen as a VT/ANSI byte blob (vt100 `contents_formatted`
    /// equivalent): clear + home, cells with SGR, then the cursor restored.
    pub fn contents_formatted(&self) -> Vec<u8> {
        self.format(FormatOptions::vt()).into_bytes()
    }

    /// VT bytes that turn a fresh terminal of the same size (and enough
    /// scrollback) into this one: [`FormatOptions::snapshot`].
    ///
    /// It walks the whole scrollback under `&self`, so a caller that takes
    /// the terminal's lock for it holds that lock, and the PTY reader
    /// waits, for the whole walk: about 1.1 ms for 10k lines of styled
    /// 120-column history, and about 13 ms when every cell has a color of
    /// its own (`benches/vt_snapshot.rs`). Take it where output can wait
    /// that long, not on the render path.
    pub fn snapshot_formatted(&self) -> Vec<u8> {
        self.format(FormatOptions::snapshot()).into_bytes()
    }

    fn format_plain(&self, opts: FormatOptions) -> String {
        let rows = self.screen_lines();
        let cols = self.columns();
        if rows == 0 || cols == 0 {
            return String::new();
        }
        let top = if opts.scrollback {
            -(self.grid.history_size() as i32)
        } else {
            0
        };
        let start = Pos::new(Line(top), Column(0));
        let end = Pos::new(Line(rows as i32 - 1), Column(cols - 1));
        self.bounds_to_string(start, end)
    }

    fn format_vt(&self, opts: FormatOptions) -> String {
        // Lines of text run about half the width in escapes and glyphs.
        let lines = self.screen_lines()
            + if opts.scrollback {
                self.grid.history_size()
            } else {
                0
            };
        let mut out = Out::new(lines * (self.columns() / 2 + 8), None);
        self.write_vt(&mut out, opts);
        shrink_slack(&mut out.s);
        out.s
    }

    fn write_vt(&self, out: &mut Out, opts: FormatOptions) {
        if self.screen_lines() == 0 || self.columns() == 0 {
            return;
        }
        out.hyperlinks = opts.hyperlinks;
        // (Without the state, the client's own: a fresh one's is on.)
        out.clustering = !opts.state || self.mode.contains(Mode::GRAPHEME_CLUSTER);
        out.mixed_modes = self.clustering_changed
            || out.clustering != self.mode.contains(Mode::GRAPHEME_CLUSTER);
        out.semantic = opts.state;
        // Reset, home, clear so the snapshot renders on a fresh client.
        // (ED 0 from the top, not ED 2: on the primary screen that scrolls
        // the screen into the history, one blank row even when there's
        // nothing on it, which clearing the history then counts as lost.)
        out.s.push_str("\x1b[0m");
        let primary = if self.mode.contains(Mode::ALT_SCREEN) {
            &self.inactive_grid
        } else {
            &self.grid
        };
        if primary.screen_lines() > 1 && opts.state && primary.semantic.seen {
            out.s.push_str("\x1b[2H");
            seen(out, primary);
        }
        // Where the source has lost rows off its history's top, so has the
        // copy: rio's ED 2 scrolls a blank row into the history, and
        // clearing the history (below) counts it lost. (A prompt whose
        // first row went with them reads as cut short.)
        let lost = opts.state && opts.scrollback && primary.lines_evicted() > 0;
        out.s.push_str(if lost {
            "\x1b[H\x1b[2J"
        } else {
            "\x1b[H\x1b[J"
        });
        if opts.scrollback {
            out.s.push_str("\x1b[3J");
        }
        // Grapheme clustering decides how the rows' characters are split
        // into cells and how wide each is: set before them (the other
        // modes come after, see `write_state`). A cell made while it was
        // the other way is written in that way (`cell_mode`).
        if opts.state && !self.mode.contains(Mode::GRAPHEME_CLUSTER) {
            out.s.push_str("\x1b[?2027l");
        }

        if opts.palette {
            self.write_palette(out);
        }

        let alt = opts.state && self.mode.contains(Mode::ALT_SCREEN);
        if !alt {
            if opts.state {
                self.write_alt_state(out);
            }
            self.write_rows(out, &self.grid, opts);
            if opts.state {
                out.unstyled();
                self.write_state(out);
            } else {
                out.plain();
                self.push_cursor(&mut out.s);
            }
            return;
        }

        // An alt-screen program runs: the primary screen first, with its
        // cursor where the program found it (where leaving the alt screen
        // puts it back), then the alt screen over it.
        let primary = &self.inactive_grid;
        self.write_rows(out, primary, opts);
        out.plain();
        write_keyboard_stack(
            &mut out.s,
            &self.inactive_keyboard_mode_stack,
            self.inactive_keyboard_mode_idx,
        );
        // Entering the alt screen saves origin mode with the cursor, and
        // leaving restores it: set it as it was saved, and reset it once
        // in (no region is set yet, so the cursor's row is the screen's).
        if primary.saved_origin {
            out.s.push_str("\x1b[?6h");
        }
        let at = primary.cursor.pos;
        self.place_cursor(
            out,
            primary,
            (at.row.0, at.col.0),
            0,
            primary.cursor.should_wrap,
        );
        // Its pending wrap's rewrite cleared the row's soft wrap: write
        // the next row's first cell over itself to wrap again, and come
        // back through the saved cursor (entering the alt screen saves it
        // anew, so borrowing it costs nothing).
        let rows = primary.screen_lines() as i32;
        let row = at.row.0;
        if primary.cursor.should_wrap
            && row + 1 < rows
            && primary[Line(row)][Column(primary.columns() - 1)].wrapline()
        {
            // (Restoring brings back the link open when saved.)
            let link = out.link.clone();
            out.s.push_str("\x1b7");
            // (On down the rows that wrap where needed: see `rewrap`.)
            let mut row = row;
            loop {
                let reaches = write_wrapping(out, primary, row);
                row += 1;
                if !reaches
                    || row + 1 >= rows
                    || !primary[Line(row)][Column(primary.columns() - 1)].wrapline()
                {
                    break;
                }
            }
            out.plain();
            out.s.push_str("\x1b8");
            out.link = link;
            out.link_id = None;
        }
        // Its semantic state, and a command's clock, before the alt
        // screen (whose own starts afresh) is entered.
        let running = self.command_started_at.is_some();
        finish_semantic(out, primary, running);
        // Its pen too (what leaving the alt screen goes back to writing
        // with). Entering the alt screen clears it with that pen, so clear
        // it again with none.
        // So are its charsets; the alt screen's cursor starts as a copy,
        // so its own go back to ASCII until its rows are written.
        out.style(primary.cursor.pending_style);
        out.link(cell_link(primary, &primary.cursor.template));
        for (_, intro) in line_drawing(&primary.cursor.charsets) {
            let _ = write!(out.s, "\x1b{intro}0");
        }
        out.s.push_str("\x1b[?1049h");
        // (Which saved the cursor anew: the primary rows' use of it is
        // over.)
        out.saved_used = false;
        if primary.saved_origin {
            out.s.push_str("\x1b[?6l");
        }
        for (_, intro) in line_drawing(&primary.cursor.charsets) {
            let _ = write!(out.s, "\x1b{intro}B");
        }
        out.plain();
        out.content = SemanticContent::Output;
        out.clear_eol = false;
        seen(out, &self.grid);
        out.s.push_str("\x1b[H\x1b[2J");
        self.write_rows(out, &self.grid, opts.with_scrollback(false));
        out.unstyled();
        self.write_state(out);
    }

    /// What the alt screen keeps while the primary one is in use: its kitty
    /// keyboard flags and its saved cursor (DECSC), which the next alt
    /// session starts with. Its contents go: entering it clears them. Set
    /// on a visit to it before anything else is written (leaving it puts
    /// back the cursor entering saved, the home position).
    fn write_alt_state(&self, out: &mut Out) {
        let alt = &self.inactive_grid;
        let saved = &alt.saved_cursor;
        let saved_link = cell_link(alt, &saved.template);
        let keyboard = self.inactive_keyboard_mode_idx != 0
            || self.inactive_keyboard_mode_stack.iter().any(|&f| f != 0);
        let cursor = saved.pos != Pos::default()
            || saved.pending_style != Style::default()
            || saved_link.is_some()
            || line_drawing(&saved.charsets).next().is_some()
            || saved.should_wrap
            || alt.saved_origin;
        if !keyboard && !cursor {
            return;
        }
        // (What a visit leaves in the alt screen's semantic state goes
        // with its contents on the next.)
        let semantic = std::mem::replace(&mut out.semantic, false);
        // Leaving restores the pen (its link too) that entering saved.
        let (style, link) = (out.style, out.link.clone());
        out.s.push_str("\x1b[?1049h");
        write_keyboard_stack(
            &mut out.s,
            &self.inactive_keyboard_mode_stack,
            self.inactive_keyboard_mode_idx,
        );
        if cursor {
            if alt.saved_origin {
                out.s.push_str("\x1b[?6h");
            }
            let at = (saved.pos.row.0, saved.pos.col.0);
            self.place_cursor(out, alt, at, 0, saved.should_wrap);
            self.save_cursor(out, saved, saved_link);
            if alt.saved_origin {
                out.s.push_str("\x1b[?6l");
            }
        }
        out.s.push_str("\x1b[?1049l");
        (out.style, out.style_id) = (style, None);
        (out.link, out.link_id) = (link, None);
        out.semantic = semantic;
    }

    /// The rows of `grid` (its history too with `opts.scrollback`), from
    /// the client's home position down.
    fn write_rows(&self, out: &mut Out, grid: &Grid<Square>, opts: FormatOptions) {
        let rows = grid.screen_lines() as i32;
        let cols = grid.columns();
        let history = if opts.scrollback {
            grid.history_size() as i32
        } else {
            0
        };
        let top = -history;
        // With history above, every screen row is written, blank ones
        // too: the screen must end up on the client's screen and the
        // history above it. Without, trailing blank rows can go.
        let last = if history > 0 || !opts.trim {
            Some(rows - 1)
        } else {
            (0..rows).rev().find(|&line| {
                row_last_col(grid, line, cols, true, opts.hyperlinks, opts.state)
                    .is_some()
                    // A blank row's prompt mark and soft wrap are worth
                    // keeping too.
                    || (opts.state && grid[Line(line)].semantic_prompt != SemanticPrompt::None)
                    || (opts.unwrap
                        && line + 1 < rows
                        && grid[Line(line)][Column(cols - 1)].wrapline())
            })
        };
        let Some(mut last) = last else { return };
        let last_col = Column(cols - 1);
        // A row kept that wraps onto a trimmed one keeps that one too, so
        // the wrap comes along (as a blank, below).
        while opts.unwrap && last + 1 < rows && grid[Line(last)][last_col].wrapline() {
            last += 1;
        }
        let mut wrapped = false;
        // The row before ended in the blank a wide character left, which
        // the client makes itself (it isn't waiting to wrap after it).
        let mut lead_skipped = false;
        // What this call writes starts here: an alt screen's rows follow
        // the primary's in the same buffer.
        let start = out.s.len();

        for line in top..=last {
            // Once a few rows are written, reserve what all of them will
            // take at that rate: one move of the buffer, not a doubling's
            // worth when the rows are heavier than estimated.
            if out.sink.is_some() {
                if !out.drain() {
                    return;
                }
            } else if line == top + 64 {
                let per_row = (out.s.len() - start) / 64 + 1;
                let left = (last - line + 1) as usize;
                out.s.reserve(per_row * left + per_row * left / 16);
            }
            let row = &grid[Line(line)];
            // A soft wrap is left to the client: the full row's pending
            // wrap makes it wrap at the next character.
            let wraps = opts.unwrap && line < last && row[last_col].wrapline();
            let end = if wraps {
                Some(cols - 1)
            } else {
                row_last_col(grid, line, cols, opts.trim, opts.hyperlinks, opts.state)
            };
            let mark = row.semantic_prompt;
            // A `P` before the client's cursor gets onto this row (it waits
            // to wrap at the end of the last) would mark that one.
            out.p_kind = match mark {
                SemanticPrompt::None => SemanticPrompt::None,
                _ if wrapped => grid[Line(line - 1)].semantic_prompt,
                _ => mark,
            };
            let first_kind = out.p_kind;
            if wrapped && end.is_none() {
                // Wrapped onto a blank row: one blank makes the client
                // wrap, erased again where the cell was never written.
                out.plain();
                out.content(SemanticContent::Output);
                out.s.push(' ');
                if row[Column(0)].is_empty() {
                    out.s.push_str("\x08\x1b[X");
                }
            }
            let continues = wrapped;
            wrapped = wraps;
            // The client waits to wrap after the row above (it wrapped,
            // and its last cell was written): this row's first character
            // wraps it.
            let wraps_in = continues && !lead_skipped;
            let mut wrap_pending = wraps_in;
            lead_skipped = false;
            if let Some(end) = end {
                // The client wrapped onto this row at its first character,
                // and a wrap at the bottom scrolls in a row filled with the
                // pen of the moment, which no reset before a line break can
                // spare: where that pen shows on a blank, the cells never
                // written are blanked again.
                let first = if row[Column(0)].is_spacer() { 1 } else { 0 };
                let filled =
                    continues && grid.style_of(&row[Column(first)]).renders_on_blank();
                let cells = &row[..][..=end];
                let mut col = 0;
                // Where in the output the last cell an ASCII run wrote ends
                // (as long as nothing came after it): a cell the client
                // would join to it takes it back, to write the two right to
                // left.
                let mut ascii_tail = None;
                // The mode of the cell a run looked at last, which is the
                // next one the loop takes where the run stopped before it.
                let mut looked: Option<(usize, bool)> = None;
                // A cell's width in the client, written as a pair or alone.
                let width = |p: usize| {
                    if cells[p].is_wide()
                        && p + 1 < cols
                        && row[Column(p + 1)].is_spacer()
                    {
                        2
                    } else {
                        1
                    }
                };
                while col < cells.len() {
                    if col > 0 {
                        out.p_kind = mark;
                    }
                    // Most cells are ASCII in the style already written,
                    // with no link to close: copy the run of them as bytes.
                    // With a link open, ones in that link (by its id).
                    let link = match (&out.link, out.link_id) {
                        (None, _) => Some(None),
                        (Some(_), Some(id)) => Some(Some(id)),
                        (Some(_), None) => None,
                    };
                    // (Such a run holds output only.)
                    let output = out.content == SemanticContent::Output;
                    if let (Some(id), Some(link), true) = (out.style_id, link, output) {
                        let run = ascii_run(&mut out.s, &cells[col..], id, link);
                        if run > 0 {
                            col += run;
                            ascii_tail = Some(out.s.len());
                            wrap_pending = false;
                        }
                        if col == cells.len() {
                            break;
                        }
                        if col > 0 {
                            out.p_kind = mark;
                        }
                    }
                    let mut at = col;
                    // A run of cells never written, with something after
                    // it, is stepped over (CUF): written as blanks it
                    // would be written cells, and close the link open
                    // around it. First on a row the client wraps onto,
                    // one blank wraps it; that one, or the run on a row
                    // the client filled with its pen, is erased (in no
                    // style).
                    if cells[col].is_default() {
                        let n =
                            cells[col..].iter().take_while(|s| s.is_default()).count();
                        if col + n < cells.len() {
                            let wraps_here = wrap_pending && at == 0;
                            if wraps_here || filled {
                                if out.style.renders_on_blank() {
                                    out.s.push_str("\x1b[0m");
                                    out.style = Style::default();
                                    out.style_id = None;
                                }
                                if wraps_here {
                                    // (Under prompt content the wrap
                                    // would mark this row.)
                                    out.content(SemanticContent::Output);
                                    out.s.push_str(" \x08");
                                }
                                let _ = write!(out.s, "\x1b[{n}X");
                            }
                            if n == 1 {
                                out.s.push_str("\x1b[C");
                            } else {
                                let _ = write!(out.s, "\x1b[{n}C");
                            }
                            col += n;
                            wrap_pending = false;
                            continue;
                        }
                    }
                    col += 1;
                    let mut pos = Pos::new(Line(line), Column(at));
                    let mut mode = match looked {
                        Some((col, mode)) if col == at => mode,
                        _ => out.mode_of(grid, &cells[at], pos),
                    };
                    // Joined to the ASCII cell just written: take it back.
                    // (That cell is one ASCII character, as written:
                    // whether this one's first joins it is one step of the
                    // break rules, not `would_join`'s walk.)
                    if ascii_tail == Some(out.s.len()) && {
                        let first = cells[at].c();
                        first > '\u{ff}'
                            && if mode {
                                use crate::grapheme_lut::{
                                    class_of, is_break_lut, start_state,
                                };
                                let before = class_of(visible(cells[at - 1].c()));
                                !is_break_lut(
                                    before,
                                    class_of(first),
                                    &mut start_state(before),
                                )
                            } else {
                                crate::codepoint_width::codepoint_width(first as u32)
                                    == Some(0)
                            }
                    } {
                        out.s.pop();
                        at -= 1;
                        // (If it was the first, it wrapped the client: no
                        // longer.)
                        if at == 0 {
                            wrap_pending = wraps_in;
                            out.p_kind = first_kind;
                        }
                        col = at + 1;
                        pos = Pos::new(Line(line), Column(at));
                        mode = out.clustering;
                    }
                    ascii_tail = None;
                    let square = cells[at];
                    // (Squeezed in one mode, a cluster the other one makes
                    // the same is written in that one: one made where
                    // nothing widens, in one column.)
                    let no_fit;
                    (mode, no_fit) = fitting_mode(grid, &square, pos, mode);
                    // Past the row's first cell, which may wrap the client,
                    // one that is whole and that the next one doesn't join
                    // is written as it is.
                    let next = at + width(at);
                    let whole = match square.wide() {
                        Wide::Narrow => !no_fit,
                        Wide::Wide => next == at + 2,
                        _ => false,
                    };
                    let joined = |next: usize| {
                        let next_pos = Pos::new(Line(line), Column(next));
                        may_join(&cells[next])
                            && would_join(
                                grid,
                                pos,
                                next_pos,
                                out.mode_of(grid, &cells[next], next_pos),
                            )
                    };
                    if at > 0 && whole && !(next < cells.len() && joined(next)) {
                        out.cell_in(grid, square, pos, opts.hyperlinks, Some(mode));
                        col = next;
                        wrap_pending = false;
                        continue;
                    }
                    // The first cell of a row wrapped onto, which the
                    // client would join to the row above's last one: wrap
                    // with a blank, which joins nothing, come back and
                    // erase it (ECH: as never written, nothing joins it
                    // either).
                    // (In the cell's style, as the character itself would
                    // wrap: a wrap at the bottom fills the row it scrolls
                    // in with it, which the EL below goes by.)
                    let wrap_blank = |out: &mut Out| {
                        // (And its content: the wrap marks the row by it.)
                        out.content(square.semantic_content());
                        out.style(grid.style_of(&square));
                        out.s.push_str(" \x1b[D\x1b[X");
                        // (The client's cursor is on this row now.)
                        out.p_kind = mark;
                    };
                    if wrap_pending && at == 0 && square.wide() != Wide::LeadingSpacer {
                        let above = &grid[Line(line - 1)][..];
                        let mut before = cols - 1;
                        if before > 0
                            && above[before].is_spacer()
                            && above[before - 1].is_wide()
                        {
                            before -= 1;
                        }
                        if would_join(
                            grid,
                            Pos::new(Line(line - 1), Column(before)),
                            pos,
                            mode,
                        ) {
                            wrap_blank(out);
                            wrap_pending = false;
                        }
                    }
                    // Wide characters, by the cell's half. The client makes
                    // a pair's second half itself, and the blank a wide
                    // character leaves where it didn't fit when one starts
                    // the next row. What it can't make is written as a
                    // blank in the cell's style, which keeps the columns
                    // where they are: half of a pair that lost its other
                    // half (inserting or deleting characters can split
                    // one), that blank where no wide character follows
                    // (overwritten since), and a character it gives two
                    // columns in a narrow cell, unless the cell after it
                    // is the orphaned half it then takes.
                    let blank = match square.wide() {
                        Wide::Narrow => {
                            if no_fit {
                                // A cluster made wide in the last column,
                                // where autowrap was off: written so again.
                                // In one column nothing widens: written as
                                // it comes (it wraps as it did).
                                if at + 1 == cols
                                    && squeezed_cluster(grid, &square, pos, mode)
                                {
                                    if cols > 1 {
                                        out.s.push_str("\x1b[?7l");
                                    }
                                    out.cell(grid, square, pos, opts.hyperlinks);
                                    if cols > 1 {
                                        out.s.push_str("\x1b[?7h");
                                    }
                                    wrap_pending = false;
                                    continue;
                                }
                                let orphan_next =
                                    at + 1 < cols && row[Column(at + 1)].is_spacer();
                                if orphan_next && at + 1 < cells.len() {
                                    col += 1;
                                }
                                !orphan_next
                            } else {
                                false
                            }
                        }
                        Wide::Wide => !(at + 1 < cols && row[Column(at + 1)].is_spacer()),
                        Wide::Spacer => {
                            if at > 0 && row[Column(at - 1)].is_wide() {
                                continue;
                            }
                            true
                        }
                        // Left to the wide character the next row is
                        // written starting with, which wraps and leaves it;
                        // not if the client would join that character to
                        // the cell before this blank instead.
                        Wide::LeadingSpacer => {
                            let next_line = line + 1;
                            let mut leave = false;
                            if next_line < rows {
                                let next_row = &grid[Line(next_line)][..];
                                let next_pos = Pos::new(Line(next_line), Column(0));
                                let next_mode = out.mode_of(grid, &next_row[0], next_pos);
                                let joins = at > 0 && {
                                    let before =
                                        if at >= 2 && row[Column(at - 1)].is_spacer() {
                                            at - 2
                                        } else {
                                            at - 1
                                        };
                                    would_join(
                                        grid,
                                        Pos::new(Line(line), Column(before)),
                                        next_pos,
                                        next_mode,
                                    )
                                };
                                leave =
                                    written_wide(grid, next_row, next_line, 0, next_mode)
                                        && !joins;
                            }
                            if leave {
                                lead_skipped = at + 1 == cols;
                                continue;
                            }
                            true
                        }
                    };
                    // Prompt content first on a row the client wraps onto
                    // from one with no mark: a `P` before the wrap would
                    // mark that one, so once the cell has wrapped it, the
                    // `P` and the cell again. (Not a wide character, whose
                    // rewrite takes the blank it left above.)
                    let again = continues
                        && at == 0
                        && !square.is_wide()
                        && out.semantic
                        && out.p_kind == SemanticPrompt::None
                        && mark != SemanticPrompt::None
                        && square.semantic_content() == SemanticContent::Prompt;
                    if blank {
                        out.content(square.semantic_content());
                        out.link(cell_link(grid, &square));
                        out.style(grid.style_of(&square));
                        out.s.push(' ');
                        wrap_pending = false;
                        if again {
                            out.p_kind = mark;
                            out.mark(mark);
                            out.s.push('\r');
                            col = 0;
                            wrap_pending = false;
                            ascii_tail = None;
                            looked = None;
                        }
                        continue;
                    }
                    // Neighbours the client would join to the cell before
                    // each (as they were written before it): the run is
                    // written from its right end back, so no cell has its
                    // left neighbour yet when written, then on past it.
                    let (mut last, mut last_w) = (at, width(at));
                    while !narrowed_wide(&square) {
                        let next = last + last_w;
                        if next >= cells.len() {
                            break;
                        }
                        let after = cells[next];
                        if !may_join(&after) {
                            break;
                        }
                        let next_pos = Pos::new(Line(line), Column(next));
                        let next_mode = out.mode_of(grid, &after, next_pos);
                        looked = Some((next, next_mode));
                        let last_pos = Pos::new(Line(line), Column(last));
                        if !would_join(grid, last_pos, next_pos, next_mode) {
                            break;
                        }
                        // (A cluster squeezed into the last column is
                        // written with autowrap off, see above.)
                        // (Nor one VS15 narrowed, which written erases the
                        // cell after it, written before it here.)
                        let fits = match after.wide() {
                            Wide::Narrow => {
                                !narrowed_wide(&after)
                                    && !squeezed(grid, &after, next_pos, next_mode)
                                    || (cols > 1
                                        && next + 1 == cols
                                        && squeezed_cluster(
                                            grid, &after, next_pos, next_mode,
                                        ))
                            }
                            Wide::Wide => width(next) == 2,
                            _ => false,
                        };
                        if !fits {
                            break;
                        }
                        last = next;
                        last_w = width(next);
                    }
                    // A run from a row's first cell moves to its end first,
                    // which would lose the wrap onto the row: wrap first
                    // (as above).
                    if wrap_pending && at == 0 && last > at {
                        wrap_blank(out);
                    }
                    wrap_pending = false;
                    if last > at {
                        let _ = write!(out.s, "\x1b[{}C", last - at);
                        // Where the client's cursor is: past the cell
                        // written, or on the last column waiting to wrap,
                        // which is kept through the cells written before
                        // that one (DECSC; each screen's saved cursor is
                        // set after its rows).
                        let mut cursor = last;
                        let mut saved = None;
                        let mut p = last;
                        loop {
                            if cursor > p {
                                let _ = write!(out.s, "\x1b[{}D", cursor - p);
                            }
                            let pp = Pos::new(Line(line), Column(p));
                            let pm = out.mode_of(grid, &cells[p], pp);
                            let narrowed = cells[p].wide() == Wide::Narrow
                                && squeezed(grid, &cells[p], pp, pm);
                            if narrowed {
                                out.s.push_str("\x1b[?7l");
                            }
                            out.cell(grid, cells[p], pp, opts.hyperlinks);
                            if narrowed {
                                out.s.push_str("\x1b[?7h");
                            }
                            let w = width(p);
                            if p + w == cols {
                                out.s.push_str("\x1b7");
                                out.saved_used = true;
                                saved = Some((out.style, out.link.clone()));
                                cursor = cols - 1;
                            } else {
                                cursor = p + w;
                            }
                            if p == at {
                                break;
                            }
                            p = if p >= 2
                                && cells[p - 1].is_spacer()
                                && cells[p - 2].is_wide()
                            {
                                p - 2
                            } else {
                                p - 1
                            };
                        }
                        let end = last + last_w;
                        match saved {
                            Some((style, link)) => {
                                // Restoring brings back the pen it saved.
                                out.s.push_str("\x1b8");
                                out.style = style;
                                out.style_id = None;
                                out.link = link;
                                out.link_id = None;
                            }
                            None => {
                                let _ = write!(out.s, "\x1b[{}C", end - cursor);
                            }
                        }
                        col = end;
                        continue;
                    }
                    out.cell_in(grid, square, pos, opts.hyperlinks, Some(mode));
                    if again {
                        out.p_kind = mark;
                        out.mark(mark);
                        out.s.push('\r');
                        col = 0;
                        wrap_pending = false;
                        ascii_tail = None;
                        looked = None;
                    }
                }
                // Where the client filled this row with its pen (above),
                // blank the trimmed rest of it again.
                // (Not where the client's cursor already waits to wrap, as
                // after a wide character that ends the row: EL would erase
                // its second half in some clients.)
                let end_pos = Pos::new(Line(line), Column(end));
                let end_mode = out.mode_of(grid, &row[Column(end)], end_pos);
                let reached = end
                    + if written_wide(grid, &row[..], line, end, end_mode) {
                        2
                    } else {
                        1
                    };
                if filled && reached < cols {
                    out.plain();
                    out.s.push_str("\x1b[K");
                }
            }
            // Its prompt mark (OSC 133), now that the client's cursor is on
            // it, whatever a line feed or wrap under prompt content made
            // it; and where its prompt ran a command, the `C` that flags
            // it (which takes the mark of a row the client has no prompt
            // cells on yet, so it's set again).
            if opts.state {
                out.p_kind = mark;
                out.mark(mark);
                if row.command_start() {
                    out.command_start();
                    out.mark(mark);
                }
            }
            if line < last && !wraps {
                // A newline at the bottom scrolls in a row the client
                // fills with the pen: go plain first if it would show on a
                // blank (a background, inverse, an underline, a strikeout).
                if out.style.renders_on_blank() {
                    out.s.push_str("\x1b[0m");
                    out.style = Style::default();
                    out.style_id = None;
                }
                out.line_feed(grid[Line(line + 1)].semantic_prompt);
                out.s.push_str("\r\n");
            }
        }
    }

    /// Move the client's cursor to `grid`'s row `row`, column `col`; the
    /// client's row is `row - offset` (origin mode's rows start at the
    /// scroll region). With `pending_wrap`, the cell under it is written
    /// again, which puts the client's cursor in the same spot with the same
    /// pending wrap.
    fn place_cursor(
        &self,
        out: &mut Out,
        grid: &Grid<Square>,
        (row, col): (i32, usize),
        offset: i32,
        pending_wrap: bool,
    ) {
        let row = row.clamp(0, grid.screen_lines() as i32 - 1);
        let col = col.min(grid.columns() - 1);
        let to = (row - offset).max(0) + 1;
        if pending_wrap && col + 1 == grid.columns() {
            let line = &grid[Line(row)][..];
            // Under a wide character the cursor is on its second column.
            let pair = line[col].is_spacer() && col > 0 && line[col - 1].is_wide();
            let at = if pair { col - 1 } else { col };
            let square = &line[at];
            let _ = write!(out.s, "\x1b[{to};{}H", at + 1);
            out.p_kind = grid[Line(row)].semantic_prompt;
            out.content(square.semantic_content());
            out.link(cell_link(grid, square));
            out.style(grid.style_of(square));
            // Written as the rows wrote it: half of a split pair, or a
            // double-width character in a narrow cell, is a blank (here at
            // the row's end it would wrap); a cluster made wide there,
            // with autowrap off.
            let pos = Pos::new(Line(row), Column(at));
            let mut mode = out.mode_of(grid, square, pos);
            // The cell to its left is written now: where the client would
            // join this one to it, in the other clustering mode if that
            // one doesn't (and makes the same cell).
            if at > 0 {
                let before = if at >= 2 && line[at - 1].is_spacer() {
                    at - 2
                } else {
                    at - 1
                };
                let left = Pos::new(Line(row), Column(before));
                if would_join(grid, left, pos, mode)
                    && !would_join(grid, left, pos, !mode)
                    && made_same(grid, square, pos, !mode)
                {
                    mode = !mode;
                }
            }
            // (As in `write_rows`.)
            let no_fit;
            (mode, no_fit) = fitting_mode(grid, square, pos, mode);
            // (In one column nothing widens: see `write_rows`.)
            if squeezed_cluster(grid, square, pos, mode) {
                let one = grid.columns() == 1;
                if !one {
                    out.s.push_str("\x1b[?7l");
                }
                out.text(grid, pos, mode);
                if !one {
                    out.s.push_str("\x1b[?7h");
                }
            } else if broken_half(line, at) || no_fit {
                out.s.push(' ');
            } else {
                out.text(grid, pos, mode);
            }
            out.unstyled();
        } else {
            let _ = write!(out.s, "\x1b[{to};{}H", col + 1);
        }
    }

    /// DECSC with `saved`'s pen, link and charsets, at the client's
    /// cursor; then back to a plain pen and ASCII.
    fn save_cursor(
        &self,
        out: &mut Out,
        saved: &crate::crosswords::pos::Cursor<Square>,
        link: Option<Hyperlink>,
    ) {
        out.style(saved.pending_style);
        out.link(link);
        for (_, intro) in line_drawing(&saved.charsets) {
            let _ = write!(out.s, "\x1b{intro}0");
        }
        out.s.push_str("\x1b7");
        for (_, intro) in line_drawing(&saved.charsets) {
            let _ = write!(out.s, "\x1b{intro}B");
        }
        out.unstyled();
    }

    /// The colors programs set: OSC 4 for palette entries, OSC 10/11/12
    /// for the foreground, background and cursor colors.
    fn write_palette(&self, out: &mut Out) {
        use crate::config::colors::{ColorRgb, NamedColor};
        let dynamic = [
            (NamedColor::Foreground, 10),
            (NamedColor::Background, 11),
            (NamedColor::Cursor, 12),
        ];
        let entries = (0..256)
            .map(|i| (i, None))
            .chain(dynamic.map(|(c, n)| (c as usize, Some(n))));
        for (index, osc) in entries {
            let Some(arr) = self.colors[index] else {
                continue;
            };
            let c = ColorRgb::from_color_arr(arr);
            let _ = match osc {
                None => write!(out.s, "\x1b]4;{index};"),
                Some(n) => write!(out.s, "\x1b]{n};"),
            };
            let _ = write!(out.s, "rgb:{:02x}/{:02x}/{:02x}\x1b\\", c.r, c.g, c.b);
        }
    }

    /// The current screen's state, after its rows.
    fn write_state(&self, out: &mut Out) {
        let grid = &self.grid;
        let rows = grid.screen_lines();
        let cols = grid.columns();

        // Tab stops, where a program changed them.
        let defaults = (0..cols).all(|c| self.tabs.tabs[c] == (c % 8 == 0));
        if !defaults {
            out.s.push_str("\x1b[3g");
            for c in (0..cols).filter(|&c| self.tabs.tabs[c]) {
                let _ = write!(out.s, "\x1b[{}G\x1bH", c + 1);
            }
        }

        // A pending wrap is restored by writing the cell under the cursor
        // again, which clears the row's soft wrap (writing a cell does);
        // writing the next row's first cell over itself wraps it again.
        // Done before the scroll region is set, so it scrolls nothing.
        let region = &self.scroll_region;
        // Where that cell is its row's last too (one column, a wide
        // character in two), writing it clears that row's own wrap: on
        // down the rows that wrap, each written over itself.
        let rewrap = |out: &mut Out, row: i32| {
            let wraps = |row: i32| {
                row >= 0
                    && row + 1 < rows as i32
                    && grid[Line(row)][Column(cols - 1)].wrapline()
            };
            let mut row = row;
            while wraps(row) {
                if !write_wrapping(out, grid, row) {
                    break;
                }
                row += 1;
            }
            out.plain();
        };

        // The saved cursor (DECSC): its position (and pending wrap), pen
        // (open link included) and charsets. Saved before the scroll region
        // and origin mode are set, so its position is the screen's. Where
        // it is the cursor itself, with a pending wrap on a row that wraps
        // (what restoring it leaves), it's saved with the cursor below:
        // the re-wrap moves the cursor, and restoring the saved one is
        // what brings it back.
        let saved = &grid.saved_cursor;
        let saved_link = cell_link(grid, &saved.template);
        let cursor = &grid.cursor;
        // In origin mode a CUP reaches only the region's rows; a cursor
        // outside them (DECRC after the region changed can restore one
        // there) is placed as near as it goes, and no cell is rewritten
        // for it.
        let origin = self.mode.contains(Mode::ORIGIN);
        let reachable = !origin || region.contains(&cursor.pos.row);
        let pending = cursor.should_wrap && reachable;
        let together = pending
            && saved.should_wrap
            && saved.pos == cursor.pos
            && grid.saved_origin == origin;
        if !together
            && (out.saved_used
                || saved.pos != Pos::default()
                || saved.pending_style != Style::default()
                || saved_link.is_some()
                || line_drawing(&saved.charsets).next().is_some()
                || saved.should_wrap
                || grid.saved_origin)
        {
            // DECSC saves the whole cursor, a pending wrap and origin mode
            // too. No region is set yet, so with origin mode on the
            // cursor's row is still the screen's.
            if grid.saved_origin {
                out.s.push_str("\x1b[?6h");
            }
            self.place_cursor(
                out,
                grid,
                (saved.pos.row.0, saved.pos.col.0),
                0,
                saved.should_wrap,
            );
            self.save_cursor(out, saved, saved_link.clone());
            if saved.should_wrap {
                rewrap(out, saved.pos.row.0.clamp(0, rows as i32 - 1));
            }
            if grid.saved_origin {
                out.s.push_str("\x1b[?6l");
            }
        }

        // The cursor and the saved one together: placed and saved, the
        // row wrapped again (which moves the cursor), and restored once
        // the region is set. Restoring brings back origin mode too.
        if together {
            if origin {
                out.s.push_str("\x1b[?6h");
            }
            let at = (cursor.pos.row.0, cursor.pos.col.0);
            self.place_cursor(out, grid, at, 0, true);
            self.save_cursor(out, saved, saved_link.clone());
            rewrap(out, cursor.pos.row.0);
        }

        // The scroll region (setting it homes the cursor), then origin
        // mode, then the cursor, which origin mode places in the region.
        let full = region.start == Line(0) && region.end == Line(rows as i32);
        if !full {
            // DECSTBM wants its top above its bottom before the bottom is
            // clamped to the screen, so a region of one row (or none) at
            // the bottom is set with a bottom past the screen, as it was.
            let (top, mut bottom) = (region.start.0 + 1, region.end.0);
            if bottom == rows as i32 && top >= bottom {
                bottom = top + 1;
            }
            let _ = write!(out.s, "\x1b[{top};{bottom}r");
        }
        if origin && !together {
            out.s.push_str("\x1b[?6h");
        }
        // A pending wrap on a row that wraps: rewriting the cell under the
        // cursor would clear the row's wrap. Where a row next to it doesn't
        // wrap, the cursor waits to wrap there instead and moves over with
        // LF or RI, which keep a pending wrap and touch no cell. Clients
        // whose LF and RI drop a pending wrap (xterm, xterm.js) end up on
        // the last column without one: where an LF left the source (the
        // usual way here), that is where they'd be had they read that LF
        // themselves. Getting there without LF takes DECSC and DECRC, and
        // the saved cursor is the client's to keep.
        let offset = if origin { region.start.0 } else { 0 };
        let row = cursor.pos.row.0;
        let wraps = |r: i32| grid[Line(r)][Column(cols - 1)].wrapline();
        let reaches = |r: i32| !origin || region.contains(&Line(r));
        let via = if pending && !together && wraps(row) {
            let above = row - 1;
            let below = row + 1;
            if above >= 0 && !wraps(above) && reaches(above) && row != region.end.0 {
                Some((above, "\n"))
            } else if below < rows as i32
                && !wraps(below)
                && reaches(below)
                && row + 1 != region.start.0
            {
                Some((below, "\x1bM"))
            } else {
                None
            }
        } else {
            None
        };
        match via {
            _ if together => {}
            Some((next_to, mv)) => {
                let at = (next_to, cursor.pos.col.0);
                self.place_cursor(out, grid, at, offset, true);
                if mv == "\n" {
                    out.line_feed(grid[Line(row)].semantic_prompt);
                }
                out.s.push_str(mv);
            }
            None => {
                self.place_cursor(out, grid, (row, cursor.pos.col.0), offset, pending)
            }
        }
        if together {
            out.s.push_str("\x1b8");
            // Restoring brought back the saved pen and charsets: the
            // cursor's own are set below, from ASCII.
            out.style = saved.pending_style;
            out.style_id = None;
            out.link = saved_link;
            out.link_id = None;
            for (_, intro) in line_drawing(&saved.charsets) {
                let _ = write!(out.s, "\x1b{intro}B");
            }
        }

        // What the cells written next hold, and a command still running
        // (OSC 133 `C`, whose `D` the client then reports as finished; its
        // clock starts now).
        finish_semantic(out, grid, self.command_started_at.is_some());

        // Modes (after the cursor: insert mode would shift the rewrite
        // above, and autowrap must still be on for it).
        let initial = initial_mode();
        for &(bit, n) in PRIVATE_MODES {
            let on = self.mode.contains(bit);
            // (Grapheme clustering is set before the rows.)
            if on != initial.contains(bit) && n != 2027 {
                let _ = write!(out.s, "\x1b[?{n}{}", if on { 'h' } else { 'l' });
            }
        }
        for &(bit, n) in ANSI_MODES {
            if self.mode.contains(bit) {
                let _ = write!(out.s, "\x1b[{n}h");
            }
        }
        if self.mode.contains(Mode::APP_KEYPAD) {
            out.s.push_str("\x1b=");
        }

        // Charsets (after every character is written: a designated line
        // drawing set would translate them).
        for (index, intro) in CHARSETS {
            if cursor.charsets[index] == StandardCharset::SpecialCharacterAndLineDrawing {
                let _ = write!(out.s, "\x1b{intro}0");
            }
        }
        if self.active_charset == CharsetIndex::G1 {
            out.s.push('\x0e');
        }

        // Keyboard: the kitty flags stack, and xterm's modifyOtherKeys.
        write_keyboard_stack(
            &mut out.s,
            &self.keyboard_mode_stack,
            self.keyboard_mode_idx,
        );
        if self.modify_other_keys != 0 {
            let _ = write!(out.s, "\x1b[>4;{}m", self.modify_other_keys);
        }

        // The pen: what the program writes next looks like this, and
        // carries the link it left open.
        let template = &cursor.template;
        out.style(cursor.pending_style);
        out.link(cell_link(grid, template));

        // The cursor's style, if a program chose one, and its visibility.
        if !self.cursor_is_default {
            let n = match self.cursor_shape {
                CursorShape::Block => Some(2),
                CursorShape::Underline => Some(4),
                CursorShape::Beam => Some(6),
                CursorShape::Hidden => None,
            };
            if let Some(n) = n {
                let _ = write!(out.s, "\x1b[{} q", n - self.blinking_cursor as u8);
            }
        } else if self.blinking_cursor != self.default_blinking_cursor {
            // The default shape, made to blink (or not) by mode 12.
            out.s.push_str(if self.blinking_cursor {
                "\x1b[?12h"
            } else {
                "\x1b[?12l"
            });
        }
        out.s.push_str(if self.mode.contains(Mode::SHOW_CURSOR) {
            "\x1b[?25h"
        } else {
            "\x1b[?25l"
        });

        // The title and working directory.
        // Straight into the output, without its control characters.
        let mut title = self.title.chars().filter(|c| !c.is_control()).peekable();
        if title.peek().is_some() {
            out.s.push_str("\x1b]2;");
            out.s.extend(title);
            out.s.push_str("\x1b\\");
        }
        if let Some(dir) = self.current_directory.as_ref().and_then(|d| d.to_str()) {
            // The path starts at the (empty) host's slash. Windows keeps a
            // path without it (`C:/...`, from `file:///C:/...`), so there
            // it's put back: `file://C:/...` would read `C:` as the host.
            // Elsewhere a path without one (OSC 9;9 can set any) has no
            // `file://` form that reads back as it; it's left out.
            let slash = dir.starts_with('/');
            if slash || cfg!(windows) {
                out.s.push_str(if slash {
                    "\x1b]7;file://"
                } else {
                    "\x1b]7;file:///"
                });
                percent_encode_path(&mut out.s, dir);
                out.s.push_str("\x1b\\");
            }
        }
    }

    fn push_cursor(&self, out: &mut String) {
        let pos = self.grid.cursor.pos;
        let row = pos.row.0.max(0) + 1;
        let col = pos.col.0 + 1;
        let _ = write!(out, "\x1b[{row};{col}H");
        // Restore cursor visibility (DECTCEM). A screen with a hidden cursor
        // is common while a TUI redraws; without this a restored snapshot
        // would leave a stray cursor on the client until the next output.
        if self.mode.contains(Mode::SHOW_CURSOR) {
            out.push_str("\x1b[?25h");
        } else {
            out.push_str("\x1b[?25l");
        }
    }
}

/// A shell's prompt seen on `grid` at some point (which says commands'
/// output can be told apart), even with no mark left to say so: a `P`
/// that the screen clear after it takes back off its row (one below the
/// top on the primary screen, which ED 0 from the top resets).
fn seen(out: &mut Out, grid: &Grid<Square>) {
    if out.semantic && grid.semantic.seen {
        out.mark(SemanticPrompt::Prompt);
        if out.clock {
            out.command_start();
        } else {
            out.end_command();
        }
    }
}

/// Leave the client's semantic state as `grid`'s: what the cells written
/// next hold, with the client's cursor in place; and with `running`, a
/// command's clock running.
fn finish_semantic(out: &mut Out, grid: &Grid<Square>, running: bool) {
    if !out.semantic {
        return;
    }
    let want = grid.semantic;
    out.p_kind = grid[grid.cursor.pos.row].semantic_prompt;
    if want.content == SemanticContent::Output {
        if running {
            if !out.clock || out.content != SemanticContent::Output {
                out.command_start();
            }
        } else if out.clock || out.content != SemanticContent::Output {
            out.end_command();
        }
        return;
    }
    if running && !out.clock {
        out.command_start();
    } else if !running && out.clock {
        out.end_command();
    }
    match want.content {
        SemanticContent::Input => {
            if out.content != SemanticContent::Input || out.clear_eol != want.clear_eol {
                out.s.push_str(if want.clear_eol {
                    "\x1b]133;I\x1b\\"
                } else {
                    "\x1b]133;B\x1b\\"
                });
                out.content = SemanticContent::Input;
                out.clear_eol = want.clear_eol;
            }
        }
        _ => out.content(SemanticContent::Prompt),
    }
}

/// Give back the buffer's spare room when it's more than an eighth of
/// it: the estimate reserved up front, or its last doubling, would
/// otherwise stay allocated as long as the caller keeps the output.
pub(crate) fn shrink_slack(s: &mut String) {
    if s.capacity() - s.len() > s.len() / 8 {
        s.shrink_to_fit();
    }
}

/// The kitty keyboard flags stack, from the bottom: the bottom entry is set
/// in place (`CSI = flags ; 1 u`), the rest pushed (`CSI > flags u`).
/// The stack is a ring (a push past its depth, or a pop past its bottom,
/// wraps around): one with entries above its top is written as pushes
/// all the way round, ending on the top.
fn write_keyboard_stack(out: &mut String, stack: &[u8], top: usize) {
    let depth = stack.len();
    if stack[top + 1..].iter().all(|&flags| flags == 0) {
        if stack[0] != 0 {
            let _ = write!(out, "\x1b[={};1u", stack[0]);
        }
        for &flags in &stack[1..=top] {
            let _ = write!(out, "\x1b[>{flags}u");
        }
        return;
    }
    // From a fresh stack (top 0), the n-th push writes entry n % depth:
    // the last `depth` of them write every entry and end on `top`.
    for n in 1..=top + depth {
        let _ = write!(out, "\x1b[>{}u", stack[n % depth]);
    }
}

/// A path for a `file://` URL: bytes outside the unreserved set (and `/`,
/// `:`) as `%XX`.
fn percent_encode_path(out: &mut String, path: &str) {
    for b in path.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b':' | b'-' | b'.' | b'_' | b'~')
        {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

/// Write the leading cells of `cells` that are ASCII in style `style`
/// (see [`Square::ascii_in_style`]) as their bytes; how many there were.
/// Into the buffer's spare room, with one capacity check for the run.
#[inline]
fn ascii_run(
    out: &mut String,
    cells: &[Square],
    style: StyleId,
    link: Option<u16>,
) -> usize {
    // SAFETY: only ASCII bytes are written, so `out` stays UTF-8; `set_len`
    // covers exactly the bytes written into the reserved spare room.
    let v = unsafe { out.as_mut_vec() };
    v.reserve(cells.len());
    let spare = v.spare_capacity_mut();
    let mut n = 0;
    for square in cells {
        // Never-written cells are stepped over, not written.
        if square.is_default() {
            break;
        }
        match square.ascii_in(style, link) {
            Some(b) => {
                spare[n].write(b);
                n += 1;
            }
            None => break,
        }
    }
    unsafe { v.set_len(v.len() + n) };
    n
}

/// Plain text's [`ascii_run`]: the leading cells of `cells` that are ASCII
/// in any style, a blank counted in `blank_cells` and written only once a
/// character follows it (so trailing blanks are dropped); how many cells.
#[inline]
pub(crate) fn ascii_text_run(
    out: &mut String,
    cells: &[Square],
    blank_cells: &mut usize,
    had_content: &mut bool,
) -> usize {
    // SAFETY: only ASCII bytes are written, so `out` stays UTF-8; `set_len`
    // covers exactly the bytes written into the reserved spare room.
    let v = unsafe { out.as_mut_vec() };
    v.reserve(*blank_cells + cells.len());
    let spare = v.spare_capacity_mut();
    let mut n = 0;
    let mut blanks = *blank_cells;
    let mut taken = 0;
    for square in cells {
        let Some(b) = square.ascii() else { break };
        taken += 1;
        if b == b' ' {
            blanks += 1;
            continue;
        }
        for slot in &mut spare[n..n + blanks] {
            slot.write(b' ');
        }
        n += blanks;
        blanks = 0;
        spare[n].write(b);
        n += 1;
        *had_content = true;
    }
    unsafe { v.set_len(v.len() + n) };
    *blank_cells = blanks;
    taken
}

/// Rightmost column of `grid`'s row `line` with a non-blank glyph or a
/// style that renders on a blank cell (`Style::renders_on_blank`), or
/// `None` for a row with neither. Fg-only attributes must NOT count as
/// content: `ED`/`EL` reset cells with the full cursor template style, so
/// after `\x1b[31m` + `clear` every blank carries a red fg, and trimming on
/// any non-default style would then emit the whole screen as styled spaces.
/// With `links`, a linked blank is content too: it can still be clicked.
fn row_last_col(
    grid: &Grid<Square>,
    line: i32,
    cols: usize,
    trim: bool,
    links: bool,
    semantic: bool,
) -> Option<usize> {
    if !trim {
        return Some(cols.saturating_sub(1));
    }
    let row = &grid[Line(line)][..];
    (0..cols.min(row.len())).rev().find(|&col| {
        let square = &row[col];
        // Most trailing cells were never written: no lookup for those.
        if square.is_default() {
            return false;
        }
        // A written space is content: rio's reflow counts it.
        square.c() != '\0'
            || (links && square.has_hyperlink())
            || (semantic && square.semantic_content() != SemanticContent::Output)
            || grid.style_of(square).renders_on_blank()
            || square.has_grapheme()
    })
}

/// The grapheme clustering mode (2027) to write a cell in, so the client
/// makes the same cell of its text: `main`, the client's, unless only the
/// other one does (the cell was made in that one: `ESC[?2027l` after a
/// flag, a heart with VS16 kept narrow before `ESC[?2027h`). A cell made
/// the same in neither (squeezed, see [`squeezed`], or made in both) is
/// written where it comes nearest: its text one cell, else one cell
/// without what that mode drops, rather than two cells, which moves every
/// column after it.
fn cell_mode(grid: &Grid<Square>, square: &Square, pos: Pos, main: bool) -> bool {
    if !square.has_grapheme() {
        return main;
    }
    let stored = if square.is_wide() { 2 } else { 1 };
    let rank = |made: Made| match made {
        Made::Whole(width) if width == stored => 3,
        Made::Whole(_) => 2,
        Made::Dropping => 1,
        Made::Split => 0,
    };
    // (Almost always the client's: the other one isn't looked at then.)
    let here = rank(one_cell(grid, pos, main));
    if here == 3 || here >= rank(one_cell(grid, pos, !main)) {
        main
    } else {
        !main
    }
}

/// Whether the client, writing a cell's text in grapheme `clustering`
/// mode (or not), makes the same cell of it: all of it in one cell, as
/// wide as this one. A cell of one codepoint is the same either way.
fn made_same(grid: &Grid<Square>, square: &Square, pos: Pos, clustering: bool) -> bool {
    !square.has_grapheme()
        || one_cell(grid, pos, clustering)
            == Made::Whole(if square.is_wide() { 2 } else { 1 })
}

/// What the client makes of a cell's text written in one clustering mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    /// One cell holding all of it, this wide.
    Whole(usize),
    /// One cell, without some of it (a mark it drops).
    Dropping,
    /// More than one cell.
    Split,
}

/// What the client makes of a cell's text, written in grapheme
/// `clustering` mode (or not), as its input does: each codepoint after
/// the base joins the cell, is dropped, or starts another cell.
fn one_cell(grid: &Grid<Square>, pos: Pos, clustering: bool) -> Made {
    use crate::grapheme_lut::{class_of, is_break_lut, start_state};
    let cps: SmallVec<[char; 8]> = grid.cell_text(pos).collect();
    let base = cps[0];
    if !matches!(crate::codepoint_width::codepoint_width(base as u32), Some(w) if w > 0) {
        return Made::Split;
    }
    let (mut prev, mut last) = (class_of(base), base);
    let mut state = start_state(prev);
    let mut dropping = false;
    for &c in &cps[1..] {
        let width = crate::codepoint_width::codepoint_width(c as u32);
        let selector = matches!(c, '\u{fe0e}' | '\u{fe0f}');
        if clustering {
            let class = class_of(c);
            let mut probe = state;
            let joins = c > '\u{ff}' && !is_break_lut(prev, class, &mut probe);
            if !joins {
                // Without a width it's dropped, with one another cell.
                if width != Some(0) {
                    return Made::Split;
                }
                dropping = true;
            } else if selector && !super::vs_is_valid_base(last, c) {
                // Joined, but a selector after what takes none is dropped.
                dropping = true;
            } else {
                state = probe;
                prev = class;
                last = c;
            }
        } else if width != Some(0) {
            // Without clustering only what has no width joins…
            return Made::Split;
        } else if selector
            && class_of(last) != rio_unicode::grapheme::GraphemeClass::ExtPic as u8
        {
            // …and a selector only after an emoji.
            dropping = true;
        }
    }
    if dropping {
        return Made::Dropping;
    }
    Made::Whole(if clustering {
        let cps: SmallVec<[u32; 8]> = cps.iter().map(|&c| c as u32).collect();
        crate::grapheme_lut::cluster_width(&cps).1 as usize
    } else {
        crate::codepoint_width::codepoint_width(base as u32).unwrap_or(1) as usize
    })
}

/// Write the first cell of the row after `row` over itself, with the
/// client waiting to wrap at `row`'s end: it wraps, which sets `row`'s
/// soft wrap. Where the client would join that cell to the one it wraps
/// from, it wraps with a blank instead, comes back and erases it (ECH:
/// as never written, which nothing joins).
///
/// Whether that cell reaches the row's last column (one column, or a wide
/// character in two), which writing clears that row's own wrap in: the
/// next row's first cell is to be written over itself in turn.
fn write_wrapping(out: &mut Out, grid: &Grid<Square>, row: i32) -> bool {
    let cols = grid.columns();
    let above = &grid[Line(row)][..];
    let before = if cols >= 2 && above[cols - 1].is_spacer() && above[cols - 2].is_wide()
    {
        cols - 2
    } else {
        cols - 1
    };
    let at = Pos::new(Line(row + 1), Column(0));
    let square = grid[at];
    let mark = grid[at.row].semantic_prompt;
    // (A `P` before the wrap would mark the row above.)
    out.p_kind = match mark {
        SemanticPrompt::None => SemanticPrompt::None,
        _ => grid[Line(row)].semantic_prompt,
    };
    let mode = out.mode_of(grid, &square, at);
    if would_join(grid, Pos::new(Line(row), Column(before)), at, mode) {
        out.content(square.semantic_content());
        out.s.push_str(" \x1b[D\x1b[X");
        out.p_kind = mark;
    }
    out.cell(grid, square, at, true);
    // Erased again where it was never written.
    if square.is_empty() {
        out.s.push_str("\x08\x1b[X");
    }
    // Its row's mark set again where the wrap, under prompt content, made
    // it a continuation; and prompt content under a row with no mark: the
    // `P` once the cell has wrapped, and the cell again (as the rows have
    // it).
    let again = out.semantic
        && out.p_kind == SemanticPrompt::None
        && mark != SemanticPrompt::None
        && !square.is_wide()
        && square.semantic_content() == SemanticContent::Prompt;
    out.p_kind = mark;
    if out.content == SemanticContent::Prompt || again {
        out.mark(mark);
    }
    if again {
        out.s.push('\r');
        out.cell(grid, square, at, true);
    }
    let next = &grid[Line(row + 1)][..];
    let width = if cols >= 2 && next[0].is_wide() && next[1].is_spacer() {
        2
    } else {
        1
    };
    // A wide emoji VS15 narrowed erased the cell after it, as the client
    // made a pair of it first: that one over itself too (it reaches the
    // row's end where it ends there).
    if narrowed_wide(&square)
        && cols >= 2
        && !next[1].is_default()
        && !next[1].is_spacer()
    {
        let after = Pos::new(Line(row + 1), Column(1));
        out.cell(grid, next[1], after, true);
        let w = if cols >= 3 && next[1].is_wide() && next[2].is_spacer() {
            2
        } else {
            1
        };
        return 1 + w >= cols;
    }
    width >= cols
}

/// Whether a narrow cell holds what the client, writing its text in
/// grapheme `clustering` mode (or not), gives two columns: a wide
/// character, or a cluster made wide (a flag, an emoji with VS16) where
/// it had no room to widen. Not a wide emoji VS15 made narrow, with
/// clustering (the client narrows it as the terminal did), but where it
/// can't be made: in the last column, where the pair it starts as
/// doesn't fit.
#[inline]
fn squeezed(grid: &Grid<Square>, square: &Square, pos: Pos, clustering: bool) -> bool {
    if square.has_grapheme() {
        !square.is_wide() && cluster_squeezed(grid, square, pos, clustering)
    } else {
        narrowed_wide(square)
    }
}

/// [`squeezed`], for a narrow cell with marks.
fn cluster_squeezed(
    grid: &Grid<Square>,
    square: &Square,
    pos: Pos,
    clustering: bool,
) -> bool {
    let wide_base = narrowed_wide(square);
    let cols = grid.columns();
    if wide_base && cols > 1 && pos.col.0 + 1 == cols {
        return true;
    }
    // A cluster on a narrow base is as wide as that base unless a mark
    // has a width of its own, or is VS16 (`cluster_width`): most marks
    // (an accent) have neither, and need no closer look.
    if !wide_base
        && !grid.marks_at(pos).iter().any(|&m| {
            m == '\u{fe0f}'
                || crate::codepoint_width::codepoint_width(m as u32) != Some(0)
        })
    {
        return false;
    }
    match one_cell(grid, pos, clustering) {
        Made::Whole(width) => width == 2,
        _ => wide_base,
    }
}

/// A narrow cell whose own character is wide: a wide emoji VS15 made
/// narrow (with grapheme clustering). Written, the client makes the pair
/// first, over the next cell, then narrows it and erases that one.
#[inline]
fn narrowed_wide(square: &Square) -> bool {
    let c = square.c() as u32;
    !square.is_wide()
        && c >= 0x80
        && crate::codepoint_width::codepoint_width(c) == Some(2)
}

/// The clustering mode to write a cell in, `mode` unless the cell is
/// [`squeezed`] in it and the other one makes it the same; and whether it
/// is squeezed still.
#[inline]
fn fitting_mode(
    grid: &Grid<Square>,
    square: &Square,
    pos: Pos,
    mode: bool,
) -> (bool, bool) {
    if !squeezed(grid, square, pos, mode) {
        (mode, false)
    } else if square.has_grapheme() && made_same(grid, square, pos, !mode) {
        (!mode, squeezed(grid, square, pos, !mode))
    } else {
        (mode, true)
    }
}

/// A [`squeezed`] cell whose own character is narrow: what made it wide
/// came after it, so written where it can't widen (the last column with
/// autowrap off) it is the same narrow cell.
fn squeezed_cluster(
    grid: &Grid<Square>,
    square: &Square,
    pos: Pos,
    clustering: bool,
) -> bool {
    crate::codepoint_width::codepoint_width(square.c() as u32) != Some(2)
        && squeezed(grid, square, pos, clustering)
}

/// Whether a cell's character can join the cell before it at all: what
/// fits in a byte never continues a cluster. (See [`would_join`].)
#[inline]
fn may_join(square: &Square) -> bool {
    square.c() > '\u{ff}'
}

/// Whether the client, writing `next` right after `at` (it joins a
/// character to the cell before the cursor), would make one cluster of
/// them. Without grapheme `clustering` it joins only a character of no
/// width.
fn would_join(grid: &Grid<Square>, at: Pos, next: Pos, clustering: bool) -> bool {
    use crate::grapheme_lut::{class_of, is_break_lut, start_state};
    // Its first codepoint decides: joined, the rest of it follows.
    if !may_join(&grid[next]) {
        return false;
    }
    let first = grid[next].c();
    if !clustering {
        return crate::codepoint_width::codepoint_width(first as u32) == Some(0);
    }
    // The break rules' state after the cell's text, as the client has it
    // (a cell never written comes as a blank), then one step.
    let mut prev = class_of(visible(grid[at].c()));
    let mut state = start_state(prev);
    for &c in grid.marks_at(at) {
        let class = class_of(c);
        is_break_lut(prev, class, &mut state);
        prev = class;
    }
    !is_break_lut(prev, class_of(first), &mut state)
}

/// Write the SGR sequence for `style` directly into `out`, starting with `0`
/// (reset) then re-applying: styles are fully self-contained. Written inline
/// (no intermediate allocation); call it only when the style actually
/// changes. Colors keep their original named / indexed / rgb form. Also the
/// style emitter for librio's `Surface::serialize`.
pub fn write_sgr(out: &mut String, style: &Style) {
    Sgr::to(out, |sgr| sgr.style(style));
}

/// An SGR sequence written straight into the output's bytes, room for the
/// longest made first: a snapshot can write one for every cell, and then a
/// capacity check per byte that never grows the buffer is all it costs.
struct Sgr<'a> {
    v: &'a mut Vec<u8>,
}

impl Sgr<'_> {
    /// The longest sequence: every attribute, two rgb colors, and an rgb
    /// underline color.
    const MAX: usize = 96;

    #[inline]
    fn to(out: &mut String, f: impl FnOnce(&mut Sgr)) {
        // SAFETY: an `Sgr` writes ASCII only (`str` takes ASCII literals,
        // `num` and `byte` digits and separators), so `out` stays UTF-8.
        let v = unsafe { out.as_mut_vec() };
        v.reserve(Self::MAX);
        let start = v.len();
        f(&mut Sgr { v });
        debug_assert!(out.as_bytes()[start..].is_ascii());
    }

    #[inline]
    fn str(&mut self, s: &'static str) {
        debug_assert!(s.is_ascii());
        self.v.extend_from_slice(s.as_bytes());
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        self.v.push(b);
    }

    /// `n` in decimal, without the formatting machinery.
    #[inline]
    fn num(&mut self, n: u8) {
        if n >= 100 {
            self.byte(b'0' + n / 100);
        }
        if n >= 10 {
            self.byte(b'0' + n / 10 % 10);
        }
        self.byte(b'0' + n % 10);
    }

    fn rgb(&mut self, r: u8, g: u8, b: u8) {
        self.num(r);
        self.byte(b';');
        self.num(g);
        self.byte(b';');
        self.num(b);
    }

    /// `style` in full: a reset, then each attribute and color. Colors keep
    /// their original named / indexed / rgb form.
    fn style(&mut self, style: &Style) {
        use crate::crosswords::style::UnderlineKind;

        self.str("\x1b[0");
        let flags = style.flags;
        if flags.contains(StyleFlags::BOLD) {
            self.str(";1");
        }
        if flags.contains(StyleFlags::DIM) {
            self.str(";2");
        }
        if flags.contains(StyleFlags::ITALIC) {
            self.str(";3");
        }
        match flags.underline_kind() {
            None => {}
            Some(UnderlineKind::Single) => self.str(";4"),
            Some(UnderlineKind::Double) => self.str(";4:2"),
            Some(UnderlineKind::Curly) => self.str(";4:3"),
            Some(UnderlineKind::Dotted) => self.str(";4:4"),
            Some(UnderlineKind::Dashed) => self.str(";4:5"),
        }
        if flags.contains(StyleFlags::SLOW_BLINK) {
            self.str(";5");
        } else if flags.contains(StyleFlags::RAPID_BLINK) {
            self.str(";6");
        }
        if flags.contains(StyleFlags::INVERSE) {
            self.str(";7");
        }
        if flags.contains(StyleFlags::HIDDEN) {
            self.str(";8");
        }
        if flags.contains(StyleFlags::STRIKEOUT) {
            self.str(";9");
        }
        self.color(style.fg, true);
        self.color(style.bg, false);
        self.byte(b'm');

        // Underline color travels as its own sequence; the leading reset
        // already cleared any previous one.
        if let Some(underline) = style.underline_color {
            match underline {
                AnsiColor::Indexed(i) => {
                    self.str("\x1b[58;5;");
                    self.num(i);
                    self.byte(b'm');
                }
                AnsiColor::Spec(rgb) => {
                    self.str("\x1b[58;2;");
                    self.rgb(rgb.r, rgb.g, rgb.b);
                    self.byte(b'm');
                }
                AnsiColor::Named(n) => {
                    // Specials (Foreground = 256 and up) have no palette
                    // index; SGR 58 cannot express them, so leave the
                    // reset's unset underline color rather than emit an
                    // invalid index.
                    if let Ok(idx) = u8::try_from(n as u16) {
                        self.str("\x1b[58;5;");
                        self.num(idx);
                        self.byte(b'm');
                    }
                }
            }
        }
    }

    /// `;` and a color's parameters. Named default fg/bg (256/257) and
    /// specials write nothing: in full form the leading reset covers them.
    fn color(&mut self, color: AnsiColor, fg: bool) {
        match color {
            AnsiColor::Named(named) => {
                let n = named as u16;
                if n <= 7 {
                    self.byte(b';');
                    self.num((if fg { 30 } else { 40 } + n) as u8);
                } else if n <= 15 {
                    self.byte(b';');
                    self.num((if fg { 90 } else { 100 } + (n - 8)) as u8);
                }
            }
            AnsiColor::Indexed(i) => {
                self.str(if fg { ";38;5;" } else { ";48;5;" });
                self.num(i);
            }
            AnsiColor::Spec(rgb) => {
                self.str(if fg { ";38;2;" } else { ";48;2;" });
                self.rgb(rgb.r, rgb.g, rgb.b);
            }
        }
    }

    /// Like `color`, but one the full form leaves to the reset (the
    /// default, and specials with no SGR form) is written as the default
    /// (39 / 49): for a change of colors only, which has no reset.
    fn color_change(&mut self, color: AnsiColor, fg: bool) {
        match color {
            AnsiColor::Named(named) if named as u16 > 15 => {
                self.str(if fg { ";39" } else { ";49" });
            }
            _ => self.color(color, fg),
        }
    }
}

/// The SGR that takes the client from `from` to `to`. When only the
/// colors differ, just those, as the attributes stand; otherwise
/// [`write_sgr`]'s full form.
fn write_sgr_change(out: &mut String, from: &Style, to: &Style) {
    let colors_only =
        to.flags == from.flags && to.underline_color == from.underline_color;
    // Back to no attributes and default colors: `ESC[0m` is the shortest.
    let default = |c: AnsiColor| matches!(c, AnsiColor::Named(n) if n as u16 > 15);
    let plain = to.flags.is_empty()
        && to.underline_color.is_none()
        && default(to.fg)
        && default(to.bg);
    Sgr::to(out, |sgr| {
        if !colors_only || plain {
            sgr.style(to);
            return;
        }
        // ESC, then each color's `;` and parameters; the first `;` becomes
        // the `[`.
        let start = sgr.v.len();
        sgr.byte(0x1b);
        if to.fg != from.fg {
            sgr.color_change(to.fg, true);
        }
        if to.bg != from.bg {
            sgr.color_change(to.bg, false);
        }
        sgr.v[start + 1] = b'[';
        sgr.byte(b'm');
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ansi::CursorShape;
    use crate::crosswords::square::Square;
    use crate::crosswords::{Crosswords, CrosswordsSize};
    use crate::event::{VoidListener, WindowId};
    use crate::performer::handler::Processor;

    fn term(cols: usize, rows: usize) -> Crosswords<VoidListener> {
        Crosswords::new(
            CrosswordsSize::new(cols, rows),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            0,
        )
    }

    fn feed(t: &mut Crosswords<VoidListener>, bytes: &[u8]) {
        let mut p = Processor::default();
        p.advance(t, bytes);
    }

    #[test]
    fn vt_roundtrip_preserves_text_and_style() {
        let mut a = term(20, 4);
        // rapid-blink red "hello", default space, bold-blink-blue "world",
        // then a red-undercurled "curl" on the next line.
        feed(
            &mut a,
            b"\x1b[6;31mhello\x1b[0m \x1b[1;5;34mworld\x1b[0m\r\n\
                      \x1b[4:3;58;2;255;0;0mcurl\x1b[0m",
        );
        let snapshot = a.contents_formatted();

        // The snapshot must carry the colors (index form, not resolved rgb).
        let text = String::from_utf8(snapshot.clone()).unwrap();
        assert!(text.contains("31"), "missing red fg: {text:?}");
        assert!(text.contains("34"), "missing blue fg: {text:?}");

        // Re-parse into a fresh screen; the plain content must match.
        let mut b = term(20, 4);
        feed(&mut b, &snapshot);
        assert_eq!(
            a.format(FormatOptions::plain()),
            b.format(FormatOptions::plain()),
        );

        // And a styled cell round-trips its color. 'w' of "world" is at col 6.
        let sa = *(&a.grid[Line(0)][Column(6)] as &Square);
        let sb = *(&b.grid[Line(0)][Column(6)] as &Square);
        assert_eq!(sa.c(), 'w');
        assert_eq!(sb.c(), 'w');
        assert_eq!(a.grid.style_of(&sa).fg, b.grid.style_of(&sb).fg);
        assert!(b.grid.style_of(&sb).flags.contains(StyleFlags::BOLD));
        assert!(b.grid.style_of(&sb).flags.contains(StyleFlags::SLOW_BLINK));
        let hb = *(&b.grid[Line(0)][Column(0)] as &Square);
        assert!(b.grid.style_of(&hb).flags.contains(StyleFlags::RAPID_BLINK));

        // Underline kind and color survive too. 'c' of "curl" is at (1, 0).
        let cb = *(&b.grid[Line(1)][Column(0)] as &Square);
        assert_eq!(cb.c(), 'c');
        let curl = b.grid.style_of(&cb);
        assert!(curl.flags.contains(StyleFlags::UNDERCURL));
        assert_eq!(
            curl.underline_color,
            Some(AnsiColor::Spec(crate::config::colors::ColorRgb {
                r: 255,
                g: 0,
                b: 0
            }))
        );
    }

    #[test]
    fn vt_roundtrip_preserves_styled_blanks() {
        use crate::config::colors::NamedColor;

        // Red-background trailing spaces after "AB" render, so the trim
        // must keep them.
        let mut a = term(20, 4);
        feed(&mut a, b"AB\x1b[41m   \x1b[0m");
        let snapshot = a.contents_formatted();
        let text = String::from_utf8(snapshot.clone()).unwrap();
        assert!(text.contains("41m"), "missing red bg: {text:?}");

        let mut b = term(20, 4);
        feed(&mut b, &snapshot);
        let sb = *(&b.grid[Line(0)][Column(3)] as &Square);
        assert_eq!(b.grid.style_of(&sb).bg, AnsiColor::Named(NamedColor::Red));

        // A row made only of styled blanks must not be dropped as blank.
        let mut c = term(20, 4);
        feed(&mut c, b"top\r\n\x1b[44m    \x1b[0m");
        let text = String::from_utf8(c.contents_formatted()).unwrap();
        assert!(text.contains("44m"), "styled-blank row dropped: {text:?}");
    }

    #[test]
    fn vt_trims_fg_only_erased_cells() {
        // ED resets cells with the full cursor template, so after
        // `\x1b[31m` + clear every blank carries a red fg. Fg-only
        // attributes render nothing on a blank: the snapshot must trim
        // them, not emit the whole screen as styled spaces.
        let mut a = term(20, 4);
        feed(&mut a, b"\x1b[31mhi\x1b[2J\x1b[H");
        let text = String::from_utf8(a.contents_formatted()).unwrap();
        assert!(
            !text.contains(' '),
            "erased fg-styled blanks not trimmed: {text:?}"
        );
    }

    #[test]
    fn vt_restores_cursor_visibility() {
        // Hidden cursor (as a TUI leaves it mid-draw) must be restored hidden.
        let mut hidden = term(10, 3);
        feed(&mut hidden, b"\x1b[?25l");
        let text = String::from_utf8(hidden.contents_formatted()).unwrap();
        assert!(
            text.contains("\x1b[?25l"),
            "snapshot should hide cursor: {text:?}"
        );
        assert!(!text.contains("\x1b[?25h"));

        // Default (shown) cursor is restored shown.
        let shown = term(10, 3);
        let text = String::from_utf8(shown.contents_formatted()).unwrap();
        assert!(
            text.contains("\x1b[?25h"),
            "snapshot should show cursor: {text:?}"
        );
    }

    #[test]
    fn vt_keeps_zero_width_marks() {
        let mut a = term(10, 2);
        feed(&mut a, "e\u{301}\u{4E2D}\u{302}x".as_bytes());
        let vt = a.format(FormatOptions::vt());
        assert!(vt.contains("e\u{301}\u{4E2D}\u{302}x"), "{vt:?}");

        let mut b = term(10, 2);
        feed(&mut b, vt.as_bytes());
        for col in 0..4 {
            let pos = crate::crosswords::pos::Pos::new(Line(0), Column(col));
            assert_eq!(
                a.grid.cell_text(pos).collect::<String>(),
                b.grid.cell_text(pos).collect::<String>()
            );
        }
    }

    #[test]
    fn plain_and_vt_agree_on_text() {
        let mut a = term(10, 3);
        feed(&mut a, b"abc\r\ndef");
        let plain = a.format(FormatOptions::plain());
        assert!(plain.contains("abc"));
        assert!(plain.contains("def"));
    }
}

/// [`FormatOptions::snapshot`]: a fresh terminal fed the snapshot must be the
/// original, and stay it as both get the same input afterwards.
#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::crosswords::{Crosswords, CrosswordsSize};
    use crate::event::{VoidListener, WindowId};
    use crate::performer::handler::Processor;

    struct T {
        term: Crosswords<VoidListener>,
        parser: Processor,
    }

    impl T {
        fn new(cols: usize, rows: usize) -> T {
            let term = Crosswords::new(
                CrosswordsSize::new(cols, rows),
                CursorShape::Block,
                VoidListener,
                WindowId::from(0),
                0,
                1_000,
            );
            T {
                term,
                parser: Processor::default(),
            }
        }

        fn feed(&mut self, bytes: &[u8]) -> &mut Self {
            self.parser.advance(&mut self.term, bytes);
            self
        }

        /// A fresh terminal of the same size, fed this one's snapshot.
        /// A fresh terminal fed this one's snapshot. Streamed a row at a
        /// time too, which must give the same bytes.
        fn copy(&self) -> T {
            let whole = self.term.snapshot_formatted();
            let mut rows = Vec::new();
            self.term
                .stream(FormatOptions::snapshot(), &mut rows, 1)
                .unwrap();
            assert!(whole == rows, "streamed snapshot differs");
            let mut t = T::new(self.term.columns(), self.term.screen_lines());
            t.feed(&whole);
            t
        }

        /// Text of the history and the screen.
        fn text(&self) -> String {
            self.term
                .format(FormatOptions::plain().with_scrollback(true))
        }

        fn cursor(&self) -> (Pos, bool) {
            (self.term.grid.cursor.pos, self.term.grid.cursor.should_wrap)
        }

        /// Every row's prompt mark, history included.
        fn marks(&self) -> Vec<SemanticPrompt> {
            let grid = &self.term.grid;
            let top = -(grid.history_size() as i32);
            (top..grid.screen_lines() as i32)
                .map(|line| grid[Line(line)].semantic_prompt)
                .collect()
        }

        /// What shell integration (OSC 133) left: each row's cells as
        /// prompt, input or output (`P`, `I`, `.`), its mark and whether
        /// its prompt ran a command; what follows, a command's clock, and
        /// the last command's output as the terminal finds it.
        #[allow(clippy::type_complexity)]
        fn shell(
            &self,
        ) -> (
            Vec<(String, SemanticPrompt, bool)>,
            crate::crosswords::semantic::SemanticState,
            bool,
            Option<crate::crosswords::semantic::CommandOutput>,
        ) {
            let grid = &self.term.grid;
            let mut grids = vec![grid];
            // (The primary screen under the alt one too.)
            if self.term.mode().contains(Mode::ALT_SCREEN) {
                grids.push(&self.term.inactive_grid);
            }
            let mut rows = Vec::new();
            for g in grids {
                let top = -(g.history_size() as i32);
                rows.extend((top..g.screen_lines() as i32).map(|line| {
                    let row = &g[Line(line)];
                    let cells = (0..g.columns())
                        .map(|col| match row[Column(col)].semantic_content() {
                            SemanticContent::Output => '.',
                            SemanticContent::Input => 'I',
                            SemanticContent::Prompt => 'P',
                        })
                        .collect();
                    (cells, row.semantic_prompt, row.command_start())
                }));
            }
            (
                rows,
                grid.semantic,
                self.term.command_started_at.is_some(),
                self.term.last_command_output(),
            )
        }

        /// Every linked cell: (line, column, uri).
        fn links(&self) -> Vec<(i32, usize, String)> {
            let grid = &self.term.grid;
            let top = -(grid.history_size() as i32);
            let mut out = Vec::new();
            for line in top..grid.screen_lines() as i32 {
                for col in 0..grid.columns() {
                    if let Some(l) = self.term.cell_hyperlink(Line(line), Column(col)) {
                        out.push((line, col, l.uri().to_owned()));
                    }
                }
            }
            out
        }
    }

    /// The same input to both, and they agree.
    fn same(a: &mut T, b: &mut T, bytes: &[u8]) {
        a.feed(bytes);
        b.feed(bytes);
        assert_eq!(a.text(), b.text());
        assert_eq!(a.cursor(), b.cursor());
    }

    fn assert_same(a: &T, b: &T) {
        assert_eq!(a.text(), b.text());
        assert_eq!(a.term.grid.history_size(), b.term.grid.history_size());
        assert_eq!(a.cursor(), b.cursor());
        assert_eq!(a.term.mode().bits(), b.term.mode().bits());
        assert_eq!(a.marks(), b.marks());
        // And the copy's snapshot is the original's.
        assert_eq!(
            String::from_utf8(a.term.snapshot_formatted()).unwrap(),
            String::from_utf8(b.term.snapshot_formatted()).unwrap()
        );
    }

    /// Every cell on the screen: its text and whether it is a wide
    /// character's first half or second.
    fn screen_cells(t: &T) -> Vec<(String, Wide)> {
        let g = &t.term.grid;
        (0..g.screen_lines() as i32)
            .flat_map(|l| (0..g.columns()).map(move |c| Pos::new(Line(l), Column(c))))
            .map(|pos| (g.cell_text(pos).collect(), g[pos].wide()))
            .collect()
    }

    /// With grapheme clustering, VS15 makes a wide emoji one column: the
    /// copy writes it as text, and narrows it the same, without losing
    /// the cell its pair took for a moment (here a row the cursor waits
    /// to wrap onto, written over itself).
    #[test]
    fn a_wide_emoji_narrowed_by_vs15() {
        for (cols, input) in [
            (10, "\u{231a}\u{fe0e}x"),
            (10, "ab\u{231a}\u{fe0e}\u{231a}\u{fe0e}cd"),
            (5, "abcde\x1b7\u{231a}\u{fe0e}x\x1b8"),
            (5, "abcde\u{231a}\u{fe0e}x\x1b[1;5H\x1b[?7l\x1b[?7h\x1b[5G"),
        ] {
            let mut a = T::new(cols, 3);
            a.feed(input.as_bytes());
            let mut b = a.copy();
            assert_eq!(screen_cells(&a), screen_cells(&b), "{input:?}");
            assert_same(&a, &b);
            same(&mut a, &mut b, b"yz");
        }
    }

    /// Pushed to the last column (ICH), a narrowed emoji has no way to be
    /// written there (its pair doesn't fit): a blank keeps the columns.
    #[test]
    fn a_wide_emoji_narrowed_by_vs15_in_the_last_column() {
        let mut a = T::new(10, 3);
        a.feed("ab\x1b[1;9H\u{231a}\u{fe0e}\x1b[1;1H\x1b[@".as_bytes());
        assert_eq!(a.term.grid[Line(0)][Column(9)].c(), '\u{231a}');
        let b = a.copy();
        let (ca, cb) = (screen_cells(&a), screen_cells(&b));
        assert_eq!(ca[..9], cb[..9]);
        assert_eq!(cb[9], (" ".to_owned(), Wide::Narrow));
        assert_eq!(ca[10..], cb[10..]);
    }

    /// Made in one column, where nothing widens, a cluster VS16 makes wide
    /// stays narrow when the terminal grows: written without clustering,
    /// which keeps it so.
    #[test]
    fn a_cluster_kept_narrow_by_one_column_after_a_resize() {
        let mut a = T::new(1, 3);
        a.feed("\u{2764}\u{fe0f}".as_bytes());
        a.term.resize(CrosswordsSize::new(10, 3));
        let b = a.copy();
        assert_eq!(screen_cells(&a), screen_cells(&b));
    }

    #[test]
    fn the_palette_comes_along_when_asked() {
        let mut a = T::new(20, 4);
        a.feed(
            b"\x1b]4;1;rgb:c8/0a/0a\x1b\\\x1b]4;200;#123456\x07\
              \x1b]10;rgb:ee/dd/cc\x07\x1b]11;#010203\x07\x1b]12;rgb:ff/80/00\x07x",
        );
        // Not in a client's snapshot: the client keeps its theme.
        let plain = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        assert!(
            !plain.contains("\x1b]4;") && !plain.contains("\x1b]1"),
            "{plain:?}"
        );
        let opts = FormatOptions::snapshot().with_palette(true);
        let snapshot = a.term.format(opts);
        for want in [
            "\x1b]4;1;rgb:c8/0a/0a\x1b\\",
            "\x1b]4;200;rgb:12/34/56\x1b\\",
            "\x1b]10;rgb:ee/dd/cc\x1b\\",
            "\x1b]11;rgb:01/02/03\x1b\\",
            "\x1b]12;rgb:ff/80/00\x1b\\",
        ] {
            assert!(snapshot.contains(want), "{want:?} in {snapshot:?}");
        }
        let mut b = T::new(20, 4);
        b.feed(snapshot.as_bytes());
        assert_same(&a, &b);
        for i in 0..crate::config::colors::term::COUNT {
            assert_eq!(a.term.colors[i], b.term.colors[i], "color {i}");
        }
        assert_eq!(b.term.format(opts), snapshot);
    }

    #[test]
    fn ground_is_between_sequences() {
        let mut p = Processor::default();
        let mut t = T::new(10, 3);
        let mut at = |p: &mut Processor, bytes: &[u8]| {
            p.advance(&mut t.term, bytes);
            p.is_ground()
        };
        assert!(Processor::default().is_ground());
        assert!(at(&mut p, b"plain text"));
        assert!(!at(&mut p, b"\x1b"));
        assert!(!at(&mut p, b"[3"));
        assert!(at(&mut p, b"1mred"));
        assert!(!at(&mut p, b"\x1b]2;a ti"));
        assert!(at(&mut p, b"tle\x07"));
        assert!(!at(&mut p, "\u{754c}".as_bytes().split_at(1).0));
        assert!(at(&mut p, "\u{754c}".as_bytes().split_at(1).1));
        assert!(!at(&mut p, b"\x1bP+q"));
        assert!(at(&mut p, b"544e\x1b\\"));
        assert!(!at(&mut p, b"\x1b_Ga=q;"));
        assert!(at(&mut p, b"\x1b\\"));
    }

    #[test]
    fn every_open_sequence_is_reported() {
        use crate::performer::parser::StringKind;
        let mut p = Processor::default();
        let mut t = T::new(10, 3);
        let mut at = |p: &mut Processor, bytes: &[u8]| {
            p.advance(&mut t.term, bytes);
            p.open_string()
        };
        // A CSI before its final byte, in its parameters or intermediates;
        // a character split isn't a sequence (it ends within three bytes).
        assert_eq!(at(&mut p, b"text\x1b[3"), Some(StringKind::Csi));
        assert_eq!(at(&mut p, b"8;5;"), Some(StringKind::Csi));
        assert_eq!(
            at(&mut p, b" "),
            Some(StringKind::Csi),
            "into its intermediates"
        );
        assert_eq!(at(&mut p, b"q1m\xe7"), None);
        assert!(!p.is_ground());
        assert_eq!(at(&mut p, b"\x95\x8c"), None);
        // Each kind, across reads.
        assert_eq!(at(&mut p, b"\x1b]"), Some(StringKind::Osc));
        assert_eq!(at(&mut p, b"52;c;"), Some(StringKind::Osc));
        assert_eq!(at(&mut p, b"\x07\x1b]2;x"), Some(StringKind::Osc));
        assert_eq!(at(&mut p, b"\x07\x1b"), Some(StringKind::Escape));
        assert_eq!(at(&mut p, b"\\"), None);
        let mut kind = |p: &mut Processor, bytes: &[u8]| {
            p.advance(&mut t.term, bytes);
            p.open_string()
        };
        assert_eq!(kind(&mut p, b"\x1bPq#0~~"), Some(StringKind::Dcs));
        assert_eq!(
            kind(&mut p, b"\x1b\\\x1bP1<x"),
            Some(StringKind::IgnoredDcs)
        );
        assert_eq!(kind(&mut p, b"\x1b\\\x1b_Gi=1;"), Some(StringKind::Apc));
        assert_eq!(kind(&mut p, b"\x1b\\\x1bXsos"), Some(StringKind::Sos));
        assert_eq!(kind(&mut p, b"\x1b\\\x1b^pm"), Some(StringKind::Pm));
        assert_eq!(kind(&mut p, b"\x18"), None);
        // Headers too.
        assert_eq!(kind(&mut p, b"\x1b"), Some(StringKind::Escape));
        assert_eq!(kind(&mut p, b"\r\n"), Some(StringKind::Escape));
        assert_eq!(kind(&mut p, b" "), Some(StringKind::EscapeIntermediates));
        assert_eq!(kind(&mut p, b"F\x1bP"), Some(StringKind::DcsEntry));
        assert_eq!(kind(&mut p, b"1;2"), Some(StringKind::DcsParams));
        assert_eq!(kind(&mut p, b"$"), Some(StringKind::DcsIntermediates));
        assert_eq!(kind(&mut p, b"q"), Some(StringKind::Dcs));
    }

    /// Where every kind of open sequence ends, by `StringKind::rest`, is
    /// where the parser leaves it: random bodies after each introducer,
    /// whole and in two reads.
    #[test]
    fn every_sequence_ends_where_the_parser_ends_it() {
        let introducers: &[&[u8]] = &[
            b"\x1b", b"\x1b ", b"\x1b[", b"\x1b[1", b"\x1b[ ", b"\x1b[?", b"\x1bP",
            b"\x1bP1", b"\x1bP ", b"\x1bP1<", b"\x1bPq", b"\x1b]", b"\x1b_", b"\x1bX",
            b"\x1b^",
        ];
        // Bytes that keep sequences going, end them, or begin others.
        let alphabet: &[u8] = b"0123456789;:< !$?\r\n\x00\x05\x7f[]P_X^q@m~\\\x07\x18\x1a\x1b\x9c\x90\x9b\xc3\xa9\xff";
        let mut seed = 0x2545_f491_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..20_000 {
            let intro = introducers[round % introducers.len()];
            let len = (next() % 24) as usize;
            let body: Vec<u8> = (0..len)
                .map(|_| {
                    // Mostly what keeps it going.
                    let r = next() as usize;
                    if r.is_multiple_of(4) {
                        alphabet[r / 4 % alphabet.len()]
                    } else {
                        b"12;  \r"[r / 4 % 6]
                    }
                })
                .collect();
            let mut p = Processor::default();
            let mut t = T::new(10, 3);
            p.advance(&mut t.term, intro);
            let kind = p.open_string().unwrap();
            // The truth: an ESC, CAN or SUB ends it before itself; else
            // where the parser gets between sequences.
            let mut truth = None;
            let mut kinds = Vec::new();
            for (i, &b) in body.iter().enumerate() {
                kinds.push(p.open_string());
                if matches!(b, 0x18 | 0x1A | 0x1B) {
                    truth = Some(i);
                    break;
                }
                p.advance(&mut t.term, &[b]);
                if p.is_ground() {
                    truth = Some(i + 1);
                    break;
                }
            }
            let ctx = format!("{intro:?} {body:?}");
            assert_eq!(kind.end(&body), truth, "{ctx}");
            let cut = if len == 0 { 0 } else { next() as usize % len };
            // (`kinds[i]`: before `body[i]`.)
            let at_cut = if cut == 0 {
                Some(kind)
            } else {
                kinds.get(cut).copied().flatten()
            };
            match kind.rest(&body[..cut]) {
                Ok(end) => assert_eq!(Some(end), truth, "{ctx} cut {cut}"),
                Err(k) => {
                    assert!(truth.is_none_or(|t| t >= cut), "{ctx} cut {cut}");
                    if truth.is_none_or(|t| t > cut) {
                        assert_eq!(Some(k), at_cut, "{ctx} cut {cut}");
                    }
                    let end = k.end(&body[cut..]).map(|e| cut + e);
                    assert_eq!(end, truth, "{ctx} cut {cut}");
                }
            }
        }
    }

    #[test]
    fn a_control_sequence_that_runs_on_can_be_dropped() {
        // Parameters, or C0 controls after an ESC, without end: never
        // between sequences, until dropped.
        for (open, rest, kind) in [
            (
                &b"\x1b["[..],
                &b"11m"[..],
                crate::performer::parser::StringKind::Csi,
            ),
            (
                b"\x1bP",
                b"1;1$q;x\x1b\\",
                crate::performer::parser::StringKind::DcsParams,
            ),
            (
                b"\x1b",
                b"\r\r[1;31m",
                crate::performer::parser::StringKind::Escape,
            ),
        ] {
            let mut p = Processor::default();
            let mut t = T::new(20, 3);
            p.advance(&mut t.term, b"before ");
            p.advance(&mut t.term, open);
            // (A C0 control after an ESC is acted on: a NUL does nothing.)
            let filler: &[u8] = if open == b"\x1b" { b"\0" } else { b"1" };
            for _ in 0..1000 {
                p.advance(&mut t.term, &filler.repeat(1000));
            }
            assert!(!p.is_ground());
            assert_eq!(p.open_string(), Some(kind), "{open:?}");
            assert_eq!(p.abort_string(&mut t.term), Some(kind));
            assert!(p.is_ground());
            let after = [rest, b"after"].concat();
            let end = kind.end(&after).unwrap();
            // (The ST that ends a DCS is parsed after it.)
            let shown = after[end..]
                .strip_prefix(b"\x1b\\")
                .unwrap_or(&after[end..]);
            assert_eq!(shown, b"after", "{open:?}");
            p.advance(&mut t.term, &after[end..]);
            let text = t.term.format(FormatOptions::plain());
            assert!(text.ends_with("after"), "{open:?} {text:?}");
        }
    }

    /// The colors Sixel images share change only with a whole one: not
    /// with one cut off or malformed, nor with one whose colors are
    /// private, which doesn't start from them either.
    #[test]
    fn only_a_whole_sixel_changes_the_shared_palette() {
        let mut t = T::new(10, 3);
        t.term.graphics.cell_width = 8.0;
        t.term.graphics.cell_height = 16.0;
        let color = |t: &T| t.term.sixel_palette().map(|p| p[1]);
        assert_eq!(color(&t), None);
        t.feed(b"\x1bPq#1;2;100;0;0#1~\x1b\\");
        let red = color(&t);
        assert_eq!(red.map(|c| (c.r, c.g, c.b)), Some((255, 0, 0)));
        // Cut off.
        t.feed(b"\x1bPq#1;2;0;100;0#1~~");
        t.parser.abort_string(&mut t.term);
        assert!(t.term.graphics.sixel_parser.is_none());
        assert_eq!(color(&t), red);
        // Malformed.
        t.feed(b"\x1bPq#1;2;0;100;0#1~#2;2;999;0;0~");
        assert!(t.term.graphics.sixel_parser.is_none());
        t.feed(b"\x1b\\");
        assert_eq!(color(&t), red);
        // Private.
        t.feed(b"\x1b[?1070h\x1bPq#1;2;0;100;0#1~\x1b\\");
        assert_eq!(color(&t), red);
        let drawn = |t: &mut T| {
            t.feed(b"\x1bPq#1~");
            let image = t.term.graphics.sixel_parser.take().unwrap();
            t.feed(b"\x1b\\");
            image.finish().unwrap().0.pixels
        };
        assert_eq!(drawn(&mut t), drawn(&mut T::new(10, 3)));
        // Whole.
        t.feed(b"\x1b[?1070l");
        assert_eq!(color(&t), None);
        t.feed(b"\x1bPq#1;2;0;100;0#1~\x1b\\");
        let green = color(&t);
        assert_eq!(green.map(|c| (c.r, c.g, c.b)), Some((0, 255, 0)));
    }

    /// A DCS carries UTF-8 whole: its bytes from 0x80 up are payload, an
    /// 8-bit ST (0x9C, the second byte of "Ü") among them, and it ends
    /// at ESC \\ only, with what follows parsed as text.
    #[test]
    fn a_dcs_keeps_its_utf8() {
        use crate::performer::parser::{Parser, Perform};
        #[derive(Default)]
        struct Puts(Vec<u8>, usize);
        impl Perform for Puts {
            fn put(&mut self, byte: u8) {
                self.0.push(byte);
            }
            fn put_slice(&mut self, bytes: &[u8]) {
                self.0.extend_from_slice(bytes);
            }
            fn unhook(&mut self) {
                self.1 += 1;
            }
        }
        let payload = "\u{dc}ber \u{e9}t\u{e9} \u{1f600}";
        let input = format!("\x1bP1000p{payload}\x1b\\after");
        for cut in 0..input.len() {
            let mut p = Parser::new();
            let mut d = Puts::default();
            p.advance(&mut d, &input.as_bytes()[..cut]);
            p.advance(&mut d, &input.as_bytes()[cut..]);
            assert_eq!(d.0, payload.as_bytes(), "cut at {cut}");
            assert_eq!(d.1, 1, "cut at {cut}");
        }
        // And the terminal goes on with the text after it.
        let mut t = T::new(20, 2);
        t.feed(input.as_bytes());
        assert_eq!(t.text().trim_end(), "after");
    }

    /// CAN or SUB cancels an OSC: nothing is dispatched (here, no title),
    /// and the parser is back between sequences.
    #[test]
    fn can_or_sub_cancels_an_osc() {
        for cancel in ["\x18", "\x1a"] {
            let mut t = T::new(20, 2);
            t.feed(b"\x1b]2;kept\x07");
            t.feed(format!("\x1b]2;dropped{cancel}x").as_bytes());
            assert_eq!(t.term.title, "kept", "{cancel:?}");
            assert!(t.parser.is_ground());
            assert_eq!(t.text().trim_end(), "x");
            // The next OSC starts afresh.
            t.feed(b"\x1b]2;next\x07");
            assert_eq!(t.term.title, "next");
        }
    }

    #[test]
    fn a_string_ends_where_the_parser_ends_it() {
        use crate::performer::parser::StringKind::*;
        for kind in [Osc, Apc, Sos, Pm] {
            assert_eq!(kind.end(b"ab\x07cd"), Some(3), "{kind:?}");
            assert_eq!(kind.end(b"ab\x9ccd"), None, "{kind:?}");
        }
        for kind in [Dcs, IgnoredDcs] {
            assert_eq!(kind.end(b"ab\x07\x9ccd"), None, "{kind:?}");
        }
        for kind in [Osc, Dcs, IgnoredDcs, Apc, Sos, Pm] {
            for end in [0x18u8, 0x1A, 0x1B] {
                assert_eq!(kind.end(&[b'a', end, b'b']), Some(1), "{kind:?} {end}");
            }
        }
        // And the parser agrees: what follows is parsed the same either way.
        for (open, rest) in [
            (&b"\x1b]2;"[..], &b"t\x07x"[..]),
            (b"\x1bPq", b"#0\x07~\x9c\x18x"),
            (b"\x1bP1<", b"\x9c\x07\x1b[1mx"),
            (b"\x1b_G", b"\x9cx\x18y"),
        ] {
            let mut p = Processor::default();
            let mut t = T::new(10, 3);
            p.advance(&mut t.term, open);
            let kind = p.open_string().unwrap();
            let end = kind.end(rest).unwrap();
            p.advance(&mut t.term, &rest[..end]);
            // Ended by a byte of its own, or still in it before the one
            // that ends it.
            let at_end =
                p.open_string().is_some() && matches!(rest[end], 0x18 | 0x1A | 0x1B);
            assert!(p.is_ground() || at_end, "{open:?}");
            let mut q = Processor::default();
            let mut u = T::new(10, 3);
            p.advance(&mut t.term, &rest[end..]);
            q.advance(&mut u.term, &rest[end..]);
            assert_eq!(
                t.term.format(FormatOptions::plain()),
                u.term.format(FormatOptions::plain()),
                "{open:?}"
            );
        }
    }

    #[test]
    fn an_aborted_string_does_nothing() {
        let mut p = Processor::default();
        let mut t = T::new(10, 3);
        assert_eq!(p.abort_string(&mut t.term), None, "nothing open");
        p.advance(&mut t.term, b"a\x1b]2;half a title");
        assert_eq!(
            p.abort_string(&mut t.term),
            Some(crate::performer::parser::StringKind::Osc)
        );
        assert!(p.is_ground() && p.open_string().is_none());
        assert_eq!(t.term.title, "");
        // A sixel: its parser in the terminal goes too, so nothing is drawn.
        p.advance(&mut t.term, b"\x1bPq#0;2;0;0;0#0~~~~");
        assert!(t.term.graphics.sixel_parser.is_some());
        p.abort_string(&mut t.term);
        assert!(t.term.graphics.sixel_parser.is_none());
        // What comes next is parsed as from scratch.
        p.advance(&mut t.term, b"b\x1b]2;whole\x07");
        assert_eq!(t.term.title, "whole");
        assert!(t.term.format(FormatOptions::plain()).starts_with("ab"));
    }

    #[test]
    fn rep_repeats_the_character_from_before_a_checkpoint() {
        let mut a = T::new(20, 3);
        a.feed(b"abc");
        assert_eq!(a.parser.preceding_char(), Some('c'));
        let mut b = a.copy();
        b.parser.set_preceding_char(a.parser.preceding_char());
        same(&mut a, &mut b, b"\x1b[3b");
        assert!(b.text().starts_with("abcccc"), "{:?}", b.text());
    }

    /// A terminal checkpointed wherever its input is between sequences,
    /// then rebuilt from the checkpoint and fed the rest of the input, is
    /// the terminal fed all of it.
    #[test]
    fn checkpoints_at_ground_resume_exactly() {
        let input: &[u8] = b"hist 1\r\nhist 2\r\n\x1b[1;32mgreen\x1b[0m \
            \x1b]8;;http://a\x1b\\link\x1b]8;;\x1b\\\r\n\x1b]4;3;#aabbcc\x07\
            \x1b[2;4r\x1b[?6h\x1b[3;2Hin\x1b7\x1b[?1049h\x1b[>1ualt \xe7\x95\x8c\
            \x1b[44m\x1b[2Ksome\x1b[3bx\x1b[?1049l\x1b8tail\r\nmore\r\n";
        let opts = FormatOptions::snapshot().with_palette(true);
        let mut whole = T::new(12, 5);
        whole.feed(input);
        let mut points = 0;
        for cut in 0..=input.len() {
            let mut a = T::new(12, 5);
            a.feed(&input[..cut]);
            if !a.parser.is_ground() {
                continue;
            }
            points += 1;
            let mut b = T::new(12, 5);
            b.feed(a.term.format(opts).as_bytes());
            b.parser.set_preceding_char(a.parser.preceding_char());
            b.feed(&input[cut..]);
            assert_same(&whole, &b);
            assert_eq!(whole.term.format(opts), b.term.format(opts), "cut {cut}");
        }
        // (Most of these bytes are inside escape sequences.)
        assert!(points >= 60, "{points}");
    }

    /// A terminal taken over from `a`, wherever its input is.
    fn take_over(a: &T, opts: FormatOptions) -> T {
        let mut b = T::new(a.term.columns(), a.term.screen_lines());
        b.term.graphics.cell_width = a.term.graphics.cell_width;
        b.term.graphics.cell_height = a.term.graphics.cell_height;
        b.feed(a.term.format(opts).as_bytes());
        b.parser.set_preceding_char(a.parser.preceding_char());
        b.term
            .set_sixel_palette(a.term.sixel_palette().map(<[_]>::to_vec));
        b.parser.track_continuation(4096);
        b.feed(&a.parser.continuation().unwrap());
        b
    }

    /// And anywhere else, with what it is inside of: at every byte of
    /// every kind of sequence.
    #[test]
    fn checkpoints_anywhere_resume_exactly() {
        let input: &[u8] = b"one\r\n\x1b[1;3\r1mred\x1b[0m\x1b\x08(0lqk\x1b(B \
            \x1b]2;a title\x07\x1b]8;id=x;http://a\x1b\\link\x1b]8;;\x1b\\\r\n\
            \xe7\x95\x8c \xf0\x9f\x98\x80 e\xcc\x81 \x1b[?2004h\x1b[4 q\x1b[38:2::1:2:3mx\
            \x1bP+q544e\x1b\\\x1b_Ga=q,i=1;AAAA\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\\
            \x1bPq#1;2;100;0;0#1~-~\x1b\\\x1bP1q#1~~\x1b\\\x1bP1<bad\x1b\\\
            \x1b]2;dropped\x18\x1b[12\x1a\x1b]4;3;#aabbcc\x1b\\\x1b[3btail";
        let opts = FormatOptions::snapshot().with_palette(true);
        let new = || {
            let mut t = T::new(20, 6);
            t.term.graphics.cell_width = 8.0;
            t.term.graphics.cell_height = 16.0;
            t.parser.track_continuation(4096);
            t
        };
        let mut whole = new();
        whole.feed(input);
        for cut in 0..=input.len() {
            let mut a = new();
            a.feed(&input[..cut]);
            let mut b = take_over(&a, opts);
            assert_eq!(a.parser.open_string(), b.parser.open_string(), "cut {cut}");
            assert_eq!(
                a.parser.continuation(),
                b.parser.continuation(),
                "cut {cut}"
            );
            // What was taken over is the terminal as it was.
            assert_eq!(a.term.format(opts), b.term.format(opts), "cut {cut}");
            b.feed(&input[cut..]);
            assert_eq!(whole.cursor(), b.cursor(), "cut {cut}");
            assert_eq!(whole.term.format(opts), b.term.format(opts), "cut {cut}");
            assert_eq!(
                whole.term.sixel_palette(),
                b.term.sixel_palette(),
                "cut {cut}"
            );
        }
    }

    /// The continuation is the same however the input was read, and holds
    /// only what is still to act on.
    #[test]
    fn a_continuation_is_what_is_unfinished() {
        for (input, want) in [
            (&b"text\x1b[1mbold"[..], &b""[..]),
            (b"a\x1b", b"\x1b"),
            (b"\x1b[0mx\x1b[38;5", b"\x1b[38;5"),
            // Acted on already: a line feed and a bell.
            (b"\x1b[1\n;\x072", b"\x1b[1;2"),
            (b"\x1b\r(", b"\x1b("),
            (b"\x1b(\x07", b"\x1b("),
            (b"\x1b\n]2;t", b"\x1b]2;t"),
            (b"\x1b\nP1$", b"\x1bP1$"),
            // One sequence cut off by another.
            (b"\x1b]2;title\x1b[3", b"\x1b[3"),
            (b"\x1b]2;ti\xc3\x9ctle", b"\x1b]2;ti\xc3\x9ctle"),
            (b"\x1bP1;2q#0~\r\n~", b"\x1bP1;2q#0~\r\n~"),
            (b"\x1b_Ga=t;AA", b"\x1b_Ga=t;AA"),
            (b"x\xf0\x9f\x98", b"\xf0\x9f\x98"),
        ] {
            for size in 1..=input.len() {
                let mut t = T::new(20, 3);
                t.parser.track_continuation(64);
                input.chunks(size).for_each(|read| {
                    t.feed(read);
                });
                let got = t.parser.continuation().unwrap();
                assert_eq!(got, want, "{input:?} in reads of {size}");
            }
        }
    }

    /// A sequence longer than what is kept has none, and the next one
    /// does. Nor has one already begun when the keeping starts, or any
    /// without it.
    #[test]
    fn a_continuation_has_a_limit() {
        let mut t = T::new(20, 3);
        t.feed(b"\x1b]2;a");
        assert_eq!(t.parser.continuation(), None);
        t.parser.track_continuation(8);
        t.feed(b"b");
        assert_eq!(t.parser.continuation(), None);
        t.feed(b"\x07\x1b]2;abcd");
        assert_eq!(t.parser.continuation().unwrap(), b"\x1b]2;abcd");
        t.feed(b"e");
        assert_eq!(t.parser.continuation(), None);
        t.feed(b"f");
        assert_eq!(t.parser.continuation(), None);
        t.feed(b"\x1b");
        assert_eq!(t.parser.continuation().unwrap(), b"\x1b");
        t.feed(b"\\");
        assert_eq!(t.term.title, "abcdef");
        assert_eq!(t.parser.continuation().unwrap(), b"");
        // Dropped, it is over.
        t.feed(b"\x1b]2;gh");
        t.parser.abort_string(&mut t.term);
        assert_eq!(t.parser.continuation().unwrap(), b"");
    }

    #[test]
    fn history_comes_along() {
        let mut a = T::new(20, 5);
        for i in 0..40 {
            a.feed(format!("line {i}\r\n").as_bytes());
        }
        a.feed(b"$ ");
        assert!(a.term.grid.history_size() > 30);
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.text().starts_with("line 0\n"));
        // What was reserved and not used is given back.
        let s = a.term.format(FormatOptions::snapshot());
        assert!(s.capacity() - s.len() <= s.len() / 8);
    }

    #[test]
    fn a_mostly_blank_screen_under_history_stays_in_place() {
        // The screen's content in its top rows, history above: written as
        // is, the history would slide down onto the screen.
        let mut a = T::new(20, 6);
        for i in 0..30 {
            a.feed(format!("old {i}\r\n").as_bytes());
        }
        a.feed(b"\x1b[H\x1b[Jtop");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.grid[Line(0)][Column(0)].c(), 't');
        same(&mut a, &mut b, b"!\r\nnext");
    }

    #[test]
    fn soft_wrapped_lines_stay_soft_wrapped() {
        let mut a = T::new(80, 6);
        a.feed(format!("{}\r\n$ ", "x".repeat(85)).as_bytes());
        let mut b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(0)][Column(79)].wrapline());
        // Both reflow alike.
        a.term.resize(CrosswordsSize::new(100, 6));
        b.term.resize(CrosswordsSize::new(100, 6));
        assert_eq!(a.text(), b.text());
        assert!(b.text().starts_with(&format!("{}\n", "x".repeat(85))));
    }

    #[test]
    fn a_wrapped_row_over_a_blank_one() {
        // A full row flagged as wrapping into a row that was erased: the
        // blank row must stay a row.
        let mut a = T::new(10, 5);
        a.feed(b"0123456789abc\x1b[2;1H\x1b[2K\x1b[3;1Hthird");
        let b = a.copy();
        assert_eq!(a.text(), b.text());
        assert_eq!(b.term.grid[Line(2)][Column(0)].c(), 't');
    }

    #[test]
    fn cursor_pen_and_typing_after() {
        let mut a = T::new(40, 6);
        a.feed(b"\x1b[1;31mred\x1b[0m plain\r\nnext\x1b[2;3H\x1b[32m");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"Z");
        let style = |t: &T| t.term.grid.style_of(&t.term.grid[Line(1)][Column(2)]);
        assert_eq!(style(&a), style(&b));
        assert_ne!(style(&b), Style::default());
    }

    #[test]
    fn grapheme_clustering_off_is_set_before_the_rows() {
        // Clustering decides each character's cells: rows written with it
        // still on would come out wider on the copy.
        let mut a = T::new(20, 4);
        a.feed("\x1b[?2027l\u{2764}\u{FE0F}x\r\n\u{1F468}\u{200D}\u{1F469}z".as_bytes());
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"y\x1b[1;3Hw");
    }

    #[test]
    fn a_saved_cursor_on_the_regions_bottom_row_keeps_the_rows_wrap() {
        // The saved cursor is written before the region is: re-wrapping
        // its row doesn't scroll then.
        let mut a = T::new(5, 4);
        a.feed(b"\x1b[3;1HABCDE\x1b7F\x1b[2;3r");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(2)][Column(4)].wrapline());
        same(&mut a, &mut b, b"\x1b8Z");
    }

    #[test]
    fn a_wide_characters_leftover_blank_before_a_split_one() {
        // Row 0 ends in the blank a wide character left; inserting a
        // character split that character on row 1 since: no wrap takes
        // the blank, so it's written, and row 1 stays in its columns.
        // (The split character itself is a blank on the copy.)
        let mut a = T::new(10, 3);
        a.feed("abcdefghi\u{754C}\x1b[4h\x1b[2;2Hy\x1b[4l\x1b[3;1H$ ".as_bytes());
        let b = a.copy();
        let row = |t: &T, line: i32| -> String {
            (0..10)
                .map(|c| t.term.grid[Line(line)][Column(c)].c())
                .collect()
        };
        assert_eq!(row(&b, 1).trim_end_matches(['\0', ' ']), " y");
        assert_eq!(row(&b, 0), row(&a, 0).replace('\0', " "));
        assert_eq!(a.cursor(), b.cursor());
    }

    #[test]
    fn no_links_means_none_in_the_state_either() {
        // A link left open, a cursor waiting to wrap on a linked cell,
        // and a saved cursor with a link.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b]8;;https://x.dev\x1b\\0123456789\x1b7\r\n\x1b]8;id=k;https://y.dev\x1b\\0123456789");
        let opts = FormatOptions::snapshot().with_hyperlinks(false);
        let s = a.term.format(opts);
        assert!(!s.contains("\x1b]8;"), "{s:?}");
        let mut b = T::new(10, 4);
        b.feed(s.as_bytes());
        assert!(b.links().is_empty());
        assert_eq!(a.text(), b.text());
        assert_eq!(a.cursor(), b.cursor());
    }

    #[test]
    fn a_wide_character_ending_a_continued_row_keeps_its_second_half() {
        // Row 1 continues row 0, starts with a colored cell (so its blank
        // rest is cleared again) and ends with a wide character: the
        // client waits to wrap after it, where an EL erases its second
        // half in some clients (rio ignores one there).
        let mut a = T::new(10, 4);
        a.feed("0123456789\x1b[41mA\x1b[0m\x1b[2;9H\u{754C}\r\n$ ".as_bytes());
        let snap = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        assert!(!snap.contains("\u{754C}\x1b[K"), "{snap:?}");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(1)][Column(8)].is_wide());
        same(&mut a, &mut b, b"x");
    }

    #[test]
    fn prompt_marks_and_a_running_command_come_along() {
        let mut a = T::new(20, 4);
        for i in 0..6 {
            a.feed(
                format!("\x1b]133;A\x07$ cmd {i}\r\n\x1b]133;P;k=s\x07> more\r\nout\r\n")
                    .as_bytes(),
            );
        }
        // A blank prompt row at the bottom, and a command running.
        a.feed(b"\x1b]133;A\x07\x1b]133;C\x07");
        assert!(a.term.grid.history_size() > 0);
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.marks().contains(&SemanticPrompt::PromptContinuation));
        assert!(b.term.command_started_at.is_some());
        // No mark, no command: nothing written for them.
        let mut c = T::new(20, 4);
        c.feed(b"$ ls");
        assert!(!String::from_utf8(c.term.snapshot_formatted())
            .unwrap()
            .contains("133"));
    }

    /// A shell's session: a command that printed two lines, and the next
    /// prompt.
    const SHELL: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out1\r\nout2\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ";

    #[test]
    fn a_shells_prompts_input_and_output_come_along() {
        let mut a = T::new(10, 6);
        a.feed(SHELL);
        let mut b = a.copy();
        assert_eq!(a.shell(), b.shell());
        // The next command line goes on as it would have.
        same(
            &mut a,
            &mut b,
            b"\x1b]133;B\x07pwd\r\n\x1b]133;C\x07/tmp\r\n",
        );
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn output_after_a_finished_command_stays_output() {
        let mut a = T::new(10, 6);
        a.feed(
            b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07",
        );
        let mut b = a.copy();
        assert_eq!(a.shell(), b.shell());
        same(&mut a, &mut b, b"x\r\ny");
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_running_commands_output_is_its_own() {
        let mut a = T::new(10, 6);
        a.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out1\r\nout2");
        let mut b = a.copy();
        assert_eq!(a.shell(), b.shell());
        assert!(b.term.last_command_output().unwrap().running);
        same(&mut a, &mut b, b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_command_that_printed_nothing_still_ran() {
        let mut a = T::new(10, 6);
        a.feed(
            b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07",
        );
        a.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07cd\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
        a.feed(b"\x1b]133;A\x07$ ");
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
        // Its output is none, not the command's before it.
        assert_eq!(b.term.last_command_output().unwrap().output, None);
    }

    #[test]
    fn input_ending_at_the_line_feed_comes_along() {
        // `I`: the input ends at the line's end, and output follows.
        let mut a = T::new(10, 6);
        a.feed(b"\x1b]133;A\x07$ \x1b]133;I\x07ab");
        let mut b = a.copy();
        assert_eq!(a.shell(), b.shell());
        same(&mut a, &mut b, b"\r\nout\r\n");
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_prompt_gone_from_the_history_is_still_seen() {
        let mut a = T::new(10, 4);
        a.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07");
        for i in 0..1100 {
            a.feed(format!("o{i}\r\n").as_bytes());
        }
        assert!(a.marks().iter().all(|&m| m == SemanticPrompt::None));
        let b = a.copy();
        assert!(b.term.semantic_prompt_seen());
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_command_running_under_the_alt_screen() {
        let mut a = T::new(10, 6);
        a.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07vim\r\n\x1b]133;C\x07\x1b[?1049hTUI");
        let mut b = a.copy();
        same(&mut a, &mut b, b"\x1b[?1049lx\r\ny");
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_prompt_at_the_top_of_the_history_is_whole() {
        // A prompt's continuation row at the top: whole while no row went
        // before it, which the copy must not count as lost.
        let mut a = T::new(10, 2);
        a.feed(b"\x1b]133;P;k=s\x07> \x1b]133;B\x07ls\r\n\x1b]133;C\x07a\r\nb\r\nc");
        assert_eq!(a.term.grid.lines_evicted(), 0);
        let b = a.copy();
        assert_eq!(b.term.grid.lines_evicted(), 0);
        assert!(!b.term.last_command_output().unwrap().truncated);
        assert_eq!(a.shell(), b.shell());
        // A fresh terminal's snapshot clears without counting a row lost.
        assert_eq!(T::new(10, 2).copy().term.grid.lines_evicted(), 0);
    }

    #[test]
    fn prompt_cells_on_a_row_wrapped_onto_from_an_unmarked_one() {
        // After output on the row: the prompt's mark comes with its first
        // cell, after the copied run of output.
        let mut a = T::new(12, 4);
        a.feed(b"abcdefghijklXY\x1b]133;P;k=s\x07> ");
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
        // First on the row: written again once its wrap set the mark.
        let mut a = T::new(12, 4);
        a.feed(b"abcdefghijklX\x08\x1b]133;P;k=s\x07> ");
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
        assert_same(&a, &b);
        // So is the one a saved cursor waiting to wrap above it rewrites.
        let mut a = T::new(12, 4);
        a.feed(b"abcdefghijkl\x1b7X\x08\x1b]133;P;k=s\x07> \x1b[4;1H");
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
        assert_same(&a, &b);
    }

    #[test]
    fn a_wrap_with_a_blank_takes_the_next_cells_content() {
        // A skin tone made apart from its emoji (clustering off), wrapped
        // onto the next row, which the client would now join to it: the
        // client wraps with a blank first, which must not carry the prompt
        // mark set on the row above onto that one.
        let mut a = T::new(4, 4);
        a.feed("\x1b]133;A\x07$ \x1b]133;I\x07👍\x1b[?2027l🏽\x1b[?2027h".as_bytes());
        let snap = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        assert!(snap.contains(" \x1b[D\x1b[X"), "{snap:?}");
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
        // So must the one that rewraps the row under a saved cursor.
        let mut a = T::new(4, 4);
        a.feed(
            "\x1b]133;A\x07$ 👍\x1b7\x1b]133;I\x07\x1b[?2027l🏽\x1b[?2027h\x1b[4;1H"
                .as_bytes(),
        );
        let b = a.copy();
        assert_eq!(a.shell(), b.shell());
    }

    #[test]
    fn a_row_wrapped_onto_a_blank_one_keeps_it_empty() {
        // The row's next one is blank: written with a space, which makes
        // the client wrap, and erased again.
        let mut a = T::new(10, 4);
        a.feed(b"abcdefghijX\x08\x1b[X");
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(0)][Column(9)].wrapline());
        assert!(b.term.grid[Line(1)][Column(0)].is_empty());
        // Rewrapped under a saved cursor waiting to wrap.
        let mut a = T::new(10, 4);
        a.feed(b"abcdefghijX\x08\x1b[X\x1b[1;10H\x1b[Kj\x1b7\x1b[4;1H");
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(1)][Column(0)].is_empty());
    }

    #[test]
    fn a_programs_link_id_is_kept_whatever_it_ends_with() {
        // Two stretches of one link (one id), which happens to end the way
        // ids rio makes up do; a link without an id stays without.
        let mut a = T::new(20, 3);
        a.feed(b"\x1b]8;id=tab_rio;https://x.dev\x1b\\ab\x1b]8;;\x1b\\ \x1b]8;id=tab_rio;https://x.dev\x1b\\cd\x1b]8;;\x1b\\ \x1b]8;;https://y.dev\x1b\\ef\x1b]8;;\x1b\\");
        let b = a.copy();
        assert_same(&a, &b);
        let id = |t: &T, col: usize| t.term.cell_hyperlink(Line(0), Column(col)).unwrap();
        assert_eq!(id(&b, 0).id(), "tab_rio");
        assert_eq!(id(&b, 3).id(), "tab_rio");
        assert!(id(&b, 6).has_implicit_id());
        assert!(!id(&b, 0).has_implicit_id());
    }

    #[test]
    fn pending_wrap_survives() {
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[33m0123456789");
        assert!(a.term.grid.cursor.should_wrap);
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"Z");

        // Under a wide character too.
        let mut a = T::new(10, 4);
        a.feed("01234567界".as_bytes());
        assert!(a.term.grid.cursor.should_wrap);
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"Z");
    }

    #[test]
    fn pending_wrap_after_a_line_feed_keeps_the_row_wrapped() {
        // LF (and IND) keep a pending wrap: here on a row that wraps,
        // whose next-door row above doesn't.
        for lf in [&b"\n"[..], b"\x1bD"] {
            let mut a = T::new(6, 5);
            a.feed(b"ab\r\n1234567890\x1b[H123456").feed(lf);
            assert!(a.term.grid.cursor.should_wrap);
            let mut b = a.copy();
            assert_same(&a, &b);
            same(&mut a, &mut b, b"\x1b[3;1HZ");
        }
        // The row above wraps too: the one below doesn't, and RI comes up.
        let mut a = T::new(6, 5);
        a.feed(b"abcdefghijklmnop\x1b[3;1Hxxxxxx\x1bM");
        assert!(a.term.grid.cursor.should_wrap);
        assert_eq!(a.term.grid.cursor.pos.row, Line(1));
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b[5;1HZ");
    }

    #[test]
    fn the_alt_screens_state_waits_under_the_primary() {
        // Its kitty flags and saved cursor (with its charsets), for the
        // next program that enters it.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?1049h\x1b[>1u\x1b[2;3H\x1b(0\x1b7\x1b[?1049lprimary");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        same(&mut a, &mut b, b"\x1b[?1049h");
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        same(&mut a, &mut b, b"\x1b8q");
        same(&mut a, &mut b, b"\x1b[?1049l");
    }

    #[test]
    fn a_keyboard_stack_that_wrapped_around() {
        // The stack is a ring: a pop past the bottom goes to its top, and
        // more pushes than it holds go round.
        let inputs: [&[u8]; 2] = [
            b"\x1b[<u\x1b[>1u\x1b[<u\x1b[=5;1u\x1b[>1u",
            b"\x1b[>1u\x1b[>2u\x1b[>3u\x1b[>4u\x1b[>5u\x1b[>6u\x1b[>7u\x1b[>8u\x1b[>9u",
        ];
        for input in inputs {
            let mut a = T::new(10, 4);
            a.feed(input);
            let mut b = a.copy();
            assert_same(&a, &b);
            for _ in 0..9 {
                assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
                same(&mut a, &mut b, b"\x1b[<u");
            }
        }
    }

    #[test]
    fn sixel_synchronized_output_and_blink_modes() {
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?80h\x1b[?1070h\x1b[?8452h\x1b[?2026h\x1b[?12h");
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.blinking_cursor);
    }

    #[test]
    fn wide_and_combining_characters() {
        let mut a = T::new(10, 4);
        // A wide character that doesn't fit at the end of a row (it leaves
        // a leading spacer and wraps), and a combining mark.
        a.feed("123456789界 e\u{301}!".as_bytes());
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.text().contains("e\u{301}!"), "{:?}", b.text());
    }

    #[test]
    fn alt_screen_over_primary_history() {
        let mut a = T::new(40, 4);
        for i in 0..10 {
            a.feed(format!("primary {i}\r\n").as_bytes());
        }
        a.feed(b"$ vim\x1b[?1049h\x1b[H\x1b[2Jalt-text\x1b[3;5H");
        let mut b = a.copy();
        assert!(b.term.mode().contains(Mode::ALT_SCREEN));
        assert_same(&a, &b);
        // Leaving the alt screen shows the same primary screen, with the
        // cursor where the program found it.
        same(&mut a, &mut b, b"\x1b[?1049l");
        assert!(b.text().contains("primary 9"));
        assert_eq!(b.term.grid.history_size(), a.term.grid.history_size());
        same(&mut a, &mut b, b"x");
    }

    #[test]
    fn alt_screen_with_a_scroll_region() {
        // A TUI with a status line: the region spans the rows between.
        let mut a = T::new(40, 8);
        a.feed(b"shell\r\n\x1b[?1049h\x1b[H\x1b[2Jtitle\r\n\x1b[2;7r\x1b[3;1Hbody\x1b[8;1Hstatus\x1b[4;5H");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.scroll_region, a.term.scroll_region);
        same(&mut a, &mut b, b"Z");
        // A newline at the region's bottom scrolls only the region.
        same(&mut a, &mut b, b"\x1b[7;1Hlast\n");
        assert!(b.text().trim_end().ends_with("status"));
    }

    #[test]
    fn origin_mode_places_the_cursor_in_the_region() {
        let mut a = T::new(20, 8);
        a.feed(b"\x1b[3;6r\x1b[?6h\x1b[2;4H");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"Z\x1b[1;1HA");
    }

    #[test]
    fn modes_survive() {
        let mut a = T::new(40, 4);
        // Bracketed paste, app cursor keys, SGR mouse with drag tracking,
        // focus events, app keypad, insert mode, no autowrap, no 2027.
        a.feed(b"\x1b[?2004h\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b=\x1b[4h\x1b[?7l\x1b[?2027l");
        let b = a.copy();
        assert_same(&a, &b);
        for m in [
            Mode::BRACKETED_PASTE,
            Mode::APP_CURSOR,
            Mode::MOUSE_DRAG,
            Mode::SGR_MOUSE,
            Mode::FOCUS_IN_OUT,
            Mode::APP_KEYPAD,
            Mode::INSERT,
        ] {
            assert!(b.term.mode().contains(m), "{m:?}");
        }
        assert!(!b.term.mode().contains(Mode::LINE_WRAP));
        assert!(!b.term.mode().contains(Mode::GRAPHEME_CLUSTER));
    }

    #[test]
    fn keyboard_flags_survive_on_both_screens() {
        let mut a = T::new(40, 4);
        a.feed(b"\x1b[=1;1u\x1b[>3u\x1b[>4;2m\x1b[?1049h\x1b[>5u");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        assert_eq!(b.term.modify_other_keys, 2);
        // Popping goes back through the same stack, on each screen.
        same(&mut a, &mut b, b"\x1b[<1u");
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        same(&mut a, &mut b, b"\x1b[?1049l");
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        same(&mut a, &mut b, b"\x1b[<1u");
        assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
    }

    #[test]
    fn hyperlinks_survive() {
        let mut a = T::new(12, 4);
        // In the history, after a wide character, wrapping onto the next
        // row, styled, and two on a line.
        a.feed("界 \x1b]8;;https://x.dev/a\x1b\\lbl\x1b]8;;\x1b\\ e\r\n".as_bytes());
        a.feed(
            b"see \x1b]8;id=k;https://x.dev/long;q\x1b\\0123456789ab\x1b]8;;\x1b\\.\r\n",
        );
        a.feed(b"\x1b[1;34m\x1b]8;;https://y.io\x1b\\y\x1b]8;;\x1b\\\x1b[0m and \x1b]8;;https://z.io\x1b\\z\x1b]8;;\x1b\\\r\n");
        a.feed(b"one\r\ntwo\r\nthree\r\nfour");
        assert!(a.term.grid.history_size() > 0);
        let b = a.copy();
        assert_eq!(a.text(), b.text());
        let want = a.links();
        assert!(
            want.iter().any(|(_, _, u)| u == "https://x.dev/long;q"),
            "{want:?}"
        );
        assert_eq!(b.links(), want);
        // An explicit id stays; a made-up one isn't sent.
        let snap = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        assert!(snap.contains("\x1b]8;id=k;https://x.dev/long;q"));
        assert!(!snap.contains("_rio"));
    }

    #[test]
    fn an_open_link_stays_open() {
        let mut a = T::new(20, 4);
        a.feed(b"\x1b]8;;https://open.dev\x1b\\abc");
        let mut b = a.copy();
        same(&mut a, &mut b, b"def\x1b]8;;\x1b\\ghi");
        assert_eq!(b.links(), a.links());
        assert_eq!(b.links().len(), 6);
    }

    #[test]
    fn charsets_survive() {
        let mut a = T::new(20, 4);
        a.feed(b"\x1b(0lqk\x1b)B");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"qx");
        assert!(b.text().contains("┌─┐─│"), "{:?}", b.text());
    }

    #[test]
    fn tab_stops_survive() {
        let mut a = T::new(40, 4);
        a.feed(b"\x1b[3g\x1b[6G\x1bH\x1b[20G\x1bH\r");
        let mut b = a.copy();
        same(&mut a, &mut b, b"\tA\tB\tC");
        assert_eq!(b.term.grid[Line(0)][Column(5)].c(), 'A');
        assert_eq!(b.term.grid[Line(0)][Column(19)].c(), 'B');
        // Untouched stops aren't written.
        let c = T::new(40, 4);
        let snap = String::from_utf8(c.term.snapshot_formatted()).unwrap();
        assert!(!snap.contains("\x1b[3g"));
    }

    #[test]
    fn saved_cursor_survives() {
        let mut a = T::new(20, 6);
        a.feed(b"\x1b[3;4H\x1b[35m\x1b7\x1b[0m\x1b[6;1Hend");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b8S");
        let style = |t: &T| t.term.grid.style_of(&t.term.grid[Line(2)][Column(3)]);
        assert_eq!(style(&a), style(&b));
    }

    /// A sink that records each write, and fails once it has taken
    /// `fail_after` bytes.
    struct Sink {
        writes: Vec<usize>,
        bytes: Vec<u8>,
        fail_after: usize,
    }

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.bytes.len() >= self.fail_after {
                return Err(std::io::Error::other("full"));
            }
            self.writes.push(buf.len());
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 1,000 lines of styled history: about 130 KB of snapshot, a few
    /// chunks.
    fn big() -> T {
        let mut a = T::new(80, 24);
        for i in 0..1_000 {
            let mut line = format!("{i:04}");
            for k in 0..7 {
                line.push_str(&format!("\x1b[3{}m {}", (i + k) % 8, "x".repeat(9)));
            }
            line.push_str("\x1b[0m\r\n");
            a.feed(line.as_bytes());
        }
        a
    }

    #[test]
    fn format_to_writes_what_format_returns_in_chunks() {
        let mut a = big();
        for alt in [false, true] {
            if alt {
                a.feed(b"\x1b[?1049h\x1b[Halt screen\x1b[44m");
            }
            for opts in [
                FormatOptions::snapshot(),
                FormatOptions::vt(),
                FormatOptions::plain().with_scrollback(true),
            ] {
                let whole = a.term.format(opts);
                let mut sink = Sink {
                    writes: Vec::new(),
                    bytes: Vec::new(),
                    fail_after: usize::MAX,
                };
                a.term.format_to(opts, &mut sink).unwrap();
                assert!(sink.bytes == whole.as_bytes(), "alt {alt}: {opts:?}");
                if opts.scrollback && opts.emit == Emit::Vt {
                    // Several writes, none much past a chunk (a row over).
                    assert!(sink.writes.len() > 1, "{:?}", sink.writes);
                    assert!(sink.writes.iter().all(|&n| n < CHUNK + 4096));
                }
            }
        }
        let mut v = Vec::new();
        a.term.snapshot_to(&mut v).unwrap();
        assert_eq!(v, a.term.snapshot_formatted());
    }

    #[test]
    fn format_to_stops_at_the_first_error() {
        let a = big();
        let mut sink = Sink {
            writes: Vec::new(),
            bytes: Vec::new(),
            fail_after: 1,
        };
        let err = a.term.snapshot_to(&mut sink).unwrap_err();
        assert_eq!(err.to_string(), "full");
        // One chunk went out; the walk stopped at the next.
        assert_eq!(sink.writes.len(), 1);
    }

    #[test]
    fn format_to_an_empty_terminal() {
        let a = T::new(10, 3);
        let mut v = Vec::new();
        a.term.snapshot_to(&mut v).unwrap();
        assert_eq!(v, a.term.snapshot_formatted());
    }

    #[test]
    fn saved_origin_mode_survives() {
        // Saved in origin mode, which is off now: restoring turns it on,
        // and the next CUP lands in the region.
        let mut a = T::new(20, 6);
        a.feed(b"\x1b[2;5r\x1b[?6h\x1b[2;3H\x1b7\x1b[?6l\x1b[6;1Hend");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid.saved_origin);
        same(&mut a, &mut b, b"\x1b8S\x1b[1;1HT");
        assert!(b.term.mode().contains(Mode::ORIGIN));

        // Saved outside it, with origin mode on now: restoring turns it off.
        let mut a = T::new(20, 6);
        a.feed(b"\x1b[4;4H\x1b7\x1b[2;5r\x1b[?6h\x1b[2;2Hin");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert!(!b.term.grid.saved_origin);
        same(&mut a, &mut b, b"\x1b8S\x1b[1;1HT");
        assert!(!b.term.mode().contains(Mode::ORIGIN));
    }

    #[test]
    fn primary_origin_mode_survives_under_the_alt_screen() {
        // The shell set origin mode, a program entered the alt screen and
        // reset it: leaving gives the shell its origin mode back.
        let mut a = T::new(20, 6);
        a.feed(b"\x1b[2;5r\x1b[?6h$ \x1b[?1049h\x1b[?6l\x1b[r\x1b[3;3Halt");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b[?1049l\x1b[1;1HT");
        assert!(b.term.mode().contains(Mode::ORIGIN));
    }

    /// A snapshot's OSC 7, for a working directory of `dir`.
    fn osc7(dir: &str) -> Option<String> {
        let mut a = T::new(20, 4);
        a.term.current_directory = Some(dir.into());
        let snapshot = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        let at = snapshot.find("\x1b]7;")?;
        Some(snapshot[at..].to_string())
    }

    #[test]
    fn directories_as_file_urls() {
        assert_eq!(
            osc7("/tmp/a b:c").as_deref(),
            Some("\x1b]7;file:///tmp/a%20b:c\x1b\\")
        );
        // Windows keeps `file:///C:/...` as `C:/...`: the URL gets the
        // empty host's slash back, or `C:` would read as the host. Other
        // platforms keep the slash, so a path without one isn't a URL's.
        let drive = osc7("C:/Users/me too");
        if cfg!(windows) {
            assert_eq!(
                drive.as_deref(),
                Some("\x1b]7;file:///C:/Users/me%20too\x1b\\")
            );
        } else {
            assert_eq!(drive, None);
        }
    }

    #[test]
    fn directories_survive() {
        let mut inputs = vec![&b"\x1b]7;file:///C:/Users/me%20too\x07"[..]];
        // OSC 9;9 with a Windows path: no `file://` form for it elsewhere.
        if cfg!(windows) {
            inputs.push(b"\x1b]9;9;C:\\Users\\me\x07");
        }
        for input in inputs {
            let mut a = T::new(20, 4);
            a.feed(input);
            assert!(a.term.current_directory.is_some(), "{input:?}");
            let b = a.copy();
            assert_same(&a, &b);
            assert_eq!(b.term.current_directory, a.term.current_directory);
        }
    }

    #[test]
    fn cursor_style_title_and_directory() {
        let mut a = T::new(20, 4);
        a.feed(b"\x1b[5 q\x1b]2;my title\x07\x1b]7;file:///tmp/a%20b\x07\x1b[?25l");
        let b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.cursor_shape, CursorShape::Beam);
        assert!(b.term.blinking_cursor);
        assert_eq!(b.term.title, "my title");
        // (The URL's leading slash is kept on Windows too, but before a
        // drive letter.)
        assert_eq!(
            b.term.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/a b"))
        );
        assert!(!b.term.mode().contains(Mode::SHOW_CURSOR));
    }

    /// A written space is content to rio's reflow, so it comes along
    /// at the end of a row too (with marks on it, those).
    #[test]
    fn written_trailing_spaces_come_along() {
        let mut a = T::new(16, 4);
        a.feed(b"abcdefgh      \r\n$ ");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.grid[Line(0)][Column(13)].c(), ' ');
        assert_eq!(b.term.grid[Line(1)][Column(1)].c(), ' ');
        a.term.resize(CrosswordsSize::new(10, 4));
        b.term.resize(CrosswordsSize::new(10, 4));
        assert_same(&a, &b);

        let mut a = T::new(10, 3);
        a.feed("ab \u{301}".as_bytes());
        let b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.text(), "ab \u{301}");
    }

    /// Cells never written between written ones are stepped over: they
    /// stay unwritten, and a link around them stays one link.
    #[test]
    fn cells_never_written_are_stepped_over() {
        let ids = |t: &T, cols: &[usize]| -> Vec<Option<String>> {
            cols.iter()
                .map(|&c| {
                    let g = &t.term.grid;
                    cell_link(g, &g[Line(0)][Column(c)]).map(|l| l.id().to_owned())
                })
                .collect()
        };
        let mut a = T::new(10, 3);
        a.feed(b"\x1b]8;;http://x\x1b\\ab\x1b[5Gcd");
        let vt = a.term.format(FormatOptions::snapshot());
        assert!(vt.contains("ab\x1b[2Ccd"), "{vt:?}");
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(0)][Column(2)].is_default());
        assert!(b.term.grid[Line(0)][Column(3)].is_default());
        let got = ids(&b, &[0, 1, 4, 5]);
        assert!(
            got[0].is_some() && got.iter().all(|id| *id == got[0]),
            "{got:?}"
        );

        // The link the cursor writes in goes on as the same one.
        let mut a = T::new(10, 3);
        a.feed(b"\x1b]8;;http://x\x1b\\ab");
        let mut b = a.copy();
        a.feed(b"cd");
        b.feed(b"cd");
        let got = ids(&b, &[0, 1, 2, 3]);
        assert!(
            got[0].is_some() && got.iter().all(|id| *id == got[0]),
            "{got:?}"
        );
    }

    /// First on a row the client wraps onto, and on a row a wrap at the
    /// bottom filled with the pen, cells never written are erased again.
    #[test]
    fn cells_never_written_on_a_wrapped_row_stay_unwritten() {
        // The wrapped-onto row's first cell.
        let mut a = T::new(5, 3);
        a.feed(b"abcdefgh\x1b[2;1H\x1b[X");
        assert!(a.term.grid[Line(1)][Column(0)].is_default());
        let b = a.copy();
        assert_same(&a, &b);
        assert!(b.term.grid[Line(0)][Column(4)].wrapline());
        assert!(b.term.grid[Line(1)][Column(0)].is_default());

        // A wrap the client makes at the bottom (the original made it
        // higher up, on a row still blank), in a pen with a background.
        let mut a = T::new(5, 2);
        a.feed(b"t1\r\n\r\n\x1b[Habcde\x1b[44mf\x1b[0m\x1b[4Gh");
        assert_eq!(a.term.grid.history_size(), 1);
        assert!(a.term.grid[Line(1)][Column(1)].is_default());
        let b = a.copy();
        assert_same(&a, &b);
        for col in [1, 2] {
            assert!(b.term.grid[Line(1)][Column(col)].is_default(), "{col}");
        }
    }

    /// The blank that wraps the client onto a row whose first cell was
    /// never written goes as output: under the prompt content a prompt
    /// that ran a command leaves the client in, the wrap would mark the
    /// row a continuation of it.
    #[test]
    fn a_wrap_onto_a_cell_never_written_after_a_command_start() {
        let mut a = T::new(6, 2);
        a.feed(b"h0\r\n\x1b]133;A\x07$ \x1b]133;C\x07abcdef\x1b[2;1H\x1b[X\x1b[2;2Hx\x1b[1;4H");
        assert_eq!(a.term.grid.history_size(), 1);
        assert!(a.term.grid[Line(1)][Column(0)].is_default());
        let b = a.copy();
        assert_same(&a, &b);
        assert_eq!(a.shell(), b.shell());
        assert!(b.term.grid[Line(1)][Column(0)].is_default());
    }

    /// A grapheme that would widen the last column's cell with autowrap
    /// off is dropped, so the client doesn't widen (and wrap) it either.
    #[test]
    fn a_grapheme_with_no_room_to_widen() {
        let mut a = T::new(7, 3);
        a.feed("\x1b[?7labcdef\u{2764}\u{fe0f}\x1b[?7h\r\nl2\r\nl3\r\nl4".as_bytes());
        let b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.grid.history_size(), 1);

        let mut a = T::new(7, 3);
        a.feed("\x1b[?7labcdef\u{2764}\u{fe0f}".as_bytes());
        let b = a.copy();
        assert_same(&a, &b);
    }

    /// CBT drops a pending wrap, so a copy's cursor is where it is.
    #[test]
    fn a_backward_tab_after_a_full_row() {
        let mut a = T::new(10, 3);
        a.feed(b"abcdefghij\x1b[Z");
        let mut b = a.copy();
        assert_same(&a, &b);
        a.feed(b"X");
        b.feed(b"X");
        assert_same(&a, &b);
        assert_eq!(a.term.grid[Line(0)][Column(8)].c(), 'X');
    }

    #[test]
    fn a_titles_control_characters_stay_out() {
        let mut a = T::new(20, 4);
        a.term.title = "a\u{7}b\u{1b}\u{9b}c".into();
        let vt = a.term.format(FormatOptions::snapshot());
        assert!(vt.contains("\x1b]2;abc\x1b\\"), "{vt:?}");
        assert_eq!(a.copy().term.title, "abc");

        a.term.title = "\u{7}\u{1b}".into();
        let vt = a.term.format(FormatOptions::snapshot());
        assert!(!vt.contains("]2;"), "{vt:?}");
    }

    /// Every cell of the history and both screens: text, style, link,
    /// soft wrap.
    #[allow(clippy::type_complexity)]
    fn cells(t: &T) -> Vec<(String, String, Style, Option<String>, bool)> {
        let mut out = Vec::new();
        let mut grids = vec![&t.term.grid];
        if t.term.mode().contains(Mode::ALT_SCREEN) {
            grids.push(&t.term.inactive_grid);
        }
        for grid in grids {
            let top = -(grid.history_size() as i32);
            for line in top..grid.screen_lines() as i32 {
                for col in 0..grid.columns() {
                    let pos = Pos::new(Line(line), Column(col));
                    let square = grid[pos];
                    // As it shows: a cell never written is a blank, and a
                    // blank's attributes that draw nothing don't matter.
                    let mut text: String = grid
                        .cell_text(pos)
                        .map(|c| if c == '\0' || c == '\t' { ' ' } else { c })
                        .collect();
                    let mut style = grid.style_of(&square);
                    if text == " " && !style.renders_on_blank() {
                        style = Style::default();
                    }
                    // A wide character's second half shows as a blank, kept
                    // or not; so does a broken half.
                    // And a double-width character in a narrow cell with
                    // no orphaned half after it to take (not one VS15 made
                    // narrow, which shows as itself).
                    let row = &grid[Line(line)][..];
                    // (Which can't be made in the last column, where its
                    // pair doesn't fit: a blank there.)
                    let narrow_wide = !square.is_wide()
                        && crate::codepoint_width::codepoint_width(square.c() as u32)
                            == Some(2);
                    let vs15 = grid.cell_text(pos).any(|c| c == '\u{fe0e}');
                    let squeezed = narrow_wide
                        && if vs15 {
                            row.len() > 1 && col + 1 == row.len()
                        } else {
                            !(col + 1 < row.len() && row[col + 1].is_spacer())
                        };
                    // The blank a wide character leaves where it didn't
                    // fit takes the character's style in the copy.
                    // (Where one does start the next row; an orphaned one
                    // is a blank in its own style.)
                    let rows = grid.screen_lines() as i32;
                    // (Not one that lost its second half since.)
                    let kept_lead = square.is_leading_spacer()
                        && line + 1 < rows
                        && grid[Line(line + 1)][Column(0)].is_wide()
                        && !broken_half(&grid[Line(line + 1)][..], 0);
                    if kept_lead {
                        style = Style::default();
                    }
                    if square.is_spacer() || broken_half(row, col) || squeezed {
                        text = " ".into();
                        if !style.renders_on_blank() {
                            style = Style::default();
                        }
                    }
                    let link = cell_link(grid, &square)
                        .map(|l| l.uri().to_owned())
                        .filter(|_| !kept_lead);
                    // (The bottom row's wrap into nothing, which a scroll
                    // down can leave, is not carried.)
                    let wrap = col + 1 == grid.columns()
                        && line + 1 < grid.screen_lines() as i32
                        && square.wrapline();
                    out.push((format!("{line},{col}"), text, style, link, wrap));
                }
            }
        }
        out
    }

    fn first_difference(a: &T, b: &T, seed: usize, when: &str, input: &str) {
        let (ca, cb) = (cells(a), cells(b));
        let diff = ca.iter().zip(&cb).find(|(x, y)| x != y);
        if diff.is_some() || ca.len() != cb.len() {
            panic!(
                "seed {seed}{when} ({}x{}): {diff:?}\ninput: {input:?}\nsnapshot: {:?}\nhistory {} vs {}\na: {:?}\nb: {:?}",
                a.term.columns(),
                a.term.screen_lines(),
                String::from_utf8_lossy(&a.term.snapshot_formatted()),
                a.term.grid.history_size(),
                b.term.grid.history_size(),
                a.text(),
                b.text()
            );
        }
    }

    /// The first row of the prompt at or above `line` on `g`, as
    /// `prompt_start_at_or_above` finds it.
    fn prompt_start(g: &Grid<Square>, line: i32) -> Option<i32> {
        let top = -(g.history_size() as i32);
        let mark = |line: i32| g[Line(line)].semantic_prompt;
        let mut line = line;
        while line >= top && mark(line) == SemanticPrompt::None {
            line -= 1;
        }
        if line < top {
            return None;
        }
        if mark(line) == SemanticPrompt::PromptContinuation {
            while line > top && mark(line - 1) == SemanticPrompt::PromptContinuation {
                line -= 1;
            }
            if line > top && mark(line - 1) == SemanticPrompt::Prompt {
                line -= 1;
            }
        }
        Some(line)
    }

    /// Shell integration state a snapshot can't give a client (see the
    /// module docs), on either screen:
    /// - prompt content on a row with no mark, in its cells or where the
    ///   cursor is: only a mark (`P`) turns the client to prompt content;
    /// - a mark with no prompt seen: input (`B`) carried over a line feed
    ///   marks the next row, where a copy's mark takes a `P`;
    /// - a wide character of prompt first on a row wrapped onto from one
    ///   with no mark (its `P` comes after the cell, which a rewrite would
    ///   split from the blank it left above);
    /// - a row flagged as having run a command that its `C` can't reach:
    ///   not the first row of its prompt, or one with no prompt or input
    ///   left on it (a `C` there takes the row's mark, then flags the
    ///   prompt above);
    /// - a command running whose `C`, written where the cursor is, would
    ///   flag a prompt that didn't run it or take the cursor row's mark.
    /// - a wide character's second half holding other content than it (a
    ///   cluster widened by what joined it later), which a copy writes as
    ///   one;
    /// - any of it on a screen one column wide, where the client's cursor
    ///   is always on the first column, where a `C` takes the row's mark.
    fn beyond_shell_integration(t: &T) -> bool {
        let mut grids = vec![&t.term.grid];
        if t.term.mode().contains(Mode::ALT_SCREEN) {
            grids.push(&t.term.inactive_grid);
        }
        let running = t.term.command_started_at.is_some();
        if t.term.columns() == 1 {
            return true;
        }
        grids.into_iter().any(|g| {
            let top = -(g.history_size() as i32);
            let unmarked =
                |line: i32| g[Line(line)].semantic_prompt == SemanticPrompt::None;
            let has = |line: i32, content: SemanticContent| {
                g[Line(line)][..]
                    .iter()
                    .any(|c| c.semantic_content() == content)
            };
            let output_only = |line: i32| {
                !has(line, SemanticContent::Prompt) && !has(line, SemanticContent::Input)
            };
            let cursor = g.cursor.pos;
            if g.semantic.content == SemanticContent::Prompt && unmarked(cursor.row.0) {
                return true;
            }
            // (Each screen's state is finished with that `C`.)
            if running {
                let flagged = prompt_start(g, cursor.row.0)
                    .is_none_or(|start| g[Line(start)].command_start());
                let takes_mark = !unmarked(cursor.row.0)
                    && (cursor.col.0 == 0 || output_only(cursor.row.0));
                if !flagged || takes_mark {
                    return true;
                }
            }
            (top..g.screen_lines() as i32).any(|line| {
                let first = g[Line(line)][Column(0)];
                (unmarked(line) && has(line, SemanticContent::Prompt))
                    || (!g.semantic.seen && !unmarked(line))
                    || (line > top
                        && unmarked(line - 1)
                        && first.is_wide()
                        && first.semantic_content() == SemanticContent::Prompt)
                    || (g[Line(line)].command_start()
                        && (output_only(line) || prompt_start(g, line) != Some(line)))
                    || {
                        let row = &g[Line(line)][..];
                        (1..row.len()).any(|col| {
                            row[col].is_spacer()
                                && row[col - 1].is_wide()
                                && row[col].semantic_content()
                                    != row[col - 1].semantic_content()
                        })
                    }
            })
        })
    }

    fn shell_difference(a: &T, b: &T, seed: usize, when: &str, input: &str) {
        let (sa, sb) = (a.shell(), b.shell());
        if sa == sb {
            return;
        }
        let row = sa.0.iter().zip(&sb.0).position(|(x, y)| x != y);
        let top = -(a.term.grid.history_size() as i32);
        panic!(
            "seed {seed}{when} ({}x{}): shell integration differs at row {:?}: {:?} vs {:?}\nstate {:?} vs {:?}, clock {} vs {}\noutput {:?} vs {:?}\nrows a: {:?}\nrows b: {:?}\ncursor {:?}\ninput: {input:?}\nsnapshot: {:?}",
            a.term.columns(),
            a.term.screen_lines(),
            row.map(|r| r as i32 + top),
            row.map(|r| &sa.0[r]),
            row.map(|r| &sb.0[r]),
            sa.1, sb.1, sa.2, sb.2, sa.3, sb.3,
            sa.0, sb.0, a.cursor(),
            String::from_utf8_lossy(&a.term.snapshot_formatted())
        );
    }

    #[test]
    fn random_terminals_round_trip() {
        let tokens: &[&str] = &[
            "hello",
            " ",
            "  ",
            "\t",
            "\r\n",
            "\n",
            "\r",
            "界",
            "e\u{301}",
            "\u{231a}",
            "\u{231a}\u{fe0e}",
            "x",
            "1234567890123",
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b[38;5;200m",
            "\x1b[48;2;1;2;3m",
            "\x1b[44m",
            "\x1b[39m",
            "\x1b[22;24m",
            "\x1b[7m",
            "\x1b[4:3;58;5;9m",
            "\x1b[0m",
            "\x1b[K",
            "\x1b[1K",
            "\x1b[J",
            "\x1b[2J",
            "\x1b[H",
            "\x1b[5;3H",
            "\x1b[3G",
            "\x1b[2A",
            "\x1b[1P",
            "\x1b[2@",
            "\x1b[S",
            "\x1b[T",
            "\x1b]8;;http://a\x1b\\",
            "\x1b]8;id=q;http://b\x1b\\",
            "\x1b]8;;\x1b\\",
            "\x1b[3g\x1b[5G\x1bH",
            "\x1b7",
            "\x1b8",
            "\x1b[2;4r",
            "\x1b[r",
            "\x1b[?6h",
            "\x1b[?6l",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[4h",
            "\x1b[4l",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b(0",
            "\x1b(B",
            "lqk",
            "\x1b[?2004h",
            "\x1b[>1u",
            "\x1b[<u",
            "\x1b[?25l",
            "\x1b[6 q",
            "\x1b]133;A\x07$ ",
            "\x1b]133;B\x07",
            "\x1b]133;I\x07",
            "\x1b]133;C\x07",
            "\x1b]133;D;0\x07",
            "\x1b]133;P;k=s\x07> ",
            "\x1b]133;N\x07",
        ];
        // Same input after the copy too: a short tail of plain tokens.
        let tail: &[&str] = &["Z", "\r\n", "ab", "\x1b[?1049l", "\x1b8", "q", "\t"];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = |n: usize| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as usize % n
        };
        for seed in 0..2_000 {
            let cols = 6 + rnd(20);
            let rows = 2 + rnd(8);
            let mut a = T::new(cols, rows);
            let mut input = String::new();
            for _ in 0..20 + rnd(300) {
                let token = tokens[rnd(tokens.len())];
                input.push_str(token);
                a.feed(token.as_bytes());
            }
            // A cursor with a pending wrap on a row that wraps on, which
            // only restoring a saved cursor makes, comes along only while
            // the saved cursor is that one too (see `write_state`).
            let g = &a.term.grid;
            let c = &g.cursor;
            let row = c.pos.row.0;
            let on_wrapped = c.should_wrap
                && row + 1 < g.screen_lines() as i32
                && g[Line(row)][Column(g.columns() - 1)].wrapline();
            let saved = &g.saved_cursor;
            if on_wrapped && !(saved.should_wrap && saved.pos == c.pos) {
                continue;
            }
            // A cursor waiting to wrap on the blank a wide character left
            // turns it into a plain blank when its wrap is restored.
            let on_lead =
                |g: &Grid<Square>, cur: &crate::crosswords::pos::Cursor<Square>| {
                    cur.should_wrap
                        && g[Line(cur.pos.row.0.clamp(0, g.screen_lines() as i32 - 1))]
                            [Column(g.columns() - 1)]
                        .is_leading_spacer()
                };
            let ig = &a.term.inactive_grid;
            if on_lead(g, &g.cursor)
                || on_lead(g, &g.saved_cursor)
                || on_lead(ig, &ig.cursor)
            {
                continue;
            }
            let mut b = a.copy();
            first_difference(&a, &b, seed, "", &input);
            // (Not the plain text: a tab copies as `\t` from the original
            // and as blanks from the copy, which can't hold one.)
            assert_eq!(a.term.grid.history_size(), b.term.grid.history_size());
            // DECRC of a cursor saved in origin mode, after the region
            // changed, leaves it outside the region with origin mode on
            // (as in xterm); no CUP reaches that, so a copy can't either.
            let region = &a.term.scroll_region;
            let row = a.term.grid.cursor.pos.row;
            let outside = a.term.mode().contains(Mode::ORIGIN)
                && (row < region.start || row >= region.end);
            if outside {
                continue;
            }
            assert_eq!(a.cursor(), b.cursor(), "seed {seed}: cursor");
            assert_eq!(
                a.term.mode().bits(),
                b.term.mode().bits(),
                "seed {seed}: modes"
            );
            assert_eq!(
                a.term.keyboard_mode(),
                b.term.keyboard_mode(),
                "seed {seed}: keyboard"
            );
            // A bottom row's wrap into nothing isn't carried (see the
            // module docs); scrolled up by the tail, it would show.
            let bottom_wraps = |g: &Grid<Square>| {
                g[Line(g.screen_lines() as i32 - 1)][Column(g.columns() - 1)].wrapline()
            };
            // Nor are split wide characters (blanks in the copy); input
            // that moves cells (insert mode) would carry the difference to
            // where it no longer reads as one.
            let split = |g: &Grid<Square>| {
                (-(g.history_size() as i32)..g.screen_lines() as i32).any(|line| {
                    let row = &g[Line(line)][..];
                    (0..row.len()).any(|col| {
                        let c = row[col];
                        // (A wide character's leftover blank at a row's end
                        // too: the copy's takes the character's pen.)
                        c.is_leading_spacer()
                            || broken_half(row, col)
                            || (!c.is_wide()
                                && crate::codepoint_width::codepoint_width(c.c() as u32)
                                    == Some(2))
                    })
                })
            };
            if bottom_wraps(&a.term.grid)
                || bottom_wraps(&a.term.inactive_grid)
                || split(&a.term.grid)
                || split(&a.term.inactive_grid)
            {
                continue;
            }
            // (After split characters: a copy's blank holds no output.)
            let shell_carried = !beyond_shell_integration(&a);
            if shell_carried {
                shell_difference(&a, &b, seed, "", &input);
            }
            // Insert mode (compared above) off for the tail: shifting cells
            // moves soft-wrap flags rio leaves on cells that are no longer
            // last in their row, invisible state a copy doesn't get.
            a.feed(b"\x1b[4l");
            b.feed(b"\x1b[4l");
            input.push_str("\u{0}TAIL\u{0}");
            for _ in 0..8 {
                let token = tail[rnd(tail.len())];
                input.push_str(token);
                a.feed(token.as_bytes());
                b.feed(token.as_bytes());
            }
            first_difference(
                &a,
                &b,
                seed,
                " after the tail (after NUL TAIL NUL)",
                &input,
            );
            assert_eq!(a.cursor(), b.cursor(), "seed {seed}: cursor after the tail");
            if shell_carried {
                shell_difference(&a, &b, seed, " after the tail", &input);
            }
        }
    }

    #[test]
    fn a_fresh_terminal_is_almost_nothing() {
        let a = T::new(20, 4);
        let snap = String::from_utf8(a.term.snapshot_formatted()).unwrap();
        assert_eq!(snap, "\x1b[0m\x1b[H\x1b[J\x1b[3J\x1b[1;1H\x1b[?25h");
    }

    #[test]
    fn plain_with_scrollback() {
        let mut a = T::new(20, 3);
        a.feed(b"a\r\nb\r\nc\r\nd\r\ne");
        assert_eq!(a.term.format(FormatOptions::plain()), "c\nd\ne");
        assert_eq!(a.text(), "a\nb\nc\nd\ne");
    }

    #[test]
    fn a_wide_character_that_wrapped_off_the_bottom() {
        // The bottom row ends in the blank a wide character left, the
        // character scrolled away: nothing of the row above comes in.
        let mut a = T::new(3, 2);
        a.feed("\r\nab界".as_bytes()).feed(b"\x1b[1T\x1b[1;1Hc");
        assert_eq!(a.term.format(FormatOptions::plain()), "c\nab");
        // The leading row of the history wraps into the next (the
        // character is there).
        let mut a = T::new(3, 1);
        a.feed("ab界\r\nx".as_bytes());
        assert_eq!(a.text(), "ab界\nx");
    }

    // Plain text.

    #[test]
    fn plain_joins_soft_wrapped_rows_and_keeps_hard_breaks() {
        let mut a = T::new(5, 6);
        a.feed(b"helloworld!\r\nnext\r\nabcdefghij");
        assert_eq!(
            a.term.format(FormatOptions::plain()),
            "helloworld!\nnext\nabcdefghij"
        );
    }

    #[test]
    fn plain_drops_trailing_blanks_but_keeps_blank_rows_between() {
        let mut a = T::new(10, 6);
        a.feed(b"a  \x1b[44m  \x1b[0m\r\n\r\n\r\n  b   \r\n\r\n");
        assert_eq!(a.term.format(FormatOptions::plain()), "a\n\n\n  b");
        // Nothing at all is nothing.
        assert_eq!(T::new(10, 6).term.format(FormatOptions::plain()), "");
    }

    #[test]
    fn plain_wide_characters_once_each() {
        let mut a = T::new(6, 3);
        // The third one doesn't fit on the first row and wraps.
        a.feed("界界 界x".as_bytes());
        assert_eq!(a.term.format(FormatOptions::plain()), "界界 界x");
        let mut a = T::new(4, 3);
        a.feed("界\r\n x界".as_bytes());
        assert_eq!(a.term.format(FormatOptions::plain()), "界\n x界");
    }

    #[test]
    fn plain_scrollback_joins_a_line_wrapped_into_the_screen() {
        let mut a = T::new(4, 2);
        a.feed(b"0123456789\r\nx");
        assert!(a.term.grid.history_size() > 0);
        assert_eq!(a.term.format(FormatOptions::plain()), "89\nx");
        assert_eq!(a.text(), "0123456789\nx");
    }

    // VT output.

    #[test]
    fn vt_writes_a_style_once_for_a_run_and_resets_it_before_plain_text() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b[1;31mbold\x1b[0m plain \x1b[1;31mbold");
        let s = a.term.format(FormatOptions::vt());
        assert_eq!(s.matches("\x1b[0;1;31m").count(), 2, "{s:?}");
        assert!(
            s.contains("\x1b[0;1;31mbold\x1b[0m plain \x1b[0;1;31mbold"),
            "{s:?}"
        );
    }

    #[test]
    fn vt_without_trim_keeps_blank_rows_at_the_bottom() {
        let mut a = T::new(4, 4);
        a.feed(b"ab\x1b[44m\x1b[4;1H\x1b[0m");
        let trimmed = a.term.format(FormatOptions::vt());
        let full = a.term.format(FormatOptions::vt().with_trim(false));
        assert_eq!(trimmed.matches("\r\n").count(), 0, "{trimmed:?}");
        assert_eq!(full.matches("\r\n").count(), 3, "{full:?}");
        // Either way, the cursor ends on the bottom row.
        for s in [trimmed, full] {
            let mut b = T::new(4, 4);
            b.feed(s.as_bytes());
            let screen = |t: &T| t.term.format(FormatOptions::plain());
            assert_eq!(screen(&b), screen(&a));
            assert_eq!(b.cursor(), a.cursor());
        }
    }

    #[test]
    fn background_only_cells_and_gaps_survive() {
        let mut a = T::new(12, 4);
        // A gap the cursor stepped over, blanks with only a background,
        // a background erased to the row's end, and an erased gap inside.
        a.feed(b"ab\x1b[6Gcd\r\n\x1b[41m  \x1b[0mx\r\n\x1b[42m\x1b[K\x1b[0m\r\nxyz\x1b[45m\x1b[1;2H\x1b[2X");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(cells(&a), cells(&b));
        same(&mut a, &mut b, b"\x1b[0m\x1b[3;3HZ");
        assert_eq!(cells(&a), cells(&b));
    }

    #[test]
    fn styles_survive_cell_by_cell() {
        let mut a = T::new(30, 4);
        a.feed(
            b"\x1b[1mB\x1b[2mD\x1b[22;3mI\x1b[23;4:3mU\x1b[58;2;1;2;3mC\x1b[24;59;5mK\
              \x1b[25;7mR\x1b[27;8mH\x1b[28;9mS\x1b[29;38;5;123mF\x1b[48;2;9;8;7mG\
              \x1b[39;49;91;102mN\x1b[0m.\r\n\x1b[4:2mdouble\x1b[4:4mdot\x1b[4:5mdash",
        );
        let b = a.copy();
        assert_same(&a, &b);
        assert_eq!(cells(&a), cells(&b));
    }

    #[test]
    fn a_combining_mark_on_a_trailing_blank() {
        let mut a = T::new(10, 3);
        a.feed("a \u{301}\r\nb".as_bytes());
        let b = a.copy();
        assert_eq!(cells(&a), cells(&b));
    }

    #[test]
    fn a_flag_in_the_last_column_without_autowrap() {
        // A flag (two regional indicators) or an emoji made wide by VS16,
        // kept in one narrow cell where autowrap is off.
        // Also where autowrap comes back and the row wraps on.
        for input in [
            "\x1b[?7l\x1b[5G\u{1f1fa}\u{1f1f8}",
            "\x1b[?7l\x1b[5G\u{263a}\u{fe0f}",
            "\x1b[?7l\x1b[5G\u{1f1fa}\u{1f1f8}\x1b[?7hx",
            "\x1b[?7l\x1b[5G\u{263a}\u{fe0f}\x1b[?7hx",
            "\x1b[?1049h\x1b[?7l\x1b[5G\u{1f1fa}\u{1f1f8}\x1b[?7hx",
        ] {
            let mut a = T::new(5, 3);
            a.feed(input.as_bytes());
            assert!(!a.term.grid[Line(0)][Column(4)].is_wide());
            let mut b = a.copy();
            assert_eq!(cells(&a), cells(&b), "{input:?}");
            same(&mut a, &mut b, b"\r\nx");
        }
    }

    #[test]
    fn neighbours_that_would_join_stay_apart() {
        // Each written after the one to its right: two regional
        // indicators, and an emoji ending in a joiner before another.
        // Three in a row too, each of which would join the one before.
        for input in [
            "\x1b[2G\u{1f1fa}\x1b[1G\u{1f1f8}",
            "\x1b[3G\u{1f466}\x1b[1G\u{1f469}\u{200d}",
            "\x1b[3G\u{1f1fa}\x1b[2G\u{1f1f8}\x1b[1G\u{1f1e6}",
            "\x1b[5G\u{1f466}\x1b[3G\u{1f469}\u{200d}\x1b[1G\u{1f468}\u{200d}",
        ] {
            let mut a = T::new(8, 2);
            a.feed(input.as_bytes());
            let b = a.copy();
            assert_eq!(cells(&a), cells(&b), "{input:?}");
        }
    }

    // Hyperlinks.

    #[test]
    fn a_link_with_a_gap_in_it() {
        // The cells the cursor stepped over have no link: the copy's
        // don't either, and the cells on both sides of them do.
        let mut a = T::new(20, 3);
        a.feed(b"\x1b]8;;https://example.com\x1b\\ab\x1b[5Gcd\x1b]8;;\x1b\\");
        let b = a.copy();
        assert_eq!(b.links(), a.links());
        assert_eq!(
            b.links().iter().map(|l| l.1).collect::<Vec<_>>(),
            [0, 1, 4, 5]
        );
    }

    #[test]
    fn one_link_after_another_and_a_row_without_any() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b]8;;https://a.example\x1b\\ab\x1b]8;;https://b.example\x1b\\cd\r\n\x1b]8;;\x1b\\ef");
        let b = a.copy();
        assert_eq!(b.links(), a.links());
        // Closed before the next row's text.
        assert!(!b.links().iter().any(|l| l.0 == 1));
    }

    #[test]
    fn links_with_the_same_uri_and_different_ids_stay_apart() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b]8;id=1;https://same\x1b\\ab\x1b]8;id=2;https://same\x1b\\cd\x1b]8;;\x1b\\");
        let b = a.copy();
        let ids = |t: &T| {
            (0..4)
                .map(|c| {
                    t.term
                        .cell_hyperlink(Line(0), Column(c))
                        .map(|l| l.id().to_owned())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&b), ids(&a));
        assert_ne!(ids(&b)[1], ids(&b)[2]);
    }

    #[test]
    fn a_link_on_a_wide_character_that_wrapped() {
        // The blanks before the wide character that went on to the next
        // row are outside the link.
        let mut a = T::new(10, 4);
        a.feed("\x1b]8;;https://example.com\x1b\\abc\x1b[10G界\x1b]8;;\x1b\\".as_bytes());
        let mut b = a.copy();
        assert_eq!(a.text(), b.text());
        assert_eq!(b.links(), a.links());
        same(&mut a, &mut b, b"!");
    }

    // The terminal's state.

    #[test]
    fn a_scroll_region_scrolls_the_same_after() {
        let mut a = T::new(10, 6);
        a.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[2;4r\x1b[4;1H");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.scroll_region, a.term.scroll_region);
        same(&mut a, &mut b, b"\nx\n\ny\x1b[2;1H\x1bMz");
        assert_eq!(a.term.grid.history_size(), b.term.grid.history_size());
    }

    #[test]
    fn a_one_row_region_at_the_bottom() {
        // DECSTBM wants two rows, but a region past the screen's end
        // clamps to its last one.
        let mut a = T::new(10, 4);
        a.feed(b"1\r\n2\r\n3\r\n4\x1b[4;9r");
        assert_eq!(a.term.scroll_region, Line(3)..Line(4));
        let mut b = a.copy();
        assert_eq!(b.term.scroll_region, a.term.scroll_region);
        same(&mut a, &mut b, b"\x1b[4;1Hx\ny\nz");
    }

    #[test]
    fn cursor_in_origin_mode_without_a_region() {
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?6h\x1b[3;5H");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"x\x1b[1;1Hy\x1b[2;8r\x1b[1;1Hz");
    }

    #[test]
    fn cursor_in_origin_mode_waiting_to_wrap() {
        let mut a = T::new(5, 6);
        a.feed(b"\x1b[2;4r\x1b[?6h\x1b[3;1Habcde");
        assert!(a.term.grid.cursor.should_wrap);
        let mut b = a.copy();
        assert_same(&a, &b);
        // Wrapping at the region's bottom scrolls the region.
        same(&mut a, &mut b, b"f");
        assert_eq!(cells(&a), cells(&b));
    }

    #[test]
    fn all_tab_stops_cleared() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b[3g");
        let mut b = a.copy();
        same(&mut a, &mut b, b"\tx");
        assert_eq!(b.cursor().0.col, Column(19));
        assert_eq!(b.term.tabs.tabs, a.term.tabs.tabs);
    }

    #[test]
    fn tab_stops_off_the_eighth_columns() {
        let mut a = T::new(30, 3);
        a.feed(b"\x1b[3G\x1bH\x1b[9G\x1b[g\x1b[30G\x1bH\r");
        let mut b = a.copy();
        assert_eq!(b.term.tabs.tabs, a.term.tabs.tabs);
        same(&mut a, &mut b, b"\t1\t2\t3\t4\t5");
    }

    #[test]
    fn shifted_out_and_other_slots_of_line_drawing() {
        // G1 shifted in with SO, and G2 and G3 designated too.
        let mut a = T::new(20, 3);
        a.feed(b"\x1b)0\x1b*0\x1b+0\x0eqx");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.active_charset, a.term.active_charset);
        same(&mut a, &mut b, b"lqk\x0fqx");
        assert!(b.text().contains("─│┌─┐qx"), "{:?}", b.text());
    }

    #[test]
    fn keyboard_flags_set_in_place_over_pushed_ones() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b[>1u\x1b[>2u\x1b[=5;1u\x1b[=8;2u\x1b[=4;3u");
        let mut b = a.copy();
        assert_eq!(b.term.keyboard_mode_stack, a.term.keyboard_mode_stack);
        assert_eq!(b.term.keyboard_mode_idx, a.term.keyboard_mode_idx);
        for _ in 0..3 {
            same(&mut a, &mut b, b"\x1b[<u");
            assert_eq!(b.term.keyboard_mode(), a.term.keyboard_mode());
        }
    }

    #[test]
    fn a_directory_with_bytes_to_escape() {
        let mut a = T::new(20, 3);
        a.feed(b"\x1b]7;file:///tmp/%E7%95%8C%3B%25x\x07");
        let b = a.copy();
        assert!(a.term.current_directory.is_some());
        assert_eq!(b.term.current_directory, a.term.current_directory);
    }

    #[test]
    fn a_title_with_separators_and_wide_text() {
        let mut a = T::new(20, 3);
        a.feed("\x1b]0;vim a;b \u{754c} = 1\x07".as_bytes());
        let b = a.copy();
        assert_eq!(b.term.title, a.term.title);
    }

    #[test]
    fn a_marked_cell_inside_a_link() {
        let mut a = T::new(20, 3);
        a.feed("\x1b]8;;http://a\x1b\\xe\u{301}yz\x1b]8;;\x1b\\".as_bytes());
        let b = a.copy();
        assert_eq!(cells(&a), cells(&b));
        assert_eq!(b.links().len(), 4);
    }

    // The cursor and DECSC.

    #[test]
    fn a_pending_wrap_over_an_erased_cell() {
        // Saving keeps the pending wrap and erasing the row clears the
        // cell under it: restoring leaves one over a blank.
        let mut a = T::new(4, 2);
        a.feed(b"abcd\x1b7\x1b[2K\x1b8");
        assert!(a.term.grid.cursor.should_wrap);
        let mut b = a.copy();
        // The copy waits to wrap the same way, but only writing the cell
        // gets it there: that one is a written blank in the copy (which a
        // copy of the copy keeps).
        assert_eq!(a.text(), b.text());
        assert_eq!(a.cursor(), b.cursor());
        assert!(b.term.grid.cursor.should_wrap);
        assert_same(&b, &b.copy());
        same(&mut a, &mut b, b"X");
    }

    #[test]
    fn a_saved_cursor_waiting_to_wrap() {
        let mut a = T::new(5, 5);
        a.feed(b"\x1b[1;5HA\x1b7\x1b[1;1HB");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b8X");
        assert_eq!(b.term.grid[Line(1)][Column(0)].c(), 'X');
    }

    #[test]
    fn waiting_to_wrap_on_a_wrapped_row_at_the_regions_bottom() {
        // Saved waiting to wrap on a row that wraps, which a region set
        // afterwards ends on; the second time restored there too. The
        // row wraps on in the copy, and the next character scrolls the
        // region the same.
        for input in [
            &b"\x1b[2;1HABCDE\x1b7F\x1b[1;2r"[..],
            b"\x1b[2;1HABCDE\x1b7F\x1b[1;2r\x1b8",
        ] {
            let mut a = T::new(5, 5);
            a.feed(input);
            assert!(a.term.grid[Line(1)][Column(4)].wrapline());
            let mut b = a.copy();
            assert_eq!(cells(&a), cells(&b), "{input:?}");
            same(&mut a, &mut b, b"\x1b8X");
            assert_eq!(cells(&a), cells(&b), "{input:?}");
        }
    }

    #[test]
    fn decsc_saves_the_pen_link_and_charsets_with_the_position() {
        let mut a = T::new(20, 4);
        a.feed(b"\x1b[2;3H\x1b[4;35m\x1b]8;;https://s\x1b\\\x1b(0\x1b7\x1b[0m\x1b]8;;\x1b\\\x1b(B\x1b[4;1Hplain");
        let mut b = a.copy();
        assert_eq!(state(&a), state(&b));
        same(&mut a, &mut b, b"\x1b8q");
        assert_eq!(state(&a), state(&b));
        assert_eq!(b.links(), [(1, 2, "https://s".to_owned())]);
    }

    #[test]
    fn decrc_after_the_region_changed() {
        // Saved in origin mode at the region's top-left; the region moved
        // since. Restoring puts the cursor where it was saved.
        let mut a = T::new(10, 8);
        a.feed(b"\x1b[2;4r\x1b[?6h\x1b7\x1b[?6l\x1b[5;7r");
        let mut b = a.copy();
        assert_eq!(state(&a), state(&b));
        same(&mut a, &mut b, b"\x1b8X\x1b[1;1HY\x1b[10BZ");
        assert_eq!(state(&a), state(&b));
    }

    #[test]
    fn the_primary_cursor_under_the_alt_screen_with_its_pen() {
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[1;32m\x1b]8;;https://p\x1b\\\x1b)0\x0e$ \x1b[?1049h\x1b[0m\x1b]8;;\x1b\\\x0fvim\x1b7");
        let mut b = a.copy();
        assert_eq!(state(&a), state(&b));
        same(&mut a, &mut b, b"\x1b[?1049lqx");
        assert_eq!(state(&a), state(&b));
        assert_eq!(b.links(), a.links());
    }

    // Cursor movement and origin mode, round-tripped.

    #[test]
    fn cuu_and_cud_from_a_restored_cursor_stop_at_the_margins() {
        let mut a = T::new(10, 8);
        a.feed(b"\x1b[3;6r\x1b[5;2H");
        let mut b = a.copy();
        same(&mut a, &mut b, b"\x1b[9A");
        assert_eq!(b.cursor().0.row, Line(2));
        same(&mut a, &mut b, b"\x1b[9B");
        assert_eq!(b.cursor().0.row, Line(5));
        same(&mut a, &mut b, b"\x1b[8;1H\x1b[9A");
        assert_eq!(b.cursor().0.row, Line(2));
        same(&mut a, &mut b, b"\x1b[1;1H\x1b[9B");
        assert_eq!(b.cursor().0.row, Line(5));
    }

    #[test]
    fn cup_in_origin_mode_counts_from_the_region() {
        let mut a = T::new(5, 5);
        a.feed(b"\x1b[3;4r\x1b[?6h\x1b[1;1HX");
        assert_eq!(a.term.format(FormatOptions::plain()), "\n\nX");
        // And stops at its bottom.
        a.feed(b"\x1b[9;1HY");
        assert_eq!(a.term.format(FormatOptions::plain()), "\n\nX\nY");
        let b = a.copy();
        assert_eq!(state(&a), state(&b));
    }

    #[test]
    fn decom_while_waiting_to_wrap_homes_the_cursor() {
        let mut a = T::new(5, 5);
        a.feed(b"\x1b[2;4rabcde\x1b[?6h");
        assert!(!a.term.grid.cursor.should_wrap);
        assert_eq!(a.cursor().0, Pos::new(Line(1), Column(0)));
        a.feed(b"\x1b[?6l");
        assert_eq!(a.cursor().0, Pos::new(Line(0), Column(0)));
    }

    #[test]
    fn ris_turns_origin_mode_off_and_homes_the_cursor() {
        let mut a = T::new(10, 6);
        a.feed(b"\x1b[2;5r\x1b[?6h\x1b[3;5H\x1b7\x1b[?1049h\x1b[>3u\x1bc");
        assert!(!a.term.mode().contains(Mode::ORIGIN));
        assert_eq!(a.cursor(), (Pos::default(), false));
        assert_eq!(a.term.keyboard_mode(), crate::ansi::KeyboardModes::NO_MODE);
        let b = a.copy();
        assert_eq!(state(&a), state(&b));
    }

    /// Everything a checkpoint carries, as text to compare: the cells of
    /// both screens, the cursor and the saved one on each (position,
    /// pending wrap, pen, link, charsets, origin mode), modes, region, tab
    /// stops, charsets, both keyboard flag stacks, the keyboard, the cursor's
    /// look, title, directory and colors.
    fn state(t: &T) -> String {
        use crate::crosswords::pos::Cursor;
        let term = &t.term;
        let pen = |g: &Grid<Square>, c: &Cursor<Square>| {
            let link = cell_link(g, &c.template).map(|l| l.uri().to_owned());
            format!(
                "{:?} wrap {} {:?} {:?} {link:?}",
                c.pos, c.should_wrap, c.pending_style, c.charsets
            )
        };
        let (g, ig) = (&term.grid, &term.inactive_grid);
        let mut s = format!("{:?}\n", cells(t));
        let _ = writeln!(s, "cursor {}", pen(g, &g.cursor));
        let _ = writeln!(
            s,
            "saved {} origin {}",
            pen(g, &g.saved_cursor),
            g.saved_origin
        );
        if term.mode().contains(Mode::ALT_SCREEN) {
            let _ = writeln!(s, "primary cursor {}", pen(ig, &ig.cursor));
        }
        let _ = writeln!(
            s,
            "other saved {} origin {}",
            pen(ig, &ig.saved_cursor),
            ig.saved_origin
        );
        let _ = writeln!(
            s,
            "mode {:?} region {:?} tabs {:?} active {:?}",
            term.mode(),
            term.scroll_region,
            term.tabs.tabs,
            term.active_charset
        );
        let _ = writeln!(
            s,
            "keyboard {:?}@{} {:?}@{} {:?} other keys {}",
            term.keyboard_mode_stack,
            term.keyboard_mode_idx,
            term.inactive_keyboard_mode_stack,
            term.inactive_keyboard_mode_idx,
            term.keyboard_mode(),
            term.modify_other_keys
        );
        let _ = writeln!(
            s,
            "look {:?} {} {} title {:?} dir {:?}",
            term.cursor_shape,
            term.blinking_cursor,
            term.cursor_is_default,
            term.title,
            term.current_directory
        );
        for i in 0..crate::config::colors::term::COUNT {
            let _ = write!(s, "{:?}", term.colors[i]);
        }
        s
    }

    /// A terminal of `a`'s size rebuilt from its checkpoint.
    fn rebuilt(a: &T) -> T {
        let (cols, rows) = (a.term.columns(), a.term.screen_lines());
        let mut b = T::new(cols, rows);
        b.feed(
            a.term
                .format(FormatOptions::snapshot().with_palette(true))
                .as_bytes(),
        );
        b.parser.set_preceding_char(a.parser.preceding_char());
        b
    }

    /// `a` rebuilt is `a`, and stays it after `then`.
    fn resumes(cols: usize, rows: usize, input: &str, then: &str) {
        let mut a = T::new(cols, rows);
        a.feed(input.as_bytes());
        let mut b = rebuilt(&a);
        let (sa, sb) = (state(&a), state(&b));
        assert!(sa == sb, "{input:?} at the checkpoint\n{}", diff(&sa, &sb));
        a.feed(then.as_bytes());
        b.feed(then.as_bytes());
        let (sa, sb) = (state(&a), state(&b));
        assert!(sa == sb, "{input:?} after {then:?}\n{}", diff(&sa, &sb));
    }

    #[test]
    fn a_cluster_in_one_column_wraps_as_it_did() {
        // Nothing widens in one column: written with autowrap off, it
        // wouldn't wrap off the row above.
        resumes(1, 4, "x\u{1f1fa}\u{1f1f8}", "y");
        resumes(1, 4, "x\u{263a}\u{fe0f}", "y");
    }

    #[test]
    fn a_cluster_on_an_ascii_base_in_the_last_column() {
        resumes(5, 3, "\x1b[?7l\x1b[5G1\u{fe0f}\u{20e3}", "\x1b[?7hz");
        resumes(5, 3, "\x1b[?7l\x1b[5Go\u{1f3fd}", "\x1b[?7hz");
    }

    #[test]
    fn neighbours_stay_apart_up_to_the_last_column_and_across_a_wrap() {
        resumes(3, 2, "\x1b[3G\u{263a}\x1b[1G\u{263a}\u{fe0f}\u{200d}", "x");
        resumes(3, 2, "\x1b[3G\u{1f1fa}\x1b[2G\u{1f1f8}", "x");
        resumes(4, 3, "abc\u{1f1fa}x\x1b[2;1H\u{1f1f8}", "y");
    }

    #[test]
    fn a_cell_keeps_the_clustering_it_was_made_in() {
        resumes(8, 2, "\u{1f1fa}\u{1f1f8}\x1b[?2027l", "\u{1f1fa}\u{1f1f8}");
        resumes(8, 2, "\u{1f469}\u{200d}\u{1f466}\x1b[?2027l", "x");
        resumes(
            8,
            2,
            "\x1b[?2027l\u{2764}\u{fe0f}\u{1f1fa}\u{1f1f8}\x1b[?2027h",
            "\u{2764}\u{fe0f}",
        );
        // In history too, and on a line of both.
        resumes(
            8,
            2,
            "\u{1f1fa}\u{1f1f8}a\x1b[?2027l\u{1f1fa}\u{1f1f8}\r\n\r\n\r\n\x1b[?2027h",
            "x",
        );
    }

    #[test]
    fn a_mark_after_a_cell_never_written_stays_apart() {
        resumes(6, 2, "\x1b[2G\u{1f3fd}", "x");
        // And after one written.
        resumes(6, 2, "a\x1b[3Gb\x1b[2D\x1b[C\u{1f3fd}", "x");
    }

    #[test]
    fn a_wide_characters_leftover_blank_before_one_in_a_narrow_cell() {
        // Row 1 starts with a wide character in a narrow cell, its second
        // half orphaned after it: written as a pair, it wraps from the
        // blank row 0 ends in, which is left to it.
        let mut a = T::new(10, 3);
        a.feed("abcdefghi\u{754c}".as_bytes());
        a.term.grid[Line(1)][Column(0)].set_wide(Wide::Narrow);
        let b = rebuilt(&a);
        assert!(b.term.grid[Line(0)][Column(9)].is_leading_spacer());
        assert_eq!(a.text(), b.text());
    }

    #[test]
    fn rows_allocate_nothing_per_cell() {
        // A snapshot of CJK, emoji and marks into a sink that was used
        // before: no allocation in the walk (what it reserves up front
        // aside).
        let mut a = T::new(40, 4);
        for i in 0..200 {
            a.feed(format!("{i} \u{754c}\u{754c} \u{1f1fa}\u{1f1f8} e\u{301} \u{2764}\u{fe0f}\r\n").as_bytes());
        }
        let mut sink = Vec::new();
        a.term
            .format_to(FormatOptions::snapshot(), &mut sink)
            .unwrap();
        let before = crate::test_alloc::count();
        sink.clear();
        a.term
            .format_to(FormatOptions::snapshot(), &mut sink)
            .unwrap();
        assert!(
            crate::test_alloc::count() - before < 8,
            "{}",
            crate::test_alloc::count() - before
        );
    }

    /// A terminal fed P then Q, and one rebuilt from the first one's
    /// checkpoint after P (palette and REP's character included) then fed
    /// Q, end up the same: state compared at the checkpoint and after Q.
    #[test]
    fn random_checkpoints_resume_exactly() {
        let tokens: &[&str] = &[
            "\x1b]133;A\x07$ ",
            "\x1b]133;B\x07",
            "\x1b]133;I\x07",
            "\x1b]133;C\x07",
            "\x1b]133;D;0\x07",
            "\x1b]133;P;k=s\x07> ",
            "hello",
            "x",
            "1234567890123",
            " ",
            "\t",
            "\r\n",
            "\n",
            "\r",
            "\x08",
            "\x1bD",
            "\x1bM",
            "\x1bE",
            "界",
            "e\u{301}",
            "\u{231a}",
            "\u{231a}\u{fe0e}",
            "\u{301}",
            "\u{1f1fa}",
            "\u{1f1f8}",
            "\u{200d}",
            "\u{fe0f}",
            "\u{2764}",
            "\u{263a}",
            "1",
            "\u{20e3}",
            "\u{1f3fd}",
            "\u{1f469}",
            "\u{1f466}",
            "\x1b[?2027l",
            "\x1b[?2027h",
            "\x1b[31m",
            "\x1b[1;4m",
            "\x1b[48;5;33m",
            "\x1b[7m",
            "\x1b[0m",
            "\x1b[K",
            "\x1b[1K",
            "\x1b[J",
            "\x1b[2X",
            "\x1b[H",
            "\x1b[3;3H",
            "\x1b[2A",
            "\x1b[9A",
            "\x1b[2B",
            "\x1b[9B",
            "\x1b[E",
            "\x1b[2F",
            "\x1b[3C",
            "\x1b[2D",
            "\x1b[4G",
            "\x1b[2d",
            "\x1b[3b",
            "\x1b[L",
            "\x1b[M",
            "\x1b[S",
            "\x1b[T",
            "\x1b7",
            "\x1b8",
            "\x1b[2;4r",
            "\x1b[3;9r",
            "\x1b[r",
            "\x1b[?6h",
            "\x1b[?6l",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[20h",
            "\x1b[20l",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b(0",
            "\x1b(B",
            "\x1b)0",
            "\x1b*0",
            "\x0e",
            "\x0f",
            "lqkx",
            "\x1bH",
            "\x1b[g",
            "\x1b[3g",
            "\x1b]8;;http://a\x1b\\",
            "\x1b]8;id=q;http://b\x1b\\",
            "\x1b]8;;\x1b\\",
            "\x1b[>1u",
            "\x1b[>3u",
            "\x1b[=5;1u",
            "\x1b[=2;2u",
            "\x1b[<u",
            "\x1b[<3u",
            "\x1b[>4;1m",
            "\x1b[?2004h",
            "\x1b[?1000h",
            "\x1b[?1006h",
            "\x1b=",
            "\x1b>",
            "\x1b[?25l",
            "\x1b[?25h",
            "\x1b[4 q",
            "\x1b[0 q",
            "\x1b]2;title\x07",
            "\x1b]7;file:///tmp/x\x07",
            "\x1b]4;5;#102030\x07",
            "\x1b]11;rgb:01/02/03\x07",
        ];
        // Nothing moves cells sideways (insert mode, ICH, DCH): that carries
        // a soft-wrap flag rio leaves on a cell that is no longer last in
        // its row, which a copy doesn't have. Nor does it write marks that
        // join the cell before them (REP of one included): a mark joins a
        // blank that was written but not one never written, and the copy
        // can't tell those apart (it writes the gaps in a row as blanks
        // and trims the blanks at its end).
        let marks = [
            "\u{301}",
            "e\u{301}",
            "\u{200d}",
            "\u{fe0f}",
            "\u{20e3}",
            "\u{1f3fd}",
        ];
        let q: Vec<&str> = tokens
            .iter()
            .copied()
            .filter(|t| !marks.contains(t))
            .collect();
        let no_rep: Vec<&str> = q.iter().copied().filter(|t| *t != "\x1b[3b").collect();
        let escapes: Vec<&str> = no_rep
            .iter()
            .copied()
            .filter(|t| t.starts_with('\x1b'))
            .collect();
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rnd = |n: usize| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (x >> 33) as usize % n
        };
        let opts = FormatOptions::snapshot().with_palette(true);
        let mut compared = 0;
        for seed in 0..1_500 {
            let cols = 1 + rnd(15);
            let rows = 2 + rnd(6);
            let mut a = T::new(cols, rows);
            let mut input = String::new();
            for _ in 0..rnd(120) {
                let token = tokens[rnd(tokens.len())];
                input.push_str(token);
                a.feed(token.as_bytes());
            }
            assert!(a.parser.is_ground());
            if beyond_a_snapshot(&a) {
                continue;
            }
            // Taken inside the next sequence, as often as not.
            let next = escapes[rnd(escapes.len())].as_bytes();
            let (head, rest) = next.split_at(rnd(2) * rnd(next.len()));
            a.parser.track_continuation(4096);
            a.feed(head);
            let mut b = take_over(&a, opts);
            let (sa, sb) = (state(&a), state(&b));
            assert!(
                sa == sb,
                "seed {seed} ({cols}x{rows}) at the checkpoint\ninput {input:?}\n{}",
                diff(&sa, &sb)
            );
            let shell_carried = !beyond_shell_integration(&a);
            if shell_carried {
                shell_difference(&a, &b, seed, " at the checkpoint", &input);
            }
            input.push_str("\u{0}Q\u{0}");
            input.push_str(std::str::from_utf8(next).unwrap());
            a.feed(rest);
            b.feed(rest);
            // (What joins a blank: a mark, a skin tone.)
            let mark = a.parser.preceding_char().is_some_and(|c| {
                crate::codepoint_width::codepoint_width(c as u32) == Some(0)
                    || crate::grapheme_lut::cluster_width(&[0x20, c as u32]).0 > 1
            });
            let q = if mark { &no_rep } else { &q };
            for _ in 0..rnd(40) {
                let token = q[rnd(q.len())];
                input.push_str(token);
                a.feed(token.as_bytes());
                b.feed(token.as_bytes());
            }
            let (sa, sb) = (state(&a), state(&b));
            assert!(
                sa == sb,
                "seed {seed} ({cols}x{rows}) after Q\ninput {input:?}\n{}",
                diff(&sa, &sb)
            );
            if shell_carried {
                shell_difference(&a, &b, seed, " after Q", &input);
            }
            compared += 1;
        }
        assert!(compared > 500, "{compared}");
    }

    /// The first line of `a` and `b` that differs.
    fn diff(a: &str, b: &str) -> String {
        let la: Vec<_> = a.lines().collect();
        let lb: Vec<_> = b.lines().collect();
        for (i, (x, y)) in la.iter().zip(&lb).enumerate() {
            if x != y {
                if i == 0 {
                    // The cells: the first one that differs.
                    let first = cells_diff(x, y);
                    return format!("cells: {first}");
                }
                return format!("a: {x}\nb: {y}");
            }
        }
        format!("{} lines vs {}", la.len(), lb.len())
    }

    fn cells_diff(a: &str, b: &str) -> String {
        let at = a
            .bytes()
            .zip(b.bytes())
            .position(|(x, y)| x != y)
            .unwrap_or(a.len().min(b.len()));
        let from = a[..at].rfind("(\"").unwrap_or(0);
        let end = |s: &str| (at + 160).min(s.len());
        let (ea, eb) = (end(a), end(b));
        format!(
            "\na: {}\nb: {}",
            a.get(from..ea).unwrap_or("?"),
            b.get(from..eb).unwrap_or("?")
        )
    }

    /// What a snapshot is known not to carry (see the module docs and
    /// `random_terminals_round_trip`).
    fn beyond_a_snapshot(a: &T) -> bool {
        let term = &a.term;
        let (g, ig) = (&term.grid, &term.inactive_grid);
        let (c, saved) = (&g.cursor, &g.saved_cursor);
        let wraps = |g: &Grid<Square>, row: i32| {
            row + 1 < g.screen_lines() as i32
                && g[Line(row)][Column(g.columns() - 1)].wrapline()
        };
        let together = saved.should_wrap && saved.pos == c.pos;
        if c.should_wrap && wraps(g, c.pos.row.0) && !together {
            return true;
        }
        let region = &term.scroll_region;
        // A cursor waiting to wrap over a cell whose rewrite joins the one
        // before it, in either clustering mode (see the module docs).
        let main = term.mode().contains(Mode::GRAPHEME_CLUSTER);
        let rejoins = |g: &Grid<Square>, cur: &crate::crosswords::pos::Cursor<Square>| {
            let cols = g.columns();
            let row = cur.pos.row.0.clamp(0, g.screen_lines() as i32 - 1);
            let line = &g[Line(row)][..];
            let at = if cols >= 2 && line[cols - 1].is_spacer() {
                cols - 2
            } else {
                cols - 1
            };
            if !cur.should_wrap || at == 0 {
                return false;
            }
            let before = if at >= 2 && line[at - 1].is_spacer() {
                at - 2
            } else {
                at - 1
            };
            let (left, here) = (
                Pos::new(Line(row), Column(before)),
                Pos::new(Line(row), Column(at)),
            );
            let mode = cell_mode(g, &line[at], here, main);
            would_join(g, left, here, mode)
                && (would_join(g, left, here, !mode)
                    || !made_same(g, &line[at], here, !mode))
        };
        if rejoins(g, c) || rejoins(g, saved) || rejoins(ig, &ig.cursor) {
            return true;
        }
        if term.mode().contains(Mode::ORIGIN) && !region.contains(&c.pos.row) {
            return true;
        }
        let on_lead = |g: &Grid<Square>, cur: &crate::crosswords::pos::Cursor<Square>| {
            let row = cur.pos.row.0.clamp(0, g.screen_lines() as i32 - 1);
            cur.should_wrap && g[Line(row)][Column(g.columns() - 1)].is_leading_spacer()
        };
        if on_lead(g, c) || on_lead(g, saved) || on_lead(ig, &ig.cursor) {
            return true;
        }
        let any = |g: &Grid<Square>| {
            let rows = g.screen_lines() as i32;
            (-(g.history_size() as i32)..rows).any(|line| {
                let row = &g[Line(line)][..];
                let bottom_wraps = line == rows - 1 && row[row.len() - 1].wrapline();
                bottom_wraps
                    || (0..row.len()).any(|col| {
                        let cell = row[col];
                        // A split or squeezed wide character.
                        let split = cell.is_leading_spacer()
                            || broken_half(row, col)
                            || (!cell.is_wide()
                                && crate::codepoint_width::codepoint_width(
                                    cell.c() as u32
                                ) == Some(2));
                        // A character joined to a wide one re-writes its
                        // second half with the pen (and link) of the
                        // moment: two halves in two styles.
                        let two_pens = cell.is_spacer()
                            && col > 0
                            && row[col - 1].is_wide()
                            && (g.style_of(&cell) != g.style_of(&row[col - 1])
                                || cell_link(g, &cell) != cell_link(g, &row[col - 1]));
                        // Joined partly in each clustering mode: made as it
                        // is in neither (see the module docs), but for one
                        // squeezed (narrow, wide in one mode: written so).
                        let pos = Pos::new(Line(line), Column(col));
                        let stored = if cell.is_wide() { 2 } else { 1 };
                        let made = [one_cell(g, pos, true), one_cell(g, pos, false)];
                        let mixed = !cell.is_spacer()
                            && cell.has_grapheme()
                            && !made.contains(&Made::Whole(stored))
                            && !(stored == 1 && made.contains(&Made::Whole(2)));
                        split || two_pens || mixed
                    })
            })
        };
        any(g) || any(ig)
    }
}

#[cfg(test)]
mod sgr_change_tests {
    use super::*;
    use crate::crosswords::{Crosswords, CrosswordsSize};
    use crate::event::{VoidListener, WindowId};
    use crate::performer::handler::Processor;

    fn term() -> Crosswords<VoidListener> {
        Crosswords::new(
            CrosswordsSize::new(40, 3),
            CursorShape::Block,
            VoidListener,
            WindowId::from(0),
            0,
            0,
        )
    }

    #[test]
    fn color_changes_come_out_the_same() {
        let mut a = term();
        // fg changes, a bg on top, fg back to default with the bg kept,
        // bright and rgb colors, then attributes changing under one color.
        Processor::default().advance(
            &mut a,
            b"\x1b[31ma\x1b[32mb\x1b[44mc\x1b[39md\x1b[91me\x1b[38;2;1;2;3mf\
              \x1b[38;5;200mg\x1b[49mh\x1b[1mi\x1b[22mj\x1b[4:3;58;5;9mk\x1b[33ml\x1b[0mm",
        );
        let snap = a.snapshot_formatted();
        let text = String::from_utf8(snap.clone()).unwrap();
        // Color-only changes have no reset.
        assert!(text.contains("\x1b[32mb"), "{text:?}");
        assert!(text.contains("\x1b[39md"), "{text:?}");
        let mut b = term();
        Processor::default().advance(&mut b, &snap);
        for col in 0..13 {
            let (sa, sb) = (a.grid[Line(0)][Column(col)], b.grid[Line(0)][Column(col)]);
            assert_eq!(sa.c(), sb.c());
            assert_eq!(a.grid.style_of(&sa), b.grid.style_of(&sb), "column {col}");
        }
    }

    #[test]
    fn digits_without_formatting() {
        for n in [0u8, 7, 9, 10, 42, 99, 100, 199, 255] {
            let mut s = String::new();
            Sgr::to(&mut s, |sgr| sgr.num(n));
            assert_eq!(s, n.to_string());
        }
    }
}
