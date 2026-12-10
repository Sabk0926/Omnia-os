//! System 2 by the decision model: the router's unclear lines, as choices.
//!
//! The same answers the language model is held to by its grammar (question,
//! build, or one vetted action the line's verb can mean, on one of this
//! machine's services) are offered to the decision model as the options of
//! a `choice` question. It cannot answer outside them, and it says how sure
//! it is: below `[router] min_confidence` the line is `unsure`, and the
//! person is asked, as the language model's "unsure" asks them.
//!
//! Two questions at most, in one request: which route, and, when a service
//! action is among the options, which service. A free-text argument (a
//! package, a timezone, a host name) cannot be picked from a list, so an
//! action that needs one is answered as unsure; the person can say it again
//! in a form the rules settle.

use omnia_model::decisions::Question;
use omnia_model::DecisionClient;

use crate::actions::{Kind, Machine, Param, CATALOGUE};

use super::model::{pick, MAX_UNITS, NOT_LISTED};
use super::Route;

const ROUTE: &str = "What does the person who typed this line at the shell prompt of a \
Linux machine want? It is not a command.";

const SERVICE: &str = "Which of this machine's services did they mean?";

/// The routes the language model's instructions describe, in the words the
/// decision model reads.
fn routes(may_be: &[Kind], units: &[String]) -> Question {
    let mut options = vec![
        (
            "question".to_string(),
            Some(
                "to know something about this machine or about Linux; a statement of a \
                 problem, like \"my disk is full\", asks what is wrong"
                    .to_string(),
            ),
        ),
        (
            "build".to_string(),
            Some(
                "the machine to keep doing something from now on, on a schedule or \
                 whenever something happens"
                    .to_string(),
            ),
        ),
    ];
    for spec in CATALOGUE.iter().filter(|s| may_be.contains(&s.kind)) {
        if spec.param == Param::Unit && units.is_empty() {
            continue;
        }
        options.push((
            spec.id.to_string(),
            Some(format!("{}, once, now", spec.summary)),
        ));
    }
    Question {
        instructions: ROUTE.into(),
        options,
    }
}

fn services(units: &[String]) -> Question {
    let mut options = vec![(
        NOT_LISTED.to_string(),
        Some("none of these services".to_string()),
    )];
    options.extend(units.iter().map(|unit| (unit.clone(), None)));
    Question {
        instructions: SERVICE.into(),
        options,
    }
}

/// The questions for one line: the route, and the service when a service
/// action is among the routes.
pub fn questions(may_be: &[Kind], units: &[String]) -> (Question, Option<Question>) {
    let route = routes(may_be, units);
    let wants_unit = CATALOGUE
        .iter()
        .any(|s| may_be.contains(&s.kind) && s.param == Param::Unit);
    let service = (wants_unit && !units.is_empty()).then(|| services(units));
    (route, service)
}

/// Read the answers into a route. `service` is the service answer and its
/// confidence, when one was asked.
pub fn read(
    route: (&str, f64),
    service: Option<(&str, f64)>,
    min_confidence: f64,
    machine: &dyn Machine,
    may_be: &[Kind],
) -> Route {
    let (choice, confidence) = route;
    if confidence < min_confidence {
        return Route::Unsure;
    }
    match choice {
        "question" => return Route::Question,
        "build" => return Route::Build,
        _ => {}
    }
    let Some(kind) = Kind::from_id(choice).filter(|kind| may_be.contains(kind)) else {
        return Route::Unsure;
    };
    match kind.spec().param {
        Param::None => pick(kind, None, machine),
        Param::Unit => match service {
            Some((unit, confidence)) if confidence >= min_confidence => {
                pick(kind, Some(unit), machine)
            }
            _ => Route::Unsure,
        },
        Param::Package | Param::InstalledPackage | Param::Timezone | Param::Hostname => {
            Route::Unsure
        }
    }
}

/// Ask. `Err` when the decision model could not be asked or did not answer.
pub fn ask(
    line: &str,
    may_be: &[Kind],
    machine: &dyn Machine,
    client: &DecisionClient,
    min_confidence: f64,
) -> Result<Route, String> {
    let mut units = machine.units();
    units.truncate(MAX_UNITS);
    let (route, service) = questions(may_be, &units);
    let mut asked = vec![("route", &route)];
    if let Some(service) = &service {
        asked.push(("service", service));
    }
    let decided = client.decide(line, &asked).map_err(|e| e.to_string())?;
    let answer = |id: &str| {
        decided
            .answers
            .get(id)
            .map(|a| (a.choice.as_str(), a.confidence))
    };
    let Some(route) = answer("route") else {
        return Err("the decision model did not answer the route".into());
    };
    omnia_core::debug!(
        "router",
        "decisions: {route:?}, service {:?} ({} tokens)",
        answer("service"),
        decided.input_tokens
    );
    Ok(read(
        route,
        answer("service"),
        min_confidence,
        machine,
        may_be,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Fake;

    fn all() -> Vec<Kind> {
        CATALOGUE.iter().map(|s| s.kind).collect()
    }

    #[test]
    fn the_options_are_the_grammars_answers_less_unsure() {
        let units = vec!["nginx.service".to_string()];
        let (route, service) = questions(&all(), &units);
        let ids: Vec<&str> = route.options.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(&ids[..2], ["question", "build"]);
        assert_eq!(ids.len(), 2 + CATALOGUE.len());
        assert!(
            !ids.contains(&"unsure"),
            "unsure is low confidence, not an option"
        );
        let service = service.expect("service actions are on offer");
        assert_eq!(service.options[0].0, NOT_LISTED);
        assert_eq!(service.options[1].0, "nginx.service");

        // A line with no action verb: two routes and no service question.
        let (route, service) = questions(&[], &units);
        assert_eq!(route.options.len(), 2);
        assert!(service.is_none());

        // No services on the machine: no service actions at all.
        let (route, service) = questions(&all(), &[]);
        assert!(route
            .options
            .iter()
            .all(|(id, _)| !id.starts_with("service.")));
        assert!(service.is_none());
    }

    #[test]
    fn unsure_below_the_confidence_and_everything_checked() {
        let m = Fake::typical();
        let kinds = all();
        let read = |route, service| super::read(route, service, 0.5, &m, &kinds);
        assert_eq!(read(("question", 0.9), None), Route::Question);
        assert_eq!(read(("build", 0.6), None), Route::Build);
        assert_eq!(read(("build", 0.4), None), Route::Unsure);
        assert!(matches!(
            read(("service.restart", 0.9), Some(("nginx.service", 0.8))),
            Route::Action(_)
        ));
        // Sure of the action, not of the service: ask.
        assert_eq!(
            read(("service.restart", 0.9), Some(("nginx.service", 0.2))),
            Route::Unsure
        );
        assert_eq!(
            read(("service.restart", 0.9), Some((NOT_LISTED, 0.9))),
            Route::Unsure
        );
        assert_eq!(read(("service.restart", 0.9), None), Route::Unsure);
        // A service that may not be touched is refused, with the reason.
        assert!(matches!(
            read(("service.stop", 0.9), Some(("dbus.service", 0.9))),
            Route::Refused(_)
        ));
        // An action outside what the line's verb can mean is not taken.
        assert_eq!(
            super::read(
                ("service.restart", 0.99),
                Some(("nginx.service", 0.99)),
                0.5,
                &m,
                &[]
            ),
            Route::Unsure
        );
    }

    #[test]
    fn an_argument_that_is_not_a_choice_is_asked_for() {
        let m = Fake::typical();
        let kinds = all();
        for spec in CATALOGUE.iter().filter(|s| {
            matches!(
                s.param,
                Param::Package | Param::InstalledPackage | Param::Timezone | Param::Hostname
            )
        }) {
            assert_eq!(
                read((spec.id, 0.99), None, 0.5, &m, &kinds),
                Route::Unsure,
                "{}",
                spec.id
            );
        }
    }
}
