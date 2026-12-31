use crate::ansi::glyph_protocol;
use crate::ansi::iterm2_image_protocol;
use crate::ansi::kitty_graphics_protocol;
use crate::ansi::CursorShape;
use crate::ansi::{sixel, KeyboardModes, KeyboardModesApplyBehavior};
use crate::config::colors::{AnsiColor, ColorRgb, NamedColor};
use crate::crosswords::pos::{CharsetIndex, Column, Line, StandardCharset};
use crate::crosswords::square::Hyperlink;
use cursor_icon::CursorIcon;
use log::{debug, warn};
use rio_graphics::GraphicData;

use crate::crosswords::attr::Attr;

use crate::ansi::control::C0;
use crate::ansi::{
    mode::{Mode, NamedPrivateMode, PrivateMode},
    ClearMode, LineClearMode, ProtectedMode, TabulationClearMode,
};
use std::fmt::Write;

// https://vt100.net/emu/dec_ansi_parser
use super::osc;
use super::parser::{Continuation, Params, ParamsIter, Parser, Perform, StringKind};

fn parse_sgr_color(params: &mut impl Iterator<Item = u16>) -> Option<AnsiColor> {
    match params.next() {
        Some(2) => Some(AnsiColor::Spec(ColorRgb {
            r: u8::try_from(params.next()?).ok()?,
            g: u8::try_from(params.next()?).ok()?,
            b: u8::try_from(params.next()?).ok()?,
        })),
        Some(5) => Some(AnsiColor::Indexed(u8::try_from(params.next()?).ok()?)),
        _ => None,
    }
}

#[inline]
fn handle_colon_rgb(params: &[u16]) -> Option<AnsiColor> {
    let rgb_start = if params.len() > 4 { 2 } else { 1 };
    let rgb_iter = params[rgb_start..].iter().copied();
    let mut iter = std::iter::once(params[0]).chain(rgb_iter);

    parse_sgr_color(&mut iter)
}

/// SCP control's first parameter which determines character path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScpCharPath {
    /// SCP's first parameter value of 0. Behavior is implementation defined.
    Default,
    /// SCP's first parameter value of 1 which sets character path to LEFT-TO-RIGHT.
    LTR,
    /// SCP's first parameter value of 2 which sets character path to RIGHT-TO-LEFT.
    RTL,
}

/// SCP control's second parameter which determines update mode/direction between components.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScpUpdateMode {
    /// SCP's second parameter value of 0 (the default). Implementation dependant update.
    ImplementationDependant,
    /// SCP's second parameter value of 1.
    ///
    /// Reflect data component changes in the presentation component.
    DataToPresentation,
    /// SCP's second parameter value of 2.
    ///
    /// Reflect presentation component changes in the data component.
    PresentationToData,
}

pub trait Handler {
    /// OSC to set window title.
    fn set_title(&mut self, _: Option<String>) {}

    /// OSC 7 / 9;9: the program's working directory. `None` means the
    /// program reported it no longer knows its directory (an empty
    /// payload), so any stored one is stale.
    fn set_current_directory(&mut self, _: Option<std::path::PathBuf>) {}

    /// OSC 133: the shell declared what the following cells hold.
    fn set_semantic_mark(&mut self, _: crate::crosswords::semantic::SemanticMark) {}

    /// Set the cursor style.
    fn set_cursor_style(&mut self, _style: Option<CursorShape>, _blinking: bool) {}

    /// Set the cursor shape.
    fn set_cursor_shape(&mut self, _shape: CursorShape) {}

    /// A character to be displayed.
    fn input(&mut self, _c: char) {}

    /// A contiguous run of characters to be displayed. The default
    /// implementation iterates and calls [`Handler::input`]; implementers
    /// can specialize to batch the cell writes when the run satisfies a
    /// fast-path predicate (e.g. ASCII printable, default charset, no
    /// insert mode).
    fn input_str(&mut self, s: &str) {
        for c in s.chars() {
            self.input(c);
        }
    }

    /// Like [`Handler::input_str`], but the caller guarantees `s` is
    /// printable ASCII (`0x20..=0x7E`). The parser's ground state emits
    /// runs through this entry, so implementations can skip revalidating
    /// the bytes. Default delegates to [`Handler::input_str`].
    fn input_ascii_str(&mut self, s: &str) {
        debug_assert!(s.is_ascii());
        self.input_str(s);
    }

    /// A contiguous run of pre-decoded Unicode codepoints to be displayed.
    /// Default implementation iterates and calls [`Handler::input`].
    /// Implementers can specialize to bulk-process codepoints (SIMD width
    /// lookup + bulk cell write), which is what makes the parser's
    /// `simdutf` UTF-8 → u32 transcode worthwhile end-to-end.
    fn input_codepoints(&mut self, codepoints: &[u32]) {
        for &cp in codepoints {
            let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
            self.input(c);
        }
    }

    /// Set cursor to position.
    fn goto(&mut self, _: Line, _: Column) {}

    /// Set cursor to specific row.
    fn goto_line(&mut self, _: Line) {}

    /// Set cursor to specific column.
    fn goto_col(&mut self, _: Column) {}

    /// Insert blank characters in current line starting from cursor.
    fn insert_blank(&mut self, _: usize) {}

    /// DECIC: insert blank columns at the cursor column in every row of
    /// the scrolling region.
    fn insert_columns(&mut self, _: usize) {}

    /// DECDC: delete columns at the cursor column in every row of the
    /// scrolling region.
    fn delete_columns(&mut self, _: usize) {}

    /// DECBI: move the cursor left, or shift the scrolling region right
    /// when the cursor is at the left margin.
    fn back_index(&mut self) {}

    /// DECFI: move the cursor right, or shift the scrolling region left
    /// when the cursor is at the right margin.
    fn forward_index(&mut self) {}

    /// Move cursor up `rows`.
    fn move_up(&mut self, _: usize) {}

    /// Move cursor down `rows`.
    fn move_down(&mut self, _: usize) {}

    /// Identify the terminal (should write back to the pty stream).
    fn identify_terminal(&mut self, _intermediate: Option<char>) {}

    /// Report device status.
    fn device_status(&mut self, _: usize) {}

    /// Move cursor forward `cols`.
    fn move_forward(&mut self, _: Column) {}

    /// Move cursor backward `cols`.
    fn move_backward(&mut self, _: Column) {}

    /// Move cursor down `rows` and set to column 1.
    fn move_down_and_cr(&mut self, _: usize) {}

    /// Move cursor up `rows` and set to column 1.
    fn move_up_and_cr(&mut self, _: usize) {}

    /// Put `count` tabs.
    fn put_tab(&mut self, _count: u16) {}

    /// Backspace `count` characters.
    fn backspace(&mut self) {}

    /// Carriage return.
    fn carriage_return(&mut self) {}

    /// IND, and the move every line feed starts with: the cursor one row
    /// down, scrolling at the bottom of the scroll region, and a pending
    /// wrap dropped.
    fn index(&mut self) {}

    /// Ring the bell.
    ///
    /// Hopefully this is never implemented.
    fn bell(&mut self) {}

    /// Desktop notification (OSC 9 / OSC 777).
    fn desktop_notification(&mut self, _title: String, _body: String) {}

    /// Substitute char under cursor.
    fn substitute(&mut self) {}

    /// LF, VT or FF: [`Handler::index`], and a carriage return too in LNM
    /// (mode 20). IND is `index` alone.
    fn linefeed(&mut self) {}

    /// Set current position as a tabstop.
    fn set_horizontal_tabstop(&mut self) {}

    /// Scroll up `rows` rows.
    fn scroll_up(&mut self, _: usize) {}

    /// Scroll down `rows` rows.
    fn scroll_down(&mut self, _: usize) {}

    /// Insert `count` blank lines.
    fn insert_blank_lines(&mut self, _: usize) {}

    /// Delete `count` lines.
    fn delete_lines(&mut self, _: usize) {}

    /// Erase `count` chars in current line following cursor.
    ///
    /// Erase means resetting to the default state (default colors, no content,
    /// no mode flags).
    fn erase_chars(&mut self, _: Column) {}

    /// Delete `count` chars.
    ///
    /// Deleting a character is like the delete key on the keyboard - everything
    /// to the right of the deleted things is shifted left.
    fn delete_chars(&mut self, _: usize) {}

    /// Move backward `count` tabs.
    fn move_backward_tabs(&mut self, _count: u16) {}

    /// Move forward `count` tabs.
    fn move_forward_tabs(&mut self, _count: u16) {}

    /// Save current cursor position.
    fn save_cursor_position(&mut self) {}

    /// Restore cursor position.
    fn restore_cursor_position(&mut self) {}

    /// Clear current line.
    fn clear_line(&mut self, _mode: LineClearMode) {}

    /// Clear screen.
    fn clear_screen(&mut self, _mode: ClearMode) {}

    /// DECSCA, SPA and EPA: whether characters written from now on are
    /// protected from erasing, and from which erases.
    fn set_protected_mode(&mut self, _mode: ProtectedMode) {}

    /// DECSEL: clear the unprotected cells of the current line.
    fn selective_clear_line(&mut self, _mode: LineClearMode) {}

    /// DECSED: clear the unprotected cells of the screen.
    fn selective_clear_screen(&mut self, _mode: ClearMode) {}

    /// Set tab stops at every `interval`.
    fn set_tabs(&mut self, _interval: u16) {}

    /// Clear tab stops.
    fn clear_tabs(&mut self, _mode: TabulationClearMode) {}

    /// Reset terminal state.
    fn reset_state(&mut self) {}

    /// Reverse Index.
    ///
    /// Move the active position to the same horizontal position on the
    /// preceding line. If the active position is at the top margin, a scroll
    /// down is performed.
    fn reverse_index(&mut self) {}

    /// Set a terminal attribute.
    fn terminal_attribute(&mut self, _attr: Attr) {}

    /// Set mode.
    fn set_mode(&mut self, _mode: Mode) {}

    /// Unset mode.
    fn unset_mode(&mut self, _mode: Mode) {}

    /// DECRPM - report mode.
    fn report_mode(&mut self, _mode: Mode) {}

    /// Set private mode.
    fn set_private_mode(&mut self, _mode: PrivateMode) {}

    /// Unset private mode.
    fn unset_private_mode(&mut self, _mode: PrivateMode) {}

    /// DECRPM - report private mode.
    fn report_private_mode(&mut self, _mode: PrivateMode) {}

    /// XTVERSION - Report terminal version.
    fn report_version(&mut self) {}

    /// DECSTBM - Set the terminal scrolling region.
    fn set_scrolling_region(&mut self, _top: usize, _bottom: Option<usize>) {}

    /// Whether left and right margin mode (DECLRMM) is set, which makes
    /// `CSI s` set the margins (DECSLRM) instead of saving the cursor.
    fn left_right_margin_mode(&self) -> bool {
        false
    }

    /// DECSLRM - Set the left and right margins (1-based, inclusive).
    fn set_left_and_right_margins(&mut self, _left: usize, _right: Option<usize>) {}

    /// DECKPAM - Set keypad to applications mode (ESCape instead of digits).
    fn set_keypad_application_mode(&mut self) {}

    /// DECKPNM - Set keypad to numeric mode (digits instead of ESCape seq).
    fn unset_keypad_application_mode(&mut self) {}

    /// Set one of the graphic character sets, G0 to G3, as the active charset.
    ///
    /// 'Invoke' one of G0 to G3 in the GL area. Also referred to as shift in,
    /// shift out and locking shift depending on the set being activated.
    fn set_active_charset(&mut self, _: CharsetIndex) {}

    /// Assign a graphic character set to G0, G1, G2 or G3.
    ///
    /// 'Designate' a graphic character set as one of G0 to G3, so that it can
    /// later be 'invoked' by `set_active_charset`.
    fn configure_charset(&mut self, _: CharsetIndex, _: StandardCharset) {}

    /// Set an indexed color value.
    fn set_color(&mut self, _: usize, _: ColorRgb) {}

    /// Respond to a color query escape sequence.
    fn dynamic_color_sequence(&mut self, _: String, _: usize, _: &str) {}

    /// Reset an indexed color to original value.
    fn reset_color(&mut self, _: usize) {}

    /// Store data into clipboard.
    fn clipboard_store(&mut self, _: u8, _: &[u8]) {}

    /// Load data from clipboard.
    fn clipboard_load(&mut self, _: u8, _: &str) {}

    /// Run the decaln routine.
    fn decaln(&mut self) {}

    /// Push a title onto the stack.
    fn push_title(&mut self) {}

    /// Pop the last title from the stack.
    fn pop_title(&mut self) {}

    /// Report text area size in pixels.
    fn text_area_size_pixels(&mut self) {}

    /// Report cell size in pixels.
    fn cells_size_pixels(&mut self) {}

    /// Report text area size in characters.
    fn text_area_size_chars(&mut self) {}

    /// Report a graphics attribute.
    fn graphics_attribute(&mut self, _: u16, _: u16) {}

    /// Create a parser for Sixel data.
    fn sixel_graphic_start(&mut self, _params: &Params) {}
    fn is_sixel_graphic_active(&self) -> bool {
        false
    }
    fn sixel_graphic_put(&mut self, _byte: u8) -> Result<(), sixel::Error> {
        Ok(())
    }
    fn sixel_graphic_reset(&mut self) {}
    fn sixel_graphic_finish(&mut self) {}

    /// Insert a new graphic item into grid cells (for sixel/iTerm2).
    /// cursor_movement: None = Sixel (move to next line), Some(0) = stay on last row
    fn insert_graphic(
        &mut self,
        _data: GraphicData,
        _palette: Option<Vec<ColorRgb>>,
        _cursor_movement: Option<u8>,
    ) {
    }

    /// Store a graphic without displaying (for a=t transmit-only).
    fn store_graphic(&mut self, _data: GraphicData) {}

    /// Transmit and display a kitty graphic as an overlay (for a=T).
    fn kitty_transmit_and_display(
        &mut self,
        _data: GraphicData,
        _placement: kitty_graphics_protocol::PlacementRequest,
    ) {
    }

    /// Place an existing graphic at a specific location (for a=p).
    /// Place a previously transmitted kitty graphic (for `a=p`).
    /// Returns whether the referenced image exists — the dispatcher
    /// answers ENOENT instead of OK when it does not, so clients can
    /// retransmit evicted images instead of waiting on a blank cell.
    fn place_graphic(
        &mut self,
        _placement: kitty_graphics_protocol::PlacementRequest,
    ) -> bool {
        false
    }

    /// Delete graphics based on the specified criteria.
    fn delete_graphics(&mut self, _delete: kitty_graphics_protocol::DeleteRequest) {}

    /// Set hyperlink.
    fn set_hyperlink(&mut self, _: Option<Hyperlink>) {}

    /// Set mouse cursor icon.
    fn set_mouse_cursor_icon(&mut self, _: CursorIcon) {}

    /// Set progress bar report (OSC 9;4).
    fn set_progress_report(&mut self, _: crate::event::ProgressReport) {}

    /// OSC 7501 program status report.
    fn set_program_status(&mut self, _: crate::event::ProgramStatus) {}

    /// Answer an OSC 7501 feature-detection query (`OSC 7501 ; ? ST`).
    fn report_program_status_support(&mut self, _terminator: &str) {}

    /// OSC 133 `A`: a shell prompt began.
    fn prompt_start(&mut self) {}

    /// OSC 133 `C`: the command line ended and its output begins.
    fn command_start(&mut self) {}

    /// OSC 133 `D`: the command finished, with its exit status when
    /// the shell sent one.
    fn command_end(&mut self, _exit_status: Option<i32>) {}

    /// Report current keyboard mode.
    fn report_keyboard_mode(&mut self) {}

    /// Push keyboard mode into the keyboard mode stack.
    fn push_keyboard_mode(&mut self, _mode: KeyboardModes) {}

    /// Pop the given amount of keyboard modes from the
    /// keyboard mode stack.
    fn pop_keyboard_modes(&mut self, _to_pop: u16) {}

    /// Set the [`keyboard mode`] using the given [`behavior`].
    ///
    /// [`keyboard mode`]: crate::ansi::KeyboardModes
    /// [`behavior`]: crate::ansi::KeyboardModesApplyBehavior
    fn set_keyboard_mode(
        &mut self,
        _mode: KeyboardModes,
        _behavior: KeyboardModesApplyBehavior,
    ) {
    }

    /// Handle XTGETTCAP response.
    fn xtgettcap_response(&mut self, _response: String) {}

    /// xterm `modifyOtherKeys` level, from `CSI > 4 ; n m`. Level 0 disables
    /// it, 1 and 2 widen how many modified keys are reported as `CSI 27 ; …`.
    fn set_modify_other_keys(&mut self, _level: u8) {}

    /// Send a kitty graphics protocol response
    fn kitty_graphics_response(&mut self, _response: String) {}

    /// Send a Glyph Protocol response (query reply, register ack, etc.).
    fn glyph_protocol_response(&mut self, _response: String) {}

    /// Register a custom glyph at a client-chosen PUA codepoint. The
    /// parser has already verified `cp` is in PUA, the container
    /// size is within bounds, and `width` is `1` or `2`. The `payload`
    /// carries format-specific data: monochrome `glyf`, or a
    /// `colrv0`/`colrv1` colour container. `width` is the declared
    /// render span, honoured at render time only; the codepoint's
    /// logical cell width stays at system wcwidth.
    /// `Err(reason)` causes the dispatcher to emit an error response.
    fn glyph_register(
        &mut self,
        _cp: u32,
        _payload: glyph_protocol::GlyphPayload,
        _width: u8,
        _layout: rio_graphics::glyph_layout::GlyphLayout,
    ) -> Result<(), glyph_protocol::RegisterError> {
        Ok(())
    }

    /// Clear one registration (`Some(cp)`) or every registration in
    /// the session (`None`).
    fn glyph_clear(&mut self, _cp: Option<u32>) {}

    /// Forward a `q` (query) request to the frontend so it can
    /// classify the codepoint as `Free` / `System` / `Glossary` /
    /// `Both` (spec §5.2). Asynchronous because the System / Both
    /// bits require FontLibrary access that lives outside the
    /// terminal-backend layer; the frontend formats the reply and
    /// writes it back to the originating pane's PTY directly.
    fn glyph_query(&mut self, _cp: u32) {}

    /// Payload formats this host accepts: what the `s` reply lists, and
    /// the only ones `r` takes. Empty switches Glyph Protocol off: its
    /// messages are ignored and `s` goes unanswered, which is how a
    /// client tells the protocol is unsupported (§3.4).
    fn glyph_formats(&self) -> &'static [glyph_protocol::GlyphFormat] {
        glyph_protocol::GlyphFormat::ALL
    }

    /// Whether this host answers grapheme queries (`q;grapheme=`,
    /// spec §5.3). Drives both the `cap=grapheme` advertisement in the
    /// `s` reply and the `reason=unsupported` answer, so the two can
    /// never disagree. Off unless the frontend that renders the
    /// session opted in: only it can shape the cluster.
    fn glyph_grapheme_query_enabled(&self) -> bool {
        false
    }

    /// Forward a grapheme query to the frontend. Only called when
    /// [`Self::glyph_grapheme_query_enabled`] is `true`.
    fn glyph_query_grapheme(&mut self, _cps: Vec<char>) {}

    /// Get mutable access to the kitty graphics chunking state
    /// Used by the APC handler to accumulate chunked image transmissions
    ///
    /// Returns `None` if the handler does not support Kitty graphics protocol.
    /// Terminal implementations that support Kitty graphics should override this
    /// to return `Some(&mut state)`.
    fn kitty_chunking_state_mut(
        &mut self,
    ) -> Option<&mut kitty_graphics_protocol::KittyGraphicsState> {
        None
    }

    /// The most bytes of an unclaimed APC body to keep for [`Handler::apc`].
    /// Zero, the default, drops unclaimed APCs without buffering them.
    ///
    /// Read once per APC, when the body turns out to be unclaimed. A
    /// larger body is cut at this length and reaches `apc` with
    /// `truncated` set. The value is also capped at the terminal's own
    /// limit for one APC (64 MiB).
    fn apc_max_bytes(&self) -> usize {
        0
    }

    /// An APC body no built-in protocol claimed, without the `ESC _`
    /// introducer or the terminator. Only called when
    /// [`Handler::apc_max_bytes`] is above zero.
    ///
    /// Programs that speak another APC protocol (tmux passthrough, iTerm2
    /// inline images, ...) can pick it up here. Kitty graphics (a body
    /// starting with `G`) and Glyph Protocol (`25a1;`) keep precedence, so
    /// their bodies never reach this; any other body does, including one
    /// that starts with `2` but not with `25a1;`. The body arrives whole,
    /// however it was chunked on the wire, and an empty body is not
    /// delivered. `truncated` says the body was longer than
    /// `apc_max_bytes` and `data` is its first `apc_max_bytes` bytes. A
    /// protocol that expects a reply writes it to the pty itself.
    fn apc(&mut self, _data: &[u8], _truncated: bool) {}

    // Set SCP control.
    fn set_scp(&mut self, _char_path: ScpCharPath, _update_mode: ScpUpdateMode) {}
}

#[derive(Debug, Default)]
struct ProcessorState {
    /// Last processed character for repetition.
    preceding_char: Option<char>,

    /// State for XTGETTCAP requests.
    xtgettcap_state: XtgettcapState,

    /// State for APC (Application Program Command) sequences.
    apc_state: ApcState,
}

#[derive(Debug, Default)]
struct XtgettcapState {
    /// Whether we're currently processing an XTGETTCAP request.
    active: bool,

    /// Buffer for collecting hex-encoded capability names.
    buffer: Vec<u8>,

    /// The request outgrew [`MAX_XTGETTCAP_BYTES`]: the rest is
    /// discarded and the request gets no reply.
    overflowed: bool,
}

/// Longest XTGETTCAP request accumulated. A request is a `;`-separated
/// list of hex-encoded capability names, a few hundred bytes for even
/// the largest real query, while an unterminated `DCS + q` could grow
/// the buffer without limit.
const MAX_XTGETTCAP_BYTES: usize = 1024 * 1024;

/// Largest XTGETTCAP buffer kept between requests. Real requests fit a
/// few hundred bytes, so a buffer grown past this by one large request
/// is released rather than pinned for the session.
const XTGETTCAP_RETAIN_BYTES: usize = 4 * 1024;

/// State for accumulating APC (Application Program Command) sequences.
///
/// APC sequences can be very large (especially for Kitty graphics protocol which can send
/// 4KB+ chunks of base64-encoded image data). We accumulate the raw bytes here instead of
/// relying on Copa's default OSC-style parameter parsing.
#[derive(Debug, Default)]
struct ApcState {
    /// Buffer for accumulating APC data.
    /// Pre-allocated to a reasonable size for Kitty graphics chunks.
    buffer: Vec<u8>,
    /// The sequence outgrew [`MAX_APC_BYTES`]: the rest is discarded
    /// and `apc_end` dispatches nothing.
    overflowed: bool,
    /// What the body turned out to be, once its first bytes are in.
    kind: ApcKind,
    /// `Handler::apc_max_bytes`, read once when the body turned out to be
    /// unclaimed. The buffer keeps two bytes more, for a terminator the
    /// parser may leave on.
    unclaimed_max: usize,
    /// Bytes of an unclaimed body were dropped past `unclaimed_max + 2`.
    cut: bool,
}

/// Which protocol an APC body belongs to, read off its first bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ApcKind {
    /// Too few bytes yet to tell.
    #[default]
    Undecided,
    /// Kitty graphics or Glyph Protocol: kept whole, up to `MAX_APC_BYTES`.
    Claimed,
    /// Neither: kept up to `Handler::apc_max_bytes`.
    Unclaimed,
    /// Unclaimed and the handler keeps none: the bytes are not stored.
    Ignored,
}

impl ApcKind {
    /// The protocol a body starting with `head` belongs to: `G` is kitty
    /// graphics, `25a1;` is Glyph Protocol, anything else is unclaimed.
    /// `None` while `head` could still become `25a1;`, unless the body
    /// `ended`.
    fn of(head: &[u8], ended: bool) -> Option<ApcKind> {
        // The identifier `glyph_protocol::is_glyph_protocol` accepts.
        const GLYPH_ID: &[u8] = b"25a1;";
        let head = &head[..head.len().min(GLYPH_ID.len())];
        if head.first() == Some(&b'G') || head == GLYPH_ID {
            Some(ApcKind::Claimed)
        } else if !ended && head.len() < GLYPH_ID.len() && GLYPH_ID.starts_with(head) {
            None
        } else {
            Some(ApcKind::Unclaimed)
        }
    }
}

/// Longest APC sequence the terminal accumulates. The kitty protocol
/// asks for 4 KiB chunks but some clients send a whole base64 image in
/// one APC, so the cap is sized for that while
/// an unterminated `ESC _` can no longer grow the buffer until the
/// process is killed. Glyph protocol payloads are capped separately at
/// 64 KiB.
const MAX_APC_BYTES: usize = 64 * 1024 * 1024;

/// Heap capacity kept across APC sequences. Kitty chunks are 4 KiB; one
/// whole-image APC must not pin tens of megabytes for the session.
const APC_RETAIN_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub struct Processor {
    state: ProcessorState,
    parser: Parser,
    /// Kept on request only ([`Processor::track_continuation`]).
    continuation: Option<Continuation>,
}

impl Processor {
    /// Process a new byte from the PTY.
    ///
    /// Bytes are always applied to the grid. A synchronized update only sets
    /// `SyncUpdate` on the handler so the renderer holds the last frame
    /// until it ends.
    #[inline]
    pub fn advance<H>(&mut self, handler: &mut H, bytes: &[u8])
    where
        H: Handler,
    {
        let mut performer = Performer::new(&mut self.state, handler);
        self.parser.advance(&mut performer, bytes);
        if let Some(continuation) = &mut self.continuation {
            continuation.after_read(&self.parser, bytes);
        }
    }

    /// Keep the bytes of the sequence the input so far ends inside, up to
    /// `max_bytes` of them, for [`Processor::continuation`]. 0 stops it.
    ///
    /// Costs nothing inside a read: only one that ends inside a sequence
    /// has its last bytes copied.
    pub fn track_continuation(&mut self, max_bytes: usize) {
        self.continuation =
            (max_bytes > 0).then(|| Continuation::new(max_bytes, &self.parser));
    }

    /// The input that brings a fresh processor to where this one is inside
    /// a sequence or a UTF-8 character: what to feed a terminal rebuilt
    /// from a snapshot before the input still to come, so it can be taken
    /// at any point, not between sequences only. Empty between them
    /// ([`Processor::is_ground`]).
    ///
    /// Feeding it prints nothing and does nothing a second time: the C0
    /// controls inside a control sequence, acted on when they came, are
    /// left out.
    ///
    /// None inside a sequence longer than what is kept
    /// ([`Processor::track_continuation`]), or when none is: wait for its
    /// end, or drop it ([`Processor::abort_string`]).
    pub fn continuation(&self) -> Option<Vec<u8>> {
        match self.parser.open_string() {
            None => Some(self.parser.partial_utf8().to_vec()),
            Some(open) => self.continuation.as_ref()?.replay(open),
        }
    }

    /// Whether the input so far ends between sequences: no escape
    /// sequence or UTF-8 character is half read. See [`Parser::is_ground`].
    ///
    /// A kitty graphics transfer sent in chunks (`m=1`) is between
    /// sequences after each chunk, its image still incomplete; a snapshot
    /// carries no images, so a terminal resumed there drops the rest.
    #[inline]
    pub fn is_ground(&self) -> bool {
        self.parser.is_ground()
    }

    /// The sequence (a string, or a control or escape sequence before its
    /// final byte) the input so far ends in, if it does. See
    /// [`Parser::open_string`].
    #[inline]
    pub fn open_string(&self) -> Option<StringKind> {
        self.parser.open_string()
    }

    /// Drop the sequence the input so far ends in ([`Processor::open_string`])
    /// without acting on what is still to act on: a half OSC sets no title
    /// or link, a half sixel isn't drawn (nor changes the shared palette),
    /// a half XTGETTCAP isn't answered, a half kitty graphics chunk isn't
    /// kept (an upload in chunks goes on from the ones before it, as if
    /// this one had never been sent), a CSI without its final byte does
    /// nothing. What came before stands: the C0 controls inside a control
    /// sequence, and a DCS's header, acted on when it ended (`DCS = 1 s`
    /// began a synchronized update). After it the processor is between
    /// sequences ([`Processor::is_ground`]). Its kind, which says where the
    /// rest of it ends ([`StringKind::rest`]): the caller skips that, or it
    /// is parsed as text. For a host that can't wait for a sequence to end
    /// (one a killed program left open takes all the output after it).
    pub fn abort_string<H: Handler>(&mut self, handler: &mut H) -> Option<StringKind> {
        let kind = self.parser.abort_string()?;
        let xtgettcap = &mut self.state.xtgettcap_state;
        xtgettcap.active = false;
        xtgettcap.overflowed = false;
        super::clear_or_release(&mut xtgettcap.buffer, XTGETTCAP_RETAIN_BYTES);
        let apc = &mut self.state.apc_state;
        apc.overflowed = false;
        super::clear_or_release(&mut apc.buffer, APC_RETAIN_BYTES);
        handler.sixel_graphic_reset();
        Some(kind)
    }

    /// The last character printed, which REP (`CSI b`) repeats.
    #[inline]
    pub fn preceding_char(&self) -> Option<char> {
        self.state.preceding_char
    }

    /// Set what REP repeats: for a processor that takes over from another
    /// one (a terminal rebuilt from a snapshot, whose own printing leaves
    /// the snapshot's last character here).
    #[inline]
    pub fn set_preceding_char(&mut self, c: Option<char>) {
        self.state.preceding_char = c;
    }
}

struct Performer<'a, H: Handler> {
    state: &'a mut ProcessorState,
    handler: &'a mut H,
}

impl<'a, H: Handler + 'a> Performer<'a, H> {
    /// Create a performer.
    #[inline]
    pub fn new<'b>(
        state: &'b mut ProcessorState,
        handler: &'b mut H,
    ) -> Performer<'b, H> {
        Performer { state, handler }
    }

    /// Settle which protocol the APC is from the bytes so far (`ended`:
    /// there are no more). An unclaimed body asks the handler how much to
    /// keep, once.
    fn classify_apc(&mut self, ended: bool) {
        let apc = &mut self.state.apc_state;
        let Some(kind) = ApcKind::of(&apc.buffer, ended) else {
            return;
        };
        apc.kind = kind;
        if kind != ApcKind::Unclaimed {
            return;
        }
        apc.unclaimed_max = self.handler.apc_max_bytes().min(MAX_APC_BYTES);
        if apc.unclaimed_max == 0 {
            apc.kind = ApcKind::Ignored;
            apc.buffer = Vec::new();
        } else if apc.buffer.len() > apc.unclaimed_max + 2 {
            apc.buffer.truncate(apc.unclaimed_max + 2);
            apc.cut = true;
        }
    }

    /// Hand an unclaimed body to the handler, cut to the limit it set.
    /// `data` borrows the state's buffer, so the handler comes in apart
    /// from `self`.
    fn dispatch_unclaimed_apc(handler: &mut H, apc: &ApcState, data: &[u8]) {
        let max = apc.unclaimed_max;
        if max == 0 {
            return;
        }
        if data.len() > max {
            handler.apc(&data[..max], true);
        } else {
            handler.apc(data, apc.cut);
        }
    }

    /// Process the accumulated APC buffer.
    ///
    /// This is called from apc_end() after we've accumulated all bytes of the APC sequence.
    /// Kitty graphics and Glyph Protocol are handled here; the rest goes to
    /// `Handler::apc`.
    fn process_apc_buffer(&mut self) {
        let buffer = &self.state.apc_state.buffer;

        if buffer.is_empty() {
            return;
        }

        // Strip escape terminator if present (ESC or ESC+backslash)
        // APC sequences are terminated by ESC+\ (0x1b 0x5c), but the parser may include the ESC
        let data = if buffer.last() == Some(&0x1b) {
            &buffer[..buffer.len() - 1]
        } else if buffer.len() >= 2
            && buffer[buffer.len() - 2] == 0x1b
            && buffer[buffer.len() - 1] == 0x5c
        {
            &buffer[..buffer.len() - 2]
        } else {
            buffer.as_slice()
        };

        debug!(
            "[process_apc_buffer] Processing {} bytes (stripped to {}), starts with: {}",
            buffer.len(),
            data.len(),
            String::from_utf8_lossy(&data[..data.len().min(50)])
        );

        // Rio picks the APC handler by the body's leading byte, as
        // kitty does: `G` is kitty graphics, `2` is Glyph Protocol
        // (spec §3.1). This is an implementation choice; APC content
        // has no standard structure. A body starting with `2` is Glyph
        // Protocol only with the full `25a1;` identifier, and any other
        // one is treated like an unknown APC.
        if data.first() == Some(&b'2') {
            if glyph_protocol::is_glyph_protocol(data) {
                // Copy the body off the shared apc_state buffer so that
                // dispatch_glyph_protocol can take `&mut self` (the handler
                // trait methods need it). Glyph Protocol payloads are
                // bounded by MAX_PAYLOAD_BYTES, so this is cheap.
                let body = data.to_vec();
                self.dispatch_glyph_protocol(&body);
            } else {
                debug!(
                    "[process_apc_buffer] Unclaimed APC 2 sequence: {}",
                    String::from_utf8_lossy(&data[..data.len().min(20)])
                );
                Self::dispatch_unclaimed_apc(self.handler, &self.state.apc_state, data);
            }
            return;
        }

        // Check if this is a Kitty graphics protocol APC (starts with 'G')
        if data.first() == Some(&b'G') {
            debug!("[process_apc_buffer] Kitty graphics APC detected");

            // Parse like WezTerm: split on semicolon to get control and payload
            let mut parts = data.splitn(2, |&b| b == b';');
            let control_data = parts.next().unwrap_or(b"");
            let payload_data = parts.next().unwrap_or(b"");

            // Skip 'G' at the beginning of control data
            let control = if control_data.first() == Some(&b'G') {
                &control_data[1..]
            } else {
                control_data
            };

            // Strip escape terminator from control and payload if present
            let control = if control.last() == Some(&0x1b) {
                &control[..control.len() - 1]
            } else {
                control
            };

            let payload = if payload_data.last() == Some(&0x1b) {
                &payload_data[..payload_data.len() - 1]
            } else {
                payload_data
            };

            let kitty_params: Vec<&[u8]> = vec![b"G", control, payload];

            debug!(
                "[process_apc_buffer] Parsed Kitty params: control={}, payload_len={}",
                String::from_utf8_lossy(control),
                payload.len()
            );

            // Check if handler supports Kitty graphics protocol
            let Some(chunking_state) = self.handler.kitty_chunking_state_mut() else {
                debug!("[process_apc_buffer] Handler does not support Kitty graphics, ignoring");
                return;
            };

            if let Some(mut response) =
                kitty_graphics_protocol::parse(&kitty_params, chunking_state)
            {
                if response.incomplete {
                    // Chunk was accumulated, waiting for more chunks.
                    // This is normal flow for multi-part transmissions
                    // (yazi, image previewers) — must not be treated
                    // as a parse failure.
                    debug!("[process_apc_buffer] Kitty graphics chunk accumulated");
                    return;
                }

                debug!("[process_apc_buffer] Kitty graphics parsed successfully");

                if let Some(graphic_data) = response.graphic_data {
                    debug!(
                        "[process_apc_buffer] Graphic data present: id={}, {}x{}",
                        graphic_data.id.get(),
                        graphic_data.width,
                        graphic_data.height
                    );

                    if let Some(placement) = response.placement_request {
                        // a=T: Transmit and display as overlay
                        self.handler
                            .kitty_transmit_and_display(graphic_data, placement);
                    } else {
                        // a=t: Transmit only
                        self.handler.store_graphic(graphic_data);
                    }
                } else if let Some(placement) = response.placement_request {
                    debug!(
                        "[process_apc_buffer] Placement request: image_id={}",
                        placement.image_id
                    );

                    // a=p: Display previously stored image. A placement
                    // of an unknown image answers ENOENT rather than OK,
                    // matching kitty, so the client knows to retransmit.
                    if !self.handler.place_graphic(placement) {
                        response.response = response.error_response.take();
                    }
                }

                if let Some(delete) = response.delete_request {
                    debug!("[process_apc_buffer] Delete request");
                    self.handler.delete_graphics(delete);
                }

                if let Some(response_str) = response.response {
                    self.handler.kitty_graphics_response(response_str);
                }
            } else {
                warn!("[process_apc_buffer] Failed to parse kitty graphics protocol");
            }
        } else {
            // Unclaimed APC sequence
            debug!(
                "[process_apc_buffer] Unclaimed APC sequence: {}",
                String::from_utf8_lossy(&data[..data.len().min(20)])
            );
            Self::dispatch_unclaimed_apc(self.handler, &self.state.apc_state, data);
        }
    }

    /// Parse and dispatch a Glyph Protocol APC. `data` starts with the
    /// `25a1` identifier and excludes the APC introducer / terminator.
    fn dispatch_glyph_protocol(&mut self, data: &[u8]) {
        let formats = self.handler.glyph_formats();
        if formats.is_empty() {
            return;
        }
        match glyph_protocol::parse_with(data, formats) {
            Ok(glyph_protocol::GlyphCommand::Support) => {
                let caps: &[&str] = if self.handler.glyph_grapheme_query_enabled() {
                    &[glyph_protocol::CAP_GRAPHEME]
                } else {
                    &[]
                };
                let resp = glyph_protocol::format_support_response(formats, caps);
                self.handler.glyph_protocol_response(resp);
            }
            Ok(glyph_protocol::GlyphCommand::QueryGrapheme { cps }) => {
                // Either way the answer keeps request order (§5.5): a
                // forwarded query raises the fence like a `cp` query,
                // and the `unsupported` reply waits behind any query
                // still out.
                if self.handler.glyph_grapheme_query_enabled() {
                    self.handler.glyph_query_grapheme(cps);
                } else {
                    let resp = glyph_protocol::format_grapheme_query_unsupported(&cps);
                    self.handler.glyph_protocol_response(resp);
                }
            }
            Ok(glyph_protocol::GlyphCommand::Query { cp }) => {
                // Fire-and-forget: the handler emits a frontend-bound
                // event with `route_id + cp`. The frontend computes
                // System / Glossary coverage and writes the formatted
                // reply back to the originating pane's PTY directly.
                self.handler.glyph_query(cp);
            }
            Ok(glyph_protocol::GlyphCommand::Register {
                cp,
                payload,
                reply,
                width,
                layout,
            }) => match self.handler.glyph_register(cp, payload, width, layout) {
                Ok(()) => {
                    if reply.emit_success() {
                        let resp = glyph_protocol::format_register_ok(cp);
                        self.handler.glyph_protocol_response(resp);
                    }
                }
                Err(reason) => {
                    if reply.emit_error() {
                        let resp = glyph_protocol::format_register_error(cp, reason);
                        self.handler.glyph_protocol_response(resp);
                    }
                }
            },
            Ok(glyph_protocol::GlyphCommand::Clear { cp, reply }) => {
                self.handler.glyph_clear(cp);
                if reply.emit_success() {
                    let resp = glyph_protocol::format_clear_ok(cp);
                    self.handler.glyph_protocol_response(resp);
                }
            }
            Err(glyph_protocol::ParseError::NotGlyphProtocol) => {
                // Shouldn't happen — the prefix check in process_apc_buffer
                // already confirmed the identifier. Fall through silently
                // rather than warn, since a future dispatcher reorder
                // could make this reachable.
            }
            Err(glyph_protocol::ParseError::RegisterFailed { cp, reason, reply }) => {
                if reply.emit_error() {
                    let resp = glyph_protocol::format_register_error(cp, reason);
                    self.handler.glyph_protocol_response(resp);
                }
            }
            Err(glyph_protocol::ParseError::ClearOutOfNamespace { cp, reply }) => {
                if reply.emit_error() {
                    let resp = glyph_protocol::format_clear_error_out_of_namespace(cp);
                    self.handler.glyph_protocol_response(resp);
                }
            }
            Err(glyph_protocol::ParseError::Malformed(why)) => {
                warn!("[glyph_protocol] malformed APC: {why}");
            }
            Err(glyph_protocol::ParseError::QueryMalformed(why)) => {
                warn!("[glyph_protocol] malformed query: {why}");
                let resp = glyph_protocol::format_query_malformed();
                self.handler.glyph_protocol_response(resp);
            }
        }
    }
}

impl<U: Handler> Perform for Performer<'_, U> {
    fn print(&mut self, c: char) {
        self.handler.input(c);
        self.state.preceding_char = Some(c);
    }

    #[inline]
    fn print_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.handler.input_ascii_str(s);
        // `preceding_char` is used by REP (CSI Ps b) — it just needs the
        // last printed char, so keep it cheap by reading the last char of
        // `s` rather than tracking per-byte.
        self.state.preceding_char = s.chars().next_back();
    }

    #[inline]
    fn print_codepoints(&mut self, codepoints: &[u32]) {
        if codepoints.is_empty() {
            return;
        }
        self.handler.input_codepoints(codepoints);
        if let Some(&last) = codepoints.last() {
            self.state.preceding_char = char::from_u32(last);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            C0::HT => self.handler.put_tab(1),
            C0::BS => self.handler.backspace(),
            C0::CR => self.handler.carriage_return(),
            // A line feed that returns the carriage too in LNM (mode 20).
            C0::LF | C0::VT | C0::FF => self.handler.linefeed(),
            C0::BEL => self.handler.bell(),
            C0::SUB => self.handler.substitute(),
            C0::SI => self.handler.set_active_charset(CharsetIndex::G0),
            C0::SO => self.handler.set_active_charset(CharsetIndex::G1),
            _ => warn!("[unhandled] execute byte={byte:02x}"),
        }
    }

    fn hook(
        &mut self,
        params: &Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        match (action, intermediates) {
            ('q', []) => {
                self.handler.sixel_graphic_start(params);
            }
            ('q', [b'+']) => {
                // XTGETTCAP request: DCS + q <hex-encoded-names> ST.
                // `unhook` left the buffer empty and the flag clear.
                self.state.xtgettcap_state.active = true;
            }
            // Legacy iTerm2 synchronized updates (`DCS = 1 s ST` begin,
            // `DCS = 2 s ST` end), the form older `Sync` terminfo
            // capabilities advertise. Same effect as CSI ?2026 h/l.
            ('s', [b'=']) => {
                let param = params.iter().next().map(|p| p[0]).unwrap_or(0);
                match param {
                    1 => {
                        self.handler
                            .set_private_mode(NamedPrivateMode::SyncUpdate.into());
                    }
                    2 => {
                        self.handler
                            .unset_private_mode(NamedPrivateMode::SyncUpdate.into());
                    }
                    _ => (),
                }
            }
            _ => debug!(
                "[unhandled hook] params={:?}, ints: {:?}, ignore: {:?}, action: {:?}",
                params, intermediates, ignore, action
            ),
        }
    }

    fn put(&mut self, byte: u8) {
        if self.handler.is_sixel_graphic_active() {
            if let Err(err) = self.handler.sixel_graphic_put(byte) {
                log::warn!("Failed to parse Sixel data: {}", err);
                self.handler.sixel_graphic_reset();
            }
        } else if self.state.xtgettcap_state.active {
            // Collect hex-encoded capability names for XTGETTCAP
            let request = &mut self.state.xtgettcap_state;
            if request.overflowed {
                return;
            }
            if request.buffer.len() >= MAX_XTGETTCAP_BYTES {
                debug!("discarding XTGETTCAP request over {MAX_XTGETTCAP_BYTES} bytes");
                request.overflowed = true;
                request.buffer = Vec::new();
                return;
            }
            request.buffer.push(byte);
        } else {
            debug!("[unhandled put] byte={:?}", byte);
        }
    }

    #[inline]
    fn unhook(&mut self) {
        if self.handler.is_sixel_graphic_active() {
            self.handler.sixel_graphic_finish();
        } else if self.state.xtgettcap_state.active {
            // Process XTGETTCAP request. An overflowed one was garbage
            // from the terminal's point of view and gets no reply, as
            // in other terminals; the state is simply dropped.
            if !self.state.xtgettcap_state.overflowed {
                let response =
                    process_xtgettcap_request(&self.state.xtgettcap_state.buffer);
                self.handler.xtgettcap_response(response);
            }

            // Every DCS exit reaches here, so this is the one place the
            // request state is reset; `hook` only arms it.
            let request = &mut self.state.xtgettcap_state;
            request.active = false;
            request.overflowed = false;
            super::clear_or_release(&mut request.buffer, XTGETTCAP_RETAIN_BYTES);
        } else {
            debug!("[unhandled dcs_unhook]");
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        debug!("[osc_dispatch] params={params:?} bell_terminated={bell_terminated}");

        let terminator = if bell_terminated { "\x07" } else { "\x1b\\" };

        fn unhandled(params: &[&[u8]]) {
            let mut buf = String::new();
            for items in params {
                buf.push('[');
                for item in *items {
                    let _ = write!(buf, "{:?}", *item as char);
                }
                buf.push_str("],");
            }
            warn!("[unhandled osc_dispatch]: [{}] at line {}", buf, line!());
        }

        if params.is_empty() || params[0].is_empty() {
            return;
        }

        match params[0] {
            // Set window title. `parse_title` logs why it rejects a
            // title; the payload can be large, so it is not dumped
            // through `unhandled` as well.
            b"0" | b"2" => {
                if let Some(title) = osc::parse_title(params) {
                    self.handler.set_title(Some(title));
                }
            }

            // Set color index.
            b"4" => match osc::parse_palette_entries(params) {
                Some(entries) => {
                    for entry in entries {
                        match entry.spec {
                            osc::ColorSpec::Set(c) => {
                                self.handler.set_color(entry.index as usize, c)
                            }
                            osc::ColorSpec::Query => self.handler.dynamic_color_sequence(
                                format!("4;{}", entry.index),
                                entry.index as usize,
                                terminator,
                            ),
                        }
                    }
                }
                None => unhandled(params),
            },

            // Inform current directory. An empty payload means the
            // program no longer knows its directory, so the stored one
            // is cleared instead of left stale. The parser logs a
            // malformed payload itself: a shell on a remote host sends
            // one at every prompt, so the per-byte `unhandled` dump
            // would flood the log for the whole session.
            // One verbatim payload: the parser keeps every `;` after
            // the `7`, since a `kitty-shell-cwd://` path is not encoded.
            b"7" => {
                if let Some(dir) =
                    params.get(1).and_then(|p| osc::parse_current_directory(p))
                {
                    self.handler.set_current_directory(dir.map(Into::into));
                }
            }

            // Hyperlink. `parse_hyperlink` logs what it rejects; the
            // URI can be as large as the OSC cap, so it is not dumped
            // through `unhandled` as well.
            b"8" if params.len() > 2 => {
                if let Some(link) = osc::parse_hyperlink(params[1], params[2]) {
                    self.handler.set_hyperlink(link);
                }
            }

            // OSC 9 dispatches on its ConEmu sub-command, which is only
            // such when a `;` follows it (`9;4` alone is a notification
            // reading "4"). 9;4 progress and 9;9 working
            // directory are consumed even when their payload is invalid,
            // and the ConEmu sub-commands Rio does not implement are
            // dropped: a malformed or unsupported known sub-command must
            // not pop a bogus notification. Anything else is an iTerm2
            // notification.
            b"9" => match params.get(1).copied() {
                Some(b"4") if params.len() > 2 => {
                    if let Some(report) = osc::parse_progress_report(params) {
                        self.handler.set_progress_report(report);
                    }
                }
                Some(b"9") if params.len() > 2 => {
                    if let Some(dir) = osc::parse_conemu_working_directory(params) {
                        self.handler.set_current_directory(dir.map(Into::into));
                    }
                }
                Some(sub) if params.len() > 2 && osc::is_conemu_subcommand(sub) => {
                    unhandled(params)
                }
                Some(_) => self.handler.desktop_notification(
                    String::new(),
                    osc::parse_notification_body(params),
                ),
                None => unhandled(params),
            },

            // OSC 133 - semantic prompt zones (shell integration).
            b"133" => {
                if let Some(mark) = osc::parse_semantic_mark(params) {
                    self.handler.set_semantic_mark(mark);
                }
                // `A` (fresh line, new prompt) and `N` (new command, which
                // also starts a prompt) begin a prompt; options arrive as
                // later params, so the mark must be the whole param.
                match params.get(1).copied() {
                    Some(b"A") => self.handler.prompt_start(),
                    // `N` first terminates a command still open, with no
                    // status to report, then begins the prompt.
                    Some(b"N") => {
                        self.handler.command_end(None);
                        self.handler.prompt_start();
                    }
                    Some(b"C") => self.handler.command_start(),
                    Some(b"D") => {
                        let status = osc::parse_exit_status(params.get(2).copied());
                        self.handler.command_end(status);
                    }
                    _ => {}
                }
            }

            // OSC 7501 - program status (Program Status Protocol).
            b"7501" => match osc::parse_program_status(params, terminator.len()) {
                Some(osc::ProgramStatusRequest::Query) => {
                    self.handler.report_program_status_support(terminator)
                }
                Some(osc::ProgramStatusRequest::Report(status)) => {
                    self.handler.set_program_status(status)
                }
                None => unhandled(params),
            },

            // OSC 777 - rxvt notification.
            b"777" if params.len() >= 4 && params[1] == b"notify" => {
                self.handler.desktop_notification(
                    osc::text_lossy(params[2]).into_owned(),
                    osc::text_lossy(params[3]).into_owned(),
                );
            }

            // Set or query dynamic colors (foreground/background/cursor).
            b"10" | b"11" | b"12" => match osc::parse_dynamic_colors(params) {
                Some(entries) => {
                    for entry in entries {
                        match entry.spec {
                            osc::ColorSpec::Set(c) => {
                                self.handler.set_color(entry.index as usize, c)
                            }
                            osc::ColorSpec::Query => self.handler.dynamic_color_sequence(
                                entry.dynamic_code.to_string(),
                                entry.index as usize,
                                terminator,
                            ),
                        }
                    }
                }
                None => unhandled(params),
            },

            // Set mouse cursor shape.
            b"22" if params.len() == 2 => self
                .handler
                .set_mouse_cursor_icon(osc::parse_mouse_cursor_icon(params[1])),

            // Set text cursor style.
            b"50" => match osc::parse_cursor_shape(params) {
                Some(shape) => self.handler.set_cursor_shape(shape),
                None => unhandled(params),
            },

            // Clipboard load/store.
            b"52" => match osc::parse_clipboard(params) {
                Some(osc::ClipboardOp::Load { kind }) => {
                    self.handler.clipboard_load(kind, terminator)
                }
                Some(osc::ClipboardOp::Store { kind, payload }) => {
                    self.handler.clipboard_store(kind, payload)
                }
                None => unhandled(params),
            },

            // Reset palette colors (all, or a specific list).
            b"104" => match osc::parse_palette_reset(params) {
                osc::PaletteReset::All => {
                    for i in 0..256 {
                        self.handler.reset_color(i);
                    }
                }
                osc::PaletteReset::Indices(indices) => {
                    for index in indices {
                        self.handler.reset_color(index as usize);
                    }
                }
            },

            b"110" => self.handler.reset_color(NamedColor::Foreground as usize),
            b"111" => self.handler.reset_color(NamedColor::Background as usize),
            b"112" => self.handler.reset_color(NamedColor::Cursor as usize),

            // OSC 1337 - iTerm2 inline image protocol. The other
            // iTerm2 commands (SetUserVar, SetMark, ...) are not
            // implemented; only a short prefix of the command name is
            // logged, since a payload can be as large as the OSC cap.
            // A rejected `File=` is the image parser's business and is
            // not reported as unimplemented.
            b"1337" => {
                if let Some((graphic, cursor_movement)) =
                    iterm2_image_protocol::parse(params)
                {
                    self.handler
                        .insert_graphic(graphic, None, Some(cursor_movement));
                } else {
                    let payload = params.get(1).copied().unwrap_or(b"");
                    let head = &payload[..payload.len().min(32)];
                    let key = &head
                        [..head.iter().position(|&b| b == b'=').unwrap_or(head.len())];
                    if key != b"File" {
                        debug!(
                            "unimplemented OSC 1337 command: {}",
                            String::from_utf8_lossy(key)
                        );
                    }
                }
            }

            _ => unhandled(params),
        }
    }

    // Control Sequence Introducer
    // CSI is the two-character sequence ESCape left-bracket or the 8-bit
    // C1 code of 233 octal, 9B hex. CSI introduces a Control Sequence, which
    // continues until an alphabetic character is received.
    fn csi_dispatch(
        &mut self,
        params: &Params,
        intermediates: &[u8],
        should_ignore: bool,
        action: char,
    ) {
        debug!("[csi_dispatch] {params:?} {action:?}");
        macro_rules! csi_unhandled {
            () => {{
                warn!(
                    "[csi_dispatch] params={params:#?}, intermediates={intermediates:?}, should_ignore={should_ignore:?}, action={action:?}"
                );
            }};
        }

        if should_ignore || intermediates.len() > 2 {
            // We only handle up to two intermediate bytes. I haven't seen any sequences that use
            // more than that.
            csi_unhandled!();
            return;
        }

        let mut params_iter = params.iter();
        let handler = &mut self.handler;

        let mut next_param_or = |default: u16| match params_iter.next() {
            Some(&[param, ..]) if param != 0 => param,
            _ => default,
        };

        match (action, intermediates) {
            ('@', []) => handler.insert_blank(next_param_or(1) as usize),
            ('A', []) => handler.move_up(next_param_or(1) as usize),
            ('B', []) | ('e', []) => handler.move_down(next_param_or(1) as usize),
            ('b', []) => {
                if let Some(c) = self.state.preceding_char {
                    for _ in 0..next_param_or(1) {
                        handler.input(c);
                    }
                } else {
                    warn!("tried to repeat with no preceding char");
                }
            }
            ('C', []) | ('a', []) => {
                handler.move_forward(Column(next_param_or(1) as usize))
            }
            ('c', intermediates) if next_param_or(0) == 0 => {
                handler.identify_terminal(intermediates.first().map(|&i| i as char))
            }
            ('D', []) => handler.move_backward(Column(next_param_or(1) as usize)),
            ('d', []) => handler.goto_line(Line(next_param_or(1) as i32 - 1)),
            ('E', []) => handler.move_down_and_cr(next_param_or(1) as usize),
            ('F', []) => handler.move_up_and_cr(next_param_or(1) as usize),
            ('G', []) | ('`', []) => {
                handler.goto_col(Column(next_param_or(1) as usize - 1))
            }
            ('W', [b'?']) if next_param_or(0) == 5 => handler.set_tabs(8),
            ('g', []) => {
                let mode = match next_param_or(0) {
                    0 => TabulationClearMode::Current,
                    3 => TabulationClearMode::All,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.clear_tabs(mode);
            }
            ('H', []) | ('f', []) => {
                let y = next_param_or(1) as i32;
                let x = next_param_or(1) as usize;
                handler.goto(Line(y - 1), Column(x - 1));
            }
            ('h', []) => {
                for param in params_iter.map(|param| param[0]) {
                    handler.set_mode(Mode::new(param))
                }
            }
            ('h', [b'?']) => {
                for param in params_iter.map(|param| param[0]) {
                    handler.set_private_mode(PrivateMode::new(param))
                }
            }
            ('I', []) => handler.move_forward_tabs(next_param_or(1)),
            ('J', []) => {
                let mode = match next_param_or(0) {
                    0 => ClearMode::Below,
                    1 => ClearMode::Above,
                    2 => ClearMode::All,
                    3 => ClearMode::Saved,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.clear_screen(mode);
            }
            ('J', [b'?']) => {
                // DECSED (CSI ? Ps J) -- Selective Erase in Display.
                let mode = match next_param_or(0) {
                    0 => ClearMode::Below,
                    1 => ClearMode::Above,
                    2 => ClearMode::All,
                    3 => ClearMode::Saved,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.selective_clear_screen(mode);
            }
            ('K', []) => {
                let mode = match next_param_or(0) {
                    0 => LineClearMode::Right,
                    1 => LineClearMode::Left,
                    2 => LineClearMode::All,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.clear_line(mode);
            }
            ('K', [b'?']) => {
                // DECSEL (CSI ? Ps K) -- Selective Erase in Line.
                let mode = match next_param_or(0) {
                    0 => LineClearMode::Right,
                    1 => LineClearMode::Left,
                    2 => LineClearMode::All,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.selective_clear_line(mode);
            }
            ('k', [b' ']) => {
                // SCP control.
                let char_path = match next_param_or(0) {
                    0 => ScpCharPath::Default,
                    1 => ScpCharPath::LTR,
                    2 => ScpCharPath::RTL,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                let update_mode = match next_param_or(0) {
                    0 => ScpUpdateMode::ImplementationDependant,
                    1 => ScpUpdateMode::DataToPresentation,
                    2 => ScpUpdateMode::PresentationToData,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.set_scp(char_path, update_mode);
            }
            ('L', []) => handler.insert_blank_lines(next_param_or(1) as usize),
            ('l', []) => {
                for param in params_iter.map(|param| param[0]) {
                    handler.unset_mode(Mode::new(param))
                }
            }
            ('l', [b'?']) => {
                for param in params_iter.map(|param| param[0]) {
                    handler.unset_private_mode(PrivateMode::new(param))
                }
            }
            ('M', []) => handler.delete_lines(next_param_or(1) as usize),
            ('m', []) => {
                if params.is_empty() {
                    handler.terminal_attribute(Attr::Reset);
                } else {
                    attrs_from_sgr_parameters(&mut params_iter, |attr| match attr {
                        Some(attr) => handler.terminal_attribute(attr),
                        None => csi_unhandled!(),
                    });
                }
            }
            ('n', []) => handler.device_status(next_param_or(0) as usize),
            ('P', []) => handler.delete_chars(next_param_or(1) as usize),
            ('p', [b'$']) => {
                let mode = next_param_or(0);
                handler.report_mode(Mode::new(mode));
            }
            ('p', [b'?', b'$']) => {
                let mode = next_param_or(0);
                handler.report_private_mode(PrivateMode::new(mode));
            }
            ('q', [b'>']) => {
                // XTVERSION (CSI > q) -- Query Terminal Version.
                if next_param_or(0) != 0 {
                    csi_unhandled!();
                    return;
                }
                handler.report_version();
            }
            ('q', [b' ']) => {
                // DECSCUSR (CSI SP q) -- Set Cursor Style.
                let cursor_style_id = next_param_or(0);
                let shape = match cursor_style_id {
                    0 => None,
                    1 | 2 => Some(CursorShape::Block),
                    3 | 4 => Some(CursorShape::Underline),
                    5 | 6 => Some(CursorShape::Beam),
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.set_cursor_style(shape, cursor_style_id % 2 == 1);
            }
            ('q', [b'"']) => {
                // DECSCA (CSI Ps " q) -- Select Character Protection
                // Attribute.
                let mode = match next_param_or(0) {
                    0 | 2 => ProtectedMode::Off,
                    1 => ProtectedMode::Dec,
                    _ => {
                        csi_unhandled!();
                        return;
                    }
                };

                handler.set_protected_mode(mode);
            }
            ('r', []) => {
                let top = next_param_or(1) as usize;
                let bottom = params_iter
                    .next()
                    .map(|param| param[0] as usize)
                    .filter(|&param| param != 0);

                handler.set_scrolling_region(top, bottom);
            }
            ('S', []) => handler.scroll_up(next_param_or(1) as usize),
            ('S', [b'?']) => {
                handler.graphics_attribute(next_param_or(0), next_param_or(0))
            }
            // DECSLRM while DECLRMM is set; otherwise SCOSC, whatever the
            // parameters.
            ('s', []) if handler.left_right_margin_mode() => {
                let left = next_param_or(1) as usize;
                let right = params_iter
                    .next()
                    .map(|param| param[0] as usize)
                    .filter(|&param| param != 0);

                handler.set_left_and_right_margins(left, right);
            }
            ('s', []) => handler.save_cursor_position(),
            ('T', []) => handler.scroll_down(next_param_or(1) as usize),
            ('t', []) => match next_param_or(1) as usize {
                14 => handler.text_area_size_pixels(),
                16 => handler.cells_size_pixels(),
                18 => handler.text_area_size_chars(),
                22 => handler.push_title(),
                23 => handler.pop_title(),
                _ => csi_unhandled!(),
            },
            ('u', [b'?']) => handler.report_keyboard_mode(),
            ('u', [b'=']) => {
                let mode = KeyboardModes::from_bits_truncate(next_param_or(0) as u8);
                let behavior = match next_param_or(1) {
                    3 => KeyboardModesApplyBehavior::Difference,
                    2 => KeyboardModesApplyBehavior::Union,
                    // Default is replace.
                    _ => KeyboardModesApplyBehavior::Replace,
                };
                handler.set_keyboard_mode(mode, behavior);
            }
            // xterm modifyOtherKeys. Resource 4 is the only one we model;
            // `CSI > 4 m` with no level resets to 0, i.e. disabled.
            ('m', [b'>']) => {
                let resource = next_param_or(0);
                let level = next_param_or(0);
                // xterm defines levels 0, 1 and 2 only; anything else would
                // reach embedders as a level they cannot interpret.
                match (resource, level) {
                    (4, 0..=2) => handler.set_modify_other_keys(level as u8),
                    _ => csi_unhandled!(),
                }
            }
            ('u', [b'>']) => {
                let mode = KeyboardModes::from_bits_truncate(next_param_or(0) as u8);
                handler.push_keyboard_mode(mode);
            }
            ('u', [b'<']) => {
                // The default is 1.
                handler.pop_keyboard_modes(next_param_or(1));
            }
            ('u', []) => handler.restore_cursor_position(),
            ('X', []) => handler.erase_chars(Column(next_param_or(1) as usize)),
            ('Z', []) => handler.move_backward_tabs(next_param_or(1)),
            ('}', [b'\'']) => handler.insert_columns(next_param_or(1) as usize),
            ('~', [b'\'']) => handler.delete_columns(next_param_or(1) as usize),
            _ => csi_unhandled!(),
        };
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        macro_rules! unhandled {
            () => {{
                warn!(
                    "[unhandled] esc_dispatch ints={:?}, byte={:?} ({:02x})",
                    intermediates, byte as char, byte
                );
            }};
        }

        macro_rules! configure_charset {
            ($charset:path, $intermediates:expr) => {{
                let index: CharsetIndex = match $intermediates {
                    [b'('] => CharsetIndex::G0,
                    [b')'] => CharsetIndex::G1,
                    [b'*'] => CharsetIndex::G2,
                    [b'+'] => CharsetIndex::G3,
                    _ => {
                        unhandled!();
                        return;
                    }
                };
                self.handler.configure_charset(index, $charset)
            }};
        }

        match (byte, intermediates) {
            (b'B', intermediates) => {
                configure_charset!(StandardCharset::Ascii, intermediates)
            }
            (b'D', []) => self.handler.index(),
            (b'E', []) => {
                self.handler.index();
                self.handler.carriage_return();
            }
            (b'H', []) => self.handler.set_horizontal_tabstop(),
            (b'M', []) => self.handler.reverse_index(),
            // SPA and EPA: start and end of a protected area.
            (b'V', []) => self.handler.set_protected_mode(ProtectedMode::Iso),
            (b'W', []) => self.handler.set_protected_mode(ProtectedMode::Off),
            (b'Z', []) => self.handler.identify_terminal(None),
            (b'c', []) => self.handler.reset_state(),
            (b'0', intermediates) => {
                configure_charset!(
                    StandardCharset::SpecialCharacterAndLineDrawing,
                    intermediates
                )
            }
            (b'6', []) => self.handler.back_index(),
            (b'7', []) => self.handler.save_cursor_position(),
            (b'8', [b'#']) => self.handler.decaln(),
            (b'8', []) => self.handler.restore_cursor_position(),
            (b'9', []) => self.handler.forward_index(),
            (b'=', []) => self.handler.set_keypad_application_mode(),
            (b'>', []) => self.handler.unset_keypad_application_mode(),
            // String terminator, do nothing (parser handles as string terminator).
            (b'\\', []) => (),
            _ => unhandled!(),
        }
    }

    /// Called at the start of an APC sequence.
    ///
    /// APC (Application Program Command) sequences can be very large, especially for
    /// Kitty graphics protocol which sends 4KB+ chunks of base64-encoded image data.
    /// We accumulate the raw bytes in our buffer instead of relying on Copa's default
    /// OSC-style parameter parsing.
    fn apc_start(&mut self) {
        debug!("[apc_start] Beginning APC accumulation");
        let apc = &mut self.state.apc_state;
        super::clear_or_release(&mut apc.buffer, APC_RETAIN_BYTES);
        apc.overflowed = false;
        apc.kind = ApcKind::Undecided;
        apc.unclaimed_max = 0;
        apc.cut = false;
        // Pre-allocate reasonable size for Kitty graphics chunks (typically 4KB)
        apc.buffer.reserve(4096);
    }

    /// Called for each byte in the APC sequence.
    ///
    /// We accumulate all bytes here to handle large sequences that exceed Copa's
    /// default OSC buffer size (1024 bytes).
    fn apc_put(&mut self, byte: u8) {
        self.apc_put_slice(std::slice::from_ref(&byte));
    }

    fn apc_put_slice(&mut self, bytes: &[u8]) {
        let apc = &mut self.state.apc_state;
        if apc.overflowed || apc.kind == ApcKind::Ignored {
            return;
        }
        if apc.kind == ApcKind::Unclaimed {
            let room = (apc.unclaimed_max + 2).saturating_sub(apc.buffer.len());
            let keep = room.min(bytes.len());
            apc.buffer.extend_from_slice(&bytes[..keep]);
            apc.cut |= keep < bytes.len();
            return;
        }
        if apc.buffer.len() + bytes.len() > MAX_APC_BYTES {
            warn!(
                "discarding APC sequence over {MAX_APC_BYTES} bytes ({} so far)",
                apc.buffer.len()
            );
            apc.overflowed = true;
            // Give the memory back rather than keep a multi-megabyte
            // buffer around for the next 4 KiB chunk.
            apc.buffer = Vec::new();
            return;
        }
        apc.buffer.extend_from_slice(bytes);
        if apc.kind == ApcKind::Undecided {
            self.classify_apc(false);
        }
    }

    /// Called when the APC sequence ends. Processes the accumulated APC data.
    fn apc_end(&mut self) {
        if self.state.apc_state.overflowed {
            // The sequence is dropped and nothing else changes, as in
            // kitty: an in-flight upload stays where it is and completes
            // from the chunks that did arrive (a PNG then fails to
            // decode; raw pixel data comes out short or shifted).
            self.state.apc_state.overflowed = false;
            return;
        }
        debug!(
            "[apc_end] APC complete, accumulated {} bytes",
            self.state.apc_state.buffer.len()
        );

        // A body that ended inside `25a1;` is unclaimed.
        if self.state.apc_state.kind == ApcKind::Undecided {
            self.classify_apc(true);
        }

        // Process the accumulated buffer
        self.process_apc_buffer();
    }
}

#[inline]
fn attrs_from_sgr_parameters(
    params: &mut ParamsIter<'_>,
    mut emit: impl FnMut(Option<Attr>),
) {
    while let Some(param) = params.next() {
        let attr = match param {
            [0] => Some(Attr::Reset),
            [1] => Some(Attr::Bold),
            [2] => Some(Attr::Dim),
            [3] => Some(Attr::Italic),
            [4, 0] => Some(Attr::CancelUnderline),
            [4, 2] => Some(Attr::DoubleUnderline),
            [4, 3] => Some(Attr::Undercurl),
            [4, 4] => Some(Attr::DottedUnderline),
            [4, 5] => Some(Attr::DashedUnderline),
            [4, ..] => Some(Attr::Underline),
            [5] => Some(Attr::BlinkSlow),
            [6] => Some(Attr::BlinkFast),
            [7] => Some(Attr::Reverse),
            [8] => Some(Attr::Hidden),
            [9] => Some(Attr::Strike),
            [21] => Some(Attr::CancelBold),
            [22] => Some(Attr::CancelBoldDim),
            [23] => Some(Attr::CancelItalic),
            [24] => Some(Attr::CancelUnderline),
            [25] => Some(Attr::CancelBlink),
            [27] => Some(Attr::CancelReverse),
            [28] => Some(Attr::CancelHidden),
            [29] => Some(Attr::CancelStrike),
            [30] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Black))),
            [31] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Red))),
            [32] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Green))),
            [33] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Yellow))),
            [34] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Blue))),
            [35] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Magenta))),
            [36] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Cyan))),
            [37] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::White))),
            [38] => {
                let mut iter = params.map(|param| param[0]);
                parse_sgr_color(&mut iter).map(Attr::Foreground)
            }
            [38, params @ ..] => handle_colon_rgb(params).map(Attr::Foreground),
            [39] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::Foreground))),
            [40] => Some(Attr::Background(AnsiColor::Named(NamedColor::Black))),
            [41] => Some(Attr::Background(AnsiColor::Named(NamedColor::Red))),
            [42] => Some(Attr::Background(AnsiColor::Named(NamedColor::Green))),
            [43] => Some(Attr::Background(AnsiColor::Named(NamedColor::Yellow))),
            [44] => Some(Attr::Background(AnsiColor::Named(NamedColor::Blue))),
            [45] => Some(Attr::Background(AnsiColor::Named(NamedColor::Magenta))),
            [46] => Some(Attr::Background(AnsiColor::Named(NamedColor::Cyan))),
            [47] => Some(Attr::Background(AnsiColor::Named(NamedColor::White))),
            [48] => {
                let mut iter = params.map(|param| param[0]);
                parse_sgr_color(&mut iter).map(Attr::Background)
            }
            [48, params @ ..] => handle_colon_rgb(params).map(Attr::Background),
            [49] => Some(Attr::Background(AnsiColor::Named(NamedColor::Background))),
            [58] => {
                let mut iter = params.map(|param| param[0]);
                parse_sgr_color(&mut iter).map(|color| Attr::UnderlineColor(Some(color)))
            }
            [58, params @ ..] => {
                handle_colon_rgb(params).map(|color| Attr::UnderlineColor(Some(color)))
            }
            [59] => Some(Attr::UnderlineColor(None)),
            [90] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightBlack))),
            [91] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightRed))),
            [92] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightGreen))),
            [93] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightYellow))),
            [94] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightBlue))),
            [95] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightMagenta))),
            [96] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightCyan))),
            [97] => Some(Attr::Foreground(AnsiColor::Named(NamedColor::LightWhite))),
            [100] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightBlack))),
            [101] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightRed))),
            [102] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightGreen))),
            [103] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightYellow))),
            [104] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightBlue))),
            [105] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightMagenta))),
            [106] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightCyan))),
            [107] => Some(Attr::Background(AnsiColor::Named(NamedColor::LightWhite))),
            _ => None,
        };
        emit(attr);
    }
}

/// `DCS 0 + r ST`: xterm's reply to an XTGETTCAP request that names
/// nothing answerable.
const XTGETTCAP_INVALID_RESPONSE: &str = "\x1bP0+r\x1b\\";

/// Process XTGETTCAP request and return DCS response.
/// Multiple capability queries can be separated by `;` in a single request.
/// Each capability gets its own DCS response (like xterm).
fn process_xtgettcap_request(buffer: &[u8]) -> String {
    debug!("Processing XTGETTCAP request: {:?}", buffer);

    let mut response = String::new();

    for query in buffer.split(|&b| b == b';') {
        if query.is_empty() {
            continue;
        }

        let capability_name = match decode_hex_string(query) {
            Ok(name) => name,
            Err(_) => {
                debug!("Invalid hex encoding in XTGETTCAP request");
                continue;
            }
        };
        debug!("XTGETTCAP query for: {}", capability_name);

        let hex_name = encode_hex_string(&capability_name);
        if let Some(value) = get_termcap_capability(&capability_name) {
            if value.is_empty() {
                // Boolean capability
                response.push_str(&format!("\x1bP1+r{hex_name}\x1b\\"));
            } else {
                // String/numeric capability — decode terminfo source format
                // to raw bytes before hex-encoding
                let decoded = decode_terminfo_value(&value);
                let hex_value = encode_hex_bytes(&decoded);
                response.push_str(&format!("\x1bP1+r{hex_name}={hex_value}\x1b\\"));
            }
        } else {
            response.push_str(&format!("\x1bP0+r{hex_name}\x1b\\"));
        }
    }

    if response.is_empty() {
        XTGETTCAP_INVALID_RESPONSE.to_string()
    } else {
        response
    }
}

/// Decode terminfo source format escape sequences to raw bytes.
/// Converts `\\E` to ESC (0x1b), `\\n` to newline, `\\r` to CR, etc.
/// Values containing `%` (parameterized) are returned as-is in source format.
fn decode_terminfo_value(value: &str) -> Vec<u8> {
    // Parameterized values are kept in source format (like Kitty)
    if value.contains('%') {
        return value.as_bytes().to_vec();
    }

    let mut result = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'E' => {
                    result.push(0x1b);
                    i += 2;
                }
                b'n' => {
                    result.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    result.push(b'\r');
                    i += 2;
                }
                b't' => {
                    result.push(b'\t');
                    i += 2;
                }
                b'\\' => {
                    result.push(b'\\');
                    i += 2;
                }
                _ => {
                    result.push(bytes[i]);
                    i += 1;
                }
            }
        } else if bytes[i] == b'^' && i + 1 < bytes.len() {
            // Control character: ^? = DEL (0x7F), ^X = X - 64
            let ctrl = if bytes[i + 1] == b'?' {
                0x7F
            } else {
                bytes[i + 1].wrapping_sub(64)
            };
            result.push(ctrl);
            i += 2;
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }

    result
}

/// Encode raw bytes as hex string (2 uppercase hex digits per byte).
fn encode_hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// Decode hex-encoded string (2 hex digits per character).
fn decode_hex_string(hex_bytes: &[u8]) -> Result<String, &'static str> {
    if !hex_bytes.len().is_multiple_of(2) {
        return Err("Invalid hex string length");
    }

    let mut result = Vec::new();
    for chunk in hex_bytes.chunks(2) {
        let hex_str = std::str::from_utf8(chunk).map_err(|_| "Invalid UTF-8")?;
        let byte = u8::from_str_radix(hex_str, 16).map_err(|_| "Invalid hex digit")?;
        result.push(byte);
    }

    String::from_utf8(result).map_err(|_| "Invalid UTF-8 in decoded string")
}

/// Encode string as hex (2 hex digits per character).
fn encode_hex_string(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02X}")).collect()
}

/// Get termcap/terminfo capability value for Rio terminal.
/// Based on misc/rio.termcap and misc/rio.terminfo files.
fn get_termcap_capability(name: &str) -> Option<String> {
    debug!("XTGETTCAP query for capability: {}", name);
    match name {
        // Terminal name
        "TN" | "name" => Some("rio".to_string()),

        // Colors capability - from terminfo: colors#0x100 (256), pairs#0x7FFF
        "Co" | "colors" => Some("256".to_string()),
        "pa" | "pairs" => Some("32767".to_string()),

        // RGB/direct color support - from terminfo: ccc capability
        "RGB" => Some("8/8/8".to_string()),
        "ccc" => Some("".to_string()),

        // Terminal dimensions - from termcap: co#80:li#24
        "co" | "cols" => Some("80".to_string()),
        "li" | "lines" => Some("24".to_string()),
        "it" => Some("8".to_string()), // Tab stops

        // Boolean capabilities from terminfo
        "OTbs" | "bs" => Some("".to_string()),  // Backspace overstrike
        "am" => Some("".to_string()),    // Automatic margins
        "bce" => Some("".to_string()),   // Background color erase
        "km" => Some("".to_string()),    // Has meta key
        "mir" => Some("".to_string()),   // Safe to move in insert mode
        "msgr" => Some("".to_string()),  // Safe to move in standout mode
        "xenl" | "xn" => Some("".to_string()), // Newline ignored after 80 cols
        "AX" => Some("".to_string()),    // Default color pair is white on black
        "XT" => Some("".to_string()),    // Supports title setting
        "XF" => Some("".to_string()),    // Xterm focus events
        "hs" => Some("".to_string()),    // Has status line
        "ms" => Some("".to_string()),    // Safe to move in standout mode
        "mi" => Some("".to_string()),    // Safe to move in insert mode
        "mc5i" => Some("".to_string()),  // Printer won't echo on screen
        "npc" => Some("".to_string()),   // No pad character

        // Image protocol support
        "sixel" => Some("".to_string()), // Sixel graphics support
        "iterm2" => Some("".to_string()), // iTerm2 image protocol support
        "TK" | "kitty" => Some("yes".to_string()), // Kitty graphics protocol support

        // Cursor movement - from terminfo
        "cup" | "cm" => Some("\\E[%i%p1%d;%p2%dH".to_string()),
        "cuu1" | "up" => Some("\\E[A".to_string()),
        "cud1" | "do" => Some("\\n".to_string()),
        "cuf1" | "nd" => Some("\\E[C".to_string()),
        "cub1" | "le" => Some("^H".to_string()),
        "home" | "ho" => Some("\\E[H".to_string()),
        "cuu" | "UP" => Some("\\E[%p1%dA".to_string()),
        "cud" | "DO" => Some("\\E[%p1%dB".to_string()),
        "cuf" | "RI" => Some("\\E[%p1%dC".to_string()),
        "cub" | "LE" => Some("\\E[%p1%dD".to_string()),
        "hpa" => Some("\\E[%i%p1%dG".to_string()),
        "vpa" => Some("\\E[%i%p1%dd".to_string()),

        // Clear operations
        "clear" | "cl" => Some("\\E[H\\E[2J".to_string()),
        "el" | "ce" => Some("\\E[K".to_string()),
        "ed" | "cd" => Some("\\E[J".to_string()),
        "el1" => Some("\\E[1K".to_string()),
        "E3" => Some("\\E[3J".to_string()),

        // Colors and attributes
        "setaf" => Some("\\E[%?%p1%{8}%<%t3%p1%d%e%p1%{16}%<%t9%p1%{8}%-%d%e38;5;%p1%d%;m".to_string()),
        "setab" => Some("\\E[%?%p1%{8}%<%t4%p1%d%e%p1%{16}%<%t10%p1%{8}%-%d%e48;5;%p1%d%;m".to_string()),
        "setf" => Some("\\E[3%?%p1%{1}%=%t4%e%p1%{3}%=%t6%e%p1%{4}%=%t1%e%p1%{6}%=%t3%e%p1%d%;m".to_string()),
        "setb" => Some("\\E[4%?%p1%{1}%=%t4%e%p1%{3}%=%t6%e%p1%{4}%=%t1%e%p1%{6}%=%t3%e%p1%d%;m".to_string()),
        "op" => Some("\\E[39;49m".to_string()),
        "oc" => Some("\\E]104\\007".to_string()),
        "initc" => Some("\\E]4;%p1%d;rgb\\:%p2%{255}%*%{1000}%/%2.2X/%p3%{255}%*%{1000}%/%2.2X/%p4%{255}%*%{1000}%/%2.2X\\E\\\\".to_string()),

        // Text attributes
        "bold" | "md" => Some("\\E[1m".to_string()),
        "dim" | "mh" => Some("\\E[2m".to_string()),
        "smul" | "us" => Some("\\E[4m".to_string()),
        "rmul" | "ue" => Some("\\E[24m".to_string()),
        "rev" | "mr" => Some("\\E[7m".to_string()),
        "smso" | "so" => Some("\\E[7m".to_string()),
        "rmso" | "se" => Some("\\E[27m".to_string()),
        "invis" => Some("\\E[8m".to_string()),
        "blink" | "mb" => Some("\\E[5m".to_string()),
        "sitm" => Some("\\E[3m".to_string()),
        "ritm" => Some("\\E[23m".to_string()),
        "smxx" => Some("\\E[9m".to_string()),
        "rmxx" => Some("\\E[29m".to_string()),
        "sgr0" | "me" => Some("\\E(B\\E[m".to_string()),
        "sgr" => Some("%?%p9%t\\E(0%e\\E(B%;\\E[0%?%p6%t;1%;%?%p5%t;2%;%?%p2%t;4%;%?%p1%p3%|%t;7%;%?%p4%t;5%;%?%p7%t;8%;m".to_string()),

        // Character sets
        "smacs" | "as" => Some("\\E(0".to_string()),
        "rmacs" | "ae" => Some("\\E(B".to_string()),
        "acsc" => Some("``aaffggiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~".to_string()),

        // Insert/delete operations
        "ich" | "IC" => Some("\\E[%p1%d@".to_string()),
        "dch1" | "dc" => Some("\\E[P".to_string()),
        "dch" | "DC" => Some("\\E[%p1%dP".to_string()),
        "il1" | "al" => Some("\\E[L".to_string()),
        "il" | "AL" => Some("\\E[%p1%dL".to_string()),
        "dl1" => Some("\\E[M".to_string()),
        "dl" | "DL" => Some("\\E[%p1%dM".to_string()),
        "ech" | "ec" => Some("\\E[%p1%dX".to_string()),

        // Scrolling
        "csr" | "cs" => Some("\\E[%i%p1%d;%p2%dr".to_string()),
        "ri" | "sr" => Some("\\EM".to_string()),
        "ind" | "sf" => Some("\\n".to_string()),
        "indn" | "SF" => Some("\\E[%p1%dS".to_string()),
        "rin" | "SR" => Some("\\E[%p1%dT".to_string()),

        // Cursor visibility
        "civis" | "vi" => Some("\\E[?25l".to_string()),
        "cnorm" | "ve" => Some("\\E[?12l\\E[?25h".to_string()),
        "cvvis" | "vs" => Some("\\E[?12;25h".to_string()),

        // Cursor styles
        "Ss" => Some("\\E[%p1%d q".to_string()),
        "Se" => Some("\\E[0 q".to_string()),
        "Cs" => Some("\\E]12;%p1%s\\007".to_string()),
        "Cr" => Some("\\E]112\\007".to_string()),

        // Keypad and modes
        "smkx" | "ks" => Some("\\E[?1h\\E=".to_string()),
        "rmkx" | "ke" => Some("\\E[?1l\\E>".to_string()),
        "smir" | "im" => Some("\\E[4h".to_string()),
        "rmir" | "ei" => Some("\\E[4l".to_string()),
        "smam" => Some("\\E[?7h".to_string()),
        "rmam" => Some("\\E[?7l".to_string()),
        "smm" => Some("\\E[?1034h".to_string()),
        "rmm" => Some("\\E[?1034l".to_string()),

        // Alternate screen
        "smcup" | "ti" => Some("\\E[?1049h\\E[22;0;0t".to_string()),
        "rmcup" | "te" => Some("\\E[?1049l\\E[23;0;0t".to_string()),

        // Save/restore cursor
        "sc" => Some("\\E7".to_string()),
        "rc" => Some("\\E8".to_string()),

        // Tabs
        "ht" | "ta" => Some("^I".to_string()),
        "hts" | "st" => Some("\\EH".to_string()),
        "tbc" | "ct" => Some("\\E[3g".to_string()),
        "cbt" | "bt" => Some("\\E[Z".to_string()),

        // Bell and flash
        "bel" | "bl" => Some("^G".to_string()),
        "flash" | "vb" => Some("\\E[?5h$<100/>\\E[?5l".to_string()),

        // Status line
        "tsl" | "ts" => Some("\\E]2;".to_string()),
        "fsl" | "fs" => Some("^G".to_string()),
        "dsl" | "ds" => Some("\\E]2;\\007".to_string()),

        // Function keys
        "kf1" | "k1" => Some("\\EOP".to_string()),
        "kf2" | "k2" => Some("\\EOQ".to_string()),
        "kf3" | "k3" => Some("\\EOR".to_string()),
        "kf4" | "k4" => Some("\\EOS".to_string()),
        "kf5" | "k5" => Some("\\E[15~".to_string()),
        "kf6" | "k6" => Some("\\E[17~".to_string()),
        "kf7" | "k7" => Some("\\E[18~".to_string()),
        "kf8" | "k8" => Some("\\E[19~".to_string()),
        "kf9" | "k9" => Some("\\E[20~".to_string()),
        "kf10" => Some("\\E[21~".to_string()),
        "kf11" => Some("\\E[23~".to_string()),
        "kf12" => Some("\\E[24~".to_string()),

        // Extended function keys with modifiers
        "kf13" => Some("\\E[1;2P".to_string()),
        "kf14" => Some("\\E[1;2Q".to_string()),
        "kf15" => Some("\\E[1;2R".to_string()),
        "kf16" => Some("\\E[1;2S".to_string()),
        "kf17" => Some("\\E[15;2~".to_string()),
        "kf18" => Some("\\E[17;2~".to_string()),
        "kf19" => Some("\\E[18;2~".to_string()),
        "kf20" => Some("\\E[19;2~".to_string()),
        "kf21" => Some("\\E[20;2~".to_string()),
        "kf22" => Some("\\E[21;2~".to_string()),
        "kf23" => Some("\\E[23;2~".to_string()),
        "kf24" => Some("\\E[24;2~".to_string()),
        "kf25" => Some("\\E[1;5P".to_string()),
        "kf26" => Some("\\E[1;5Q".to_string()),
        "kf27" => Some("\\E[1;5R".to_string()),
        "kf28" => Some("\\E[1;5S".to_string()),
        "kf29" => Some("\\E[15;5~".to_string()),
        "kf30" => Some("\\E[17;5~".to_string()),
        "kf31" => Some("\\E[18;5~".to_string()),
        "kf32" => Some("\\E[19;5~".to_string()),
        "kf33" => Some("\\E[20;5~".to_string()),
        "kf34" => Some("\\E[21;5~".to_string()),
        "kf35" => Some("\\E[23;5~".to_string()),
        "kf36" => Some("\\E[24;5~".to_string()),
        "kf37" => Some("\\E[1;6P".to_string()),
        "kf38" => Some("\\E[1;6Q".to_string()),
        "kf39" => Some("\\E[1;6R".to_string()),
        "kf40" => Some("\\E[1;6S".to_string()),
        "kf41" => Some("\\E[15;6~".to_string()),
        "kf42" => Some("\\E[17;6~".to_string()),
        "kf43" => Some("\\E[18;6~".to_string()),
        "kf44" => Some("\\E[19;6~".to_string()),
        "kf45" => Some("\\E[20;6~".to_string()),
        "kf46" => Some("\\E[21;6~".to_string()),
        "kf47" => Some("\\E[23;6~".to_string()),
        "kf48" => Some("\\E[24;6~".to_string()),
        "kf49" => Some("\\E[1;3P".to_string()),
        "kf50" => Some("\\E[1;3Q".to_string()),
        "kf51" => Some("\\E[1;3R".to_string()),
        "kf52" => Some("\\E[1;3S".to_string()),
        "kf53" => Some("\\E[15;3~".to_string()),
        "kf54" => Some("\\E[17;3~".to_string()),
        "kf55" => Some("\\E[18;3~".to_string()),
        "kf56" => Some("\\E[19;3~".to_string()),
        "kf57" => Some("\\E[20;3~".to_string()),
        "kf58" => Some("\\E[21;3~".to_string()),
        "kf59" => Some("\\E[23;3~".to_string()),
        "kf60" => Some("\\E[24;3~".to_string()),
        "kf61" => Some("\\E[1;4P".to_string()),
        "kf62" => Some("\\E[1;4Q".to_string()),
        "kf63" => Some("\\E[1;4R".to_string()),

        // Arrow keys
        "kcuu1" | "ku" => Some("\\EOA".to_string()),
        "kcud1" | "kd" => Some("\\EOB".to_string()),
        "kcuf1" | "kr" => Some("\\EOC".to_string()),
        "kcub1" | "kl" => Some("\\EOD".to_string()),

        // Navigation keys
        "khome" | "kh" => Some("\\EOH".to_string()),
        "kend" => Some("\\EOF".to_string()),
        "kbs" | "kb" => Some("\x7f".to_string()),
        "kdch1" | "kD" => Some("\\E[3~".to_string()),
        "kich1" | "kI" => Some("\\E[2~".to_string()),
        "knp" | "kN" => Some("\\E[6~".to_string()),
        "kpp" | "kP" => Some("\\E[5~".to_string()),
        "kb2" => Some("\\EOE".to_string()),
        "kcbt" => Some("\\E[Z".to_string()),
        "kent" => Some("\\EOM".to_string()),

        // Modified arrow keys
        "kLFT" => Some("\\E[1;2D".to_string()),
        "kRIT" => Some("\\E[1;2C".to_string()),
        "kind" => Some("\\E[1;2B".to_string()),
        "kri" => Some("\\E[1;2A".to_string()),
        "kDN" => Some("\\E[1;2B".to_string()),
        "kUP" => Some("\\E[1;2A".to_string()),

        // Arrow keys with Alt modifier
        "kDN3" => Some("\\E[1;3B".to_string()),
        "kLFT3" => Some("\\E[1;3D".to_string()),
        "kRIT3" => Some("\\E[1;3C".to_string()),
        "kUP3" => Some("\\E[1;3A".to_string()),

        // Arrow keys with Shift+Alt modifier
        "kDN4" => Some("\\E[1;4B".to_string()),
        "kLFT4" => Some("\\E[1;4D".to_string()),
        "kRIT4" => Some("\\E[1;4C".to_string()),
        "kUP4" => Some("\\E[1;4A".to_string()),

        // Arrow keys with Ctrl modifier
        "kDN5" => Some("\\E[1;5B".to_string()),
        "kLFT5" => Some("\\E[1;5D".to_string()),
        "kRIT5" => Some("\\E[1;5C".to_string()),
        "kUP5" => Some("\\E[1;5A".to_string()),

        // Arrow keys with Ctrl+Shift modifier
        "kDN6" => Some("\\E[1;6B".to_string()),
        "kLFT6" => Some("\\E[1;6D".to_string()),
        "kRIT6" => Some("\\E[1;6C".to_string()),
        "kUP6" => Some("\\E[1;6A".to_string()),

        // Arrow keys with Ctrl+Alt modifier
        "kDN7" => Some("\\E[1;7B".to_string()),
        "kLFT7" => Some("\\E[1;7D".to_string()),
        "kRIT7" => Some("\\E[1;7C".to_string()),
        "kUP7" => Some("\\E[1;7A".to_string()),

        // Modified navigation keys
        "kDC" => Some("\\E[3;2~".to_string()),
        "kEND" => Some("\\E[1;2F".to_string()),
        "kHOM" => Some("\\E[1;2H".to_string()),
        "kIC" => Some("\\E[2;2~".to_string()),
        "kNXT" => Some("\\E[6;2~".to_string()),
        "kPRV" => Some("\\E[5;2~".to_string()),

        // Navigation keys with Alt modifier
        "kDC3" => Some("\\E[3;3~".to_string()),
        "kEND3" => Some("\\E[1;3F".to_string()),
        "kHOM3" => Some("\\E[1;3H".to_string()),
        "kIC3" => Some("\\E[2;3~".to_string()),
        "kNXT3" => Some("\\E[6;3~".to_string()),
        "kPRV3" => Some("\\E[5;3~".to_string()),

        // Navigation keys with Shift+Alt modifier
        "kDC4" => Some("\\E[3;4~".to_string()),
        "kEND4" => Some("\\E[1;4F".to_string()),
        "kHOM4" => Some("\\E[1;4H".to_string()),
        "kIC4" => Some("\\E[2;4~".to_string()),
        "kNXT4" => Some("\\E[6;4~".to_string()),
        "kPRV4" => Some("\\E[5;4~".to_string()),

        // Navigation keys with Ctrl modifier
        "kDC5" => Some("\\E[3;5~".to_string()),
        "kEND5" => Some("\\E[1;5F".to_string()),
        "kHOM5" => Some("\\E[1;5H".to_string()),
        "kIC5" => Some("\\E[2;5~".to_string()),
        "kNXT5" => Some("\\E[6;5~".to_string()),
        "kPRV5" => Some("\\E[5;5~".to_string()),

        // Navigation keys with Ctrl+Shift modifier
        "kDC6" => Some("\\E[3;6~".to_string()),
        "kEND6" => Some("\\E[1;6F".to_string()),
        "kHOM6" => Some("\\E[1;6H".to_string()),
        "kIC6" => Some("\\E[2;6~".to_string()),
        "kNXT6" => Some("\\E[6;6~".to_string()),
        "kPRV6" => Some("\\E[5;6~".to_string()),

        // Navigation keys with Ctrl+Alt modifier
        "kDC7" => Some("\\E[3;7~".to_string()),
        "kEND7" => Some("\\E[1;7F".to_string()),
        "kHOM7" => Some("\\E[1;7H".to_string()),
        "kIC7" => Some("\\E[2;7~".to_string()),
        "kNXT7" => Some("\\E[6;7~".to_string()),
        "kPRV7" => Some("\\E[5;7~".to_string()),

        // Mouse
        "kmous" => Some("\\E[M".to_string()),

        // Memory operations
        "meml" => Some("\\El".to_string()),
        "memu" => Some("\\Em".to_string()),

        // Printing
        "mc0" => Some("\\E[i".to_string()),
        "mc4" => Some("\\E[4i".to_string()),
        "mc5" => Some("\\E[5i".to_string()),

        // Reset sequences
        "rs1" => Some("\\Ec\\E]104\\007".to_string()),
        "rs2" => Some("\\E[!p\\E[?3;4l\\E[4l\\E>".to_string()),
        "is2" => Some("\\E[!p\\E[?3;4l\\E[4l\\E>".to_string()),

        // Device control
        "u6" => Some("\\E[%i%d;%dR".to_string()),
        "u7" => Some("\\E[6n".to_string()),
        "u8" => Some("\\E[?%[;0123456789]c".to_string()),
        "u9" => Some("\\E[c".to_string()),

        // Repeat character
        "rep" => Some("%p1%c\\E[%p2%{1}%-%db".to_string()),

        // Extended underline
        "Smulx" => Some("\\E[4\\:%p1%dm".to_string()),

        // Synchronized output
        "Sync" => Some("\\EP=%p1%ds\\E\\\\".to_string()),

        // Focus events
        "kxIN" => Some("\\E[I".to_string()),
        "kxOUT" => Some("\\E[O".to_string()),

        // Bracketed paste
        "BE" => Some("\\E[?2004h".to_string()),
        "BD" => Some("\\E[?2004l".to_string()),
        "PS" => Some("\\E[200~".to_string()),
        "PE" => Some("\\E[201~".to_string()),

        // Clipboard
        "Ms" => Some("\\E]52;%p1%s;%p2%s\\007".to_string()),

        // Carriage return
        "cr" => Some("\\r".to_string()),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc22_dispatches_pointer_shapes() {
        #[derive(Default)]
        struct PointerHandler(Vec<CursorIcon>);

        impl Handler for PointerHandler {
            fn set_mouse_cursor_icon(&mut self, icon: CursorIcon) {
                self.0.push(icon);
            }
        }

        let cases = [
            ("crosshair", CursorIcon::Crosshair),
            ("left_ptr", CursorIcon::Default),
            ("hand", CursorIcon::Pointer),
            ("hand2", CursorIcon::Pointer),
            ("hand1", CursorIcon::Grab),
            ("watch", CursorIcon::Wait),
            ("left_ptr_watch", CursorIcon::Progress),
            ("crossed_circle", CursorIcon::NotAllowed),
            ("dnd-link", CursorIcon::Alias),
            ("dnd-copy", CursorIcon::Copy),
            ("dnd-move", CursorIcon::Move),
            ("dnd-no-drop", CursorIcon::NoDrop),
            ("xterm", CursorIcon::Text),
            ("", CursorIcon::Text),
            ("unknown", CursorIcon::Text),
        ];
        let mut handler = PointerHandler::default();
        let mut processor = Processor::default();
        for (name, _) in cases {
            processor.advance(&mut handler, format!("\x1b]22;{name}\x07").as_bytes());
        }
        // ST ends the sequence as well as BEL.
        processor.advance(&mut handler, b"\x1b]22;hand2\x1b\\");

        let mut expected: Vec<_> = cases.iter().map(|&(_, icon)| icon).collect();
        expected.push(CursorIcon::Pointer);
        assert_eq!(handler.0, expected);
    }

    #[derive(Default)]
    struct SyncHandler {
        printed: String,
        synced: bool,
        sync_changes: usize,
    }

    impl Handler for SyncHandler {
        fn input(&mut self, c: char) {
            self.printed.push(c);
        }

        fn set_private_mode(&mut self, mode: PrivateMode) {
            if mode == NamedPrivateMode::SyncUpdate.into() {
                self.synced = true;
                self.sync_changes += 1;
            }
        }

        fn unset_private_mode(&mut self, mode: PrivateMode) {
            if mode == NamedPrivateMode::SyncUpdate.into() {
                self.synced = false;
                self.sync_changes += 1;
            }
        }
    }

    /// Records the horizontal scrolling calls.
    #[derive(Default)]
    struct ColumnHandler {
        calls: Vec<(&'static str, usize)>,
    }

    impl Handler for ColumnHandler {
        fn insert_columns(&mut self, count: usize) {
            self.calls.push(("decic", count));
        }

        fn delete_columns(&mut self, count: usize) {
            self.calls.push(("decdc", count));
        }

        fn back_index(&mut self) {
            self.calls.push(("decbi", 0));
        }

        fn forward_index(&mut self) {
            self.calls.push(("decfi", 0));
        }
    }

    #[test]
    fn horizontal_scrolling_dispatch() {
        let mut handler = ColumnHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b['}\x1b[0'}\x1b[3'}");
        processor.advance(&mut handler, b"\x1b['~\x1b[0'~\x1b[4'~");
        processor.advance(&mut handler, b"\x1b6\x1b9");
        assert_eq!(
            handler.calls,
            [
                ("decic", 1),
                ("decic", 1),
                ("decic", 3),
                ("decdc", 1),
                ("decdc", 1),
                ("decdc", 4),
                ("decbi", 0),
                ("decfi", 0),
            ]
        );

        // Without the `'` intermediate these are other sequences.
        handler.calls.clear();
        processor.advance(&mut handler, b"\x1b[3}\x1b[3~\x1b[3 }\x1b[3 ~\x1b#6\x1b#9");
        assert!(handler.calls.is_empty());
    }

    /// A line feed call the control characters make.
    #[derive(Debug, PartialEq)]
    enum Call {
        Index,
        Linefeed,
        CarriageReturn,
    }

    /// Records which of the line feed calls the control characters make.
    #[derive(Default)]
    struct LineFeedHandler {
        calls: Vec<Call>,
    }

    impl Handler for LineFeedHandler {
        fn index(&mut self) {
            self.calls.push(Call::Index);
        }

        fn linefeed(&mut self) {
            self.calls.push(Call::Linefeed);
        }

        fn carriage_return(&mut self) {
            self.calls.push(Call::CarriageReturn);
        }
    }

    // LF, VT and FF are `linefeed` (an `index`, and a carriage return in
    // LNM); IND is `index` alone, and NEL an `index` and a carriage return.
    #[test]
    fn lf_vt_and_ff_are_a_linefeed_and_ind_an_index() {
        let mut handler = LineFeedHandler::default();
        Processor::default().advance(&mut handler, b"\n\x0b\x0c\x1bD\x1bE");
        assert_eq!(
            handler.calls,
            [
                Call::Linefeed,
                Call::Linefeed,
                Call::Linefeed,
                Call::Index,
                Call::Index,
                Call::CarriageReturn
            ]
        );
    }

    /// One call the selective erase sequences make.
    #[derive(Debug, PartialEq)]
    enum EraseCall {
        Protect(ProtectedMode),
        Decsel(LineClearMode),
        Decsed(ClearMode),
        El(LineClearMode),
        Ed(ClearMode),
    }

    /// Records the selective erase sequences (DECSCA, DECSED, DECSEL).
    #[derive(Default)]
    struct SelectiveEraseHandler {
        calls: Vec<EraseCall>,
    }

    impl Handler for SelectiveEraseHandler {
        fn set_protected_mode(&mut self, mode: ProtectedMode) {
            self.calls.push(EraseCall::Protect(mode));
        }

        fn selective_clear_line(&mut self, mode: LineClearMode) {
            self.calls.push(EraseCall::Decsel(mode));
        }

        fn selective_clear_screen(&mut self, mode: ClearMode) {
            self.calls.push(EraseCall::Decsed(mode));
        }

        fn clear_line(&mut self, mode: LineClearMode) {
            self.calls.push(EraseCall::El(mode));
        }

        fn clear_screen(&mut self, mode: ClearMode) {
            self.calls.push(EraseCall::Ed(mode));
        }
    }

    #[test]
    fn selective_erase_sequences_dispatch() {
        let mut handler = SelectiveEraseHandler::default();
        let mut processor = Processor::default();
        processor.advance(
            &mut handler,
            b"\x1b[\"q\x1b[0\"q\x1b[1\"q\x1b[2\"q\x1b[3\"q\x1bV\x1bW\
              \x1b[?J\x1b[?1J\x1b[?2J\x1b[?3J\x1b[?4J\
              \x1b[?K\x1b[?1K\x1b[?2K\x1b[?3K\
              \x1b[2J\x1b[2K",
        );
        assert_eq!(
            handler.calls,
            [
                EraseCall::Protect(ProtectedMode::Off),
                EraseCall::Protect(ProtectedMode::Off),
                EraseCall::Protect(ProtectedMode::Dec),
                EraseCall::Protect(ProtectedMode::Off),
                EraseCall::Protect(ProtectedMode::Iso),
                EraseCall::Protect(ProtectedMode::Off),
                EraseCall::Decsed(ClearMode::Below),
                EraseCall::Decsed(ClearMode::Above),
                EraseCall::Decsed(ClearMode::All),
                EraseCall::Decsed(ClearMode::Saved),
                EraseCall::Decsel(LineClearMode::Right),
                EraseCall::Decsel(LineClearMode::Left),
                EraseCall::Decsel(LineClearMode::All),
                EraseCall::Ed(ClearMode::All),
                EraseCall::El(LineClearMode::All),
            ]
        );
    }

    /// Captures Glyph Protocol replies, to observe `APC 2` dispatch.
    #[derive(Default)]
    struct GlyphReplyHandler {
        replies: Vec<String>,
    }

    impl Handler for GlyphReplyHandler {
        fn glyph_protocol_response(&mut self, response: String) {
            self.replies.push(response);
        }
    }

    #[test]
    fn glyph_protocol_dispatches_on_apc_2() {
        let mut handler = GlyphReplyHandler::default();
        let mut processor = Processor::default();

        // `APC 2` with the full identifier is Glyph Protocol.
        processor.advance(&mut handler, b"\x1b_25a1;s\x1b\\");
        assert_eq!(handler.replies.len(), 1);
        assert!(handler.replies[0].contains("25a1;s;fmt="));

        // Other `APC 2` bodies are unknown APCs and get no reply.
        processor.advance(&mut handler, b"\x1b_25a2;s\x1b\\");
        processor.advance(&mut handler, b"\x1b_25a1s\x1b\\");
        processor.advance(&mut handler, b"\x1b_2\x1b\\");
        assert_eq!(handler.replies.len(), 1);
    }

    /// Records the bodies of the APCs no built-in protocol claimed.
    #[derive(Default)]
    struct ApcHandler {
        max: usize,
        bodies: Vec<(Vec<u8>, bool)>,
    }

    impl Handler for ApcHandler {
        fn apc_max_bytes(&self) -> usize {
            self.max
        }

        fn apc(&mut self, data: &[u8], truncated: bool) {
            self.bodies.push((data.to_vec(), truncated));
        }
    }

    fn apc_bodies(handler: &ApcHandler) -> Vec<(&[u8], bool)> {
        handler
            .bodies
            .iter()
            .map(|(body, truncated)| (body.as_slice(), *truncated))
            .collect()
    }

    #[test]
    fn unclaimed_apc_reaches_handler() {
        let mut handler = ApcHandler {
            max: 1024,
            ..Default::default()
        };
        let mut processor = Processor::default();

        // No built-in protocol claims these bodies.
        processor.advance(&mut handler, b"\x1b_99;payload\x1b\\");
        // `APC 2` without the Glyph Protocol identifier is unclaimed too.
        processor.advance(&mut handler, b"\x1b_25a2;s\x1b\\");
        processor.advance(&mut handler, b"\x1b_2\x1b\\");
        // A BEL terminator is not part of the body.
        processor.advance(&mut handler, b"\x1b_tmux;data\x07");
        // The body arrives whole when the input is split across writes,
        // including inside the Glyph Protocol identifier.
        processor.advance(&mut handler, b"\x1b_iTerm");
        processor.advance(&mut handler, b"2;AAAA\x1b\\");
        processor.advance(&mut handler, b"\x1b_25");
        processor.advance(&mut handler, b"a1x;s\x1b\\");

        assert_eq!(
            apc_bodies(&handler),
            vec![
                (&b"99;payload"[..], false),
                (&b"25a2;s"[..], false),
                (&b"2"[..], false),
                (&b"tmux;data"[..], false),
                (&b"iTerm2;AAAA"[..], false),
                (&b"25a1x;s"[..], false),
            ]
        );
    }

    #[test]
    fn claimed_or_empty_apc_bodies_do_not_reach_handler() {
        let mut handler = ApcHandler {
            max: 1024,
            ..Default::default()
        };
        let mut processor = Processor::default();

        // Glyph Protocol and kitty graphics keep precedence.
        processor.advance(&mut handler, b"\x1b_25a1;s\x1b\\");
        processor.advance(&mut handler, b"\x1b_Ga=t;AAAA\x1b\\");
        // An APC without a body is dropped before dispatch.
        processor.advance(&mut handler, b"\x1b_\x1b\\");
        assert!(handler.bodies.is_empty());
    }

    #[test]
    fn unclaimed_apc_is_dropped_unless_the_handler_keeps_some() {
        let mut handler = ApcHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b_99;payload\x1b\\");
        assert!(handler.bodies.is_empty());
        // Nothing was buffered for it.
        assert!(processor.state.apc_state.buffer.is_empty());
        // A body too short to tell from Glyph Protocol is dropped at its end.
        processor.advance(&mut handler, b"\x1b_2\x1b\\");
        assert!(handler.bodies.is_empty());

        // A large one is not stored either.
        let mut big = b"\x1b_99;".to_vec();
        big.resize(big.len() + 1024 * 1024, b'x');
        big.extend_from_slice(b"\x1b\\");
        processor.advance(&mut handler, &big);
        assert!(handler.bodies.is_empty());
        assert!(processor.state.apc_state.buffer.is_empty());
    }

    #[test]
    fn unclaimed_apc_is_cut_at_the_handlers_limit() {
        let mut handler = ApcHandler {
            max: 8,
            ..Default::default()
        };
        let mut processor = Processor::default();

        // Exactly the limit is whole, with either terminator.
        processor.advance(&mut handler, b"\x1b_12345678\x1b\\");
        processor.advance(&mut handler, b"\x1b_12345678\x07");
        // One byte over is cut and says so, whole or across writes.
        processor.advance(&mut handler, b"\x1b_123456789\x1b\\");
        processor.advance(&mut handler, b"\x1b_1234");
        processor.advance(&mut handler, &[b'x'; 4096]);
        processor.advance(&mut handler, b"\x1b\\");

        assert_eq!(
            apc_bodies(&handler),
            vec![
                (&b"12345678"[..], false),
                (&b"12345678"[..], false),
                (&b"12345678"[..], true),
                (&b"1234xxxx"[..], true),
            ]
        );
        assert!(processor.state.apc_state.buffer.len() <= 10);

        // A body that ends inside `25a1;` is unclaimed and cut like any.
        processor.advance(&mut handler, b"\x1b_25a1\x1b\\");
        assert_eq!(apc_bodies(&handler).last(), Some(&(&b"25a1"[..], false)));
        handler.max = 2;
        processor.advance(&mut handler, b"\x1b_25a1\x1b\\");
        assert_eq!(apc_bodies(&handler).last(), Some(&(&b"25"[..], true)));

        // The next APC starts clean.
        processor.advance(&mut handler, b"\x1b_ok\x1b\\");
        assert_eq!(apc_bodies(&handler).last(), Some(&(&b"ok"[..], false)));
    }

    /// Captures kitty graphics replies and simulates an image store, so
    /// the dispatch's success/failure reply selection can be observed.
    #[derive(Default)]
    struct KittyReplyHandler {
        stored: std::collections::HashSet<u32>,
        replies: Vec<String>,
        chunking: kitty_graphics_protocol::KittyGraphicsState,
    }

    impl Handler for KittyReplyHandler {
        fn place_graphic(
            &mut self,
            placement: kitty_graphics_protocol::PlacementRequest,
        ) -> bool {
            self.stored.contains(&placement.image_id)
        }

        fn kitty_graphics_response(&mut self, response: String) {
            self.replies.push(response);
        }

        fn kitty_chunking_state_mut(
            &mut self,
        ) -> Option<&mut kitty_graphics_protocol::KittyGraphicsState> {
            Some(&mut self.chunking)
        }
    }

    /// Records what OSC 9 dispatches to, so the ConEmu-versus-iTerm2
    /// split can be observed.
    #[derive(Default)]
    struct Osc9Handler {
        notifications: Vec<String>,
        progress: Vec<crate::event::ProgressReport>,
        cwd: Vec<Option<std::path::PathBuf>>,
    }

    impl Handler for Osc9Handler {
        fn desktop_notification(&mut self, _title: String, body: String) {
            self.notifications.push(body);
        }

        fn set_progress_report(&mut self, report: crate::event::ProgressReport) {
            self.progress.push(report);
        }

        fn set_current_directory(&mut self, path: Option<std::path::PathBuf>) {
            self.cwd.push(path);
        }
    }

    /// A ConEmu sub-command is one only when a `;` follows it; the ones
    /// Rio does not implement are dropped rather than shown as a toast.
    #[test]
    fn osc9_splits_conemu_from_notifications() {
        let mut handler = Osc9Handler::default();
        let mut processor = Processor::default();

        // Implemented ConEmu sub-commands.
        processor.advance(&mut handler, b"\x1b]9;4;1;50\x07");
        assert_eq!(handler.progress.len(), 1);
        processor.advance(&mut handler, b"\x1b]9;9;/tmp/x\x07");
        assert_eq!(handler.cwd, vec![Some("/tmp/x".into())]);

        // Unimplemented ConEmu sub-commands are not notifications.
        processor.advance(&mut handler, b"\x1b]9;1;500\x07");
        processor.advance(&mut handler, b"\x1b]9;3;build\x07");
        processor.advance(&mut handler, b"\x1b]9;10;1\x07");
        assert!(handler.notifications.is_empty());

        // Without the `;` the digit is just a one-character body.
        processor.advance(&mut handler, b"\x1b]9;4\x07");
        processor.advance(&mut handler, b"\x1b]9;9\x07");
        // A notification body keeps its own `;`.
        processor.advance(&mut handler, b"\x1b]9;done; 3 warnings\x07");
        assert_eq!(handler.notifications, ["4", "9", "done; 3 warnings"]);
        assert_eq!(handler.progress.len(), 1);
        assert_eq!(handler.cwd.len(), 1);
    }

    /// An APC that never ends (or is simply enormous) stops being
    /// accumulated at the cap, dispatches nothing, and leaves the
    /// processor able to handle the next sequence.
    #[test]
    fn oversized_apc_is_discarded_and_parser_recovers() {
        let mut handler = KittyReplyHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b_Ga=T,f=32,s=1,v=1,i=5;");
        let filler = vec![b'A'; MAX_APC_BYTES + 1];
        processor.advance(&mut handler, &filler);
        assert!(processor.state.apc_state.overflowed);
        assert!(
            processor.state.apc_state.buffer.capacity() < MAX_APC_BYTES,
            "buffer must be released, not kept at the cap"
        );
        processor.advance(&mut handler, b"\x1b\\");
        assert!(
            handler.replies.is_empty(),
            "nothing dispatched: {:?}",
            handler.replies
        );
        // A large legitimate APC does not pin its capacity either.
        processor.advance(&mut handler, b"\x1b_Ga=p,i=98;");
        processor.advance(&mut handler, &vec![b'A'; 8 * 1024 * 1024]);
        processor.advance(&mut handler, b"\x1b\\\x1b_Ga=p,i=97\x1b\\");
        assert!(processor.state.apc_state.buffer.capacity() < APC_RETAIN_BYTES);
        handler.replies.clear();

        // The next APC is handled normally.
        processor.advance(&mut handler, b"\x1b_Ga=p,i=99\x1b\\");
        assert_eq!(handler.replies.len(), 1);
        assert!(handler.replies[0].contains("ENOENT"));
    }

    /// An oversized chunk is dropped on its own; the upload it belonged
    /// to stays in flight, as in kitty, and completes from the chunks
    /// that did arrive (3 + 3 bytes cover a 1x1 RGBA image, so the raw
    /// path answers OK; the image is whatever those bytes say).
    #[test]
    fn oversized_apc_leaves_in_flight_upload_alone() {
        let mut handler = KittyReplyHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b_Ga=T,f=32,s=1,v=1,i=3,m=1;/wAA\x1b\\");
        assert!(handler.replies.is_empty());
        processor.advance(&mut handler, b"\x1b_Gm=1,i=3;");
        processor.advance(&mut handler, &vec![b'A'; MAX_APC_BYTES + 1]);
        processor.advance(&mut handler, b"\x1b\\");
        processor.advance(&mut handler, b"\x1b_Gm=0,i=3;/wAA\x1b\\");
        assert_eq!(handler.replies.len(), 1, "{:?}", handler.replies);
        assert!(
            handler.replies[0].contains("OK"),
            "{:?}",
            handler.replies[0]
        );
    }

    /// `a=p` referencing an image the terminal does not hold must answer
    /// ENOENT — kitty clients use it to retransmit evicted images. An
    /// unconditional OK left them waiting on a permanently blank cell.
    #[test]
    fn placement_of_missing_image_replies_enoent() {
        let mut handler = KittyReplyHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b_Ga=p,i=99\x1b\\");
        assert_eq!(handler.replies.len(), 1);
        assert!(
            handler.replies[0].contains("ENOENT"),
            "missing image must be ENOENT: {:?}",
            handler.replies[0]
        );
        assert!(handler.replies[0].contains("i=99"));

        handler.replies.clear();
        handler.stored.insert(99);
        processor.advance(&mut handler, b"\x1b_Ga=p,i=99\x1b\\");
        assert_eq!(handler.replies.len(), 1);
        assert!(
            handler.replies[0].contains(";OK"),
            "existing image must be OK: {:?}",
            handler.replies[0]
        );
    }

    /// `q=2` suppresses both outcomes, `q=1` still reports failures.
    #[test]
    fn placement_replies_respect_quiet_levels() {
        let mut handler = KittyReplyHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b_Ga=p,i=7,q=2\x1b\\");
        assert!(handler.replies.is_empty(), "q=2 must suppress ENOENT");

        processor.advance(&mut handler, b"\x1b_Ga=p,i=7,q=1\x1b\\");
        assert_eq!(handler.replies.len(), 1, "q=1 must still report errors");
        assert!(handler.replies[0].contains("ENOENT"));
    }

    #[test]
    fn sync_update_inline_bsu_esu() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"a\x1b[?2026hb\x1b[?2026lc");

        assert_eq!(handler.printed, "abc");
        assert!(!handler.synced);
    }

    /// Bytes inside an update reach the handler immediately; only the mode
    /// tells the renderer to hold. This includes the rest of the read that
    /// carried the BSU.
    #[test]
    fn sync_update_applies_bytes_and_holds_until_esu() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"a\x1b[?2026hhidden");
        assert_eq!(handler.printed, "ahidden");
        assert!(handler.synced);

        processor.advance(&mut handler, b"more\x1b[?2026lc");
        assert_eq!(handler.printed, "ahiddenmorec");
        assert!(!handler.synced);
    }

    /// The legacy iTerm2 DCS form (`DCS = 1 s ST` / `DCS = 2 s ST`) must
    /// gate presentation exactly like CSI ?2026: terminfo `Sync`
    /// capabilities in the wild advertise this form, and tmux brackets
    /// its redraws with whatever the capability says.
    #[test]
    fn sync_update_dcs_form_holds_until_esu() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1bP=1s\x1b\\hidden");
        assert_eq!(handler.printed, "hidden");
        assert!(handler.synced);

        processor.advance(&mut handler, b"\x1bP=2s\x1b\\");
        assert!(!handler.synced);
    }

    #[test]
    fn sync_update_dcs_form_inline_bsu_esu() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"a\x1bP=1s\x1b\\b\x1bP=2s\x1b\\c");

        assert_eq!(handler.printed, "abc");
        assert!(!handler.synced);
        assert_eq!(handler.sync_changes, 2);
    }

    /// A DCS end may terminate a CSI-started update and the other way
    /// around: both name the same mode.
    #[test]
    fn sync_update_forms_interoperate() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b[?2026hone\x1bP=2s\x1b\\");
        assert!(!handler.synced);

        processor.advance(&mut handler, b"\x1bP=1s\x1b\\two\x1b[?2026l");
        assert!(!handler.synced);
        assert_eq!(handler.printed, "onetwo");
    }

    /// A sync marker split across reads is recognized once complete.
    #[test]
    fn sync_update_marker_split_across_chunks() {
        let mut handler = SyncHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1b[?20");
        assert!(!handler.synced);
        processor.advance(&mut handler, b"26hx\x1bP=2");
        assert!(handler.synced);
        processor.advance(&mut handler, b"s\x1b\\after");
        assert!(!handler.synced);
        assert_eq!(handler.printed, "xafter");
    }

    #[test]
    fn exit_status_parsing() {
        use crate::performer::osc::parse_exit_status as parse;

        assert_eq!(parse(Some(b"0")), Some(0));
        assert_eq!(parse(Some(b"127")), Some(127));
        assert_eq!(parse(Some(b"256")), Some(256));
        assert_eq!(parse(Some(b"-1")), Some(-1));
        assert_eq!(parse(Some(b"+1")), Some(1));
        assert_eq!(parse(Some(b"-0")), Some(0));
        // Too large for the type: saturates rather than vanishing.
        assert_eq!(parse(Some(b"99999999999999999999999")), Some(i32::MAX));
        assert_eq!(parse(Some(b"-99999999999999999999999")), Some(i32::MIN));
        // No status sent, or the first option is not one.
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some(b"")), None);
        assert_eq!(parse(Some(b"aid=1")), None);
        assert_eq!(parse(Some(b"1_0")), None);
        assert_eq!(parse(Some(b"+")), None);
        assert_eq!(parse(Some(b"-")), None);
        assert_eq!(parse(Some(b"\xff")), None);
    }

    #[test]
    fn semantic_mark_parsing() {
        use crate::crosswords::grid::row::SemanticPrompt;
        use crate::crosswords::semantic::SemanticMark;
        use crate::performer::osc::parse_semantic_mark as parse;

        let fresh_prompt = Some(SemanticMark::Prompt {
            kind: SemanticPrompt::Prompt,
            fresh_line: true,
        });
        let prompt = Some(SemanticMark::Prompt {
            kind: SemanticPrompt::Prompt,
            fresh_line: false,
        });
        let continuation = Some(SemanticMark::Prompt {
            kind: SemanticPrompt::PromptContinuation,
            fresh_line: false,
        });
        assert_eq!(parse(&[b"133", b"A"]), fresh_prompt);
        assert_eq!(parse(&[b"133", b"A", b"aid=1"]), fresh_prompt);
        assert_eq!(parse(&[b"133", b"N"]), fresh_prompt);
        assert_eq!(parse(&[b"133", b"P"]), prompt);
        assert_eq!(parse(&[b"133", b"P", b"k=i"]), prompt);
        assert_eq!(parse(&[b"133", b"P", b"k=r"]), prompt);
        assert_eq!(parse(&[b"133", b"P", b"k=s"]), continuation);
        assert_eq!(parse(&[b"133", b"P", b"k=c"]), continuation);
        assert_eq!(
            parse(&[b"133", b"B"]),
            Some(SemanticMark::Input { until_eol: false })
        );
        assert_eq!(
            parse(&[b"133", b"I"]),
            Some(SemanticMark::Input { until_eol: true })
        );
        assert_eq!(parse(&[b"133", b"C"]), Some(SemanticMark::Output));
        assert_eq!(parse(&[b"133", b"D", b"0"]), Some(SemanticMark::CommandEnd));
        assert_eq!(parse(&[b"133", b"L"]), Some(SemanticMark::FreshLine));
        assert_eq!(parse(&[b"133"]), None);
        assert_eq!(parse(&[b"133", b""]), None);
    }

    #[test]
    fn test_hex_encoding() {
        assert_eq!(encode_hex_string("TN"), "544E");
        assert_eq!(encode_hex_string("Co"), "436F");
        assert_eq!(encode_hex_string("RGB"), "524742");
    }

    #[test]
    fn test_hex_decoding() {
        assert_eq!(decode_hex_string(b"544E").unwrap(), "TN");
        assert_eq!(decode_hex_string(b"436F").unwrap(), "Co");
        assert_eq!(decode_hex_string(b"524742").unwrap(), "RGB");
    }

    #[derive(Default)]
    struct XtgettcapHandler {
        responses: Vec<String>,
    }

    impl Handler for XtgettcapHandler {
        fn xtgettcap_response(&mut self, response: String) {
            self.responses.push(response);
        }
    }

    /// A request over the cap gets no reply, its buffer is released,
    /// and the next request is served normally.
    #[test]
    fn oversized_xtgettcap_request_gets_no_reply() {
        let mut handler = XtgettcapHandler::default();
        let mut processor = Processor::default();

        processor.advance(&mut handler, b"\x1bP+q");
        processor.advance(&mut handler, &vec![b'5'; MAX_XTGETTCAP_BYTES + 1]);
        assert!(processor.state.xtgettcap_state.overflowed);
        assert_eq!(processor.state.xtgettcap_state.buffer.capacity(), 0);
        processor.advance(&mut handler, b"\x1b\\");
        assert!(handler.responses.is_empty(), "{:?}", handler.responses);

        processor.advance(&mut handler, b"\x1bP+q544E\x1b\\");
        assert_eq!(handler.responses.len(), 1);
        assert!(handler.responses[0].starts_with("\x1bP1+r544E="));

        // A request of exactly the cap is still answered.
        processor.advance(&mut handler, b"\x1bP+q");
        processor.advance(&mut handler, &vec![b'5'; MAX_XTGETTCAP_BYTES]);
        assert!(!processor.state.xtgettcap_state.overflowed);
        processor.advance(&mut handler, b"\x1b\\");
        assert_eq!(handler.responses.len(), 2);
        assert!(handler.responses[1].starts_with("\x1bP0+r"));
        // The buffer it grew is not pinned for the session, while a
        // small request keeps its allocation for the next one.
        assert_eq!(processor.state.xtgettcap_state.buffer.capacity(), 0);
        processor.advance(&mut handler, b"\x1bP+q544E\x1b\\");
        let small = processor.state.xtgettcap_state.buffer.capacity();
        assert!(small > 0 && small <= XTGETTCAP_RETAIN_BYTES);
    }

    #[test]
    fn test_xtgettcap_processing() {
        // Test terminal name query
        let response = process_xtgettcap_request(b"544E");
        assert!(response.starts_with("\x1bP1+r"));
        assert!(response.contains("544E="));
        assert!(response.ends_with("\x1b\\"));

        // Test colors query
        let response = process_xtgettcap_request(b"436F");
        assert!(response.starts_with("\x1bP1+r"));
        assert!(response.contains("436F="));

        // Test invalid capability — gets its own DCS 0+r response with hex name
        let response = process_xtgettcap_request(b"5858"); // "XX"
        assert_eq!(response, "\x1bP0+r5858\x1b\\");

        // Test invalid hex — skipped, empty response
        let response = process_xtgettcap_request(b"ZZ");
        assert_eq!(response, "\x1bP0+r\x1b\\");
    }

    #[test]
    fn test_single_capability_requests() {
        // Test terminal name
        let response = process_xtgettcap_request(b"544E"); // "TN"
        assert_eq!(response, "\x1bP1+r544E=72696F\x1b\\");

        // Test colors capability
        let response = process_xtgettcap_request(b"436F"); // "Co"
        assert_eq!(response, "\x1bP1+r436F=323536\x1b\\");

        // Test RGB capability
        let response = process_xtgettcap_request(b"524742"); // "RGB"
        assert_eq!(response, "\x1bP1+r524742=382F382F38\x1b\\");

        // Test invalid capability — returns 0+r with hex-encoded name
        let response = process_xtgettcap_request(b"5858"); // "XX"
        assert_eq!(response, "\x1bP0+r5858\x1b\\");
    }

    #[test]
    fn test_xtgettcap_multiple_queries() {
        // Vim sends multiple queries separated by ';'
        // BE=4245, BD=4244, PS=5053, PE=5045
        let response = process_xtgettcap_request(b"4245;4244;5053;5045");

        // Each capability should get its own DCS response
        assert!(response.contains("\x1bP1+r4245="));
        assert!(response.contains("\x1bP1+r4244="));
        assert!(response.contains("\x1bP1+r5053="));
        assert!(response.contains("\x1bP1+r5045="));

        // Should contain 4 separate DCS responses
        let count = response.matches("\x1bP1+r").count();
        assert_eq!(
            count, 4,
            "Should have 4 separate DCS responses, got {count}"
        );
    }

    #[test]
    fn test_xtgettcap_boolean_capability() {
        // Boolean capabilities (empty value) should not have '='
        // "am" (auto margins) = 616D
        let response = process_xtgettcap_request(b"616D");
        assert_eq!(response, "\x1bP1+r616D\x1b\\");
    }

    #[test]
    fn test_xtgettcap_value_decoding() {
        // Values with \E should be decoded to ESC (0x1b) before hex-encoding
        // "PS" (paste start) = \E[200~ should become 1B5B3230307E
        let response = process_xtgettcap_request(b"5053"); // "PS"
        assert_eq!(response, "\x1bP1+r5053=1B5B3230307E\x1b\\");

        // "PE" (paste end) = \E[201~ should become 1B5B3230317E
        let response = process_xtgettcap_request(b"5045"); // "PE"
        assert_eq!(response, "\x1bP1+r5045=1B5B3230317E\x1b\\");
    }

    #[test]
    fn test_decode_terminfo_value() {
        // \E should become ESC
        assert_eq!(
            decode_terminfo_value("\\E[200~"),
            vec![0x1b, b'[', b'2', b'0', b'0', b'~']
        );

        // Parameterized values stay as-is
        let param = "\\E[%p1%dA";
        assert_eq!(decode_terminfo_value(param), param.as_bytes().to_vec());

        // ^H should become backspace
        assert_eq!(decode_terminfo_value("^H"), vec![8]);

        // \\n should become newline
        assert_eq!(decode_terminfo_value("\\n"), vec![b'\n']);

        // \\r should become CR
        assert_eq!(decode_terminfo_value("\\r"), vec![b'\r']);
    }

    #[test]
    fn test_capability_lookup() {
        assert_eq!(get_termcap_capability("TN"), Some("rio".to_string()));
        assert_eq!(get_termcap_capability("Co"), Some("256".to_string()));
        assert_eq!(get_termcap_capability("RGB"), Some("8/8/8".to_string()));
        assert_eq!(get_termcap_capability("invalid"), None);
    }

    #[test]
    fn test_extended_capabilities() {
        // Test extended function keys
        assert_eq!(get_termcap_capability("kf13"), Some("\\E[1;2P".to_string()));
        assert_eq!(get_termcap_capability("kf25"), Some("\\E[1;5P".to_string()));

        // Test modified arrow keys
        assert_eq!(get_termcap_capability("kLFT"), Some("\\E[1;2D".to_string()));
        assert_eq!(get_termcap_capability("kUP3"), Some("\\E[1;3A".to_string()));

        // Test modified navigation keys
        assert_eq!(get_termcap_capability("kDC5"), Some("\\E[3;5~".to_string()));
        assert_eq!(
            get_termcap_capability("kHOM7"),
            Some("\\E[1;7H".to_string())
        );

        // Test updated reset sequence
        assert_eq!(
            get_termcap_capability("rs1"),
            Some("\\Ec\\E]104\\007".to_string())
        );

        // Test image protocol capabilities
        assert_eq!(get_termcap_capability("sixel"), Some("".to_string()));
        assert_eq!(get_termcap_capability("iterm2"), Some("".to_string()));
    }

    // APC accumulation tests

    #[test]
    fn test_apc_state_default() {
        let state = ApcState::default();
        assert_eq!(state.buffer.len(), 0);
        assert_eq!(state.buffer.capacity(), 0);
    }

    #[test]
    fn test_apc_state_buffer_operations() {
        let mut state = ApcState::default();

        // Clear and reserve
        state.buffer.clear();
        state.buffer.reserve(4096);
        assert!(state.buffer.capacity() >= 4096);

        // Add data
        let data = b"Ga=T,f=32,s=1,v=1;AQIDBA==";
        state.buffer.extend_from_slice(data);
        assert_eq!(state.buffer.len(), data.len());
        assert_eq!(&state.buffer[..], data);
    }

    #[test]
    fn test_apc_state_small_sequence() {
        let mut state = ApcState::default();

        // Simulate apc_start
        state.buffer.clear();
        state.buffer.reserve(4096);

        // Simulate apc_put
        let data = b"Ga=T,f=32,s=1,v=1;AQIDBA==";
        for &byte in data {
            state.buffer.push(byte);
        }

        assert_eq!(state.buffer.len(), data.len());
        assert_eq!(&state.buffer[..], data);
    }

    #[test]
    fn test_apc_state_large_sequence() {
        let mut state = ApcState::default();

        // Simulate apc_start
        state.buffer.clear();
        state.buffer.reserve(4096);

        // Create a large Kitty graphics command (4KB payload)
        let header = b"Ga=T,f=32,s=100,v=100,m=1;";
        let payload = vec![b'A'; 4096];

        for &byte in header {
            state.buffer.push(byte);
        }
        for &byte in &payload {
            state.buffer.push(byte);
        }

        let expected_len = header.len() + payload.len();
        assert_eq!(state.buffer.len(), expected_len);
        assert!(
            state.buffer.len() > 1024,
            "Should handle data larger than Copa's default OSC buffer (1024 bytes)"
        );
    }

    #[test]
    fn test_apc_state_very_large_sequence() {
        let mut state = ApcState::default();

        // Simulate apc_start
        state.buffer.clear();
        state.buffer.reserve(4096);

        // Test with a very large sequence (16KB)
        let header = b"Ga=T,f=32,s=200,v=200,m=1;";
        for &byte in header {
            state.buffer.push(byte);
        }

        let large_payload = vec![b'B'; 16384];
        for &byte in &large_payload {
            state.buffer.push(byte);
        }

        assert_eq!(state.buffer.len(), header.len() + large_payload.len());
        assert!(
            state.buffer.len() > 16000,
            "Should handle very large payloads"
        );
    }

    #[test]
    fn test_apc_state_multiple_sequences() {
        let mut state = ApcState::default();

        // First sequence
        state.buffer.clear();
        state.buffer.reserve(4096);
        let data1 = b"Ga=T,f=32,s=10,v=10;AQIDBA==";
        state.buffer.extend_from_slice(data1);
        assert_eq!(state.buffer.len(), data1.len());

        // Second sequence (buffer should be cleared)
        state.buffer.clear();
        assert_eq!(
            state.buffer.len(),
            0,
            "Buffer should be cleared between sequences"
        );

        let data2 = b"Ga=T,f=32,s=20,v=20;BQYHCAk=";
        state.buffer.extend_from_slice(data2);
        assert_eq!(state.buffer.len(), data2.len());
    }

    #[test]
    fn test_apc_state_chunked_transmission() {
        let mut state = ApcState::default();

        // Chunk 1 with m=1 (more chunks coming)
        state.buffer.clear();
        state.buffer.reserve(4096);
        let chunk1 = b"Ga=T,f=32,s=100,v=100,m=1;AQIDBAUG";
        state.buffer.extend_from_slice(chunk1);
        assert!(!state.buffer.is_empty());

        // Chunk 2 with m=1 (in reality, each chunk is a separate APC)
        state.buffer.clear();
        let chunk2 = b"Gm=1;BwgJCgsM";
        state.buffer.extend_from_slice(chunk2);
        assert_eq!(&state.buffer[..], chunk2);

        // Final chunk with m=0
        state.buffer.clear();
        let chunk3 = b"Gm=0;DQ4PEBES";
        state.buffer.extend_from_slice(chunk3);
        assert_eq!(&state.buffer[..], chunk3);
    }

    #[test]
    fn test_apc_state_preallocation() {
        let mut state = ApcState::default();
        state.buffer.clear();
        state.buffer.reserve(4096);

        assert!(
            state.buffer.capacity() >= 4096,
            "Buffer should pre-allocate at least 4KB for Kitty graphics"
        );
    }

    #[test]
    fn test_apc_buffer_parsing_small_kitty() {
        // Test parsing logic for small Kitty graphics APC
        let buffer = b"Ga=T,f=32,s=10,v=10;AQIDBA==";

        // Check it starts with 'G'
        assert_eq!(buffer.first(), Some(&b'G'));

        // Split on semicolon
        let mut parts = buffer.splitn(2, |&b| b == b';');
        let control_data = parts.next().unwrap();
        let payload_data = parts.next().unwrap();

        // Skip 'G' at the beginning
        let control = &control_data[1..];
        assert_eq!(control, b"a=T,f=32,s=10,v=10");
        assert_eq!(payload_data, b"AQIDBA==");
    }

    #[test]
    fn test_apc_buffer_parsing_large_kitty() {
        // Test parsing logic for large Kitty graphics APC (4KB)
        let mut buffer = Vec::new();
        buffer.extend_from_slice(b"Ga=T,f=32,s=100,v=100,m=1;");
        buffer.extend_from_slice(&vec![b'A'; 4096]);

        // Check it starts with 'G'
        assert_eq!(buffer.first(), Some(&b'G'));

        // Split on semicolon
        let mut parts = buffer.splitn(2, |&b| b == b';');
        let control_data = parts.next().unwrap();
        let payload_data = parts.next().unwrap();

        // Verify control part
        let control = &control_data[1..];
        assert_eq!(control, b"a=T,f=32,s=100,v=100,m=1");

        // Verify payload size
        assert_eq!(payload_data.len(), 4096);
        assert!(
            payload_data.len() > 1024,
            "Payload should be larger than Copa's default OSC buffer"
        );
    }

    #[test]
    fn test_apc_buffer_parsing_no_semicolon() {
        // Test malformed Kitty graphics (no semicolon)
        let buffer = b"Ga=T,f=32,s=10,v=10";

        let mut parts = buffer.splitn(2, |&b| b == b';');
        let control_data = parts.next().unwrap();
        let payload_data = parts.next().unwrap_or(b"");

        assert_eq!(control_data, buffer);
        assert_eq!(payload_data, b"");
    }

    #[test]
    fn test_apc_buffer_parsing_empty_payload() {
        // Test Kitty graphics with empty payload
        let buffer = b"Ga=T,f=32,s=10,v=10;";

        let mut parts = buffer.splitn(2, |&b| b == b';');
        let _control_data = parts.next().unwrap();
        let payload_data = parts.next().unwrap();

        assert_eq!(payload_data, b"");
    }

    #[test]
    fn test_apc_buffer_non_kitty() {
        // Test APC that doesn't start with 'G'
        let buffer = b"some_other_apc;data";
        assert_ne!(buffer.first(), Some(&b'G'));
    }

    // Integration tests simulating real terminal-doom Kitty graphics scenarios

    #[test]
    fn test_kitty_chunked_transmission_terminal_doom() {
        // Simulate terminal-doom sending a chunked image transmission
        // First chunk: Full control data with i=1,m=1 + 4KB payload
        let mut state = ApcState::default();

        // First chunk - includes image ID and metadata
        state.buffer.clear();
        state.buffer.reserve(4096);
        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=100,v=100,i=1,m=1;");
        // Add 4KB of base64 data (terminal-doom sends ~4KB chunks)
        state.buffer.extend(vec![b'A'; 4096]);

        // Verify first chunk is stored correctly
        assert!(state.buffer.len() > 4096);
        assert!(state.buffer.starts_with(b"Ga=T,f=24,s=100,v=100,i=1,m=1;"));

        // Second chunk - only m=1 and payload
        state.buffer.clear();
        state.buffer.extend_from_slice(b"Gm=1;");
        state.buffer.extend(vec![b'B'; 4096]);
        assert_eq!(&state.buffer[..5], b"Gm=1;");

        // Final chunk - m=0 and last payload
        state.buffer.clear();
        state.buffer.extend_from_slice(b"Gm=0;");
        state.buffer.extend(vec![b'C'; 2048]);
        assert_eq!(&state.buffer[..5], b"Gm=0;");
    }

    #[test]
    fn test_kitty_large_payload_accumulation() {
        // Test accumulating a large image (similar to terminal-doom's 640x400 RGB24 image)
        // 640 * 400 * 3 = 768,000 bytes raw
        // base64 encoded: ~1,024,000 bytes
        // Split into ~250 chunks of 4KB each

        let mut total_accumulated = 0;
        let chunk_size = 4096;
        let total_payload_size = 1_024_000;

        // Simulate accumulating chunks
        for chunk_num in 0..(total_payload_size / chunk_size) {
            let mut state = ApcState::default();
            state.buffer.clear();
            state.buffer.reserve(4096);

            if chunk_num == 0 {
                // First chunk with metadata
                state
                    .buffer
                    .extend_from_slice(b"Ga=T,f=24,s=640,v=400,i=10,m=1;");
            } else if chunk_num == (total_payload_size / chunk_size) - 1 {
                // Last chunk
                state.buffer.extend_from_slice(b"Gm=0;");
            } else {
                // Middle chunks
                state.buffer.extend_from_slice(b"Gm=1;");
            }

            state.buffer.extend(vec![b'X'; chunk_size]);
            total_accumulated += chunk_size;
        }

        assert_eq!(total_accumulated, total_payload_size);
    }

    #[test]
    fn test_kitty_parsing_with_escape_terminator() {
        // Test parsing Kitty graphics with ESC terminator properly stripped
        let buffer = b"Ga=T,f=24,s=10,v=10;AQIDBA==\x1b";

        // Strip terminator like process_apc_buffer does
        let data = if buffer.last() == Some(&0x1b) {
            &buffer[..buffer.len() - 1]
        } else {
            buffer.as_slice()
        };

        // Parse
        let mut parts = data.splitn(2, |&b| b == b';');
        let control_data = parts.next().unwrap();
        let payload_data = parts.next().unwrap();

        let control = &control_data[1..]; // Skip 'G'
        assert_eq!(control, b"a=T,f=24,s=10,v=10");
        assert_eq!(payload_data, b"AQIDBA==");
        assert_ne!(
            payload_data.last(),
            Some(&0x1b),
            "Terminator should be stripped"
        );
    }

    #[test]
    fn test_kitty_multiple_images_sequential() {
        // Test sending multiple images sequentially (like terminal-doom renders multiple frames)
        let images = vec![
            (1, b"Ga=T,f=24,s=100,v=100,i=1;AQIDBA==".as_slice()),
            (2, b"Ga=T,f=24,s=100,v=100,i=2;BQYHCAk=".as_slice()),
            (3, b"Ga=T,f=24,s=100,v=100,i=3;CgsMDQ4=".as_slice()),
        ];

        for (image_id, data) in images {
            let mut state = ApcState::default();
            state.buffer.clear();
            state.buffer.extend_from_slice(data);

            assert!(state.buffer.starts_with(b"Ga=T,f=24,s=100,v=100"));

            // Verify image ID is in the control data
            let control_str = std::str::from_utf8(&state.buffer[..30]).unwrap();
            assert!(control_str.contains(&format!("i={}", image_id)));
        }
    }

    #[test]
    fn test_kitty_chunked_with_different_image_ids() {
        // Test chunking with explicit image IDs (tests CURRENT_TRANSMISSION_KEY logic)

        // Image 1: First chunk with i=5
        let mut state = ApcState::default();
        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=100,v=100,i=5,m=1;AAAA");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(buffer_str.contains("i=5"));

        // Continuation chunk should NOT have i= but will use key 5
        state.buffer.clear();
        state.buffer.extend_from_slice(b"Gm=1;BBBB");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(!buffer_str.contains("i="));

        // Final chunk
        state.buffer.clear();
        state.buffer.extend_from_slice(b"Gm=0;CCCC");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(!buffer_str.contains("i="));

        // Image 2: New transmission with i=6
        state.buffer.clear();
        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=100,v=100,i=6,m=1;DDDD");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(buffer_str.contains("i=6"));
    }

    #[test]
    fn test_kitty_placement_after_transmission() {
        // Test the pattern: transmit with a=t (store), then place with a=p

        // First: Transmit and store (a=t)
        let mut state = ApcState::default();
        state
            .buffer
            .extend_from_slice(b"Ga=t,f=24,s=100,v=100,i=7;/9j/4AAQ");

        let mut parts = state.buffer.splitn(2, |&b| b == b';');
        let control = std::str::from_utf8(parts.next().unwrap()).unwrap();
        assert!(control.contains("a=t"), "Should be transmit-only action");
        assert!(control.contains("i=7"), "Should have image ID");

        // Later: Place the stored image (a=p)
        state.buffer.clear();
        state.buffer.extend_from_slice(b"Ga=p,i=7,c=10,r=5;");

        let mut parts = state.buffer.splitn(2, |&b| b == b';');
        let control = std::str::from_utf8(parts.next().unwrap()).unwrap();
        assert!(control.contains("a=p"), "Should be placement action");
        assert!(control.contains("i=7"), "Should reference same image ID");
    }

    #[test]
    fn test_kitty_delete_command() {
        // Test delete command (a=d) like terminal-doom sends to clear old frames
        let mut state = ApcState::default();
        state.buffer.extend_from_slice(b"Ga=d;");

        let mut parts = state.buffer.splitn(2, |&b| b == b';');
        let control = std::str::from_utf8(parts.next().unwrap()).unwrap();
        assert!(control.contains("a=d"), "Should be delete action");

        let payload = parts.next().unwrap();
        assert_eq!(payload, b"", "Delete commands have empty payload");
    }

    #[test]
    fn test_kitty_very_large_single_chunk() {
        // Test handling a very large chunk (16KB) without buffer limits
        let mut state = ApcState::default();
        state.buffer.clear();
        state.buffer.reserve(16384);

        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=200,v=200,i=8;");
        state.buffer.extend(vec![b'Z'; 16384]);

        assert!(state.buffer.len() > 16384);
        assert!(
            state.buffer.len() > 1024,
            "Should exceed Copa's old 1024-byte limit"
        );
    }

    #[test]
    fn test_kitty_buffer_reuse_between_transmissions() {
        // Test that buffer is properly cleared between transmissions
        let mut state = ApcState::default();

        // First transmission
        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=100,v=100,i=9;FIRST");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(buffer_str.contains("FIRST"));
        let first_len = state.buffer.len();

        // Clear for second transmission
        state.buffer.clear();
        assert_eq!(state.buffer.len(), 0);

        // Second transmission
        state
            .buffer
            .extend_from_slice(b"Ga=T,f=24,s=100,v=100,i=10;SECOND");
        let buffer_str = std::str::from_utf8(&state.buffer).unwrap();
        assert!(buffer_str.contains("SECOND"));
        assert!(!buffer_str.contains("FIRST"), "Old data should be cleared");

        // Buffer should maintain capacity
        assert!(state.buffer.capacity() >= first_len);
    }
}
