//! The input a parser is in the middle of, kept so another one can go on
//! from the same place.

use super::{Parser, Perform, State};

/// Heap capacity kept once a sequence is over.
const RETAIN_BYTES: usize = 64 * 1024;

/// The bytes of the sequence the input so far ends inside, kept a read at
/// a time. An ESC starts a sequence afresh whatever the parser was in, so
/// they begin at the last one. (Half a UTF-8 character, the parser holds
/// itself.)
pub(crate) struct Continuation {
    max_bytes: usize,
    bytes: Vec<u8>,
    /// The sequence's beginning isn't known: it took more than `max_bytes`,
    /// or began before anything was kept.
    lost: bool,
}

impl Continuation {
    pub(crate) fn new(max_bytes: usize, parser: &Parser) -> Self {
        Self {
            max_bytes,
            bytes: Vec::new(),
            lost: parser.state != State::Ground,
        }
    }

    /// `input` has just gone through `parser`.
    pub(crate) fn after_read(&mut self, parser: &Parser, input: &[u8]) {
        if parser.state == State::Ground {
            self.restart();
            return;
        }
        let input = match memchr::memrchr(0x1B, input) {
            Some(start) => {
                self.restart();
                &input[start..]
            }
            None => input,
        };
        if self.lost || input.len() > self.max_bytes - self.bytes.len() {
            self.lost = true;
            self.bytes = Vec::new();
        } else {
            self.bytes.extend_from_slice(input);
        }
    }

    fn restart(&mut self) {
        self.lost = false;
        crate::performer::clear_or_release(&mut self.bytes, RETAIN_BYTES);
    }

    /// What brings a fresh parser to where this one's sequence is, without
    /// doing again what the sequence has done: a C0 control inside a
    /// control sequence is acted on as it comes and leaves no trace in it.
    pub(crate) fn replay(&self) -> Option<Vec<u8>> {
        if self.lost {
            return None;
        }
        #[derive(Default)]
        struct Executed(bool);
        impl Perform for Executed {
            fn execute(&mut self, _byte: u8) {
                self.0 = true;
            }
        }
        let (&esc, rest) = self.bytes.split_first()?;
        let mut out = Vec::with_capacity(self.bytes.len());
        out.push(esc);
        let mut parser = Parser {
            state: State::Escape,
            ..Parser::default()
        };
        for (i, &byte) in rest.iter().enumerate() {
            // A string acts on nothing before it ends.
            if parser.open_string().is_some_and(|kind| kind.is_string()) {
                out.extend_from_slice(&rest[i..]);
                break;
            }
            let mut executed = Executed::default();
            parser.change_state(&mut executed, byte);
            if !executed.0 {
                out.push(byte);
            }
        }
        Some(out)
    }
}
