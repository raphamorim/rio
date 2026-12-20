//! The input a parser is in the middle of, kept so another one can go on
//! from the same place.

use super::{Parser, State, StringKind};

/// Heap capacity kept once a sequence is over.
const RETAIN_BYTES: usize = 64 * 1024;

/// The bytes of the sequence the input so far ends inside. They begin at
/// the last ESC, which starts a sequence afresh whatever came before it.
/// (Half a UTF-8 character, the parser holds itself.)
pub(crate) struct Continuation {
    max_bytes: usize,
    /// None where they aren't all known: past `max_bytes`, or in a
    /// sequence that began before any were kept.
    bytes: Option<Vec<u8>>,
}

impl Continuation {
    pub(crate) fn new(max_bytes: usize, parser: &Parser) -> Self {
        Self {
            max_bytes,
            bytes: (parser.state == State::Ground).then(Vec::new),
        }
    }

    /// `input` has just gone through `parser`.
    pub(crate) fn after_read(&mut self, parser: &Parser, mut input: &[u8]) {
        if parser.state == State::Ground {
            self.restart();
            return;
        }
        if let Some(esc) = memchr::memrchr(0x1B, input) {
            self.restart();
            input = &input[esc..];
        }
        if let Some(bytes) = &mut self.bytes {
            if input.len() <= self.max_bytes - bytes.len() {
                bytes.extend_from_slice(input);
            } else {
                self.bytes = None;
            }
        }
    }

    fn restart(&mut self) {
        let bytes = self.bytes.get_or_insert_default();
        crate::performer::clear_or_release(bytes, RETAIN_BYTES);
    }

    /// What brings a fresh parser to the same place in the sequence, of
    /// kind `open`. Without the C0 controls in it that were acted on as
    /// they came: any in an escape or control sequence, and those before
    /// the character that opens a string.
    pub(crate) fn replay(&self, open: StringKind) -> Option<Vec<u8>> {
        let (&esc, rest) = self.bytes.as_ref()?.split_first()?;
        let mut out = vec![esc];
        let rest = rest.iter().copied().skip_while(|b| *b < 0x20);
        match open {
            StringKind::Escape | StringKind::EscapeIntermediates | StringKind::Csi => {
                out.extend(rest.filter(|b| *b >= 0x20))
            }
            _ => out.extend(rest),
        }
        Some(out)
    }
}
