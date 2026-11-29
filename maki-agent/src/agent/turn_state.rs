use maki_providers::TokenUsage;
use serde::{Deserialize, Serialize};

/// Tokens of expected-vs-actual `cache_read` deviation that flags a
/// prompt-cache miss.
pub const CACHE_MISS_DEVIANCE: u32 = 10_000;

/// One tool call dispatched during a turn: the args it was invoked with, how
/// long it ran, and whether it errored. Built by
/// `tool_dispatch::process_tool_calls` and emitted on `AgentEvent::TurnToolsDone`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub id: String,
    pub tool: String,
    pub args: serde_json::Value,
    pub duration_ms: u64,
    pub is_error: bool,
}

/// Tracks the expected prompt-cache high-water mark across turns of a run.
///
/// The first request establishes the baseline (never flagged as a miss); each
/// subsequent request compares the API's reported `cache_read` against the
/// prior high-water mark and returns `Some(expected)` when the shortfall
/// reaches [`CACHE_MISS_DEVIANCE`].
#[derive(Debug, Default)]
pub struct CacheMissTracker {
    overhead_estimate: u32,
    expected_cached: Option<u32>,
}

impl CacheMissTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed_overhead(&mut self, overhead: impl FnOnce() -> u32) {
        if self.expected_cached.is_none() {
            self.overhead_estimate = overhead();
        }
    }

    pub fn record_usage(&mut self, usage: &TokenUsage) -> Option<u32> {
        let total = usage.total_input();
        match self.expected_cached {
            None => {
                let cached = usage.cache_read + usage.cache_creation;
                let overhead = if cached > 0 {
                    cached
                } else {
                    self.overhead_estimate
                };
                self.expected_cached = Some(overhead.max(total));
                None
            }
            Some(expected) => {
                let is_miss = expected.saturating_sub(usage.cache_read) >= CACHE_MISS_DEVIANCE;
                self.expected_cached = Some(expected.max(total));
                is_miss.then_some(expected)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    fn usage(input: u32, cache_read: u32, cache_creation: u32) -> TokenUsage {
        TokenUsage {
            input,
            output: 100,
            cache_creation,
            cache_read,
            ..Default::default()
        }
    }

    #[test_case(50_000, 45_000, None               ; "below_deviance_not_a_miss")]
    #[test_case(50_000, 40_000, Some(50_000)       ; "at_deviance_is_a_miss")]
    #[test_case(50_000, 52_000, None               ; "exceeding_expected_not_a_miss")]
    fn cache_miss_threshold(turn1_total: u32, turn2_cache_read: u32, expected: Option<u32>) {
        let mut tracker = CacheMissTracker::new();
        tracker.seed_overhead(|| 5_000);
        assert_eq!(tracker.record_usage(&usage(0, 0, turn1_total)), None);
        assert_eq!(
            tracker.record_usage(&usage(
                turn1_total.saturating_sub(turn2_cache_read),
                turn2_cache_read,
                0
            )),
            expected
        );
    }

    #[test]
    fn first_turn_without_cache_falls_back_to_overhead_estimate() {
        let mut tracker = CacheMissTracker::new();
        tracker.seed_overhead(|| 20_000);
        assert_eq!(tracker.record_usage(&usage(5_000, 0, 0)), None);
        assert_eq!(tracker.record_usage(&usage(21_000, 0, 0)), Some(20_000));
    }
}
