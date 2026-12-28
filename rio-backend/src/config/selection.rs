use serde::{Deserialize, Serialize};

/// Where a finished selection is copied automatically.
///
/// `primary` is the selection that middle click pastes on Linux; it is
/// written when the mouse button is released. Where a platform has none,
/// `primary` does nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyOnSelect {
    /// Copy nowhere.
    None,
    /// The primary selection only.
    #[default]
    Primary,
    /// The system clipboard only.
    Clipboard,
    /// Both.
    Both,
}

impl CopyOnSelect {
    pub fn primary(self) -> bool {
        matches!(self, CopyOnSelect::Primary | CopyOnSelect::Both)
    }

    pub fn clipboard(self) -> bool {
        matches!(self, CopyOnSelect::Clipboard | CopyOnSelect::Both)
    }
}

impl Serialize for CopyOnSelect {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match self {
            CopyOnSelect::None => "none",
            CopyOnSelect::Primary => "primary",
            CopyOnSelect::Clipboard => "clipboard",
            CopyOnSelect::Both => "both",
        })
    }
}

impl<'de> Deserialize<'de> for CopyOnSelect {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // `copy-on-select` used to be a bool that meant "also copy to the
        // system clipboard"; the primary selection was always written.
        // Old files keep that behavior: `true` is `both`, and `false` is
        // `primary`, not `none`.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Str(String),
        }

        match Raw::deserialize(d)? {
            Raw::Bool(true) => Ok(CopyOnSelect::Both),
            Raw::Bool(false) => Ok(CopyOnSelect::Primary),
            Raw::Str(s) => match s.as_str() {
                "none" => Ok(CopyOnSelect::None),
                "primary" => Ok(CopyOnSelect::Primary),
                "clipboard" => Ok(CopyOnSelect::Clipboard),
                "both" => Ok(CopyOnSelect::Both),
                other => Err(serde::de::Error::custom(format!(
                    "unknown copy-on-select value `{other}`; expected a bool or one of \
                     \"none\", \"primary\", \"clipboard\", \"both\""
                ))),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize, Serialize)]
    struct Root {
        #[serde(default, rename = "copy-on-select")]
        copy_on_select: CopyOnSelect,
    }

    fn parse(content: &str) -> Result<CopyOnSelect, toml::de::Error> {
        toml::from_str::<Root>(content).map(|root| root.copy_on_select)
    }

    #[test]
    fn unset_is_primary() {
        assert_eq!(parse("").unwrap(), CopyOnSelect::Primary);
        assert_eq!(CopyOnSelect::default(), CopyOnSelect::Primary);
    }

    #[test]
    fn words() {
        for (word, want) in [
            ("none", CopyOnSelect::None),
            ("primary", CopyOnSelect::Primary),
            ("clipboard", CopyOnSelect::Clipboard),
            ("both", CopyOnSelect::Both),
        ] {
            assert_eq!(
                parse(&format!("copy-on-select = \"{word}\"")).unwrap(),
                want
            );
        }
        assert!(parse("copy-on-select = \"everywhere\"").is_err());
    }

    #[test]
    fn a_bool_keeps_what_it_did_before() {
        // `true` copied to the clipboard and the primary selection was
        // written either way.
        assert_eq!(parse("copy-on-select = true").unwrap(), CopyOnSelect::Both);
        assert_eq!(
            parse("copy-on-select = false").unwrap(),
            CopyOnSelect::Primary
        );
    }

    #[test]
    fn destinations() {
        for (mode, primary, clipboard) in [
            (CopyOnSelect::None, false, false),
            (CopyOnSelect::Primary, true, false),
            (CopyOnSelect::Clipboard, false, true),
            (CopyOnSelect::Both, true, true),
        ] {
            assert_eq!((mode.primary(), mode.clipboard()), (primary, clipboard));
        }
    }

    #[test]
    fn round_trips_as_a_word() {
        for mode in [
            CopyOnSelect::None,
            CopyOnSelect::Primary,
            CopyOnSelect::Clipboard,
            CopyOnSelect::Both,
        ] {
            let text = toml::to_string(&Root {
                copy_on_select: mode,
            })
            .unwrap();
            assert_eq!(parse(&text).unwrap(), mode);
        }
    }
}
