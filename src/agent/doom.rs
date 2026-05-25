//! Doom-loop detector: trip when the same `(tool, normalized args)` is
//! issued N times in a row by the model in a single agent run.
//!
//! Minimal middleware. Behavior on trip:
//! - Append a `doom_loop` notebook entry.
//! - Inject an instructive tool_result instead of the real one back into
//!   the model so it has a chance to escape.

const REPEAT_LIMIT: u32 = 3;

#[derive(Debug, Default)]
pub struct DoomLoopDetector {
    last_key: Option<String>,
    streak: u32,
}

#[derive(Debug)]
pub enum DoomCheck {
    Continue,
    Tripped { repeats: u32 },
}

impl DoomLoopDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe a tool call. Returns `Tripped` when the same key has been
    /// observed `REPEAT_LIMIT` times in a row.
    pub fn observe(&mut self, key: &str) -> DoomCheck {
        if self.last_key.as_deref() == Some(key) {
            self.streak += 1;
        } else {
            self.last_key = Some(key.to_string());
            self.streak = 1;
        }
        if self.streak >= REPEAT_LIMIT {
            DoomCheck::Tripped {
                repeats: self.streak,
            }
        } else {
            DoomCheck::Continue
        }
    }

    /// Clear the streak. Called after a tool call succeeds: the detector
    /// is meant to catch "the model is genuinely stuck", not "the model
    /// retried twice and got it right the third time". Progress between
    /// calls should reset the counter.
    pub fn reset(&mut self) {
        self.last_key = None;
        self.streak = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_after_three_repeats() {
        let mut d = DoomLoopDetector::new();
        assert!(matches!(d.observe("a"), DoomCheck::Continue));
        assert!(matches!(d.observe("a"), DoomCheck::Continue));
        assert!(matches!(d.observe("a"), DoomCheck::Tripped { repeats: 3 }));
    }

    #[test]
    fn resets_on_different_key() {
        let mut d = DoomLoopDetector::new();
        d.observe("a");
        d.observe("a");
        assert!(matches!(d.observe("b"), DoomCheck::Continue));
        assert!(matches!(d.observe("b"), DoomCheck::Continue));
    }

    #[test]
    fn reset_clears_streak() {
        let mut d = DoomLoopDetector::new();
        d.observe("a");
        d.observe("a");
        d.reset();
        // After reset, two more "a" must not trip — the streak counter
        // and the last_key memory are both cleared.
        assert!(matches!(d.observe("a"), DoomCheck::Continue));
        assert!(matches!(d.observe("a"), DoomCheck::Continue));
    }
}
