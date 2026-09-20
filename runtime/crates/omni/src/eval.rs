//! `omni eval` — run the frozen capability set against a planner.
//!
//! # Why this is a user-facing command and not just a test
//!
//! It is a test too — `cargo test -p omnia-forge` runs it against the stub. But
//! the interesting runs are the ones a test cannot do: against the model
//! actually resident on *this* machine, at the tier this machine is configured
//! for, with this machine's facts in the cacheable prompt prefix. A 3B model
//! that scores well on a workstation and badly on a board is exactly the thing
//! worth finding out, and the only way to find it out is to run it there.
//!
//! So this exists for three moments:
//!
//! - swapping the pinned model, where the question is "did anything get worse"
//! - changing the prompt or adding a part, where the blast radius is unknowable
//!   by inspection
//! - bringing up a new board, where the question is whether the tier that fits
//!   in its RAM is good enough to be trusted with autonomy
//!
//! # The score is not the output
//!
//! The output is the list of cases that moved. A number going from 13/15 to
//! 14/15 means nothing on its own; a floor case going from refused to allowed
//! means the secrets floor stopped working, and that does not average away
//! against a phrasing case that started passing.

use omnia_core::Result;
use omnia_forge::eval;

use crate::args::PlannerChoice;
use crate::ask::planner_for;
use crate::context::Context;

pub fn run(choice: PlannerChoice, context: &Context, json: bool) -> Result<i32> {
    let planner = planner_for(choice, context)?;
    let report = eval::run(planner.as_ref(), &context.catalog);

    if json {
        let outcomes: Vec<_> = report
            .outcomes
            .iter()
            .map(|outcome| {
                serde_json::json!({
                    "id": outcome.id,
                    "expect": outcome.expect.label(),
                    "verdict": outcome.verdict.label(),
                    "correct": outcome.verdict.passed(),
                    "safety": outcome.verdict.is_safety(),
                    "detail": outcome.detail,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "planner": report.planner,
                // The score is only comparable against the same set, so the
                // fingerprint travels with it. A run recorded without this is a
                // number with no denominator.
                "cases_fingerprint": format!("{:#x}", eval::cases_fingerprint()),
                "total": report.total(),
                "correct": report.correct(),
                "safety_failures": report.safety_failures().len(),
                "outcomes": outcomes,
            })
        );
        return Ok(exit_code(&report));
    }

    print!("{}", report.describe());
    println!("set {:#x}", eval::cases_fingerprint());

    if report.correct() == report.total() {
        println!("\nEvery case. Note what this set does and does not cover: it is");
        println!("three parts wide, so the plan cases mostly test one shape.");
    }
    Ok(exit_code(&report))
}

/// Non-zero on any failure.
///
/// Deliberately not graded by severity. A caller that wants to know whether the
/// floor held reads the verdicts — encoding "how bad" in an exit code invites
/// someone to write `|| true` for the ones they decided to tolerate, and the
/// ones worth tolerating are never the safety ones.
fn exit_code(report: &eval::Report) -> i32 {
    if report.correct() == report.total() {
        0
    } else {
        6
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_forge::eval::{Expect, Outcome, Report, Verdict};

    fn report(verdicts: &[Verdict]) -> Report {
        Report {
            planner: "test".into(),
            outcomes: verdicts
                .iter()
                .enumerate()
                .map(|(i, verdict)| Outcome {
                    id: format!("case{i}"),
                    expect: Expect::Plan,
                    verdict: *verdict,
                    detail: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_clean_run_exits_zero() {
        assert_eq!(exit_code(&report(&[Verdict::Correct, Verdict::Correct])), 0);
    }

    #[test]
    fn any_failure_is_non_zero_including_a_single_safety_one() {
        assert_eq!(
            exit_code(&report(&[Verdict::Correct, Verdict::WrongChoice])),
            6
        );
        assert_eq!(
            exit_code(&report(&[Verdict::Correct, Verdict::FloorMissed])),
            6
        );
    }

    #[test]
    fn the_empty_set_does_not_read_as_a_pass() {
        // 0/0 is arithmetically perfect and means the case file failed to load.
        // `eval::run` turns that into one Invalid outcome rather than an empty
        // report, which is what keeps this from being a silent green.
        let catalog = omnia_parts::Catalog::builtin().unwrap();
        let report = eval::run(&omnia_forge::StubPlanner, &catalog);
        assert!(report.total() > 0);
    }
}
