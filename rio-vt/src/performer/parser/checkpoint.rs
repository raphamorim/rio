//! Where the input stands between reads, for a checkpoint: between
//! sequences, or inside one ([`StringKind`]), which can be dropped.

use super::{Parser, Perform, State};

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
    /// what follows. A BEL (OSC, APC, SOS, PM) or a final byte is part of
    /// it (not an 8-bit ST: a string's payload is UTF-8, which a C1 control
    /// would cut short); an ESC, CAN or SUB ends it and is parsed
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
    pub(super) fn is_string(self) -> bool {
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

impl Parser {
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
    /// three bytes. (How long it has been open is the caller's to count:
    /// the input since [`is_ground`](Self::is_ground) last held.)
    #[inline]
    pub fn open_string(&self) -> Option<StringKind> {
        StringKind::of(self.state)
    }

    /// The bytes of a UTF-8 character the input so far ends inside.
    #[inline]
    pub(crate) fn partial_utf8(&self) -> &[u8] {
        &self.partial_utf8[..self.partial_utf8_len]
    }

    /// Drop the sequence the parser is in ([`open_string`](Self::open_string))
    /// without acting on what is still to act on: back between
    /// sequences. The parser's own part; see `Processor::abort_string` for
    /// the performer's. The rest of it, still to come, is the caller's to
    /// skip ([`StringKind::rest`]): parsed from here it is text.
    pub fn abort_string(&mut self) -> Option<StringKind> {
        let kind = self.open_string()?;
        self.osc_raw.clear();
        self.osc_num_params = 0;
        self.reset_params();
        self.state = State::Ground;
        Some(kind)
    }
}
