//! The decision model: a classifier, asked through `POST /v1/systemone`.
//!
//! A language model writes an answer; a decision model is handed the answers
//! and says which one fits, with a probability for each. That is the shape of
//! most of what Omnia decides on its own: which route a typed line takes,
//! whether to act or ask. It cannot invent an answer, and it says how sure it
//! is, so a caller can ask the person when it is not.
//!
//! llama.cpp serves it, the same release that serves the tiers, on a unix
//! socket of its own (`omnia-decisions.service`). The request is TypeSafe's
//! public decision contract, so the model behind it can change without this
//! client changing. Only `choice` questions are asked: the Laya model card
//! warns that its yes-or-no head can follow its own labels rather than the
//! question, and a two-option choice asks the same thing reliably.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use omnia_http::{Client as Http, HttpError};
use serde_json::{json, Map, Value};

use crate::client::ModelError;

/// The most options one question may have: llama.cpp's limit for Laya.
pub const MAX_OPTIONS: usize = 255;

/// One question: which of these options fits the state?
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub instructions: String,
    /// Each option, and what it means. The model reads both.
    pub options: Vec<(String, Option<String>)>,
}

/// The model's answer to one question.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// The option with the highest probability.
    pub choice: String,
    /// Every option's probability; they sum to 1. Scaled by temperatures in
    /// the model file, which were fitted on someone else's data: read them as
    /// an order, not as odds.
    pub probabilities: BTreeMap<String, f64>,
    /// 0 when every option is equally likely, 1 when one has it all.
    pub confidence: f64,
}

/// All the answers to one request.
#[derive(Debug, Clone, PartialEq)]
pub struct Decided {
    pub answers: BTreeMap<String, Choice>,
    pub input_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct DecisionClient {
    http: Http,
    socket: PathBuf,
}

impl DecisionClient {
    pub fn unix(socket: impl Into<PathBuf>, timeout: Duration) -> DecisionClient {
        let socket = socket.into();
        DecisionClient {
            http: Http::unix(&socket, timeout),
            socket,
        }
    }

    /// Is the server listening?
    pub fn reachable(&self) -> bool {
        self.http.reachable()
    }

    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Ask every question about `state`, in one request. The questions are
    /// answered independently of each other.
    pub fn decide(
        &self,
        state: &str,
        questions: &[(&str, &Question)],
    ) -> Result<Decided, ModelError> {
        let body = request(state, questions)?;
        let response = self
            .http
            .post_json("/v1/systemone", &body.to_string())
            .map_err(|e| match e {
                HttpError::Status { code: 501, .. } => ModelError::Protocol(format!(
                    "the model at {} is not a decision model",
                    self.socket.display()
                )),
                other => ModelError::from(other),
            })?;
        let value: Value = serde_json::from_str(&response.body)
            .map_err(|e| ModelError::Protocol(format!("not JSON: {e}")))?;
        parse(&value, questions)
    }
}

/// The request body. Refuses what the server would refuse, before sending it.
pub fn request(state: &str, questions: &[(&str, &Question)]) -> Result<Value, ModelError> {
    let mut asked = Map::new();
    for (id, question) in questions {
        let count = question.options.len();
        if !(2..=MAX_OPTIONS).contains(&count) {
            return Err(ModelError::Protocol(format!(
                "question {id} has {count} options; a decision needs 2 to {MAX_OPTIONS}"
            )));
        }
        let mut criteria = Map::new();
        for (option, meaning) in &question.options {
            if criteria
                .insert(
                    option.clone(),
                    meaning.clone().map_or(Value::Null, Value::from),
                )
                .is_some()
            {
                return Err(ModelError::Protocol(format!(
                    "question {id} offers {option:?} twice"
                )));
            }
        }
        asked.insert(
            id.to_string(),
            json!({
                "type": "choice",
                "instructions": question.instructions,
                "criteria": criteria,
            }),
        );
    }
    Ok(json!({"state": state, "questions": asked}))
}

/// Read the answers, and check each is one of the options that was offered.
pub fn parse(value: &Value, questions: &[(&str, &Question)]) -> Result<Decided, ModelError> {
    let bad = |what: String| ModelError::Protocol(what);
    let answers = value
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("no answers".into()))?;
    let mut decided = BTreeMap::new();
    for (id, question) in questions {
        let answer = answers
            .get(*id)
            .ok_or_else(|| bad(format!("question {id} was not answered")))?;
        let choice = answer
            .get("choice")
            .and_then(Value::as_str)
            .ok_or_else(|| bad(format!("question {id}: no choice")))?;
        if !question.options.iter().any(|(option, _)| option == choice) {
            return Err(bad(format!(
                "question {id}: {choice:?} is not one of the options"
            )));
        }
        let probabilities = answer
            .get("probabilities")
            .and_then(Value::as_object)
            .map(|p| {
                p.iter()
                    .filter_map(|(k, v)| v.as_f64().map(|v| (k.clone(), v)))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let confidence = answer
            .get("confidence")
            .and_then(Value::as_f64)
            .ok_or_else(|| bad(format!("question {id}: no confidence")))?;
        decided.insert(
            id.to_string(),
            Choice {
                choice: choice.to_string(),
                probabilities,
                confidence,
            },
        );
    }
    let input_tokens = value
        .pointer("/usage/input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok(Decided {
        answers: decided,
        input_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> Question {
        Question {
            instructions: "Which team should handle this?".into(),
            options: vec![
                ("billing".into(), Some("payments and refunds".into())),
                ("shipping".into(), None),
            ],
        }
    }

    #[test]
    fn the_request_is_typesafes_contract() {
        let q = route();
        let body = request("charged twice", &[("route", &q)]).unwrap();
        assert_eq!(
            body,
            json!({
                "state": "charged twice",
                "questions": {"route": {
                    "type": "choice",
                    "instructions": "Which team should handle this?",
                    "criteria": {"billing": "payments and refunds", "shipping": null},
                }},
            })
        );
    }

    #[test]
    fn a_question_the_server_would_refuse_is_never_sent() {
        let one = Question {
            instructions: "?".into(),
            options: vec![("only".into(), None)],
        };
        assert!(request("s", &[("q", &one)]).is_err());
        let twice = Question {
            instructions: "?".into(),
            options: vec![("a".into(), None), ("a".into(), Some("again".into()))],
        };
        assert!(request("s", &[("q", &twice)]).is_err());
        let many = Question {
            instructions: "?".into(),
            options: (0..=MAX_OPTIONS).map(|i| (i.to_string(), None)).collect(),
        };
        assert!(request("s", &[("q", &many)]).is_err());
    }

    #[test]
    fn answers_are_read_and_checked_against_what_was_offered() {
        let q = route();
        let response = json!({
            "model": "laya",
            "answers": {"route": {
                "type": "choice",
                "choice": "billing",
                "probabilities": {"billing": 0.9, "shipping": 0.1},
                "confidence": 0.53,
            }},
            "usage": {"input_tokens": 42, "output_tokens": 0},
        });
        let decided = parse(&response, &[("route", &q)]).unwrap();
        assert_eq!(decided.input_tokens, 42);
        let answer = &decided.answers["route"];
        assert_eq!(answer.choice, "billing");
        assert_eq!(answer.probabilities["shipping"], 0.1);
        assert_eq!(answer.confidence, 0.53);

        let invented = json!({"answers": {"route": {"choice": "legal", "confidence": 1.0}}});
        assert!(parse(&invented, &[("route", &q)]).is_err());
        let missing = json!({"answers": {}});
        assert!(parse(&missing, &[("route", &q)]).is_err());
    }
}
