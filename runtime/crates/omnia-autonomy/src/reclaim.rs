//! What the daemon does about a disk that is filling up.
//!
//! Two things can be deleted to make room, and they differ in what is lost:
//!
//! * apt's cache of downloaded packages loses nothing: apt downloads a
//!   package again when it needs it. It is cleared on its own.
//! * old system logs cannot be brought back. They are shrunk on their own
//!   only once the filesystem is past a limit the owner sets
//!   (`[daemon] trim_logs_at`, 95% by default); below that, the trim is
//!   written down for a person.
//!
//! The cache first, then, if the disk is still full, the logs. Each at most
//! once an hour: doing either again sooner frees nothing worth the noise.
//! Nothing else on the disk is touched, whatever fills it.

use std::collections::BTreeMap;

use crate::{Stance, WINDOW};

/// The two actions, by their ids in `omni actions`.
pub const CLEAN: &str = "packages.clean";
pub const TRIM: &str = "logs.trim";

/// One filesystem that the disk sensor found full.
#[derive(Debug, Clone, PartialEq)]
pub struct Full {
    /// Where it is mounted.
    pub mount: String,
    /// How full, from 0 to 1.
    pub used: f64,
    /// apt's cache (`/var/cache/apt/archives`) is on it.
    pub holds_cache: bool,
    /// The system journal (`/var/log/journal`) is on it.
    pub holds_journal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Run {
        action: &'static str,
        because: String,
    },
    Suggest {
        action: &'static str,
        because: String,
    },
    Leave(String),
}

#[derive(Debug, Default)]
pub struct Reclaimer {
    /// When each action last ran.
    ran: BTreeMap<&'static str, u64>,
    /// Suggestions waiting for a person: action to (change id, mount).
    waiting: BTreeMap<&'static str, (String, String)>,
}

impl Reclaimer {
    pub fn new() -> Reclaimer {
        Reclaimer::default()
    }

    /// What to do next for a full filesystem: one step. After a step that
    /// ran, the daemon measures again and asks once more.
    pub fn next(&mut self, full: &Full, trim_at: u8, stance: &Stance, now: u64) -> Step {
        let percent = (full.used * 100.0).floor() as u64;
        let mount = &full.mount;
        if !full.holds_cache && !full.holds_journal {
            return Step::Leave(format!(
                "{mount} is {percent}% full, and nothing Omnia may delete is on it"
            ));
        }
        if let Stance::Off(why) = stance {
            return Step::Leave(why.clone());
        }
        let recently = |ran: &BTreeMap<&'static str, u64>, action| {
            ran.get(action).is_some_and(|at| now < at + WINDOW)
        };

        if full.holds_cache && !recently(&self.ran, CLEAN) && !self.waiting.contains_key(CLEAN) {
            let because = format!("{mount} was {percent}% full");
            return match stance {
                Stance::Act => {
                    self.ran.insert(CLEAN, now);
                    Step::Run {
                        action: CLEAN,
                        because,
                    }
                }
                Stance::Propose(why) => Step::Suggest {
                    action: CLEAN,
                    because: format!("{because}. {why}"),
                },
                Stance::Off(_) => unreachable!("handled above"),
            };
        }

        if full.holds_journal && !recently(&self.ran, TRIM) && !self.waiting.contains_key(TRIM) {
            let because = format!("{mount} was {percent}% full");
            if percent < u64::from(trim_at) {
                return Step::Suggest {
                    action: TRIM,
                    because: format!(
                        "{because}. Shrinking the system journal would free space, but deleted \
                         logs cannot be brought back, so Omnia does that on its own only past \
                         {trim_at}% ([daemon] trim_logs_at)"
                    ),
                };
            }
            return match stance {
                Stance::Act => {
                    self.ran.insert(TRIM, now);
                    Step::Run {
                        action: TRIM,
                        because: format!("{because}, past the {trim_at}% limit for logs"),
                    }
                }
                Stance::Propose(why) => Step::Suggest {
                    action: TRIM,
                    because: format!("{because}. {why}"),
                },
                Stance::Off(_) => unreachable!("handled above"),
            };
        }
        Step::Leave(format!(
            "{mount} is {percent}% full, and Omnia has already done what it may there this hour"
        ))
    }

    /// A suggestion was written down.
    pub fn waiting(&mut self, action: &'static str, change: &str, mount: &str) {
        self.waiting
            .insert(action, (change.to_string(), mount.to_string()));
    }

    /// Suggestions still waiting, as (action, change id, mount).
    pub fn waiting_for(&self) -> Vec<(&'static str, String, String)> {
        self.waiting
            .iter()
            .map(|(a, (c, m))| (*a, c.clone(), m.clone()))
            .collect()
    }

    /// The suggestion was run, declined or withdrawn.
    pub fn settled(&mut self, action: &str) {
        self.waiting.retain(|a, _| *a != action);
    }
}

/// The action id as the catalogue spells it, if it is one of these two.
pub fn action(id: &str) -> Option<&'static str> {
    match id {
        CLEAN => Some(CLEAN),
        TRIM => Some(TRIM),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(used: f64) -> Full {
        Full {
            mount: "/".into(),
            used,
            holds_cache: true,
            holds_journal: true,
        }
    }

    #[test]
    fn the_cache_goes_first_and_on_its_own() {
        let mut r = Reclaimer::new();
        assert_eq!(
            r.next(&root(0.93), 95, &Stance::Act, 1000),
            Step::Run {
                action: CLEAN,
                because: "/ was 93% full".into()
            }
        );
    }

    #[test]
    fn logs_are_shrunk_on_their_own_only_past_the_limit() {
        let mut r = Reclaimer::new();
        r.next(&root(0.93), 95, &Stance::Act, 1000);
        // Still 93% after the cache: below the limit, so a person decides.
        match r.next(&root(0.93), 95, &Stance::Act, 1010) {
            Step::Suggest { action, because } => {
                assert_eq!(action, TRIM);
                assert!(because.contains("only past 95%"), "{because}");
            }
            other => panic!("{other:?}"),
        }
        r.waiting(TRIM, "ch-1", "/");
        assert!(matches!(
            r.next(&root(0.97), 95, &Stance::Act, 1020),
            Step::Leave(_)
        ));

        let mut r = Reclaimer::new();
        r.next(&root(0.97), 95, &Stance::Act, 1000);
        assert_eq!(
            r.next(&root(0.97), 95, &Stance::Act, 1010),
            Step::Run {
                action: TRIM,
                because: "/ was 97% full, past the 95% limit for logs".into()
            }
        );
    }

    #[test]
    fn each_runs_at_most_once_an_hour() {
        let mut r = Reclaimer::new();
        r.next(&root(0.99), 95, &Stance::Act, 1000);
        r.next(&root(0.99), 95, &Stance::Act, 1001);
        assert!(matches!(
            r.next(&root(0.99), 95, &Stance::Act, 1002),
            Step::Leave(_)
        ));
        assert!(matches!(
            r.next(&root(0.99), 95, &Stance::Act, 1000 + WINDOW),
            Step::Run { action: CLEAN, .. }
        ));
    }

    #[test]
    fn a_disk_with_nothing_omnia_may_delete_is_left() {
        let mut r = Reclaimer::new();
        let home = Full {
            mount: "/home".into(),
            used: 0.99,
            holds_cache: false,
            holds_journal: false,
        };
        match r.next(&home, 95, &Stance::Act, 1) {
            Step::Leave(why) => assert!(why.contains("nothing Omnia may delete"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn where_it_may_not_act_it_proposes_and_off_is_off() {
        let mut r = Reclaimer::new();
        let server = Stance::Propose("On a server Omnia writes the fix down.".into());
        assert!(matches!(
            r.next(&root(0.99), 95, &server, 1),
            Step::Suggest { action: CLEAN, .. }
        ));
        r.waiting(CLEAN, "ch-2", "/");
        assert!(matches!(
            r.next(&root(0.99), 95, &server, 2),
            Step::Suggest { action: TRIM, .. }
        ));
        assert_eq!(
            r.waiting_for(),
            [(CLEAN, "ch-2".to_string(), "/".to_string())]
        );
        r.settled(CLEAN);
        assert!(r.waiting_for().is_empty());

        let off = Stance::Off("off".into());
        assert!(matches!(r.next(&root(0.99), 95, &off, 3), Step::Leave(_)));
    }
}
