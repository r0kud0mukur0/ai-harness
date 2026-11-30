//! Client for the OpenAI-compatible inference gateway on the Mac Studio.

use std::time::Duration;

use anyhow::{Context, anyhow};
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt, stream};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::Config;

#[derive(Clone, Debug, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Assistant turn that called tools (OpenAI `tool_calls` array).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    /// Tool result: which call it answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self { role: role.to_string(), content: content.into(), tool_calls: None, tool_call_id: None }
    }
}

/// One normalised piece of an engine stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Chunk {
    Thinking(String),
    Content(String),
    Usage(Value),
    Finish(String),
    /// Piece of a tool call; `id`/`name` arrive on the first piece, `args` accumulate.
    ToolCall { index: usize, id: Option<String>, name: Option<String>, args: String },
}

#[derive(Clone)]
pub struct Engine {
    http: reqwest::Client,
    base: String,
    key: Option<String>,
    default_model: Option<String>,
    title_model: Option<String>,
    first_model: std::sync::Arc<tokio::sync::OnceCell<String>>,
}

impl Engine {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let key = match &cfg.engine_key_file {
            Some(f) if f.exists() => Some(
                std::fs::read_to_string(f).with_context(|| format!("reading engine key file {}", f.display()))?.trim().to_string(),
            ),
            _ => cfg.engine_api_key.clone(),
        }
        .filter(|k| !k.is_empty());
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            http,
            base: cfg.engine_base_url.clone(),
            key,
            default_model: cfg.default_model.clone(),
            title_model: cfg.title_model.clone(),
            first_model: Default::default(),
        })
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.key {
            Some(k) => rb.bearer_auth(k),
            None => rb,
        }
    }

    /// HARNESS_DEFAULT_MODEL, or the first model the engine lists.
    pub async fn default_model(&self) -> anyhow::Result<String> {
        if let Some(m) = &self.default_model {
            return Ok(m.clone());
        }
        self.first_model
            .get_or_try_init(|| async {
                let v = self.models().await?;
                v["data"][0]["id"].as_str().map(str::to_string).context("the engine lists no models")
            })
            .await
            .cloned()
    }

    /// HARNESS_TITLE_MODEL, or the default model.
    pub async fn title_model(&self) -> anyhow::Result<String> {
        match &self.title_model {
            Some(m) => Ok(m.clone()),
            None => self.default_model().await,
        }
    }

    pub async fn models(&self) -> anyhow::Result<Value> {
        let resp = self.auth(self.http
            .get(format!("{}/models", self.base)))
            .timeout(Duration::from_secs(10))
            .send()
            .await?;
        Ok(check(resp).await?.json().await?)
    }

    /// Streaming chat completion, normalised into [`Chunk`]s.
    pub async fn stream_chat(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: Option<&Value>,
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<Chunk>> + Send + Unpin + use<>> {
        self.stream_chat_with(model, messages, tools, None).await
    }

    /// [`Self::stream_chat`] with sampling parameters from a model preset
    /// (validated keys only, see `workspace::clean_params`).
    pub async fn stream_chat_with(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: Option<&Value>,
        params: Option<&Value>,
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<Chunk>> + Send + Unpin + use<>> {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if let Some(t) = tools.filter(|t| t.as_array().is_some_and(|a| !a.is_empty())) {
            body["tools"] = t.clone();
        }
        if let Some(Value::Object(p)) = params {
            for (k, v) in p {
                if !body.as_object().is_some_and(|b| b.contains_key(k)) {
                    body[k.as_str()] = v.clone();
                }
            }
        }
        let resp = self.auth(self.http
            .post(format!("{}/chat/completions", self.base)))
            .json(&body)
            .send()
            .await?;
        let resp = check(resp).await?;

        let s = resp
            .bytes_stream()
            .eventsource()
            .map(|ev| match ev {
                Ok(ev) => parse_chunk(&ev.data),
                Err(e) => vec![Err(anyhow!("engine stream error: {e}"))],
            })
            .flat_map(stream::iter);
        Ok(Box::pin(s))
    }

    /// Small non-streaming completion (titles and other housekeeping).
    /// Bounded response for structured proposals, including error bodies.
    pub async fn complete_limited(&self, model: &str, messages: &[ChatMessage], max_tokens: u32, max_bytes: usize) -> anyhow::Result<String> {
        let mut resp = self.auth(self.http.post(format!("{}/chat/completions", self.base)))
            .timeout(Duration::from_secs(60))
            .json(&json!({"model":model,"messages":messages,"max_tokens":max_tokens}))
            .send().await?;
        let status = resp.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if chunk.len() > max_bytes.saturating_sub(bytes.len()) { return Err(anyhow!("model response exceeds the proposal limit")); }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() { return Err(anyhow!("model returned HTTP {status}")); }
        let v: Value = serde_json::from_slice(&bytes)?;
        Ok(v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string())
    }

    /// Small non-streaming completion (titles and other housekeeping).
    pub async fn complete(
        &self,
        model: &str,
        messages: &[ChatMessage],
        max_tokens: u32,
    ) -> anyhow::Result<String> {
        let resp = self.auth(self.http
            .post(format!("{}/chat/completions", self.base)))
            .timeout(Duration::from_secs(60))
            .json(&json!({ "model": model, "messages": messages, "max_tokens": max_tokens }))
            .send()
            .await?;
        let v: Value = check(resp).await?.json().await?;
        Ok(v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string())
    }
}

/// Turn a non-2xx response into an error carrying the engine's own message.
async fn check(resp: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let msg = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or(text);
    Err(anyhow!("engine returned {status}: {msg}"))
}

/// Parse one SSE `data:` payload from an OpenAI-style stream.
pub fn parse_chunk(data: &str) -> Vec<anyhow::Result<Chunk>> {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return vec![];
    }
    let v: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => return vec![Err(anyhow!("bad engine chunk: {e}"))],
    };
    let mut out = Vec::new();
    if let Some(choice) = v["choices"].get(0) {
        let delta = &choice["delta"];
        if let Some(t) = delta["reasoning_content"].as_str().filter(|t| !t.is_empty()) {
            out.push(Ok(Chunk::Thinking(t.to_string())));
        }
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            out.push(Ok(Chunk::Content(t.to_string())));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (i, c) in calls.iter().enumerate() {
                out.push(Ok(Chunk::ToolCall {
                    index: c["index"].as_u64().map(|n| n as usize).unwrap_or(i),
                    id: c["id"].as_str().map(str::to_string),
                    name: c["function"]["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string),
                    args: c["function"]["arguments"].as_str().unwrap_or("").to_string(),
                }));
            }
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            out.push(Ok(Chunk::Finish(f.to_string())));
        }
    }
    if v["usage"].is_object() {
        out.push(Ok(Chunk::Usage(v["usage"].clone())));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(v: Vec<anyhow::Result<Chunk>>) -> Vec<Chunk> {
        v.into_iter().map(Result::unwrap).collect()
    }

    #[test]
    fn parses_reasoning_and_content() {
        let c = ok(parse_chunk(r#"{"choices":[{"index":0,"delta":{"reasoning_content":"hmm"},"finish_reason":null}]}"#));
        assert_eq!(c, vec![Chunk::Thinking("hmm".into())]);
        let c = ok(parse_chunk(r#"{"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#));
        assert_eq!(c, vec![Chunk::Content("Hi".into())]);
    }

    #[test]
    fn parses_tool_call_pieces() {
        let c = ok(parse_chunk(r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"web_search","arguments":""}}]},"finish_reason":null}]}"#));
        assert_eq!(c, vec![Chunk::ToolCall { index: 0, id: Some("call_1".into()), name: Some("web_search".into()), args: String::new() }]);
        let c = ok(parse_chunk(r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"q"}}]},"finish_reason":null}]}"#));
        assert_eq!(c, vec![Chunk::ToolCall { index: 0, id: None, name: None, args: "{\"q".into() }]);
    }

    #[test]
    fn parses_finish_usage_and_done() {
        let c = ok(parse_chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#));
        assert_eq!(c, vec![Chunk::Finish("stop".into())]);
        let c = ok(parse_chunk(r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":85}}"#));
        assert!(matches!(&c[0], Chunk::Usage(u) if u["completion_tokens"] == 85));
        assert!(parse_chunk("[DONE]").is_empty());
    }
}
