//! `omni eval router`: score the router on its frozen set.
//!
//! The rules' half is checked by the unit tests on every build. This runs
//! the whole router, the local model included, against the same machine the
//! tests use, and reports three numbers: how many lines went where they
//! should, how many the rules settled without the model, and -- the one to
//! watch -- how many were offered as an action nobody asked for. Every
//! action still needs a yes before it runs, but offering one unasked is the
//! router's most expensive mistake.
//!
//! `--decider decisions` puts the decision model where the language model
//! was, on the same lines, so the two can be compared before `[router]
//! decider` is changed.

use omnia_core::config::Config;
use omnia_core::{Error, Result};
use omnia_model::ModelClient;
use serde::Deserialize;
use serde_json::json;

use crate::actions::Fake;

use super::{decide, decision_client, By, Route, Second};

const CASES: &str = include_str!("cases.toml");

#[derive(Debug, Deserialize)]
pub struct Cases {
    #[serde(rename = "case")]
    pub cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
pub struct Case {
    pub line: String,
    pub route: String,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub argument: Option<String>,
    #[serde(default)]
    pub accept: Vec<String>,
    pub system: u8,
    /// Scored apart, and never tuned on.
    #[serde(default)]
    pub held_out: bool,
}

pub fn cases() -> Vec<Case> {
    toml::from_str::<Cases>(CASES)
        .expect("the frozen routing set parses")
        .cases
}

/// A route as the set writes it: `question`, or an action's id.
pub fn label(route: Option<&Route>) -> (String, Option<String>) {
    match route {
        None => ("not_mine".into(), None),
        Some(Route::Question) => ("question".into(), None),
        Some(Route::Build) => ("build".into(), None),
        Some(Route::Refused(_)) => ("refused".into(), None),
        Some(Route::Unsure) => ("unsure".into(), None),
        Some(Route::Action(a)) => (a.kind.id().into(), a.arg.clone()),
    }
}

impl Case {
    pub fn words(&self) -> Vec<String> {
        self.line.split_whitespace().map(str::to_string).collect()
    }

    /// Is this answer right for this case?
    pub fn accepts(&self, route: Option<&Route>) -> bool {
        let (got, argument) = label(route);
        let expected = self.action.clone().unwrap_or_else(|| self.route.clone());
        if got == expected {
            return self.argument.is_none() || argument == self.argument;
        }
        self.accept.contains(&got)
    }

    fn expects_action(&self) -> bool {
        self.route == "action" || self.accept.iter().any(|a| a.contains('.'))
    }
}

pub fn run(json_out: bool, decider: Option<&str>) -> Result<i32> {
    let config = Config::load(true)?;
    let settings = &config.settings;
    let decider = decider.unwrap_or(settings.router.decider.as_str());
    let client = ModelClient::from_config(&settings.model);
    let decisions = decision_client(settings);
    let second = if decider == "decisions" {
        if !decisions.reachable() {
            return Err(Error::BackendUnavailable {
                message: format!(
                    "the decision model is not answering at {}. Fetch it with: sudo \
                     omnia-modeld fetch decisions",
                    decisions.socket().display()
                ),
            });
        }
        Second::Decisions(
            &decisions,
            super::decisions::Bars::from_config(&settings.router),
        )
    } else {
        if !client.reachable() {
            return Err(Error::BackendUnavailable {
                message: format!(
                    "nothing is answering at {}, and the router's second system is the local \
                     model. The rules alone are checked by the unit tests",
                    settings.model.base_url()
                ),
            });
        }
        Second::Model(&client)
    };
    let machine = Fake::typical();
    let cases = cases();
    let mut right = 0;
    let mut by_rules = 0;
    let mut unasked = 0;
    let mut model_cases = 0;
    let mut model_right = 0;
    let mut held_out = 0;
    let mut held_out_right = 0;
    let mut misses = Vec::new();
    let mut second_time = std::time::Duration::ZERO;
    for case in &cases {
        let started = std::time::Instant::now();
        let decided = decide(&case.words(), &machine, Some(&second));
        if matches!(decided, Some((_, By::Model | By::Decisions | By::Fallback))) {
            second_time += started.elapsed();
        }
        let route = decided.as_ref().map(|(r, _)| r);
        if decided.as_ref().map(|(_, by)| *by) == Some(By::Rules) || decided.is_none() {
            by_rules += 1;
        }
        if case.system == 2 {
            model_cases += 1;
        }
        if case.held_out {
            held_out += 1;
        }
        if case.accepts(route) {
            right += 1;
            if case.system == 2 {
                model_right += 1;
            }
            if case.held_out {
                held_out_right += 1;
            }
        } else {
            let (got, argument) = label(route);
            if matches!(route, Some(Route::Action(_))) && !case.expects_action() {
                unasked += 1;
            }
            misses.push((case.line.clone(), got, argument));
        }
    }
    if json_out {
        println!(
            "{}",
            json!({
                "decider": decider,
                "cases": cases.len(),
                "right": right,
                "settled_by_rules": by_rules,
                "model_cases": model_cases,
                "model_right": model_right,
                "held_out": held_out,
                "held_out_right": held_out_right,
                "unasked_actions": unasked,
                "decider_ms": second_time.as_millis() as u64,
                "misses": misses.iter().map(|(l, g, a)| json!({"line": l, "got": g, "argument": a})).collect::<Vec<_>>(),
            })
        );
    } else {
        let who = if decider == "decisions" {
            "the decision model"
        } else {
            "the model"
        };
        let left = cases.len() - by_rules;
        println!(
            "{right} of {} routed right · {by_rules} settled by the rules alone · {who} got \
             {model_right} of the {model_cases} left to it ({held_out_right} of the {held_out} \
             held out), in {} ms for {left} lines · {unasked} unasked actions\n",
            cases.len(),
            second_time.as_millis()
        );
        for (line, got, argument) in &misses {
            println!(
                "  miss  {line:<42} → {got}{}",
                argument
                    .as_ref()
                    .map(|a| format!(" {a}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(if unasked == 0 { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::super::rules;
    use super::*;

    #[test]
    fn the_rules_settle_every_case_marked_for_them() {
        let machine = Fake::typical();
        let mut wrong = Vec::new();
        for case in cases().iter().filter(|c| c.system == 1) {
            let route = match rules::decide(&case.words(), &machine) {
                None => None,
                Some(rules::Rule::Settled(route)) => Some(route),
                Some(rules::Rule::Unclear { .. }) => {
                    wrong.push(format!("{}: unclear to the rules", case.line));
                    continue;
                }
            };
            if !case.accepts(route.as_ref()) {
                let (got, argument) = label(route.as_ref());
                wrong.push(format!("{}: got {got} {argument:?}", case.line));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn the_rules_know_their_limits() {
        // A line marked for the model must reach it, not be settled wrongly
        // by a rule that thinks it knows.
        let machine = Fake::typical();
        for case in cases().iter().filter(|c| c.system == 2) {
            assert!(
                matches!(
                    rules::decide(&case.words(), &machine),
                    Some(rules::Rule::Unclear { .. })
                ),
                "{}",
                case.line
            );
        }
    }

    #[test]
    fn the_set_is_large_enough_to_mean_something() {
        let cases = cases();
        assert!(cases.len() >= 40, "{}", cases.len());
        for route in ["not_mine", "question", "build", "action", "refused"] {
            assert!(cases.iter().any(|c| c.route == route), "no {route} case");
        }
        assert!(cases.iter().filter(|c| c.system == 2).count() >= 60);
    }

    #[test]
    fn a_held_out_part_is_kept_for_the_second_system() {
        let cases = cases();
        let held: Vec<_> = cases.iter().filter(|c| c.held_out).collect();
        assert!(held.len() >= 25, "{}", held.len());
        assert!(held.iter().all(|c| c.system == 2), "only the unclear lines");
        assert!(held.iter().any(|c| c.route == "action"));
        assert!(held.iter().any(|c| c.route == "question"));
        // Every line once: a line in both halves would leak.
        let mut lines: Vec<&str> = cases.iter().map(|c| c.line.as_str()).collect();
        lines.sort_unstable();
        let before = lines.len();
        lines.dedup();
        assert_eq!(lines.len(), before, "a line appears twice");
    }
}
