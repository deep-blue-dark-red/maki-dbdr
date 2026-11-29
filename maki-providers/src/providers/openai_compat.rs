use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use flume::Sender;
use futures_lite::io::{AsyncBufRead, AsyncBufReadExt};
use isahc::{AsyncReadResponseExt, HttpClient, Request};
use maki_storage::id::MakiId;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::{
    KeyHeader, KeyPool, KeyRotation, ResolvedAuth, SseLine, Timeouts, key_rotation, next_sse_event,
    sort_models, sse_error_sniff, with_prefix,
};
use crate::model::{Model, ModelInfo};
use crate::{
    AgentError, ContentBlock, Message, ProviderEvent, Role, StopReason, StreamResponse, TokenUsage,
};

const STREAM_DONE: &str = "[DONE]";
/// `tool_calls[].index` comes straight off the wire; a bogus huge value must
/// not size the accumulator vec.
const MAX_TOOL_CALLS_PER_MESSAGE: usize = 512;
const UNNAMED_TOOL_ID_PREFIX: &str = "maki_unnamed_";
/// How much of the `MakiId` ends up in every minted tool id. Taken off the
/// tail, where the UUIDv7 keeps its random bytes (the head is the timestamp),
/// and kept short so ids stay readable in logs.
const PROCESS_TAG_LEN: usize = 8;
/// The listing every OpenAI compatible API serves, relative to the base URL.
/// Providers with a second catalog pass their own path instead.
pub(crate) const MODELS_PATH: &str = "/models";
static NEXT_UNNAMED_TOOL_ID: AtomicU64 = AtomicU64::new(0);
/// Minted once per process: the counter alone restarts at 0 on every run, so a
/// session resumed with `--continue` would mint ids that already exist in its
/// own transcript.
static PROCESS_TAG: LazyLock<String> = LazyLock::new(|| {
    let id = MakiId::generate().to_string();
    id[id.len() - PROCESS_TAG_LEN..].to_owned()
});

pub(crate) struct OpenAiCompatConfig {
    pub slug: &'static str,
    pub api_key_env: &'static str,
    pub base_url: &'static str,
    pub max_tokens_field: &'static str,
    pub include_stream_usage: bool,
    pub provider_name: &'static str,
}

pub(crate) struct OpenAiCompatProvider {
    client: HttpClient,
    config: &'static OpenAiCompatConfig,
    stream_timeout: Duration,
    /// Env / `providers.toml` override, resolved once at construction. The
    /// static compat default stays the last resort because it can be more
    /// specific than the inventory one (`http://localhost:11434/v1` vs the
    /// bare ollama host). Request-time `auth.base_url` still wins (custom,
    /// local, dynamic).
    resolved_base_url: Option<String>,
}

impl OpenAiCompatProvider {
    pub fn new(
        config: &'static OpenAiCompatConfig,
        timeouts: super::Timeouts,
    ) -> Result<Self, AgentError> {
        let resolved_base_url = if config.slug.is_empty() {
            None
        } else {
            let providers = maki_config::providers::ProvidersConfig::load_or_default();
            maki_config::providers::configured_base_url(config.slug, providers.get(config.slug))
        };
        Ok(Self {
            client: super::http_client(timeouts)?,
            config,
            stream_timeout: timeouts.stream,
            resolved_base_url,
        })
    }

    pub(crate) fn client(&self) -> &HttpClient {
        &self.client
    }

    pub(crate) fn config(&self) -> &'static OpenAiCompatConfig {
        self.config
    }

    pub(crate) fn stream_timeout(&self) -> Duration {
        self.stream_timeout
    }

    pub(crate) async fn get_text(
        &self,
        auth: &ResolvedAuth,
        url: &str,
    ) -> Result<String, AgentError> {
        let request = auth
            .configure_request(
                Request::builder()
                    .method("GET")
                    .uri(url)
                    .header("user-agent", super::user_agent()),
            )
            .body(())?;
        maki_storage::net_log::log_http_request("provider_http_get", &request);
        let mut response = self.client.send_async(request).await?;
        if response.status().as_u16() != 200 {
            return Err(AgentError::from_response(response).await);
        }
        Ok(response.text().await?)
    }

    pub(crate) async fn post_text(
        &self,
        auth: &ResolvedAuth,
        url: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<String, AgentError> {
        let request = self
            .build_request("POST", url, auth)
            .header("content-type", content_type)
            .body(body.to_vec())?;
        maki_storage::net_log::log_http_request("provider_http_post", &request);
        let mut response = self.client.send_async(request).await?;
        if response.status().as_u16() != 200 {
            return Err(AgentError::from_response(response).await);
        }
        Ok(response.text().await?)
    }

    pub fn build_body(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
    ) -> Value {
        let wire_messages = convert_messages(messages, system);
        let wire_tools = convert_tools(tools, ToolShape::ChatCompletions);

        let mut body = json!({
            "model": model.id,
            "messages": wire_messages,
            "stream": true,
        });
        if let Some(max_output) = model.output_tokens() {
            body[self.config.max_tokens_field] = json!(max_output);
        }
        if self.config.include_stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        if wire_tools.as_array().is_some_and(|a| !a.is_empty()) {
            body["tools"] = wire_tools;
        }
        body
    }

    /// Effective base URL: an auth-supplied value (dynamic/custom providers)
    /// wins, then the construction-time env / `providers.toml` override, then
    /// the static compat default.
    pub(crate) fn base_url(&self, auth: &ResolvedAuth) -> String {
        let base = if let Some(explicit) = auth.base_url.as_deref() {
            explicit
        } else {
            self.resolved_base_url
                .as_deref()
                .unwrap_or(self.config.base_url)
        };
        // Callers append a `/…` path, so a configured trailing slash would
        // otherwise produce `//` and 404 on strict gateways.
        base.trim_end_matches('/').to_string()
    }

    fn build_request(
        &self,
        method: &str,
        url: &str,
        auth: &ResolvedAuth,
    ) -> isahc::http::request::Builder {
        auth.configure_request(
            Request::builder()
                .method(method)
                .uri(url)
                .header("user-agent", super::user_agent()),
        )
    }

    pub async fn do_stream(
        &self,
        model: &Model,
        extra_headers: &[(&str, &str)],
        body: &Value,
        event_tx: &Sender<ProviderEvent>,
        auth: &ResolvedAuth,
    ) -> Result<StreamResponse, AgentError> {
        let url = format!("{}{}", self.base_url(auth), "/chat/completions");
        let mut builder = self
            .build_request("POST", &url, auth)
            .header("content-type", "application/json");
        for &(key, value) in extra_headers {
            builder = builder.header(key, value);
        }

        debug!(
            model = %model.id,
            provider = self.config.provider_name,
            "sending API request"
        );

        super::post_sse(
            &self.client,
            builder,
            body,
            &crate::cache_guard::OPENAI_CHAT,
            event_tx,
            self.stream_timeout,
            parse_sse,
        )
        .await
    }

    /// Parses the `data` array served at `{base}{path}`, keeping the entries
    /// `parse_fn` accepts. `path` is [`MODELS_PATH`] for most providers.
    pub async fn fetch_and_parse_models(
        &self,
        auth: &ResolvedAuth,
        path: &str,
        parse_fn: impl Fn(&Value) -> Option<crate::model::ModelInfo>,
    ) -> Result<Vec<crate::model::ModelInfo>, AgentError> {
        let base = self.base_url(auth);
        let url = format!("{base}{path}");
        let body_text = self.get_text(auth, &url).await?;
        let body: Value = serde_json::from_str(&body_text)?;

        let mut models: Vec<crate::model::ModelInfo> = body["data"]
            .as_array()
            .map(|arr| arr.iter().filter_map(parse_fn).collect())
            .unwrap_or_default();
        sort_models(&mut models);
        Ok(models)
    }

    fn default_model_parser(m: &Value) -> Option<crate::model::ModelInfo> {
        let id = m["id"].as_str()?;
        let context_window = m["context_length"]
            .as_u64()
            .or_else(|| m["max_model_len"].as_u64())
            .or_else(|| m["max_context_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let max_output_tokens = m["max_tokens"]
            .as_u64()
            .or_else(|| m["max_output_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let supports_vision = m["input_modalities"]
            .as_array()
            .map(|mods| mods.iter().any(|v| v.as_str() == Some("image")));
        let pricing = m["pricing"].as_object().and_then(|p| {
            Some(crate::model::ModelPricing::per_million(
                p.get("prompt")?.as_str()?.parse().ok()?,
                p.get("completion")?.as_str()?.parse().ok()?,
                p.get("cache_creation")?
                    .as_str()?
                    .parse::<f64>()
                    .ok()
                    .unwrap_or(0.0),
                p.get("cache_read")?
                    .as_str()?
                    .parse::<f64>()
                    .ok()
                    .unwrap_or(0.0),
            ))
        });
        Some(crate::model::ModelInfo {
            id: id.to_string(),
            context_window,
            max_output_tokens,
            pricing,
            supports_thinking: None,
            supports_vision,
            tier: None,
            provider_info: None,
        })
    }

    pub async fn do_list_models(
        &self,
        auth: &ResolvedAuth,
    ) -> Result<Vec<crate::model::ModelInfo>, AgentError> {
        self.fetch_and_parse_models(auth, MODELS_PATH, Self::default_model_parser)
            .await
    }
}

/// Bundled OpenAI-compatible bearer transport state shared by all native
/// chat-completions providers (auth lock, optional key rotation pool, and
/// optional system prompt prefix).
pub(crate) struct CompatClient {
    compat: OpenAiCompatProvider,
    auth: Arc<Mutex<ResolvedAuth>>,
    key_pool: Option<KeyPool>,
    system_prefix: Option<String>,
}

impl CompatClient {
    pub(crate) fn new(
        config: &'static OpenAiCompatConfig,
        timeouts: Timeouts,
    ) -> Result<Self, AgentError> {
        let pool = KeyPool::resolve(config.slug, config.api_key_env)?;
        let auth = ResolvedAuth::bearer(config.slug, pool.current())?;
        Self::from_parts(config, Arc::new(Mutex::new(auth)), Some(pool), timeouts)
    }

    pub(crate) fn new_with_resolved_base_url(
        config: &'static OpenAiCompatConfig,
        timeouts: Timeouts,
    ) -> Result<Self, AgentError> {
        let pool = KeyPool::resolve(config.slug, config.api_key_env)?;
        let mut auth = ResolvedAuth::bearer(config.slug, pool.current())?;
        let providers = maki_config::providers::ProvidersConfig::load_or_default();
        if let Some(url) =
            maki_config::providers::resolve_base_url(config.slug, providers.get(config.slug))
        {
            auth.base_url = Some(url);
        }
        Self::from_parts(config, Arc::new(Mutex::new(auth)), Some(pool), timeouts)
    }

    pub(crate) fn with_auth(
        config: &'static OpenAiCompatConfig,
        auth: Arc<Mutex<ResolvedAuth>>,
        timeouts: Timeouts,
    ) -> Result<Self, AgentError> {
        Self::from_parts(config, auth, None, timeouts)
    }

    pub(crate) fn from_parts(
        config: &'static OpenAiCompatConfig,
        auth: Arc<Mutex<ResolvedAuth>>,
        key_pool: Option<KeyPool>,
        timeouts: Timeouts,
    ) -> Result<Self, AgentError> {
        Ok(Self {
            compat: OpenAiCompatProvider::new(config, timeouts)?,
            auth,
            key_pool,
            system_prefix: None,
        })
    }

    pub(crate) fn with_system_prefix(mut self, prefix: Option<String>) -> Self {
        self.system_prefix = prefix;
        self
    }

    pub(crate) fn compat(&self) -> &OpenAiCompatProvider {
        &self.compat
    }

    pub(crate) fn auth_lock(&self) -> &Arc<Mutex<ResolvedAuth>> {
        &self.auth
    }

    pub(crate) fn auth_snapshot(&self) -> ResolvedAuth {
        self.auth.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn system_prefix(&self) -> &Option<String> {
        &self.system_prefix
    }

    pub(crate) fn stream_body(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
    ) -> (ResolvedAuth, Value) {
        self.stream_body_with_auth(&self.auth, model, messages, system, tools)
    }

    pub(crate) fn stream_body_with_auth(
        &self,
        auth: &Mutex<ResolvedAuth>,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
    ) -> (ResolvedAuth, Value) {
        let auth = auth.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut buf = String::new();
        let system = with_prefix(&self.system_prefix, system, &mut buf);
        (auth, self.compat.build_body(model, messages, system, tools))
    }

    pub(crate) async fn do_stream(
        &self,
        model: &Model,
        extra_headers: &[(&str, &str)],
        body: &Value,
        event_tx: &Sender<ProviderEvent>,
        auth: &ResolvedAuth,
    ) -> Result<StreamResponse, AgentError> {
        self.compat
            .do_stream(model, extra_headers, body, event_tx, auth)
            .await
    }

    pub(crate) async fn list_models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        let auth = self.auth_snapshot();
        self.compat.do_list_models(&auth).await
    }

    pub(crate) async fn fetch_and_parse_models(
        &self,
        path: &str,
        parse_fn: impl Fn(&Value) -> Option<ModelInfo>,
    ) -> Result<Vec<ModelInfo>, AgentError> {
        let auth = self.auth_snapshot();
        self.compat
            .fetch_and_parse_models(&auth, path, parse_fn)
            .await
    }

    pub(crate) async fn get_text(&self, url: &str) -> Result<String, AgentError> {
        let auth = self.auth_snapshot();
        self.compat.get_text(&auth, url).await
    }

    pub(crate) fn keys(&self) -> Option<KeyRotation<'_>> {
        key_rotation(&self.key_pool, &self.auth, KeyHeader::Bearer)
    }
}

pub fn convert_messages(messages: &[Message], system: &str) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];

    for msg in messages {
        match msg.role {
            Role::User => {
                let mut tool_results = Vec::new();
                let mut text_parts: Vec<&str> = Vec::new();
                let mut image_parts = Vec::new();

                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::Image { source } => {
                            image_parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": source.to_data_url() }
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            tool_results.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": content,
                            }));
                        }
                        ContentBlock::ToolUse { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. } => {}
                    }
                }

                // Tool messages must directly follow the assistant's
                // tool_calls, before any user content.
                out.extend(tool_results);
                if !image_parts.is_empty() {
                    let mut parts = image_parts;
                    if !text_parts.is_empty() {
                        parts.push(json!({"type": "text", "text": text_parts.join("\n")}));
                    }
                    out.push(json!({"role": "user", "content": parts}));
                } else if !text_parts.is_empty() {
                    out.push(json!({"role": "user", "content": text_parts.join("\n")}));
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut reasoning_text = String::new();
                let mut tool_calls = Vec::new();

                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => text.push_str(t),
                        ContentBlock::Thinking { thinking, .. } => {
                            reasoning_text.push_str(thinking);
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": input.to_string(),
                                }
                            }));
                        }
                        ContentBlock::ToolResult { .. }
                        | ContentBlock::Image { .. }
                        | ContentBlock::RedactedThinking { .. } => {}
                    }
                }

                if !text.is_empty() || !tool_calls.is_empty() || !reasoning_text.is_empty() {
                    // Always emit string `content` (""): some OpenAI-compatible
                    // backends (e.g. Cloudflare Workers AI gpt-oss) reject
                    // omitted/null content on assistant tool-call messages.
                    let mut msg_obj = json!({"role": "assistant", "content": text});
                    if !reasoning_text.is_empty() {
                        msg_obj["reasoning_content"] = Value::String(reasoning_text);
                    }
                    if !tool_calls.is_empty() {
                        msg_obj["tool_calls"] = Value::Array(tool_calls);
                    }
                    out.push(msg_obj);
                }
            }
        }
    }

    out
}

/// A tool can reach us without a usable `input_schema`. Dropping it would take
/// the tool away from the model behind its back, and `{}` makes strict providers
/// (MiniMax, Kimi) reject the whole request, so it ships a schema that takes no
/// arguments.
pub(crate) fn tool_parameters(tool: &Value) -> Value {
    match tool.get("input_schema") {
        Some(schema) if schema.is_object() => schema.clone(),
        _ => json!({ "type": "object", "properties": {} }),
    }
}

/// Which wire shape a dialect wants its tools in.
#[derive(Clone, Copy)]
pub(crate) enum ToolShape {
    /// `{"type": "function", "function": {...}}` — chat completions.
    ChatCompletions,
    /// Flat, with `strict` pinned off — the Responses API.
    Responses,
}

pub fn convert_tools(anthropic_tools: &Value, shape: ToolShape) -> Value {
    let Some(tools) = anthropic_tools.as_array() else {
        return json!([]);
    };

    Value::Array(
        tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name")?;
                let description = t.get("description")?;
                let parameters = tool_parameters(t);
                Some(match shape {
                    ToolShape::ChatCompletions => json!({
                        "type": "function",
                        "function": {
                            "name": name,
                            "description": description,
                            "parameters": parameters,
                        }
                    }),
                    ToolShape::Responses => json!({
                        "type": "function",
                        "name": name,
                        "description": description,
                        "parameters": parameters,
                        "strict": false,
                    }),
                })
            })
            .collect(),
    )
}

#[derive(Deserialize)]
struct ToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<ContentDelta>,
    reasoning_content: Option<String>,
    /// vLLM sends `reasoning` instead of `reasoning_content`, and AxonHub
    /// sends both, so a serde alias would fail on the duplicate field.
    reasoning: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

// Variant order matters: serde tries untagged variants in declaration order, so
// the overwhelmingly common plain-string delta should be attempted first. The
// two shapes are structurally disjoint, so this is purely a speed win.
#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum ContentDelta {
    String(String),
    Array(Vec<ContentDeltaPart>),
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ContentDeltaPart {
    Text { text: String },
    Thinking { thinking: Vec<ThinkingDelta> },
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum ThinkingDelta {
    Block(ThinkingDeltaBlock),
    String(String),
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ThinkingDeltaBlock {
    Text { text: String },
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: Option<ChunkDelta>,
    #[serde(default)]
    message: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: u32,
}

/// Reasoning-model breakdown of `completion_tokens`. OpenRouter, DeepSeek and
/// other OpenAI-shaped providers all use OpenAI's field name here.
#[derive(Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: u32,
}

#[derive(Deserialize)]
struct ChunkUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// DeepSeek reports cache hits here instead of `prompt_tokens_details`.
    #[serde(default)]
    prompt_cache_hit_tokens: u32,
    completion_tokens_details: Option<CompletionTokensDetails>,
    /// What the request billed, which routers like OpenRouter attach to usage.
    #[serde(default, deserialize_with = "lenient_cost")]
    cost: Option<f64>,
}

/// No standard covers `cost`, so a gateway may quote it as a string or in a
/// shape we have never seen. A chunk we cannot parse is dropped whole, and this
/// is the chunk carrying the turn's token counts, so reading the price has to
/// be allowed to fail on its own.
fn lenient_cost<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Ok(match Option::<Value>::deserialize(deserializer)? {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

#[derive(Deserialize)]
struct SseChunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<ChunkUsage>,
    /// OpenRouter reports the upstream that served the request here.
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

pub(crate) struct ToolAccumulator {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    /// Responses API only: the `output_index` a call is keyed by. Chat
    /// completions index accumulators positionally instead.
    pub(crate) output_index: Option<u64>,
}

impl ToolAccumulator {
    /// Plenty of providers never send a tool call id, so we hand out our own the
    /// moment the call shows up instead of at the end of the stream, which is
    /// what lets `ToolUseStart` carry an id the agent can match against the
    /// finished call. The counter is process wide because a parent turn and a
    /// subagent turn stream side by side, and numbering per response had both of
    /// them mint `maki_unnamed_0`. The per-process tag extends that uniqueness
    /// across runs, so resuming a session cannot re-mint an id its transcript
    /// already carries.
    fn new() -> Self {
        Self {
            id: format!(
                "{UNNAMED_TOOL_ID_PREFIX}{}_{}",
                *PROCESS_TAG,
                NEXT_UNNAMED_TOOL_ID.fetch_add(1, Ordering::Relaxed)
            ),
            name: String::new(),
            arguments: String::new(),
            output_index: None,
        }
    }
}

/// The first non-empty text a stream emits carries the template's leading
/// whitespace; trim only that first sighting, pass later deltas through.
pub(crate) fn first_text(is_first: &mut bool, content: String) -> String {
    if *is_first {
        *is_first = false;
        content.trim_start().to_string()
    } else {
        content
    }
}

pub async fn parse_sse(
    reader: impl AsyncBufRead + Unpin,
    event_tx: &Sender<ProviderEvent>,
    stream_timeout: Duration,
) -> Result<StreamResponse, AgentError> {
    let mut lines = reader.lines();

    let mut text = String::new();
    let mut reasoning_text = String::new();
    let mut tool_accumulators: Vec<ToolAccumulator> = Vec::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason: Option<StopReason> = None;
    let mut upstream = crate::Upstream::default();
    let mut is_first_content = true;
    let mut saw_done = false;
    let mut deadline = Instant::now() + stream_timeout;

    while let Some(line) = next_sse_event(&mut lines, &mut deadline, stream_timeout).await? {
        let SseLine::Data(data) = line else {
            continue;
        };

        if data == STREAM_DONE {
            saw_done = true;
            break;
        }

        if let Some(err) = sse_error_sniff(&data) {
            return Err(err);
        }

        let chunk: SseChunk = match serde_json::from_str(&data) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, raw_sse = %data, "failed to parse SSE chunk");
                continue;
            }
        };

        // Every chunk repeats these; keep the first non-empty sighting.
        if upstream.name.is_none() {
            upstream.name = chunk.provider.filter(|p| !p.is_empty());
        }
        if upstream.generation_id.is_none() {
            upstream.generation_id = chunk.id.filter(|i| !i.is_empty());
        }

        if let Some(u) = chunk.usage {
            let cached = u
                .prompt_tokens_details
                .map_or(0, |d| d.cached_tokens)
                .max(u.prompt_cache_hit_tokens);
            usage = TokenUsage {
                input: u.prompt_tokens.saturating_sub(cached),
                output: u.completion_tokens,
                cache_read: cached,
                cache_creation: 0,
                reasoning: u
                    .completion_tokens_details
                    .map_or(0, |d| d.reasoning_tokens),
                cost: u.cost,
            };
        }

        let Some(choice) = chunk.choices.into_iter().next() else {
            continue;
        };

        if let Some(reason) = choice.finish_reason {
            stop_reason = Some(StopReason::from_openai(&reason));
        }

        let Some(delta) = choice.delta.or(choice.message) else {
            continue;
        };

        if let Some(reasoning) = [delta.reasoning_content, delta.reasoning]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
        {
            reasoning_text.push_str(&reasoning);
            event_tx
                .send_async(ProviderEvent::ThinkingDelta { text: reasoning })
                .await?;
        }

        match delta.content {
            Some(ContentDelta::String(content_str)) if !content_str.is_empty() => {
                let content = first_text(&mut is_first_content, content_str);

                if !content.is_empty() {
                    text.push_str(&content);
                    event_tx
                        .send_async(ProviderEvent::TextDelta { text: content })
                        .await?;
                }
            }
            Some(ContentDelta::Array(content_array)) => {
                for part in content_array {
                    match part {
                        ContentDeltaPart::Thinking { thinking } => {
                            for thinking_block in thinking {
                                let content = match thinking_block {
                                    ThinkingDelta::Block(ThinkingDeltaBlock::Text {
                                        text: content_str,
                                    }) => content_str,
                                    ThinkingDelta::String(content_str) => content_str,
                                };

                                if content.is_empty() {
                                    continue;
                                }

                                reasoning_text.push_str(&content);
                                event_tx
                                    .send_async(ProviderEvent::ThinkingDelta { text: content })
                                    .await?;
                            }
                        }
                        ContentDeltaPart::Text { text: content_str } => {
                            let content = first_text(&mut is_first_content, content_str);

                            if !content.is_empty() {
                                text.push_str(&content);
                                event_tx
                                    .send_async(ProviderEvent::TextDelta { text: content })
                                    .await?;
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(tc_deltas) = delta.tool_calls {
            for tc in tc_deltas {
                if tc.index >= MAX_TOOL_CALLS_PER_MESSAGE {
                    warn!(index = tc.index, "ignoring out-of-range tool call index");
                    continue;
                }
                while tool_accumulators.len() <= tc.index {
                    tool_accumulators.push(ToolAccumulator::new());
                }
                let acc = &mut tool_accumulators[tc.index];
                let was_unnamed = acc.name.is_empty();
                // An "" id off the wire is no id at all, and it must not wipe ours.
                if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                    acc.id = id;
                }
                // GLM-5.2 via Mistral sends "" names in subsequent chunks; skip to keep the accumulated name.
                if let Some(func) = tc.function {
                    if let Some(name) = func.name
                        && !name.is_empty()
                    {
                        acc.name = name;
                    }
                    if let Some(args) = func.arguments {
                        acc.arguments.push_str(&args);
                    }
                }
                if was_unnamed && !acc.name.is_empty() {
                    event_tx
                        .send_async(ProviderEvent::ToolUseStart {
                            id: acc.id.clone(),
                            name: acc.name.clone(),
                        })
                        .await?;
                }
            }
        }
    }

    // EOF with neither `data: [DONE]` nor a `finish_reason` means the response
    // was cut off mid-flight; a half-streamed tool call must not run with
    // whatever arguments survived. Some compatible backends close right after
    // the finishing chunk, so the sentinel alone cannot be required.
    if !saw_done && stop_reason.is_none() {
        return Err(AgentError::StreamTruncated);
    }

    let mut content_blocks: Vec<ContentBlock> = Vec::new();

    if !reasoning_text.is_empty() {
        content_blocks.push(ContentBlock::Thinking {
            thinking: reasoning_text,
            signature: None,
        });
    }

    if !text.is_empty() {
        content_blocks.push(ContentBlock::Text { text });
    }

    for acc in tool_accumulators {
        let input: Value = match serde_json::from_str(&acc.arguments) {
            Ok(v) => {
                debug!(tool = %acc.name, json = %acc.arguments, "tool input JSON");
                v
            }
            Err(e) => {
                warn!(error = %e, tool = %acc.name, json = %acc.arguments, "malformed tool JSON, falling back to {{}}");
                Value::Object(Default::default())
            }
        };
        let name = if acc.name.is_empty() {
            warn!(id = %acc.id, raw_args = %acc.arguments, "provider sent empty tool_use name; substituting placeholder");
            "maki_unknown_tool".to_owned()
        } else {
            acc.name
        };
        content_blocks.push(ContentBlock::tool_use(acc.id, name, input));
    }

    Ok(StreamResponse {
        message: Message {
            role: Role::Assistant,
            content: content_blocks,
            ..Default::default()
        },
        usage,
        stop_reason,
        upstream: (!upstream.is_empty()).then_some(upstream),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::io::Cursor;
    use test_case::test_case;

    const TEST_STREAM_TIMEOUT: Duration = Duration::from_secs(300);
    const COUNTS_SURVIVE_A_BAD_COST: &str =
        "a price we cannot read must not take the token counts down with it";

    const TOOL_NAME: &str = "word_count";
    const TOOL_DESCRIPTION: &str = "Count words.";
    const TOOL_MUST_SURVIVE: &str = "a tool without a schema still belongs in the request";
    const RESPONSES: usize = 2;
    const TOOLS_PER_RESPONSE: usize = 2;
    const TWO_UNNAMED_TOOL_CALLS_SSE: &str = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}},{\"index\":1,\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}]}\n\
\n\
data: [DONE]\n";
    const IDS_MUST_DIFFER: &str =
        "two turns streaming at once must not land on the same synthetic id";
    const PENDING_ID_MUST_MATCH: &str =
        "the id streamed as the call starts must match the finished tool call";
    const PREFIX_MUST_SURVIVE: &str = "everything that recognises a minted id keys off the prefix";
    const TAG_MUST_BE_PER_PROCESS: &str =
        "the tag separates runs of the same session, so it is stable within a process";

    #[test_case(json!({"name": TOOL_NAME, "description": TOOL_DESCRIPTION}) ; "missing_schema")]
    #[test_case(json!({"name": TOOL_NAME, "description": TOOL_DESCRIPTION, "input_schema": null}) ; "null_schema")]
    fn convert_tools_defaults_missing_parameters(tool: Value) {
        let function = &convert_tools(&json!([tool]), ToolShape::ChatCompletions)[0]["function"];
        assert_eq!(function["name"], json!(TOOL_NAME), "{TOOL_MUST_SURVIVE}");
        assert_eq!(
            function["parameters"],
            json!({"type": "object", "properties": {}})
        );
    }

    #[test]
    fn default_model_parser_reads_context_and_output_length() {
        let m = json!({"id": "m", "context_length": 524_288, "max_output_length": 65_536});
        let info = OpenAiCompatProvider::default_model_parser(&m).unwrap();
        assert_eq!(info.context_window, Some(524_288));
        assert_eq!(info.max_output_tokens, Some(65_536));
    }

    #[test]
    fn default_model_parser_missing_pricing_stays_none() {
        let info = OpenAiCompatProvider::default_model_parser(&json!({"id": "m"})).unwrap();
        assert!(info.pricing.is_none());
    }

    #[test_case(json!({"id": "m", "input_modalities": ["text", "image"]}), Some(true) ; "image_modality_enables_vision")]
    #[test_case(json!({"id": "m", "input_modalities": ["text"]}), Some(false) ; "text_only_disables_vision")]
    #[test_case(json!({"id": "m"}), None ; "missing_modalities_stays_unknown")]
    fn default_model_parser_vision_flag(m: Value, expected: Option<bool>) {
        let info = OpenAiCompatProvider::default_model_parser(&m).unwrap();
        assert_eq!(info.supports_vision, expected);
    }

    #[test]
    fn parse_sse_errors_on_eof_without_done() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n";

            let (tx, _rx) = flume::unbounded();
            let err = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap_err();
            assert!(matches!(err, AgentError::StreamTruncated));
        })
    }

    #[test]
    fn parse_sse_accepts_eof_after_finish_reason_without_done() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"whole\"}}]}\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();
            assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
        })
    }

    #[test]
    fn parse_sse_reads_reasoning_tokens_from_usage() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":30,\"completion_tokens_details\":{\"reasoning_tokens\":18}}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert_eq!(resp.usage.output, 30);
            // Reasoning is a slice of completion_tokens, not an addition.
            assert_eq!(resp.usage.reasoning, 18);
            assert_eq!(resp.usage.context_tokens(), 40);
        })
    }

    #[test]
    fn parse_sse_without_reasoning_details_reports_no_thinking() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert_eq!(resp.usage.reasoning, 0);
        })
    }

    #[test]
    fn parse_sse_text_and_usage() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\
\n\
data: [DONE]\n";

            let (tx, rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert_eq!(resp.usage.input, 60);
            assert_eq!(resp.usage.output, 10);
            assert_eq!(resp.usage.cache_read, 40);
            assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
            assert!(
                matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "Hello world")
            );
            assert!(!resp.message.has_tool_calls());

            let mut deltas = Vec::new();
            while let Ok(e) = rx.try_recv() {
                if let ProviderEvent::TextDelta { text } = e {
                    deltas.push(text);
                }
            }
            assert_eq!(deltas, vec!["Hello", " world"]);
        })
    }

    #[test]
    fn parse_sse_deepseek_cache_hit_tokens() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_cache_hit_tokens\":80,\"prompt_cache_miss_tokens\":20}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert_eq!(resp.usage.input, 20);
            assert_eq!(resp.usage.cache_read, 80);
            assert_eq!(resp.usage.output, 10);
        })
    }

    /// OpenRouter quotes the bill on the same chunk as the token counts, so the
    /// counts have to come through whatever it says the price is.
    #[test_case(json!(0.00045), Some(0.00045)   ; "number")]
    #[test_case(json!("0.00045"), Some(0.00045) ; "quoted_number")]
    #[test_case(json!("free"), None             ; "unparsable_string")]
    #[test_case(json!({"usd": 0.00045}), None   ; "unknown_shape")]
    #[test_case(json!(null), None               ; "null")]
    fn parse_sse_cost_from_usage(cost: Value, expected: Option<f64>) {
        smol::block_on(async {
            let chunk = json!({
                "choices": [{"finish_reason": "stop", "delta": {}}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 10, "cost": cost},
            });
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n");

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert_eq!(resp.usage.input, 100, "{COUNTS_SURVIVE_A_BAD_COST}");
            assert_eq!(resp.usage.output, 10, "{COUNTS_SURVIVE_A_BAD_COST}");
            assert_eq!(resp.usage.cost, expected);
        })
    }

    #[test]
    fn parse_sse_reasoning_and_content() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Let me think\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"...\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\
\n\
data: [DONE]\n";

            let (tx, rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert!(
                matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Let me think...")
            );
            assert!(
                matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello")
            );

            let mut thinking = Vec::new();
            let mut text_deltas = Vec::new();
            while let Ok(e) = rx.try_recv() {
                match e {
                    ProviderEvent::ThinkingDelta { text } => thinking.push(text),
                    ProviderEvent::TextDelta { text } => text_deltas.push(text),
                    ProviderEvent::ToolUseStart { .. } => {}
                    ProviderEvent::PromptProgress { .. } => {}
                }
            }
            assert_eq!(thinking, vec!["Let me think", "..."]);
            assert_eq!(text_deltas, vec!["Hello"]);
        })
    }

    #[test_case(r#"{"reasoning_content":"think","reasoning":"ignored"}"#; "prefers_reasoning_content")]
    #[test_case(r#"{"reasoning":"think"}"#; "reasoning_only")]
    #[test_case(r#"{"reasoning_content":"","reasoning":"think"}"#; "empty_reasoning_content_falls_back")]
    fn parse_sse_proxy_reasoning_variants(delta: &str) {
        smol::block_on(async {
            let sse = format!("data: {{\"choices\":[{{\"delta\":{delta}}}]}}\n\ndata: [DONE]\n");

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert!(
                matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "think")
            );
        })
    }

    #[test]
    fn convert_messages_structure() {
        let messages = vec![
            Message::user("hello".to_string()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "thinking...".to_string(),
                    },
                    ContentBlock::tool_use("tc_1", "bash", json!({"command": "ls"})),
                ],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "tc_1".to_string(),
                    content: "file.txt".to_string(),
                    is_error: false,
                }],
                ..Default::default()
            },
        ];

        let wire = convert_messages(&messages, "be helpful");

        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[0]["content"], "be helpful");
        assert_eq!(wire[1]["role"], "user");
        assert_eq!(wire[1]["content"], "hello");
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[2]["content"], "thinking...");
        assert_eq!(wire[2]["tool_calls"][0]["id"], "tc_1");
        assert_eq!(wire[2]["tool_calls"][0]["type"], "function");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[3]["tool_call_id"], "tc_1");
        assert_eq!(wire[3]["content"], "file.txt");
    }

    #[test]
    fn convert_messages_assistant_tool_calls_only_has_content() {
        let messages = vec![
            Message::user("list files".to_string()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "tc_1",
                    "bash",
                    json!({"command": "ls"}),
                )],
                ..Default::default()
            },
        ];

        let wire = convert_messages(&messages, "be helpful");

        assert_eq!(wire[2]["role"], "assistant");
        // `content` must be a present string ("") even with only tool_calls;
        // strict OpenAI-compatible backends reject null/omitted content.
        assert_eq!(wire[2]["content"], "");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "bash");
    }

    #[test]
    fn convert_tools_structure() {
        let anthropic = json!([{
            "name": "bash",
            "description": "Run a command",
            "input_schema": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            }
        }]);

        let openai = convert_tools(&anthropic, ToolShape::ChatCompletions);
        let tool = &openai[0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["function"]["name"], "bash");
        assert_eq!(tool["function"]["description"], "Run a command");
        assert_eq!(tool["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn parse_sse_multiple_parallel_tool_calls() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c2\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"command\\\": \\\"ls\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"{\\\"path\\\": \\\"/tmp\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3}}\n\
\n\
data: [DONE]\n";

            let (tx, rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            let tools: Vec<_> = resp.message.tool_uses().collect();
            assert_eq!(tools.len(), 2);
            assert_eq!(tools[0].0, "c1");
            assert_eq!(tools[0].1, "bash");
            assert_eq!(tools[0].2["command"], "ls");
            assert_eq!(tools[1].0, "c2");
            assert_eq!(tools[1].1, "read");
            assert_eq!(tools[1].2["path"], "/tmp");
            assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));

            let starts: Vec<_> = rx
                .drain()
                .filter_map(|e| match e {
                    ProviderEvent::ToolUseStart { id, name } => Some((id, name)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                starts,
                vec![("c1".into(), "bash".into()), ("c2".into(), "read".into()),]
            );
        })
    }

    #[test]
    fn parse_sse_error_payload_returns_err() {
        smol::block_on(async {
            let sse = "\
data: {\"error\":{\"message\":\"Server overloaded\",\"type\":\"overloaded_error\"}}\n";

            let (tx, _rx) = flume::unbounded();
            let err = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap_err();

            match err {
                AgentError::Api {
                    status, message, ..
                } => {
                    assert_eq!(status, 529);
                    assert_eq!(message, "Server overloaded");
                }
                other => panic!("expected Api error, got: {other:?}"),
            }
        })
    }

    #[test]
    fn parse_sse_empty_tool_id_and_name_get_placeholders() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"tool_calls\\\":[{\\\"tool\\\":\\\"read\\\"}]}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            let tools: Vec<_> = resp.message.tool_uses().collect();
            assert_eq!(tools.len(), 1);
            assert!(!tools[0].0.is_empty(), "id must be non-empty for Bedrock");
            assert!(!tools[0].1.is_empty(), "name must be non-empty for Bedrock");
        })
    }

    #[test]
    fn parse_sse_unnamed_tool_ids_never_repeat() {
        smol::block_on(async {
            let mut minted = Vec::new();
            for _ in 0..RESPONSES {
                let (tx, rx) = flume::unbounded();
                let resp = parse_sse(
                    Cursor::new(TWO_UNNAMED_TOOL_CALLS_SSE.as_bytes()),
                    &tx,
                    TEST_STREAM_TIMEOUT,
                )
                .await
                .unwrap();

                let ids: Vec<String> = resp
                    .message
                    .tool_uses()
                    .map(|(id, _, _)| id.to_owned())
                    .collect();
                assert_eq!(ids.len(), TOOLS_PER_RESPONSE);
                let started: Vec<String> = rx
                    .drain()
                    .filter_map(|e| match e {
                        ProviderEvent::ToolUseStart { id, .. } => Some(id),
                        _ => None,
                    })
                    .collect();
                assert_eq!(started, ids, "{PENDING_ID_MUST_MATCH}");
                minted.extend(ids);
            }

            let total = minted.len();
            minted.sort();
            minted.dedup();
            assert_eq!(minted.len(), total, "{IDS_MUST_DIFFER}");
        })
    }

    #[test]
    fn minted_tool_ids_differ_and_carry_the_process_tag() {
        let first = ToolAccumulator::new().id;
        let second = ToolAccumulator::new().id;

        assert_ne!(first, second, "{IDS_MUST_DIFFER}");
        for id in [&first, &second] {
            let tail = id
                .strip_prefix(UNNAMED_TOOL_ID_PREFIX)
                .unwrap_or_else(|| panic!("{PREFIX_MUST_SURVIVE}: {id}"));
            let (tag, counter) = tail.split_once('_').expect("minted ids carry a counter");
            assert_eq!(tag, *PROCESS_TAG, "{TAG_MUST_BE_PER_PROCESS}");
            assert_eq!(tag.len(), PROCESS_TAG_LEN, "{TAG_MUST_BE_PER_PROCESS}");
            assert!(counter.parse::<u64>().is_ok(), "{IDS_MUST_DIFFER}");
        }
    }

    #[test]
    fn parse_sse_malformed_tool_json_yields_empty_object() {
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{broken\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            let tools: Vec<_> = resp.message.tool_uses().collect();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].1, "bash");
            assert_eq!(*tools[0].2, Value::Object(Default::default()));
        })
    }

    #[test]
    fn parse_sse_empty_name_in_subsequent_chunks_preserves_first_name() {
        // GLM-5.2 via Mistral sends the tool name in the first chunk and "" in
        // subsequent chunks. The accumulated name must not be overwritten.
        smol::block_on(async {
            let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"{\\\"path\\\": \\\"/tmp\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"/file\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n";

            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            let tools: Vec<_> = resp.message.tool_uses().collect();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].1, "read");
            assert_eq!(tools[0].2["path"], "/tmp/file");
        })
    }

    #[test]
    fn convert_messages_user_with_image() {
        use crate::types::{ImageMediaType, ImageSource};
        use std::sync::Arc;
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("abc123"));
        let msgs = vec![Message::user_with_images("describe".into(), vec![source])];
        let result = convert_messages(&msgs, "system");
        let user = &result[1];
        let content = user["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image_url");
        assert!(
            content[0]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "describe");
    }

    #[test]
    fn convert_messages_tool_results_precede_tool_returned_image() {
        use crate::types::{ImageMediaType, ImageSource};
        use std::sync::Arc;
        let msgs = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "[image: pic.png 1KB]".into(),
                    is_error: false,
                },
                ContentBlock::Image {
                    source: ImageSource::new(ImageMediaType::Png, Arc::from("abc123")),
                },
            ],
            ..Default::default()
        }];
        let result = convert_messages(&msgs, "system");
        assert_eq!(result[1]["role"], "tool");
        assert_eq!(result[1]["tool_call_id"], "t1");
        assert_eq!(result[2]["role"], "user");
        assert_eq!(result[2]["content"][0]["type"], "image_url");
    }

    #[test]
    fn convert_messages_user_text_only_stays_string() {
        let msgs = vec![Message::user("hello".into())];
        let result = convert_messages(&msgs, "system");
        assert!(result[1]["content"].is_string());
    }

    #[test]
    fn convert_messages_assistant_with_reasoning() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Let me think...".into(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "Hello".into(),
                },
            ],
            ..Default::default()
        }];
        let wire = convert_messages(&messages, "");
        let asst = &wire[1];
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["content"], "Hello");
        assert_eq!(asst["reasoning_content"], "Let me think...");
    }

    #[test]
    fn convert_messages_assistant_reasoning_only() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "Just thinking...".into(),
                signature: None,
            }],
            ..Default::default()
        }];
        let wire = convert_messages(&messages, "");
        let asst = &wire[1];
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["reasoning_content"], "Just thinking...");
        assert_eq!(asst["content"], "");
    }

    #[test]
    fn parse_sse_empty_stream() {
        smol::block_on(async {
            let sse = "data: [DONE]\n";
            let (tx, _rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();
            assert!(resp.message.content.is_empty());
            assert_eq!(resp.usage, TokenUsage::default());
            assert_eq!(resp.stop_reason, None);
        })
    }

    #[test]
    fn parse_sse_content_as_array_with_thinking() {
        smol::block_on(async {
            // Test parsing content as an array with thinking blocks
            let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"Let me think\"}]}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"...\"}]}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: [DONE]\n";

            let (tx, rx) = flume::unbounded();
            let resp = parse_sse(Cursor::new(sse.as_bytes()), &tx, TEST_STREAM_TIMEOUT)
                .await
                .unwrap();

            assert!(
                matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Let me think..."),
                "{:?}",
                resp.message.content[0],
            );
            assert!(
                matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello")
            );

            let mut thinking_deltas = Vec::new();
            let mut text_deltas = Vec::new();
            while let Ok(e) = rx.try_recv() {
                match e {
                    ProviderEvent::ThinkingDelta { text } => thinking_deltas.push(text),
                    ProviderEvent::TextDelta { text } => text_deltas.push(text),
                    _ => {}
                }
            }

            assert_eq!(text_deltas, vec!["Hello"]);
            assert_eq!(thinking_deltas, vec!["Let me think", "..."]);
        })
    }
}
