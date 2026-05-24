//! Autonomy levels: L2 (default, prompt on dangerous) and L3 (full auto).

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Autonomy {
    /// Default. Prompt only on dangerous actions (file_delete) and on any
    /// tool call where the model set `require_approval: true`.
    #[default]
    L2,
    /// Yolo. No prompts inside the allow-list; out-of-allow-list still
    /// hard-denied. Doom-loop logs only.
    L3,
}

impl Autonomy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Autonomy::L2 => "L2",
            Autonomy::L3 => "L3",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "L2" | "l2" => Some(Autonomy::L2),
            "L3" | "l3" => Some(Autonomy::L3),
            _ => None,
        }
    }
}

impl std::fmt::Display for Autonomy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip() {
        for level in [Autonomy::L2, Autonomy::L3] {
            assert_eq!(Autonomy::parse(level.as_str()), Some(level));
        }
        assert_eq!(Autonomy::parse("L1"), None);
        assert_eq!(Autonomy::parse("hello"), None);
    }

    #[test]
    fn default_is_l2() {
        assert_eq!(Autonomy::default(), Autonomy::L2);
    }
}
