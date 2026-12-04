//! Client for the llama.cpp server.
//!
//! Targets the native `/completion` endpoint rather than the OpenAI-compatible
//! one, for a specific reason: it takes `cache_prompt` and reports how many
//! prompt tokens were actually reused. Without that number, KV cache reuse is
//! a setting you hope is working. With it, `omni doctor` can say so.
//!
//! `/completion` takes text, not a conversation, and an instruction-tuned
//! model answers far worse to text that is not in the chat format it was
//! trained on. So the prompt is first put through the server's
//! `/apply-template`, which renders it with the template inside the model
//! file itself: the stable half as the system turn, the volatile half as the
//! user's. Nothing here knows Gemma's format, and a model swap needs no code.
//! The system turn comes first in every template, so the stable half is still
//! a prefix and the cache still holds.

use std::time::Duration;

use omnia_core::config::ModelConfig;
use omnia_http::{Client as Http, HttpError};
use serde::Deserialize;
use serde_json::json;

use crate::prompt::Prompt;

#[derive(Debug)]
pub enum ModelError {
    /// Nothing is listening. The caller decides whether that is worth saying:
    /// `omni doctor` reports it, the shell integration falls through silently.
    Unavailable(String),
    /// The server answered, but not with something we can use.
    Protocol(String),
    Http(HttpError),
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelError::Unavailable(what) => write!(f, "model server unavailable: {what}"),
            ModelError::Protocol(what) => {
                write!(f, "unexpected response from model server: {what}")
            }
            ModelError::Http(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ModelError {}

impl From<HttpError> for ModelError {
    fn from(e: HttpError) -> Self {
        match e {
            HttpError::Connect { addr, source } => {
                ModelError::Unavailable(format!("{addr}: {source}"))
            }
            other => ModelError::Http(other),
        }
    }
}

pub type Result<T> = std::result::Result<T, ModelError>;

/// What the prefill actually cost, and how much of it was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    /// Prompt tokens the server had to evaluate this time.
    pub evaluated: u32,
    /// Prompt tokens served from the KV cache.
    pub cached: u32,
    pub generated: u32,
    pub prefill_ms: u64,
    pub generate_ms: u64,
}

impl CacheStats {
    pub fn prompt_tokens(self) -> u32 {
        self.evaluated + self.cached
    }

    /// Fraction of the prompt served from cache, 0.0 to 1.0.
    pub fn hit_ratio(self) -> f32 {
        let total = self.prompt_tokens();
        if total == 0 {
            return 0.0;
        }
        f32::from(u16::try_from(self.cached).unwrap_or(u16::MAX))
            / f32::from(u16::try_from(total).unwrap_or(u16::MAX))
    }

    /// A one-line summary for `omni doctor` and debug logs.
    pub fn describe(self) -> String {
        format!(
            "{} prompt tokens ({} cached, {:.0}%), {} generated, {} ms prefill, {} ms generate",
            self.prompt_tokens(),
            self.cached,
            self.hit_ratio() * 100.0,
            self.generated,
            self.prefill_ms,
            self.generate_ms,
        )
    }
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub text: String,
    pub stats: CacheStats,
    /// True when generation stopped because it hit the token limit rather than
    /// finishing. Callers that parse structured output must check this: a
    /// truncated JSON plan is not a plan.
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct ModelClient {
    http: Http,
    cache_prompt: bool,
    max_tokens: u32,
    temperature: f32,
    thinking: bool,
}

impl ModelClient {
    pub fn from_config(config: &ModelConfig) -> ModelClient {
        ModelClient {
            http: Http::new(
                config.host.clone(),
                config.port,
                Duration::from_secs(config.request_timeout_seconds),
            ),
            cache_prompt: config.cache_static_prefix,
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            thinking: config.thinking,
        }
    }

    pub fn reachable(&self) -> bool {
        self.http.reachable()
    }

    /// Run a prompt to completion.
    pub fn complete(&self, prompt: &Prompt) -> Result<Completion> {
        self.request(prompt, None, None)
    }

    /// Run a prompt whose answer must satisfy a JSON Schema.
    ///
    /// The server compiles the schema into a grammar and samples only tokens
    /// it allows, so an answer of the wrong shape cannot be generated at all.
    /// Thinking is off for these: the grammar applies from the first token,
    /// and a block of reasoning is not JSON.
    pub fn complete_json(&self, prompt: &Prompt, schema: &serde_json::Value) -> Result<Completion> {
        self.request(prompt, Some(schema), None)
    }

    /// Generate exactly `tokens` tokens, ignoring the end of the answer.
    ///
    /// For measuring: a model that may stop when it likes produces a
    /// generation speed that depends on what it chose to say.
    pub fn complete_exactly(&self, prompt: &Prompt, tokens: u32) -> Result<Completion> {
        self.request(prompt, None, Some(tokens))
    }

    fn request(
        &self,
        prompt: &Prompt,
        schema: Option<&serde_json::Value>,
        exactly: Option<u32>,
    ) -> Result<Completion> {
        // A clock in the cacheable prefix silently costs a full prefill every
        // request. Warn rather than fail: slow is better than refusing.
        for problem in prompt.check_stability() {
            omnia_core::warn!("model", "{problem}");
        }

        // A server too old for /apply-template, or one that is not
        // llama.cpp, gets the plain text: worse answers, not no answers.
        let thinking = self.thinking && schema.is_none();
        let text = self
            .templated(prompt, thinking)
            .unwrap_or_else(|| prompt.render());
        let mut body = json!({
            "prompt": text,
            "cache_prompt": self.cache_prompt,
            "n_predict": self.max_tokens,
            "temperature": self.temperature,
            "stream": false,
        });
        if let Some(schema) = schema {
            body["json_schema"] = schema.clone();
        }
        if let Some(tokens) = exactly {
            body["n_predict"] = json!(tokens);
            body["ignore_eos"] = json!(true);
        }
        let body = body.to_string();

        let response = self.http.post_json("/completion", &body)?;
        parse_completion(&response.body)
    }

    /// The prompt in the model's own chat format, or `None` when the server
    /// cannot render it.
    fn templated(&self, prompt: &Prompt, thinking: bool) -> Option<String> {
        let body = json!({
            "messages": [
                {"role": "system", "content": prompt.stable_text()},
                {"role": "user", "content": prompt.volatile_text()},
            ],
            // Templates that have no thinking mode ignore it.
            "chat_template_kwargs": {"enable_thinking": thinking},
        })
        .to_string();
        let response = self.http.post_json("/apply-template", &body).ok()?;
        let parsed: serde_json::Value = serde_json::from_str(&response.body).ok()?;
        parsed
            .get("prompt")
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    }

    /// Which model is loaded, if any. `None` means the server is up but has
    /// nothing resident -- a real state, since models load lazily.
    pub fn loaded_model(&self) -> Result<Option<String>> {
        let response = self.http.get("/props")?;
        let parsed: serde_json::Value = serde_json::from_str(&response.body)
            .map_err(|e| ModelError::Protocol(format!("/props is not JSON: {e}")))?;
        Ok(parsed
            .get("model_path")
            .or_else(|| {
                parsed
                    .get("default_generation_settings")
                    .and_then(|s| s.get("model"))
            })
            .and_then(|v| v.as_str())
            .map(|s| {
                // The full path is noise in a status line; the file name is the
                // part a human recognises.
                s.rsplit('/').next().unwrap_or(s).to_string()
            }))
    }
}

/// llama.cpp's shape, parsed defensively.
///
/// Field names have moved between releases and telemetry is optional, so every
/// field here is optional and missing ones become zero. Losing a statistic must
/// never turn a working completion into an error.
#[derive(Debug, Deserialize)]
struct RawCompletion {
    #[serde(default)]
    content: String,
    #[serde(default)]
    tokens_evaluated: u32,
    #[serde(default)]
    tokens_cached: u32,
    #[serde(default)]
    tokens_predicted: u32,
    #[serde(default)]
    stopped_limit: bool,
    #[serde(default)]
    timings: Option<RawTimings>,
}

#[derive(Debug, Deserialize)]
struct RawTimings {
    /// Prompt tokens reused from the KV cache. Newer servers report reuse
    /// only here: their top-level `tokens_cached` counts everything left in
    /// the slot afterwards, generated tokens included.
    #[serde(default)]
    cache_n: Option<u32>,
    #[serde(default)]
    prompt_ms: f64,
    #[serde(default)]
    predicted_ms: f64,
    #[serde(default)]
    prompt_n: u32,
    #[serde(default)]
    predicted_n: u32,
}

fn parse_completion(body: &str) -> Result<Completion> {
    let raw: RawCompletion = serde_json::from_str(body).map_err(|e| {
        let preview: String = body.chars().take(200).collect();
        ModelError::Protocol(format!("{e} (body began: {preview:?})"))
    })?;

    let timings = raw.timings.unwrap_or(RawTimings {
        cache_n: None,
        prompt_ms: 0.0,
        predicted_ms: 0.0,
        prompt_n: 0,
        predicted_n: 0,
    });

    // Where the server reports reuse in its timings, they are exact: cache_n
    // tokens came from the cache and prompt_n were computed. Otherwise prefer
    // the top-level counters, falling back to timings when a build reports
    // only those.
    let (evaluated, cached) = match timings.cache_n {
        Some(cache_n) => (timings.prompt_n, cache_n),
        None if raw.tokens_evaluated > 0 => (raw.tokens_evaluated, raw.tokens_cached),
        None => (timings.prompt_n, raw.tokens_cached),
    };
    let generated = if raw.tokens_predicted > 0 {
        raw.tokens_predicted
    } else {
        timings.predicted_n
    };

    Ok(Completion {
        text: without_thinking(&raw.content).to_string(),
        stats: CacheStats {
            evaluated,
            cached,
            generated,
            prefill_ms: timings.prompt_ms as u64,
            generate_ms: timings.predicted_ms as u64,
        },
        truncated: raw.stopped_limit,
    })
}

/// The answer, without the reasoning some models write before it.
///
/// `/completion` returns everything generated, and a thinking model's
/// reasoning comes first: Gemma 4 between `<|channel>` and `<channel|>`,
/// Qwen and DeepSeek inside `<think>...</think>`. Callers parse the answer,
/// and reasoning that mentions the answer's own keywords ("WHAT:", a JSON
/// brace) would be parsed instead.
fn without_thinking(text: &str) -> &str {
    for close in ["<channel|>", "</think>"] {
        if let Some(at) = text.rfind(close) {
            return text[at + close.len()..].trim_start();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_response() {
        let body = r#"{
            "content": "snapshot + schedule",
            "tokens_evaluated": 40,
            "tokens_cached": 2960,
            "tokens_predicted": 12,
            "stopped_limit": false,
            "timings": {"prompt_ms": 210.5, "predicted_ms": 900.0,
                        "prompt_n": 40, "predicted_n": 12}
        }"#;
        let completion = parse_completion(body).unwrap();
        assert_eq!(completion.text, "snapshot + schedule");
        assert_eq!(completion.stats.prompt_tokens(), 3000);
        assert_eq!(completion.stats.cached, 2960);
        assert_eq!(completion.stats.prefill_ms, 210);
        assert!(!completion.truncated);
    }

    #[test]
    fn cache_hit_ratio_reflects_reuse() {
        let stats = CacheStats {
            evaluated: 40,
            cached: 2960,
            ..Default::default()
        };
        assert!(
            (stats.hit_ratio() - 0.9867).abs() < 0.001,
            "{}",
            stats.hit_ratio()
        );
        assert!(stats.describe().contains("99%"), "{}", stats.describe());
    }

    #[test]
    fn a_cold_cache_reports_zero_reuse() {
        let stats = CacheStats {
            evaluated: 3000,
            cached: 0,
            ..Default::default()
        };
        assert_eq!(stats.hit_ratio(), 0.0);
        assert_eq!(stats.prompt_tokens(), 3000);
    }

    #[test]
    fn empty_stats_do_not_divide_by_zero() {
        assert_eq!(CacheStats::default().hit_ratio(), 0.0);
    }

    #[test]
    fn missing_telemetry_still_yields_the_text() {
        // Older builds omit timings entirely. Losing a statistic must not turn
        // a working completion into an error.
        let completion = parse_completion(r#"{"content":"hello"}"#).unwrap();
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.stats, CacheStats::default());
    }

    #[test]
    fn falls_back_to_timings_when_top_level_counters_are_absent() {
        let body = r#"{"content":"x","timings":{"prompt_n":17,"predicted_n":3}}"#;
        let stats = parse_completion(body).unwrap().stats;
        assert_eq!(stats.evaluated, 17);
        assert_eq!(stats.generated, 3);
    }

    #[test]
    fn reuse_comes_from_cache_n_where_the_server_reports_it() {
        // llama.cpp b12868: tokens_evaluated is the whole prompt, and
        // tokens_cached is everything in the slot afterwards, generated tokens
        // included. Only the timings say what the cache saved.
        let body = r#"{
            "content": "x", "tokens_evaluated": 3000, "tokens_cached": 3012,
            "tokens_predicted": 12,
            "timings": {"cache_n": 2960, "prompt_n": 40, "predicted_n": 12,
                        "prompt_ms": 210.0, "predicted_ms": 900.0}
        }"#;
        let stats = parse_completion(body).unwrap().stats;
        assert_eq!(stats.cached, 2960);
        assert_eq!(stats.evaluated, 40);
        assert_eq!(stats.prompt_tokens(), 3000);
    }

    #[test]
    fn reasoning_before_the_answer_is_dropped() {
        let gemma = "<|channel>thought\nThe WHAT: is a compile error.<channel|>WHAT: syntax error";
        assert_eq!(without_thinking(gemma), "WHAT: syntax error");
        let qwen = "<think>\n{\"steps\": maybe}\n</think>\n\n{\"steps\":[]}";
        assert_eq!(without_thinking(qwen), "{\"steps\":[]}");
        assert_eq!(without_thinking("WHAT: plain"), "WHAT: plain");
        let body = r#"{"content":"<|channel>thought\nhm<channel|>done"}"#;
        assert_eq!(parse_completion(body).unwrap().text, "done");
    }

    #[test]
    fn truncation_is_surfaced() {
        // A plan cut off at the token limit is not a plan; callers that parse
        // structured output must be able to tell.
        let body = r#"{"content":"{\"parts\":[","stopped_limit":true}"#;
        assert!(parse_completion(body).unwrap().truncated);
    }

    #[test]
    fn garbage_is_a_protocol_error_that_shows_the_body() {
        let err = parse_completion("<html>502 Bad Gateway</html>").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("502"), "shows what came back: {text}");
    }
}
