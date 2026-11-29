use std::time::{Duration, Instant};

use maki_providers::{Message, Model, ModelFamily};

/// Under the ~5 min TTL providers give an untouched prompt cache, so a hit
/// arrives while the entry is still refreshable without spamming every 30s.
pub(super) const WARM_INTERVAL: Duration = Duration::from_secs(3 * 60);

/// Past this age since the last API response (e.g. after laptop sleep or a
/// long stalled tool), the short TTL cache has already lapsed, so pinging
/// would pay for a cold rewrite on an unattended session.
pub(super) const WARM_STALE_AFTER: Duration = Duration::from_secs(5 * 60);

/// Short delay before retrying a failed keep-alive ping so a transient error
/// gets another shot before TTL expires without hot-looping.
const WARM_RETRY_BACKOFF: Duration = Duration::from_secs(15);

/// Below this a cold prefill costs about as much as keeping the entry warm.
const WARM_MIN_PROMPT_TOKENS: u32 = 8_192;

/// Pings allowed per idle stretch; a completed run resets the count. Bounds
/// spend when a session sits open unattended.
pub(crate) const WARM_MAX_PINGS: u32 = 20;

/// Consecutive misses before the stretch stands down. The first miss after a
/// busy stretch only means the TTL lapsed; the next ping rewrites the cache
/// and the one after hits.
pub(crate) const WARM_MAX_MISSES: u32 = 2;

const WARM_PROMPT: &str = "[keep-alive] Automated cache refresh, not a task. Reply with: ok";
const COLD_PING_PREFIX: &str = "keep-alive ping ";

const GOOGLE_PROVIDER: &str = "google";
const GEMINI_ID_PREFIX: &str = "gemini";

/// What one `keep_warm` attempt did.
pub(super) enum WarmOutcome {
    /// A request went out; the value is what it read back from the cache,
    /// `0` meaning the provider served it cold.
    Sent(u32),
    /// A request went out but no usage came back. It still counts toward the
    /// budget, so a dead provider cannot ping forever.
    Failed,
    /// Nothing went out this stretch: stand down until the next run.
    StandDown,
}

/// Google's implicit cache has no fixed short eviction policy like Anthropic's
/// ephemeral TTL, so periodic idle pings burn tokens without protecting a cache
/// window. Gateways report Gemini as `Generic`, so the bare id decides too.
pub(super) fn model_eligible(model: &Model) -> bool {
    let bare_id = model.id.rsplit('/').next().unwrap_or(&model.id);
    model.family != ModelFamily::Gemini
        && !bare_id.starts_with(GEMINI_ID_PREFIX)
        && model.provider.as_ref() != GOOGLE_PROVIDER
}

/// Turns a keep-warm outcome into the warning reason shown in the
/// `CacheMissPrompt` confirmation gate, or `None` when the cache stayed warm.
pub(crate) fn miss_notification(
    cache_read: u32,
    ping: u32,
    drift_reason: Option<&str>,
) -> Option<String> {
    if let Some(reason) = drift_reason {
        return Some(format!("outbound cache guard: {reason}"));
    }
    (cache_read == 0).then(|| format!("{COLD_PING_PREFIX}{ping}/{WARM_MAX_PINGS} missed"))
}

pub(crate) fn is_cold_ping_reason(reason: &str) -> bool {
    reason.starts_with(COLD_PING_PREFIX)
}

/// Whether the idle timer may arm another ping: keep-warm on, model eligible,
/// budget left, and nothing that stood the stretch down.
pub(super) fn warm_scheduled(enabled: bool, model: &Model, pings: u32, stop: bool) -> bool {
    enabled && model_eligible(model) && !stop && pings < WARM_MAX_PINGS
}

/// Computes the next keep-warm fire time anchored to `last_api_at` (when the
/// last API response was actually received) rather than `now`.
///
/// Returns `None` once the cache is already past [`WARM_STALE_AFTER`], so a
/// laptop sleep or long post-turn stall stands down instead of paying for a
/// cold rebuild on an idle session.
pub(super) fn next_deadline(
    last_api_at: Instant,
    now: Instant,
    failed_at: Option<Instant>,
) -> Option<Instant> {
    let stale_at = last_api_at + WARM_STALE_AFTER;
    if now >= stale_at {
        return None;
    }
    let target = last_api_at + WARM_INTERVAL;
    let fire_at = match failed_at {
        Some(at) => target.max(at + WARM_RETRY_BACKOFF),
        None => target.max(now),
    };
    (fire_at < stale_at).then_some(fire_at)
}

pub(super) fn warm_due(prompt_tokens: u32) -> bool {
    prompt_tokens >= WARM_MIN_PROMPT_TOKENS
}

/// The ping replays the conversation verbatim plus one user turn (providers
/// require the last message to be a user turn). The extra turn never enters
/// the real history, so the next real request's prefix - the part the cache
/// actually holds - matches what this request read.
pub(super) fn warm_messages(snapshot: &[Message]) -> Vec<Message> {
    let mut messages = Vec::with_capacity(snapshot.len() + 1);
    messages.extend_from_slice(snapshot);
    messages.push(Message::user(WARM_PROMPT.into()));
    messages
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use maki_providers::model::{ModelPricing, ModelTier};
    use test_case::test_case;

    use super::*;

    fn test_model(provider: &str, family: ModelFamily) -> Model {
        Model {
            id: "test-model".into(),
            provider: Arc::<str>::from(provider),
            tier: ModelTier::Medium,
            family,
            supports_vision_override: None,
            supports_fast_override: None,
            supports_tool_examples_override: None,
            thinking_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: None,
            turn_output_tokens: None,
            context_window: 200_000,
            thinking_fields: None,
        }
    }

    #[test]
    fn warm_messages_appends_the_ping_without_touching_the_snapshot() {
        let snapshot = vec![Message::user("real prompt".into())];
        let messages = warm_messages(&snapshot);
        assert_eq!(messages.len(), 2);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(messages[0].first_text_content(), Some("real prompt"));
        assert_eq!(
            messages.last().map(Message::first_text_content),
            Some(Some(WARM_PROMPT))
        );
    }

    #[test]
    fn warm_due_skips_small_prompts() {
        assert!(!warm_due(WARM_MIN_PROMPT_TOKENS - 1));
        assert!(warm_due(WARM_MIN_PROMPT_TOKENS));
    }

    #[test_case("google", ModelFamily::Gemini, false ; "native_google")]
    #[test_case("google", ModelFamily::Generic, false ; "google_provider_other_family")]
    #[test_case("aperture", ModelFamily::Gemini, false ; "aperture_gemini")]
    #[test_case("anthropic", ModelFamily::Claude, true ; "anthropic")]
    #[test_case("openai", ModelFamily::Gpt, true ; "openai")]
    fn model_eligibility_skips_google(provider: &str, family: ModelFamily, expected: bool) {
        let model = test_model(provider, family);
        assert_eq!(model_eligible(&model), expected);
    }

    /// Gateways stamp `Generic` on every model, so the id is what says Gemini.
    #[test_case("openrouter", "google/gemini-3.8-flash", false ; "openrouter_gemini")]
    #[test_case("copilot", "gemini-3-pro-preview", false ; "copilot_gemini")]
    #[test_case("requesty", "google/gemini-4-neon", false ; "requesty_gemini")]
    #[test_case("openrouter", "anthropic/claude-sonnet-5", true ; "openrouter_claude")]
    fn model_eligibility_skips_proxied_gemini(provider: &str, id: &str, expected: bool) {
        let model = Model {
            id: id.into(),
            ..test_model(provider, ModelFamily::Generic)
        };
        assert_eq!(model_eligible(&model), expected);
    }

    #[test]
    fn warm_scheduled_stops_on_spent_budget_miss_disabled_or_google() {
        let claude = test_model("anthropic", ModelFamily::Claude);
        let gemini = test_model("google", ModelFamily::Gemini);
        assert!(warm_scheduled(true, &claude, 0, false));
        assert!(warm_scheduled(true, &claude, WARM_MAX_PINGS - 1, false));
        assert!(
            !warm_scheduled(true, &claude, WARM_MAX_PINGS, false),
            "budget spent"
        );
        assert!(!warm_scheduled(true, &claude, 0, true), "last ping missed");
        assert!(!warm_scheduled(false, &claude, 0, false), "keep-warm off");
        assert!(
            !warm_scheduled(true, &gemini, 0, false),
            "google disabled for keep-warm"
        );
    }

    #[test_case(11_000, 1, None, None ; "warm_hit_stays_silent")]
    #[test_case(0, 2, None, Some("keep-alive ping 2/20 missed") ; "cold_ping_notifies")]
    #[test_case(0, 1, Some("`thinking` changed"), Some("outbound cache guard: `thinking` changed") ; "outbound_drift_notifies_reason")]
    fn miss_notification_reports_drift_and_cold_pings(
        cache_read: u32,
        ping: u32,
        drift: Option<&str>,
        expected: Option<&str>,
    ) {
        assert_eq!(
            miss_notification(cache_read, ping, drift).as_deref(),
            expected
        );
    }

    #[test_case(0,   None,      Some(180) ; "fresh_api_schedules_three_minutes_from_api")]
    #[test_case(120, None,      Some(180) ; "slow_post_tool_fires_with_remaining_time")]
    #[test_case(210, None,      Some(210) ; "overdue_but_under_ttl_fires_immediately")]
    #[test_case(300, None,      None      ; "past_ttl_stands_down")]
    #[test_case(190, Some(190), Some(205) ; "failed_ping_backs_off_shortly_before_ttl")]
    #[test_case(290, Some(290), None      ; "failed_ping_whose_retry_crosses_ttl_stands_down")]
    fn next_deadline_anchors_to_last_api_response(
        now_offset_secs: u64,
        failed_offset_secs: Option<u64>,
        expected_offset_secs: Option<u64>,
    ) {
        let base = Instant::now();
        let now = base + Duration::from_secs(now_offset_secs);
        let failed = failed_offset_secs.map(|s| base + Duration::from_secs(s));
        let got = next_deadline(base, now, failed);
        let expected = expected_offset_secs.map(|s| base + Duration::from_secs(s));
        assert_eq!(got, expected);
    }
}
