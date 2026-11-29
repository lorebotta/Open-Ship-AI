use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{net::IpAddr, time::Duration};

const MAX_INPUT_BYTES: usize = 96_000;
const MAX_OUTPUT_BYTES: usize = 196_608;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
    Ollama,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: Kind,
    pub model: String,
    pub api_key_env: Option<String>,
    pub endpoint: Option<String>,
    pub reserve_microdollars: i64,
}

#[derive(Clone)]
pub struct Provider {
    config: ProviderConfig,
    client: Client,
    url: Url,
    key: Option<String>,
}

impl Provider {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        ensure!(
            (0..=10_000_000).contains(&config.reserve_microdollars)
                && (config.kind == Kind::Ollama || config.reserve_microdollars > 0),
            "configure a positive reserve for hosted model calls"
        );
        ensure!(
            !config.model.is_empty()
                && config.model.len() <= 160
                && config
                    .model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._:-".contains(&b)),
            "invalid provider model"
        );
        let default = match config.kind {
            Kind::OpenAi => "https://api.openai.com/v1/responses",
            Kind::Anthropic => "https://api.anthropic.com/v1/messages",
            Kind::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Kind::OpenRouter => "https://openrouter.ai/api/v1/chat/completions",
            Kind::Ollama => "http://127.0.0.1:11434/api/chat",
        };
        let mut url = Url::parse(config.endpoint.as_deref().unwrap_or(default))?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            (url.scheme() == "https"
                || config.kind == Kind::Ollama && url.scheme() == "http" && loopback)
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid model endpoint"
        );
        if config.kind == Kind::Gemini {
            ensure!(
                !config.model.contains('/'),
                "Gemini model must be a short model ID"
            );
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid Gemini endpoint"))?
                .pop_if_empty()
                .push("models")
                .push(&format!("{}:generateContent", config.model));
        }
        let key = config
            .api_key_env
            .as_ref()
            .map(|name| {
                std::env::var(name)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
                    .with_context(|| format!("missing provider key in {name}"))
            })
            .transpose()?;
        ensure!(
            key.is_some() || config.kind == Kind::Ollama,
            "hosted provider needs api_key_env"
        );
        let client = Client::builder()
            .timeout(Duration::from_secs(50))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            config,
            client,
            url,
            key,
        })
    }

    pub fn distinct_from(&self, other: &Self) -> bool {
        self.config.kind != other.config.kind || self.config.model != other.config.model
    }

    pub fn reserve(&self) -> i64 {
        self.config.reserve_microdollars
    }

    fn request(&self, instructions: &str, input: &str, tokens: u32) -> RequestBuilder {
        let model = &self.config.model;
        let request = self.client.post(self.url.clone());
        match self.config.kind {
            Kind::OpenAi => request.bearer_auth(self.key.as_deref().unwrap_or_default()).json(&json!({
                "model": model, "instructions": instructions, "input": input, "store": false,
                "max_output_tokens": tokens, "text": {"format": {"type": "json_object"}}
            })),
            Kind::Anthropic => request.header("x-api-key", self.key.as_deref().unwrap_or_default())
                .header("anthropic-version", "2023-06-01").json(&json!({
                    "model": model, "system": instructions, "max_tokens": tokens,
                    "messages": [{"role": "user", "content": input}]
                })),
            Kind::Gemini => request.header("x-goog-api-key", self.key.as_deref().unwrap_or_default())
                .json(&json!({
                    "systemInstruction": {"parts": [{"text": instructions}]},
                    "contents": [{"role": "user", "parts": [{"text": input}]}],
                    "generationConfig": {"maxOutputTokens": tokens, "responseMimeType": "application/json"}
                })),
            Kind::OpenRouter => request.bearer_auth(self.key.as_deref().unwrap_or_default()).json(&json!({
                "model": model, "max_tokens": tokens, "response_format": {"type": "json_object"},
                "messages": [{"role": "system", "content": instructions}, {"role": "user", "content": input}]
            })),
            Kind::Ollama => {
                let request = if let Some(key) = &self.key { request.bearer_auth(key) } else { request };
                request.json(&json!({
                    "model": model, "format": "json", "stream": false, "options": {"num_predict": tokens},
                    "messages": [{"role": "system", "content": instructions}, {"role": "user", "content": input}]
                }))
            }
        }
    }

    fn response_text(&self, reply: &Value) -> Result<String> {
        let text_at = |pointer: &str| {
            reply
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let joined = |parts: Option<&Vec<Value>>, key: &str, kind: &str| -> Option<String> {
            let text: String = parts?
                .iter()
                .filter(|value| kind.is_empty() || value["type"].as_str() == Some(kind))
                .filter_map(|value| value[key].as_str())
                .collect();
            (!text.is_empty()).then_some(text)
        };
        let text = match self.config.kind {
            Kind::OpenAi if reply["status"] == "completed" => {
                let items = reply["output"]
                    .as_array()
                    .context("missing Responses output")?;
                items
                    .iter()
                    .filter(|value| value["type"] == "message")
                    .find_map(|value| joined(value["content"].as_array(), "text", "output_text"))
            }
            Kind::Anthropic if reply["stop_reason"] == "end_turn" => {
                joined(reply["content"].as_array(), "text", "text")
            }
            Kind::Gemini
                if reply
                    .pointer("/candidates/0/finishReason")
                    .and_then(Value::as_str)
                    == Some("STOP") =>
            {
                joined(
                    reply
                        .pointer("/candidates/0/content/parts")
                        .and_then(Value::as_array),
                    "text",
                    "",
                )
            }
            Kind::OpenRouter
                if reply
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    == Some("stop") =>
            {
                text_at("/choices/0/message/content")
            }
            Kind::Ollama if reply["done"] == true && reply["done_reason"] == "stop" => {
                text_at("/message/content")
            }
            _ => None,
        };
        text.context("provider did not return a complete answer")
    }

    pub async fn json<T: DeserializeOwned>(
        &self,
        instructions: &str,
        payload: Value,
        tokens: u32,
    ) -> Result<T> {
        let input = serde_json::to_string(&payload)?;
        ensure!(
            input.len() <= MAX_INPUT_BYTES && (1..=8_192).contains(&tokens),
            "model request exceeds bounds"
        );
        let response = self
            .request(instructions, &input, tokens)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("provider request failed"))?;
        let reply = bounded_json(response, MAX_OUTPUT_BYTES, "provider").await?;
        let text = self.response_text(&reply)?;
        serde_json::from_str(&text)
            .map_err(|_| anyhow::anyhow!("model output failed typed JSON validation"))
    }
}

pub(crate) async fn bounded_json<T: DeserializeOwned>(
    response: reqwest::Response,
    maximum: usize,
    source: &str,
) -> Result<T> {
    serde_json::from_slice(&bounded_body(response, maximum, source).await?)
        .map_err(|_| anyhow::anyhow!("{source} returned invalid JSON"))
}

pub(crate) async fn bounded_body(
    mut response: reqwest::Response,
    maximum: usize,
    source: &str,
) -> Result<Vec<u8>> {
    let status = response.status();
    if !status.is_success() {
        bail!("{source} returned HTTP {}", status.as_u16());
    }
    if response
        .content_length()
        .is_some_and(|size| size > maximum as u64)
    {
        bail!("{source} response exceeds bounds");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("{source} response interrupted"))?
    {
        ensure!(
            body.len() + chunk.len() <= maximum,
            "{source} response exceeds bounds"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
