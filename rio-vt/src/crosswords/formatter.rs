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
//! wraps on (restoring a saved cursor, or rows scrolled under it, can
//! leave one) comes back waiting to wrap, and the row keeps its wrap only
//! where the saved cursor is that same one, saved in the origin mode now
//! set. The blank a wide
//! character leaves at the end of
//! the row it didn't fit on takes the character's style and link. A soft wrap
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
use crate::ansi::{CursorShape, ProtectedMode};
use crate::config::colors::AnsiColor;
use crate::crosswords::grid::row::SemanticPrompt;
use crate::crosswords::grid::{Dimensions, Grid, GridSquare};
use crate::crosswords::pos::{
    CharsetIndex, Charsets, Column, Line, Pos, StandardCharset,
};
use crate::crosswords::square::{
    ContentTag, ExtrasId, Hyperlink, SemanticContent, Square, Wide,
};
use crate::crosswords::style::{Style, StyleFlags, StyleId};
use crate::crosswords::Mode;
use crate::event::EventListener;
use crate::grapheme_lut::{class_of, is_break_lut, start_state};
use rio_unicode::grapheme::GraphemeClass;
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
    /// The client's pen protects what it writes.
    protected: bool,
    /// The protection last selected on the screen being written: with
    /// ISO (SPA) its pen is set with SPA and EPA, as DECSCA would make
    /// it DEC.
    protected_mode: ProtectedMode,
    /// OSC 8 is written ([`FormatOptions::hyperlinks`]); without it every
    /// link is none.
    hyperlinks: bool,
    /// Grapheme clustering (mode 2027) is on in the client.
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
            protected: false,
            protected_mode: ProtectedMode::Off,
            hyperlinks: true,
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

    /// The cell of `grid` at `pos`, or a blank in its style and link where
    /// the client can't make it ([`columns`]), which keeps the columns
    /// where they are; how many the client's cursor moves.
    #[inline]
    fn cell(&mut self, grid: &Grid<Square>, pos: Pos) -> usize {
        let square = grid[pos];
        self.content(square.semantic_content());
        self.protect(square.is_protected());
        if self.hyperlinks {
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
        // What fits in a byte takes one column and joins nothing.
        if square.c() <= '\u{ff}'
            && square.wide() == Wide::Narrow
            && !square.has_grapheme()
        {
            self.s.push(visible(square.c()));
            return 1;
        }
        let Some(columns) = columns(grid, pos) else {
            self.s.push(' ');
            return 1;
        };
        self.text(grid, pos);
        columns
    }

    /// The characters of the cell at `pos`, each in the grapheme
    /// clustering mode (2027) in which the client makes the same cell of
    /// them: the first without clustering where it would join the cell
    /// before, the others in the one that joins them to it and leaves it
    /// as wide. That is the client's own, but for cells put next to each
    /// other or made in the other mode.
    fn text(&mut self, grid: &Grid<Square>, pos: Pos) {
        let square = grid[pos];
        let first = visible(square.c());
        let mut on = self.clustering;
        // (Without it only a character of no width joins, and no cell
        // begins with one.)
        if on && left_of(grid, pos).is_some_and(|at| Cluster::of(grid, at).joins(first)) {
            on = self.switch_clustering(false);
        }
        self.s.push(first);
        let mut cluster = Cluster::new(first);
        let marks = grid.marks_at(pos);
        let room = grid.columns() > 1;
        let mut wide = is_wide_char(first);
        for (i, &mark) in marks.iter().enumerate() {
            // Wider than the cell only where VS15 narrows it after.
            let may_widen = square.is_wide() || marks[i + 1..].contains(&VS15);
            let best = [self.clustering, !self.clustering]
                .into_iter()
                .filter_map(|on| Some((on, cluster.wide_with(mark, on, wide)? && room)))
                .filter(|&(_, wide)| !wide || may_widen)
                .min_by_key(|&(_, wide)| wide != square.is_wide());
            let Some((mode, now_wide)) = best else {
                continue;
            };
            wide = now_wide;
            if mode != on {
                on = self.switch_clustering(mode);
            }
            self.s.push(mark);
            cluster.add(mark);
        }
        if on != self.clustering {
            self.switch_clustering(self.clustering);
        }
    }

    fn switch_clustering(&mut self, on: bool) -> bool {
        self.s
            .push_str(if on { "\x1b[?2027h" } else { "\x1b[?2027l" });
        on
    }

    /// The ids of the style and link the client has, for a run of output
    /// cells in them. None where they aren't known, its content is a
    /// prompt's, or its pen protects what it writes.
    #[inline]
    fn pen(&self) -> Option<(StyleId, Option<ExtrasId>)> {
        if self.protected {
            return None;
        }
        let link = match &self.link {
            Some(_) => Some(self.link_id?),
            None => None,
        };
        let output = self.content == SemanticContent::Output;
        Some((self.style_id.filter(|_| output)?, link))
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

    /// The client's pen protects what it writes, or not: DECSCA, or SPA
    /// and EPA where the screen has ISO protection selected.
    fn protect(&mut self, on: bool) {
        if on != self.protected {
            self.s
                .push_str(match (self.protected_mode == ProtectedMode::Iso, on) {
                    (true, true) => "\x1bV",
                    (true, false) => "\x1bW",
                    (false, true) => "\x1b[1\"q",
                    (false, false) => "\x1b[0\"q",
                });
            self.protected = on;
        }
    }

    /// Start writing `grid`'s screen: with ISO protection selected there,
    /// it's selected in the client (SPA, then EPA to leave its pen off),
    /// and the pen is set with SPA and EPA from here on.
    fn enter(&mut self, grid: &Grid<Square>) {
        self.protected_mode = grid.protected_mode;
        if self.protected_mode == ProtectedMode::Iso {
            self.s.push_str("\x1bV\x1bW");
            self.protected = false;
        }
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
        self.protect(false);
        self.style_id = None;
        if self.style != Style::default() {
            self.s.push_str("\x1b[0m");
            self.style = Style::default();
        }
    }
}

/// How many columns the client gives the cell at `pos`, written as it is:
/// two for a wide character with its second half after it, also where the
/// cell lost its own width. None for one it can't make: half of a pair
/// that lost its other half (inserting or deleting characters can split
/// one), the blank a wide character left where it didn't fit (it makes
/// that itself), and a wide emoji VS15 made narrow in the last column,
/// where the pair it starts as doesn't fit.
#[inline]
fn columns(grid: &Grid<Square>, pos: Pos) -> Option<usize> {
    let row = &grid[pos.row][..];
    let at = pos.col.0;
    let pair = || (at + 1 < row.len() && row[at + 1].is_spacer()).then_some(2);
    match row[at].wide() {
        Wide::Wide => pair(),
        Wide::Spacer | Wide::LeadingSpacer => None,
        Wide::Narrow if narrowed(grid, pos) => (at + 1 < row.len()).then_some(1),
        Wide::Narrow if is_wide_char(row[at].c()) => pair(),
        Wide::Narrow => Some(1),
    }
}

/// Whether the client makes the cell wide, over the next one, before VS15
/// narrows it. (In one column nothing widens.)
#[inline]
fn narrowed(grid: &Grid<Square>, pos: Pos) -> bool {
    let marks = grid.marks_at(pos);
    marks.contains(&VS15)
        && grid.columns() > 1
        && (is_wide_char(grid[pos].c()) || marks.iter().any(|&m| is_wide_char(m)))
}

/// A character the client gives two columns.
#[inline]
fn is_wide_char(c: char) -> bool {
    c as u32 >= 0x80 && crate::codepoint_width::codepoint_width(c as u32) == Some(2)
}

/// The cell the client's cursor comes from as it writes the one at `pos`,
/// which it joins a character to: the one before it, at the end of the
/// row above where that one wraps.
fn left_of(grid: &Grid<Square>, pos: Pos) -> Option<Pos> {
    let (line, mut col) = if pos.col > 0 {
        (pos.row, pos.col.0 - 1)
    } else {
        let last = grid.columns() - 1;
        let above = pos.row - 1i32;
        if above < grid.topmost_line() || !grid[above][Column(last)].wrapline() {
            return None;
        }
        (above, last)
    };
    let row = &grid[line][..];
    while col > 0 && (row[col].is_spacer() || row[col].is_leading_spacer()) {
        col -= 1;
    }
    Some(Pos::new(line, Column(col)))
}

/// The grapheme cluster a client has in a cell, as it takes characters.
#[derive(Clone, Copy)]
struct Cluster {
    first: char,
    last: char,
    /// Where the break rules are after `last`.
    class: u8,
    state: u8,
}

impl Cluster {
    #[inline]
    fn new(first: char) -> Self {
        let class = class_of(first);
        Self {
            first,
            last: first,
            class,
            state: start_state(class),
        }
    }

    #[inline]
    fn of(grid: &Grid<Square>, pos: Pos) -> Self {
        let mut cluster = Self::new(visible(grid[pos].c()));
        for &mark in grid.marks_at(pos) {
            cluster.add(mark);
        }
        cluster
    }

    /// `first` and `marks`, where with clustering `on` or off they all join
    /// in a cell that ends up `columns` wide, and is never wider.
    #[inline]
    fn whole(first: char, marks: &[char], on: bool, columns: usize) -> Option<Self> {
        let mut cluster = Self::new(first);
        let mut wide = is_wide_char(first);
        for &mark in marks {
            if wide && columns == 1 {
                return None;
            }
            wide = cluster.wide_with(mark, on, wide)?;
            cluster.add(mark);
        }
        (wide == (columns == 2)).then_some(cluster)
    }

    #[inline]
    fn add(&mut self, c: char) {
        let class = class_of(c);
        is_break_lut(self.class, class, &mut self.state);
        self.class = class;
        self.last = c;
    }

    /// Whether `c` joins it, with clustering on.
    #[inline]
    fn joins(&self, c: char) -> bool {
        c > '\u{ff}' && !is_break_lut(self.class, class_of(c), &mut self.state.clone())
    }

    /// Whether its cell, `wide` or not so far, is wide once `c` has come
    /// with clustering `on` or off. None where `c` doesn't join it, or is
    /// dropped.
    fn wide_with(&self, c: char, on: bool, wide: bool) -> Option<bool> {
        let no_width = crate::codepoint_width::codepoint_width(c as u32) == Some(0);
        let selector = matches!(c, VS15 | VS16);
        if !on {
            let emoji = class_of(self.first) == GraphemeClass::ExtPic as u8;
            return (no_width && (emoji || !selector)).then_some(wide);
        }
        if !self.joins(c) || selector && !super::vs_is_valid_base(self.last, c) {
            return None;
        }
        Some(match c {
            VS15 => false,
            VS16 => true,
            _ => wide || !no_width,
        })
    }
}

/// The variation selectors that make an emoji text, narrow, and back.
const VS15: char = '\u{fe0e}';
const VS16: char = '\u{fe0f}';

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
            // Built whole, then written.
            Emit::Plain => w.write_all(self.format(opts).as_bytes()),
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
        // the other way is written in that way (`Out::text`).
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
            out.enter(&self.grid);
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
        out.enter(primary);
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
        let waits = self.place_cursor_unmargined(
            out,
            primary,
            (at.row.0, at.col.0),
            primary.cursor.should_wrap,
        );
        // Its pending wrap's rewrite cleared the row's soft wrap: write
        // the next row's first cell over itself to wrap again, and come
        // back through the saved cursor (entering the alt screen saves it
        // anew, so borrowing it costs nothing).
        if waits {
            // (Restoring brings back the link open when saved.)
            let (link, protected) = (out.link.clone(), out.protected);
            out.s.push_str("\x1b7");
            rewrap(out, primary, at.row.0);
            out.s.push_str("\x1b8");
            (out.link, out.protected) = (link, protected);
            out.link_id = None;
        }
        // Its semantic state, and a command's clock, before the alt
        // screen (whose own starts afresh) is entered.
        let running = self.command_started_at.is_some();
        finish_semantic(out, primary, primary.cursor.pos.row, running);
        // Its pen too (what leaving the alt screen goes back to writing
        // with). Entering the alt screen clears it with that pen, so clear
        // it again with none.
        // So are its charsets; the alt screen's cursor starts as a copy,
        // so its own go back to ASCII until its rows are written.
        out.style(primary.cursor.pending_style);
        out.link(cell_link(primary, &primary.cursor.template));
        out.protect(primary.cursor.template.is_protected());
        for (_, intro) in line_drawing(&primary.cursor.charsets) {
            let _ = write!(out.s, "\x1b{intro}0");
        }
        out.s.push_str("\x1b[?1049h");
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
        out.enter(&self.grid);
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
        let keyboard = self.inactive_keyboard_mode_idx != 0
            || self.inactive_keyboard_mode_stack.iter().any(|&f| f != 0);
        let cursor = has_saved_cursor(alt);
        if !keyboard && !cursor {
            return;
        }
        // (What a visit leaves in the alt screen's semantic state goes
        // with its contents on the next.)
        let semantic = std::mem::replace(&mut out.semantic, false);
        // Leaving restores the pen (its link too) that entering saved.
        let (style, link, protected) = (out.style, out.link.clone(), out.protected);
        out.s.push_str("\x1b[?1049h");
        write_keyboard_stack(
            &mut out.s,
            &self.inactive_keyboard_mode_stack,
            self.inactive_keyboard_mode_idx,
        );
        if cursor {
            self.write_saved_cursor(out, alt);
        }
        out.s.push_str("\x1b[?1049l");
        (out.style, out.style_id) = (style, None);
        (out.link, out.link_id) = (link, None);
        out.protected = protected;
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
                    || (opts.state && grid.header(Line(line)).semantic_prompt() != SemanticPrompt::None)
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
            let row = grid.row(Line(line));
            // A soft wrap is left to the client: the full row's pending
            // wrap makes it wrap at the next character.
            let wraps = opts.unwrap && line < last && row[last_col].wrapline();
            let end = if wraps {
                Some(cols - 1)
            } else {
                row_last_col(grid, line, cols, opts.trim, opts.hyperlinks, opts.state)
            };
            let mark = row.semantic_prompt();
            // A `P` before the client's cursor gets onto this row (it waits
            // to wrap at the end of the last) would mark that one.
            out.p_kind = match mark {
                SemanticPrompt::None => SemanticPrompt::None,
                _ if wrapped => grid.header(Line(line - 1)).semantic_prompt(),
                _ => mark,
            };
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
            if let Some(end) = end {
                write_cells(out, grid, line, end, continues);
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
                    out.unstyled();
                }
                out.line_feed(grid.header(Line(line + 1)).semantic_prompt());
                out.s.push_str("\r\n");
            }
        }
    }

    /// Move the client's cursor to `grid`'s row `row`, column `col`; the
    /// client's row and column are `row - offset.0` and `col - offset.1`
    /// (origin mode's start at the margins). With `pending_wrap` and the
    /// cursor on the column before `right` (where printing wraps), the
    /// cell under it is written again, which puts the client's cursor in
    /// the same spot with the same pending wrap. On the first column of a
    /// wide character no margin lets it wait to wrap (the character
    /// doesn't fit before it): it's placed without its pending wrap,
    /// leaving the cells as they are. Returns whether the client's cursor
    /// waits to wrap (a cell was written again).
    fn place_cursor(
        &self,
        out: &mut Out,
        grid: &Grid<Square>,
        (row, col): (i32, usize),
        offset: (i32, usize),
        right: usize,
        pending_wrap: bool,
    ) -> bool {
        let row = row.clamp(0, grid.screen_lines() as i32 - 1);
        let col = col.min(grid.columns() - 1);
        let to = (row - offset.0).max(0) + 1;
        let col_to = col.saturating_sub(offset.1) + 1;
        if pending_wrap && col + 1 == right && !on_wide_lead(grid, (row, col)) {
            let line = &grid[Line(row)][..];
            // Under a wide character the cursor is on its second column.
            let pair = line[col].is_spacer() && col > 0 && line[col - 1].is_wide();
            let at = if pair { col - 1 } else { col };
            let _ = write!(out.s, "\x1b[{to};{}H", at.saturating_sub(offset.1) + 1);
            out.p_kind = grid.header(Line(row)).semantic_prompt();
            out.cell(grid, Pos::new(Line(row), Column(at)));
            out.unstyled();
            true
        } else {
            let _ = write!(out.s, "\x1b[{to};{col_to}H");
            false
        }
    }

    /// [`Self::place_cursor`] before the scroll region and the left and
    /// right margins are set. A pending wrap short of the last column (at
    /// a right margin, or where one was before it moved or was reset)
    /// takes [`Self::place_cursor_at_margin`]. `write_state` sets the
    /// margins later. Returns whether the client's cursor waits to wrap.
    fn place_cursor_unmargined(
        &self,
        out: &mut Out,
        grid: &Grid<Square>,
        at: (i32, usize),
        pending_wrap: bool,
    ) -> bool {
        let col = at.1.min(grid.columns() - 1);
        if pending_wrap
            && col + 1 < grid.columns()
            && col >= 1
            && !on_wide_lead(grid, (at.0, col))
        {
            self.place_cursor_at_margin(out, grid, (at.0, col), 0)
        } else {
            self.place_cursor(out, grid, at, (0, 0), grid.columns(), pending_wrap)
        }
    }

    /// A cursor waiting to wrap at column `at.1`, short of the last one
    /// and not the first: the cell under it is written again with the
    /// left and right margins set to end right after it (the only way a
    /// client's cursor waits to wrap there), and the margins are reset
    /// after, which keeps the pending wrap and leaves the margins at the
    /// screen edges and the mode reset. Column 0 can't be a right margin
    /// (DECSLRM wants its left margin before its right one). `row_offset`
    /// is origin mode's (the left margin is column 0).
    fn place_cursor_at_margin(
        &self,
        out: &mut Out,
        grid: &Grid<Square>,
        at: (i32, usize),
        row_offset: i32,
    ) -> bool {
        let _ = write!(out.s, "\x1b[?69h\x1b[1;{}s", at.1 + 1);
        let waits = self.place_cursor(out, grid, at, (row_offset, 0), at.1 + 1, true);
        out.s.push_str("\x1b[?69l");
        waits
    }

    /// `grid`'s saved cursor (DECSC): its position, pending wrap and origin
    /// mode, pen, link and charsets.
    fn write_saved_cursor(&self, out: &mut Out, grid: &Grid<Square>) {
        let saved = &grid.saved_cursor;
        if grid.saved_origin {
            out.s.push_str("\x1b[?6h");
        }
        // (No region is set, so the row is the screen's in origin mode too.)
        let at = (saved.pos.row.0, saved.pos.col.0);
        let waits = self.place_cursor_unmargined(out, grid, at, saved.should_wrap);
        save_cursor(out, grid);
        if waits {
            rewrap(out, grid, at.0.clamp(0, grid.screen_lines() as i32 - 1));
        }
        if grid.saved_origin {
            out.s.push_str("\x1b[?6l");
        }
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

        // The saved cursor (DECSC), before the scroll region and origin
        // mode are set, so its position is the screen's. Where it is the
        // cursor itself, with a pending wrap on a row that wraps (what
        // restoring it leaves), it's saved with the cursor below: the
        // re-wrap moves the cursor, and restoring the saved one is what
        // brings it back.
        let region = &self.scroll_region;
        let saved = &grid.saved_cursor;
        let saved_link = cell_link(grid, &saved.template);
        let cursor = &grid.cursor;
        // In origin mode a CUP reaches only the region's rows; a cursor
        // outside them (DECRC after the region changed can restore one
        // there) is placed as near as it goes, and no cell is rewritten
        // for it.
        let origin = self.mode.contains(Mode::ORIGIN);
        let margins = &self.horizontal_margins;
        let reachable = !origin
            || (region.contains(&cursor.pos.row) && margins.contains(&cursor.pos.col.0));
        let pending = cursor.should_wrap && reachable;
        let together = pending
            && saved.should_wrap
            && saved.pos == cursor.pos
            && grid.saved_origin == origin;
        if !together && has_saved_cursor(grid) {
            self.write_saved_cursor(out, grid);
        }

        // The cursor and the saved one together: placed and saved, the
        // row wrapped again (which moves the cursor), and restored once
        // the region is set. Restoring brings back origin mode too.
        if together {
            if origin {
                out.s.push_str("\x1b[?6h");
            }
            let at = (cursor.pos.row.0, cursor.pos.col.0);
            let waits = self.place_cursor_unmargined(out, grid, at, true);
            save_cursor(out, grid);
            if waits {
                rewrap(out, grid, cursor.pos.row.0);
            }
        }

        // The left and right margins (setting them homes the cursor), after
        // the saved cursor: a row wrapped again above wraps to the left
        // margin once it is set.
        if self.mode.contains(Mode::LEFT_RIGHT_MARGIN) {
            out.s.push_str("\x1b[?69h");
            if margins.start != 0 || margins.end != cols {
                let _ = write!(out.s, "\x1b[{};{}s", margins.start + 1, margins.end);
            }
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
        // A pending wrap on a row that wraps, where the saved cursor is
        // another one: rewriting the cell under the cursor clears the
        // row's wrap, and wrapping it again moves the cursor, which only
        // DECRC brings back (the saved cursor is the client's to keep).
        // The pending wrap decides where the next character goes; the
        // row's wrap only how it reflows: the cursor wins.
        let offset = if origin {
            (region.start.0, margins.start)
        } else {
            (0, 0)
        };
        // Printing wraps before the right margin, unless the cursor is
        // right of it.
        let col = cursor.pos.col.0;
        let right = if col < margins.end { margins.end } else { cols };
        let row = cursor.pos.row.0;
        if !together {
            // Waiting to wrap where printing doesn't wrap (DECRC, or the
            // margins moved or reset under it): only with the margins at
            // the screen edges can they be set for the rewrite and put
            // back without homing the cursor.
            if pending
                && col + 1 != right
                && col >= 1
                && margins.start == 0
                && margins.end == cols
                && !on_wide_lead(grid, (row, col))
            {
                self.place_cursor_at_margin(out, grid, (row, col), offset.0);
                if self.mode.contains(Mode::LEFT_RIGHT_MARGIN) {
                    out.s.push_str("\x1b[?69h");
                }
            } else {
                self.place_cursor(out, grid, (row, col), offset, right, pending);
            }
        } else {
            out.s.push_str("\x1b8");
            // Restoring brought back the saved pen and charsets: the
            // cursor's own are set below, from ASCII.
            out.style = saved.pending_style;
            out.style_id = None;
            out.link = saved_link;
            out.link_id = None;
            out.protected = saved.template.is_protected();
            for (_, intro) in line_drawing(&saved.charsets) {
                let _ = write!(out.s, "\x1b{intro}B");
            }
        }

        // What the cells written next hold, and a command still running
        // (OSC 133 `C`, whose `D` the client then reports as finished; its
        // clock starts now).
        // (The row the client's cursor is on: origin mode puts one the
        // region doesn't hold at its nearest row.)
        let client_row = if origin {
            Line(
                cursor
                    .pos
                    .row
                    .0
                    .clamp(region.start.0, (region.end.0 - 1).max(region.start.0)),
            )
        } else {
            cursor.pos.row
        };
        finish_semantic(out, grid, client_row, self.command_started_at.is_some());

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
        out.protect(template.is_protected());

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

/// Whether `grid`'s saved cursor isn't as a fresh terminal's.
fn has_saved_cursor(grid: &Grid<Square>) -> bool {
    let saved = &grid.saved_cursor;
    saved.pos != Pos::default()
        || saved.pending_style != Style::default()
        || cell_link(grid, &saved.template).is_some()
        || saved.template.is_protected()
        || line_drawing(&saved.charsets).next().is_some()
        || saved.should_wrap
        || grid.saved_origin
}

/// DECSC with the pen, link and charsets of `grid`'s saved cursor, at the
/// client's; then back to a plain pen and ASCII.
fn save_cursor(out: &mut Out, grid: &Grid<Square>) {
    let saved = &grid.saved_cursor;
    out.style(saved.pending_style);
    out.link(cell_link(grid, &saved.template));
    out.protect(saved.template.is_protected());
    for (_, intro) in line_drawing(&saved.charsets) {
        let _ = write!(out.s, "\x1b{intro}0");
    }
    out.s.push_str("\x1b7");
    for (_, intro) in line_drawing(&saved.charsets) {
        let _ = write!(out.s, "\x1b{intro}B");
    }
    out.unstyled();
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
fn finish_semantic(out: &mut Out, grid: &Grid<Square>, row: Line, running: bool) {
    if !out.semantic {
        return;
    }
    let want = grid.semantic;
    out.p_kind = grid.header(row).semantic_prompt();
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

/// Write the leading cells of `cells` that are ASCII in the style and link
/// the client has (see [`Square::ascii_in`]) as their bytes, as most cells
/// are; how many there were. Into the buffer's spare room, with one
/// capacity check for the run.
#[inline]
fn ascii_run(out: &mut Out, cells: &[Square]) -> usize {
    let Some((style, link)) = out.pen() else {
        return 0;
    };
    // SAFETY: only ASCII bytes are written, so the output stays UTF-8;
    // `set_len` covers exactly the bytes written into the reserved room.
    let v = unsafe { out.s.as_mut_vec() };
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

/// [`ascii_run`] for any characters, marks and all: the cells of `grid`
/// from `pos` up to column `end` that the client makes as they are, in the
/// clustering mode it's in; how many columns. The run ends at one that
/// takes more care ([`Out::cell`]). Each is only checked against the one
/// before it, kept as the run goes.
fn text_run(out: &mut Out, grid: &Grid<Square>, pos: Pos, end: usize) -> usize {
    let Some((style, link)) = out.pen() else {
        return 0;
    };
    let row = grid.row(pos.row);
    let cells = &row[..][..=end];
    let from = pos.col.0;
    if !cells[from].is_text_in(style, link) {
        return 0;
    }
    let mut left = left_of(grid, pos).map(|at| Cluster::of(grid, at));
    let mut col = from;
    while let Some(&square) = cells.get(col) {
        if square.is_default() || !square.is_text_in(style, link) {
            break;
        }
        let columns = match square.wide() {
            Wide::Narrow => 1,
            Wide::Wide if cells.get(col + 1).is_some_and(|s| s.is_spacer()) => 2,
            _ => break,
        };
        let first = visible(square.c());
        if out.clustering && left.is_some_and(|left| left.joins(first)) {
            break;
        }
        let marks = if square.has_grapheme() {
            row.marks.get(col)
        } else {
            &[]
        };
        let Some(cluster) = Cluster::whole(first, marks, out.clustering, columns) else {
            break;
        };
        out.s.push(first);
        out.s.extend(marks);
        left = Some(cluster);
        col += columns;
    }
    col - from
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

/// The cells of `grid`'s row `line` up to `end`, from the row's start; with
/// `continues`, the client wraps onto the row at the first one.
fn write_cells(
    out: &mut Out,
    grid: &Grid<Square>,
    line: i32,
    end: usize,
    continues: bool,
) {
    let row = grid.row(Line(line));
    let mark = row.semantic_prompt();
    let cells = &row[..][..=end];
    // A wrap at the bottom scrolls in a row filled with the pen of the
    // moment, which no reset before a line break can spare: where that pen
    // shows on a blank, the cells never written are blanked again.
    let first = if cells[0].is_spacer() { 1 } else { 0 };
    let filled = continues && grid.style_of(&row[Column(first)]).renders_on_blank();
    let mut col = 0;
    while col < cells.len() {
        if col > 0 {
            out.p_kind = mark;
        }
        let run = ascii_run(out, &cells[col..]);
        if run > 0 {
            col += run;
            continue;
        }
        // A run of cells never written, with something after it, is
        // stepped over (CUF): written as blanks it would be written cells,
        // and close the link open around it.
        if cells[col].is_default() {
            let n = cells[col..].iter().take_while(|s| s.is_default()).count();
            if col + n < cells.len() {
                step_over(out, n, continues && col == 0, filled);
                col += n;
                continue;
            }
        }
        // The blank a wide character left where it didn't fit: the client
        // makes it, where one still starts the next row.
        if cells[col].is_leading_spacer()
            && line + 1 < grid.screen_lines() as i32
            && columns(grid, Pos::new(Line(line + 1), Column(0))) == Some(2)
        {
            col += 1;
            continue;
        }
        if continues && col == 0 {
            col = wrap_onto(out, grid, line);
            continue;
        }
        let pos = Pos::new(Line(line), Column(col));
        // (Plain ASCII the run above turned down is in another style,
        // which this one turns down too.)
        let run = if cells[col].ascii().is_some() {
            0
        } else {
            text_run(out, grid, pos, end)
        };
        col += if run > 0 { run } else { out.cell(grid, pos) };
    }
    // Where the client filled this row with its pen (above), blank the
    // trimmed rest of it again. (Not where its cursor already waits to
    // wrap: EL would erase the last cell in some clients.)
    if filled && col < grid.columns() {
        out.plain();
        out.s.push_str("\x1b[K");
    }
}

/// Move the client's cursor past `n` cells never written. With `wraps`,
/// it waits to wrap onto them: one blank does, erased again; so are cells
/// it `filled` with its pen (in no style).
fn step_over(out: &mut Out, n: usize, wraps: bool, filled: bool) {
    if wraps || filled {
        if out.style.renders_on_blank() {
            out.unstyled();
        }
        // (A protecting pen leaves protected blanks, which an erase under
        // ISO protection keeps.)
        out.protect(false);
        if wraps {
            // (Under prompt content the wrap would mark this row.)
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
}

/// The first cell of `grid`'s row `line`, with the client waiting to wrap
/// at the end of the row above; how many columns its cursor moves.
fn wrap_onto(out: &mut Out, grid: &Grid<Square>, line: i32) -> usize {
    let pos = Pos::new(Line(line), Column(0));
    let mark = grid.header(pos.row).semantic_prompt();
    let square = grid[pos];
    // A `P` before the wrap marks the row above: there it has none to set
    // prompt content with, so once the cell has wrapped the client, the
    // `P` and the cell again. (Not a wide character, whose rewrite takes
    // the blank it left above.)
    let again = out.semantic
        && out.p_kind == SemanticPrompt::None
        && mark != SemanticPrompt::None
        && !square.is_wide()
        && square.semantic_content() == SemanticContent::Prompt;
    let columns = out.cell(grid, pos);
    if again {
        out.p_kind = mark;
        out.mark(mark);
        out.s.push('\r');
        out.cell(grid, pos);
    }
    columns
}

/// Whether the cell at `at` (row clamped to the screen) is the first
/// column of a wide character, or a narrow cell holding one that is wide
/// by default (text presentation, VS15, narrowed it): writing either again
/// prints it wide first, which no right margin just after it leaves room
/// for.
fn on_wide_lead(grid: &Grid<Square>, (row, col): (i32, usize)) -> bool {
    let row = row.clamp(0, grid.screen_lines() as i32 - 1);
    let cell = grid[Line(row)][Column(col)];
    cell.is_wide()
        || (!cell.is_spacer()
            && crate::codepoint_width::codepoint_width(cell.c() as u32) == Some(2))
}

/// With the client waiting to wrap at the end of `grid`'s row `row`, which
/// wraps, write the next row's first cell over itself: that sets the
/// row's soft wrap, which writing its last cell again cleared. Where that
/// cell is its own row's last too (one column, a wide character in two),
/// it cleared that row's: on down the rows that wrap.
fn rewrap(out: &mut Out, grid: &Grid<Square>, mut row: i32) {
    let cols = grid.columns();
    while row >= 0
        && row + 1 < grid.screen_lines() as i32
        && grid[Line(row)][Column(cols - 1)].wrapline()
    {
        let mark = grid.header(Line(row + 1)).semantic_prompt();
        out.p_kind = match mark {
            SemanticPrompt::None => SemanticPrompt::None,
            _ => grid.header(Line(row)).semantic_prompt(),
        };
        let cells = &grid[Line(row + 1)][..];
        let mut written = wrap_onto(out, grid, row + 1);
        out.unstyled();
        // Erased again where it was never written.
        if cells[0].is_empty() {
            out.s.push_str("\x08\x1b[X");
        }
        // Its row's mark, where the wrap under prompt content made it a
        // continuation.
        out.p_kind = mark;
        if out.content == SemanticContent::Prompt {
            out.mark(mark);
        }
        // Where it was a pair at first, that took the cell after it: that
        // one over itself too.
        let first = Pos::new(Line(row + 1), Column(0));
        if written == 1 && narrowed(grid, first) && !cells[1].is_default() {
            written += out.cell(grid, Pos::new(Line(row + 1), Column(1)));
        }
        if written < cols {
            break;
        }
        row += 1;
    }
    out.plain();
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
                .map(|line| grid.header(Line(line)).semantic_prompt())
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
                    (
                        cells,
                        g.header(Line(line)).semantic_prompt(),
                        g.header(Line(line)).command_start(),
                    )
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
    fn a_wrap_onto_a_cell_that_would_join() {
        // A skin tone made apart from its emoji (clustering off), wrapped
        // onto the next row, which the client would now join to it.
        let mut a = T::new(4, 4);
        a.feed("\x1b]133;A\x07$ \x1b]133;I\x07👍\x1b[?2027l🏽\x1b[?2027h".as_bytes());
        let b = a.copy();
        assert_eq!(screen_cells(&a), screen_cells(&b));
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

    /// Neighbours stay apart however they came to be, also where the
    /// cursor waits to wrap over the second and it is written again.
    #[test]
    fn a_pending_wrap_over_a_cell_that_would_join() {
        let mut a = T::new(6, 3);
        a.feed("abcd\x1b[?2027l\u{1f1fa}\u{1f1f8}\x1b[?2027h".as_bytes());
        let g = &a.term.grid;
        assert_eq!(g[Line(0)][Column(5)].c(), '\u{1f1f8}');
        assert!(g.cursor.should_wrap);
        let mut b = a.copy();
        assert_eq!(screen_cells(&a), screen_cells(&b));
        assert_same(&a, &b);
        same(&mut a, &mut b, b"x");
    }

    /// A cell whose characters joined it in different clustering modes:
    /// each is written in one that joins it.
    #[test]
    fn a_cell_made_in_both_clustering_modes() {
        for input in [
            "\x1b[?2027h\u{1f44d}\u{1f3fd}\x1b[?2027l\u{fe0f}x",
            "\x1b[?2027l\u{2764}\u{fe0f}\x1b[?2027h\u{200d}\u{301}x",
            "\x1b[?2027l\u{2764}\u{fe0f}\u{301}\x1b[?2027hx",
            "\x1b[?2027h\u{1f1fa}\u{1f1f8}\x1b[?2027l\u{301}\u{200d}x",
            // Wide until VS15 narrows it.
            "\u{2764}\u{200d}\u{231a}\u{fe0e}x",
        ] {
            for (main, cols) in
                [("\x1b[?2027h", 8), ("\x1b[?2027l", 8), ("\x1b[?2027h", 1)]
            {
                let mut a = T::new(cols, 4);
                a.feed(input.as_bytes());
                a.feed(main.as_bytes());
                let b = a.copy();
                assert_eq!(screen_cells(&a), screen_cells(&b), "{input:?} {main:?}");
                assert_eq!(a.cursor(), b.cursor());
            }
        }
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
    fn prompt_marks_in_compressed_history_come_along() {
        let mut a = T::new(20, 4);
        for i in 0..40 {
            a.feed(format!("\x1b]133;A\x07$ cmd {i}\r\nout\r\n").as_bytes());
        }
        a.term.compress_history(None);
        assert!(a.term.history_memory().compressed_rows > 0);
        let b = a.copy();
        assert_same(&a, &b);
        assert!(
            b.marks()
                .iter()
                .filter(|&&m| m == SemanticPrompt::Prompt)
                .count()
                >= 40
        );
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
    fn a_line_feed_onto_a_row_that_wraps_leaves_no_pending_wrap() {
        // LF, IND and RI drop a pending wrap: the cursor lands on the last
        // column of a row that wraps, and the next character goes there.
        for (input, row) in [
            (&b"ab\r\n1234567890\x1b[H123456\n"[..], 1),
            (b"ab\r\n1234567890\x1b[H123456\x1bD", 1),
            (b"abcdefghijklmnop\x1b[3;1Hxxxxxx\x1bM", 1),
        ] {
            let mut a = T::new(6, 5);
            a.feed(input);
            assert!(!a.term.grid.cursor.should_wrap);
            assert_eq!(a.term.grid.cursor.pos, Pos::new(Line(row), Column(5)));
            let mut b = a.copy();
            assert_same(&a, &b);
            same(&mut a, &mut b, b"Z");
        }
    }

    #[test]
    fn a_pending_wrap_on_a_row_scrolled_under_it_comes_back() {
        // SD keeps the pending wrap and brings a row that wraps under the
        // cursor: the snapshot keeps the wrap pending, and that row's own
        // wrap goes (the saved cursor is another one).
        let mut a = T::new(6, 5);
        a.feed(b"abcdefghijkl\x1b[3;1H123456\x1b[2T");
        let g = &a.term.grid;
        assert!(g.cursor.should_wrap);
        assert!(g[Line(2)][Column(5)].wrapline());
        let mut b = a.copy();
        assert_eq!(b.term.grid.cursor.pos, a.term.grid.cursor.pos);
        assert!(b.term.grid.cursor.should_wrap);
        assert!(!b.term.grid[Line(2)][Column(5)].wrapline());
        same(&mut a, &mut b, b"Z");
        // The saved cursor that same one: the row keeps its wrap too.
        let mut a = T::new(6, 5);
        a.feed(b"abcdefghijkl\x1b[3;1H123456\x1b7\x1b[2T");
        assert!(a.term.grid.cursor.should_wrap);
        assert!(a.term.grid[Line(2)][Column(5)].wrapline());
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"Z");
        // The same one, but saved in origin mode, which is off now:
        // restoring it would turn origin mode back on, so it's another
        // one. The cursor comes back waiting to wrap, the row's wrap
        // doesn't, and the random tests leave this state out.
        let mut a = T::new(6, 5);
        a.feed(b"abcdefghijkl\x1b[?6h\x1b[3;1H123456\x1b7\x1b[?6l\x1b[3;1H123456\x1b[2T");
        let g = &a.term.grid;
        assert!(g.cursor.should_wrap && g.saved_cursor.should_wrap);
        assert_eq!(g.saved_cursor.pos, g.cursor.pos);
        assert!(g.saved_origin && !a.term.mode().contains(Mode::ORIGIN));
        assert!(g[Line(2)][Column(5)].wrapline());
        assert!(beyond_a_snapshot(&a));
        let mut b = a.copy();
        assert_eq!(b.term.grid.cursor.pos, a.term.grid.cursor.pos);
        assert!(b.term.grid.cursor.should_wrap);
        assert!(!b.term.grid[Line(2)][Column(5)].wrapline());
        same(&mut a, &mut b, b"Z");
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
    fn a_cursor_waits_to_wrap_where_a_right_margin_was() {
        // Saved at a right margin, which then moved.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[1;5sabcde\x1b7\x1b[2;10s");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b8X");
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[1;5sabcde\x1b7\x1b[2;10s");
        let mut b = a.copy();
        same(&mut a, &mut b, b"\x1b8\x1b[KX");

        // On a styled, linked wide character.
        let mut a = T::new(10, 4);
        a.feed("\x1b[?69h\x1b[1;5s\x1b[1;31m\x1b]8;;http://x\x1b\\abc\u{754C}\x1b7\x1b[2;10s".as_bytes());
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(cells(&a), cells(&b));
        same(&mut a, &mut b, b"\x1b8X");

        // The primary screen's cursor, under the alt screen.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[1;5sabcde\x1b[?1049h\x1b[?69l");
        let mut b = a.copy();
        let primary = |t: &T| {
            let c = &t.term.inactive_grid.cursor;
            (c.pos, c.should_wrap)
        };
        assert_eq!(primary(&a), primary(&b));
        same(&mut a, &mut b, b"\x1b[?1049lX");

        // The cursor itself, the margins reset under it, with the mode
        // set again and in origin mode.
        for input in [
            &b"\x1b[?69h\x1b[1;5sabcde\x1b[?69l"[..],
            b"\x1b[?69h\x1b[1;5sabcde\x1b[?69l\x1b[?69h",
            b"\x1b[?69h\x1b[3;6s\x1b[2;3r\x1b[?6habcd\x1b[?69l",
        ] {
            let mut a = T::new(10, 4);
            a.feed(input);
            assert!(a.cursor().1);
            let mut b = a.copy();
            assert_same(&a, &b);
            same(&mut a, &mut b, b"X");
        }
    }

    #[test]
    fn a_pending_wrap_on_a_wide_characters_first_column_keeps_the_cells() {
        // The saved cursor waits to wrap on the first column of a wide
        // character written after it was saved; then the cursor itself,
        // restored there, with the margins at the screen edges and with
        // its right margin there again.
        let base = "\x1b[?69h\x1b[1;5sabcde\x1b7\x1b[?69l\x1b[1;5H\u{754C}\x1b[3;1H";
        for tail in ["", "\x1b8", "\x1b[?69h\x1b[1;5s\x1b8"] {
            let mut a = T::new(10, 4);
            a.feed(format!("{base}{tail}").as_bytes());
            let b = a.copy();
            assert_eq!(cells(&a), cells(&b), "{tail:?}");
            assert_eq!(a.text(), b.text());
            assert_eq!(a.term.grid.saved_cursor.pos, b.term.grid.saved_cursor.pos);
            assert_eq!(a.cursor().0, b.cursor().0);
        }
    }

    #[test]
    fn a_pending_wrap_on_a_wide_characters_first_column_keeps_a_soft_wrap() {
        // As above, on a row that wraps: no wrap is written again for a
        // cursor placed without its pending wrap. The saved cursor, the
        // cursor with it, and the primary screen's under the alt screen.
        let base = "\x1b[?69h\x1b[1;5sabcde\x1b7\x1b[?69l\x1b[1;5H\u{754C}0123X\x1b[3;1H";
        for (tail, leave) in
            [("", ""), ("\x1b8", ""), ("\x1b8\x1b[?1049h", "\x1b[?1049l")]
        {
            let mut a = T::new(10, 4);
            a.feed(format!("{base}{tail}").as_bytes());
            let mut b = a.copy();
            a.feed(leave.as_bytes());
            b.feed(leave.as_bytes());
            assert_eq!(a.text(), "abcd\u{754C}0123X");
            assert_eq!(cells(&a), cells(&b), "{tail:?}");
            assert_eq!(a.text(), b.text());
        }
    }

    #[test]
    fn a_saved_cursor_waits_to_wrap_at_a_right_margin() {
        // Saved (DECSC) while waiting to wrap at the right margin.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[1;5sabcde\x1b7\x1b[3;1H");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"\x1b8X");

        // The cursor and the saved one together, in origin mode.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[3;6s\x1b[?6habcd\x1b7");
        let mut b = a.copy();
        assert_same(&a, &b);
        same(&mut a, &mut b, b"X");
        same(&mut a, &mut b, b"\x1b8Y");

        // The primary screen's cursor, under the alt screen.
        let mut a = T::new(10, 4);
        a.feed(b"\x1b[?69h\x1b[2;5sabcde\x1b[?1049h");
        let mut b = a.copy();
        let primary = |t: &T| {
            let c = &t.term.inactive_grid.cursor;
            (c.pos, c.should_wrap)
        };
        assert_eq!(primary(&a), primary(&b));
        same(&mut a, &mut b, b"\x1b[?1049lX");
    }

    #[test]
    fn left_and_right_margins_survive() {
        let mut a = T::new(12, 6);
        // Origin mode in both margins, the cursor waiting to wrap at the
        // right margin.
        a.feed(b"ab\x1b[?69h\x1b[3;7s\x1b[2;5r\x1b[?6h\x1b[1;1Hhello");
        let mut b = a.copy();
        assert_same(&a, &b);
        assert_eq!(b.term.horizontal_margins, 2..7);
        assert!(b.term.mode().contains(Mode::LEFT_RIGHT_MARGIN));
        same(&mut a, &mut b, b"Zx\x1b[3;1H\x1b[L\x1b[S");

        // The mode alone, with full margins.
        let a = T::new(12, 6).feed(b"\x1b[?69h").copy();
        assert!(a.term.mode().contains(Mode::LEFT_RIGHT_MARGIN));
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

    /// Every cell of the history and both screens: text, style, link,
    /// soft wrap, protection from selective erase.
    #[allow(clippy::type_complexity)]
    fn cells(t: &T) -> Vec<(String, String, Style, Option<String>, bool, bool)> {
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
                    // A wide character's second half is erased or kept
                    // with its first, whatever its own protection. A
                    // first half a shift made narrow gets its pair back in
                    // a copy, which has the first half's protection.
                    let protected = if square.is_spacer()
                        && col > 0
                        && (row[col - 1].is_wide()
                            || crate::codepoint_width::codepoint_width(
                                row[col - 1].c() as u32
                            ) == Some(2))
                    {
                        row[col - 1].is_protected()
                    } else {
                        square.is_protected()
                    };
                    out.push((
                        format!("{line},{col}"),
                        text,
                        style,
                        link,
                        wrap,
                        protected,
                    ));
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
                "seed {seed}{when} ({}x{}): {diff:?}\ninput: {input:?}\nsnapshot: {:?}\nhistory {} vs {}\nmargins {:?} vs {:?}, modes {:?}\na: {:?}\nb: {:?}",
                a.term.columns(),
                a.term.screen_lines(),
                String::from_utf8_lossy(&a.term.snapshot_formatted()),
                a.term.grid.history_size(),
                b.term.grid.history_size(),
                a.term.horizontal_margins,
                b.term.horizontal_margins,
                a.term.mode(),
                a.text(),
                b.text()
            );
        }
    }

    /// The first row of the prompt at or above `line` on `g`, as
    /// `prompt_start_at_or_above` finds it.
    fn prompt_start(g: &Grid<Square>, line: i32) -> Option<i32> {
        let top = -(g.history_size() as i32);
        let mark = |line: i32| g.header(Line(line)).semantic_prompt();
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
            let unmarked = |line: i32| {
                g.header(Line(line)).semantic_prompt() == SemanticPrompt::None
            };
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
                    .is_none_or(|start| g.header(Line(start)).command_start());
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
                    || (g.header(Line(line)).command_start()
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
        shell_difference_at(a, b, seed, when, input, true);
    }

    /// `placed`: the copy's cursor is where the original's is. What
    /// follows the cursor, the row a running command's `C` flags and the
    /// last command's output (found from the cursor) aren't compared where
    /// a cursor can't be placed: the copy's marks go on the row its
    /// cursor is on.
    fn shell_difference_at(
        a: &T,
        b: &T,
        seed: usize,
        when: &str,
        input: &str,
        placed: bool,
    ) {
        let (mut sa, mut sb) = (a.shell(), b.shell());
        if !placed {
            sb.1 = sa.1;
            for (x, y) in sa.0.iter().zip(sb.0.iter_mut()) {
                y.2 = x.2;
            }
            // The row the copy's cursor is on instead: its `C` takes the
            // mark off a row with no prompt cells.
            let region = &a.term.scroll_region;
            let row = a.term.grid.cursor.pos.row;
            let near = Line(
                row.0
                    .clamp(region.start.0, (region.end.0 - 1).max(region.start.0)),
            );
            let top = -(a.term.grid.history_size() as i32);
            if let Some(at) = usize::try_from(near.0 - top)
                .ok()
                .filter(|&i| i < sa.0.len())
            {
                sb.0[at].1 = sa.0[at].1;
            }
            sa.3 = None;
            sb.3 = None;
        }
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
            "\x0b",
            "\x0c",
            "\x1bD",
            "\x1bM",
            "\x1bE",
            "\x1b[L",
            "\x1b[2M",
            "\x1b[20h",
            "\x1b[20l",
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
            "\x1b[1\"q",
            "\x1b[0\"q",
            "\x1bV",
            "\x1bW",
            "\x1b[?K",
            "\x1b[?1K",
            "\x1b[?2J",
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
            "\x1b[?69h",
            "\x1b[?69l",
            "\x1b[2;5s",
            "\x1b[3;12s",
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
            // A cursor with a pending wrap on a row that wraps on (which
            // restoring a saved cursor, or rows scrolled under it, makes)
            // keeps the row's wrap only while the saved cursor is that one
            // too, saved in the origin mode now set (see `write_state`).
            let g = &a.term.grid;
            let c = &g.cursor;
            let row = c.pos.row.0;
            let on_wrapped = c.should_wrap
                && row + 1 < g.screen_lines() as i32
                && g[Line(row)][Column(g.columns() - 1)].wrapline();
            let saved = &g.saved_cursor;
            let together = saved.should_wrap
                && saved.pos == c.pos
                && g.saved_origin == a.term.mode().contains(Mode::ORIGIN);
            if on_wrapped && !together {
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
            // Below, cursors that come along without their pending wrap
            // (the cells do): the cursors and the tail aren't compared.
            // A cursor waiting to wrap where printing doesn't wrap (DECRC,
            // or margins moved or reset under it) is placed with a right
            // margin set just after it, which can't be done at column 0.
            let first =
                |g: &Grid<Square>, cur: &crate::crosswords::pos::Cursor<Square>| {
                    cur.should_wrap && cur.pos.col.0 == 0 && g.columns() > 1
                };
            let mut cursor_lost = first(g, &g.saved_cursor) || first(ig, &ig.cursor);
            // Nor on the first column of a wide character, which doesn't
            // fit before any right margin there (DECRC, after the cells
            // under a saved cursor changed, can leave one).
            let lead =
                |g: &Grid<Square>, cur: &crate::crosswords::pos::Cursor<Square>| {
                    let col = cur.pos.col.0.min(g.columns() - 1);
                    cur.should_wrap && super::on_wide_lead(g, (cur.pos.row.0, col))
                };
            cursor_lost |= lead(g, &g.saved_cursor) || lead(ig, &ig.cursor) || lead(g, c);
            // The cursor is placed after the margins are set, and setting
            // them again homes it: unless the margins are the screen
            // edges, or it's placed with the saved cursor, it can't wait
            // to wrap where printing doesn't wrap.
            let margins = &a.term.horizontal_margins;
            let col = c.pos.col.0;
            let right = if col < margins.end {
                margins.end
            } else {
                g.columns()
            };
            let full = margins.start == 0 && margins.end == g.columns();
            let origin = a.term.mode().contains(Mode::ORIGIN);
            let together =
                saved.should_wrap && saved.pos == c.pos && g.saved_origin == origin;
            cursor_lost |=
                c.should_wrap && col + 1 != right && !together && (!full || first(g, c));
            // Every fourth terminal with its history compressed: it reads
            // the same.
            if seed % 4 == 1 {
                let before = a.term.snapshot_formatted();
                a.term.compress_history(None);
                assert!(
                    a.term.snapshot_formatted() == before,
                    "seed {seed}: compressed"
                );
            }
            let mut b = a.copy();
            first_difference(&a, &b, seed, "", &input);
            // (Not the plain text: a tab copies as `\t` from the original
            // and as blanks from the copy, which can't hold one.)
            assert_eq!(a.term.grid.history_size(), b.term.grid.history_size());
            // DECRC of a cursor saved in origin mode, after the region
            // changed, leaves it outside the region with origin mode on
            // (as in xterm); no CUP reaches that, so a copy can't either.
            // The same with the left and right margins.
            let region = &a.term.scroll_region;
            let row = a.term.grid.cursor.pos.row;
            let col = a.term.grid.cursor.pos.col.0;
            let outside = a.term.mode().contains(Mode::ORIGIN)
                && (row < region.start
                    || row >= region.end
                    || !a.term.horizontal_margins.contains(&col));
            cursor_lost |= outside;
            if !cursor_lost {
                assert_eq!(a.cursor(), b.cursor(), "seed {seed}: cursor");
            }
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
            assert_eq!(
                a.term.horizontal_margins, b.term.horizontal_margins,
                "seed {seed}: left and right margins"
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
                shell_difference_at(&a, &b, seed, "", &input, !outside);
            }
            if cursor_lost {
                continue;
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

    /// DECRC of a cursor saved in origin mode, after a region was set,
    /// leaves it outside the region; the copy's cursor lands on the
    /// region's nearest row, and the prompt mark that restates the state
    /// must go on that row without changing its kind.
    #[test]
    fn a_cursor_outside_the_origin_region_changes_no_prompt_mark() {
        let mut a = T::new(10, 6);
        a.feed(
            b"\x1b[4;1Hxyz\x1b[2;1H\x1b]133;P\x07\x1b[1;1H\x1b]133;P;k=s\x07\
              \x1b[?6h\x1b7\x1b[2;4r\x1b8",
        );
        assert_eq!(a.term.grid.cursor.pos.row, Line(0));
        let b = a.copy();
        assert_eq!(a.marks(), b.marks());
    }

    /// A narrowed `U+231A` (text presentation) under a saved cursor that
    /// waits to wrap at a right margin: writing it again prints it wide
    /// first, which wraps before the margin, so the cell is left alone.
    #[test]
    fn a_text_presentation_cell_under_a_pending_wrap_stays_where_it_is() {
        let mut a = T::new(20, 8);
        a.feed(
            "\x1b[?69h\x1b[;5s\x1b[?6h\x1b[5G\x1bqk\x1b7\x1b[3s\x1b3$ \u{231a}\u{fe0e}"
                .as_bytes(),
        );
        let b = a.copy();
        assert_eq!(cells(&a), cells(&b));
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
            // The same inside a run of cells, after its first.
            "\x1b[5G\u{1f466}\x1b[3G\u{1f469}\u{200d}\x1b[1Gab",
        ] {
            let mut a = T::new(8, 2);
            a.feed(input.as_bytes());
            let b = a.copy();
            assert_eq!(cells(&a), cells(&b), "{input:?}");
        }
    }

    #[test]
    fn a_wide_character_that_lost_its_width_among_others() {
        // The client makes it wide, so without its second half it's a
        // blank, and the ones after it stay where they are.
        let mut a = T::new(8, 2);
        a.feed("\u{754c}\u{8a9e}\u{6587}".as_bytes());
        let mut row = a.term.grid.row_mut(Line(0));
        row[Column(2)].set_wide(Wide::Narrow);
        row[Column(3)].set_wide(Wide::Narrow);
        let b = a.copy();
        assert_eq!(b.term.grid[Line(0)][Column(2)].c(), ' ');
        assert_eq!(b.term.grid[Line(0)][Column(4)].c(), '\u{6587}');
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
                "{:?} wrap {} {:?} {:?} {link:?} protected {}",
                c.pos,
                c.should_wrap,
                c.pending_style,
                c.charsets,
                c.template.is_protected()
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
        // (Only ISO protection acts differently from none or DEC's, and the
        // inactive screen's goes when the alt screen is entered.)
        let iso = |g: &Grid<Square>| g.protected_mode == ProtectedMode::Iso;
        let _ = writeln!(s, "iso {}", iso(g));
        if term.mode().contains(Mode::ALT_SCREEN) {
            let _ = writeln!(s, "primary cursor {} iso {}", pen(ig, &ig.cursor), iso(ig));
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
    fn padding_before_a_widened_cluster_is_never_protected() {
        // DECSCA changes between a narrow base and the continuation that
        // widens it, which wraps it and pads the row it leaves. The
        // padding is no one's content: unprotected in either order, so
        // a copy's (written under whatever pen the replay has) is too.
        let paint = "\x1b[1;5H\x1b[41m\x1b[?K";
        for input in [
            "\x1b[?2027habcd\x1b[1\"q\u{263a}\x1b[0\"q\u{fe0f}",
            "\x1b[?2027habcd\u{263a}\x1b[1\"q\u{fe0f}\x1b[0\"q",
        ] {
            resumes(5, 3, input, paint);
            let mut a = T::new(5, 3);
            a.feed(input.as_bytes());
            let b = rebuilt(&a);
            for t in [&a, &b] {
                let pad = t.term.grid[Line(0)][Column(4)];
                assert!(pad.is_leading_spacer() && !pad.is_protected(), "{input:?}");
            }
            let (mut a, mut b) = (a, b);
            a.feed(paint.as_bytes());
            b.feed(paint.as_bytes());
            for t in [&a, &b] {
                let pad = t.term.grid[Line(0)][Column(4)];
                assert_eq!(
                    t.term.grid.style_of(&pad).bg,
                    crate::config::colors::AnsiColor::Indexed(1)
                );
            }
        }
    }

    #[test]
    fn iso_protection_resumes_as_it_was() {
        // Selected and still protecting, selected and ended (plain erases
        // keep sparing what was protected), and DEC after ISO (they
        // don't).
        let plain = "\x1b[1;1H\x1b[2K\x1b[5X\x1b[J";
        resumes(8, 3, "ab\x1bVPROT", plain);
        resumes(8, 3, "ab\x1bVPROT\x1bWcd", plain);
        resumes(8, 3, "ab\x1bVPROT\x1bW\x1b[1\"qcd\x1b[0\"q", plain);
        // Nothing protected yet: the selection alone is carried.
        resumes(8, 3, "ab\x1bV\x1bWcd", "\x1bVx\x1bW\x1b[1;1H\x1b[2K");
        // Saved cursors, the pen and the wrap among it.
        resumes(5, 3, "\x1bVabcde\x1b7\x1bWf", "\x1b8g\x1b[2K");
        resumes(5, 3, "\x1bV\u{4e2d}\x1bW\u{4e2d}\u{4e2d}", plain);
    }

    #[test]
    fn iso_protection_resumes_on_each_screen() {
        // The primary screen's under an alt-screen program, and the alt
        // screen's own (which leaving doesn't carry back).
        resumes(
            8,
            3,
            "ab\x1bVPROT\x1bW\x1b[?1049h\x1b[1;1H\x1b[1\"qxy\x1b[0\"q",
            "\x1b[2K\x1b[?1049l\x1b[1;1H\x1b[2K",
        );
        resumes(
            8,
            3,
            "ab\x1bVPROT\x1bW\x1b[?1049h\x1b[1;1H\x1bVxy\x1bW",
            "\x1b[2K\x1b[?1049l\x1b[1;1H\x1b[2K",
        );
        // On the primary screen with an alt one waiting: its saved cursor
        // may hold a pen, which entering it again starts from.
        resumes(
            8,
            3,
            "\x1b[?1049h\x1b[1\"q\x1b7\x1b[?1049lab\x1bVcd\x1bW",
            "\x1b[1;1H\x1b[2K",
        );
    }

    #[test]
    fn blanks_the_snapshot_writes_and_erases_are_never_protected() {
        // A protecting pen wrote a row that wraps onto cells never written
        // (here in the scrollback), and ISO protection is selected after:
        // the blanks the snapshot writes to wrap, and erases again, must
        // go unprotected, or that erase would spare them.
        resumes(
            10,
            2,
            "\x1b[1\"q\x1bD1234567890123\x1b[?1K\n\x1bMe\u{301}\x1b[H\x1b[2@\x1b[2M\t\x1bV",
            "",
        );
        resumes(
            10,
            3,
            "\x1b[1\"q1234567890123\x1b[?1K\n\n\n\x1bV",
            "\x1b[2K",
        );
    }

    #[test]
    fn protected_cells_and_pens_resume_as_they_were() {
        // Protected cells among others, the pen protecting, and a saved
        // cursor protecting while the pen doesn't.
        resumes(8, 3, "ab\x1b[1\"qPROT\x1b[0\"qcd", "\x1b[1G\x1b[?2Kx");
        resumes(
            8,
            3,
            "\x1b[1\"q\x1b7\x1b[0\"qx\x1b[2;1H\x1b[1\"q",
            "y\x1b8z\x1b[?J",
        );
        // The saved cursor waiting to wrap where the cursor does, which
        // restoring brings back with its pen after the row's rewrite.
        resumes(
            5,
            3,
            "\x1b[1\"qabcdefghij\x1b7\x1b[0\"qk\x1b8\x1b[0\"q",
            "l\x1b[H\x1b[?J",
        );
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
            "\x0b",
            "\x0c",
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
            "\x1b[1\"q",
            "\x1b[\"q",
            "\x1bV",
            "\x1bW",
            "\x1b[?2K",
            "\x1b[?J",
            "\x1b[?1J",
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
        let together = saved.should_wrap
            && saved.pos == c.pos
            && g.saved_origin == term.mode().contains(Mode::ORIGIN);
        if c.should_wrap && wraps(g, c.pos.row.0) && !together {
            return true;
        }
        let region = &term.scroll_region;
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
                        split || two_pens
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
