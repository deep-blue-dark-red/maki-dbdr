use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flume::Sender;
use futures_lite::io::{AsyncBufRead, AsyncBufReadExt};
use isahc::{AsyncReadResponseExt, HttpClient, Request};
use maki_storage::id::{MakiId, SessionRef};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use maki_config::providers::Protocol;

use crate::model::{Model, ModelFamily};
use crate::provider::{BoxFuture, Provider};
use crate::providers::Timeouts;
use crate::providers::aperture::GEMINI_PATH_PREFIX;
use crate::spec::{
    ApertureRoute, AuthDoc, CatalogDoc, GeneratedDocs, LoginConfig, Native, ProviderSpec,
};
use crate::{
    AgentError, ContentBlock, Message, ProviderEvent, RequestOptions, Role, StopReason,
    StreamResponse, ThinkingConfig, TokenUsage,
};

use super::{
    KeyHeader, KeyPool, KeyRotation, ResolvedAuth, SseLine, http_client, key_rotation,
    next_sse_event_spaced, sort_models, sse_error_sniff,
};

pub(crate) const SLUG: &str = "google";
const DISPLAY_NAME: &str = "Google";
const BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const ENV_VAR: &str = "GEMINI_API_KEY";
const DEFAULT_MODEL: &str = "google/gemini-2.5-pro";
const LOGIN_URL: &str = "https://aistudio.google.com/apikey";
const FEATURES: &str = "Native Gemini API with thinking support";
const API_KEY_HEADER: &str = "x-goog-api-key";
const FLASH_MAX_THINKING: u32 = 24_576;
const PRO_MAX_THINKING: u32 = 32_768;

/// The generic per-model max, capped by Google's documented `thinkingBudget`
/// hard limits per family.
fn max_thinking(model: &Model) -> u32 {
    let cap = if model.id.contains("flash") {
        FLASH_MAX_THINKING
    } else {
        PRO_MAX_THINKING
    };
    model.max_thinking_budget().map_or(cap, |m| m.min(cap))
}

pub(crate) const SPEC: ProviderSpec = ProviderSpec {
    slug: SLUG,
    display_name: DISPLAY_NAME,
    api_key_env: ENV_VAR,
    family: ModelFamily::Gemini,
    supports_thinking: true,
    accepts_arbitrary_models: true,
    fallback_max_output: Some(65_536),
    fallback_context_window: 1_000_000,
    models_toml: include_str!("../../models/google.toml"),
    pricing_schedule: None,
    native: Some(Native {
        new: create,
        with_auth: create_with_auth,
        aperture: Some(ApertureRoute {
            path_prefix: GEMINI_PATH_PREFIX,
        }),
    }),
    login: Some(LoginConfig {
        protocol: Protocol::Google,
        default_base_url: BASE_URL,
        default_model: DEFAULT_MODEL,
        plans: None,
        login_url: Some(LOGIN_URL),
        needs_url: false,
    }),
    docs: GeneratedDocs {
        api_urls: &[BASE_URL],
        features: Some(FEATURES),
        auth: AuthDoc::EnvVar,
        catalog: CatalogDoc::Table,
        trailing_notes: &[],
    },
};

fn create(timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    Ok(Box::new(Google::new(timeouts)?))
}

/// Google drops the system prefix and always has. Script providers and Aperture
/// routing do hand one over, so honouring it now would change what they send.
fn create_with_auth(
    auth: Arc<Mutex<ResolvedAuth>>,
    timeouts: Timeouts,
    _system_prefix: Option<String>,
) -> Result<Box<dyn Provider>, AgentError> {
    Ok(Box::new(Google::with_auth(auth, timeouts)?))
}

inventory::submit!(SPEC.config_row());

fn resolve_google_base_url() -> Option<String> {
    let config = maki_config::providers::ProvidersConfig::load_or_default();
    maki_config::providers::resolve_base_url(SLUG, config.get(SLUG))
}

fn resolve_auth_from_key(key: &str, base_url: Option<String>) -> Result<ResolvedAuth, AgentError> {
    Ok(
        ResolvedAuth::new(SLUG, vec![(API_KEY_HEADER.into(), key.to_string())])?
            .with_base_url(base_url),
    )
}

pub struct Google {
    client: HttpClient,
    auth: Arc<Mutex<ResolvedAuth>>,
    key_pool: Option<KeyPool>,
    stream_timeout: Duration,
    /// Env / `providers.toml` / inventory default, resolved once at construction.
    resolved_base_url: Option<String>,
}

impl Google {
    pub fn new(timeouts: super::Timeouts) -> Result<Self, AgentError> {
        let pool = KeyPool::resolve(SLUG, ENV_VAR)?;
        let resolved_base_url = resolve_google_base_url();
        let resolved = resolve_auth_from_key(pool.current(), resolved_base_url.clone())?;
        Ok(Self {
            client: http_client(timeouts)?,
            auth: Arc::new(Mutex::new(resolved)),
            key_pool: Some(pool),
            stream_timeout: timeouts.stream,
            resolved_base_url,
        })
    }

    pub(crate) fn with_auth(
        auth: Arc<Mutex<super::ResolvedAuth>>,
        timeouts: super::Timeouts,
    ) -> Result<Self, AgentError> {
        let resolved_base_url = auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .base_url
            .clone();
        Ok(Self {
            client: http_client(timeouts)?,
            auth,
            key_pool: None,
            stream_timeout: timeouts.stream,
            resolved_base_url,
        })
    }

    fn build_request(&self, method: &str, url: &str) -> isahc::http::request::Builder {
        let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        auth.configure_request(
            Request::builder()
                .method(method)
                .uri(url)
                .header("user-agent", super::user_agent()),
        )
    }

    fn api_key(&self) -> String {
        let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        auth.headers
            .iter()
            .find(|(k, _)| k == API_KEY_HEADER)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }

    fn stream_url(&self, model_id: &str) -> String {
        let base = {
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            auth.base_url.as_deref().unwrap_or(BASE_URL).to_string()
        };
        let encoded = super::urlenc(model_id);
        format!("{base}/models/{encoded}:streamGenerateContent?alt=sse")
    }

    fn models_url(&self) -> String {
        let base = {
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            auth.base_url.as_deref().unwrap_or(BASE_URL).to_string()
        };
        let key = self.api_key();
        format!("{base}/models?key={key}&pageSize=1000")
    }

    fn build_body(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        thinking: ThinkingConfig,
    ) -> Value {
        let mut body = json!({
            "contents": convert_messages(messages),
        });

        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }

        thinking.apply_google_thinking(&mut body, model, max_thinking(model));

        if let Some(max_output) = model.output_tokens() {
            body["generationConfig"]["maxOutputTokens"] = json!(max_output);
        }

        let tool_decls = convert_tools(tools);
        if !tool_defs_empty(&tool_decls) {
            body["tools"] = json!([{"functionDeclarations": tool_decls}]);
        }

        body
    }

    async fn do_stream(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        event_tx: &Sender<ProviderEvent>,
        thinking: ThinkingConfig,
    ) -> Result<StreamResponse, AgentError> {
        let body = self.build_body(model, messages, system, tools, thinking);
        let url = self.stream_url(&model.id);
        let json_body = serde_json::to_vec(&body)?;

        let request = self
            .build_request("POST", &url)
            .header("content-type", "application/json")
            .body(json_body)?;

        let response =
            super::send_api_request(&self.client, request, &body, &crate::cache_guard::GOOGLE)
                .await?;
        let status = response.status().as_u16();

        if status == 200 {
            super::sse_captured!(response, event_tx, self.stream_timeout, parse_sse)
        } else {
            Err(AgentError::from_response(response).await)
        }
    }
}

impl Provider for Google {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a Sender<ProviderEvent>,
        opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(self.do_stream(model, messages, system, tools, event_tx, opts.thinking))
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<crate::model::ModelInfo>, AgentError>> {
        let client = self.client.clone();
        Box::pin(async move {
            let url = self.models_url();
            // The URL embeds `auth.base_url` and the API key, both user config,
            // so a malformed value fails here rather than poisoning a panic.
            let request = self.build_request("GET", &url).body(())?;
            maki_storage::net_log::log_http_request("google_list_models", &request);
            let mut response = client.send_async(request).await?;
            if response.status().as_u16() != 200 {
                return Err(AgentError::from_response(response).await);
            }
            let body_text = response.text().await?;
            let models_response: ModelsListResponse = serde_json::from_str(&body_text)?;
            let mut infos: Vec<crate::model::ModelInfo> = models_response
                .models
                .into_iter()
                .filter(|m| {
                    m.supported_generation_methods
                        .iter()
                        .any(|m| m == "generateContent")
                })
                .map(|m| {
                    let id = m
                        .name
                        .strip_prefix("models/")
                        .map(String::from)
                        .unwrap_or(m.name);
                    crate::model::ModelInfo::id_only(id)
                })
                .collect();
            sort_models(&mut infos);
            Ok(infos)
        })
    }

    fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async {
            let pool = KeyPool::resolve(SLUG, ENV_VAR)?;
            *self.auth.lock().unwrap_or_else(|e| e.into_inner()) =
                resolve_auth_from_key(pool.current(), self.resolved_base_url.clone())?;
            Ok(())
        })
    }

    fn keys(&self) -> Option<KeyRotation<'_>> {
        key_rotation(&self.key_pool, &self.auth, KeyHeader::Raw(API_KEY_HEADER))
    }
}

fn convert_messages(messages: &[Message]) -> Vec<Value> {
    let tool_names: std::collections::HashMap<&str, &str> = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();

    let mut out: Vec<Value> = Vec::new();

    for msg in messages {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "model",
        };

        let mut parts: Vec<Value> = Vec::new();
        // Gemini is strict about function-response turns: tool-returned
        // images get their own user turn instead of mixing inlineData into
        // the functionResponse content.
        let has_tool_results = msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let mut image_parts: Vec<Value> = Vec::new();

        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    parts.push(json!({"text": text}));
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    let mut part = json!({"text": thinking, "thought": true});
                    if let Some(sig) = signature {
                        part["thoughtSignature"] = json!(sig);
                    }
                    parts.push(part);
                }
                ContentBlock::RedactedThinking { .. } => {}
                ContentBlock::ToolUse {
                    id: _,
                    name,
                    input,
                    thought_signature,
                } => {
                    let mut part = json!({
                        "functionCall": {
                            "name": name,
                            "args": input,
                        }
                    });
                    if let Some(sig) = thought_signature {
                        part["thoughtSignature"] = json!(sig);
                    }
                    parts.push(part);
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let trimmed = content.trim_start();
                    let starts_json = trimmed.chars().next().is_some_and(|c| {
                        matches!(c, '{' | '[' | '"' | '-' | 't' | 'f' | 'n' | '0'..='9')
                    });
                    let mut response_val =
                        if starts_json && let Ok(val) = serde_json::from_str::<Value>(content) {
                            match val {
                                Value::Object(map) => Value::Object(map),
                                other => json!({"result": other}),
                            }
                        } else {
                            json!({"result": content})
                        };
                    if *is_error {
                        response_val = json!({"error": response_val});
                    }
                    let name = tool_names
                        .get(tool_use_id.as_str())
                        .copied()
                        .unwrap_or("unknown");
                    parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": response_val,
                        }
                    }));
                }
                ContentBlock::Image { source } => {
                    let part = json!({
                        "inlineData": {
                            "mimeType": source.media_type.mime(),
                            "data": source.data,
                        }
                    });
                    if has_tool_results {
                        image_parts.push(part);
                    } else {
                        parts.push(part);
                    }
                }
            }
        }

        if !parts.is_empty() {
            out.push(json!({"role": role, "parts": parts}));
        }
        if !image_parts.is_empty() {
            out.push(json!({"role": "user", "parts": image_parts}));
        }
    }

    out
}

fn convert_tools(tools: &Value) -> Vec<Value> {
    let Some(arr) = tools.as_array() else {
        return Vec::new();
    };

    arr.iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?;
            let description = t.get("description")?.as_str().unwrap_or("");
            let mut decl = json!({
                "name": name,
                "description": description,
            });
            if let Some(parameters) = tool_parameters(t) {
                decl["parameters"] = parameters;
            }
            Some(decl)
        })
        .collect()
}

/// Gemini turns down an object schema that lists no properties, while MiniMax
/// turns down a bare `{}`, so no single payload pleases both. A tool that takes
/// no arguments simply travels here without `parameters`.
fn tool_parameters(tool: &Value) -> Option<Value> {
    let schema = tool.get("input_schema")?;
    let has_properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| !props.is_empty());
    has_properties.then(|| strip_additional_properties(schema.clone()))
}

fn strip_additional_properties(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("additionalProperties");
            map.values_mut()
                .for_each(|v| *v = strip_additional_properties(std::mem::take(v)));
            Value::Object(map)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(strip_additional_properties).collect())
        }
        other => other,
    }
}

fn tool_defs_empty(tool_decls: &[Value]) -> bool {
    tool_decls.is_empty()
}

// --- SSE response types ---

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseCandidate {
    content: Option<SseContent>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseContent {
    parts: Option<Vec<SsePart>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SsePart {
    text: Option<String>,
    thought: Option<bool>,
    thought_signature: Option<String>,
    function_call: Option<SseFunctionCall>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseFunctionCall {
    name: String,
    args: Option<Value>,
    #[serde(default)]
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseUsageMetadata {
    #[serde(default)]
    prompt_token_count: u32,
    #[serde(default)]
    candidates_token_count: u32,
    #[serde(default)]
    thoughts_token_count: u32,
    #[serde(default)]
    cached_content_token_count: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseResponse {
    candidates: Option<Vec<SseCandidate>>,
    usage_metadata: Option<SseUsageMetadata>,
    prompt_feedback: Option<SsePromptFeedback>,
}

/// A blocked prompt arrives as a 200 SSE frame with `promptFeedback.blockReason`
/// and no candidates; surfacing it beats ending the turn "Ok" but empty.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SsePromptFeedback {
    block_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelsListResponse {
    models: Vec<ApiModelInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiModelInfo {
    name: String,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

/// Append `text` to the last block when it is already a `Text`, else push a new
/// `Text` block. Gemini streams a single assistant message as many small text
/// parts across SSE chunks; coalescing keeps them as one content block so
/// session restore renders one `maki>` block instead of one per delta.
fn push_or_extend_text(blocks: &mut Vec<ContentBlock>, text: String) {
    if let Some(ContentBlock::Text { text: prev }) = blocks.last_mut() {
        prev.push_str(&text);
    } else {
        blocks.push(ContentBlock::Text { text });
    }
}

/// Same as `push_or_extend_text` for thinking parts. The `thoughtSignature`
/// arrives on the final thinking delta, so a later signature overwrites an
/// earlier one; a `Some` on an earlier delta is preserved if the last is None.
fn push_or_extend_thinking(
    blocks: &mut Vec<ContentBlock>,
    text: String,
    signature: Option<String>,
) {
    if let Some(ContentBlock::Thinking {
        thinking: prev,
        signature: prev_sig,
    }) = blocks.last_mut()
    {
        prev.push_str(&text);
        if signature.is_some() {
            *prev_sig = signature;
        }
    } else {
        blocks.push(ContentBlock::Thinking {
            thinking: text,
            signature,
        });
    }
}

async fn parse_sse(
    reader: impl AsyncBufRead + Unpin,
    event_tx: &Sender<ProviderEvent>,
    stream_timeout: Duration,
) -> Result<StreamResponse, AgentError> {
    let mut lines = reader.lines();

    let mut content_blocks: Vec<ContentBlock> = Vec::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason: Option<StopReason> = None;
    let mut deadline = Instant::now() + stream_timeout;

    while let Some(line) = next_sse_event_spaced(&mut lines, &mut deadline, stream_timeout).await? {
        let SseLine::Data(data) = line else {
            continue;
        };

        if let Some(err) = sse_error_sniff(&data) {
            return Err(err);
        }

        let chunk: SseResponse = match serde_json::from_str(&data) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "failed to parse Gemini SSE chunk");
                continue;
            }
        };

        if let Some(feedback) = chunk.prompt_feedback
            && let Some(reason) = feedback.block_reason
        {
            return Err(AgentError::Config {
                message: format!("prompt blocked by provider safety filters: {reason}"),
            });
        }

        if let Some(meta) = chunk.usage_metadata {
            if let Some(cached) = meta.cached_content_token_count {
                usage.cache_read = cached;
            }
            // Google's prompt count includes cache hits; TokenUsage keeps them separate.
            usage.input = meta.prompt_token_count.saturating_sub(usage.cache_read);
            usage.output = meta
                .candidates_token_count
                .saturating_add(meta.thoughts_token_count);
            usage.reasoning = meta.thoughts_token_count;
        }

        let Some(candidates) = chunk.candidates else {
            continue;
        };

        for candidate in candidates {
            if let Some(reason) = candidate.finish_reason {
                stop_reason = Some(StopReason::from_google(&reason)).or(stop_reason);
            }

            let Some(content) = candidate.content else {
                continue;
            };
            let Some(parts) = content.parts else {
                continue;
            };

            for part in parts {
                if let Some(func_call) = part.function_call {
                    let id = format!("call_{}_{}", func_call.name, MakiId::generate());
                    let input = func_call.args.unwrap_or_default();
                    let thought_signature = func_call.thought_signature.or(part.thought_signature);
                    event_tx
                        .send_async(ProviderEvent::ToolUseStart {
                            id: id.clone(),
                            name: func_call.name.clone(),
                        })
                        .await?;
                    content_blocks.push(ContentBlock::ToolUse {
                        id,
                        name: func_call.name,
                        input,
                        thought_signature,
                    });
                    stop_reason = Some(StopReason::ToolUse);
                } else if let Some(text) = part.text {
                    if part.thought.unwrap_or(false) {
                        if !text.is_empty() {
                            event_tx
                                .send_async(ProviderEvent::ThinkingDelta { text: text.clone() })
                                .await?;
                        }
                        push_or_extend_thinking(&mut content_blocks, text, part.thought_signature);
                    } else if !text.is_empty() {
                        // TODO: preserve part.thought_signature if ContentBlock::Text adds signature support.
                        event_tx
                            .send_async(ProviderEvent::TextDelta { text: text.clone() })
                            .await?;
                        push_or_extend_text(&mut content_blocks, text);
                    }
                }
            }
        }
    }

    Ok(StreamResponse {
        message: Message {
            role: Role::Assistant,
            content: content_blocks,
            ..Default::default()
        },
        usage,
        stop_reason,
        upstream: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelPricing, ModelTier};
    use futures_lite::io::Cursor;
    use std::sync::Arc;
    use test_case::test_case;

    const GEMINI_API_KEY: &str = "test-key";
    const TOOL_NAME: &str = "word_count";
    const TOOL_DESCRIPTION: &str = "Count words.";
    const PATH_PROP: &str = "path";
    const EMPTY_PROPERTIES_REJECTED: &str =
        "Gemini rejects a function whose parameters is an object with no properties";

    fn test_auth() -> Arc<Mutex<ResolvedAuth>> {
        Arc::new(Mutex::new(ResolvedAuth::for_test(
            None,
            vec![("x-goog-api-key".into(), GEMINI_API_KEY.into())],
        )))
    }

    fn test_timeouts() -> super::super::Timeouts {
        super::super::Timeouts {
            connect: Duration::from_secs(5),
            ..Default::default()
        }
    }

    fn test_model() -> Model {
        Model {
            id: "gemini-2.5-flash".into(),
            provider: Arc::<str>::from("google"),
            tier: ModelTier::Medium,
            family: ModelFamily::Gemini,
            supports_vision_override: Some(true),
            supports_fast_override: None,
            supports_tool_examples_override: None,
            thinking_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(8192),
            turn_output_tokens: None,
            context_window: 1_048_576,
            thinking_fields: None,
        }
    }

    #[test_case(json!({"type": "object", "properties": {}}) ; "empty_properties")]
    #[test_case(json!({"type": "object"}) ; "missing_properties")]
    fn convert_tools_omits_empty_parameters(input_schema: Value) {
        let tools = json!([{
            "name": TOOL_NAME,
            "description": TOOL_DESCRIPTION,
            "input_schema": input_schema,
        }]);
        let decls = convert_tools(&tools);
        assert_eq!(decls[0]["name"], json!(TOOL_NAME));
        assert_eq!(
            decls[0].get("parameters"),
            None,
            "{EMPTY_PROPERTIES_REJECTED}"
        );
    }

    #[test]
    fn convert_tools_keeps_populated_parameters() {
        let tools = json!([{
            "name": TOOL_NAME,
            "description": TOOL_DESCRIPTION,
            "input_schema": {
                "type": "object",
                "properties": { PATH_PROP: {"type": "string"} },
                "additionalProperties": false,
            },
        }]);
        let decls = convert_tools(&tools);
        assert_eq!(
            decls[0]["parameters"],
            json!({"type": "object", "properties": { PATH_PROP: {"type": "string"} }})
        );
    }

    #[test]
    fn google_build_body_basic() {
        let google = Google::with_auth(test_auth(), test_timeouts()).unwrap();
        let model = test_model();
        let messages = vec![Message::user("hello".into())];
        let body = google.build_body(
            &model,
            &messages,
            "be helpful",
            &json!([]),
            ThinkingConfig::Off,
        );

        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be helpful");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 8192);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn google_build_body_thinking_adaptive() {
        let google = Google::with_auth(test_auth(), test_timeouts()).unwrap();
        let messages = vec![Message::user("think".into())];
        let body = google.build_body(
            &test_model(),
            &messages,
            "",
            &json!([]),
            ThinkingConfig::Adaptive,
        );

        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
    }

    #[test]
    fn google_build_body_thinking_budget() {
        let google = Google::with_auth(test_auth(), test_timeouts()).unwrap();
        let messages = vec![Message::user("think hard".into())];
        let body = google.build_body(
            &test_model(),
            &messages,
            "",
            &json!([]),
            ThinkingConfig::Budget(8192),
        );

        // Clamped to the model's max thinking budget (half of 8192 output tokens).
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 4096})
        );
    }

    #[test_case("STOP", StopReason::EndTurn ; "stop")]
    #[test_case("MAX_TOKENS", StopReason::MaxTokens ; "max_tokens")]
    #[test_case("SAFETY", StopReason::EndTurn ; "safety")]
    #[test_case("RECITATION", StopReason::EndTurn ; "recitation")]
    #[test_case("unknown", StopReason::EndTurn ; "unknown")]
    fn stop_reason_from_google(input: &str, expected: StopReason) {
        assert_eq!(StopReason::from_google(input), expected);
    }

    #[test]
    fn convert_messages_user_and_assistant() {
        let messages = vec![
            Message::user("hello".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "hi there".into(),
                }],
                ..Default::default()
            },
        ];
        let result = convert_messages(&messages);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["role"], "user");
        assert_eq!(result[0]["parts"][0]["text"], "hello");
        assert_eq!(result[1]["role"], "model");
        assert_eq!(result[1]["parts"][0]["text"], "hi there");
    }

    #[test]
    fn convert_messages_thinking_block() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "hmm".into(),
                signature: Some("sig123".into()),
            }],
            ..Default::default()
        }];
        let result = convert_messages(&messages);
        assert_eq!(result[0]["parts"][0]["text"], "hmm");
        assert_eq!(result[0]["parts"][0]["thought"], true);
        assert_eq!(result[0]["parts"][0]["thoughtSignature"], "sig123");
    }

    #[test]
    fn convert_messages_tool_use_and_result() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "call_1",
                    "read_file",
                    json!({"path": "/tmp/a"}),
                )],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "file contents".into(),
                    is_error: false,
                }],
                ..Default::default()
            },
        ];
        let result = convert_messages(&messages);
        assert_eq!(result[0]["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(
            result[1]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
    }

    #[test_case("not json at all", json!({"result": "not json at all"}) ; "non_json_wraps_string")]
    #[test_case(r#""a json string""#, json!({"result": "a json string"}) ; "json_scalar_wraps")]
    #[test_case("42", json!({"result": 42}) ; "json_number_wraps")]
    #[test_case("-1.5", json!({"result": -1.5}) ; "json_negative_float_wraps")]
    #[test_case("true", json!({"result": true}) ; "json_bool_wraps")]
    #[test_case("null", json!({"result": null}) ; "json_null_wraps")]
    #[test_case("[1, 2]", json!({"result": [1, 2]}) ; "json_array_wraps")]
    #[test_case(r#"{"out": "ok"}"#, json!({"out": "ok"}) ; "json_object_passes_through")]
    fn convert_messages_tool_result_response_is_always_struct(content: &str, expected: Value) {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("call_1", "read", json!({}))],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: content.into(),
                    is_error: false,
                }],
                ..Default::default()
            },
        ];
        let result = convert_messages(&messages);
        assert_eq!(
            result[1]["parts"][0]["functionResponse"]["response"],
            expected
        );
    }

    #[test]
    fn convert_messages_tool_result_error_wraps_response() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use("call_1", "read", json!({}))],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "boom".into(),
                    is_error: true,
                }],
                ..Default::default()
            },
        ];
        let result = convert_messages(&messages);
        assert_eq!(
            result[1]["parts"][0]["functionResponse"]["response"],
            json!({"error": {"result": "boom"}})
        );
    }

    #[test]
    fn convert_messages_tool_use_preserves_thought_signature() {
        const SIG: &str = "sig-abc";
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "read_file".into(),
                input: json!({"path": "/tmp/a"}),
                thought_signature: Some(SIG.into()),
            }],
            ..Default::default()
        }];
        let result = convert_messages(&messages);
        assert_eq!(result[0]["parts"][0]["functionCall"]["name"], "read_file");
        assert_eq!(result[0]["parts"][0]["thoughtSignature"], SIG);
        assert!(
            result[0]["parts"][0]["functionCall"]
                .get("thoughtSignature")
                .is_none()
        );
    }

    #[test]
    fn convert_messages_tool_returned_image_gets_own_user_turn() {
        let messages = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "[image: pic.png 1KB]".into(),
                    is_error: false,
                },
                ContentBlock::Image {
                    source: crate::ImageSource::new(
                        crate::ImageMediaType::Png,
                        std::sync::Arc::from("aGVsbG8="),
                    ),
                },
            ],
            ..Default::default()
        }];
        let result = convert_messages(&messages);
        assert_eq!(result.len(), 2);
        assert!(result[0]["parts"][0].get("functionResponse").is_some());
        assert!(result[0]["parts"].as_array().unwrap().len() == 1);
        assert_eq!(result[1]["role"], "user");
        assert_eq!(result[1]["parts"][0]["inlineData"]["mimeType"], "image/png");
    }

    #[test]
    fn convert_messages_chat_pasted_image_stays_in_same_turn() {
        // Split the turn and the question drifts apart from its picture.
        let messages = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "what is this?".into(),
                },
                ContentBlock::Image {
                    source: crate::ImageSource::new(
                        crate::ImageMediaType::Webp,
                        std::sync::Arc::from("aGVsbG8="),
                    ),
                },
            ],
            ..Default::default()
        }];
        let result = convert_messages(&messages);
        assert_eq!(result.len(), 1);
        let parts = result[0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "what is this?");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/webp");
    }

    #[test]
    fn convert_tools_basic() {
        let tools = json!([{
            "name": "bash",
            "description": "run a command",
            "input_schema": {
                "type": "object",
                "properties": {
                    "cmd": {"type": "string", "additionalProperties": false},
                    "opts": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {"verbose": {"type": "boolean"}}
                    }
                },
                "additionalProperties": false
            }
        }]);
        let result = convert_tools(&tools);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["name"], "bash");
        assert_eq!(result[0]["description"], "run a command");
        assert!(result[0]["parameters"]["properties"]["cmd"].is_object());
        assert!(
            result[0]["parameters"]
                .get("additionalProperties")
                .is_none()
        );
        assert!(
            result[0]["parameters"]["properties"]["cmd"]
                .get("additionalProperties")
                .is_none()
        );
        assert!(
            result[0]["parameters"]["properties"]["opts"]
                .get("additionalProperties")
                .is_none()
        );
    }

    #[test]
    fn strip_additional_properties_recursive() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "inner": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"x": {"type": "number", "additionalProperties": false}}
                },
                "list": {
                    "type": "array",
                    "items": {"type": "string", "additionalProperties": false}
                }
            }
        });
        let cleaned = strip_additional_properties(schema);
        assert!(cleaned.get("additionalProperties").is_none());
        assert!(
            cleaned["properties"]["inner"]
                .get("additionalProperties")
                .is_none()
        );
        assert!(
            cleaned["properties"]["inner"]["properties"]["x"]
                .get("additionalProperties")
                .is_none()
        );
        assert!(
            cleaned["properties"]["list"]["items"]
                .get("additionalProperties")
                .is_none()
        );
    }

    fn mock_response(data: &'static [u8]) -> impl AsyncBufRead + Unpin {
        Cursor::new(data)
    }

    #[test]
    fn parse_sse_plain_text() {
        let data = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":10}}\n\n";
        let response = mock_response(data);
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(result.usage.input, 5);
        assert_eq!(result.usage.output, 10);
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::Text { text } if text == "hello"
        ));
    }

    #[test]
    fn parse_sse_coalesces_text_deltas_into_one_block() {
        let event = |text: &str| {
            format!(
                "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{}\"}}]}}}}]}}\n\n",
                text
            )
        };
        let mut data = String::new();
        data.push_str(&event("Hello, "));
        data.push_str(&event("world."));
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(
            result.message.content.len(),
            1,
            "expected one coalesced text block"
        );
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::Text { text } if text == "Hello, world."
        ));
    }

    #[test]
    fn parse_sse_coalesces_thinking_deltas_keeps_last_signature() {
        let event = |text: &str, sig: Option<&str>| match sig {
            Some(s) => format!(
                "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{}\",\"thought\":true,\"thoughtSignature\":\"{}\"}}]}}}}]}}\n\n",
                text, s
            ),
            None => format!(
                "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":\"{}\",\"thought\":true}}]}}}}]}}\n\n",
                text
            ),
        };
        let mut data = String::new();
        data.push_str(&event("reasoning... ", None));
        data.push_str(&event("more.", Some("sig-final")));
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.message.content.len(), 1);
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::Thinking { thinking, signature }
                if thinking == "reasoning... more." && signature.as_deref() == Some("sig-final")
        ));
    }

    #[test]
    fn parse_sse_parallel_same_name_tool_calls_get_unique_ids() {
        let part = r#"{"functionCall":{"name":"bash","args":{"cmd":"ls"}}}"#;
        let payload = format!(r#"{{"candidates":[{{"content":{{"parts":[{part},{part}]}}}}]}}"#,);
        let data = format!("data: {payload}\n\n");
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        let ids: Vec<&str> = result
            .message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2, "expected two tool calls");
        assert_ne!(ids[0], ids[1], "ids must be unique for parallel calls");
    }

    #[test]
    fn parse_sse_thinking_part() {
        let data = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"thinking...\",\"thought\":true,\"thoughtSignature\":\"sig1\"}]}},{\"content\":{\"parts\":[{\"text\":\"answer\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":20,\"thoughtsTokenCount\":30}}\n\n";
        let response = mock_response(data);
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.usage.output, 50);
        assert_eq!(result.usage.reasoning, 30);
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::Thinking { thinking, signature } if thinking == "thinking..." && signature.as_deref() == Some("sig1")
        ));
        assert!(matches!(
            &result.message.content[1],
            ContentBlock::Text { text } if text == "answer"
        ));
    }

    #[test]
    fn parse_sse_tool_call() {
        let data = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"bash\",\"args\":{\"cmd\":\"ls\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":15}}\n\n";
        let response = mock_response(data);
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.stop_reason, Some(StopReason::ToolUse));
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::ToolUse { name, .. } if name == "bash"
        ));
    }

    #[test_case(
        r#"{"functionCall":{"name":"bash","args":{"cmd":"ls"}},"thoughtSignature":"CvcQAdHtim/pKv/c0ClPFkYA=="}"#
        ; "part_level"
    )]
    #[test_case(
        r#"{"functionCall":{"name":"bash","args":{"cmd":"ls"},"thoughtSignature":"CvcQAdHtim/pKv/c0ClPFkYA=="}}"#
        ; "nested_fallback"
    )]
    fn parse_sse_tool_call_captures_thought_signature(part_json: &str) {
        const SIG: &str = "CvcQAdHtim/pKv/c0ClPFkYA==";
        let payload = format!(
            r#"{{"candidates":[{{"content":{{"parts":[{part_json}]}},"finishReason":"STOP"}}],"usageMetadata":{{"promptTokenCount":5,"candidatesTokenCount":15}}}}"#,
        );
        let data = format!("data: {payload}\n\n");
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert!(matches!(
            &result.message.content[0],
            ContentBlock::ToolUse { thought_signature: Some(s), .. } if s == SIG
        ));
    }

    #[test_case(None, 100 ; "missing_cache")]
    #[test_case(Some(0), 100 ; "zero_cache")]
    #[test_case(Some(50), 50 ; "partially_cached")]
    #[test_case(Some(100), 0 ; "fully_cached")]
    #[test_case(Some(150), 0 ; "cache_exceeds_prompt")]
    fn parse_sse_cached_tokens(cached: Option<u32>, expected_input: u32) {
        let mut metadata = json!({"promptTokenCount": 100, "candidatesTokenCount": 10});
        if let Some(cached) = cached {
            metadata["cachedContentTokenCount"] = json!(cached);
        }
        let data = format!("data: {}\n\n", json!({"usageMetadata": metadata}));
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.usage.input, expected_input);
        assert_eq!(result.usage.output, 10);
        assert_eq!(result.usage.cache_read, cached.unwrap_or_default());
    }

    #[test_case(None, 50, 50 ; "missing_cache_preserves_previous")]
    #[test_case(Some(0), 100, 0 ; "zero_cache_clears_previous")]
    #[test_case(Some(25), 75, 25 ; "present_cache_replaces_previous")]
    fn parse_sse_cached_tokens_across_chunks(
        cached: Option<u32>,
        expected_input: u32,
        expected_cache_read: u32,
    ) {
        let mut metadata = json!({"promptTokenCount": 100, "candidatesTokenCount": 10});
        if let Some(cached) = cached {
            metadata["cachedContentTokenCount"] = json!(cached);
        }
        let initial_metadata = json!({
            "promptTokenCount": 80,
            "candidatesTokenCount": 1,
            "cachedContentTokenCount": 50,
        });
        let data = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"usageMetadata": initial_metadata}),
            json!({"usageMetadata": metadata}),
        );
        let response = mock_response(data.leak().as_bytes());
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        assert_eq!(result.usage.input, expected_input);
        assert_eq!(result.usage.output, 10);
        assert_eq!(result.usage.cache_read, expected_cache_read);
    }

    #[test]
    fn cached_google_usage_bills_uncached_and_cached_separately() {
        let data = b"data: {\"usageMetadata\":{\"promptTokenCount\":13448,\"candidatesTokenCount\":87,\"cachedContentTokenCount\":11377}}\n\n";
        let response = mock_response(data);
        let (tx, _rx) = flume::unbounded();
        let result = smol::block_on(parse_sse(response, &tx, Duration::from_secs(30))).unwrap();
        let mut model = test_model();
        model.pricing = ModelPricing::per_million(3.0, 15.0, 0.0, 0.15);
        assert_eq!(result.usage.total_input(), 13_448);
        let cost = model.billed_cost(&result.usage, false).unwrap();
        let expected = (2_071.0 * 3.0 + 11_377.0 * 0.15 + 87.0 * 15.0) / 1_000_000.0;
        assert!(
            (cost - expected).abs() < 1e-9,
            "got {cost}, want {expected}"
        );
    }
}
