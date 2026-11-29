use crate::settings::SettingsExt;
// SSE framing and provider decoding adapted from the user's glmbot.
use std::collections::BTreeMap;
use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use std::time::Duration;

use crate::settings::{Api, Settings};
use crate::state::SessionModel;
use super::auth::AuthStore;
mod codex;
mod completions;
pub mod recovery;
pub use recovery::Recovery;

#[derive(Debug)]
pub struct StreamFailure(anyhow::Error);
impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}
impl std::error::Error for StreamFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(self.0.as_ref()) }
}
// Stream events use both HTTP-like numbers and provider-specific strings.
// Unknown/permanent errors remain actionable instead of entering a retry loop.
fn transient_stream_error(error: &Value) -> bool {
    let codes = [&error["code"], &error["type"], &error["status"], &error["status_code"], &error["metadata"]["error_type"]];
    // A rate-limit envelope can also carry exhausted quota or invalid credentials;
    // retrying those cannot help. Explicit permanent causes take precedence.
    if recovery::reasoning_rejected(error) || codes.iter().any(|code| matches!(code.as_str(),
        Some("invalid_api_key" | "authentication_error" | "unauthorized" | "permission_denied"
            | "insufficient_quota" | "billing_hard_limit_reached" | "usage_limit_reached" | "quota_exceeded"
            | "invalid_request" | "invalid_request_error" | "context_length_exceeded" | "context_window_exceeded"
            | "content_policy_violation" | "content_filter"))) { return false; }
    codes.into_iter().any(|code| {
            let status = code.as_u64().or_else(|| code.as_str().and_then(|v| v.parse::<u64>().ok()));
            status.is_some_and(|status| matches!(status, 408 | 429 | 500..=599))
                || matches!(code.as_str(), Some("server_error" | "internal_error" | "internal_server_error"
                    | "upstream_error" | "upstream_stream_error" | "stream_error" | "stream_disconnected"
                    | "rate_limit_exceeded" | "rate_limit_error" | "too_many_requests"
                    | "overloaded_error" | "model_overloaded" | "service_unavailable"
                    | "timeout" | "request_timeout" | "timeout_error"))
        })
}
fn stream_error(error: &Value, key: &str, account: Option<&str>) -> anyhow::Error {
    let code = error["metadata"]["error_type"].as_str().map(str::to_owned)
        .or_else(|| error["code"].as_str().or_else(|| error["type"].as_str()).map(str::to_owned))
        .or_else(|| error["code"].as_u64().map(|v| v.to_string()));
    let mut detail = format!("Model provider stream error{}{}", code.map_or(String::new(), |code| format!(" ({code})")),
        error["message"].as_str().filter(|m| !m.is_empty()).map_or(String::new(), |m| format!(": {m}")));
    for secret in [Some(key),account].into_iter().flatten().filter(|s| !s.is_empty()) {
        detail = detail.replace(secret, "[redacted]");
    }
    let error_message = anyhow::anyhow!(crate::manager::bounded(&detail, 4096));
    if transient_stream_error(error) { StreamFailure(error_message).into() } else { error_message }
}
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
trait Decoder: Send + Sync {
    fn response_limit(&self) -> usize { MAX_RESPONSE_BYTES }
    fn decode(&self, event: &Value, stream: &mut Stream<'_>) -> Result<()>;
}
pub struct Stream<'a> {
    decoder: &'a dyn Decoder,
    recovery: Option<&'a Recovery>,
    pub wire_bytes: usize,
    buffer: Vec<u8>,
    pub id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub message: serde_json::Map<String, Value>,
    // A Codex summary part may start without a newline. Chunk boundaries are
    // not part boundaries; these indices identify actual thinking segments.
    pub reasoning_segment: Option<(bool, Option<u64>, Option<u64>)>,
    pub tool_calls: BTreeMap<usize, serde_json::Map<String, Value>>,
    pub output_items: BTreeMap<usize, Option<Value>>,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
    pub error: Option<Value>,
    pub done: bool,
    pub data_events: u64,
    pub progress_events: u64,
    pub heartbeats: u64,
    pub images: Vec<GeneratedImage>,
}

impl<'a> Stream<'a> {
    fn new(decoder: &'a dyn Decoder) -> Self {
        Self {
            decoder,
            recovery: None,
            wire_bytes: 0,
            buffer: Vec::new(),
            id: None,
            provider: None,
            model: None,
            message: serde_json::Map::new(),
            reasoning_segment: None,
            tool_calls: BTreeMap::new(),
            output_items: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            error: None,
            done: false,
            data_events: 0,
            progress_events: 0,
            heartbeats: 0,
            images: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.wire_bytes = self.wire_bytes.saturating_add(bytes.len());
        let limit = self.decoder.response_limit();
        if self.wire_bytes > limit {
            bail!("model response exceeded {limit} bytes");
        }
        let mut scan_from = self.buffer.len().saturating_sub(3);
        self.buffer.extend_from_slice(bytes);
        let mut buffer = std::mem::take(&mut self.buffer);
        let mut consumed = 0;
        loop {
            let mut boundary = None;
            let mut index = scan_from;
            while index < buffer.len() {
                let first = match buffer[index] {
                    b'\r' if buffer.get(index + 1) == Some(&b'\n') => 2,
                    b'\r' | b'\n' => 1,
                    _ => {
                        index += 1;
                        continue;
                    }
                };
                let next = index + first;
                let second = match buffer.get(next) {
                    Some(b'\r') if buffer.get(next + 1) == Some(&b'\n') => 2,
                    Some(b'\r' | b'\n') => 1,
                    _ => {
                        index = next;
                        continue;
                    }
                };
                boundary = Some((index, first + second));
                break;
            }
            let Some((event_end, separator_len)) = boundary else {
                buffer.drain(..consumed);
                self.buffer = buffer;
                return Ok(());
            };
            self.consume_event(&buffer[consumed..event_end])?;
            if self.done || self.error.is_some() {
                return Ok(());
            }
            consumed = event_end + separator_len;
            scan_from = consumed;
        }
    }

    pub fn finish_input(&mut self) -> Result<()> {
        if self.buffer.iter().all(u8::is_ascii_whitespace) {
            self.buffer.clear();
            return Ok(());
        }
        let event = std::mem::take(&mut self.buffer);
        self.consume_event(&event)
    }

    fn consume_event(&mut self, event: &[u8]) -> Result<()> {
        let event = std::str::from_utf8(event).context("model SSE was not valid UTF-8")?;
        let mut data = String::new();
        let mut comment = false;
        for line in event.split(['\r', '\n']) {
            if let Some(value) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
            } else if line.starts_with(':') {
                comment = true;
            }
        }
        if data.is_empty() {
            if comment {
                self.heartbeats += 1;
            }
            return Ok(());
        }
        if data == "[DONE]" {
            return self.decoder.decode(&Value::String("[DONE]".into()), self);
        }

        let event: Value = serde_json::from_str(&data)
            .context("model SSE event was not valid JSON")?;
        self.data_events += 1;
        self.decoder.decode(&event, self)
    }

    pub fn assistant_message(&self) -> Value {
        let mut message = self.message.clone();
        message.insert("role".into(), Value::String("assistant".into()));
        message.entry("content").or_insert(Value::Null);
        if !self.tool_calls.is_empty() {
            message.insert(
                "tool_calls".into(),
                Value::Array(
                    self.tool_calls
                        .values()
                        .cloned()
                        .map(Value::Object)
                        .collect(),
                ),
            );
        }
        Value::Object(message)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode { Chat, Compact, Search, Summary, Image }
pub struct GeneratedImage { pub bytes: Vec<u8> }
pub struct Completion { pub message: Value, pub tokens: Option<u64>, pub account: Option<String>, pub limited: bool, pub images: Vec<GeneratedImage> }

#[derive(Clone)]
pub struct Request<'a> {
    pub settings: &'a Settings,
    pub selected: &'a SessionModel,
    pub thinking: &'a str,
    pub messages: &'a [Value],
    pub session_id: &'a str,
    pub definitions: Vec<Value>,
    pub mode: Mode,
    pub recovery: Option<&'a Recovery>,
}
pub async fn generate(http: &reqwest::Client, auth: &AuthStore, request: Request<'_>, updates: mpsc::Sender<Value>) -> Result<Completion> {
    // Chat commits recoverable state before continuing in the agent loop. Image
    // requests must never be replayed automatically. Compaction, summaries and
    // searches have no local tool effects and can retry their disposable stream.
    if matches!(request.mode, Mode::Chat | Mode::Image) {
        return generate_request(http, auth, request, updates).await;
    }
    let mut retries = 0;
    loop {
        let recovery = Recovery::default();
        let result = generate_request(http, auth, Request { recovery:Some(&recovery), ..request.clone() }, updates.clone()).await;
        match result {
            Err(error) if error.is::<StreamFailure>() && recovery.retry_safe()
                && request.settings.agent.retry.enabled && retries < request.settings.agent.retry.max_retries => {
                let delay = request.settings.agent.retry.base_delay_ms.saturating_mul(1u64 << retries.min(16)).min(60_000);
                retries += 1;
                tracing::info!(session=%request.session_id, attempt=retries, %error, "Retrying transient model stream failure");
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            result => return result,
        }
    }
}
async fn generate_request(http: &reqwest::Client, auth: &AuthStore, request: Request<'_>, updates: mpsc::Sender<Value>) -> Result<Completion> {
    let Request { settings, selected, thinking, messages, session_id, definitions, mode, recovery } = request;
    let model = settings.model(selected)?;
    let provider = settings.providers.get(&selected.provider).context("Selected backend is not an HTTP provider")?;
    let decoder: &dyn Decoder = match provider.api { Api::Codex => &codex::Codex, Api::ChatCompletions => &completions::Completions };
    let effort = model.thinking_level_map.get(thinking).cloned().unwrap_or_else(|| match thinking {
        "off" => None, "minimal" => Some("low".into()),
        "max" | "xhigh" if provider.api == Api::ChatCompletions => Some("high".into()),
        other => Some(other.into()),
    });
    #[cfg(test)] let idle = Duration::from_millis(settings.agent.http_idle_timeout_seconds * 100);
    #[cfg(not(test))] let idle = Duration::from_secs(settings.agent.http_idle_timeout_seconds);
    // An image-only request may be billed even if its response headers are lost.
    let attempts = if mode != Mode::Image && settings.agent.retry.enabled { settings.agent.retry.max_retries } else { 0 };
    let mut rejected = None;
    let mut refreshed = false;
    let mut attempt = 0;
    loop {
        let (key, account) = auth.authorization(&selected.provider, provider.api_key_env.as_deref(), rejected.as_deref()).await?;
        let mut replay = (provider.api == Api::Codex).then(|| recovery::Replay::new(selected,account.as_deref().unwrap_or_default(),&provider.base_url,messages));
        let (route, mut body) = match provider.api {
            Api::ChatCompletions => {
                if matches!(mode,Mode::Compact | Mode::Image) { bail!("Native compaction/image generation requires Codex"); }
                let mut tools = definitions.iter().map(|tool| json!({"type":"function", "function":tool})).collect::<Vec<_>>();
                if mode != Mode::Summary && provider.web_search && selected.provider == "openrouter" {
                    tools.push(json!({"type":"openrouter:web_search", "parameters":{"engine":"exa", "max_results":5}}));
                }
                let mut body = json!({"model":model.id, "messages":messages.iter().filter(|message| message["role"] != "reasoning_recovery").map(|message| { let mut message = message.clone(); if let Some(map) = message.as_object_mut() { map.remove("usage"); map.remove("codex_output"); map.remove("annotations"); } message }).collect::<Vec<_>>(), "stream":true, "stream_options":{"include_usage":true}});
                if !tools.is_empty() { body["tools"] = json!(tools); }
                if let Some(effort) = &effort { body["reasoning"] = json!({"effort":effort}); }
                ("chat/completions", body)
            }
            Api::Codex => {
                let mut input = Vec::new(); let mut instructions = Vec::new();
                for (index, message) in messages.iter().enumerate() {
                    match message["role"].as_str() {
                        Some("system") => instructions.push(message["content"].as_str().context("System prompt is not text")?),
                        Some("checkpoint") => {
                            if message["accountId"].as_str() != account.as_deref() || message["model"].as_str() != Some(&model.id)
                                || message["baseUrl"].as_str().map(|url| url.trim_end_matches('/').trim_end_matches("/codex"))
                                    != Some(provider.base_url.trim_end_matches('/').trim_end_matches("/codex")) {
                                bail!("Native checkpoint belongs to a different account, model or endpoint; switch back or fork before compaction");
                            }
                            input.push(message["item"].clone());
                        }
                        Some("reasoning_recovery") => input.extend(replay.as_mut().unwrap().items(message)),
                        Some("user") => {
                            let content = if let Some(text) = message["content"].as_str() { vec![json!({"type":"input_text", "text":text})] }
                                else { message["content"].as_array().context("Invalid user parts")?.iter().map(|part| match part["type"].as_str() {
                                    Some("image_url") => json!({"type":"input_image", "image_url":part["image_url"]["url"], "detail":"auto"}),
                                    _ => json!({"type":"input_text", "text":part["text"]}),
                                }).collect() };
                            input.push(json!({"role":"user", "content":content}));
                        }
                        Some("assistant") => {
                            if let Some(items) = message["codex_output"].as_array() { input.extend(items.iter().cloned()); }
                            else {
                                if let Some(text) = message["content"].as_str().filter(|text| !text.is_empty()) {
                                    input.push(json!({"type":"message", "role":"assistant", "status":"completed", "id":format!("msg_tau_history_{index}"),
                                        "content":[{"type":"output_text", "text":text, "annotations":[]}]}));
                                }
                                for call in message["tool_calls"].as_array().into_iter().flatten() {
                                    input.push(json!({"type":"function_call", "call_id":call["id"], "name":call["function"]["name"], "arguments":call["function"]["arguments"]}));
                                }
                            }
                        }
                        Some("tool") => input.push(json!({"type":"function_call_output", "call_id":message["tool_call_id"], "output":message["content"]})),
                        _ => bail!("Unsupported conversation role"),
                    }
                }
                if mode == Mode::Compact { input.push(json!({"type":"compaction_trigger"})); }
                let mut tools = definitions.iter().map(|tool| { let mut tool = tool.clone(); tool["type"] = json!("function"); tool["strict"] = json!(false); tool }).collect::<Vec<_>>();
                if matches!(mode,Mode::Chat | Mode::Search | Mode::Compact) && provider.web_search { tools.push(json!({"type":"web_search", "search_context_size":"medium"})); }
                if matches!(mode,Mode::Chat | Mode::Image) { tools.push(json!({"type":"image_generation", "model":"gpt-image-2", "output_format":"png"})); }
                let mut body = json!({"model":model.id, "store":false, "stream":true, "instructions":instructions.join("\n\n"), "input":input,
                    "tools":tools, "tool_choice":if mode == Mode::Search { json!({"type":"web_search"}) } else if mode == Mode::Image { json!({"type":"image_generation"}) } else { json!("auto") },
                    "parallel_tool_calls":true, "include":["reasoning.encrypted_content"], "prompt_cache_key":session_id, "text":{"verbosity":"low"}});
                if let Some(effort) = &effort { body["reasoning"] = json!({"effort":effort, "summary":"auto"}); }
                if settings.agent.fast_mode { body["service_tier"] = json!("priority"); }
                ("responses", body)
            }
        };
        if let (Some(replay),Some(recovery)) = (&replay,recovery) { replay.capture_into(recovery); }
        if mode == Mode::Search && provider.api != Api::Codex { body["tools"] = json!([{"type":"openrouter:web_search", "parameters":{"max_results":5}}]); }
        let mut request = http.post(format!("{}/{route}", provider.base_url.trim_end_matches('/'))).bearer_auth(&key)
            .header("Accept", "text/event-stream").header("User-Agent", concat!("Tau/", env!("CARGO_PKG_VERSION")));
        if provider.api == Api::Codex {
            request = request.header("chatgpt-account-id", account.as_deref().context("Codex requires an account ID")?)
                .header("originator", "tau").header("OpenAI-Beta", "responses=experimental")
                .header("session-id", session_id).header("x-codex-beta-features", "remote_compaction_v2");
            if settings.agent.fast_mode { request = request.header("x-codex-routing-hint", format!("model={};tier=priority", model.id)); }
        }
        let response = match tokio::time::timeout(idle, request.json(&body).send()).await {
            Ok(Ok(response)) => response,
            failure if attempt < attempts => {
                drop(failure); attempt += 1;
                tokio::time::sleep(Duration::from_millis(settings.agent.retry.base_delay_ms.saturating_mul(1 << (attempt - 1)))).await;
                continue;
            }
            Ok(Err(error)) => return Err(error).context("Model request failed"),
            Err(_) => bail!("Model response headers timed out"),
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED && provider.api == Api::Codex && !refreshed {
            rejected = Some(key); refreshed = true; continue;
        }
        if (status.as_u16() == 429 || status.is_server_error()) && attempt < attempts {
            let delay = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok())
                .map(|s| s.saturating_mul(1000)).unwrap_or_else(|| settings.agent.retry.base_delay_ms.saturating_mul(1 << attempt)).min(60_000);
            attempt += 1; tokio::time::sleep(Duration::from_millis(delay)).await; continue;
        }
        if status == reqwest::StatusCode::UNAUTHORIZED && provider.api == Api::Codex {
            return Err(super::auth::SignInRequired.into());
        }
        if !status.is_success() {
            let mut body = response.bytes_stream();
            let bytes = tokio::time::timeout(Duration::from_secs(5), async {
                let mut bytes = Vec::new();
                while let Some(Ok(chunk)) = body.next().await {
                    let remaining = 16_384 - bytes.len();
                    bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    if bytes.len() == 16_384 { break; }
                }
                bytes
            }).await.unwrap_or_default();
            let error: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            if status.as_u16() == 400 && recovery::reasoning_rejected(error.get("error").unwrap_or(&error))
                && let (Some(replay),Some(recovery)) = (&replay,recovery) { recovery.reject(&replay.used); }
            let message = error.pointer("/error/message").or_else(|| error.get("message")).and_then(Value::as_str).unwrap_or_default();
            let mut message = message.replace(&key, "[redacted]");
            if let Some(account) = account.as_deref().filter(|id| !id.is_empty()) { message = message.replace(account, "[redacted]"); }
            let message = message.chars().take(320).collect::<String>();
            bail!("Model provider returned HTTP {} for {}/{}{}{}", status.as_u16(), selected.provider, selected.model_id,
                if message.is_empty() { "" } else { ": " }, message);
        }
        // The agent owns continuation: commit safe reasoning before another request.
        // Retrying here would discard that state and could repeat native image effects.
        let mut chunks = response.bytes_stream();
        let mut stream = Stream::new(decoder);
        stream.recovery = recovery;
        let check_error = |error: Option<&Value>| -> Result<()> {
            if let Some(error) = error {
                if recovery::reasoning_rejected(error) && let (Some(replay),Some(recovery)) = (&replay,recovery) { recovery.reject(&replay.used); }
                return Err(stream_error(error, &key, account.as_deref()));
            }
            Ok(())
        };
        while let Some(chunk) = tokio::time::timeout(idle, chunks.next()).await
            .map_err(|error| StreamFailure(anyhow::Error::new(error).context("Model stream stalled")))? {
            let chunk = chunk.map_err(|error| StreamFailure(anyhow::Error::new(error).context("Model stream disconnected")))?;
            stream.push(&chunk)?;
            check_error(stream.error.as_ref())?;
            if mode == Mode::Chat { updates.send(stream.assistant_message()).await.context("Agent stopped receiving model output")?; }
            if stream.done { break; }
        }
        stream.finish_input().map_err(|error| StreamFailure(error.context("Model stream ended mid-event")))?;
        check_error(stream.error.as_ref())?;
        if !stream.done { return Err(StreamFailure(anyhow::anyhow!("Model response was incomplete; tools were not executed")).into()); }
        if stream.error.is_some() || !matches!(stream.finish_reason.as_deref(), Some("stop" | "tool_calls" | "length")) {
            bail!("Model response was incomplete; tools were not executed");
        }
        let mut message = stream.assistant_message();
        message["usage"] = json!(stream.usage);
        if stream.finish_reason.as_deref() == Some("length") && !stream.tool_calls.is_empty() { bail!("Model response was truncated; tools were not executed"); }
        let mut ids = std::collections::HashSet::new();
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let id = call["id"].as_str().filter(|id| !id.is_empty()).context("Tool call has no ID")?;
            if !ids.insert(id) || call["function"]["name"].as_str().is_none() || call["function"]["arguments"].as_str().is_none() { bail!("Invalid tool calls"); }
        }
        if !matches!(mode,Mode::Chat | Mode::Image) && !stream.images.is_empty() { bail!("Unexpected image generation outside a chat response"); }
        return Ok(Completion { message, tokens: stream.usage.as_ref().and_then(|usage| usage["total_tokens"].as_u64()), account, limited:stream.finish_reason.as_deref() == Some("length"), images:stream.images });
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/agent/provider.rs"]
mod tests;
