//! Parser for virtual terminal escape sequences.
//!
//! [`Parser`] implements [Paul Williams' ANSI parser state machine]. The state
//! machine doesn't assign meaning to the parsed data — that's the job of the
//! [`Perform`] implementer.
//!
//! Forked from Alacritty's VTE; previously the standalone `copa` crate. The
//! [`Perform`] trait keeps a single dispatch shape so the same state machine
//! drives the production [`Performer`], unit-test dispatchers, and external
//! consumers that need a raw escape-sequence parser (e.g. byte-stream
//! trackers) without pulling in a second VTE implementation.
//!
//! [Paul Williams' ANSI parser state machine]: https://vt100.net/emu/dec_ansi_parser
//! [`Performer`]: super::handler::Performer

#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]

use std::str;

mod params;

pub use params::{Params, ParamsIter};

const MAX_INTERMEDIATES: usize = 4;
const MAX_OSC_PARAMS: usize = 16;

/// Inline OSC byte capacity. Sized to absorb common OSCs (titles, color
/// queries, hyperlink URLs, kitty graphics control headers) without
/// allocation. Larger payloads (e.g. OSC 52 clipboard pastes) spill into
/// `OscBuffer::overflow`.
const OSC_FIXED_LEN: usize = 2048;

/// Parser for raw _VTE_ protocol which delegates actions to a [`Perform`].
#[derive(Default)]
pub struct Parser {
    state: State,
    intermediates: [u8; MAX_INTERMEDIATES],
    intermediate_idx: usize,
    params: Params,
    param: u16,
    osc_raw: OscBuffer,
    osc_params: [(usize, usize); MAX_OSC_PARAMS],
    osc_num_params: usize,
    ignoring: bool,
    partial_utf8: [u8; 4],
    partial_utf8_len: usize,
    /// Reused output buffer for [`simdutf::convert_utf8_to_utf32`]. Grows
    /// to fit the largest non-ASCII ground-state chunk seen so far; empty
    /// in steady state when sessions are pure ASCII.
    decode_buf: Vec<u32>,
    /// Bytes the parser has taken in the state it is in (see
    /// [`Parser::open_string`]): a string's since its introducer.
    string_len: usize,
}

/// A kind of sequence the input can stay inside for any length of it:
/// a string, which runs until a terminator (an image, a clipboard copy),
/// or never ends; or the part of a control or escape sequence before its
/// final byte, which takes any number of parameter digits, intermediates
/// and C0 controls (it acts on those as they come) until one arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringKind {
    Osc,
    /// A DCS whose payload goes to the handler (sixel, XTGETTCAP…).
    Dcs,
    /// A DCS the parser ignores the payload of (a malformed header).
    IgnoredDcs,
    Apc,
    Sos,
    Pm,
    /// A CSI before its final byte.
    Csi,
    /// A DCS right after its introducer (or C0 controls after it).
    DcsEntry,
    /// A DCS in its header's parameters.
    DcsParams,
    /// A DCS in its header's intermediates.
    DcsIntermediates,
    /// An ESC (and C0 controls after it).
    Escape,
    /// An ESC in its intermediates.
    EscapeIntermediates,
}

impl StringKind {
    /// Where the rest of a sequence of this kind, open before `bytes`,
    /// ends in them, as the parser ends it: `Some(i)` when `bytes[i..]` is
    /// what follows. A BEL (OSC, APC, SOS, PM), an 8-bit ST (a DCS) or a
    /// final byte is part of it; an ESC, CAN or SUB ends it and is parsed
    /// after it. A final byte that begins another sequence (an ESC's `[`,
    /// a DCS header's) goes on into it. None: it goes on past `bytes`
    /// (see [`rest`](Self::rest) for what it is there). Skipping a control
    /// or escape sequence's rest skips the C0 controls in it, which the
    /// parser would act on as they come.
    pub fn end(self, bytes: &[u8]) -> Option<usize> {
        self.rest(bytes).ok()
    }

    /// [`end`](Self::end), or the kind the sequence is at the end of
    /// `bytes` when it goes on past them: a DCS header that became the
    /// DCS's payload, an ESC that became a CSI. What to pass for the
    /// input after them.
    pub fn rest(self, bytes: &[u8]) -> Result<usize, StringKind> {
        if self.is_string() {
            return bytes
                .iter()
                .enumerate()
                .find_map(|(i, &b)| match (self, b) {
                    (_, 0x18 | 0x1A | 0x1B) => Some(i),
                    (Self::Osc | Self::Apc | Self::Sos | Self::Pm, 0x07) => Some(i + 1),
                    (Self::Dcs, 0x9C) => Some(i + 1),
                    _ => None,
                })
                .ok_or(self);
        }
        // Headers end as the parser's state table says: run it on a
        // parser of its own, acting on nothing.
        struct Inert;
        impl Perform for Inert {}
        let mut parser = Parser {
            state: self.state(),
            ..Parser::default()
        };
        for (i, &b) in bytes.iter().enumerate() {
            if matches!(b, 0x18 | 0x1A | 0x1B) {
                return Ok(i);
            }
            parser.change_state(&mut Inert, b);
            match StringKind::of(parser.state) {
                None => return Ok(i + 1),
                Some(kind) if kind.is_string() => {
                    return kind.rest(&bytes[i + 1..]).map(|j| i + 1 + j)
                }
                Some(_) => {}
            }
        }
        Err(StringKind::of(parser.state).unwrap_or(self))
    }

    /// One that runs until a terminator.
    fn is_string(self) -> bool {
        matches!(
            self,
            Self::Osc | Self::Dcs | Self::IgnoredDcs | Self::Apc | Self::Sos | Self::Pm
        )
    }

    fn of(state: State) -> Option<StringKind> {
        Some(match state {
            State::OscString => Self::Osc,
            State::DcsPassthrough => Self::Dcs,
            State::DcsIgnore => Self::IgnoredDcs,
            State::ApcString => Self::Apc,
            State::SosString => Self::Sos,
            State::PmString => Self::Pm,
            // Every CSI state ends on the same bytes: a final byte, or
            // CAN, SUB or ESC.
            State::CsiEntry
            | State::CsiParam
            | State::CsiIntermediate
            | State::CsiIgnore => Self::Csi,
            State::DcsEntry => Self::DcsEntry,
            State::DcsParam => Self::DcsParams,
            State::DcsIntermediate => Self::DcsIntermediates,
            State::Escape => Self::Escape,
            State::EscapeIntermediate => Self::EscapeIntermediates,
            State::Ground => return None,
        })
    }

    fn state(self) -> State {
        match self {
            Self::Osc => State::OscString,
            Self::Dcs => State::DcsPassthrough,
            Self::IgnoredDcs => State::DcsIgnore,
            Self::Apc => State::ApcString,
            Self::Sos => State::SosString,
            Self::Pm => State::PmString,
            Self::Csi => State::CsiIgnore,
            Self::DcsEntry => State::DcsEntry,
            Self::DcsParams => State::DcsParam,
            Self::DcsIntermediates => State::DcsIntermediate,
            Self::Escape => State::Escape,
            Self::EscapeIntermediates => State::EscapeIntermediate,
        }
    }
}

/// The string the parser is in the middle of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenString {
    pub kind: StringKind,
    /// Bytes it has taken: a string's since its introducer; a control or
    /// escape sequence's in the part it is in (its parameters, the C0
    /// controls after its ESC), which is where one runs on.
    pub len: usize,
}

/// OSC accumulator with a fixed-size inline buffer and a heap fallback.
///
/// The first `OSC_FIXED_LEN` bytes of any OSC sequence land in `fixed`
/// (zero allocation). On overflow, the populated prefix of `fixed` is copied
/// into `overflow` once and all subsequent writes go to the `Vec` only — so
/// at any moment a single backing slice holds the contiguous payload.
struct OscBuffer {
    fixed: [u8; OSC_FIXED_LEN],
    fixed_len: usize,
    overflow: Vec<u8>,
    /// The sequence outgrew [`MAX_OSC_BYTES`]: the rest is discarded
    /// and the sequence is not dispatched.
    overflowed: bool,
}

/// Longest OSC sequence the parser accumulates. OSC 1337 inline images
/// arrive as one whole base64 image and OSC 52 clipboards can be large
/// too, so the cap matches the APC one, while an unterminated `ESC ]`
/// can no longer grow the buffer until the process is killed.
const MAX_OSC_BYTES: usize = 64 * 1024 * 1024;

/// Heap capacity kept across sequences. One large paste or image must
/// not pin tens of megabytes for the rest of the session.
const OSC_RETAIN_BYTES: usize = 1024 * 1024;

impl Default for OscBuffer {
    fn default() -> Self {
        Self {
            fixed: [0; OSC_FIXED_LEN],
            fixed_len: 0,
            overflow: Vec::new(),
            overflowed: false,
        }
    }
}

impl OscBuffer {
    #[inline]
    fn len(&self) -> usize {
        if self.overflow.is_empty() {
            self.fixed_len
        } else {
            self.overflow.len()
        }
    }

    #[inline]
    fn push(&mut self, byte: u8) {
        if self.overflowed {
            return;
        }
        if self.overflow.is_empty() {
            if self.fixed_len < OSC_FIXED_LEN {
                self.fixed[self.fixed_len] = byte;
                self.fixed_len += 1;
                return;
            }
        } else if self.overflow.len() >= MAX_OSC_BYTES {
            self.overflowed = true;
            return;
        }
        if self.overflow.is_empty() {
            // Spill: promote the current contents to the heap once, then
            // append. After this point, `overflow.len() >= OSC_FIXED_LEN`,
            // so the `is_empty()` check above stays false until `clear`.
            self.overflow
                .extend_from_slice(&self.fixed[..self.fixed_len]);
        }
        self.overflow.push(byte);
    }

    /// Bulk append, equivalent to pushing every byte: fills the fixed
    /// buffer when the slice fits, otherwise spills to the heap once
    /// and appends there (same final contents as per-byte pushes; the
    /// stale `fixed_len` is never read while `overflow` is non-empty).
    #[inline]
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.overflowed {
            return;
        }
        if self.len() + bytes.len() > MAX_OSC_BYTES {
            // Checked before any spill so an oversized run never
            // allocates. Storage stays where it was; `slice` keeps
            // working on the recorded param bounds.
            self.overflowed = true;
            return;
        }
        if self.overflow.is_empty() {
            let fits = OSC_FIXED_LEN - self.fixed_len;
            if bytes.len() <= fits {
                self.fixed[self.fixed_len..self.fixed_len + bytes.len()]
                    .copy_from_slice(bytes);
                self.fixed_len += bytes.len();
                return;
            }
            self.overflow
                .extend_from_slice(&self.fixed[..self.fixed_len]);
        }
        self.overflow.extend_from_slice(bytes);
    }

    #[inline]
    fn slice(&self, start: usize, end: usize) -> &[u8] {
        if self.overflow.is_empty() {
            &self.fixed[start..end]
        } else {
            &self.overflow[start..end]
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.fixed_len = 0;
        self.overflowed = false;
        super::clear_or_release(&mut self.overflow, OSC_RETAIN_BYTES);
    }
}

impl Parser {
    /// Create a new parser in the ground state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the parser is between sequences: in the ground state, with
    /// no part of a UTF-8 character waiting for the rest. Input fed from
    /// here on parses the same in a fresh parser, which is what makes this
    /// a point to checkpoint a terminal at (its state as VT bytes, then
    /// the input after this point fed to a fresh parser).
    #[inline]
    pub fn is_ground(&self) -> bool {
        self.state == State::Ground && self.partial_utf8_len == 0
    }

    /// The sequence the input so far ends in, if it ends in one: a string
    /// (OSC, DCS, APC, SOS or PM), or a control or escape sequence before
    /// its final byte ([`StringKind`]), any of which input can stay inside
    /// for any length of it. Not half a UTF-8 character, which ends within
    /// three bytes.
    pub fn open_string(&self) -> Option<OpenString> {
        Some(OpenString {
            kind: StringKind::of(self.state)?,
            len: self.string_len,
        })
    }

    /// Drop the sequence the parser is in ([`open_string`](Self::open_string))
    /// without acting on what is still to act on: back between
    /// sequences. The parser's own part; see `Processor::abort_string` for
    /// the performer's. The rest of it, still to come, is the caller's to
    /// skip ([`StringKind::rest`]): parsed from here it is text.
    pub fn abort_string(&mut self) -> Option<StringKind> {
        let kind = self.open_string()?.kind;
        self.osc_raw.clear();
        self.osc_num_params = 0;
        self.reset_params();
        self.string_len = 0;
        self.state = State::Ground;
        Some(kind)
    }

    #[inline]
    fn params(&self) -> &Params {
        &self.params
    }

    #[inline]
    fn intermediates(&self) -> &[u8] {
        &self.intermediates[..self.intermediate_idx]
    }

    /// Advance the parser state.
    ///
    /// Requires a [`Perform`] implementation to handle the triggered actions.
    #[inline]
    pub fn advance<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        let mut i = 0;

        // Handle partial codepoints from previous calls to `advance`.
        if self.partial_utf8_len != 0 {
            i += self.advance_partial_utf8(performer, bytes);
        }

        while i != bytes.len() {
            match self.state {
                State::Ground => {
                    let start = i;
                    i += self.advance_ground_fused(performer, &bytes[i..]);
                    // Left in a sequence: what it has taken, as the arm
                    // below counts it. (A string or DCS, nothing: the fast
                    // path stops as one begins.)
                    match self.state {
                        State::Ground => {}
                        State::CsiEntry
                        | State::CsiParam
                        | State::CsiIntermediate
                        | State::CsiIgnore
                        | State::Escape
                        | State::EscapeIntermediate => {
                            let esc = start + self.string_len;
                            self.string_len = self.taken_inline(&bytes[esc..i]);
                        }
                        _ => self.string_len = 0,
                    }
                }
                State::CsiParam => {
                    i += self.advance_csi_param_run(performer, &bytes[i..]);
                }
                State::OscString => {
                    let n = self.advance_osc_string_run(performer, &bytes[i..]);
                    self.count_string(State::OscString, n);
                    i += n;
                }
                State::ApcString => {
                    let n = self.advance_apc_string_run(performer, &bytes[i..]);
                    self.count_string(State::ApcString, n);
                    i += n;
                }
                State::SosString => {
                    let n = self.advance_sos_string_run(performer, &bytes[i..]);
                    self.count_string(State::SosString, n);
                    i += n;
                }
                State::PmString => {
                    let n = self.advance_pm_string_run(performer, &bytes[i..]);
                    self.count_string(State::PmString, n);
                    i += n;
                }
                State::DcsPassthrough => {
                    let n = self.advance_dcs_passthrough_run(performer, &bytes[i..]);
                    self.count_string(State::DcsPassthrough, n);
                    i += n;
                }
                was => {
                    // Inlining it results in worse codegen.
                    let byte = bytes[i];
                    self.change_state(performer, byte);
                    i += 1;
                    // Every state begins here, a string from its introducer.
                    if self.state == was {
                        self.string_len += 1;
                    } else {
                        self.string_len = 0;
                    }
                }
            }
        }
    }

    /// The bytes a sequence the fast path began at `bytes[0]` (an ESC) and
    /// left open after them has taken in the state it is in, as `advance`
    /// counts them: one for each byte that kept the state, none for the
    /// one that entered it.
    #[cold]
    fn taken_inline(&self, bytes: &[u8]) -> usize {
        match self.state {
            // From where the state began, after the `[`: a parameter's
            // first byte (or a private marker's), an intermediate's.
            // (Before that, C0 controls keep `CsiEntry`.)
            State::CsiEntry | State::CsiParam | State::CsiIntermediate => {
                let open = bytes.iter().position(|&b| b == b'[').map_or(0, |p| p + 1);
                let after = &bytes[open..];
                let entered = match self.state {
                    State::CsiEntry => return after.len(),
                    State::CsiParam => {
                        after.iter().position(|b| (b'0'..=b'?').contains(b))
                    }
                    _ => after.iter().position(|b| (0x20..=0x2F).contains(b)),
                };
                entered.map_or(0, |e| after.len() - e - 1)
            }
            // Where the input ran out after an ESC: as the generic loop
            // would have counted, on a parser of its own acting on nothing.
            State::Escape | State::EscapeIntermediate | State::CsiIgnore => {
                struct Inert;
                impl Perform for Inert {}
                let mut parser = Parser {
                    state: State::Escape,
                    ..Parser::default()
                };
                let mut len = 0;
                for &b in &bytes[1..] {
                    let was = parser.state;
                    parser.change_state(&mut Inert, b);
                    len = if parser.state == was { len + 1 } else { 0 };
                }
                len
            }
            _ => 0,
        }
    }

    /// `n` more bytes of input, taken in string state `state`: counted if
    /// they didn't end it; if they did, the last one began the state the
    /// parser is in now (an ESC, the ST's), which has taken none yet.
    #[inline(always)]
    fn count_string(&mut self, state: State, n: usize) {
        if self.state == state {
            self.string_len += n;
        } else {
            self.string_len = 0;
        }
    }

    /// The previous `advance`, the oracle for `fastpath_tests`.
    #[cfg(test)]
    fn advance_reference<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        let mut i = 0;
        if self.partial_utf8_len != 0 {
            i += self.advance_partial_utf8(performer, bytes);
        }
        while i != bytes.len() {
            match self.state {
                State::Ground => i += self.advance_ground(performer, &bytes[i..]),
                State::CsiParam => {
                    i += self.advance_csi_param_run(performer, &bytes[i..])
                }
                State::OscString => {
                    let n = self.advance_osc_string_run(performer, &bytes[i..]);
                    self.count_string(State::OscString, n);
                    i += n;
                }
                State::ApcString => {
                    let n = self.advance_apc_string_run(performer, &bytes[i..]);
                    self.count_string(State::ApcString, n);
                    i += n;
                }
                State::SosString => {
                    let n = self.advance_sos_string_run(performer, &bytes[i..]);
                    self.count_string(State::SosString, n);
                    i += n;
                }
                State::PmString => {
                    let n = self.advance_pm_string_run(performer, &bytes[i..]);
                    self.count_string(State::PmString, n);
                    i += n;
                }
                State::DcsPassthrough => {
                    let n = self.advance_dcs_passthrough_run(performer, &bytes[i..]);
                    self.count_string(State::DcsPassthrough, n);
                    i += n;
                }
                was => {
                    let byte = bytes[i];
                    self.change_state(performer, byte);
                    i += 1;
                    if self.state == was {
                        self.string_len += 1;
                    } else {
                        self.string_len = 0;
                    }
                }
            }
        }
    }

    /// Ground state, including escapes that return to ground, without
    /// going back through `advance`.
    #[inline]
    fn advance_ground_fused<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let mut i = 0;
        while i < bytes.len() {
            let n = find_non_printable(&bytes[i..]);
            if n != 0 {
                // SAFETY: every byte in 0x20..=0x7E is valid 1-byte UTF-8.
                let chunk = unsafe { str::from_utf8_unchecked(&bytes[i..i + n]) };
                performer.print_str(chunk);
                i += n;
                if i == bytes.len() {
                    break;
                }
            }

            let byte = bytes[i];
            if byte == 0x1B {
                // Where it began, until `advance` counts what it took if it
                // is left open (see `open_string`).
                self.string_len = i;
                self.reset_params();
                if bytes.get(i + 1) == Some(&b'[') {
                    self.state = State::CsiEntry;
                    i += 2;
                    i += self.advance_csi_fast(performer, &bytes[i..]);
                } else {
                    self.state = State::Escape;
                    i += 1;
                    i += self.advance_escape_inline(performer, &bytes[i..]);
                }
                if self.state != State::Ground {
                    return i;
                }
            } else if byte < 0x80 {
                performer.execute(byte);
                i += 1;
            } else if let Some(n) = single_codepoint_before_esc(&bytes[i..]) {
                let cp = utf8_decode_valid(&bytes[i..i + n]);
                if (0x80..=0x9F).contains(&cp) {
                    performer.execute(cp as u8);
                } else {
                    performer.print_codepoints(&[cp]);
                }
                i += n;
            } else {
                match memchr::memchr(0x1B, &bytes[i..]) {
                    Some(n) => {
                        self.ground_dispatch(performer, &bytes[i..i + n]);
                        i += n;
                    }
                    None => {
                        return i + self.advance_ground_no_esc(performer, &bytes[i..])
                    }
                }
            }
        }
        i
    }

    /// `Escape` and `EscapeIntermediate` through the per-byte handlers;
    /// stops at any other state.
    #[inline(never)]
    fn advance_escape_inline<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let mut i = 0;
        while i < bytes.len() {
            match self.state {
                State::Escape => {
                    let byte = bytes[i];
                    i += 1;
                    if byte == b'[' {
                        self.reset_params();
                        self.state = State::CsiEntry;
                        i += self.advance_csi_fast(performer, &bytes[i..]);
                    } else {
                        self.advance_esc(performer, byte);
                    }
                }
                State::EscapeIntermediate => {
                    self.advance_esc_intermediate(performer, bytes[i]);
                    i += 1;
                }
                _ => break,
            }
        }
        i
    }

    /// `CsiEntry`, `CsiParam` and `CsiIntermediate` with the same
    /// transitions as the per-byte handlers. Any other byte stops the loop
    /// with the state written back for the generic machine.
    #[inline(always)]
    fn advance_csi_fast<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        let mut state = self.state;
        let mut param = self.param;
        let mut full = self.params.is_full();
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            match byte {
                0x30..=0x39 if state != State::CsiIntermediate => {
                    if full {
                        self.ignoring = true;
                    } else {
                        param = param
                            .saturating_mul(10)
                            .saturating_add((byte - b'0') as u16);
                    }
                    state = State::CsiParam;
                }
                0x3B if state != State::CsiIntermediate => {
                    if full {
                        self.ignoring = true;
                    } else {
                        self.params.push(param);
                        param = 0;
                        full = self.params.is_full();
                    }
                    state = State::CsiParam;
                }
                0x3A if state != State::CsiIntermediate => {
                    if full {
                        self.ignoring = true;
                    } else {
                        self.params.extend(param);
                        param = 0;
                        full = self.params.is_full();
                    }
                    state = State::CsiParam;
                }
                0x3C..=0x3F if state == State::CsiEntry => {
                    self.action_collect(byte);
                    state = State::CsiParam;
                }
                0x20..=0x2F => {
                    self.action_collect(byte);
                    state = State::CsiIntermediate;
                }
                0x40..=0x7E => {
                    self.param = param;
                    self.action_csi_dispatch(performer, byte);
                    return i + 1;
                }
                0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
                0x7F => (),
                _ => break,
            }
            i += 1;
        }
        self.state = state;
        self.param = param;
        i
    }

    /// Consume a run of bytes while in `CsiParam`, accumulating digit
    /// sub-runs into a local instead of paying the state dispatch and the
    /// `self.param` load/store per byte. Any byte outside the param set
    /// falls through to the generic per-byte path.
    fn advance_csi_param_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            match byte {
                0x30..=0x39 => {
                    if self.params.is_full() {
                        self.ignoring = true;
                        i += 1;
                    } else {
                        let mut param = self.param;
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            param = param
                                .saturating_mul(10)
                                .saturating_add((bytes[i] - b'0') as u16);
                            i += 1;
                        }
                        self.param = param;
                    }
                }
                0x3A => {
                    self.action_subparam();
                    i += 1;
                }
                0x3B => {
                    self.action_param();
                    i += 1;
                }
                _ => {
                    self.advance_csi_param(performer, byte);
                    i += 1;
                    if self.state != State::CsiParam {
                        // That byte began the state it is in now.
                        self.string_len = 0;
                        return i;
                    }
                }
            }
        }
        // Still in it, the input run out: counted (see `open_string`).
        self.string_len += i;
        i
    }

    #[inline(always)]
    fn change_state<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match self.state {
            State::CsiEntry => self.advance_csi_entry(performer, byte),
            State::CsiIgnore => self.advance_csi_ignore(performer, byte),
            State::CsiIntermediate => self.advance_csi_intermediate(performer, byte),
            State::CsiParam => self.advance_csi_param(performer, byte),
            State::DcsEntry => self.advance_dcs_entry(performer, byte),
            State::DcsIgnore => self.anywhere(performer, byte),
            State::DcsIntermediate => self.advance_dcs_intermediate(performer, byte),
            State::DcsParam => self.advance_dcs_param(performer, byte),
            State::DcsPassthrough => self.advance_dcs_passthrough(performer, byte),
            State::Escape => self.advance_esc(performer, byte),
            State::EscapeIntermediate => self.advance_esc_intermediate(performer, byte),
            State::OscString => self.advance_osc_string(performer, byte),
            State::SosString => self.advance_sos_string(performer, byte),
            State::ApcString => self.advance_apc_string(performer, byte),
            State::PmString => self.advance_pm_string(performer, byte),
            State::Ground => unreachable!(),
        }
    }

    #[inline(always)]
    fn advance_csi_entry<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::CsiIntermediate
            }
            0x30..=0x39 => {
                self.action_paramnext(byte);
                self.state = State::CsiParam
            }
            0x3A => {
                self.action_subparam();
                self.state = State::CsiParam
            }
            0x3B => {
                self.action_param();
                self.state = State::CsiParam
            }
            0x3C..=0x3F => {
                self.action_collect(byte);
                self.state = State::CsiParam
            }
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_csi_ignore<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x3F => (),
            0x40..=0x7E => self.state = State::Ground,
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_csi_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x3F => self.state = State::CsiIgnore,
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_csi_param<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::CsiIntermediate
            }
            0x30..=0x39 => self.action_paramnext(byte),
            0x3A => self.action_subparam(),
            0x3B => self.action_param(),
            0x3C..=0x3F => self.state = State::CsiIgnore,
            0x40..=0x7E => self.action_csi_dispatch(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_entry<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::DcsIntermediate
            }
            0x30..=0x39 => {
                self.action_paramnext(byte);
                self.state = State::DcsParam
            }
            0x3A => {
                self.action_subparam();
                self.state = State::DcsParam
            }
            0x3B => {
                self.action_param();
                self.state = State::DcsParam
            }
            0x3C..=0x3F => {
                self.action_collect(byte);
                self.state = State::DcsParam
            }
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x3F => self.state = State::DcsIgnore,
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_param<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::DcsIntermediate
            }
            0x30..=0x39 => self.action_paramnext(byte),
            0x3A => self.action_subparam(),
            0x3B => self.action_param(),
            0x3C..=0x3F => self.state = State::DcsIgnore,
            0x40..=0x7E => self.action_hook(performer, byte),
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    fn advance_dcs_passthrough<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x7E => performer.put(byte),
            0x18 | 0x1A => {
                performer.unhook();
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => {
                performer.unhook();
                self.reset_params();
                self.state = State::Escape
            }
            0x7F => (),
            0x9C => {
                performer.unhook();
                self.state = State::Ground
            }
            _ => (),
        }
    }

    #[inline(always)]
    fn advance_esc<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => {
                self.action_collect(byte);
                self.state = State::EscapeIntermediate
            }
            0x30..=0x4F => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            0x50 => {
                self.reset_params();
                self.state = State::DcsEntry
            }
            0x51..=0x57 => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            0x58 => {
                performer.sos_start();
                self.state = State::SosString
            }
            0x59..=0x5A => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            0x5B => {
                self.reset_params();
                self.state = State::CsiEntry
            }
            0x5C => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            0x5D => {
                // `osc_end` already clears state at the end of every OSC, so the
                // buffer is guaranteed empty when re-entering OSC state.
                self.state = State::OscString
            }
            0x5E => {
                performer.pm_start();
                self.state = State::PmString
            }
            0x5F => {
                performer.apc_start();
                self.state = State::ApcString
            }
            0x60..=0x7E => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            // Anywhere.
            0x18 | 0x1A => {
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => (),
            _ => (),
        }
    }

    #[inline(always)]
    fn advance_esc_intermediate<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x17 | 0x19 | 0x1C..=0x1F => performer.execute(byte),
            0x20..=0x2F => self.action_collect(byte),
            0x30..=0x7E => {
                performer.esc_dispatch(self.intermediates(), self.ignoring, byte);
                self.state = State::Ground
            }
            0x7F => (),
            _ => self.anywhere(performer, byte),
        }
    }

    #[inline(always)]
    /// Consume a run of bytes while in `OscString`: the payload span up
    /// to the next control byte or param separator is appended in one
    /// `extend_from_slice` instead of paying two state dispatches and a
    /// `Vec::push` per byte (OSC 52 payloads are megabytes of base64).
    /// The boundary byte goes through the per-byte state machine, which
    /// stays the single source of truth for semantics.
    fn advance_osc_string_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let n = find_osc_boundary(bytes);
        if n != 0 {
            self.osc_raw.extend_from_slice(&bytes[..n]);
        }
        if n == bytes.len() {
            return n;
        }
        self.advance_osc_string(performer, bytes[n]);
        n + 1
    }

    /// Same shape for `ApcString` (kitty graphics payloads).
    fn advance_apc_string_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let n = find_string_c0(bytes);
        if n != 0 {
            performer.apc_put_slice(&bytes[..n]);
        }
        if n == bytes.len() {
            return n;
        }
        self.advance_apc_string(performer, bytes[n]);
        n + 1
    }

    /// Same shape for `SosString`.
    fn advance_sos_string_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let n = find_string_c0(bytes);
        if n != 0 {
            performer.sos_put_slice(&bytes[..n]);
        }
        if n == bytes.len() {
            return n;
        }
        self.advance_sos_string(performer, bytes[n]);
        n + 1
    }

    /// Same shape for `PmString`.
    fn advance_pm_string_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let n = find_string_c0(bytes);
        if n != 0 {
            performer.pm_put_slice(&bytes[..n]);
        }
        if n == bytes.len() {
            return n;
        }
        self.advance_pm_string(performer, bytes[n]);
        n + 1
    }

    /// Same shape for `DcsPassthrough` (sixel payloads). The put class
    /// here includes most C0 bytes and stops at 0x7F, so it has its own
    /// boundary scan.
    fn advance_dcs_passthrough_run<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let n = find_dcs_boundary(bytes);
        if n != 0 {
            performer.put_slice(&bytes[..n]);
        }
        if n == bytes.len() {
            return n;
        }
        self.advance_dcs_passthrough(performer, bytes[n]);
        n + 1
    }

    fn advance_osc_string<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1C..=0x1F => (),
            0x07 => {
                self.osc_end(performer, byte);
                self.state = State::Ground
            }
            0x18 | 0x1A => {
                self.osc_end(performer, byte);
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => {
                self.osc_end(performer, byte);
                self.reset_params();
                self.state = State::Escape
            }
            0x3B => self.action_osc_put_param(),
            _ => self.action_osc_put(byte),
        }
    }

    #[inline(always)]
    fn advance_apc_string<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        // Bytes stream straight through to `performer.apc_put`; the Performer
        // owns its own accumulation buffer (`apc_state.buffer`) and parses
        // kitty-style headers from there. The parser keeps no APC state.
        match byte {
            0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1C..=0x1F => (), // Ignore control bytes
            0x07 => {
                // Bell-terminated APC.
                performer.apc_end();
                self.state = State::Ground;
            }
            0x18 | 0x1A => {
                // C0 termination (CAN or SUB).
                performer.apc_put(byte);
                performer.apc_end();
                performer.execute(byte);
                self.state = State::Ground;
            }
            0x1B => {
                // Start of ST termination (`\x1b\`).
                performer.apc_end();
                self.state = State::Escape;
            }
            0x20..=0xFF => performer.apc_put(byte),
        }
    }

    #[inline(always)]
    fn advance_sos_string<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x07 => {
                performer.sos_end();
                self.state = State::Ground
            }
            0x18 | 0x1A => {
                performer.sos_end();
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => {
                performer.sos_end();
                self.state = State::Escape
            }
            0x20..=0xFF => performer.sos_put(byte),
            // Ignore all other control bytes.
            _ => (),
        }
    }

    #[inline(always)]
    fn advance_pm_string<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x07 => {
                performer.pm_end();
                self.state = State::Ground
            }
            0x18 | 0x1A => {
                performer.pm_end();
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => {
                performer.pm_end();
                self.state = State::Escape
            }
            0x20..=0xFF => performer.pm_put(byte),
            // Ignore all other control bytes.
            _ => (),
        }
    }

    #[inline(always)]
    fn anywhere<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        match byte {
            0x18 | 0x1A => {
                performer.execute(byte);
                self.state = State::Ground
            }
            0x1B => {
                self.reset_params();
                self.state = State::Escape
            }
            _ => (),
        }
    }

    #[inline]
    fn action_csi_dispatch<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
        }
        performer.csi_dispatch(
            self.params(),
            self.intermediates(),
            self.ignoring,
            byte as char,
        );

        self.state = State::Ground
    }

    #[inline]
    fn action_hook<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
        }
        performer.hook(
            self.params(),
            self.intermediates(),
            self.ignoring,
            byte as char,
        );
        self.state = State::DcsPassthrough;
    }

    #[inline]
    fn action_collect(&mut self, byte: u8) {
        if self.intermediate_idx == MAX_INTERMEDIATES {
            self.ignoring = true;
        } else {
            self.intermediates[self.intermediate_idx] = byte;
            self.intermediate_idx += 1;
        }
    }

    /// Advance to the next subparameter.
    #[inline]
    fn action_subparam(&mut self) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.extend(self.param);
            self.param = 0;
        }
    }

    /// Advance to the next parameter.
    #[inline]
    fn action_param(&mut self) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            self.params.push(self.param);
            self.param = 0;
        }
    }

    /// Advance inside the parameter without terminating it.
    #[inline]
    fn action_paramnext(&mut self, byte: u8) {
        if self.params.is_full() {
            self.ignoring = true;
        } else {
            // Continue collecting bytes into param.
            self.param = self.param.saturating_mul(10);
            self.param = self.param.saturating_add((byte - b'0') as u16);
        }
    }

    /// Add OSC param separator.
    #[inline]
    fn action_osc_put_param(&mut self) {
        if self.osc_payload_is_verbatim() {
            self.osc_raw.push(b';');
            return;
        }
        self.push_osc_param();
    }

    #[inline]
    fn osc_payload_is_verbatim(&self) -> bool {
        let param = |i: usize| {
            let (start, end) = self.osc_params[i];
            self.osc_raw.slice(start, end)
        };
        match self.osc_num_params {
            1 => matches!(param(0), b"0" | b"2" | b"7"),
            2 => match param(0) {
                b"8" => true,
                b"9" => param(1) != b"4",
                _ => false,
            },
            3 => param(0) == b"777" && param(1) == b"notify",
            _ => false,
        }
    }

    #[inline]
    fn push_osc_param(&mut self) {
        let idx = self.osc_raw.len();

        let param_idx = self.osc_num_params;
        match param_idx {
            // First param is special - 0 to current byte index.
            0 => self.osc_params[param_idx] = (0, idx),

            // Only process up to MAX_OSC_PARAMS.
            MAX_OSC_PARAMS => return,

            // All other params depend on previous indexing.
            _ => {
                let prev = self.osc_params[param_idx - 1];
                let begin = prev.1;
                self.osc_params[param_idx] = (begin, idx);
            }
        }

        self.osc_num_params += 1;
    }

    #[inline(always)]
    fn action_osc_put(&mut self, byte: u8) {
        self.osc_raw.push(byte);
    }

    fn osc_end<P: Perform>(&mut self, performer: &mut P, byte: u8) {
        if self.osc_raw.overflowed {
            log::warn!("discarding OSC sequence over {MAX_OSC_BYTES} bytes");
        } else {
            self.push_osc_param();
            self.osc_dispatch(performer, byte);
        }
        self.osc_raw.clear();
        self.osc_num_params = 0;
    }

    /// Reset escape sequence parameters and intermediates.
    #[inline]
    fn reset_params(&mut self) {
        self.intermediate_idx = 0;
        self.ignoring = false;
        self.param = 0;

        self.params.clear();
    }

    /// Separate method for osc_dispatch that borrows self as read-only.
    ///
    /// The aliasing is needed here for multiple slices into self.osc_raw.
    #[inline]
    fn osc_dispatch<P: Perform>(&self, performer: &mut P, byte: u8) {
        let mut slices: [&[u8]; MAX_OSC_PARAMS] = [&[]; MAX_OSC_PARAMS];
        for (slice, &(start, end)) in slices
            .iter_mut()
            .zip(self.osc_params.iter())
            .take(self.osc_num_params)
        {
            *slice = self.osc_raw.slice(start, end);
        }
        performer.osc_dispatch(&slices[..self.osc_num_params], byte == 0x07);
    }

    /// The previous ground handler, used by `advance_reference`.
    #[cfg(test)]
    #[inline]
    fn advance_ground<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) -> usize {
        // Find the next escape character.
        let num_bytes = bytes.len();
        let plain_chars = memchr::memchr(0x1B, bytes).unwrap_or(num_bytes);

        // If the next character is ESC, just process it and short-circuit.
        if plain_chars == 0 {
            self.state = State::Escape;
            self.string_len = 0;
            self.reset_params();
            return 1;
        }

        let has_trailing_esc = plain_chars < num_bytes;
        let prefix = &bytes[..plain_chars];

        // No ESC follows: peel any valid-so-far partial UTF-8 sequence off
        // the tail and stash it for the next call. With a trailing ESC, any
        // partial bytes before the ESC are pre-ESC garbage and get U+FFFD-
        // replaced by the MSP-aware decode loop instead.
        let process_len = if has_trailing_esc {
            plain_chars
        } else {
            trim_valid_partial_utf8(prefix)
        };

        self.ground_dispatch(performer, &prefix[..process_len]);

        if process_len < plain_chars {
            // Stash truncated bytes for the next call.
            let partial = &prefix[process_len..];
            let dst_start = self.partial_utf8_len;
            let dst_end = dst_start + partial.len();
            self.partial_utf8[dst_start..dst_end].copy_from_slice(partial);
            self.partial_utf8_len = dst_end;
            return num_bytes;
        }

        if has_trailing_esc {
            self.state = State::Escape;
            self.string_len = 0;
            self.reset_params();
            plain_chars + 1
        } else {
            num_bytes
        }
    }

    /// Ground bytes without ESC; a trailing partial UTF-8 sequence is
    /// stashed for the next call.
    #[inline]
    fn advance_ground_no_esc<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        let process_len = trim_valid_partial_utf8(bytes);
        self.ground_dispatch(performer, &bytes[..process_len]);

        if process_len < bytes.len() {
            let partial = &bytes[process_len..];
            let dst_start = self.partial_utf8_len;
            let dst_end = dst_start + partial.len();
            self.partial_utf8[dst_start..dst_end].copy_from_slice(partial);
            self.partial_utf8_len = dst_end;
        }
        bytes.len()
    }

    /// Advance the parser while processing a partial utf8 codepoint.
    #[inline]
    fn advance_partial_utf8<P: Perform>(
        &mut self,
        performer: &mut P,
        bytes: &[u8],
    ) -> usize {
        // Try to copy up to 3 more characters, to ensure the codepoint is complete.
        let old_bytes = self.partial_utf8_len;
        let to_copy = bytes.len().min(self.partial_utf8.len() - old_bytes);
        self.partial_utf8[old_bytes..old_bytes + to_copy]
            .copy_from_slice(&bytes[..to_copy]);
        self.partial_utf8_len += to_copy;

        // Parse the unicode character.
        match crate::simd_utf8::validate(&self.partial_utf8[..self.partial_utf8_len]) {
            // If the entire buffer is valid, use the first character and continue parsing.
            Ok(parsed) => {
                // SAFETY: `partial_utf8_len >= 1` (caller guarantee) and `parsed`
                // is the validated UTF-8 view of those bytes, so it has at least
                // one character.
                let c = unsafe { parsed.chars().next().unwrap_unchecked() };
                performer.print(c);

                self.partial_utf8_len = 0;
                c.len_utf8() - old_bytes
            }
            Err(err) => {
                let valid_bytes = err.valid_up_to();

                // If we have any valid bytes, that means we partially copied another
                // utf8 character into `partial_utf8`. Only the first character is
                // ours to print here; whatever follows it goes back to the main
                // loop, so the bytes consumed are the first character's, not every
                // valid byte. Consuming them all dropped the characters between the
                // completed one and the next partial sequence.
                if valid_bytes > 0 {
                    // SAFETY: `valid_bytes > 0` and the slice up to `valid_bytes` was
                    // reported as valid UTF-8, so it contains at least one full
                    // character.
                    let c = unsafe {
                        let parsed =
                            str::from_utf8_unchecked(&self.partial_utf8[..valid_bytes]);
                        parsed.chars().next().unwrap_unchecked()
                    };

                    performer.print(c);

                    self.partial_utf8_len = 0;
                    return c.len_utf8() - old_bytes;
                }

                match err.error_len() {
                    // If the partial character was also invalid, emit the replacement
                    // character.
                    Some(invalid_len) => {
                        performer.print('�');

                        self.partial_utf8_len = 0;
                        invalid_len - old_bytes
                    }
                    // If the character still isn't complete, wait for more data.
                    None => to_copy,
                }
            }
        }
    }

    /// Handle ground dispatch of print/execute for a (possibly invalid)
    /// UTF-8 byte slice.
    ///
    /// Three batched paths:
    /// - ASCII printable runs (`0x20..=0x7E`) → one [`Perform::print_str`].
    /// - ASCII control bytes (`0x00..=0x1F`, `0x7F`) → [`Perform::execute`].
    /// - Runs containing multi-byte UTF-8 → SIMD-decoded in chunks via
    ///   `simdutf::convert_utf8_to_utf32_with_errors` into
    ///   [`Self::decode_buf`] with inline Maximal-Subpart U+FFFD
    ///   replacement, then dispatched as [`Perform::print_codepoints`]
    ///   runs (controls split out as individual `execute` in codepoint
    ///   space).
    #[inline]
    fn ground_dispatch<P: Perform>(&mut self, performer: &mut P, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];

            if (0x20..=0x7E).contains(&b) {
                let end = i + find_non_printable(&bytes[i..]);
                // SAFETY: every byte in 0x20..=0x7E is valid 1-byte UTF-8.
                let chunk = unsafe { std::str::from_utf8_unchecked(&bytes[i..end]) };
                performer.print_str(chunk);
                i = end;
            } else if b < 0x80 {
                performer.execute(b);
                i += 1;
            } else if (0x80..=0x9F).contains(&b) {
                // Bare C1 control byte: any properly-encoded UTF-8 sequence
                // starts with `C2..=F4`, so a leading byte in `80..=9F` is
                // by definition standalone. Some legacy protocols emit C1
                // controls as raw bytes — dispatch as `execute` rather
                // than U+FFFD-replacing them.
                performer.execute(b);
                i += 1;
            } else {
                // Multi-byte UTF-8 run. ASCII decodes to itself (ESC never
                // reaches here), so one simdutf call covers a mixed chunk;
                // controls split out in codepoint space after decode.
                let mut end = (i + DECODE_CHUNK).min(bytes.len());
                if end < bytes.len() {
                    let start = end;
                    while end > i && (bytes[end] & 0xC0) == 0x80 {
                        end -= 1;
                    }
                    if end == i {
                        end = start;
                    }
                }
                self.decode_codepoints(&bytes[i..end]);
                Self::dispatch_codepoints(performer, &self.decode_buf);
                i = end;
            }
        }
    }

    /// Scalar transcode. Used for every input on wasm, where the
    /// C++-backed `simdutf` cannot build, and for short runs everywhere
    /// else, where the out-of-line simdutf call costs more than the
    /// decode itself. Same contract as the SIMD path below: each invalid
    /// maximal subpart becomes one U+FFFD, except a lone C1 byte, which
    /// keeps its execute semantics through decode.
    #[inline]
    fn decode_codepoints_scalar(&mut self, src: &[u8]) {
        self.decode_buf.clear();
        self.decode_buf.reserve(src.len());

        let mut consumed = 0;
        while consumed < src.len() {
            match std::str::from_utf8(&src[consumed..]) {
                Ok(valid) => {
                    self.decode_buf.extend(valid.chars().map(|c| c as u32));
                    return;
                }
                Err(err) => {
                    let end = consumed + err.valid_up_to();
                    // SAFETY: the validator just confirmed this prefix.
                    let valid =
                        unsafe { std::str::from_utf8_unchecked(&src[consumed..end]) };
                    self.decode_buf.extend(valid.chars().map(|c| c as u32));

                    let subpart = maximal_subpart(&src[end..]);
                    if subpart == 1 && (0x80..=0x9F).contains(&src[end]) {
                        self.decode_buf.push(src[end] as u32);
                    } else {
                        self.decode_buf.push(0xFFFD);
                    }
                    consumed = end + subpart;
                }
            }
        }
    }

    /// Transcode a UTF-8 byte slice into [`Self::decode_buf`] as `u32`
    /// codepoints. SGR-dense streams produce a ground run of one glyph
    /// between escapes, where the FFI call into simdutf costs more than
    /// decoding in place, so short runs (and all of wasm, where simdutf
    /// cannot build) go scalar.
    #[inline]
    fn decode_codepoints(&mut self, src: &[u8]) {
        #[cfg(not(target_arch = "wasm32"))]
        if src.len() >= SIMD_DECODE_MIN {
            return self.decode_codepoints_simd(src);
        }
        self.decode_codepoints_scalar(src)
    }

    /// SIMD-transcode a UTF-8 byte slice into [`Self::decode_buf`] as `u32`
    /// codepoints, replacing each invalid UTF-8 maximal subpart with one
    /// U+FFFD inline (W3C/Unicode "Substitution of Maximal Subparts").
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn decode_codepoints_simd(&mut self, src: &[u8]) {
        self.decode_buf.clear();
        // Worst case: 1 codepoint per source byte. Reserve up-front so the
        // raw pointer writes simdutf does are always in-bounds.
        self.decode_buf.reserve(src.len());

        let mut consumed = 0;
        while consumed < src.len() {
            // SAFETY:
            //  - `src.as_ptr().add(consumed)` is a valid pointer into `src`
            //    (consumed < src.len()).
            //  - `decode_buf` has capacity `src.len()` and currently holds
            //    `decode_buf.len()` items; remaining slots ≥ remaining
            //    source bytes ≥ codepoints simdutf will produce.
            let result = unsafe {
                simdutf::convert_utf8_to_utf32_with_errors(
                    src.as_ptr().add(consumed),
                    src.len() - consumed,
                    self.decode_buf.as_mut_ptr().add(self.decode_buf.len()),
                )
            };
            if result.error == simdutf::ErrorCode::Success {
                // SAFETY: simdutf wrote `result.count` u32 values.
                unsafe {
                    self.decode_buf
                        .set_len(self.decode_buf.len() + result.count);
                }
                return;
            }

            // simdutf errored at offset `result.count` within the slice
            // starting at `consumed`. It already wrote codepoints for the
            // valid prefix; count them so the buffer length stays in sync.
            let valid_prefix = &src[consumed..consumed + result.count];
            let written = simdutf::count_utf8(valid_prefix);
            // SAFETY: simdutf wrote exactly `written` u32 values.
            unsafe {
                self.decode_buf.set_len(self.decode_buf.len() + written);
            }

            // Emit one U+FFFD for the maximal invalid subpart at the error
            // position and advance past it. A standalone C1 byte keeps its
            // execute semantics through decode.
            let err_pos = consumed + result.count;
            let subpart = maximal_subpart(&src[err_pos..]);
            if subpart == 1 && (0x80..=0x9F).contains(&src[err_pos]) {
                self.decode_buf.push(src[err_pos] as u32);
            } else {
                self.decode_buf.push(0xFFFD);
            }
            consumed = err_pos + subpart;
        }
    }

    /// Split a decoded codepoint slice on control codepoints (C0
    /// `U+0000..=U+001F`, DEL, and C1 `U+0080..=U+009F`) and emit
    /// non-control runs as [`Perform::print_codepoints`], controls as
    /// [`Perform::execute`].
    #[inline]
    fn dispatch_codepoints<P: Perform>(performer: &mut P, codepoints: &[u32]) {
        let mut start = 0;
        for (i, &cp) in codepoints.iter().enumerate() {
            if cp < 0x20 || cp == 0x7F || (0x80..=0x9F).contains(&cp) {
                if start < i {
                    performer.print_codepoints(&codepoints[start..i]);
                }
                performer.execute(cp as u8);
                start = i + 1;
            }
        }
        if start < codepoints.len() {
            performer.print_codepoints(&codepoints[start..]);
        }
    }
}

/// Length of a well-formed multi-byte UTF-8 sequence at the start of
/// `bytes` that is immediately followed by ESC.
#[inline(always)]
fn single_codepoint_before_esc(bytes: &[u8]) -> Option<usize> {
    let lead = bytes[0];
    let n = match lead {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    if bytes.get(n) != Some(&0x1B) {
        return None;
    }
    let (lo, hi) = match lead {
        0xE0 => (0xA0, 0xBF),
        0xED => (0x80, 0x9F),
        0xF0 => (0x90, 0xBF),
        0xF4 => (0x80, 0x8F),
        _ => (0x80, 0xBF),
    };
    if !(lo..=hi).contains(&bytes[1]) {
        return None;
    }
    if bytes[2..n].iter().all(|&b| (b & 0xC0) == 0x80) {
        Some(n)
    } else {
        None
    }
}

/// Decode a sequence already checked by [`single_codepoint_before_esc`].
#[inline(always)]
fn utf8_decode_valid(bytes: &[u8]) -> u32 {
    let b = |k: usize| (bytes[k] & 0x3F) as u32;
    match bytes.len() {
        2 => ((bytes[0] & 0x1F) as u32) << 6 | b(1),
        3 => ((bytes[0] & 0x0F) as u32) << 12 | b(1) << 6 | b(2),
        _ => ((bytes[0] & 0x07) as u32) << 18 | b(1) << 12 | b(2) << 6 | b(3),
    }
}

/// Position of the first byte outside printable ASCII (`0x20..=0x7E`),
/// via a SWAR scan (eight bytes per iteration, little-endian). An
/// early-exit iterator scan does not vectorize; this does the range
/// test on a whole word at once.
#[inline]
fn find_non_printable(bytes: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    let mut i = 0;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let lt20 = w.wrapping_sub(LO * 0x20) & !w & HI;
        let ge80 = w & HI;
        let x = w ^ (LO * 0x7F);
        let eq7f = x.wrapping_sub(LO) & !x & HI;
        let stop = lt20 | ge80 | eq7f;
        if stop != 0 {
            return i + (stop.trailing_zeros() as usize) / 8;
        }
        i += 8;
    }
    while i < len {
        if !(0x20..=0x7E).contains(&bytes[i]) {
            return i;
        }
        i += 1;
    }
    len
}

/// First index whose byte ends an OSC payload run: any C0 byte
/// (terminator, abort, or ignored control) or the `;` param separator.
/// Same SWAR shape as `find_non_printable`: 8 bytes per iteration,
/// first-position exact (a borrow can only misflag a byte that sits
/// after an already-flagged one).
fn find_osc_boundary(bytes: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    let mut i = 0;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let lt20 = w.wrapping_sub(LO * 0x20) & !w & HI;
        let x = w ^ (LO * 0x3B);
        let eq3b = x.wrapping_sub(LO) & !x & HI;
        let stop = lt20 | eq3b;
        if stop != 0 {
            return i + (stop.trailing_zeros() as usize) / 8;
        }
        i += 8;
    }
    while i < len {
        if bytes[i] < 0x20 || bytes[i] == 0x3B {
            return i;
        }
        i += 1;
    }
    len
}

/// First index whose byte ends an APC/SOS/PM payload run: any C0 byte.
/// Those states put `0x20..=0xFF` and treat every C0 as terminator,
/// abort, or ignored.
fn find_string_c0(bytes: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    let mut i = 0;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let lt20 = w.wrapping_sub(LO * 0x20) & !w & HI;
        if lt20 != 0 {
            return i + (lt20.trailing_zeros() as usize) / 8;
        }
        i += 8;
    }
    while i < len {
        if bytes[i] < 0x20 {
            return i;
        }
        i += 1;
    }
    len
}

/// First index whose byte ends a DCS passthrough run. The put class is
/// `0x00..=0x17 | 0x19 | 0x1C..=0x7E`; everything else (CAN, SUB, ESC,
/// DEL, and all bytes above 0x7E) is a terminator or ignored and goes
/// through the per-byte state machine.
fn find_dcs_boundary(bytes: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    #[inline(always)]
    fn eq(w: u64, b: u8) -> u64 {
        const LO: u64 = 0x0101_0101_0101_0101;
        const HI: u64 = 0x8080_8080_8080_8080;
        let x = w ^ (LO * b as u64);
        x.wrapping_sub(LO) & !x & HI
    }

    let mut i = 0;
    let len = bytes.len();
    while i + 8 <= len {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let ge80 = w & HI;
        let x = w ^ (LO * 0x7F);
        let eq7f = x.wrapping_sub(LO) & !x & HI;
        let stop = ge80 | eq7f | eq(w, 0x18) | eq(w, 0x1A) | eq(w, 0x1B);
        if stop != 0 {
            return i + (stop.trailing_zeros() as usize) / 8;
        }
        i += 8;
    }
    while i < len {
        if matches!(bytes[i], 0x18 | 0x1A | 0x1B | 0x7F) || bytes[i] >= 0x80 {
            return i;
        }
        i += 1;
    }
    len
}

/// Byte cap per decode chunk in `ground_dispatch`, bounding `decode_buf`
/// growth. Chunks never split a UTF-8 sequence.
const DECODE_CHUNK: usize = 4096;

/// Runs shorter than this decode scalar instead of through simdutf.
#[cfg(not(target_arch = "wasm32"))]
const SIMD_DECODE_MIN: usize = 16;

/// Length of the maximal valid subpart of a UTF-8 sequence starting at
/// `p[0]`, per Unicode Table 3-7 / W3C "U+FFFD Substitution of Maximal
/// Subparts". Each maximal subpart maps to exactly one U+FFFD when
/// reporting invalid input.
fn maximal_subpart(p: &[u8]) -> usize {
    if p.is_empty() {
        return 0;
    }
    let b0 = p[0];

    // Continuation bytes, overlong leads, or invalid leads: each is its
    // own 1-byte maximal subpart.
    if !(0xC2..=0xF4).contains(&b0) {
        return 1;
    }

    // Determine expected sequence length and per-byte continuation ranges
    // from the lead byte (Unicode Table 3-7).
    let (seq_len, lo, hi): (usize, [u8; 3], [u8; 3]) = match b0 {
        0xC2..=0xDF => (2, [0x80, 0, 0], [0xBF, 0, 0]),
        0xE0 => (3, [0xA0, 0x80, 0], [0xBF, 0xBF, 0]),
        0xE1..=0xEC => (3, [0x80, 0x80, 0], [0xBF, 0xBF, 0]),
        0xED => (3, [0x80, 0x80, 0], [0x9F, 0xBF, 0]),
        0xEE..=0xEF => (3, [0x80, 0x80, 0], [0xBF, 0xBF, 0]),
        0xF0 => (4, [0x90, 0x80, 0x80], [0xBF, 0xBF, 0xBF]),
        0xF1..=0xF3 => (4, [0x80, 0x80, 0x80], [0xBF, 0xBF, 0xBF]),
        0xF4 => (4, [0x80, 0x80, 0x80], [0x8F, 0xBF, 0xBF]),
        _ => unreachable!(),
    };

    let mut valid = 1;
    for i in 0..seq_len - 1 {
        if valid >= p.len() {
            break;
        }
        let cb = p[valid];
        if cb < lo[i] || cb > hi[i] {
            break;
        }
        valid += 1;
    }
    valid
}

/// Length of `input` excluding any trailing valid-so-far UTF-8 sequence.
/// Bytes that form an invalid lead (`<C2` or `>F4`) at the tail are NOT
/// trimmed — they're left in place so the MSP-aware decode loop can
/// replace them with U+FFFD.
fn trim_valid_partial_utf8(input: &[u8]) -> usize {
    if input.is_empty() {
        return 0;
    }

    // A partial trailing sequence is at most 4 bytes (max UTF-8 length).
    let check_start = if input.len() > 4 { input.len() - 4 } else { 0 };
    let mut pos = input.len();
    while pos > check_start {
        let b = input[pos - 1];

        // Skip continuation bytes — they could belong to a partial sequence.
        if (b & 0xC0) == 0x80 {
            pos -= 1;
            continue;
        }

        // Found a non-continuation byte. Only a valid multi-byte lead
        // (C2-F4) can start a trim-worthy partial sequence.
        if !(0xC2..=0xF4).contains(&b) {
            return input.len();
        }

        let expected = if b <= 0xDF {
            2
        } else if b <= 0xEF {
            3
        } else {
            4
        };

        let seq_remaining = input.len() - (pos - 1);
        if seq_remaining >= expected {
            // Sequence is structurally complete — let the decoder handle it.
            return input.len();
        }

        let seq_start = pos - 1;
        let subpart = maximal_subpart(&input[seq_start..]);

        if subpart == seq_remaining {
            // All trailing bytes are part of a valid prefix → trim them.
            return seq_start;
        }

        // Sequence is ill-formed; let the MSP-aware decoder replace it.
        return input.len();
    }

    input.len()
}

#[derive(PartialEq, Eq, Debug, Default, Copy, Clone)]
enum State {
    CsiEntry,
    CsiIgnore,
    CsiIntermediate,
    CsiParam,
    DcsEntry,
    DcsIgnore,
    DcsIntermediate,
    DcsParam,
    DcsPassthrough,
    Escape,
    EscapeIntermediate,
    OscString,
    SosString,
    ApcString,
    PmString,
    #[default]
    Ground,
}

/// Performs actions requested by the [`Parser`].
///
/// Dispatch trait for [`Parser`] actions. The production implementer is
/// [`super::handler::Performer`]; external consumers can implement it to
/// drive their own byte-stream processing (only `print`, `execute`, and the
/// dispatch methods they care about — everything has a no-op default).
///
/// The methods correspond to actions described in
/// <http://vt100.net/emu/dec_ansi_parser>.
pub trait Perform {
    /// Draw a character to the screen and update states.
    fn print(&mut self, _c: char) {}

    /// Draw a contiguous run of characters in one batch. The default
    /// implementation iterates and calls [`Perform::print`]; implementers
    /// can specialize to skip per-char trait dispatch and per-char width
    /// lookup when the run is known to be all narrow / printable / non-
    /// combining (e.g. ASCII).
    fn print_str(&mut self, s: &str) {
        for c in s.chars() {
            self.print(c);
        }
    }

    /// Draw a contiguous run of pre-decoded Unicode codepoints in one batch.
    /// The default implementation iterates, converts each `u32` to `char`
    /// (replacing invalid encodings with U+FFFD), and calls
    /// [`Perform::print`]. Implementers can specialize to bulk-process
    /// codepoints — e.g. SIMD width lookup + bulk cell write.
    fn print_codepoints(&mut self, codepoints: &[u32]) {
        for &cp in codepoints {
            let c = char::from_u32(cp).unwrap_or('\u{FFFD}');
            self.print(c);
        }
    }

    /// Execute a C0 or C1 control function.
    fn execute(&mut self, _byte: u8) {}

    /// Invoked when a final character arrives in first part of device control
    /// string.
    ///
    /// The control function should be determined from the private marker, final
    /// character, and execute with a parameter list. A handler should be
    /// selected for remaining characters in the string; the handler
    /// function should subsequently be called by `put` for every character in
    /// the control string.
    ///
    /// The `ignore` flag indicates that more than two intermediates arrived and
    /// subsequent characters were ignored.
    fn hook(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) {
    }

    /// Pass bytes as part of a device control string to the handle chosen in
    /// `hook`. C0 controls will also be passed to the handler.
    fn put(&mut self, _byte: u8) {}

    /// Bulk form of [`put`](Perform::put): a DCS passthrough span with
    /// no terminator or ignored bytes. The default loops over the
    /// per-byte hook; sinks whose per-byte handling carries cross-byte
    /// state (the sixel error path) should keep it.
    fn put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.put(byte);
        }
    }

    /// Called when a device control string is terminated.
    ///
    /// The previously selected handler should be notified that the DCS has
    /// terminated.
    fn unhook(&mut self) {}

    /// Dispatch an operating system command.
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}

    /// A final character has arrived for a CSI sequence
    ///
    /// The `ignore` flag indicates that either more than two intermediates
    /// arrived or the number of parameters exceeded the maximum supported
    /// length, and subsequent characters were ignored.
    fn csi_dispatch(
        &mut self,
        _params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        _action: char,
    ) {
    }

    /// The final character of an escape sequence has arrived.
    ///
    /// The `ignore` flag indicates that more than two intermediates arrived and
    /// subsequent characters were ignored.
    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {}

    /// Invoked when the beginning of a new SOS (Start of String) sequence is
    /// encountered.
    fn sos_start(&mut self) {}

    /// Invoked for every valid byte (0x20-0xFF) in a SOS (Start of String)
    /// sequence.
    fn sos_put(&mut self, _byte: u8) {}

    /// Bulk form of [`sos_put`](Perform::sos_put): a payload span with
    /// no control bytes. The default loops over the per-byte hook.
    fn sos_put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.sos_put(byte);
        }
    }

    /// Invoked when the end of an SOS (Start of String) sequence is
    /// encountered.
    fn sos_end(&mut self) {}

    /// Invoked when the beginning of a new PM (Privacy Message) sequence is
    /// encountered.
    fn pm_start(&mut self) {}

    /// Invoked for every valid byte (0x20-0xFF) in a PM (Privacy Message)
    /// sequence.
    fn pm_put(&mut self, _byte: u8) {}

    /// Bulk form of [`pm_put`](Perform::pm_put).
    fn pm_put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.pm_put(byte);
        }
    }

    /// Invoked when the end of a PM (Privacy Message) sequence is encountered.
    fn pm_end(&mut self) {}

    /// Invoked when the beginning of a new APC (Application Program Command)
    /// sequence is encountered.
    fn apc_start(&mut self) {}

    /// Invoked for every valid byte (0x20-0xFF) in an APC (Application Program
    /// Command) sequence.
    fn apc_put(&mut self, _byte: u8) {}

    /// Bulk form of [`apc_put`](Perform::apc_put): a payload span with
    /// no control bytes. Kitty graphics stream megabytes through APC,
    /// so implementors should append the whole slice.
    fn apc_put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.apc_put(byte);
        }
    }
    /// Invoked when the end of an APC (Application Program Command) sequence is
    /// encountered.
    fn apc_end(&mut self) {}
}

#[cfg(test)]
mod fastpath_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The scalar and simdutf decoders implement the maximal-subpart /
    /// U+FFFD / lone-C1 contract independently; with short runs routed
    /// scalar, only inputs >= SIMD_DECODE_MIN reach the simdutf error
    /// loop. Feed the same invalid corpus through both, below and above
    /// the threshold, and require identical output.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn scalar_and_simd_decode_agree() {
        let invalid_cases: &[&[u8]] = &[
            b"\x80",                     // lone continuation (C1: keeps value)
            b"\xBF",                     // lone continuation (non-C1: U+FFFD)
            b"\xE2\x96",                 // truncated 3-byte sequence
            b"\xF0\x9F\x92",             // truncated 4-byte sequence
            b"\xC0\xAF",                 // overlong encoding
            b"\xED\xA0\x80",             // UTF-16 surrogate
            b"\xF5\x80\x80\x80",         // above U+10FFFF
            b"a\xE2\x96b\x80c",          // interleaved with ASCII
            "▀\u{45}\u{300}".as_bytes(), // valid multibyte control
        ];
        for case in invalid_cases {
            for pad in [0usize, SIMD_DECODE_MIN + 4] {
                let mut input = case.to_vec();
                input.extend(vec![b'x'; pad]);

                let mut scalar = Parser::new();
                scalar.decode_codepoints_scalar(&input);
                let mut simd = Parser::new();
                simd.decode_codepoints_simd(&input);
                assert_eq!(
                    scalar.decode_buf, simd.decode_buf,
                    "decoder divergence on {case:?} pad {pad}",
                );
            }
        }
    }

    const OSC_BYTES: &[u8] = &[
        0x1B, 0x5D, // Begin OSC
        b'2', b';', b'j', b'w', b'i', b'l', b'm', b'@', b'j', b'w', b'i', b'l', b'm',
        b'-', b'd', b'e', b's', b'k', b':', b' ', b'~', b'/', b'c', b'o', b'd', b'e',
        b'/', b'a', b'l', b'a', b'c', b'r', b'i', b't', b't', b'y', 0x07, // End OSC
    ];

    const ST_ESC_SEQUENCE: &[Sequence] = &[Sequence::Esc(vec![], false, 0x5C)];

    #[derive(Default)]
    struct Dispatcher {
        dispatched: Vec<Sequence>,
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum OpaqueSequenceKind {
        Sos,
        Pm,
        Apc,
    }

    /// Non-circular exhaustive check of the boundary scanners against
    /// the per-byte state machine: for every byte value, a byte is
    /// "put class" exactly when feeding it to the real handler grows
    /// the payload, and the scanner must classify it as non-boundary
    /// exactly then. Both the SWAR lane (16-byte input) and the scalar
    /// tail (1-byte input) are checked.
    #[test]
    fn boundary_scanners_match_state_machine() {
        for b in 0..=255u8 {
            // OSC: put iff osc_raw grows.
            let mut d = Dispatcher::default();
            let mut p = Parser::new();
            p.advance(&mut d, b"\x1b]");
            let before = p.osc_raw.len();
            p.advance_osc_string(&mut d, b);
            // Pure payload: the raw buffer grew and nothing else
            // happened. Bytes with side effects (terminators, aborts,
            // the param separator) must be boundaries even when the
            // handler also stores them.
            let put = p.osc_raw.len() > before && p.state == State::OscString;
            assert_eq!(find_osc_boundary(&[b]) == 1, put, "osc byte {b:#04x}");
            let wide = [b; 16];
            assert_eq!(
                find_osc_boundary(&wide) == 16,
                put,
                "osc swar byte {b:#04x}"
            );

            // APC / SOS / PM: put iff an OpaquePut event is recorded.
            for kind in ["apc", "sos", "pm"] {
                let mut d = Dispatcher::default();
                let mut p = Parser::new();
                match kind {
                    "apc" => p.advance(&mut d, b"\x1b_"),
                    "sos" => p.advance(&mut d, b"\x1bX"),
                    _ => p.advance(&mut d, b"\x1b^"),
                }
                let before = d.dispatched.len();
                match kind {
                    "apc" => p.advance_apc_string(&mut d, b),
                    "sos" => p.advance_sos_string(&mut d, b),
                    _ => p.advance_pm_string(&mut d, b),
                }
                let events = &d.dispatched[before..];
                let put = events.len() == 1
                    && matches!(events[0], Sequence::OpaquePut(..))
                    && p.state != State::Ground
                    && p.state != State::Escape;
                assert_eq!(find_string_c0(&[b]) == 1, put, "{kind} byte {b:#04x}");
                assert_eq!(
                    find_string_c0(&[b; 16]) == 16,
                    put,
                    "{kind} swar byte {b:#04x}"
                );
            }

            // DCS passthrough: put iff a DcsPut event is recorded.
            let mut d = Dispatcher::default();
            let mut p = Parser::new();
            p.advance(&mut d, b"\x1bPq");
            let before = d.dispatched.len();
            p.advance_dcs_passthrough(&mut d, b);
            let events = &d.dispatched[before..];
            let put = events.len() == 1
                && matches!(events[0], Sequence::DcsPut(_))
                && p.state == State::DcsPassthrough;
            assert_eq!(find_dcs_boundary(&[b]) == 1, put, "dcs byte {b:#04x}");
            assert_eq!(
                find_dcs_boundary(&[b; 16]) == 16,
                put,
                "dcs swar byte {b:#04x}"
            );
        }
    }

    /// The batched string-state runs must be observationally identical
    /// to the per-byte state machine for every chunking of the input:
    /// the same stream is fed whole, byte-at-a-time, and split at
    /// random boundaries, and all three must dispatch the same events.
    #[test]
    fn string_state_runs_match_per_byte() {
        let big = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=".repeat(300);
        let mut streams: Vec<Vec<u8>> = vec![
            // OSC 52 clipboard, BEL and ST terminated.
            format!("\x1b]52;c;{big}\x07next").into_bytes(),
            format!("\x1b]52;c;{big}\x1b\\next").into_bytes(),
            // OSC with many params and an abort.
            b"\x1b]4;1;rgb:aa/bb/cc;2;rgb:dd/ee/ff\x07".to_vec(),
            b"\x1b]0;title\x18after-can".to_vec(),
            // Kitty APC: ST, BEL, and CAN termination (CAN puts itself).
            format!("\x1b_Gf=100,a=T;{big}\x1b\\tail").into_bytes(),
            format!("\x1b_G{big}\x07").into_bytes(),
            b"\x1b_Gpayload\x18rest".to_vec(),
            // DCS sixel: C0s inside payload are put, DEL and >0x7E are
            // ignored, ST via ESC-backslash and via 8-bit 0x9C.
            b"\x1bP0;1q#0;2;0;0;0#1~~@@\x09data\x7fmore\x1b\\after".to_vec(),
            b"\x1bPq~~\xc3\xa9~~\x9cafter".to_vec(),
            b"\x1bPqdata\x1arest".to_vec(),
            // SOS and PM payloads.
            b"\x1bXsos payload 123\x1b\\g".to_vec(),
            b"\x1b^pm payload 456\x07g".to_vec(),
            // Interleaved with ground text and CSI.
            format!("plain\x1b[31m\x1b]52;c;{big}\x07\x1b[0mtext").into_bytes(),
        ];
        // One stream that exercises every boundary byte adjacent to
        // payload bytes in every string state.
        let mut soup = Vec::new();
        for chunk in &streams {
            soup.extend_from_slice(chunk);
        }
        streams.push(soup);

        let mut lcg: u64 = 0x5EED_CAFE;
        let mut rng = move |n: usize| {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((lcg >> 33) as usize) % n
        };

        for stream in &streams {
            let whole = {
                let mut d = Dispatcher::default();
                let mut p = Parser::new();
                p.advance(&mut d, stream);
                d.dispatched
            };
            let bytewise = {
                let mut d = Dispatcher::default();
                let mut p = Parser::new();
                for &b in stream {
                    p.advance(&mut d, &[b]);
                }
                d.dispatched
            };
            assert_eq!(whole, bytewise, "whole vs per-byte");

            for _round in 0..8 {
                let mut d = Dispatcher::default();
                let mut p = Parser::new();
                let mut i = 0;
                while i < stream.len() {
                    let n = 1 + rng(stream.len() - i);
                    p.advance(&mut d, &stream[i..i + n]);
                    i += n;
                }
                assert_eq!(d.dispatched, whole, "random splits vs whole");
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Sequence {
        Osc(Vec<Vec<u8>>, bool),
        Csi(Vec<Vec<u16>>, Vec<u8>, bool, char),
        Esc(Vec<u8>, bool, u8),
        DcsHook(Vec<Vec<u16>>, Vec<u8>, bool, char),
        DcsPut(u8),
        Print(char),
        Execute(u8),
        OpaqueStart(OpaqueSequenceKind),
        OpaquePut(OpaqueSequenceKind, u8),
        OpaqueEnd(OpaqueSequenceKind),
        DcsUnhook,
    }

    impl Perform for Dispatcher {
        fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
            let params = params.iter().map(|p| p.to_vec()).collect();
            self.dispatched.push(Sequence::Osc(params, bell_terminated));
        }

        fn csi_dispatch(
            &mut self,
            params: &Params,
            intermediates: &[u8],
            ignore: bool,
            c: char,
        ) {
            let params = params.iter().map(|subparam| subparam.to_vec()).collect();
            let intermediates = intermediates.to_vec();
            self.dispatched
                .push(Sequence::Csi(params, intermediates, ignore, c));
        }

        fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
            let intermediates = intermediates.to_vec();
            self.dispatched
                .push(Sequence::Esc(intermediates, ignore, byte));
        }

        fn hook(&mut self, params: &Params, intermediates: &[u8], ignore: bool, c: char) {
            let params = params.iter().map(|subparam| subparam.to_vec()).collect();
            let intermediates = intermediates.to_vec();
            self.dispatched
                .push(Sequence::DcsHook(params, intermediates, ignore, c));
        }

        fn put(&mut self, byte: u8) {
            self.dispatched.push(Sequence::DcsPut(byte));
        }

        fn unhook(&mut self) {
            self.dispatched.push(Sequence::DcsUnhook);
        }

        fn print(&mut self, c: char) {
            self.dispatched.push(Sequence::Print(c));
        }

        fn execute(&mut self, byte: u8) {
            self.dispatched.push(Sequence::Execute(byte));
        }

        fn sos_start(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueStart(OpaqueSequenceKind::Sos));
        }

        fn sos_put(&mut self, byte: u8) {
            self.dispatched
                .push(Sequence::OpaquePut(OpaqueSequenceKind::Sos, byte));
        }

        fn sos_end(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueEnd(OpaqueSequenceKind::Sos));
        }

        fn pm_start(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueStart(OpaqueSequenceKind::Pm));
        }

        fn pm_put(&mut self, byte: u8) {
            self.dispatched
                .push(Sequence::OpaquePut(OpaqueSequenceKind::Pm, byte));
        }

        fn pm_end(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueEnd(OpaqueSequenceKind::Pm));
        }

        fn apc_start(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueStart(OpaqueSequenceKind::Apc));
        }

        fn apc_put(&mut self, byte: u8) {
            self.dispatched
                .push(Sequence::OpaquePut(OpaqueSequenceKind::Apc, byte));
        }

        fn apc_end(&mut self) {
            self.dispatched
                .push(Sequence::OpaqueEnd(OpaqueSequenceKind::Apc));
        }
    }

    #[test]
    fn parse_osc() {
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, OSC_BYTES);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0], &OSC_BYTES[2..3]);
                assert_eq!(params[1], &OSC_BYTES[4..(OSC_BYTES.len() - 1)]);
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_empty_osc() {
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &[0x1B, 0x5D, 0x07]);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(..) => (),
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_osc_max_params() {
        let params = ";".repeat(params::MAX_PARAMS + 1);
        let input = format!("\x1b]{}\x1b", &params[..]).into_bytes();
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), MAX_OSC_PARAMS);
                assert!(params.iter().all(Vec::is_empty));
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_osc8_uri_keeps_semicolons() {
        let uri = format!("https://x.dev/a{}", ";b".repeat(MAX_OSC_PARAMS + 1));
        let input = format!("\x1b]8;id=1;{uri}\x1b\\").into_bytes();
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 3);
                assert_eq!(params[0], b"8");
                assert_eq!(params[1], b"id=1");
                assert_eq!(params[2], uri.as_bytes());
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn parse_osc_cwd_payloads_keep_semicolons() {
        let path = format!("/tmp/a{}", ";b".repeat(MAX_OSC_PARAMS + 1));
        for (prefix, n) in [("7", 2), ("9;9", 3)] {
            let input = format!("\x1b]{prefix};{path}\x07").into_bytes();
            let mut dispatcher = Dispatcher::default();
            let mut parser = Parser::default();

            parser.advance(&mut dispatcher, &input);

            match &dispatcher.dispatched[0] {
                Sequence::Osc(params, _) => {
                    assert_eq!(params.len(), n, "{prefix}");
                    assert_eq!(params[n - 1], path.as_bytes(), "{prefix}");
                }
                _ => panic!("expected osc sequence"),
            }
        }
    }

    #[test]
    fn parse_osc_free_text_payloads_keep_semicolons() {
        let text = format!("a{}", ";b".repeat(MAX_OSC_PARAMS + 1));
        for (prefix, n) in [("0", 2), ("2", 2), ("9;x", 3), ("777;notify;t", 4)] {
            let input = format!("\x1b]{prefix};{text}\x07").into_bytes();
            let mut dispatcher = Dispatcher::default();
            let mut parser = Parser::default();

            parser.advance(&mut dispatcher, &input);

            match &dispatcher.dispatched[0] {
                Sequence::Osc(params, _) => {
                    assert_eq!(params.len(), n, "{prefix}");
                    assert_eq!(params[n - 1], text.as_bytes(), "{prefix}");
                }
                _ => panic!("expected osc sequence"),
            }
        }
    }

    #[test]
    fn parse_osc9_progress_still_splits() {
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b]9;4;1;50\x07");

        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => assert_eq!(params.len(), 4),
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn osc_bell_terminated() {
        const INPUT: &[u8] = b"\x1b]11;ff/00/ff\x07";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(_, true) => (),
            _ => panic!("expected osc with bell terminator"),
        }
    }

    #[test]
    fn osc_c0_st_terminated() {
        const INPUT: &[u8] = b"\x1b]11;ff/00/ff\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(_, false) => (),
            _ => panic!("expected osc with ST terminator"),
        }
    }

    #[test]
    fn parse_osc_with_utf8_arguments() {
        const INPUT: &[u8] = &[
            0x0D, 0x1B, 0x5D, 0x32, 0x3B, 0x65, 0x63, 0x68, 0x6F, 0x20, 0x27, 0xC2, 0xAF,
            0x5C, 0x5F, 0x28, 0xE3, 0x83, 0x84, 0x29, 0x5F, 0x2F, 0xC2, 0xAF, 0x27, 0x20,
            0x26, 0x26, 0x20, 0x73, 0x6C, 0x65, 0x65, 0x70, 0x20, 0x31, 0x07,
        ];
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(b'\r'));
        let osc_data = INPUT[5..(INPUT.len() - 1)].into();
        assert_eq!(
            dispatcher.dispatched[1],
            Sequence::Osc(vec![vec![b'2'], osc_data], true)
        );
        assert_eq!(dispatcher.dispatched.len(), 2);
    }

    #[test]
    fn osc_containing_string_terminator() {
        const INPUT: &[u8] = b"\x1b]2;\xe6\x9c\xab\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params[1], &INPUT[4..(INPUT.len() - 2)]);
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn osc_fits_in_inline_buffer() {
        // Stay below `OSC_FIXED_LEN`; the spill `Vec` should never grow.
        const NUM_BYTES: usize = OSC_FIXED_LEN - 32;
        const INPUT_START: &[u8] = b"\x1b]52;s";
        const INPUT_END: &[u8] = b"\x07";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT_START);
        parser.advance(&mut dispatcher, &[b'a'; NUM_BYTES]);
        parser.advance(&mut dispatcher, INPUT_END);

        assert!(parser.osc_raw.overflow.capacity() == 0);
        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0], b"52");
                assert_eq!(params[1].len(), NUM_BYTES + INPUT_END.len());
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn osc_spills_to_overflow() {
        // Push past `OSC_FIXED_LEN` to exercise the heap-fallback path.
        const NUM_BYTES: usize = OSC_FIXED_LEN + 512;
        const INPUT_START: &[u8] = b"\x1b]52;s";
        const INPUT_END: &[u8] = b"\x07";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT_START);
        parser.advance(&mut dispatcher, &[b'a'; NUM_BYTES]);
        parser.advance(&mut dispatcher, INPUT_END);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0], b"52");
                assert_eq!(params[1].len(), NUM_BYTES + INPUT_END.len());
                assert_eq!(params[1][0], b's');
                assert!(params[1][1..].iter().all(|&b| b == b'a'));
            }
            _ => panic!("expected osc sequence"),
        }
    }

    #[test]
    fn oversized_osc_is_discarded_and_parser_recovers() {
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b]52;c;");
        parser.advance(&mut dispatcher, &vec![b'a'; MAX_OSC_BYTES + 1]);
        assert!(parser.osc_raw.overflowed);
        parser.advance(&mut dispatcher, b"\x07");
        assert!(
            dispatcher.dispatched.is_empty(),
            "{:?}",
            dispatcher.dispatched.len()
        );
        assert_eq!(
            parser.osc_raw.overflow.capacity(),
            0,
            "buffer must be released, not kept at the cap"
        );

        // The next sequence is dispatched normally.
        parser.advance(&mut dispatcher, b"\x1b]2;title\x07");
        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Osc(params, _) => assert_eq!(params[1], b"title"),
            _ => panic!("expected osc sequence"),
        }

        // A large but legitimate sequence is dispatched, and its
        // capacity is not pinned afterwards either.
        parser.advance(&mut dispatcher, b"\x1b]52;c;");
        parser.advance(&mut dispatcher, &vec![b'a'; 4 * 1024 * 1024]);
        parser.advance(&mut dispatcher, b"\x07");
        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(parser.osc_raw.overflow.capacity(), 0);
    }

    #[test]
    fn parse_csi_max_params() {
        // This will build a list of repeating '1;'s
        // The length is MAX_PARAMS - 1 because the last semicolon is interpreted
        // as an implicit zero, making the total number of parameters MAX_PARAMS
        let params = "1;".repeat(params::MAX_PARAMS - 1);
        let input = format!("\x1b[{}p", &params[..]).into_bytes();

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(!ignore);
            }
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_ignore_long_params() {
        // This will build a list of repeating '1;'s
        // The length is MAX_PARAMS because the last semicolon is interpreted
        // as an implicit zero, making the total number of parameters MAX_PARAMS + 1
        let params = "1;".repeat(params::MAX_PARAMS);
        let input = format!("\x1b[{}p", &params[..]).into_bytes();

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(ignore);
            }
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_trailing_semicolon() {
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b[4;m");

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[4], [0]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_csi_params_leading_semicolon() {
        // Create dispatcher and check state
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, b"\x1b[;4m");

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[0], [4]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_long_csi_param() {
        // The important part is the parameter, which is (i64::MAX + 1)
        const INPUT: &[u8] = b"\x1b[9223372036854775808m";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, ..) => assert_eq!(params, &[[u16::MAX]]),
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn csi_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1b[?1049h";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, _) => {
                assert_eq!(intermediates, b"?");
                assert_eq!(params, &[[1049]]);
                assert!(!ignore);
            }
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn csi_subparameters() {
        const INPUT: &[u8] = b"\x1b[38:2:255:0:255;1m";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, _) => {
                assert_eq!(params, &[vec![38, 2, 255, 0, 255], vec![1]]);
                assert!(intermediates.is_empty());
                assert!(!ignore);
            }
            _ => panic!("expected csi sequence"),
        }
    }

    #[test]
    fn parse_dcs_max_params() {
        let params = "1;".repeat(params::MAX_PARAMS + 1);
        let input = format!("\x1bP{}p", &params[..]).into_bytes();
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &input);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, _, ignore, _) => {
                assert_eq!(params.len(), params::MAX_PARAMS);
                assert!(params.iter().all(|param| param == &[1]));
                assert!(ignore);
            }
            _ => panic!("expected dcs sequence"),
        }
    }

    #[test]
    fn dcs_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1bP1$tx\x9c";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 3);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, intermediates, ignore, _) => {
                assert_eq!(intermediates, b"$");
                assert_eq!(params, &[[1]]);
                assert!(!ignore);
            }
            _ => panic!("expected dcs sequence"),
        }
        assert_eq!(dispatcher.dispatched[1], Sequence::DcsPut(b'x'));
        assert_eq!(dispatcher.dispatched[2], Sequence::DcsUnhook);
    }

    #[test]
    fn parse_dcs() {
        const INPUT: &[u8] = b"\x1bP0;1|17/ab\x9c";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 7);
        match &dispatcher.dispatched[0] {
            Sequence::DcsHook(params, _, _, c) => {
                assert_eq!(params, &[[0], [1]]);
                assert_eq!(c, &'|');
            }
            _ => panic!("expected dcs sequence"),
        }
        for (i, byte) in b"17/ab".iter().enumerate() {
            assert_eq!(dispatcher.dispatched[1 + i], Sequence::DcsPut(*byte));
        }
        assert_eq!(dispatcher.dispatched[6], Sequence::DcsUnhook);
    }

    #[test]
    fn intermediate_reset_on_dcs_exit() {
        const INPUT: &[u8] = b"\x1bP=1sZZZ\x1b+\x5c";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 6);
        match &dispatcher.dispatched[5] {
            Sequence::Esc(intermediates, ..) => assert_eq!(intermediates, b"+"),
            _ => panic!("expected esc sequence"),
        }
    }

    #[test]
    fn esc_reset() {
        const INPUT: &[u8] = b"\x1b[3;1\x1b(A";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Esc(intermediates, ignore, byte) => {
                assert_eq!(intermediates, b"(");
                assert_eq!(*byte, b'A');
                assert!(!ignore);
            }
            _ => panic!("expected esc sequence"),
        }
    }

    #[test]
    fn esc_reset_intermediates() {
        const INPUT: &[u8] = b"\x1b[?2004l\x1b#8";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(
            dispatcher.dispatched[0],
            Sequence::Csi(vec![vec![2004]], vec![63], false, 'l')
        );
        assert_eq!(dispatcher.dispatched[1], Sequence::Esc(vec![35], false, 56));
    }

    #[test]
    fn params_buffer_filled_with_subparam() {
        const INPUT: &[u8] = b"\x1b[::::::::::::::::::::::::::::::::x\x1b";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 1);
        match &dispatcher.dispatched[0] {
            Sequence::Csi(params, intermediates, ignore, c) => {
                assert!(intermediates.is_empty());
                assert_eq!(params, &[[0; 32]]);
                assert_eq!(c, &'x');
                assert!(ignore);
            }
            _ => panic!("expected csi sequence"),
        }
    }

    fn expect_opaque_sequence(
        input: &[u8],
        kind: OpaqueSequenceKind,
        expected_payload: &[u8],
        expected_trailer: &[Sequence],
    ) {
        let mut expected_dispatched: Vec<Sequence> = vec![Sequence::OpaqueStart(kind)];
        for byte in expected_payload {
            expected_dispatched.push(Sequence::OpaquePut(kind, *byte));
        }
        expected_dispatched.push(Sequence::OpaqueEnd(kind));
        for item in expected_trailer {
            expected_dispatched.push(item.clone());
        }

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();
        parser.advance(&mut dispatcher, input);

        assert_eq!(dispatcher.dispatched, expected_dispatched);
    }

    #[test]
    fn sos_c0_st_terminated() {
        expect_opaque_sequence(
            b"\x1bXTest\x20\xFF;xyz\x1b\\",
            OpaqueSequenceKind::Sos,
            b"Test\x20\xFF;xyz",
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn sos_bell_terminated() {
        expect_opaque_sequence(
            b"\x1bXTest\x20\xFF;xyz\x07",
            OpaqueSequenceKind::Sos,
            b"Test\x20\xFF;xyz",
            &[],
        );
    }

    #[test]
    fn sos_empty() {
        expect_opaque_sequence(
            b"\x1bX\x1b\\",
            OpaqueSequenceKind::Sos,
            &[],
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn pm_c0_st_terminated() {
        expect_opaque_sequence(
            b"\x1b^Test\x20\xFF;xyz\x1b\\",
            OpaqueSequenceKind::Pm,
            b"Test\x20\xFF;xyz",
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn pm_bell_terminated() {
        expect_opaque_sequence(
            b"\x1b^Test\x20\xFF;xyz\x07",
            OpaqueSequenceKind::Pm,
            b"Test\x20\xFF;xyz",
            &[],
        );
    }

    #[test]
    fn pm_empty() {
        expect_opaque_sequence(
            b"\x1b^\x1b\\",
            OpaqueSequenceKind::Pm,
            &[],
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn parse_kitty_apc() {
        const INPUT: &[u8] = b"\x1b_Gf=24,s=10,v=20;Zm9v\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        let expected = vec![
            Sequence::OpaqueStart(OpaqueSequenceKind::Apc),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'G'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'f'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'='),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'2'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'4'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b','),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b's'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'='),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'1'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'0'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b','),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'v'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'='),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'2'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'0'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b';'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'Z'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'm'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'9'),
            Sequence::OpaquePut(OpaqueSequenceKind::Apc, b'v'),
            Sequence::OpaqueEnd(OpaqueSequenceKind::Apc),
            Sequence::Esc(vec![], false, b'\\'),
        ];

        assert_eq!(dispatcher.dispatched, expected)
    }

    #[test]
    fn parse_kitty_apc_dispatch_params() {
        // Test that commas in control data are NOT treated as param separators
        // Only semicolons should separate control data from payload
        const INPUT: &[u8] = b"\x1b_Gf=32,s=10,v=20;AQIDBA==\x1b\\";
        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        // Verify we got an APC dispatch
        let apc_dispatch = dispatcher
            .dispatched
            .iter()
            .find(|s| matches!(s, Sequence::OpaqueEnd(OpaqueSequenceKind::Apc)));
        assert!(apc_dispatch.is_some(), "Should have APC dispatch");

        // The test in performer::handler verifies the actual param parsing
        // Here we just ensure the sequence completes correctly
    }

    #[test]
    fn apc_c0_st_terminated() {
        expect_opaque_sequence(
            b"\x1b_Test\x20\xFF;xyz\x1b\\",
            OpaqueSequenceKind::Apc,
            b"Test\x20\xFF;xyz",
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn apc_bell_terminated() {
        expect_opaque_sequence(
            b"\x1b_Test\x20\xFF;xyz\x07",
            OpaqueSequenceKind::Apc,
            b"Test\x20\xFF;xyz",
            &[],
        );
    }

    #[test]
    fn apc_empty() {
        expect_opaque_sequence(
            b"\x1b_\x1b\\",
            OpaqueSequenceKind::Apc,
            &[],
            ST_ESC_SEQUENCE,
        );
    }

    #[test]
    fn unicode() {
        const INPUT: &[u8] =
            b"\xF0\x9F\x8E\x89_\xF0\x9F\xA6\x80\xF0\x9F\xA6\x80_\xF0\x9F\x8E\x89";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 6);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('🎉'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('_'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('🦀'));
        assert_eq!(dispatcher.dispatched[3], Sequence::Print('🦀'));
        assert_eq!(dispatcher.dispatched[4], Sequence::Print('_'));
        assert_eq!(dispatcher.dispatched[5], Sequence::Print('🎉'));
    }

    #[test]
    fn invalid_utf8() {
        const INPUT: &[u8] = b"a\xEF\xBCb";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 3);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('a'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('b'));
    }

    #[test]
    fn partial_utf8() {
        const INPUT: &[u8] = b"\xF0\x9F\x9A\x80";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..2]);
        parser.advance(&mut dispatcher, &INPUT[2..3]);
        parser.advance(&mut dispatcher, &INPUT[3..]);

        assert_eq!(dispatcher.dispatched.len(), 1);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('🚀'));
    }

    #[test]
    fn partial_utf8_separating_utf8() {
        // This is different from the `partial_utf8` test since it has a multi-byte UTF8
        // character after the partial UTF8 state, causing a partial byte to be present
        // in the `partial_utf8` buffer after the 2-byte codepoint.

        // "ĸ🎉"
        const INPUT: &[u8] = b"\xC4\xB8\xF0\x9F\x8E\x89";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..]);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('ĸ'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('🎉'));
    }

    // A chunk that completes the pending character, carries a whole
    // character after it, and ends in the start of a third. Only the
    // completed character is printed from the partial buffer; the one
    // after it must reach the main loop. It used to be consumed with
    // the partial buffer and never printed.
    #[test]
    fn partial_utf8_keeps_the_character_after_the_completed_one() {
        // "ôté"
        const INPUT: &[u8] = b"\xC3\xB4t\xC3\xA9";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..4]);
        parser.advance(&mut dispatcher, &INPUT[4..]);

        assert_eq!(
            dispatcher.dispatched,
            vec![
                Sequence::Print('ô'),
                Sequence::Print('t'),
                Sequence::Print('é')
            ]
        );
    }

    // The same shape with an escape instead of a letter after the
    // completed character: the escape must reach the main loop, or the
    // sequence it starts is printed as text.
    #[test]
    fn partial_utf8_keeps_an_escape_after_the_completed_character() {
        // "ô" then CSI 1 m.
        const INPUT: &[u8] = b"\xC3\xB4\x1b[1m";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..4]);
        parser.advance(&mut dispatcher, &INPUT[4..]);

        assert_eq!(
            dispatcher.dispatched,
            vec![
                Sequence::Print('ô'),
                Sequence::Csi(vec![vec![1]], Vec::new(), false, 'm')
            ]
        );
    }

    // Every way of chunking a text with one to four byte characters
    // prints exactly its characters, in order.
    #[test]
    fn every_chunking_prints_every_character() {
        let text = "déjà vu à côté, 日本語 and 🎉🚀 then ĸ end";
        let want: Vec<Sequence> = text.chars().map(Sequence::Print).collect();
        for chunk in 1..=9 {
            let mut dispatcher = Dispatcher::default();
            let mut parser = Parser::default();
            for bytes in text.as_bytes().chunks(chunk) {
                parser.advance(&mut dispatcher, bytes);
            }
            assert_eq!(dispatcher.dispatched, want, "chunks of {chunk} bytes");
        }
    }

    #[test]
    fn partial_invalid_utf8() {
        const INPUT: &[u8] = b"a\xEF\xBCb";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..1]);
        parser.advance(&mut dispatcher, &INPUT[1..2]);
        parser.advance(&mut dispatcher, &INPUT[2..3]);
        parser.advance(&mut dispatcher, &INPUT[3..]);

        assert_eq!(dispatcher.dispatched.len(), 3);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('a'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('b'));
    }

    #[test]
    fn partial_invalid_utf8_split() {
        const INPUT: &[u8] = b"\xE4\xBF\x99\xB5";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, &INPUT[..2]);
        parser.advance(&mut dispatcher, &INPUT[2..]);

        assert_eq!(dispatcher.dispatched[0], Sequence::Print('俙'));
        assert_eq!(dispatcher.dispatched[1], Sequence::Print('�'));
    }

    #[test]
    fn partial_utf8_into_esc() {
        const INPUT: &[u8] = b"\xD8\x1b012";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 4);
        assert_eq!(dispatcher.dispatched[0], Sequence::Print('�'));
        assert_eq!(
            dispatcher.dispatched[1],
            Sequence::Esc(Vec::new(), false, b'0')
        );
        assert_eq!(dispatcher.dispatched[2], Sequence::Print('1'));
        assert_eq!(dispatcher.dispatched[3], Sequence::Print('2'));
    }

    #[test]
    fn c1s() {
        const INPUT: &[u8] = b"\x00\x1f\x80\x90\x98\x9b\x9c\x9d\x9e\x9fa";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 11);
        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(0));
        assert_eq!(dispatcher.dispatched[1], Sequence::Execute(31));
        assert_eq!(dispatcher.dispatched[2], Sequence::Execute(128));
        assert_eq!(dispatcher.dispatched[3], Sequence::Execute(144));
        assert_eq!(dispatcher.dispatched[4], Sequence::Execute(152));
        assert_eq!(dispatcher.dispatched[5], Sequence::Execute(155));
        assert_eq!(dispatcher.dispatched[6], Sequence::Execute(156));
        assert_eq!(dispatcher.dispatched[7], Sequence::Execute(157));
        assert_eq!(dispatcher.dispatched[8], Sequence::Execute(158));
        assert_eq!(dispatcher.dispatched[9], Sequence::Execute(159));
        assert_eq!(dispatcher.dispatched[10], Sequence::Print('a'));
    }

    #[test]
    fn execute_anywhere() {
        const INPUT: &[u8] = b"\x18\x1a";

        let mut dispatcher = Dispatcher::default();
        let mut parser = Parser::default();

        parser.advance(&mut dispatcher, INPUT);

        assert_eq!(dispatcher.dispatched.len(), 2);
        assert_eq!(dispatcher.dispatched[0], Sequence::Execute(0x18));
        assert_eq!(dispatcher.dispatched[1], Sequence::Execute(0x1A));
    }
}
