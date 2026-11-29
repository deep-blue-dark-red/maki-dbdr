//! Outbound prompt-cache drift detector.
//!
//! Compares each request's cache-relevant envelope (URI, protocol-specific
//! headers and JSON fields) and normalized message prefix
//! against the previous turn in the same session, right before bytes leave the
//! HTTP client in [`crate::providers::send_api_request`].
//!
//! Generic hashing and diffing live once here; protocol differences are encoded
//! as static [`CacheProfile`] tables (`ANTHROPIC`, `GOOGLE`, `OPENAI_RESPONSES`,
//! `OPENAI_CHAT`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{LazyLock, Mutex};

use isahc::http::HeaderMap;
use serde_json::Value;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const CACHE_CONTROL_KEY: &str = "cache_control";
const SYSTEM_KEY: &str = "system";
const TOOLS_KEY: &str = "tools";

/// Protocol-specific cache key definition passed by each transport into
/// `send_api_request`.
#[derive(Clone, Copy)]
pub struct CacheProfile {
    pub array_key: &'static str,
    /// Dotted JSON paths outside `array_key` that invalidate the server cache
    /// when modified.
    pub cache_key_fields: &'static [&'static str],
    /// Lowercase HTTP header names that affect cache key or routing affinity.
    pub cache_key_headers: &'static [&'static str],
    /// Optional object key skipped while hashing messages (e.g. Anthropic's
    /// sliding `cache_control` markers) so normalization allocates nothing.
    pub ignore_message_key: Option<&'static str>,
    /// Optional single-request invariant (e.g. Anthropic missing breakpoints).
    pub check_body: Option<fn(&Value) -> Option<DriftReason>>,
}

pub const ANTHROPIC: CacheProfile = CacheProfile {
    array_key: "messages",
    cache_key_fields: &[
        "model",
        "system",
        "tools",
        "thinking",
        "output_config",
        "speed",
    ],
    cache_key_headers: &["anthropic-beta"],
    ignore_message_key: Some(CACHE_CONTROL_KEY),
    check_body: Some(check_anthropic_breakpoints),
};

pub const GOOGLE: CacheProfile = CacheProfile {
    array_key: "contents",
    cache_key_fields: &[
        "systemInstruction",
        "tools",
        "generationConfig.thinkingConfig",
    ],
    cache_key_headers: &[],
    ignore_message_key: None,
    check_body: None,
};

pub const OPENAI_RESPONSES: CacheProfile = CacheProfile {
    array_key: "input",
    cache_key_fields: &[
        "model",
        "instructions",
        "tools",
        "reasoning",
        "prompt_cache_key",
        "service_tier",
    ],
    cache_key_headers: &["x-affinity"],
    ignore_message_key: None,
    check_body: None,
};

pub const OPENAI_CHAT: CacheProfile = CacheProfile {
    array_key: "messages",
    cache_key_fields: &[
        "model",
        "tools",
        "reasoning_effort",
        "thinking",
        "thinking_budget_tokens",
        "session_id",
        "cache_control",
    ],
    cache_key_headers: &["x-affinity"],
    ignore_message_key: Some(CACHE_CONTROL_KEY),
    check_body: None,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftReason {
    EndpointChanged,
    HeaderChanged(&'static str),
    FieldChanged(&'static str),
    HistoryShrank { prev: usize, cur: usize },
    PrefixMutated { index: usize },
    MissingCacheControl,
}

impl fmt::Display for DriftReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndpointChanged => f.write_str("endpoint changed"),
            Self::HeaderChanged(h) => write!(f, "header `{h}` changed"),
            Self::FieldChanged(field) => write!(f, "`{field}` changed"),
            Self::HistoryShrank { prev, cur } => {
                write!(f, "history shrank ({prev} -> {cur} msgs)")
            }
            Self::PrefixMutated { index } => write!(f, "prefix message #{index} mutated"),
            Self::MissingCacheControl => f.write_str("missing cache_control breakpoint"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDrift {
    pub reasons: Vec<DriftReason>,
}

impl CacheDrift {
    pub fn summary(&self) -> String {
        self.reasons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum CheckMode {
    Record,
    VerifyOnly,
    #[default]
    Bypass,
}

#[derive(Default)]
struct SessionState {
    last: Option<Fingerprint>,
    last_drift: Option<CacheDrift>,
    mode: CheckMode,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, SessionState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Restores the session's previous [`CheckMode`] when dropped.
pub struct ModeGuard {
    session_id: String,
    previous: CheckMode,
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = SESSIONS.lock()
            && let Some(state) = map.get_mut(&self.session_id)
        {
            state.mode = self.previous;
        }
    }
}

fn enter_mode(session_id: &str, mode: CheckMode) -> ModeGuard {
    let previous = SESSIONS
        .lock()
        .map(|mut map| {
            let state = map.entry(session_id.to_owned()).or_default();
            std::mem::replace(&mut state.mode, mode)
        })
        .unwrap_or_default();
    ModeGuard {
        session_id: session_id.to_owned(),
        previous,
    }
}

/// Records the next outbound request as the main-session baseline and reports
/// any drift against the previous recorded turn. Callers that do not hold a
/// `record` or `verify_only` guard default to `Bypass`, so side calls
/// (compaction, subagents, rename, checkpoint) cannot clobber the baseline.
pub fn record(session_id: &str) -> ModeGuard {
    enter_mode(session_id, CheckMode::Record)
}

/// Checks the next outbound request against the last recorded turn without
/// overwriting it; drift aborts the send with `AgentError::CacheDrift`.
pub fn verify_only(session_id: &str) -> ModeGuard {
    enter_mode(session_id, CheckMode::VerifyOnly)
}

/// Clears the stored baseline for `session_id` (e.g. after compaction rewrote
/// history).
pub fn clear(session_id: &str) {
    if let Ok(mut map) = SESSIONS.lock() {
        map.remove(session_id);
    }
}

/// Returns and clears the most recent outbound drift detected on a recorded
/// turn in `session_id`.
pub fn take_last_drift(session_id: &str) -> Option<CacheDrift> {
    SESSIONS.lock().ok()?.get_mut(session_id)?.last_drift.take()
}

/// Inspect an outbound request in `send_api_request`.
///
/// In `Record` mode, returns `Ok(Some(drift))` when drift occurred (so callers
/// can log it and continue). In `VerifyOnly` mode (used by keep-warm pings),
/// returns `Err(drift)` so `send_api_request` aborts before hitting the wire.
pub(crate) fn inspect(
    session_id: &str,
    uri: &str,
    headers: &HeaderMap,
    body: &Value,
    profile: &CacheProfile,
) -> Result<Option<CacheDrift>, CacheDrift> {
    let mode = {
        let map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(session_id).map_or(CheckMode::Bypass, |s| s.mode)
    };
    if mode == CheckMode::Bypass {
        return Ok(None);
    }

    // Hash outside the global lock so parallel tabs/subagents never contend.
    let current = Fingerprint::compute(uri, headers, body, profile);
    let body_issue = profile.check_body.and_then(|check| check(body));

    let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    let state = map.entry(session_id.to_owned()).or_default();
    if state.mode == CheckMode::Bypass {
        return Ok(None);
    }

    let drift = match &state.last {
        Some(prev) => prev.diff(&current, body_issue),
        None => body_issue.map(|reason| CacheDrift {
            reasons: vec![reason],
        }),
    };

    match state.mode {
        CheckMode::VerifyOnly => match drift {
            Some(d) => Err(d),
            None => Ok(None),
        },
        CheckMode::Record => {
            state.last = Some(current);
            state.last_drift = drift.clone();
            Ok(drift)
        }
        CheckMode::Bypass => Ok(None),
    }
}

struct Fingerprint {
    uri: String,
    header_hashes: Vec<(&'static str, u64)>,
    field_hashes: Vec<(&'static str, u64)>,
    msg_hashes: Vec<u64>,
}

impl Fingerprint {
    fn compute(uri: &str, headers: &HeaderMap, body: &Value, profile: &CacheProfile) -> Self {
        let header_hashes = profile
            .cache_key_headers
            .iter()
            .map(|&name| (name, hash_header(headers, name)))
            .collect();
        let field_hashes = profile
            .cache_key_fields
            .iter()
            .map(|&path| {
                let h = lookup_path(body, path).map_or(0, |v| hash_json(v, None));
                (path, h)
            })
            .collect();
        let msg_hashes = body
            .get(profile.array_key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|msg| hash_json(msg, profile.ignore_message_key))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            uri: uri.to_owned(),
            header_hashes,
            field_hashes,
            msg_hashes,
        }
    }

    fn diff(&self, cur: &Self, body_issue: Option<DriftReason>) -> Option<CacheDrift> {
        let mut reasons = Vec::new();
        if self.uri != cur.uri {
            reasons.push(DriftReason::EndpointChanged);
        }
        for (&(name, prev_h), &(_, cur_h)) in self.header_hashes.iter().zip(&cur.header_hashes) {
            if prev_h != cur_h {
                reasons.push(DriftReason::HeaderChanged(name));
            }
        }
        for (&(field, prev_h), &(_, cur_h)) in self.field_hashes.iter().zip(&cur.field_hashes) {
            if prev_h != cur_h {
                reasons.push(DriftReason::FieldChanged(field));
            }
        }
        if cur.msg_hashes.len() < self.msg_hashes.len() {
            reasons.push(DriftReason::HistoryShrank {
                prev: self.msg_hashes.len(),
                cur: cur.msg_hashes.len(),
            });
        }
        let shared = self.msg_hashes.len().min(cur.msg_hashes.len());
        if let Some(index) = (0..shared).find(|&i| self.msg_hashes[i] != cur.msg_hashes[i]) {
            reasons.push(DriftReason::PrefixMutated { index });
        }
        if let Some(reason) = body_issue {
            reasons.push(reason);
        }
        (!reasons.is_empty()).then_some(CacheDrift { reasons })
    }
}

fn lookup_path<'a>(mut value: &'a Value, path: &str) -> Option<&'a Value> {
    for segment in path.split('.') {
        value = value.get(segment)?;
    }
    Some(value)
}

fn fnv_write(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn hash_json(value: &Value, skip_key: Option<&str>) -> u64 {
    let mut h = FNV_OFFSET;
    hash_json_into(&mut h, value, skip_key);
    h
}

fn hash_json_into(h: &mut u64, value: &Value, skip_key: Option<&str>) {
    match value {
        Value::Null => fnv_write(h, b"N"),
        Value::Bool(b) => fnv_write(h, if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            fnv_write(h, b"#");
            fnv_write(h, n.to_string().as_bytes());
        }
        Value::String(s) => {
            fnv_write(h, b"S");
            fnv_write(h, &(s.len() as u64).to_le_bytes());
            fnv_write(h, s.as_bytes());
        }
        Value::Array(items) => {
            fnv_write(h, b"[");
            fnv_write(h, &(items.len() as u64).to_le_bytes());
            for item in items {
                hash_json_into(h, item, skip_key);
            }
            fnv_write(h, b"]");
        }
        Value::Object(map) => {
            let count = map.keys().filter(|k| skip_key != Some(k.as_str())).count();
            fnv_write(h, b"{");
            fnv_write(h, &(count as u64).to_le_bytes());
            for (k, v) in map {
                if skip_key == Some(k.as_str()) {
                    continue;
                }
                fnv_write(h, &(k.len() as u64).to_le_bytes());
                fnv_write(h, k.as_bytes());
                hash_json_into(h, v, skip_key);
            }
            fnv_write(h, b"}");
        }
    }
}

fn hash_header(headers: &HeaderMap, name: &str) -> u64 {
    let mut vals: Vec<&[u8]> = headers.get_all(name).iter().map(|v| v.as_bytes()).collect();
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let mut h = FNV_OFFSET;
    for v in vals {
        fnv_write(&mut h, &(v.len() as u64).to_le_bytes());
        fnv_write(&mut h, v);
    }
    h
}

fn contains_cache_control(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(CACHE_CONTROL_KEY) || map.values().any(contains_cache_control)
        }
        Value::Array(items) => items.iter().any(contains_cache_control),
        _ => false,
    }
}

fn check_anthropic_breakpoints(body: &Value) -> Option<DriftReason> {
    let has_messages = body
        .get(ANTHROPIC.array_key)
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if !has_messages {
        return None;
    }
    let has_bp = [SYSTEM_KEY, TOOLS_KEY, ANTHROPIC.array_key]
        .iter()
        .filter_map(|k| body.get(*k))
        .any(contains_cache_control);
    (!has_bp).then_some(DriftReason::MissingCacheControl)
}

#[cfg(test)]
mod tests {
    use isahc::http::HeaderValue;
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const GOOGLE_URI: &str = "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse";
    const ANTHROPIC_URI: &str = "https://api.anthropic.com/v1/messages";
    const API_KEY_A: &str = "key-alpha";
    const API_KEY_B: &str = "key-beta";
    const SIGV4_AT_TURN: &str =
        "AWS4-HMAC-SHA256 Credential=AKID/20261130/us-east-1/bedrock/aws4_request, Signature=aaaa";
    const SIGV4_AT_PING: &str =
        "AWS4-HMAC-SHA256 Credential=AKID/20261130/us-east-1/bedrock/aws4_request, Signature=bbbb";

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(k, v) in pairs {
            map.insert(
                isahc::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    }

    fn google_body(thinking: Option<Value>, msgs: Vec<Value>) -> Value {
        let mut body = json!({
            "systemInstruction": {"parts": [{"text": "sys"}]},
            "tools": [{"functionDeclarations": [{"name": "read"}]}],
            "contents": msgs,
            "generationConfig": {"maxOutputTokens": 16384},
        });
        if let Some(tc) = thinking {
            body["generationConfig"]["thinkingConfig"] = tc;
        }
        body
    }

    fn anthropic_body(msgs: Vec<Value>) -> Value {
        json!({
            "model": "claude-sonnet-5",
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "read", "cache_control": {"type": "ephemeral"}}],
            "thinking": {"type": "adaptive"},
            "max_tokens": 16384,
            "messages": msgs,
        })
    }

    #[test]
    fn google_append_with_same_envelope_has_no_drift() {
        let sid = "test_google_clean_append";
        clear(sid);
        let h = headers_with(&[("x-goog-api-key", API_KEY_A)]);
        let tc = Some(json!({"includeThoughts": true, "thinkingLevel": "high"}));
        let turn1 = google_body(
            tc.clone(),
            vec![json!({"role": "user", "parts": [{"text": "hi"}]})],
        );
        let turn2 = google_body(
            tc,
            vec![
                json!({"role": "user", "parts": [{"text": "hi"}]}),
                json!({"role": "model", "parts": [{"text": "hello"}]}),
                json!({"role": "user", "parts": [{"text": "next"}]}),
            ],
        );

        let _rec = record(sid);
        assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn1, &GOOGLE), Ok(None));
        assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn2, &GOOGLE), Ok(None));
        drop(_rec);
        clear(sid);
    }

    #[test]
    fn google_thinking_config_drop_in_verify_only_aborts_without_clobbering_baseline() {
        let sid = "test_google_verify_only_drift";
        clear(sid);
        let h = headers_with(&[("x-goog-api-key", API_KEY_A)]);
        let turn1 = google_body(
            Some(json!({"includeThoughts": true, "thinkingLevel": "high"})),
            vec![json!({"role": "user", "parts": [{"text": "hi"}]})],
        );
        {
            let _rec = record(sid);
            assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn1, &GOOGLE), Ok(None));
        }

        let bad_ping = google_body(
            None,
            vec![
                json!({"role": "user", "parts": [{"text": "hi"}]}),
                json!({"role": "user", "parts": [{"text": "[keep-alive]"}]}),
            ],
        );
        {
            let _guard = verify_only(sid);
            let err = inspect(sid, GOOGLE_URI, &h, &bad_ping, &GOOGLE).unwrap_err();
            assert_eq!(
                err.reasons,
                vec![DriftReason::FieldChanged("generationConfig.thinkingConfig")]
            );
        }

        // Baseline must still reflect turn1, so a matching turn2 passes cleanly.
        let turn2 = google_body(
            Some(json!({"includeThoughts": true, "thinkingLevel": "high"})),
            vec![
                json!({"role": "user", "parts": [{"text": "hi"}]}),
                json!({"role": "model", "parts": [{"text": "hello"}]}),
            ],
        );
        {
            let _rec = record(sid);
            assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn2, &GOOGLE), Ok(None));
        }
        clear(sid);
    }

    #[test]
    fn anthropic_sliding_cache_control_is_not_drift() {
        let sid = "test_anthropic_sliding_bp";
        clear(sid);
        let h = headers_with(&[("x-api-key", API_KEY_A), ("anthropic-beta", "fast-mode")]);
        let turn1 = anthropic_body(vec![json!({
            "role": "user",
            "content": [{"type": "text", "text": "one", "cache_control": {"type": "ephemeral"}}]
        })]);
        let turn2 = anthropic_body(vec![
            json!({
                "role": "user",
                "content": [{"type": "text", "text": "one"}]
            }),
            json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "two", "cache_control": {"type": "ephemeral"}}]
            }),
        ]);
        let _rec = record(sid);
        assert_eq!(
            inspect(sid, ANTHROPIC_URI, &h, &turn1, &ANTHROPIC),
            Ok(None)
        );
        assert_eq!(
            inspect(sid, ANTHROPIC_URI, &h, &turn2, &ANTHROPIC),
            Ok(None)
        );
        drop(_rec);
        clear(sid);
    }

    #[test]
    fn anthropic_missing_breakpoints_is_flagged() {
        let sid = "test_anthropic_missing_bp";
        clear(sid);
        let h = headers_with(&[("x-api-key", API_KEY_A)]);
        let body = json!({
            "model": "claude-sonnet-5",
            "system": [{"type": "text", "text": "sys"}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        });
        let _rec = record(sid);
        let drift = inspect(sid, ANTHROPIC_URI, &h, &body, &ANTHROPIC)
            .unwrap()
            .expect("missing cache_control should report drift");
        assert_eq!(drift.reasons, vec![DriftReason::MissingCacheControl]);
        drop(_rec);
        clear(sid);
    }

    #[test_case("prefix_mutation", DriftReason::PrefixMutated { index: 0 } ; "prefix_mutated")]
    #[test_case("beta_header", DriftReason::HeaderChanged("anthropic-beta") ; "header_changed")]
    fn detects_specific_drift_causes(case: &str, expected: DriftReason) {
        let sid = format!("test_drift_cause_{case}");
        clear(&sid);
        let h1 = headers_with(&[("x-api-key", API_KEY_A), ("anthropic-beta", "v1")]);
        let t1 = anthropic_body(vec![
            json!({"role": "user", "content": [{"type": "text", "text": "a"}]}),
        ]);
        let _rec = record(&sid);
        assert_eq!(inspect(&sid, ANTHROPIC_URI, &h1, &t1, &ANTHROPIC), Ok(None));

        let (h2, t2) = match case {
            "prefix_mutation" => (
                h1.clone(),
                anthropic_body(vec![
                    json!({"role": "user", "content": [{"type": "text", "text": "CHANGED"}]}),
                    json!({"role": "assistant", "content": [{"type": "text", "text": "b"}]}),
                ]),
            ),
            "beta_header" => (
                headers_with(&[("x-api-key", API_KEY_A), ("anthropic-beta", "v2")]),
                t1.clone(),
            ),
            _ => unreachable!(),
        };
        let drift = inspect(&sid, ANTHROPIC_URI, &h2, &t2, &ANTHROPIC)
            .unwrap()
            .expect("drift expected");
        assert_eq!(drift.reasons, vec![expected]);
        drop(_rec);
        clear(&sid);
    }

    /// The server keys its cache on account and content, never on credential
    /// bytes: SigV4 signs every request afresh and OAuth tokens refresh, so a
    /// ping that only differs there must go out.
    #[test_case("x-api-key", API_KEY_A, API_KEY_B ; "api_key_rotated")]
    #[test_case("authorization", SIGV4_AT_TURN, SIGV4_AT_PING ; "sigv4_resigned")]
    fn credential_changes_are_not_drift(header: &str, at_turn: &str, at_ping: &str) {
        let sid = format!("test_credential_not_drift_{header}");
        clear(&sid);
        let turn = anthropic_body(vec![
            json!({"role": "user", "content": [{"type": "text", "text": "a"}]}),
        ]);
        {
            let _rec = record(&sid);
            let h = headers_with(&[(header, at_turn)]);
            assert_eq!(
                inspect(&sid, ANTHROPIC_URI, &h, &turn, &ANTHROPIC),
                Ok(None)
            );
        }
        let _verify = verify_only(&sid);
        let h = headers_with(&[(header, at_ping)]);
        assert_eq!(
            inspect(&sid, ANTHROPIC_URI, &h, &turn, &ANTHROPIC),
            Ok(None)
        );
        drop(_verify);
        clear(&sid);
    }

    #[test]
    fn unguarded_side_calls_default_to_bypass() {
        let sid = "test_default_bypass_side_call";
        clear(sid);
        let h = headers_with(&[("x-goog-api-key", API_KEY_A)]);
        let turn1 = google_body(
            None,
            vec![json!({"role": "user", "parts": [{"text": "hi"}]})],
        );
        {
            let _rec = record(sid);
            assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn1, &GOOGLE), Ok(None));
        }

        let side = json!({"systemInstruction": {"parts": [{"text": "summarize"}]}, "contents": []});
        assert_eq!(inspect(sid, GOOGLE_URI, &h, &side, &GOOGLE), Ok(None));

        let _rec = record(sid);
        assert_eq!(inspect(sid, GOOGLE_URI, &h, &turn1, &GOOGLE), Ok(None));
        drop(_rec);
        clear(sid);
    }
}
