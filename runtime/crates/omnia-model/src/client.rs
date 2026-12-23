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

/// Who said a turn of a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One turn of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub role: Role,
    pub content: String,
}

impl Turn {
    pub fn user(content: impl Into<String>) -> Turn {
        Turn {
            role: Role::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Turn {
        Turn {
            role: Role::Assistant,
            content: content.into(),
        }
    }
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

    /// The next turn of a conversation, streamed: `on_text` gets each piece
    /// as the model writes it, and the whole reply comes back at the end.
    ///
    /// `system` is the cacheable prefix, and must be byte-identical from one
    /// turn to the next for the cache to hold; everything that changes goes
    /// in the turns. Thinking is always off here: a person is watching the
    /// answer arrive, and reasoning streamed at them first is noise.
    pub fn chat_stream(
        &self,
        system: &str,
        turns: &[Turn],
        max_tokens: u32,
        on_text: &mut dyn FnMut(&str),
    ) -> Result<Completion> {
        let stable = Prompt::new().stable("System", system);
        for problem in stable.check_stability() {
            omnia_core::warn!("model", "{problem}");
        }

        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(
            turns
                .iter()
                .map(|turn| json!({"role": turn.role.as_str(), "content": turn.content})),
        );
        let text = self
            .template(messages, false)
            .unwrap_or_else(|| plain_conversation(system, turns));
        let body = json!({
            "prompt": text,
            "cache_prompt": self.cache_prompt,
            "n_predict": max_tokens,
            "temperature": self.temperature,
            "stream": true,
        })
        .to_string();

        let mut reply = String::new();
        for event in self.http.post_sse("/completion", &body)? {
            let event = event.map_err(|e| ModelError::Http(HttpError::Io(e)))?;
            let chunk: serde_json::Value = serde_json::from_str(&event.data).map_err(|e| {
                let preview: String = event.data.chars().take(200).collect();
                ModelError::Protocol(format!("{e} (event began: {preview:?})"))
            })?;
            if let Some(error) = chunk.get("error") {
                return Err(ModelError::Protocol(error.to_string()));
            }
            if let Some(piece) = chunk.get("content").and_then(|c| c.as_str()) {
                if !piece.is_empty() {
                    on_text(piece);
                    reply.push_str(piece);
                }
            }
            if chunk.get("stop").and_then(|s| s.as_bool()) == Some(true) {
                // The last event carries the statistics, as a whole response
                // would; its own content was already passed on above.
                let mut last = parse_completion(&event.data)?;
                last.text = reply;
                return Ok(last);
            }
        }
        // The stream ended without saying it was done: keep what arrived.
        Ok(Completion {
            text: reply,
            stats: CacheStats::default(),
            truncated: true,
        })
    }

    /// The prompt in the model's own chat format, or `None` when the server
    /// cannot render it.
    fn templated(&self, prompt: &Prompt, thinking: bool) -> Option<String> {
        self.template(
            vec![
                json!({"role": "system", "content": prompt.stable_text()}),
                json!({"role": "user", "content": prompt.volatile_text()}),
            ],
            thinking,
        )
    }

    fn template(&self, messages: Vec<serde_json::Value>, thinking: bool) -> Option<String> {
        let body = json!({
            "messages": messages,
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
    /// The model scheduler's account of itself: who has the model, who is
    /// waiting, and what each agent has used today (omnia-modeld's
    /// `GET /scheduler`).
    pub fn scheduler(&self) -> Result<serde_json::Value> {
        let response = self.http.get("/scheduler")?;
        serde_json::from_str(&response.body)
            .map_err(|e| ModelError::Protocol(format!("/scheduler is not JSON: {e}")))
    }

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

/// A conversation as plain text, for a server that cannot apply the model's
/// template. Worse answers, not no answers.
fn plain_conversation(system: &str, turns: &[Turn]) -> String {
    let mut text = format!("{}\n\n", system.trim_end());
    for turn in turns {
        let who = match turn.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        text.push_str(&format!("{who}: {}\n\n", turn.content.trim_end()));
    }
    text.push_str("Assistant:");
    text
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
        // llama.cpp b12868 to b12881: tokens_evaluated is the whole prompt, and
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

    /// A stand-in llama-server: each connection gets the next canned
    /// response, and the request bodies come back for inspection.
    fn fake_server(responses: Vec<String>) -> (u16, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 65536];
                // Headers, then as much body as Content-Length says.
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            let _ = sent.send(text[end + 4..].to_string());
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (port, requests)
    }

    fn chunked(body: &str) -> String {
        // Two chunks, split in the middle, as a real server's buffer would.
        let (a, b) = body.split_at(body.len() / 2);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
            a.len(),
            b.len()
        )
    }

    fn client_on(port: u16) -> ModelClient {
        let config = ModelConfig {
            host: "127.0.0.1".into(),
            port,
            ..omnia_core::config::Config::builtin().settings.model
        };
        ModelClient::from_config(&config)
    }

    #[test]
    fn a_conversation_streams_through_the_models_template() {
        let template = r#"{"prompt":"<sys>S</sys><u>hi</u><a>hello</a><u>and?</u><a>"}"#;
        let events = concat!(
            "data: {\"content\":\"Disk \",\"stop\":false}\n\n",
            "data: {\"content\":\"is fine.\",\"stop\":false}\n\n",
            "data: {\"content\":\"\",\"stop\":true,\"tokens_predicted\":3,",
            "\"timings\":{\"cache_n\":40,\"prompt_n\":6,\"predicted_n\":3}}\n\n",
        );
        let (port, requests) = fake_server(vec![
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{template}",
                template.len()
            ),
            chunked(events),
        ]);
        let turns = [
            Turn::user("hi"),
            Turn::assistant("hello"),
            Turn::user("and?"),
        ];
        let mut streamed = Vec::new();
        let reply = client_on(port)
            .chat_stream("S", &turns, 64, &mut |piece| {
                streamed.push(piece.to_string())
            })
            .unwrap();

        assert_eq!(
            streamed,
            vec!["Disk ", "is fine."],
            "pieces arrive in order"
        );
        assert_eq!(reply.text, "Disk is fine.");
        assert_eq!((reply.stats.cached, reply.stats.evaluated), (40, 6));
        assert!(!reply.truncated);

        let template_request: serde_json::Value =
            serde_json::from_str(&requests.recv().unwrap()).unwrap();
        let roles: Vec<&str> = template_request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert_eq!(
            template_request["chat_template_kwargs"]["enable_thinking"],
            false
        );

        let completion_request: serde_json::Value =
            serde_json::from_str(&requests.recv().unwrap()).unwrap();
        assert_eq!(completion_request["stream"], true);
        assert_eq!(completion_request["n_predict"], 64);
        assert_eq!(
            completion_request["prompt"],
            "<sys>S</sys><u>hi</u><a>hello</a><u>and?</u><a>"
        );
    }

    #[test]
    fn an_error_mid_stream_is_an_error_not_an_answer() {
        let (port, _requests) = fake_server(vec![
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".into(),
            chunked("data: {\"error\":{\"code\":500,\"message\":\"slot unavailable\"}}\n\n"),
        ]);
        let err = client_on(port)
            .chat_stream("S", &[Turn::user("hi")], 64, &mut |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("slot unavailable"), "{err}");
    }

    #[test]
    fn without_a_template_the_conversation_is_plain_text() {
        let text = plain_conversation("Be brief.", &[Turn::user("hi"), Turn::assistant("hello")]);
        assert_eq!(
            text,
            "Be brief.\n\nUser: hi\n\nAssistant: hello\n\nAssistant:"
        );
    }

    #[test]
    fn garbage_is_a_protocol_error_that_shows_the_body() {
        let err = parse_completion("<html>502 Bad Gateway</html>").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("502"), "shows what came back: {text}");
    }
}
