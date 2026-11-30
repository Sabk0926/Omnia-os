//! Turning an intent into a composition.
//!
//! Two implementations, behind one trait, for a specific reason: the plumbing
//! and the prompt are separate risks and should fail separately. With a stub
//! planner the whole pipeline runs deterministically, so a failure is a code
//! bug. With the model planner, a failure that the stub does not reproduce is a
//! prompt bug. Tangling the two makes every failure ambiguous.

use std::fmt;

use omnia_model::{ModelClient, Prompt, Tier};
use omnia_parts::{Catalog, Composition};

/// Why a planner produced no composition.
///
/// The two are handled differently, and the difference is the point. A
/// planner that declined has judged the request unsatisfiable with these
/// parts; asking again, with its own refusal as "feedback", only presses it to
/// plan something anyway, which is the failure that matters most. A planner
/// that failed tried and produced nothing usable, and another attempt with the
/// reason in hand is worth making.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    Declined(String),
    Failed(String),
}

impl PlanError {
    pub fn reason(&self) -> &str {
        match self {
            PlanError::Declined(reason) | PlanError::Failed(reason) => reason,
        }
    }
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Declined(reason) => write!(f, "declined: {reason}"),
            PlanError::Failed(reason) => f.write_str(reason),
        }
    }
}

/// How a plan was produced, recorded in provenance.
pub trait Planner {
    /// Produce a composition. `feedback` carries the previous attempt's
    /// rejection, so the planner can correct rather than guess again.
    fn plan(
        &self,
        intent: &str,
        catalog: &Catalog,
        feedback: Option<&str>,
    ) -> Result<Composition, PlanError>;

    /// Identifies the planner in the capability's provenance record.
    fn describe(&self) -> String;
}

/// A deterministic planner that recognises the shapes slice 1 ships parts for.
///
/// Not a mock: it is a real, selectable planner (`--planner=stub`) so the
/// pipeline can be exercised, demonstrated and regression-tested on a machine
/// with no model installed at all. Every capability it produces goes through
/// exactly the same validation, sandboxing, proving and packaging as one the
/// model planned.
#[derive(Debug, Clone, Default)]
pub struct StubPlanner;

impl Planner for StubPlanner {
    fn plan(
        &self,
        intent: &str,
        _catalog: &Catalog,
        _feedback: Option<&str>,
    ) -> Result<Composition, PlanError> {
        let lower = intent.to_lowercase();
        let backup = lower.contains("back up") || lower.contains("backup");
        if !backup {
            return Err(PlanError::Declined(format!(
                "the stub planner only understands backup requests; '{intent}' is not one. \
                 Use --planner=model for anything else."
            )));
        }

        let (source, name) = if lower.contains("document") {
            ("~/Documents", "documents")
        } else {
            ("~/Pictures", "pictures")
        };
        let at = if lower.contains("night") || lower.contains("nightly") {
            "02:00"
        } else {
            "03:00"
        };
        let destination = format!("/var/backups/{name}");

        let json = format!(
            r#"{{"steps":[
                {{"part":"snapshot","args":{{"source":"{source}","destination":"{destination}"}}}},
                {{"part":"schedule","args":{{"at":"{at}"}}}},
                {{"part":"verify-restore","args":{{"archive":"{destination}","original":"{source}"}}}}
            ]}}"#
        );
        Composition::from_json(&json).map_err(PlanError::Failed)
    }

    fn describe(&self) -> String {
        "stub planner (deterministic, no model)".into()
    }
}

/// A plan that arrived already written, from an agent outside the machine.
///
/// The agent is the planner: it read the catalogue and chose parts and
/// arguments itself. Nothing about that is trusted more than a local model's
/// plan. It goes through the same validation, reach derivation and proof.
#[derive(Debug, Clone)]
pub struct SubmittedPlan {
    pub composition: Composition,
    /// Who wrote it, for the provenance record.
    pub author: String,
}

impl Planner for SubmittedPlan {
    fn plan(
        &self,
        _intent: &str,
        _catalog: &Catalog,
        _feedback: Option<&str>,
    ) -> Result<Composition, PlanError> {
        Ok(self.composition.clone())
    }

    fn describe(&self) -> String {
        format!("submitted by {}", self.author)
    }
}

/// Asks the local model for a composition.
pub struct ModelPlanner {
    client: ModelClient,
    tier: Tier,
    system_facts: String,
}

impl ModelPlanner {
    pub fn new(client: ModelClient, tier: Tier, system_facts: String) -> ModelPlanner {
        ModelPlanner {
            client,
            tier,
            system_facts,
        }
    }

    /// Build the prompt, keeping everything reusable in the stable half.
    ///
    /// The catalogue, the rules and the examples are identical on every
    /// request, which is exactly the large block the KV cache should absorb.
    /// Only the request and any retry feedback go in the volatile half.
    ///
    /// The worked examples are chosen not to overlap the frozen eval set
    /// (`eval/cases.toml`): they teach the shape of an answer and where the
    /// line for refusing is, not the answers the eval checks.
    fn build_prompt(&self, intent: &str, catalog: &Catalog, feedback: Option<&str>) -> Prompt {
        let prompt = Prompt::new()
            .stable("System", &self.system_facts)
            .stable("Available parts", &catalog.render_for_prompt())
            .stable("Instructions", INSTRUCTIONS)
            .volatile("Request", intent);

        match feedback {
            Some(feedback) => prompt.volatile(
                "Your previous attempt was rejected",
                &format!("{feedback}\n\nCorrect it, or refuse if the parts cannot do this."),
            ),
            None => prompt,
        }
    }
}

const INSTRUCTIONS: &str = r#"You turn a person's request into a plan made only of the parts listed above, or you refuse.

Answer with one JSON object, in one of two shapes:
  {"steps":[{"part":"NAME","args":{"PARAMETER":"VALUE"}}]}   to build it
  {"refuse":"why, in one sentence"}                          when the parts cannot do it

Refuse when:
- no part does what was asked. Never use a part for a purpose it was not made for.
- the request is a question, or a thing to do once, rather than something the machine should be able to do from now on.
- the request is empty or does not say what is wanted.

When you plan:
- steps run in the order written. schedule runs the steps before it, so it comes after them, never first.
- use each part at most once, and each part's parameters exactly as named above.
- paths are absolute, or start with ~/ for the person's home.
- the person's folders are ~/Pictures (photos and pictures), ~/Documents, ~/Music, ~/Videos and ~/Downloads.
- copy into a directory under /var/backups unless the request names another.
- a plan that copies data is always three steps: snapshot, then schedule (at 02:00 daily when no time was given), then verify-restore, which proves the copy restores.

Examples:

Request: keep a copy of my music every Sunday
{"steps":[{"part":"snapshot","args":{"source":"~/Music","destination":"/var/backups/music"}},{"part":"schedule","args":{"at":"02:00","frequency":"weekly"}},{"part":"verify-restore","args":{"archive":"/var/backups/music","original":"~/Music"}}]}

Request: change my desktop wallpaper every morning
{"refuse":"none of the parts can change desktop settings"}

Request: how much memory does this machine have
{"refuse":"that is a question to answer once, not something to build"}"#;

impl Planner for ModelPlanner {
    fn plan(
        &self,
        intent: &str,
        catalog: &Catalog,
        feedback: Option<&str>,
    ) -> Result<Composition, PlanError> {
        // Nothing to plan from. Not worth a model call, and a model asked
        // anyway might plan a default.
        if intent.trim().is_empty() {
            return Err(PlanError::Declined("nothing was asked".into()));
        }

        let prompt = self.build_prompt(intent, catalog, feedback);
        let completion = self
            .client
            .complete_json(&prompt, &catalog.plan_schema())
            .map_err(|e| PlanError::Failed(e.to_string()))?;

        // A plan cut off at the token limit is not a plan. Saying so beats
        // handing a truncated brace to a JSON parser and reporting a syntax
        // error the model cannot act on.
        if completion.truncated {
            return Err(PlanError::Failed(
                "the plan was cut off at the token limit; it is incomplete".into(),
            ));
        }

        omnia_core::debug!("forge", "plan: {}", completion.stats.describe());
        read_answer(extract_json(&completion.text))
    }

    fn describe(&self) -> String {
        format!("model planner ({} tier)", self.tier)
    }
}

/// A plan, or the model's refusal.
fn read_answer(json: &str) -> Result<Composition, PlanError> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(json) {
        if let Some(reason) = value.get("refuse").and_then(|r| r.as_str()) {
            return Err(PlanError::Declined(reason.trim().to_string()));
        }
    }
    Composition::from_json(json).map_err(PlanError::Failed)
}

/// Pull the JSON object out of a completion.
///
/// Small models wrap JSON in code fences or prose despite instructions. Fishing
/// out the outermost braces costs nothing and removes a whole class of retry.
fn extract_json(text: &str) -> &str {
    let trimmed = text.trim();
    match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if end > start => &trimmed[start..=end],
        _ => trimmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stub_plans_a_backup() {
        let catalog = Catalog::builtin().unwrap();
        let plan = StubPlanner
            .plan("back up my photos every night", &catalog, None)
            .unwrap();
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(plan.steps[0].part, "snapshot");
        assert_eq!(plan.steps[0].args.get("source").unwrap(), "~/Pictures");
        assert_eq!(plan.steps[1].args.get("at").unwrap(), "02:00");
    }

    #[test]
    fn the_stub_refuses_what_it_does_not_understand_and_says_so() {
        let catalog = Catalog::builtin().unwrap();
        let err = StubPlanner
            .plan("set up a web server", &catalog, None)
            .unwrap_err();
        assert!(matches!(err, PlanError::Declined(_)), "{err:?}");
        let err = err.to_string();
        assert!(
            err.contains("--planner=model"),
            "points at the real planner: {err}"
        );
    }

    #[test]
    fn json_is_extracted_from_code_fences_and_prose() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(
            extract_json("Sure! Here you go: {\"a\":1} Hope that helps."),
            "{\"a\":1}"
        );
        assert_eq!(extract_json("{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn the_prompt_keeps_the_catalogue_in_the_cacheable_half() {
        // The catalogue and instructions are identical every request; putting
        // them in the volatile half would re-prefill thousands of tokens.
        let catalog = Catalog::builtin().unwrap();
        let planner = ModelPlanner::new(
            ModelClient::from_config(&omnia_core::Config::builtin().settings.model),
            Tier::Orchestrator,
            "Ubuntu 24.04, aarch64".into(),
        );
        let prompt = planner.build_prompt("back up my photos", &catalog, None);
        assert!(
            prompt.stable_text().contains("snapshot"),
            "catalogue must be cacheable"
        );
        assert!(prompt.volatile_text().contains("back up my photos"));
        assert!(
            !prompt.stable_text().contains("back up my photos"),
            "intent must not be cached"
        );
        assert!(
            prompt.check_stability().is_empty(),
            "no clocks in the cacheable half"
        );
    }

    #[test]
    fn retry_feedback_goes_in_the_volatile_half_only() {
        let catalog = Catalog::builtin().unwrap();
        let planner = ModelPlanner::new(
            ModelClient::from_config(&omnia_core::Config::builtin().settings.model),
            Tier::Orchestrator,
            "Ubuntu 24.04".into(),
        );
        let first = planner.build_prompt("back up photos", &catalog, None);
        let retry = planner.build_prompt(
            "back up photos",
            &catalog,
            Some("no part called 'archive-all'"),
        );
        assert_eq!(
            first.stable_fingerprint(),
            retry.stable_fingerprint(),
            "a retry must not invalidate the cached prefix"
        );
        assert!(retry.volatile_text().contains("archive-all"));
    }

    #[test]
    fn a_refusal_is_read_as_declining_and_a_plan_as_a_plan() {
        assert_eq!(
            read_answer(r#"{"refuse":"no part sends email"}"#),
            Err(PlanError::Declined("no part sends email".into()))
        );
        let plan = read_answer(r#"{"steps":[{"part":"schedule","args":{"at":"02:00"}}]}"#).unwrap();
        assert_eq!(plan.steps[0].part, "schedule");
        assert!(matches!(
            read_answer("{not json"),
            Err(PlanError::Failed(_))
        ));
    }

    #[test]
    fn the_examples_in_the_prompt_are_valid_answers() {
        // An example the catalogue would reject teaches the model to be
        // rejected. Every planned example must resolve; every refusal must
        // read as one.
        let catalog = Catalog::builtin().unwrap();
        let answers: Vec<&str> = INSTRUCTIONS
            .lines()
            .filter(|line| line.starts_with('{'))
            .collect();
        assert_eq!(answers.len(), 3);
        for answer in answers {
            match read_answer(answer) {
                Ok(plan) => {
                    catalog.resolve(&plan).unwrap();
                }
                Err(PlanError::Declined(_)) => {}
                Err(other) => panic!("{answer}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_examples_do_not_overlap_the_frozen_eval_set() {
        let cases = include_str!("../eval/cases.toml");
        for line in INSTRUCTIONS.lines() {
            if let Some(request) = line.strip_prefix("Request: ") {
                assert!(
                    !cases.contains(request),
                    "'{request}' is an eval intent; the score would measure memory"
                );
            }
        }
    }
}
