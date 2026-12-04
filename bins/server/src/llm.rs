//! Lightweight multi-provider LLM client for WhaleTape confluence alerts & in-app AI Q&A.
//!
//! Configured strictly from environment variables (never logged or returned to browsers):
//! - `TRADOOR_LLM_API_KEY`  — API key (optional when `TRADOOR_LLM_PROVIDER=ollama`)
//! - `TRADOOR_LLM_PROVIDER` — `auto` (default) | `anthropic` | `openai` | `openrouter` | `gemini` | `ollama`
//! - `TRADOOR_LLM_MODEL`    — optional model override (provider-appropriate fast default otherwise)
//! - `TRADOOR_LLM_BASE_URL` — optional custom base URL (OpenAI-compatible proxies, Ollama, vLLM, etc.)

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dns::Doh;

const LLM_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-20250514";
const DEFAULT_OPENAI_MODEL: &str = "gpt-4.1-mini";
const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-sonnet-4";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_OLLAMA_MODEL: &str = "llama3.1:8b";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    Anthropic,
    OpenAi,
    OpenRouter,
    Gemini,
    Ollama,
}

impl LlmProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Gemini => "gemini",
            Self::Ollama => "ollama",
        }
    }

    fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => DEFAULT_ANTHROPIC_MODEL,
            Self::OpenAi => DEFAULT_OPENAI_MODEL,
            Self::OpenRouter => DEFAULT_OPENROUTER_MODEL,
            Self::Gemini => DEFAULT_GEMINI_MODEL,
            Self::Ollama => DEFAULT_OLLAMA_MODEL,
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Self::Ollama => "http://127.0.0.1:11434/v1",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub struct LlmConfig {
    pub provider: LlmProvider,
    pub api_key: String,
    pub model: String,
    pub base_url: String,
}

impl LlmConfig {
    /// Resolve provider, base URL, and default model from CLI/env inputs.
    /// Returns `None` when no API key is configured (except for local `ollama`).
    pub fn resolve(provider_raw: &str, api_key_raw: &str, model_raw: &str, base_url_raw: &str) -> Option<Self> {
        let p_in = provider_raw.trim().to_ascii_lowercase();
        let api_key = api_key_raw.trim().to_string();
        let custom_base = base_url_raw.trim().trim_end_matches('/').to_string();

        let provider = match p_in.as_str() {
            "anthropic" | "claude" => LlmProvider::Anthropic,
            "openai" | "gpt" | "openai-compatible" | "deepseek" | "groq" => LlmProvider::OpenAi,
            "openrouter" => LlmProvider::OpenRouter,
            "gemini" | "google" => LlmProvider::Gemini,
            "ollama" | "local" => LlmProvider::Ollama,
            "" | "auto" => {
                if api_key.is_empty() {
                    return None;
                }
                if api_key.starts_with("sk-ant-") {
                    LlmProvider::Anthropic
                } else if api_key.starts_with("AIza") {
                    LlmProvider::Gemini
                } else if api_key.starts_with("sk-or-") {
                    LlmProvider::OpenRouter
                } else {
                    LlmProvider::OpenAi
                }
            }
            _ => {
                if api_key.is_empty() {
                    return None;
                }
                LlmProvider::OpenAi
            }
        };

        if api_key.is_empty() && provider != LlmProvider::Ollama {
            return None;
        }

        let model = {
            let m = model_raw.trim();
            if m.is_empty() {
                provider.default_model().to_string()
            } else {
                m.to_string()
            }
        };
        let base_url = if custom_base.is_empty() {
            provider.default_base_url().to_string()
        } else {
            custom_base
        };

        Some(Self { provider, api_key, model, base_url })
    }
}

pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
}

impl LlmClient {
    pub fn start(config: LlmConfig, doh: &Arc<Doh>) -> anyhow::Result<Arc<Self>> {
        let mut builder = reqwest::Client::builder().timeout(LLM_TIMEOUT);
        // Only attach DoH for external HTTPS providers; local Ollama/loopback resolves directly.
        if !config.base_url.starts_with("http://127.0.0.1") && !config.base_url.starts_with("http://localhost") {
            builder = builder.dns_resolver(doh.resolver());
        }
        let http = builder.build()?;
        tracing::info!(provider = config.provider.as_str(), model = %config.model, "llm client configured");
        Ok(Arc::new(Self { http, config }))
    }

    pub fn provider(&self) -> LlmProvider {
        self.config.provider
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    /// Run a grounded chat completion with a system prompt and sanitized turns.
    pub async fn complete(&self, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
        let max_tokens = max_tokens.clamp(64, 1500);
        let res = match self.config.provider {
            LlmProvider::Anthropic => self.call_anthropic(system, turns, max_tokens).await,
            LlmProvider::OpenAi | LlmProvider::OpenRouter | LlmProvider::Ollama => {
                self.call_openai_compat(system, turns, max_tokens).await
            }
            LlmProvider::Gemini => self.call_gemini(system, turns, max_tokens).await,
        };
        res.map_err(|e| anyhow::anyhow!("{}", strip_secret(&e.to_string(), &self.config.api_key)))
    }

    async fn call_anthropic(&self, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
        let url = format!("{}/v1/messages", self.config.base_url);
        let body = build_anthropic_body(&self.config.model, system, turns, max_tokens);
        let resp = self
            .http
            .post(&url)
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await?;
        let status = resp.status();
        let val: Value = serde_json::from_slice(&resp.bytes().await?)?;
        if !status.is_success() {
            let msg = val["error"]["message"].as_str().unwrap_or("Anthropic request failed");
            anyhow::bail!("anthropic {status}: {msg}");
        }
        extract_anthropic_text(&val).ok_or_else(|| anyhow::anyhow!("anthropic returned empty text"))
    }

    async fn call_openai_compat(&self, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
        let url = format!("{}/chat/completions", self.config.base_url);
        let body = build_openai_body(&self.config.model, system, turns, max_tokens);
        let mut req = self.http.post(&url).header("content-type", "application/json");
        if !self.config.api_key.is_empty() {
            req = req.bearer_auth(&self.config.api_key);
        }
        if self.config.provider == LlmProvider::OpenRouter {
            req = req.header("X-Title", "WhaleTape");
        }
        let resp = req.body(body.to_string()).send().await?;
        let status = resp.status();
        let val: Value = serde_json::from_slice(&resp.bytes().await?)?;
        if !status.is_success() {
            let msg = val["error"]["message"].as_str().unwrap_or("LLM request failed");
            anyhow::bail!("{} {status}: {msg}", self.config.provider.as_str());
        }
        extract_openai_text(&val).ok_or_else(|| anyhow::anyhow!("LLM returned empty text"))
    }

    async fn call_gemini(&self, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
        let url = format!("{}/models/{}:generateContent", self.config.base_url, self.config.model);
        let body = build_gemini_body(system, turns, max_tokens);
        // Send Gemini API key via header so it never appears in a URL or error trace.
        let resp = self
            .http
            .post(&url)
            .header("x-goog-api-key", &self.config.api_key)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await?;
        let status = resp.status();
        let val: Value = serde_json::from_slice(&resp.bytes().await?)?;
        if !status.is_success() {
            let msg = val["error"]["message"].as_str().unwrap_or("Gemini request failed");
            anyhow::bail!("gemini {status}: {msg}");
        }
        extract_gemini_text(&val).ok_or_else(|| anyhow::anyhow!("gemini returned empty text"))
    }
}

pub fn build_anthropic_body(model: &str, system: &str, turns: &[ChatTurn], max_tokens: u32) -> Value {
    let msgs: Vec<Value> = turns
        .iter()
        .map(|t| {
            let role = if t.role == "assistant" { "assistant" } else { "user" };
            json!({ "role": role, "content": t.content })
        })
        .collect();
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "temperature": 0.2,
        "system": system,
        "messages": msgs,
    })
}

pub fn build_openai_body(model: &str, system: &str, turns: &[ChatTurn], max_tokens: u32) -> Value {
    let mut msgs = Vec::with_capacity(turns.len() + 1);
    msgs.push(json!({ "role": "system", "content": system }));
    for t in turns {
        let role = if t.role == "assistant" { "assistant" } else { "user" };
        msgs.push(json!({ "role": role, "content": t.content }));
    }
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "temperature": 0.2,
        "messages": msgs,
    })
}

pub fn build_gemini_body(system: &str, turns: &[ChatTurn], max_tokens: u32) -> Value {
    let contents: Vec<Value> = turns
        .iter()
        .map(|t| {
            let role = if t.role == "assistant" { "model" } else { "user" };
            json!({ "role": role, "parts": [{ "text": t.content }] })
        })
        .collect();
    json!({
        "systemInstruction": { "parts": [{ "text": system }] },
        "contents": contents,
        "generationConfig": {
            "maxOutputTokens": max_tokens,
            "temperature": 0.2,
        }
    })
}

pub fn extract_anthropic_text(v: &Value) -> Option<String> {
    let parts: Vec<&str> = v["content"]
        .as_array()?
        .iter()
        .filter(|b| b["type"].as_str() == Some("text"))
        .filter_map(|b| b["text"].as_str())
        .collect();
    let joined = parts.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

pub fn extract_openai_text(v: &Value) -> Option<String> {
    let text = v["choices"].get(0)?["message"]["content"].as_str()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

pub fn extract_gemini_text(v: &Value) -> Option<String> {
    let parts: Vec<&str> = v["candidates"]
        .get(0)?["content"]["parts"]
        .as_array()?
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect();
    let joined = parts.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

pub fn strip_secret(msg: &str, secret: &str) -> String {
    if secret.is_empty() {
        msg.to_string()
    } else {
        msg.replace(secret, "[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_providers_from_keys_and_explicit_overrides() {
        assert!(LlmConfig::resolve("", "", "", "").is_none());

        let ant = LlmConfig::resolve("auto", "sk-ant-api03-test", "", "").unwrap();
        assert_eq!(ant.provider, LlmProvider::Anthropic);
        assert_eq!(ant.model, DEFAULT_ANTHROPIC_MODEL);

        let gem = LlmConfig::resolve("", "AIzaSyTestKey123", "", "").unwrap();
        assert_eq!(gem.provider, LlmProvider::Gemini);
        assert_eq!(gem.model, DEFAULT_GEMINI_MODEL);

        let or = LlmConfig::resolve("", "sk-or-v1-test", "google/gemini-2.5-pro", "").unwrap();
        assert_eq!(or.provider, LlmProvider::OpenRouter);
        assert_eq!(or.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(or.model, "google/gemini-2.5-pro");

        let oai = LlmConfig::resolve("", "sk-proj-test", "", "https://my-proxy.example/v1/").unwrap();
        assert_eq!(oai.provider, LlmProvider::OpenAi);
        assert_eq!(oai.base_url, "https://my-proxy.example/v1");

        // Local Ollama works with empty key.
        let ol = LlmConfig::resolve("ollama", "", "qwen2.5:14b", "").unwrap();
        assert_eq!(ol.provider, LlmProvider::Ollama);
        assert_eq!(ol.model, "qwen2.5:14b");
    }

    #[test]
    fn builds_and_parses_all_three_provider_formats_and_redacts_secrets() {
        let turns = vec![
            ChatTurn { role: "user".into(), content: "Check BTC".into() },
            ChatTurn { role: "assistant".into(), content: "Bullish".into() },
        ];
        assert_eq!(build_openai_body("gpt-4.1-mini", "sys", &turns, 300)["messages"].as_array().unwrap().len(), 3);
        assert_eq!(build_anthropic_body("claude-sonnet-4-20250514", "sys", &turns, 300)["messages"].as_array().unwrap().len(), 2);
        assert_eq!(build_gemini_body("sys", &turns, 300)["contents"][1]["role"], "model");

        assert_eq!(
            extract_anthropic_text(&json!({ "content": [{ "type": "text", "text": "  Hold above 50k  " }] })).as_deref(),
            Some("Hold above 50k")
        );
        assert_eq!(
            extract_openai_text(&json!({ "choices": [{ "message": { "content": "Short squeeze risk" } }] })).as_deref(),
            Some("Short squeeze risk")
        );
        assert_eq!(
            extract_gemini_text(&json!({ "candidates": [{ "content": { "parts": [{ "text": "Bid heavy" }] } }] })).as_deref(),
            Some("Bid heavy")
        );
        assert_eq!(strip_secret("failed with key sk-ant-xyz123 in header", "sk-ant-xyz123"), "failed with key [REDACTED] in header");
    }
}
