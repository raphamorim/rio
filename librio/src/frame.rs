//! Client discovery helpers for OSC 8635. Feed only decoded control
//! sequences from the input parser, never pasted text or raw key bytes.

/// Send in one write. DA1 bounds discovery on ordered peers.
pub const PROBE: &[u8] = b"\x1b]8635;frame;?\x1b\\\x1b[c";

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    #[default]
    Unsupported,
    Basic,
}

#[derive(Default)]
pub struct Discovery {
    basic: bool,
    done: bool,
}

impl Discovery {
    /// Pass complete decoded OSC bodies without the introducer or terminator.
    /// Returns false for unrelated traffic. Late answers cannot upgrade a
    /// session after DA1 or timeout.
    pub fn osc(&mut self, body: &[u8]) -> bool {
        match body {
            b"8635;frame;v1" => self.basic |= !self.done,
            _ => return false,
        }
        true
    }

    /// Handle the body of a complete primary device attributes reply
    /// (including final c). Secondary DA and keyboard sequences pass through.
    pub fn primary_da(&mut self, body: &[u8]) -> Option<Support> {
        let params = body.strip_prefix(b"?")?.strip_suffix(b"c")?;
        if params
            .split(|b| *b == b';')
            .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
        {
            Some(self.finish())
        } else {
            None
        }
    }

    /// The caller can start early on a positive answer.
    pub fn complete(&self) -> bool {
        self.done || self.basic
    }

    /// Call on parsed primary DA, timeout or completion. On transports
    /// known to reorder answers, ignore DA and wait for completion/timeout.
    pub fn finish(&mut self) -> Support {
        self.done = true;
        if self.basic {
            Support::Basic
        } else {
            Support::Unsupported
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_handles_da_timeout_and_reordering() {
        let mut d = Discovery::default();
        assert!(!d.osc(b"8635;frame;tick;1;0"));
        assert_eq!(d.primary_da(b">0;1c"), None);
        assert_eq!(d.primary_da(b"?62;4c"), Some(Support::Unsupported));
        d.osc(b"8635;frame;v1");
        assert_eq!(d.finish(), Support::Unsupported);
        let mut d = Discovery::default();
        d.osc(b"8635;frame;v1");
        assert_eq!(d.finish(), Support::Basic);
        let mut d = Discovery::default();
        d.osc(b"8635;frame;timing;v1");
        assert!(!d.complete());
        d.osc(b"8635;frame;v1");
        assert!(d.complete());
        assert_eq!(d.finish(), Support::Basic);
    }
}
