//! HTTP client for an OpenAI-compatible /v1/chat/completions endpoint (llama.cpp).

use anyhow::{anyhow, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use eventsource_stream::Eventsource;

use crate::streaming::{parse_sse_event, ThinkSplitter};
pub use crate::streaming::{StreamChunk, ToolCallDelta, Usage};

#[derive(Clone, Debug)]
pub struct LlmClient {
    pub base_url: String,
    pub model:    String,
    /// Sampling temperature sent with every chat request. Agentic turns
    /// (tool calls, summaries) want this low — high values make small
    /// local models mis-quote tool output and hallucinate call syntax.
    pub temperature: f32,
    /// Per-response completion cap; `None` = server default.
    pub max_tokens: Option<u32>,
    /// When false, requests carry `chat_template_kwargs: {"enable_thinking":
    /// false}` so servers that template the toggle (llama.cpp, vLLM/Qwen)
    /// suppress `<think>` reasoning. When true (default) nothing extra is
    /// sent — strict providers like OpenAI reject unknown request fields.
    pub thinking: bool,
    api_key:      Option<String>,
    http:         reqwest::Client,
    /// When set, `chat_stream` serves from this recording instead of
    /// opening a socket (guide §14.1). Shared by every clone of the
    /// client, so "served in first-call order" is a property of the
    /// run rather than of one clone.
    replay:       Option<std::sync::Arc<crate::replay::ReplayScript>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model:    String,
    pub messages: Vec<ChatMessage>,
    pub stream:   bool,
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// OpenAI-native tool definitions. Omitted entirely when the caller
    /// uses the text-protocol tool calling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<serde_json::Value>,
    /// Extra kwargs forwarded to the server's chat template. Only populated
    /// to disable thinking; omitted otherwise so strict providers don't
    /// reject the request as carrying an unknown field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_template_kwargs: Option<serde_json::Value>,
    /// `{ "include_usage": true }` — asks for the provider's token counts on
    /// the final chunk. A standard OpenAI field, so strict providers accept
    /// it; servers that predate it ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role:    String,
    pub content: ChatContent,
    /// OpenAI-native `tool_calls` array on assistant messages, forwarded
    /// verbatim so the server's chat template can replay the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<serde_json::Value>,
    /// Set on `tool`-role messages to correlate with the assistant call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// OpenAI / vLLM multimodal content field: either a bare string or an array
/// of typed parts (`{type: "text", ...}` / `{type: "image_url", ...}`).
/// `#[serde(untagged)]` makes it serialize transparently so vision-capable
/// servers accept image attachments and text-only servers see plain strings.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ChatContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageUrl {
    pub url: String,
}

impl ChatContent {
    /// Concatenation of the textual parts — used for token-count heuristics.
    /// Image parts contribute nothing to the count; their cost is opaque to us.
    pub fn text(&self) -> String {
        match self {
            ChatContent::Text(s) => s.clone(),
            ChatContent::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

impl From<String> for ChatContent {
    fn from(s: String) -> Self {
        ChatContent::Text(s)
    }
}

impl From<&str> for ChatContent {
    fn from(s: &str) -> Self {
        ChatContent::Text(s.to_string())
    }
}

impl ChatMessage {
    pub fn text(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: ChatContent::Text(content.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelsList {
    data: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
    /// vLLM exposes the model's context length here.
    #[serde(default)]
    max_model_len: Option<u64>,
    /// llama.cpp exposes `meta.n_ctx_train` instead.
    #[serde(default)]
    meta: Option<serde_json::Value>,
}

impl ModelEntry {
    fn context_window(&self) -> Option<u32> {
        if let Some(n) = self.max_model_len {
            return u32::try_from(n).ok();
        }
        self.meta
            .as_ref()?
            .get("n_ctx_train")?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
    }
}

/// One line of an error body, whitespace collapsed, capped at
/// [`BODY_EXCERPT_CHARS`] characters. Enough for the operator to read the
/// provider's reason and for the classifier to recognise it; never a
/// multi-kilobyte HTML error page in a log line.
const BODY_EXCERPT_CHARS: usize = 400;

fn body_excerpt(body: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for c in body.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c == ' ' && last_space {
            continue;
        }
        last_space = c == ' ';
        out.push(c);
        if out.chars().count() >= BODY_EXCERPT_CHARS {
            out.push('…');
            break;
        }
    }
    out.trim().to_string()
}

impl LlmClient {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model:    model.into(),
            temperature: 0.2,
            max_tokens: None,
            thinking: true,
            api_key:  api_key.filter(|k| !k.is_empty()),
            // No *total* request timeout: a streaming completion legitimately
            // runs for many minutes on a local server. `read_timeout` guards
            // each read instead — a healthy stream resets it on every token,
            // while a hung server still errors out.
            replay:   None,
            http:     reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .read_timeout(std::time::Duration::from_secs(120))
                .build()
                .expect("reqwest client"),
        }
    }

    /// Attach a recorded script. Every later `chat_stream` is served
    /// from it and no HTTP request is made.
    pub fn with_replay(mut self, script: std::sync::Arc<crate::replay::ReplayScript>) -> Self {
        self.replay = Some(script);
        self
    }

    /// The attached script, if any. `Some` means every completion comes
    /// from the recording and no HTTP request will be made — which is what
    /// a caller has to know before it reports a connection to the user.
    pub fn replay(&self) -> Option<&std::sync::Arc<crate::replay::ReplayScript>> {
        self.replay.as_ref()
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(k) => req.bearer_auth(k),
            None    => req,
        }
    }

    /// GET /health — checks the server is reachable. Best-effort; some llama.cpp
    /// builds don't expose /health, in which case we fall back to GET /v1/models.
    pub async fn health(&self) -> Result<()> {
        let url = format!("{}/health", self.base_url.trim_end_matches('/'));
        // Treat any non-error transport response as reachable. For providers
        // that don't expose /health (or return 404), fall back to /v1/models
        // which also validates the API key when one is present.
        if let Ok(resp) = self.auth(self.http.get(url)).send().await {
            if resp.status().is_success() {
                return Ok(());
            }
        }
        let _ = self.list_models().await?;
        Ok(())
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        Ok(self.fetch_models().await?.into_iter().map(|m| m.id).collect())
    }

    async fn fetch_models(&self) -> Result<Vec<ModelEntry>> {
        let url = format!("{}/v1/models", self.base_url.trim_end_matches('/'));
        let resp = self
            .auth(self.http.get(url))
            .send()
            .await?
            .error_for_status()?;
        let list: ModelsList = resp.json().await?;
        Ok(list.data)
    }

    /// GET /props — llama.cpp-only endpoint reporting the context size the
    /// server was actually launched with (`-c` / `--ctx-size`), as
    /// `default_generation_settings.n_ctx`. This is the per-slot serving
    /// window, unlike `n_ctx_train` from `/v1/models`, which is the model's
    /// training window and can be far larger than what the server allocated.
    /// Non-llama.cpp providers 404 here → `None`.
    async fn props_n_ctx(&self) -> Option<u32> {
        let url = format!("{}/props", self.base_url.trim_end_matches('/'));
        let resp = self.auth(self.http.get(url)).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: serde_json::Value = resp.json().await.ok()?;
        v.get("default_generation_settings")?
            .get("n_ctx")?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0)
    }

    /// Best-effort context-window detection. Tries llama.cpp's `/props` first
    /// so the window matches the server's own `--ctx-size` setting, then
    /// falls back to `/v1/models` (vLLM `max_model_len`, llama.cpp
    /// `n_ctx_train`), preferring the entry matching `self.model`. `None`
    /// when no endpoint reports a length.
    pub async fn detect_context_window(&self) -> Option<u32> {
        if let Some(n) = self.props_n_ctx().await {
            return Some(n);
        }
        let entries = self.fetch_models().await.ok()?;
        entries
            .iter()
            .find(|e| e.id == self.model)
            .or_else(|| entries.first())
            .and_then(ModelEntry::context_window)
    }

    /// One-shot, non-streaming chat: aggregates every streamed delta into a
    /// single trimmed string. Used by the sub-agent summarizer where the
    /// caller doesn't need the live deltas surfaced to the UI.
    pub async fn chat_once(&self, messages: Vec<ChatMessage>) -> Result<String> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let this = self.clone();
        let handle = tokio::spawn(async move {
            this.chat_stream(messages, None, tx, None).await
        });
        let mut out = String::new();
        while let Some(chunk) = rx.recv().await {
            out.push_str(&chunk.delta_content);
        }
        match handle.await {
            Ok(Ok(())) => Ok(out.trim().to_string()),
            Ok(Err(e)) => Err(e),
            Err(e)     => Err(anyhow!("join: {e}")),
        }
    }

    /// Open a streaming chat completion. Each parsed `StreamChunk` is forwarded
    /// to `tx`. The task returns once the upstream stream closes, errors, or
    /// `cancel` fires (used by `InterruptTurn` to stop generation mid-flight).
    /// `tools` is an optional OpenAI-native tool definition array; pass
    /// `None` for plain chat / text-protocol tool calling.
    pub async fn chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Option<serde_json::Value>,
        tx: mpsc::UnboundedSender<StreamChunk>,
        cancel: Option<CancellationToken>,
    ) -> Result<()> {
        if let Some(script) = &self.replay {
            return serve_replay(script, tx, cancel).await;
        }
        let url = format!("{}/v1/chat/completions", self.base_url.trim_end_matches('/'));
        let mut body = ChatRequest {
            model: self.model.clone(),
            messages,
            stream: true,
            temperature: Some(self.temperature),
            max_tokens: self.max_tokens,
            tools,
            chat_template_kwargs: (!self.thinking)
                .then(|| serde_json::json!({ "enable_thinking": false })),
            stream_options: Some(serde_json::json!({ "include_usage": true })),
        };

        let resp = loop {
            // POST itself is racy against cancellation: if Esc fires before the
            // server starts streaming, bail without consuming the body.
            let send_fut = self.auth(self.http.post(&url).json(&body)).send();
            let resp = match &cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Ok(()),
                    r = send_fut => r?,
                },
                None => send_fut.await?,
            };
            // A `Retry-After` on a 429/503 is the server saying when to come
            // back; it rides the error as context so `retry::retry_after` can
            // read it without the header leaving this function.
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            // An error status keeps the `reqwest` error (its status code is
            // what `retry::classify` keys on) and carries an excerpt of the
            // body as context. The body is the only place a provider says
            // *why* a 400 happened — and "the prompt did not fit the context"
            // is the one 400 the loop can recover from, by compacting.
            match resp.error_for_status_ref() {
                Ok(_) => break resp,
                Err(e) => {
                    let code = e.status().map(|s| s.as_u16()).unwrap_or(0);
                    let body_text = resp.text().await.unwrap_or_default();
                    // Thinking off, refused because the server's template
                    // defaults to a reasoning effort: ask once more with the
                    // effort off too. Not sent up front — a template that
                    // knows no `off` effort may refuse the field itself.
                    if let Some(kwargs) = effort_off_kwargs(&body.chat_template_kwargs, &body_text) {
                        body.chat_template_kwargs = Some(kwargs);
                        continue;
                    }
                    // Images refused by a server that cannot take any: ask
                    // once more without them, so the model can say so. The
                    // retry has no image left, so it cannot come back here.
                    if strip_refused_images(&mut body.messages, &body_text) {
                        tracing::warn!(code, "the model server refused image input — resending without the images");
                        continue;
                    }
                    let excerpt = body_excerpt(&body_text);
                    let mut err = anyhow::Error::from(e);
                    err = if excerpt.is_empty() {
                        err.context(format!("HTTP {code}"))
                    } else {
                        err.context(format!("HTTP {code}: {excerpt}"))
                    };
                    if let Some(secs) = retry_after {
                        err = err.context(format!("retry-after={secs}"));
                    }
                    return Err(err);
                }
            }
        };

        let mut splitter = ThinkSplitter::new();
        let mut events = resp.bytes_stream().eventsource();

        loop {
            let next = match &cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Ok(()),
                    item = events.next() => item,
                },
                None => events.next().await,
            };
            let Some(item) = next else { break };
            let ev = match item {
                Ok(e) => e,
                Err(e) => return Err(anyhow!("sse decode: {e}")),
            };
            if ev.data == "[DONE]" {
                break;
            }
            if let Some(chunk) = parse_sse_event(&ev.data, &mut splitter) {
                if tx.send(chunk).is_err() {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// The template kwargs to retry a thinking-off request with, when the
/// server refused it for a reasoning effort that contradicts
/// `enable_thinking=false`. Qwen templates served with
/// `reasoning_effort=high` as a default raise "Conflicting thinking
/// settings: enable_thinking=false with reasoning_effort=high" — on every
/// completion check and every thinking-off step. `None` when the request
/// had thinking on, already carried an effort, or failed for another
/// reason.
fn effort_off_kwargs(sent: &Option<serde_json::Value>, error_body: &str) -> Option<serde_json::Value> {
    let sent = sent.as_ref()?;
    if sent.get("enable_thinking") != Some(&serde_json::Value::Bool(false))
        || sent.get("reasoning_effort").is_some()
        || !(error_body.contains("enable_thinking") && error_body.contains("reasoning_effort"))
    {
        return None;
    }
    let mut kwargs = sent.clone();
    kwargs["reasoning_effort"] = serde_json::Value::String("off".into());
    Some(kwargs)
}

/// Whether an error body is a server saying it cannot take image input.
/// llama.cpp without a vision projector answers HTTP 500 "image input is
/// not supported - hint: if this is unexpected, you may need to provide the
/// mmproj" (ticket 0f5bc7048b33); other servers word a 400 their own way.
fn refuses_images(error_body: &str) -> bool {
    let lower = error_body.to_ascii_lowercase();
    (lower.contains("image") || lower.contains("multimodal") || lower.contains("vision"))
        && (lower.contains("not supported")
            || lower.contains("not support")
            || lower.contains("unsupported")
            || lower.contains("not a multimodal"))
}

/// Replace every image in `messages` with a note saying it was not sent,
/// when `error_body` is the server refusing image input. Returns whether
/// anything changed — `false` for any other failure and for a request that
/// had no image, so the caller retries at most once.
///
/// Without this the refusal repeats on every request of the session: the
/// image stays in the history, so in session 140 each turn failed five
/// retries deep with a bare "HTTP 500" and the user never learned why. With
/// it the model answers, and the note tells it what to say about the image.
fn strip_refused_images(messages: &mut [ChatMessage], error_body: &str) -> bool {
    if !refuses_images(error_body) {
        return false;
    }
    let said = serde_json::from_str::<serde_json::Value>(error_body)
        .ok()
        .and_then(|v| v.pointer("/error/message").and_then(|m| m.as_str()).map(str::to_string))
        .unwrap_or_else(|| body_excerpt(error_body));
    let note = format!(
        "[An image was attached here, but the model server does not accept images, so it \
         was not sent (the server said: \"{}\"). Tell the user you cannot see it and that \
         a vision-capable model is needed.]",
        said.trim()
    );
    let mut changed = false;
    for m in messages.iter_mut() {
        let ChatContent::Parts(parts) = &mut m.content else { continue };
        if !parts.iter().any(|p| matches!(p, ContentPart::ImageUrl { .. })) {
            continue;
        }
        changed = true;
        // A text-only server is sent a plain string, as it would be for a
        // message that never had an image.
        let text = parts
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => text.as_str(),
                ContentPart::ImageUrl { .. } => note.as_str(),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        m.content = ChatContent::Text(text);
    }
    changed
}

/// Serve one scripted call (guide §14.1). Deliberately mirrors the HTTP
/// path's contract exactly: chunks go to `tx`, cancellation returns `Ok(())`
/// without an error, and a failure comes back as an `anyhow::Error` the
/// retry classifier reads the same way it reads a real one.
async fn serve_replay(
    script: &std::sync::Arc<crate::replay::ReplayScript>,
    tx: mpsc::UnboundedSender<StreamChunk>,
    cancel: Option<CancellationToken>,
) -> Result<()> {
    use crate::replay::ReplayCall;

    let Some(call) = script.next_call() else {
        // A run that asks for more calls than were recorded has diverged
        // from the recording. Answering with silence would let the scenario
        // pass while testing something else.
        return Err(anyhow!(
            "replay: the script is exhausted — this run made more requests \
             than the recording holds"
        ));
    };
    match call {
        ReplayCall::Error { message } => Err(anyhow!(message)),
        ReplayCall::Empty => Ok(()),
        ReplayCall::Hang { hold } => {
            match &cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => Ok(()),
                    _ = tokio::time::sleep(hold) => Ok(()),
                },
                None => {
                    tokio::time::sleep(hold).await;
                    Ok(())
                }
            }
        }
        call @ ReplayCall::Message { .. } => {
            for chunk in crate::replay::chunks_for(&call) {
                if let Some(tok) = &cancel {
                    if tok.is_cancelled() {
                        return Ok(());
                    }
                }
                if tx.send(chunk).is_err() {
                    break;
                }
            }
            Ok(())
        }
    }
}
