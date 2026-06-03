//! Doom-loop detector. Key-agnostic: the caller decides what counts as
//! "the same call." Skope keys on the per-tool fine-grained `doom_key`
//! (e.g. `read::{path}`, `cell_run::{code}`, `plan::update::{id}::{status}`)
//! combined with an outcome class (`ok`/`empty`/`error`). See
//! `run::doom_key_for_outcome`.
//!
//! Earlier versions keyed only on `(tool_name, outcome_class)` to defeat
//! argument-jiggling (`glob data/*` → `glob data/**` → …). Real-session
//! journals showed that produced too many false-positives on legitimate
//! distinct work (five different cells, five different plan ops), while
//! the argument-jiggling failure mode was never observed in practice.
//! Fine-grained keys cut the false-positive rate without losing the
//! cases that actually matter.
//!
//! 1. **Identical-streak detector.** Trip when the same key has been
//!    observed `REPEAT_LIMIT` times in a row.
//! 2. **Cycle detector.** Trip when the last `2*L` observations match the
//!    pattern `A,B,…,A,B,…` for some `L ∈ [2, 5]`. Catches A,B,A,B,A,B
//!    alternations the streak detector can't see.
//!
//! Detection is purely advisory: the caller injects a corrective user
//! message back into the conversation and lets the model try again. The
//! loop is not aborted by the detector.

/// Default repeat threshold for the identical-streak detector. Five is
/// high enough that a legitimate retry-with-fix doesn't trip, low enough
/// that a model burning context on the same empty grep gets caught
/// quickly. Override via `SkopeConfig::agent.doom_repeat_limit`.
pub const DEFAULT_REPEAT_LIMIT: u32 = 5;

/// Maximum pattern length the cycle detector considers. `L = 2` catches
/// A,B,A,B; `L = 5` catches A,B,C,D,E,A,B,C,D,E.
const MAX_CYCLE_LEN: usize = 5;

/// Sliding window of observations kept for cycle detection.
const CYCLE_WINDOW: usize = 2 * MAX_CYCLE_LEN;

#[derive(Debug)]
pub struct DoomLoopDetector {
    last_key: Option<String>,
    streak: u32,
    repeat_limit: u32,
    /// Recent observations, oldest first. Capped at `CYCLE_WINDOW`.
    window: Vec<String>,
}

impl Default for DoomLoopDetector {
    fn default() -> Self {
        Self::with_limit(DEFAULT_REPEAT_LIMIT)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DoomCheck {
    Continue,
    /// Same key observed N times back-to-back.
    Tripped {
        repeats: u32,
    },
    /// A,B,…,A,B,… pattern of length `pattern_len` repeated at least
    /// twice.
    Cycle {
        pattern_len: usize,
    },
}

impl DoomLoopDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build with a custom identical-streak threshold. Used by the agent
    /// run loop to honor `SkopeConfig::agent.doom_repeat_limit`.
    pub fn with_limit(repeat_limit: u32) -> Self {
        Self {
            last_key: None,
            streak: 0,
            repeat_limit,
            window: Vec::new(),
        }
    }

    /// Observe one tool call (by its outcome-class key). Returns the
    /// first trip condition that matches; the caller is responsible for
    /// rearming via `reset()`.
    pub fn observe(&mut self, key: &str) -> DoomCheck {
        // Streak update.
        if self.last_key.as_deref() == Some(key) {
            self.streak += 1;
        } else {
            self.last_key = Some(key.to_string());
            self.streak = 1;
        }

        // Cycle window update (bounded).
        self.window.push(key.to_string());
        if self.window.len() > CYCLE_WINDOW {
            let drop = self.window.len() - CYCLE_WINDOW;
            self.window.drain(0..drop);
        }

        if self.streak >= self.repeat_limit {
            return DoomCheck::Tripped {
                repeats: self.streak,
            };
        }

        if let Some(len) = self.find_cycle() {
            return DoomCheck::Cycle { pattern_len: len };
        }

        DoomCheck::Continue
    }

    /// Returns the shortest pattern length L (2..=MAX_CYCLE_LEN) for
    /// which the tail of the window is exactly `[pat; 2]` and `pat`
    /// itself is not constant (otherwise the streak detector covers it).
    fn find_cycle(&self) -> Option<usize> {
        for len in 2..=MAX_CYCLE_LEN {
            if self.window.len() < 2 * len {
                continue;
            }
            let tail_start = self.window.len() - 2 * len;
            let first = &self.window[tail_start..tail_start + len];
            let second = &self.window[tail_start + len..tail_start + 2 * len];
            if first != second {
                continue;
            }
            // Reject constant patterns; they're the streak detector's job.
            if first.iter().all(|k| k == &first[0]) {
                continue;
            }
            return Some(len);
        }
        None
    }

    /// Clear all state. Caller invokes after acting on a trip (so a
    /// fresh streak is required to trip again).
    pub fn reset(&mut self) {
        self.last_key = None;
        self.streak = 0;
        self.window.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observe_many(d: &mut DoomLoopDetector, keys: &[&str]) -> DoomCheck {
        let mut last = DoomCheck::Continue;
        for k in keys {
            last = d.observe(k);
        }
        last
    }

    #[test]
    fn trips_after_five_repeats() {
        let mut d = DoomLoopDetector::new();
        for _ in 0..4 {
            assert!(matches!(d.observe("a"), DoomCheck::Continue));
        }
        assert!(matches!(d.observe("a"), DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn does_not_trip_at_four() {
        let mut d = DoomLoopDetector::new();
        for _ in 0..4 {
            assert!(matches!(d.observe("a"), DoomCheck::Continue));
        }
    }

    #[test]
    fn streak_resets_on_different_key() {
        let mut d = DoomLoopDetector::new();
        for _ in 0..4 {
            d.observe("a");
        }
        // Streak broken — next "b" is at count 1, four more "b" needed.
        assert!(matches!(d.observe("b"), DoomCheck::Continue));
        for _ in 0..3 {
            assert!(matches!(d.observe("b"), DoomCheck::Continue));
        }
        assert!(matches!(d.observe("b"), DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn reset_clears_streak_and_window() {
        let mut d = DoomLoopDetector::new();
        for _ in 0..4 {
            d.observe("a");
        }
        d.reset();
        // After reset, four more "a" must not trip.
        for _ in 0..4 {
            assert!(matches!(d.observe("a"), DoomCheck::Continue));
        }
    }

    #[test]
    fn cycle_detector_catches_abab() {
        let mut d = DoomLoopDetector::new();
        // A,B,A,B → two repetitions of pattern (A,B). Cycle detector
        // should trip on the fourth observation. Neither "a" nor "b"
        // alone has hit the streak limit (5).
        d.observe("a");
        d.observe("b");
        d.observe("a");
        assert_eq!(d.observe("b"), DoomCheck::Cycle { pattern_len: 2 });
    }

    #[test]
    fn cycle_detector_catches_abc_abc() {
        let mut d = DoomLoopDetector::new();
        let trip = observe_many(&mut d, &["a", "b", "c", "a", "b", "c"]);
        assert_eq!(trip, DoomCheck::Cycle { pattern_len: 3 });
    }

    #[test]
    fn cycle_detector_picks_shortest_pattern() {
        // a,b,a,b,a,b is *both* a length-2 cycle (a,b)(a,b) and a length-3
        // cycle (a,b,a)(b,a,b). We want the shorter.
        let mut d = DoomLoopDetector::new();
        let trip = observe_many(&mut d, &["a", "b", "a", "b", "a", "b"]);
        assert_eq!(trip, DoomCheck::Cycle { pattern_len: 2 });
    }

    #[test]
    fn cycle_detector_ignores_constant_pattern() {
        // a,a,a,a is *not* a cycle (the streak detector handles it).
        // Make sure find_cycle returns None for constant tails.
        let mut d = DoomLoopDetector::new();
        d.observe("a");
        d.observe("a");
        // After two "a"s: streak=2, window=[a,a]. Tail (a)(a) is
        // constant → cycle returns None; streak hasn't tripped yet.
        let r3 = d.observe("a");
        let r4 = d.observe("a");
        assert!(matches!(r3, DoomCheck::Continue));
        assert!(matches!(r4, DoomCheck::Continue));
    }

    #[test]
    fn streak_takes_priority_over_cycle() {
        // Five identical keys also satisfy "cycle of length 1" if we
        // were sloppy. Streak wins (length-1 cycles are rejected).
        let mut d = DoomLoopDetector::new();
        let trip = observe_many(&mut d, &["a", "a", "a", "a", "a"]);
        assert_eq!(trip, DoomCheck::Tripped { repeats: 5 });
    }

    #[test]
    fn legitimate_three_step_progress_does_not_trip() {
        // The model makes three different calls in a row, then a fourth
        // that completes a non-cyclic three-step sequence. No trip.
        let mut d = DoomLoopDetector::new();
        for k in &["a", "b", "c", "d", "e"] {
            assert!(matches!(d.observe(k), DoomCheck::Continue));
        }
    }
}
