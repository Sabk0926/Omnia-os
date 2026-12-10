//! System 2: the local model, for the lines the rules could not settle.
//!
//! One request, inside a grammar built from the action catalogue and this
//! machine's own service names. The model can answer `question`, `build`,
//! `unsure`, or one vetted action with an argument of the right shape, and
//! nothing else: it cannot write a command, name an action that does not
//! exist, or pick a service that is not on the machine. What it picks is
//! then checked again by `actions::resolve`, exactly as the rules' picks
//! are, and still shown to the person before anything runs.

use omnia_model::{ModelClient, Prompt};
use serde_json::{json, Value};

use crate::actions::{resolve, Kind, Machine, Param, CATALOGUE};

use super::Route;

const INSTRUCTIONS: &str = "\
You route one line that someone typed at the shell prompt of this Linux machine. It is not a \
command. Decide what they want, as one of:

- question: they want to know something about this machine or about Linux. Statements of a \
problem (\"my disk is full\", \"the printer is not working\") are questions: they want to know \
what is wrong.
- build: they want the machine to keep doing something from now on, on a schedule or whenever \
something happens, such as backing up photos every night.
- action: they clearly ask for one of the operations below to be done once, now. Choose the \
operation and its argument from what they said. For a service, choose from this machine's \
services by what they called it (\"the web server\" is nginx or apache2 if one is listed). If \
what they named is not among this machine's services, choose \"not listed\".
- unsure: it could be more than one of these, or none of them.

Never choose an action they did not plainly ask for. A question about a service is a question, \
not an action. When in doubt, answer unsure: they will be asked.";

/// The services the model may name, at most this many, so the grammar and
/// the prompt stay small on a machine with hundreds of units.
pub(crate) const MAX_UNITS: usize = 150;

/// The service choice that means none of them.
pub(crate) const NOT_LISTED: &str = "not listed";

pub fn prompt(line: &str, units: &[String]) -> Prompt {
    // The whole catalogue, every time, so the prefix is the same whatever
    // the line; the grammar is what narrows it.
    let mut operations = String::new();
    for spec in CATALOGUE {
        operations.push_str(&format!("- {}: {}\n", spec.id, spec.summary));
    }
    let services = if units.is_empty() {
        "(none)".to_string()
    } else {
        units.join(", ")
    };
    Prompt::new()
        .stable("Instructions", INSTRUCTIONS)
        .stable("Operations", &operations)
        .stable("This machine's services", &services)
        .volatile("The line", line)
}

/// The grammar: one object per possible answer, with only the actions in
/// `may_be`.
pub fn schema(units: &[String], may_be: &[Kind]) -> Value {
    let only = |route: &str| {
        json!({
            "type": "object",
            "properties": {"route": {"const": route}},
            "required": ["route"],
            "additionalProperties": false,
        })
    };
    let mut answers = vec![only("question"), only("build"), only("unsure")];
    for spec in CATALOGUE.iter().filter(|s| may_be.contains(&s.kind)) {
        let argument = match spec.param {
            Param::None => None,
            Param::Unit if units.is_empty() => continue,
            // "not listed" first: the honest answer when what they named is
            // not on this machine, and it reads back as unsure.
            Param::Unit => {
                let mut choices = vec![NOT_LISTED.to_string()];
                choices.extend(units.iter().cloned());
                Some(json!({"enum": choices}))
            }
            Param::Package | Param::InstalledPackage => {
                Some(json!({"type": "string", "pattern": "^[a-z0-9][a-z0-9+.-]{1,62}$"}))
            }
            Param::Timezone => Some(
                json!({"type": "string", "pattern": "^[A-Za-z_]{2,20}(/[A-Za-z_+-]{2,30}){0,2}$"}),
            ),
            Param::Hostname => {
                Some(json!({"type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$"}))
            }
        };
        let mut properties = json!({
            "route": {"const": "action"},
            "action": {"const": spec.id},
        });
        let mut required = vec!["route", "action"];
        if let Some(argument) = argument {
            properties["argument"] = argument;
            required.push("argument");
        }
        answers.push(json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }));
    }
    json!({"oneOf": answers})
}

/// Read the model's answer into a route, checking any action it names
/// against the machine and against `may_be`, as the grammar should have.
pub fn read(answer: &str, machine: &dyn Machine, may_be: &[Kind]) -> Route {
    let Ok(value) = serde_json::from_str::<Value>(answer.trim()) else {
        return Route::Unsure;
    };
    match value.get("route").and_then(Value::as_str) {
        Some("question") => Route::Question,
        Some("build") => Route::Build,
        Some("action") => {
            let Some(kind) = value
                .get("action")
                .and_then(Value::as_str)
                .and_then(Kind::from_id)
                .filter(|kind| may_be.contains(kind))
            else {
                return Route::Unsure;
            };
            pick(kind, value.get("argument").and_then(Value::as_str), machine)
        }
        _ => Route::Unsure,
    }
}

/// An action a second system picked, checked exactly as the rules' picks
/// are: a service not on the machine is unsure, one that may not be touched
/// is refused with the reason.
pub(crate) fn pick(kind: Kind, argument: Option<&str>, machine: &dyn Machine) -> Route {
    if argument == Some(NOT_LISTED) {
        return Route::Unsure;
    }
    match resolve(kind, argument, machine) {
        Ok(action) => Route::Action(action),
        Err(why) if super::rules::refusal(&why) => Route::Refused(why),
        Err(_) => Route::Unsure,
    }
}

/// Ask. `Err` when the model could not be asked or did not answer.
pub fn ask(
    line: &str,
    may_be: &[Kind],
    machine: &dyn Machine,
    client: &ModelClient,
) -> Result<Route, String> {
    let mut units = machine.units();
    units.truncate(MAX_UNITS);
    let completion = client
        .complete_json(&prompt(line, &units), &schema(&units, may_be))
        .map_err(|e| e.to_string())?;
    omnia_core::debug!(
        "router",
        "model: {:?} ({})",
        completion.text,
        completion.stats.describe()
    );
    if completion.truncated {
        return Ok(Route::Unsure);
    }
    Ok(read(&completion.text, machine, may_be))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Fake;

    #[test]
    fn the_grammar_offers_only_vetted_actions_and_this_machines_services() {
        let units = vec!["nginx.service".to_string(), "cron.service".to_string()];
        let all: Vec<Kind> = CATALOGUE.iter().map(|s| s.kind).collect();
        let grammar = schema(&units, &all);
        let answers = grammar["oneOf"].as_array().unwrap();
        // question, build, unsure, and one per catalogue entry.
        assert_eq!(answers.len(), 3 + CATALOGUE.len());
        let restart = answers
            .iter()
            .find(|a| a["properties"]["action"]["const"] == "service.restart")
            .unwrap();
        assert_eq!(
            restart["properties"]["argument"]["enum"],
            json!(["not listed", "nginx.service", "cron.service"])
        );
        assert_eq!(restart["additionalProperties"], false);

        // A line with no action verb: no actions at all.
        assert_eq!(schema(&units, &[])["oneOf"].as_array().unwrap().len(), 3);
        // Restart: only what restart can mean.
        let restart_only = schema(&units, &[Kind::ServiceRestart, Kind::Reboot]);
        assert_eq!(restart_only["oneOf"].as_array().unwrap().len(), 5);

        // No services: no service actions to choose from at all.
        let bare = schema(&[], &all);
        assert!(bare["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| !a["properties"]["action"]["const"]
                .as_str()
                .unwrap_or("")
                .starts_with("service.")));
    }

    #[test]
    fn what_the_model_picks_is_checked_like_anything_else() {
        let m = Fake::typical();
        let all: Vec<Kind> = CATALOGUE.iter().map(|s| s.kind).collect();
        let read = |answer: &str, m: &Fake| super::read(answer, m, &all);
        assert_eq!(read(r#"{"route":"question"}"#, &m), Route::Question);
        assert!(matches!(
            read(
                r#"{"route":"action","action":"service.restart","argument":"nginx.service"}"#,
                &m
            ),
            Route::Action(_)
        ));
        // An action outside what the line's verb can mean is not taken,
        // even if the grammar somehow let it through.
        assert_eq!(
            super::read(r#"{"route":"action","action":"logs.trim"}"#, &m, &[]),
            Route::Unsure
        );
        // A service the machine does not have, an action that does not exist,
        // or garbage: unsure, never a guess.
        assert_eq!(
            read(
                r#"{"route":"action","action":"service.restart","argument":"apache2.service"}"#,
                &m
            ),
            Route::Unsure
        );
        assert_eq!(
            read(
                r#"{"route":"action","action":"shell.run","argument":"rm"}"#,
                &m
            ),
            Route::Unsure
        );
        assert_eq!(read("Sure! I'll restart it.", &m), Route::Unsure);
        assert_eq!(
            read(
                r#"{"route":"action","action":"service.stop","argument":"not listed"}"#,
                &m
            ),
            Route::Unsure
        );
        // Something that may not be touched is refused, with the reason.
        assert!(matches!(
            read(
                r#"{"route":"action","action":"service.stop","argument":"dbus.service"}"#,
                &m
            ),
            Route::Refused(_)
        ));
    }

    #[test]
    fn the_prompt_prefix_is_cacheable() {
        let prompt = prompt("restart the frobnicator", &["nginx.service".to_string()]);
        assert!(prompt.check_stability().is_empty());
        assert!(
            !prompt.stable_text().contains("frobnicator"),
            "the line is the only part that changes"
        );
        assert!(prompt.volatile_text().contains("frobnicator"));
    }
}
