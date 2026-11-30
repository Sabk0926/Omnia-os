//! Asking a model, when the evidence does not settle it.
//!
//! The local model goes first, because it costs nothing and the failure stays
//! on the machine. The Claude API is asked only when `[explain] cloud = true`,
//! and only after the local one did not answer. Whichever answers, it gets the
//! same redacted text, and its answer is read the same way.
//!
//! A model here explains; it never acts. The fixes it suggests are printed for
//! a person to read. Nothing in this module runs them, and nothing should:
//! a model's guess about how to fix a failure is exactly the kind of change
//! that goes through `omni approve` or not at all.

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use omnia_core::config::{ExplainConfig, ModelConfig};
use omnia_model::{ModelClient, Prompt};
use serde_json::{json, Value};

/// What a model said, split the way it was asked to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub what: String,
    pub why: String,
    pub try_these: Vec<String>,
}

/// Who answered, for the "Explained by" line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reasoner {
    Local(String),
    Cloud(String),
}

/// Why no model answered, said once at the end so the person knows what
/// they are looking at.
#[derive(Debug, Default)]
pub struct Misses {
    pub notes: Vec<String>,
}

const INSTRUCTIONS: &str = "\
You explain why a command failed on a Linux machine (Ubuntu), to the person who ran it.

You are given the command, its exit status, what it printed if that was captured, and \
numbered evidence [E1], [E2], ... gathered from the machine after it failed. Reason from \
the evidence. Cite it like [E2] where it supports a claim. If the evidence does not settle \
the cause, say what is most likely and what would confirm it; do not present a guess as a \
finding. Do not invent output the command did not print.

Answer in exactly this shape, and nothing else:
WHAT: <one line: what went wrong, in plain words>
WHY: <two to four sentences: the cause, and how the evidence shows it>
TRY:
- <a first thing to try: a command or a step>
- <optionally a second>

Suggest the least drastic fix first. Never suggest disabling security (AppArmor, SELinux, \
the firewall), chmod 777, or deleting files you have not been shown. If a fix needs root, \
say so with sudo.";

/// Build the prompt every reasoner gets.
pub fn prompt(facts: &str, request: &str) -> Prompt {
    Prompt::new()
        .stable("System", facts)
        .stable("Instructions", INSTRUCTIONS)
        .volatile("The failure", request)
}

/// Ask the local model. `None`, with a note, when it is not running.
pub fn local(
    model: &ModelConfig,
    prompt: &Prompt,
    misses: &mut Misses,
) -> Option<(Answer, Reasoner)> {
    let client = ModelClient::from_config(model);
    if !client.reachable() {
        misses.notes.push(format!(
            "the local model server is not running at {}:{}. Fetch a model and start it \
             with: sudo omnia-modeld fetch",
            model.host, model.port
        ));
        return None;
    }
    let name = client
        .loaded_model()
        .ok()
        .flatten()
        .unwrap_or_else(|| "local model".into());
    match client.complete(prompt) {
        Ok(completion) => {
            omnia_core::debug!("why", "local: {}", completion.stats.describe());
            match parse(&completion.text) {
                Some(answer) => Some((answer, Reasoner::Local(name))),
                None => {
                    omnia_core::debug!("why", "unreadable answer: {:?}", completion.text);
                    misses.notes.push(
                        "the local model answered, but not in a shape that could be read \
                         (omni -v why shows what it said)"
                            .into(),
                    );
                    None
                }
            }
        }
        Err(e) => {
            misses.notes.push(format!("the local model failed: {e}"));
            None
        }
    }
}

/// Ask the Claude API. Only called when the configuration turned it on.
pub fn cloud(
    explain: &ExplainConfig,
    prompt: &Prompt,
    misses: &mut Misses,
) -> Option<(Answer, Reasoner)> {
    let key = match api_key() {
        Ok(key) => key,
        Err(why) => {
            misses.notes.push(why);
            return None;
        }
    };
    let body = request_body(&explain.cloud_model, prompt);
    match call_api(&key, &body, explain.timeout_seconds) {
        Ok(response) => match read_response(&response) {
            Ok(text) => match parse(&text) {
                Some(answer) => Some((answer, Reasoner::Cloud(explain.cloud_model.clone()))),
                None => {
                    misses.notes.push(
                        "the Claude API answered, but not in a shape that could be read".into(),
                    );
                    None
                }
            },
            Err(why) => {
                misses.notes.push(why);
                None
            }
        },
        Err(why) => {
            misses.notes.push(why);
            None
        }
    }
}

// --- the Claude API --------------------------------------------------------

const API_URL: &str = "https://api.anthropic.com/v1/messages";

/// Models the API can fall back from, server side, when they are overloaded.
/// Others get no fallback field, which the API would reject for them.
const FALLBACK_MODELS: &[&str] = &[
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-fable-5-1",
    "claude-sonnet-5-5",
];

fn request_body(model: &str, prompt: &Prompt) -> Value {
    let mut body = json!({
        "model": model,
        "max_tokens": 8000,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": "medium"},
        "system": prompt.stable_text(),
        "messages": [{"role": "user", "content": prompt.volatile_text()}],
    });
    if FALLBACK_MODELS.contains(&model) {
        body["fallbacks"] = json!("default");
    }
    body
}

/// The key, from the environment or a file only its owner can read.
fn api_key() -> Result<String, String> {
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        if !key.trim().is_empty() {
            return Ok(key.trim().to_string());
        }
    }
    let path = omnia_core::paths::user_config_dir().join("anthropic-key");
    let meta = std::fs::metadata(&path).map_err(|_| {
        format!(
            "cloud explanations are on, but there is no API key: set ANTHROPIC_API_KEY or put \
             one in {} (mode 0600)",
            path.display()
        )
    })?;
    // A key other people can read is a key other people have. Refuse it
    // rather than use it, so the mistake gets noticed.
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users; refusing to use it. Fix with: chmod 600 {}",
            path.display(),
            path.display()
        ));
    }
    let key = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(key)
}

/// POST through curl.
///
/// There is no Rust SDK for the API, and `omnia-http` speaks plain HTTP to
/// loopback only, on purpose. curl brings TLS, the system's CA store and the
/// proxy settings people already have.
///
/// The key never appears on a command line, where any user could read it in
/// `ps`: it goes to curl on stdin as a config line. The body, which holds the
/// failure, goes through a file only this user can read.
fn call_api(key: &str, body: &Value, timeout: u64) -> Result<String, String> {
    let body_file = BodyFile::write(&body.to_string())
        .map_err(|e| format!("could not stage the request: {e}"))?;

    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            &timeout.to_string(),
            "--config",
            "-",
            "--write-out",
            "\n%{http_code}",
            "--data-binary",
        ])
        .arg(format!("@{}", body_file.path.display()))
        .arg(API_URL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run curl to reach the Claude API: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let config = format!(
            "header = \"x-api-key: {}\"\n\
             header = \"anthropic-version: 2023-06-01\"\n\
             header = \"anthropic-beta: server-side-fallback-2026-07-01\"\n\
             header = \"content-type: application/json\"\n",
            key.replace(['"', '\\', '\n'], "")
        );
        stdin
            .write_all(config.as_bytes())
            .map_err(|e| format!("could not pass the key to curl: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("curl did not finish: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "could not reach the Claude API: {}",
            stderr.trim().trim_start_matches("curl: ")
        ));
    }
    let (body, code) = stdout.rsplit_once('\n').unwrap_or((&stdout, ""));
    if code.trim() != "200" {
        return Err(format!(
            "the Claude API refused the request (HTTP {}): {}",
            code.trim(),
            api_error(body)
        ));
    }
    Ok(body.to_string())
}

fn api_error(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.chars().take(200).collect())
}

/// The text of a response, or why there is none.
fn read_response(body: &str) -> Result<String, String> {
    let response: Value = serde_json::from_str(body)
        .map_err(|e| format!("the Claude API sent something that is not JSON: {e}"))?;
    if response["type"] == "error" {
        return Err(format!("the Claude API failed: {}", api_error(body)));
    }
    // A refusal carries no usable content; say so rather than parse nothing.
    if response["stop_reason"] == "refusal" {
        let detail = response["stop_details"]["explanation"]
            .as_str()
            .or_else(|| response["stop_details"]["type"].as_str())
            .unwrap_or("no reason given");
        return Err(format!(
            "the Claude API declined to explain this ({detail})"
        ));
    }
    let text: String = response["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Err(format!(
            "the Claude API returned no text (stop reason: {})",
            response["stop_reason"].as_str().unwrap_or("unknown")
        ));
    }
    Ok(text)
}

/// A request body on disk, readable only by this user, removed when dropped.
struct BodyFile {
    path: PathBuf,
}

impl BodyFile {
    fn write(body: &str) -> std::io::Result<BodyFile> {
        let dir = super::private_dir()?;
        let path = dir.join(format!("request-{}.json", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(body.as_bytes())?;
        Ok(BodyFile { path })
    }
}

impl Drop for BodyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// --- reading an answer -----------------------------------------------------

/// Split a model's answer into its three parts.
///
/// Lenient about everything a small model gets wrong: case, markdown bold,
/// bullets in any style, extra blank lines. Strict about one thing: without a
/// WHAT and a WHY there is no answer, and the caller says so rather than
/// showing prose that might be anything.
pub fn parse(text: &str) -> Option<Answer> {
    #[derive(PartialEq)]
    enum Section {
        None,
        What,
        Why,
        Try,
    }
    let mut section = Section::None;
    let mut what = String::new();
    let mut why = String::new();
    let mut try_these: Vec<String> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim().trim_matches('*').trim();
        let upper = line.to_uppercase();
        let (next, rest) = if let Some(rest) = strip_label(line, &upper, "WHAT") {
            (Some(Section::What), rest)
        } else if let Some(rest) = strip_label(line, &upper, "WHY") {
            (Some(Section::Why), rest)
        } else if let Some(rest) = strip_label(line, &upper, "TRY") {
            (Some(Section::Try), rest)
        } else {
            (None, line)
        };
        if let Some(next) = next {
            section = next;
        }
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        match section {
            Section::What => append(&mut what, rest),
            Section::Why => append(&mut why, rest),
            Section::Try => {
                let item = rest
                    .trim_start_matches(['-', '*', '•'])
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .trim_start_matches(['.', ')'])
                    .trim();
                if !item.is_empty() {
                    try_these.push(item.to_string());
                }
            }
            Section::None => {}
        }
    }

    if what.is_empty() || why.is_empty() {
        return None;
    }
    try_these.truncate(4);
    Some(Answer {
        what,
        why,
        try_these,
    })
}

fn strip_label<'a>(line: &'a str, upper: &str, label: &str) -> Option<&'a str> {
    if !upper.starts_with(label) {
        return None;
    }
    let rest = &line[label.len()..];
    let rest = rest.trim_start_matches('*');
    rest.strip_prefix(':').map(|r| r.trim_start_matches('*'))
}

fn append(into: &mut String, text: &str) {
    if !into.is_empty() {
        into.push(' ');
    }
    into.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_well_formed_answer_is_read() {
        let answer = parse(
            "WHAT: the build cannot find libssl\n\
             WHY: The linker searched for libssl.so [E3] and the dev package is not \
             installed [E4].\n\
             TRY:\n\
             - sudo apt install libssl-dev\n\
             - run the build again\n",
        )
        .unwrap();
        assert_eq!(answer.what, "the build cannot find libssl");
        assert!(answer.why.contains("[E4]"));
        assert_eq!(
            answer.try_these,
            vec!["sudo apt install libssl-dev", "run the build again"]
        );
    }

    #[test]
    fn small_model_formatting_is_forgiven() {
        let answer = parse(
            "Here is my answer.\n\n**What:** port 5432 is closed\n\n**Why:** Postgres is \
             stopped.\nIt crashed at boot [E2].\n\n**Try:**\n1. sudo systemctl start \
             postgresql\n2) journalctl -u postgresql",
        )
        .unwrap();
        assert_eq!(answer.what, "port 5432 is closed");
        assert_eq!(answer.why, "Postgres is stopped. It crashed at boot [E2].");
        assert_eq!(
            answer.try_these,
            vec![
                "sudo systemctl start postgresql",
                "journalctl -u postgresql"
            ]
        );
    }

    #[test]
    fn prose_without_the_shape_is_not_an_answer() {
        assert_eq!(parse("It is probably a permissions problem."), None);
        assert_eq!(parse("WHAT: something\n"), None);
    }

    #[test]
    fn the_request_names_a_fallback_only_for_models_that_have_one() {
        let prompt = prompt("Ubuntu 24.04", "command: make\nexit status: 2");
        let body = request_body("claude-opus-5-5", &prompt);
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["messages"][0]["content"], prompt.volatile_text());
        assert!(body["system"].as_str().unwrap().contains("WHAT:"));
        let body = request_body("claude-haiku-5-5", &prompt);
        assert!(body.get("fallbacks").is_none());
    }

    #[test]
    fn responses_are_read_for_text_refusals_and_errors() {
        let ok = r#"{"type":"message","stop_reason":"end_turn","content":[
            {"type":"thinking","thinking":"hmm","signature":"x"},
            {"type":"text","text":"WHAT: a\n"},{"type":"text","text":"WHY: b"}]}"#;
        assert_eq!(read_response(ok).unwrap(), "WHAT: a\nWHY: b");

        let refused = r#"{"type":"message","stop_reason":"refusal",
            "stop_details":{"type":"refusal","explanation":"policy"},"content":[]}"#;
        assert!(read_response(refused).unwrap_err().contains("declined"));

        let error =
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert!(read_response(error).unwrap_err().contains("Overloaded"));
    }
}
