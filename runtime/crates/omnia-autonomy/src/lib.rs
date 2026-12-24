//! What the daemon does about a problem it knows how to fix.
//!
//! This is the policy, kept apart from the daemon so every rule can be tested
//! without a machine: given a service that failed, what systemd says about it
//! and what the daemon may do right now, decide to restart it, to write the
//! restart down for a person, or to leave it.
//!
//! The rules, in order:
//!
//! 1. Only services. A failed mount, socket or timer is reported, not touched.
//! 2. Nothing while acting is off.
//! 3. One suggestion per service at a time: a second failure while the first
//!    is waiting adds nothing.
//! 4. A one-shot job is not run again: it may repeat what it already did.
//! 5. A service systemd itself stopped restarting, because it failed too
//!    often, is left to a person. That limit was set on purpose.
//! 6. Three restarts of one service in an hour, then it stops trying.
//! 7. Ten restarts in an hour across the machine, then it stops trying
//!    anything: something larger is wrong.
//! 8. Where it may not act (a server, or the guard not enforcing) it
//!    proposes.
//!
//! A restart that does not hold is tried again after 15 seconds, then after a
//! minute, inside the same three. That is the circuit breaker DESIGN.md asks
//! for: it drops to watching rather than looping all night.

#![forbid(unsafe_op_in_unsafe_fn)]

use std::collections::BTreeMap;

pub mod reclaim;

/// Restarts of one service in [`WINDOW`] before it stops trying.
pub const PER_SERVICE: usize = 3;
/// Restarts of anything in [`WINDOW`] before it stops trying everything.
pub const IN_ALL: usize = 10;
/// One hour, in seconds.
pub const WINDOW: u64 = 3600;
/// How long after a restart that did not hold it tries again, by attempt.
pub const BACKOFF: [u64; 2] = [15, 60];

/// What the daemon may do right now, and if not everything, why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stance {
    Act,
    /// Write fixes down. The reason ends the suggestion's text.
    Propose(String),
    /// Watch only.
    Off(String),
}

/// What systemd says about the unit (`systemctl show`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// `Type=`: simple, exec, forking, notify, oneshot, ...
    pub kind: String,
    /// `Result=`: success, exit-code, signal, start-limit-hit, ...
    pub result: String,
}

impl Facts {
    /// From `systemctl show --property=Type,Result`.
    pub fn parse(shown: &str) -> Facts {
        let field = |key: &str| {
            shown
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        Facts {
            kind: field("Type="),
            result: field("Result="),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Restart { unit: String, because: String },
    Suggest { unit: String, because: String },
    Leave { unit: String, why: String },
}

/// The daemon's memory of what it has tried. It lives as long as the daemon:
/// a restart of omniad forgets the counts, which costs at most one more round
/// of three, and reads the waiting suggestions back from the ledger.
#[derive(Debug, Default)]
pub struct Healer {
    /// When each service was restarted, within the window.
    tried: BTreeMap<String, Vec<u64>>,
    /// Every restart, within the window.
    all: Vec<u64>,
    /// A restart that did not hold: when to try again.
    retry: BTreeMap<String, u64>,
    /// Suggestions waiting for a person: service to change id.
    waiting: BTreeMap<String, String>,
}

impl Healer {
    pub fn new() -> Healer {
        Healer::default()
    }

    /// A service failed, or a retry came due. Restarts are counted here, as
    /// they are decided.
    pub fn failed(&mut self, unit: &str, facts: &Facts, stance: &Stance, now: u64) -> Decision {
        let leave = |why: String| Decision::Leave {
            unit: unit.to_string(),
            why,
        };
        let suggest = |because: String| Decision::Suggest {
            unit: unit.to_string(),
            because,
        };
        if !unit.ends_with(".service") {
            return leave("only services are restarted".into());
        }
        if let Stance::Off(why) = stance {
            return leave(why.clone());
        }
        if let Some(change) = self.waiting.get(unit) {
            return leave(format!("already waiting for you as {change}"));
        }
        self.forget_before(now.saturating_sub(WINDOW));

        if facts.kind == "oneshot" {
            return suggest(format!(
                "{unit} is a job that runs once, and it failed. Running it again could repeat \
                 what it already did, so Omnia leaves that to you"
            ));
        }
        if facts.result == "start-limit-hit" {
            return suggest(format!(
                "systemd stopped restarting {unit} because it failed too often in a row. \
                 Omnia does not override a limit someone set"
            ));
        }
        let tried = self.tried.get(unit).map_or(0, Vec::len);
        if tried >= PER_SERVICE {
            self.retry.remove(unit);
            return suggest(format!(
                "{unit} failed again after Omnia restarted it {tried} times in the last hour, \
                 so Omnia stopped trying"
            ));
        }
        if self.all.len() >= IN_ALL {
            return suggest(format!(
                "{unit} failed, and Omnia has already restarted {} services in the last hour, \
                 more than it does without asking",
                self.all.len()
            ));
        }
        if let Stance::Propose(why) = stance {
            return suggest(format!("{unit} failed. {why}"));
        }

        self.tried.entry(unit.to_string()).or_default().push(now);
        self.all.push(now);
        let because = match tried {
            0 => format!("{unit} failed"),
            n => format!(
                "{unit} failed again; restart {} of {PER_SERVICE} this hour",
                n + 1
            ),
        };
        Decision::Restart {
            unit: unit.to_string(),
            because,
        }
    }

    /// How a restart went. One that did not hold is tried again later, and
    /// after the last try comes due at once, so the person hears now that
    /// Omnia stopped rather than a minute later.
    pub fn outcome(&mut self, unit: &str, held: bool, now: u64) {
        if held {
            self.retry.remove(unit);
            return;
        }
        let tried = self.tried.get(unit).map_or(0, Vec::len);
        let wait = BACKOFF.get(tried.saturating_sub(1)).copied().unwrap_or(0);
        self.retry.insert(unit.to_string(), now + wait);
    }

    /// Services whose retry has come due. Each is handed back once; the
    /// daemon checks it is still failed and calls [`Healer::failed`].
    pub fn due(&mut self, now: u64) -> Vec<String> {
        let due: Vec<String> = self
            .retry
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(unit, _)| unit.clone())
            .collect();
        for unit in &due {
            self.retry.remove(unit);
        }
        due
    }

    /// A suggestion was written down for `unit`.
    pub fn waiting(&mut self, unit: &str, change: &str) {
        self.waiting.insert(unit.to_string(), change.to_string());
    }

    /// Suggestions still waiting, as (service, change id).
    pub fn waiting_for(&self) -> Vec<(String, String)> {
        self.waiting
            .iter()
            .map(|(u, c)| (u.clone(), c.clone()))
            .collect()
    }

    /// The suggestion for `unit` was run, declined or withdrawn.
    pub fn settled(&mut self, unit: &str) {
        self.waiting.remove(unit);
        // Whatever a person did, the count starts again.
        self.tried.remove(unit);
    }

    fn forget_before(&mut self, cutoff: u64) {
        for times in self.tried.values_mut() {
            times.retain(|t| *t > cutoff);
        }
        self.tried.retain(|_, times| !times.is_empty());
        self.all.retain(|t| *t > cutoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Facts {
        Facts {
            kind: "simple".into(),
            result: "exit-code".into(),
        }
    }

    fn restarts(decision: &Decision) -> bool {
        matches!(decision, Decision::Restart { .. })
    }

    fn because(decision: &Decision) -> &str {
        match decision {
            Decision::Restart { because, .. } | Decision::Suggest { because, .. } => because,
            Decision::Leave { why, .. } => why,
        }
    }

    #[test]
    fn a_failed_service_is_restarted() {
        let mut healer = Healer::new();
        let decision = healer.failed("nginx.service", &service(), &Stance::Act, 1000);
        assert_eq!(
            decision,
            Decision::Restart {
                unit: "nginx.service".into(),
                because: "nginx.service failed".into()
            }
        );
    }

    #[test]
    fn three_restarts_an_hour_then_it_stops_trying() {
        let mut healer = Healer::new();
        let mut now = 1000;
        for n in 1..=3 {
            let decision = healer.failed("db.service", &service(), &Stance::Act, now);
            assert!(restarts(&decision), "restart {n}: {decision:?}");
            healer.outcome("db.service", false, now + 10);
            now += 300;
        }
        assert_eq!(
            healer.due(now - 290),
            ["db.service"],
            "after the third, due at once"
        );
        let fourth = healer.failed("db.service", &service(), &Stance::Act, now);
        assert!(matches!(fourth, Decision::Suggest { .. }), "{fourth:?}");
        assert!(because(&fourth).contains("3 times in the last hour"));
        assert!(healer.due(now + 3600).is_empty(), "no retry is left queued");

        // An hour after the first, the count has room again.
        let later = healer.failed("db.service", &service(), &Stance::Act, 1000 + WINDOW + 1);
        assert!(restarts(&later), "{later:?}");
    }

    #[test]
    fn a_restart_that_did_not_hold_is_tried_again_after_a_wait() {
        let mut healer = Healer::new();
        assert!(restarts(&healer.failed(
            "a.service",
            &service(),
            &Stance::Act,
            100
        )));
        healer.outcome("a.service", false, 110);
        assert!(healer.due(124).is_empty());
        assert_eq!(healer.due(125), ["a.service"]);
        assert!(healer.due(126).is_empty(), "handed back once");

        let second = healer.failed("a.service", &service(), &Stance::Act, 125);
        assert!(because(&second).contains("restart 2 of 3"), "{second:?}");
        healer.outcome("a.service", false, 135);
        assert!(healer.due(194).is_empty());
        assert_eq!(healer.due(195), ["a.service"], "a minute the second time");

        // One that held is not retried.
        healer.outcome("a.service", true, 200);
        assert!(healer.due(10_000).is_empty());
    }

    #[test]
    fn ten_restarts_an_hour_across_the_machine_then_it_asks() {
        let mut healer = Healer::new();
        for n in 0..IN_ALL {
            let unit = format!("s{n}.service");
            assert!(restarts(&healer.failed(
                &unit,
                &service(),
                &Stance::Act,
                1000
            )));
        }
        let next = healer.failed("s99.service", &service(), &Stance::Act, 1001);
        assert!(
            because(&next).contains("already restarted 10 services"),
            "{next:?}"
        );
    }

    #[test]
    fn jobs_and_services_systemd_gave_up_on_go_to_a_person() {
        let mut healer = Healer::new();
        let job = Facts {
            kind: "oneshot".into(),
            result: "exit-code".into(),
        };
        let decision = healer.failed("backup.service", &job, &Stance::Act, 1);
        assert!(matches!(decision, Decision::Suggest { .. }));
        assert!(because(&decision).contains("runs once"));

        let limited = Facts {
            kind: "simple".into(),
            result: "start-limit-hit".into(),
        };
        let decision = healer.failed("web.service", &limited, &Stance::Act, 1);
        assert!(
            because(&decision).contains("does not override"),
            "{decision:?}"
        );
    }

    #[test]
    fn only_services_and_only_when_acting_is_not_off() {
        let mut healer = Healer::new();
        assert!(matches!(
            healer.failed("home.mount", &service(), &Stance::Act, 1),
            Decision::Leave { .. }
        ));
        let off = Stance::Off("[daemon] act = \"off\"".into());
        assert!(matches!(
            healer.failed("a.service", &service(), &off, 1),
            Decision::Leave { .. }
        ));
    }

    #[test]
    fn where_it_may_not_act_it_proposes_once() {
        let mut healer = Healer::new();
        let server = Stance::Propose("On a server Omnia proposes and you decide.".into());
        let decision = healer.failed("pg.service", &service(), &server, 1);
        assert_eq!(
            decision,
            Decision::Suggest {
                unit: "pg.service".into(),
                because: "pg.service failed. On a server Omnia proposes and you decide.".into()
            }
        );
        healer.waiting("pg.service", "ch-1");
        let again = healer.failed("pg.service", &service(), &server, 2);
        assert!(because(&again).contains("ch-1"), "{again:?}");
        assert_eq!(
            healer.waiting_for(),
            [("pg.service".to_string(), "ch-1".to_string())]
        );

        healer.settled("pg.service");
        assert!(matches!(
            healer.failed("pg.service", &service(), &server, 3),
            Decision::Suggest { .. }
        ));
    }

    #[test]
    fn a_person_settling_it_starts_the_count_again() {
        let mut healer = Healer::new();
        for t in 10..13 {
            healer.failed("x.service", &service(), &Stance::Act, t);
        }
        assert!(matches!(
            healer.failed("x.service", &service(), &Stance::Act, 14),
            Decision::Suggest { .. }
        ));
        healer.waiting("x.service", "ch-2");
        healer.settled("x.service");
        assert!(restarts(&healer.failed(
            "x.service",
            &service(),
            &Stance::Act,
            15
        )));
    }

    #[test]
    fn facts_come_from_systemctl_show() {
        let facts = Facts::parse("Type=notify\nResult=start-limit-hit\n");
        assert_eq!(facts.kind, "notify");
        assert_eq!(facts.result, "start-limit-hit");
        assert_eq!(Facts::parse(""), Facts::default());
    }
}
