//! System 2 by the decision model: the router's unclear lines, as choices.
//!
//! The same answers the language model is held to by its grammar (question,
//! build, or one vetted action the line's verb can mean, on one of this
//! machine's services) are offered to the decision model as the options of
//! a `choice` question. It cannot answer outside them, and it says how sure
//! it is: an action or a build below `[router] min_confidence`, or an
//! action on a service it is less sure of than `min_service_confidence`, is
//! `unsure`, and the person is asked, as the language model's "unsure" asks
//! them. A question needs no confidence: answering only reads, and it is what
//! an unclear line gets when no model answers at all.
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
            Some("a question about the machine, or a problem with it".to_string()),
        ),
        (
            "build".to_string(),
            Some("something to keep doing from now on".to_string()),
        ),
    ];
    for spec in CATALOGUE.iter().filter(|s| may_be.contains(&s.kind)) {
        if spec.param == Param::Unit && units.is_empty() {
            continue;
        }
        let (name, meaning) = option(spec.kind);
        options.push((name.to_string(), Some(meaning.to_string())));
    }
    Question {
        instructions: ROUTE.into(),
        options,
    }
}

/// Each action as the decision model is offered it: a short name and a
/// short meaning. Laya reads the option's name as well as its meaning, and
/// long meanings drown the difference between two: offered `service.stop`
/// and `service.disable` with the catalogue's summaries ("stop a service
/// now and not start it at boot" for disabling), it chose disabling for
/// "stop the scheduler"; offered "stop" and "disable", it chose stopping,
/// 0.75 to 0.10.
pub fn option(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::ServiceStart => ("start", "start a service"),
        Kind::ServiceStop => ("stop", "stop a service"),
        Kind::ServiceRestart => ("restart", "restart a service"),
        Kind::ServiceEnable => ("enable", "enable a service"),
        Kind::ServiceDisable => ("disable", "disable a service"),
        Kind::PackageInstall => ("install", "install a package"),
        Kind::PackageRemove => ("remove", "remove a package"),
        Kind::TimezoneSet => ("set the time zone", "set the time zone"),
        Kind::HostnameSet => ("rename the machine", "set the machine's name"),
        Kind::LogsTrim => ("shrink the logs", "shrink the system journal"),
        Kind::PackagesClean => ("clean the apt cache", "delete downloaded package files"),
        Kind::Reboot => ("reboot", "restart the machine"),
        Kind::PowerOff => ("power off", "shut the machine down"),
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

/// How sure the decision model must be.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bars {
    /// For an action or a build.
    pub route: f64,
    /// For which service an action is on.
    pub service: f64,
}

impl Bars {
    pub fn from_config(router: &omnia_core::config::RouterConfig) -> Bars {
        Bars {
            route: router.min_confidence,
            service: router.min_service_confidence,
        }
    }
}

/// Read the answers into a route. `service` is the service answer and its
/// confidence, when one was asked.
pub fn read(
    route: (&str, f64),
    service: Option<(&str, f64)>,
    bars: Bars,
    machine: &dyn Machine,
    may_be: &[Kind],
) -> Route {
    let (choice, confidence) = route;
    if choice == "question" {
        return Route::Question;
    }
    if confidence < bars.route {
        return Route::Unsure;
    }
    if choice == "build" {
        return Route::Build;
    }
    let Some(&kind) = may_be.iter().find(|kind| option(**kind).0 == choice) else {
        return Route::Unsure;
    };
    match kind.spec().param {
        Param::None => pick(kind, None, machine),
        Param::Unit => match service {
            Some((unit, confidence)) if confidence >= bars.service => {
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
    bars: Bars,
) -> Result<Route, String> {
    // Only the services the line could be naming. Laya reads at most 512
    // tokens, and llama.cpp cuts a longer prompt: offered all 123 units of a
    // real machine, it chose the same one for every line, at a confidence of
    // 1.0. A short list fits, and holds nothing `rules::grounded` would refuse.
    let words: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    let mut units = super::rules::named_units(&words, &machine.units(), machine);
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
    Ok(read(route, answer("service"), bars, machine, may_be))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Fake;

    fn all() -> Vec<Kind> {
        CATALOGUE.iter().map(|s| s.kind).collect()
    }

    const BARS: Bars = Bars {
        route: 0.3,
        service: 0.5,
    };

    #[test]
    fn the_options_are_the_grammars_answers_less_unsure() {
        let units = vec!["nginx.service".to_string()];
        let (route, service) = questions(&all(), &units);
        let names: Vec<&str> = route.options.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(&names[..2], ["question", "build"]);
        assert_eq!(names.len(), 2 + CATALOGUE.len());
        assert!(
            !names.contains(&"unsure"),
            "unsure is low confidence, not an option"
        );
        // Short and distinct: the decision model reads the names.
        assert!(names.contains(&"stop") && names.contains(&"disable"));
        let mut distinct = names.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), names.len());
        let service = service.expect("service actions are on offer");
        assert_eq!(service.options[0].0, NOT_LISTED);
        assert_eq!(service.options[1].0, "nginx.service");

        // A line with no action verb: two routes and no service question.
        let (route, service) = questions(&[], &units);
        assert_eq!(route.options.len(), 2);
        assert!(service.is_none());

        // No services on the machine: no service actions at all.
        let (route, service) = questions(&all(), &[]);
        let service_names = ["start", "stop", "restart", "enable", "disable"];
        assert!(route
            .options
            .iter()
            .all(|(n, _)| !service_names.contains(&n.as_str())));
        assert!(service.is_none());
    }

    #[test]
    fn questions_need_no_confidence_and_actions_need_both() {
        let m = Fake::typical();
        let kinds = all();
        let read = |route, service| super::read(route, service, BARS, &m, &kinds);
        // Answering only reads, and is what happens with no model at all.
        assert_eq!(read(("question", 0.01), None), Route::Question);
        assert_eq!(read(("build", 0.6), None), Route::Build);
        assert_eq!(read(("build", 0.2), None), Route::Unsure);
        assert!(matches!(
            read(("restart", 0.4), Some(("nginx.service", 0.8))),
            Route::Action(_)
        ));
        assert_eq!(
            read(("restart", 0.2), Some(("nginx.service", 0.9))),
            Route::Unsure
        );
        // Sure of the action, not of the service: ask.
        assert_eq!(
            read(("restart", 0.9), Some(("nginx.service", 0.4))),
            Route::Unsure
        );
        assert_eq!(
            read(("restart", 0.9), Some((NOT_LISTED, 0.9))),
            Route::Unsure
        );
        assert_eq!(read(("restart", 0.9), None), Route::Unsure);
        // A service that may not be touched is refused, with the reason.
        assert!(matches!(
            read(("stop", 0.9), Some(("dbus.service", 0.9))),
            Route::Refused(_)
        ));
        // An action outside what the line's verb can mean, or an id rather
        // than a name, is not taken.
        assert_eq!(
            super::read(
                ("restart", 0.99),
                Some(("nginx.service", 0.99)),
                BARS,
                &m,
                &[]
            ),
            Route::Unsure
        );
        assert_eq!(
            read(("service.restart", 0.99), Some(("nginx.service", 0.99))),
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
                read((option(spec.kind).0, 0.99), None, BARS, &m, &kinds),
                Route::Unsure,
                "{}",
                spec.id
            );
        }
    }
}
