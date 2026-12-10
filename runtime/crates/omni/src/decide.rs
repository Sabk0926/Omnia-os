//! `omni decide`: the decision model, for anyone's text.
//!
//! The router asks the decision model which route a typed line takes; this
//! asks it whatever a person or a script wants, among options they give:
//!
//! ```text
//! omni decide "charged twice and nobody replied" --choose billing,shipping,technical
//! journalctl -p err -n 50 -o cat | omni decide --each-line --choose disk,network,memory,other
//! ```
//!
//! It prints the option that fits best and how sure the model is. Below
//! `--min-confidence` it prints "unsure" and exits 3, so a script can ask a
//! person instead. The model reads at most 512 tokens of text, question and
//! options together, and llama.cpp cuts a longer request without saying so:
//! this says so.

use std::io::{BufRead as _, Read as _};

use omnia_core::config::Config;
use omnia_core::{Error, Result};
use omnia_model::decisions::{Decided, Question};
use omnia_model::DecisionClient;
use serde_json::json;

use crate::args::Decide;

const QUESTION: &str = "Which of these fits best?";

/// What Laya reads at most. A request that comes to this many tokens was
/// cut to it.
const MODEL_TOKENS: u64 = 512;

/// The exit status when the model was not sure enough.
pub const UNSURE: i32 = 3;

pub fn run(decide: &Decide, json: bool) -> Result<i32> {
    let config = Config::load(true)?;
    let client = crate::router::decision_client(&config.settings);
    if !client.reachable() {
        return Err(Error::BackendUnavailable {
            message: format!(
                "the decision model is not answering at {}. Fetch it with: sudo omnia-modeld \
                 fetch decisions",
                client.socket().display()
            ),
        });
    }
    let question = Question {
        instructions: decide
            .question
            .clone()
            .unwrap_or_else(|| QUESTION.to_string()),
        options: decide.options.clone(),
    };
    let bar = f64::from(decide.min_confidence) / 1000.0;

    if decide.each_line {
        let mut warned = false;
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| Error::io("reading stdin", e))?;
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let answer = ask(&client, text, &question)?;
            if !warned && answer.input_tokens >= MODEL_TOKENS {
                warn_cut();
                warned = true;
            }
            print(&Answer::read(&answer, bar), Some(text), json);
        }
        return Ok(0);
    }

    let text = if decide.text.is_empty() {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| Error::io("reading stdin", e))?;
        text
    } else {
        decide.text.join(" ")
    };
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::config(
            "nothing to decide about: give the text, or pipe it in",
        ));
    }
    let decided = ask(&client, text, &question)?;
    if decided.input_tokens >= MODEL_TOKENS {
        warn_cut();
    }
    let answer = Answer::read(&decided, bar);
    print(&answer, None, json);
    Ok(if answer.unsure { UNSURE } else { 0 })
}

fn ask(client: &DecisionClient, text: &str, question: &Question) -> Result<Decided> {
    client
        .decide(text, &[("answer", question)])
        .map_err(|e| Error::BackendUnavailable {
            message: e.to_string(),
        })
}

fn warn_cut() {
    eprintln!(
        "omni decide: the text, question and options came to {MODEL_TOKENS} tokens, the most \
         the decision model reads, so the rest was not read. Shorten them."
    );
}

/// One decision, as printed.
#[derive(Debug, PartialEq)]
struct Answer {
    choice: String,
    confidence: f64,
    probabilities: Vec<(String, f64)>,
    unsure: bool,
    input_tokens: u64,
}

impl Answer {
    fn read(decided: &Decided, bar: f64) -> Answer {
        let answer = &decided.answers["answer"];
        let mut probabilities: Vec<(String, f64)> = answer
            .probabilities
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        probabilities.sort_by(|a, b| b.1.total_cmp(&a.1));
        Answer {
            choice: answer.choice.clone(),
            confidence: answer.confidence,
            probabilities,
            unsure: answer.confidence < bar,
            input_tokens: decided.input_tokens,
        }
    }

    /// The choice, or "unsure" below the bar.
    fn said(&self) -> &str {
        if self.unsure {
            "unsure"
        } else {
            &self.choice
        }
    }
}

/// A tab between the answer, its confidence and, for --each-line, the line:
/// easy to read, and to cut.
fn print(answer: &Answer, line: Option<&str>, json: bool) {
    if json {
        let mut value = json!({
            "choice": answer.choice,
            "unsure": answer.unsure,
            "confidence": answer.confidence,
            "probabilities": answer.probabilities.iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect::<serde_json::Map<_, _>>(),
            "input_tokens": answer.input_tokens,
        });
        if let Some(line) = line {
            value["text"] = json!(line);
        }
        println!("{value}");
        return;
    }
    match line {
        Some(line) => println!("{}\t{:.2}\t{line}", answer.said(), answer.confidence),
        None => println!("{}\t{:.2}", answer.said(), answer.confidence),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_model::decisions::{parse, Question};

    fn decided(confidence: f64, tokens: u64) -> Decided {
        let question = Question {
            instructions: QUESTION.into(),
            options: vec![("billing".into(), None), ("shipping".into(), None)],
        };
        let response = json!({
            "answers": {"answer": {
                "type": "choice",
                "choice": "billing",
                "probabilities": {"billing": 0.7, "shipping": 0.3},
                "confidence": confidence,
            }},
            "usage": {"input_tokens": tokens},
        });
        parse(&response, &[("answer", &question)]).unwrap()
    }

    #[test]
    fn below_the_bar_it_says_unsure() {
        let sure = Answer::read(&decided(0.6, 40), 0.5);
        assert!(!sure.unsure);
        assert_eq!(sure.said(), "billing");
        assert_eq!(sure.probabilities[0], ("billing".to_string(), 0.7));
        let unsure = Answer::read(&decided(0.4, 40), 0.5);
        assert!(unsure.unsure);
        assert_eq!(unsure.said(), "unsure");
        // No bar: never unsure.
        assert!(!Answer::read(&decided(0.0, 40), 0.0).unsure);
    }
}
