//! Multi-provider LLM router for WhaleTape confluence alerts & in-app AI Q&A.
//!
//! Multiple providers can be configured side-by-side via environment variables
//! (keys are never logged or returned to browsers):
//! - **Claude (Anthropic):** `TRADOOR_ANTHROPIC_API_KEY` (or `ANTHROPIC_API_KEY`), `TRADOOR_ANTHROPIC_MODEL`
//! - **OpenAI:**             `TRADOOR_OPENAI_API_KEY` (or `OPENAI_API_KEY`), `TRADOOR_OPENAI_MODEL`, `TRADOOR_OPENAI_BASE_URL`
//! - **OpenRouter:**         `TRADOOR_OPENROUTER_API_KEY` (or `OPENROUTER_API_KEY`), `TRADOOR_OPENROUTER_MODEL`
//! - **Venice AI:**          `TRADOOR_VENICE_API_KEY` (or `VENICE_API_KEY`), `TRADOOR_VENICE_MODEL`
//! - **Gemini (Google):**    `TRADOOR_GEMINI_API_KEY` (or `GEMINI_API_KEY`), `TRADOOR_GEMINI_MODEL`
//! - **Ollama (Local):**     `TRADOOR_OLLAMA_BASE_URL` (or `TRADOOR_LLM_PROVIDER=ollama`), `TRADOOR_OLLAMA_MODEL`
//! - **Legacy single-key:**  `TRADOOR_LLM_API_KEY`, `TRADOOR_LLM_MODEL`, `TRADOOR_LLM_BASE_URL`
//! - **Default selector:**   `TRADOOR_LLM_PROVIDER` (`auto` | `anthropic` | `openai` | `openrouter` | `venice` | `gemini` | `ollama`)

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dns::Doh;

const LLM_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-6.2-sol";
pub const DEFAULT_OPENAI_REASONING_EFFORT: &str = "medium";
pub const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-sonnet-4";
pub const DEFAULT_VENICE_MODEL: &str = "deepseek-v4-1-flash-1017-uncensored";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-flash";
pub const DEFAULT_OLLAMA_MODEL: &str = "llama3.1:8b";

/// Priority order used by `TRADOOR_LLM_PROVIDER=auto` and automatic alert failover.
const PROVIDER_ORDER: [LlmProvider; 6] = [
    LlmProvider::Anthropic,
    LlmProvider::OpenAi,
    LlmProvider::OpenRouter,
    LlmProvider::Venice,
    LlmProvider::Gemini,
    LlmProvider::Ollama,
];

/// Primary providers always shown in the UI status list so the user can see which keys are active.
const PRIMARY_UI_PROVIDERS: [LlmProvider; 4] = [
    LlmProvider::Anthropic,
    LlmProvider::OpenAi,
    LlmProvider::OpenRouter,
    LlmProvider::Venice,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    Anthropic,
    OpenAi,
    OpenRouter,
    Venice,
    Gemini,
    Ollama,
}

impl LlmProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Venice => "venice",
            Self::Gemini => "gemini",
            Self::Ollama => "ollama",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Claude",
            Self::OpenAi => "OpenAI",
            Self::OpenRouter => "OpenRouter",
            Self::Venice => "Venice AI",
            Self::Gemini => "Gemini",
            Self::Ollama => "Ollama",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Some(Self::Anthropic),
            "openai" | "gpt" | "openai-compatible" => Some(Self::OpenAi),
            "openrouter" | "or" => Some(Self::OpenRouter),
            "venice" | "venice-ai" | "veniceai" => Some(Self::Venice),
            "gemini" | "google" => Some(Self::Gemini),
            "ollama" | "local" => Some(Self::Ollama),
            _ => None,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => DEFAULT_ANTHROPIC_MODEL,
            Self::OpenAi => DEFAULT_OPENAI_MODEL,
            Self::OpenRouter => DEFAULT_OPENROUTER_MODEL,
            Self::Venice => DEFAULT_VENICE_MODEL,
            Self::Gemini => DEFAULT_GEMINI_MODEL,
            Self::Ollama => DEFAULT_OLLAMA_MODEL,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Venice => "https://api.venice.ai/api/v1",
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
    /// Optional OpenAI reasoning effort (`low` | `medium` | `high`) for GPT-5/GPT-6/o-series models.
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub id: &'static str,
    pub label: &'static str,
    pub model: String,
    pub configured: bool,
}

/// All env/CLI inputs used to build the multi-provider router.
#[derive(Clone, Debug, Default)]
pub struct LlmEnvInputs {
    pub default_provider: String,
    pub legacy_api_key: String,
    pub legacy_model: String,
    pub legacy_base_url: String,
    pub anthropic_key: String,
    pub anthropic_model: String,
    pub openai_key: String,
    pub openai_model: String,
    pub openai_base_url: String,
    pub openai_reasoning_effort: String,
    pub openrouter_key: String,
    pub openrouter_model: String,
    pub venice_key: String,
    pub venice_model: String,
    pub gemini_key: String,
    pub gemini_model: String,
    pub ollama_base_url: String,
    pub ollama_model: String,
}

fn non_empty<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    let p = primary.trim();
    if !p.is_empty() {
        p
    } else {
        fallback.trim()
    }
}

fn infer_provider_from_key(key: &str) -> LlmProvider {
    if key.starts_with("sk-ant-") {
        LlmProvider::Anthropic
    } else if key.starts_with("AIza") {
        LlmProvider::Gemini
    } else if key.starts_with("sk-or-") {
        LlmProvider::OpenRouter
    } else if key.starts_with("VENICE-INFERENCE-KEY-") {
        LlmProvider::Venice
    } else {
        LlmProvider::OpenAi
    }
}

/// Whether an OpenAI model uses the reasoning-model Chat Completions contract
/// (`max_completion_tokens`, `reasoning_effort`, no custom `temperature`).
pub fn is_openai_reasoning_model(provider: LlmProvider, model: &str) -> bool {
    if provider != LlmProvider::OpenAi {
        return false;
    }
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("gpt-5") || m.starts_with("gpt-6") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4")
}

fn resolve_reasoning_effort(provider: LlmProvider, model: &str, raw: &str) -> Option<String> {
    if !is_openai_reasoning_model(provider, model) {
        return None;
    }
    let v = raw.trim().to_ascii_lowercase();
    match v.as_str() {
        "" => Some(DEFAULT_OPENAI_REASONING_EFFORT.to_string()),
        "none" | "off" | "false" => None,
        "minimal" | "low" | "medium" | "high" | "xhigh" => Some(v),
        _ => Some(DEFAULT_OPENAI_REASONING_EFFORT.to_string()),
    }
}

/// Resolve all configured providers + the preferred default from env/CLI inputs.
pub fn resolve_all(inp: &LlmEnvInputs) -> (Vec<LlmConfig>, Option<LlmProvider>) {
    let mut configs: Vec<LlmConfig> = Vec::new();
    let mut upsert = |cfg: LlmConfig| {
        if let Some(slot) = configs.iter_mut().find(|c| c.provider == cfg.provider) {
            *slot = cfg;
        } else {
            configs.push(cfg);
        }
    };

    // 1. Legacy single-key config (loaded first so explicit per-provider keys override if both set).
    let legacy_key = inp.legacy_api_key.trim();
    let explicit_pref = LlmProvider::parse(&inp.default_provider);
    if !legacy_key.is_empty() {
        let p = explicit_pref.unwrap_or_else(|| infer_provider_from_key(legacy_key));
        let model = non_empty(&inp.legacy_model, p.default_model()).to_string();
        let base_url = non_empty(&inp.legacy_base_url, p.default_base_url()).trim_end_matches('/').to_string();
        let reasoning_effort = resolve_reasoning_effort(p, &model, &inp.openai_reasoning_effort);
        upsert(LlmConfig { provider: p, api_key: legacy_key.to_string(), model, base_url, reasoning_effort });
    }

    // 2. Per-provider configs side-by-side: Claude, OpenAI, OpenRouter, Venice, Gemini, Ollama.
    if !inp.anthropic_key.trim().is_empty() {
        upsert(LlmConfig {
            provider: LlmProvider::Anthropic,
            api_key: inp.anthropic_key.trim().to_string(),
            model: non_empty(&inp.anthropic_model, LlmProvider::Anthropic.default_model()).to_string(),
            base_url: LlmProvider::Anthropic.default_base_url().to_string(),
            reasoning_effort: None,
        });
    }
    if !inp.openai_key.trim().is_empty() {
        let model = non_empty(&inp.openai_model, LlmProvider::OpenAi.default_model()).to_string();
        let reasoning_effort = resolve_reasoning_effort(LlmProvider::OpenAi, &model, &inp.openai_reasoning_effort);
        upsert(LlmConfig {
            provider: LlmProvider::OpenAi,
            api_key: inp.openai_key.trim().to_string(),
            model,
            base_url: non_empty(&inp.openai_base_url, LlmProvider::OpenAi.default_base_url()).trim_end_matches('/').to_string(),
            reasoning_effort,
        });
    }
    if !inp.openrouter_key.trim().is_empty() {
        upsert(LlmConfig {
            provider: LlmProvider::OpenRouter,
            api_key: inp.openrouter_key.trim().to_string(),
            model: non_empty(&inp.openrouter_model, LlmProvider::OpenRouter.default_model()).to_string(),
            base_url: LlmProvider::OpenRouter.default_base_url().to_string(),
            reasoning_effort: None,
        });
    }
    if !inp.venice_key.trim().is_empty() {
        upsert(LlmConfig {
            provider: LlmProvider::Venice,
            api_key: inp.venice_key.trim().to_string(),
            model: non_empty(&inp.venice_model, LlmProvider::Venice.default_model()).to_string(),
            base_url: LlmProvider::Venice.default_base_url().to_string(),
            reasoning_effort: None,
        });
    }
    if !inp.gemini_key.trim().is_empty() {
        upsert(LlmConfig {
            provider: LlmProvider::Gemini,
            api_key: inp.gemini_key.trim().to_string(),
            model: non_empty(&inp.gemini_model, LlmProvider::Gemini.default_model()).to_string(),
            base_url: LlmProvider::Gemini.default_base_url().to_string(),
            reasoning_effort: None,
        });
    }
    if !inp.ollama_base_url.trim().is_empty() || explicit_pref == Some(LlmProvider::Ollama) {
        let base_url = non_empty(&inp.ollama_base_url, non_empty(&inp.legacy_base_url, LlmProvider::Ollama.default_base_url()))
            .trim_end_matches('/')
            .to_string();
        let model = non_empty(&inp.ollama_model, non_empty(&inp.legacy_model, LlmProvider::Ollama.default_model())).to_string();
        upsert(LlmConfig {
            provider: LlmProvider::Ollama,
            api_key: String::new(),
            model,
            base_url,
            reasoning_effort: None,
        });
    }

    // Keep deterministic priority order.
    configs.sort_by_key(|c| PROVIDER_ORDER.iter().position(|p| *p == c.provider).unwrap_or(99));

    let default = explicit_pref
        .filter(|p| configs.iter().any(|c| c.provider == *p))
        .or_else(|| configs.first().map(|c| c.provider));

    (configs, default)
}

pub struct LlmRouter {
    http_doh: reqwest::Client,
    http_local: reqwest::Client,
    configs: Vec<LlmConfig>,
    default: Option<LlmProvider>,
}

impl LlmRouter {
    pub fn start(inp: &LlmEnvInputs, doh: &Arc<Doh>) -> anyhow::Result<Arc<Self>> {
        let (configs, default) = resolve_all(inp);
        let http_doh = reqwest::Client::builder().dns_resolver(doh.resolver()).timeout(LLM_TIMEOUT).build()?;
        let http_local = reqwest::Client::builder().timeout(LLM_TIMEOUT).build()?;
        if !configs.is_empty() {
            let names: Vec<String> = configs.iter().map(|c| format!("{}({})", c.provider.as_str(), c.model)).collect();
            tracing::info!(
                default = default.map(LlmProvider::as_str).unwrap_or("none"),
                providers = %names.join(", "),
                "llm router configured"
            );
        }
        Ok(Arc::new(Self { http_doh, http_local, configs, default }))
    }

    pub fn is_configured(&self) -> bool {
        !self.configs.is_empty()
    }

    pub fn default_config(&self) -> Option<&LlmConfig> {
        let p = self.default?;
        self.configs.iter().find(|c| c.provider == p).or_else(|| self.configs.first())
    }

    pub fn get(&self, provider: LlmProvider) -> Option<&LlmConfig> {
        self.configs.iter().find(|c| c.provider == provider)
    }

    /// Return status for all 4 primary providers (Claude, OpenAI, OpenRouter, Venice AI) plus any
    /// additional configured providers (Gemini, Ollama), never exposing secrets.
    pub fn provider_statuses(&self) -> Vec<ProviderStatus> {
        let fmt_model = |cfg: Option<&LlmConfig>, p: LlmProvider| match cfg {
            Some(c) => match c.reasoning_effort.as_deref() {
                Some(eff) => format!("{} ({eff})", c.model),
                None => c.model.clone(),
            },
            None => p.default_model().to_string(),
        };
        let mut out = Vec::new();
        for p in PRIMARY_UI_PROVIDERS {
            let cfg = self.get(p);
            out.push(ProviderStatus {
                id: p.as_str(),
                label: p.label(),
                model: fmt_model(cfg, p),
                configured: cfg.is_some(),
            });
        }
        for cfg in &self.configs {
            if !PRIMARY_UI_PROVIDERS.contains(&cfg.provider) {
                out.push(ProviderStatus {
                    id: cfg.provider.as_str(),
                    label: cfg.provider.label(),
                    model: fmt_model(Some(cfg), cfg.provider),
                    configured: true,
                });
            }
        }
        out
    }

    /// Run a completion on `preferred` (strict if explicitly chosen) or on the default provider
    /// with automatic failover across remaining configured providers when `preferred` is `None`.
    pub async fn complete(
        &self,
        preferred: Option<LlmProvider>,
        system: &str,
        turns: &[ChatTurn],
        max_tokens: u32,
    ) -> anyhow::Result<(LlmProvider, String, String)> {
        let max_tokens = max_tokens.clamp(64, 1500);
        if let Some(p) = preferred {
            let cfg = self
                .get(p)
                .ok_or_else(|| anyhow::anyhow!("{} is not configured — add its API key in .env and restart", p.label()))?;
            let text = self.call_one(cfg, system, turns, max_tokens).await?;
            return Ok((cfg.provider, cfg.model.clone(), text));
        }
        self.complete_with_hint(None, system, turns, max_tokens).await
    }

    /// Run a completion starting with `hint` (if configured) and automatically failing over
    /// across the default and remaining configured providers on error.
    pub async fn complete_with_hint(
        &self,
        hint: Option<LlmProvider>,
        system: &str,
        turns: &[ChatTurn],
        max_tokens: u32,
    ) -> anyhow::Result<(LlmProvider, String, String)> {
        let max_tokens = max_tokens.clamp(64, 1500);
        let mut order: Vec<&LlmConfig> = Vec::with_capacity(self.configs.len());
        if let Some(h) = hint.and_then(|p| self.get(p)) {
            order.push(h);
        }
        if let Some(def) = self.default_config() {
            if !order.iter().any(|x| x.provider == def.provider) {
                order.push(def);
            }
        }
        for c in &self.configs {
            if !order.iter().any(|x| x.provider == c.provider) {
                order.push(c);
            }
        }
        if order.is_empty() {
            anyhow::bail!("no LLM provider configured");
        }

        let mut last_err = anyhow::anyhow!("no LLM provider configured");
        for cfg in order {
            match self.call_one(cfg, system, turns, max_tokens).await {
                Ok(text) => return Ok((cfg.provider, cfg.model.clone(), text)),
                Err(e) => {
                    tracing::warn!(provider = cfg.provider.as_str(), error = %e, "llm provider failed; trying fallback if available");
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    async fn call_one(&self, cfg: &LlmConfig, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
        let http = if cfg.base_url.starts_with("http://127.0.0.1") || cfg.base_url.starts_with("http://localhost") {
            &self.http_local
        } else {
            &self.http_doh
        };
        let res = match cfg.provider {
            LlmProvider::Anthropic => call_anthropic(http, cfg, system, turns, max_tokens).await,
            LlmProvider::OpenAi | LlmProvider::OpenRouter | LlmProvider::Venice | LlmProvider::Ollama => {
                call_openai_compat(http, cfg, system, turns, max_tokens).await
            }
            LlmProvider::Gemini => call_gemini(http, cfg, system, turns, max_tokens).await,
        };
        res.map_err(|e| anyhow::anyhow!("{}", strip_all_secrets(&e.to_string(), &self.configs)))
    }
}

async fn call_anthropic(http: &reqwest::Client, cfg: &LlmConfig, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
    let url = format!("{}/v1/messages", cfg.base_url);
    let body = build_anthropic_body(&cfg.model, system, turns, max_tokens);
    let resp = http
        .post(&url)
        .header("x-api-key", &cfg.api_key)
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

async fn call_openai_compat(http: &reqwest::Client, cfg: &LlmConfig, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
    let url = format!("{}/chat/completions", cfg.base_url);
    let body = build_openai_body(cfg.provider, &cfg.model, cfg.reasoning_effort.as_deref(), system, turns, max_tokens);
    let mut req = http.post(&url).header("content-type", "application/json");
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }
    if cfg.provider == LlmProvider::OpenRouter {
        req = req.header("X-Title", "WhaleTape");
    }
    let resp = req.body(body.to_string()).send().await?;
    let status = resp.status();
    let val: Value = serde_json::from_slice(&resp.bytes().await?)?;
    if !status.is_success() {
        let msg = val["error"]["message"]
            .as_str()
            .or_else(|| val["error"].as_str())
            .unwrap_or("LLM request failed");
        anyhow::bail!("{} {status}: {msg}", cfg.provider.as_str());
    }
    extract_openai_text(&val).ok_or_else(|| anyhow::anyhow!("{} returned empty text", cfg.provider.as_str()))
}

async fn call_gemini(http: &reqwest::Client, cfg: &LlmConfig, system: &str, turns: &[ChatTurn], max_tokens: u32) -> anyhow::Result<String> {
    let url = format!("{}/models/{}:generateContent", cfg.base_url, cfg.model);
    let body = build_gemini_body(system, turns, max_tokens);
    let resp = http
        .post(&url)
        .header("x-goog-api-key", &cfg.api_key)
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

pub fn build_anthropic_body(model: &str, system: &str, turns: &[ChatTurn], max_tokens: u32) -> Value {
    let msgs: Vec<Value> = turns
        .iter()
        .map(|t| {
            let role = if t.role == "assistant" { "assistant" } else { "user" };
            json!({ "role": role, "content": t.content })
        })
        .collect();
    // Omit `temperature` — Claude 5.x models (e.g. claude-sonnet-5-5) reject it as deprecated.
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": system,
        "messages": msgs,
    })
}

pub fn build_openai_body(
    provider: LlmProvider,
    model: &str,
    reasoning_effort: Option<&str>,
    system: &str,
    turns: &[ChatTurn],
    max_tokens: u32,
) -> Value {
    let mut msgs = Vec::with_capacity(turns.len() + 1);
    msgs.push(json!({ "role": "system", "content": system }));
    for t in turns {
        let role = if t.role == "assistant" { "assistant" } else { "user" };
        msgs.push(json!({ "role": role, "content": t.content }));
    }
    if is_openai_reasoning_model(provider, model) {
        // Reserve extra completion budget for internal reasoning tokens so visible text is never truncated.
        let completion_cap = (max_tokens.saturating_mul(3)).clamp(1_600, 4_096);
        let mut body = json!({
            "model": model,
            "max_completion_tokens": completion_cap,
            "messages": msgs,
        });
        if let Some(eff) = reasoning_effort.filter(|s| !s.is_empty()) {
            body["reasoning_effort"] = json!(eff);
        }
        return body;
    }
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "temperature": 0.2,
        "messages": msgs,
    });
    // Keep Venice strictly on our microstructure prompt and reserve headroom for DeepSeek reasoning tokens.
    if provider == LlmProvider::Venice {
        body["max_tokens"] = json!((max_tokens.saturating_mul(3)).clamp(1_600, 3_200));
        body["venice_parameters"] = json!({ "include_venice_system_prompt": false });
    }
    body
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

pub fn strip_all_secrets(msg: &str, configs: &[LlmConfig]) -> String {
    let mut out = msg.to_string();
    for c in configs {
        if !c.api_key.is_empty() {
            out = out.replace(&c.api_key, "[REDACTED]");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_four_providers_side_by_side_with_venice_and_default_selection() {
        let inp = LlmEnvInputs {
            default_provider: "venice".into(),
            anthropic_key: "sk-ant-test".into(),
            openai_key: "sk-proj-test".into(),
            openrouter_key: "sk-or-v1-test".into(),
            venice_key: "venice-key-test".into(),
            venice_model: "venice-uncensored-1-2".into(),
            ..Default::default()
        };
        let (cfgs, def) = resolve_all(&inp);
        assert_eq!(cfgs.len(), 4);
        assert_eq!(def, Some(LlmProvider::Venice));
        let venice = cfgs.iter().find(|c| c.provider == LlmProvider::Venice).unwrap();
        assert_eq!(venice.base_url, "https://api.venice.ai/api/v1");
        assert_eq!(venice.model, "venice-uncensored-1-2");
        assert!(cfgs.iter().any(|c| c.provider == LlmProvider::Anthropic));
        assert!(cfgs.iter().any(|c| c.provider == LlmProvider::OpenAi));
        assert!(cfgs.iter().any(|c| c.provider == LlmProvider::OpenRouter));

        // Auto picks Claude first when all four are set.
        let auto = LlmEnvInputs { default_provider: "auto".into(), ..inp };
        let (_, auto_def) = resolve_all(&auto);
        assert_eq!(auto_def, Some(LlmProvider::Anthropic));
    }

    #[test]
    fn builds_venice_openai_anthropic_gemini_payloads_and_redacts_all_keys() {
        let turns = vec![
            ChatTurn { role: "user".into(), content: "Check BTC".into() },
            ChatTurn { role: "assistant".into(), content: "Bullish".into() },
        ];
        let venice_body = build_openai_body(LlmProvider::Venice, DEFAULT_VENICE_MODEL, None, "sys", &turns, 300);
        assert_eq!(venice_body["venice_parameters"]["include_venice_system_prompt"], false);
        assert_eq!(venice_body["messages"].as_array().unwrap().len(), 3);

        let openai_body = build_openai_body(LlmProvider::OpenAi, DEFAULT_OPENAI_MODEL, Some("medium"), "sys", &turns, 300);
        assert!(openai_body.get("venice_parameters").is_none());
        assert_eq!(openai_body["reasoning_effort"], "medium");
        assert!(openai_body["max_completion_tokens"].as_u64().unwrap() >= 1_600);
        assert!(openai_body.get("max_tokens").is_none());
        assert!(openai_body.get("temperature").is_none());

        let ant_body = build_anthropic_body(DEFAULT_ANTHROPIC_MODEL, "sys", &turns, 300);
        assert_eq!(ant_body["messages"].as_array().unwrap().len(), 2);
        assert!(ant_body.get("temperature").is_none());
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

        let cfgs = vec![
            LlmConfig { provider: LlmProvider::Anthropic, api_key: "sk-ant-xyz".into(), model: "m".into(), base_url: "u".into(), reasoning_effort: None },
            LlmConfig { provider: LlmProvider::Venice, api_key: "venice-secret-99".into(), model: "m".into(), base_url: "u".into(), reasoning_effort: None },
        ];
        assert_eq!(
            strip_all_secrets("err sk-ant-xyz and venice-secret-99", &cfgs),
            "err [REDACTED] and [REDACTED]"
        );
    }
}
