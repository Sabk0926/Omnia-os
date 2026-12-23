//! Acting on what the sensors saw: restarting a service that failed.
//!
//! The rules are in `omnia-autonomy`. This module does what they decide:
//!
//! * a restart runs as `omni act service.restart <unit> --yes --daemon`, the
//!   same vetted action, checks and ledger a person's restart goes through,
//!   recorded as done by omniad, with why. It runs on a worker thread, since
//!   it waits ten seconds to see the service stay up, and the daemon must
//!   keep watching and petting its watchdog meanwhile;
//! * a suggestion is written to the change ledger for `omni approve`;
//! * a suggestion whose service came back by itself is withdrawn.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};

use omnia_audit::{Event, Ledger, State};
use omnia_autonomy::{Decision, Facts, Healer, Stance};
use omnia_core::config::{Acting, Settings};
use omnia_core::paths;

use crate::gate::Mode;

/// How omniad is named in the ledger; `omni act --daemon` uses the same.
pub const DAEMON: &str = "omniad";

/// What the daemon may do now, worked out from the configuration and the
/// guard.
pub fn stance(settings: &Settings, mode: &Mode, claimed: bool) -> Stance {
    match settings.acting() {
        Acting::Off => {
            Stance::Off("acting is off in the configuration ([daemon] act = \"off\")".into())
        }
        Acting::Propose if !settings.daemon.autonomy => Stance::Propose(
            "Omnia does not act on its own here ([daemon] autonomy = false).".into(),
        ),
        Acting::Propose if settings.daemon.act == "profile" => Stance::Propose(format!(
            "On a {} Omnia writes the fix down and you decide ([daemon] act).",
            settings.general.profile
        )),
        Acting::Propose => {
            Stance::Propose("Omnia proposes fixes here ([daemon] act = \"propose\").".into())
        }
        Acting::Auto if *mode == Mode::Autonomous && claimed => Stance::Act,
        Acting::Auto => Stance::Propose(format!(
            "Omnia fixes things on its own only while the guard is enforcing, and now {}.",
            mode.reason()
        )),
    }
}

/// A restart that finished.
struct Done {
    unit: String,
    held: bool,
    said: String,
}

pub struct Heal {
    healer: Healer,
    ledger: Ledger,
    jobs: Sender<(String, String)>,
    done: Receiver<Done>,
    /// Being restarted now: a failure seen meanwhile is the same failure.
    busy: BTreeSet<String>,
    ticks: u64,
    /// What `omni` shows from the ledger, for anyone: see [`Heal::inbox`].
    inbox: serde_json::Value,
    stale: bool,
}

impl Heal {
    pub fn new() -> Heal {
        let omni = std::env::var_os("OMNIA_OMNI")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/bin/omni"));
        let (jobs, inbox) = channel::<(String, String)>();
        let (outbox, done) = channel::<Done>();
        std::thread::spawn(move || {
            for (unit, because) in inbox {
                let (held, said) = restart(&omni, &unit, &because);
                if outbox.send(Done { unit, held, said }).is_err() {
                    return;
                }
            }
        });

        let ledger = Ledger::open(&paths::changes_ledger());
        let mut healer = Healer::new();
        // What it suggested before a restart of the daemon is still waiting.
        match ledger.actions() {
            Ok(records) => {
                for record in records {
                    if record.state == State::Suggested && record.by == DAEMON {
                        if let Some(unit) = &record.argument {
                            healer.waiting(unit, &record.id);
                        }
                    }
                }
            }
            Err(e) => omnia_core::warn!("omniad", "reading the change ledger: {e}"),
        }
        Heal {
            healer,
            ledger,
            jobs,
            done,
            busy: BTreeSet::new(),
            ticks: 0,
            inbox: serde_json::Value::Null,
            stale: true,
        }
    }

    /// What was done lately and what is waiting, from the ledger, which only
    /// root reads. Written into the status file so `omni` can show it to
    /// whoever runs it.
    pub fn inbox(&self) -> &serde_json::Value {
        &self.inbox
    }

    fn refresh(&mut self) {
        let week_ago = omnia_registry::now_epoch_seconds().saturating_sub(7 * 24 * 3600);
        match self.ledger.actions() {
            Ok(records) => self.inbox = omnia_audit::inbox(&records, DAEMON, week_ago, 10),
            Err(e) => omnia_core::warn!("omniad", "reading the change ledger: {e}"),
        }
        self.stale = false;
    }

    /// The failed-units sensor saw `unit` fail.
    pub fn failed(&mut self, unit: &str, stance: &Stance) {
        if self.busy.contains(unit) {
            return;
        }
        let facts = facts(unit);
        let now = omnia_registry::now_epoch_seconds();
        match self.healer.failed(unit, &facts, stance, now) {
            Decision::Restart { unit, because } => {
                omnia_core::info!("omniad", "restarting {unit}: {because}");
                self.busy.insert(unit.clone());
                if self.jobs.send((unit.clone(), because)).is_err() {
                    omnia_core::error!("omniad", "the restart worker is gone");
                    self.busy.remove(&unit);
                }
            }
            Decision::Suggest { unit, because } => self.suggest(&unit, &because),
            Decision::Leave { unit, why } => {
                omnia_core::info!("omniad", "leaving {unit}: {why}");
            }
        }
    }

    /// Every tick: collect finished restarts, try again what is due, and
    /// every half minute check the suggestions still waiting.
    pub fn tick(&mut self, stance: &Stance) {
        let now = omnia_registry::now_epoch_seconds();
        while let Ok(Done { unit, held, said }) = self.done.try_recv() {
            self.busy.remove(&unit);
            if held {
                omnia_core::info!("omniad", "{unit} is running again: {said}");
            } else {
                omnia_core::warn!("omniad", "restarting {unit} did not hold: {said}");
            }
            self.healer.outcome(&unit, held, now);
            self.stale = true;
        }
        for unit in self.healer.due(now) {
            if is_failed(&unit) {
                self.failed(&unit, stance);
            }
        }
        // Every half minute: a person may have approved or declined
        // something, and the inbox should show it.
        if self.ticks % 6 == 0 {
            self.settle();
            self.stale = true;
        }
        self.ticks += 1;
        if self.stale {
            self.refresh();
        }
    }

    fn suggest(&mut self, unit: &str, because: &str) {
        let change = omnia_audit::new_change_id();
        let event = Event::Suggested {
            by: DAEMON.into(),
            because: because.to_string(),
            action: "service.restart".into(),
            argument: Some(unit.to_string()),
            command: vec!["systemctl".into(), "restart".into(), unit.to_string()],
            undo: None,
        };
        match self.ledger.record(&change, event) {
            Ok(_) => {
                omnia_core::info!("omniad", "needs you ({change}): {because}");
                self.healer.waiting(unit, &change);
                self.stale = true;
            }
            Err(e) => omnia_core::warn!("omniad", "could not write down {unit}: {e}"),
        }
    }

    /// A suggestion a person ran or declined is settled; one whose service is
    /// no longer failed is withdrawn, so `omni` does not ask about a problem
    /// that went away.
    fn settle(&mut self) {
        let waiting = self.healer.waiting_for();
        if waiting.is_empty() {
            return;
        }
        for (unit, change) in waiting {
            let state = self.ledger.action(&change).map(|r| r.state);
            match state {
                Ok(State::Suggested) if !is_failed(&unit) => {
                    let withdrawn = Event::Rejected {
                        by: DAEMON.into(),
                        reason: format!("{unit} is no longer failed"),
                    };
                    if let Err(e) = self.ledger.record(&change, withdrawn) {
                        omnia_core::warn!("omniad", "could not withdraw {change}: {e}");
                        continue;
                    }
                    self.healer.settled(&unit);
                }
                Ok(State::Suggested) => {}
                // Run, declined, or gone from a ledger that was replaced.
                _ => self.healer.settled(&unit),
            }
        }
    }
}

/// Run the restart through omni, and say whether it held.
fn restart(omni: &Path, unit: &str, because: &str) -> (bool, String) {
    let output = Command::new(omni)
        .args([
            "act",
            "service.restart",
            unit,
            "--yes",
            "--daemon",
            "--json",
            "--from",
            because,
        ])
        .env_remove("SUDO_USER")
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => return (false, format!("cannot run {}: {e}", omni.display())),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reply: Option<serde_json::Value> = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok());
    match reply {
        Some(reply) => {
            let change = reply["change"].as_str().unwrap_or("?").to_string();
            let held = reply["succeeded"].as_bool().unwrap_or(false);
            (held, format!("recorded as {change}"))
        }
        None => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let said = stderr.lines().last().unwrap_or("no output").trim();
            (false, said.to_string())
        }
    }
}

fn facts(unit: &str) -> Facts {
    let shown = Command::new("systemctl")
        .args(["show", "--property=Type,Result", "--", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    Facts::parse(&shown)
}

fn is_failed(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-failed", "--quiet", "--", unit])
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_abi::GuardState;
    use omnia_core::config::Config;

    use crate::gate::{decide, Kernel};

    fn settings(profile: &str, act: &str) -> Settings {
        let mut config = Config::builtin();
        config.settings.general.profile = profile.into();
        config.settings.daemon.act = act.into();
        config.settings
    }

    #[test]
    fn it_acts_only_with_the_guard_enforcing_and_the_executor_role_held() {
        let active = decide(&Kernel::Guard(GuardState::Active), true);
        let absent = decide(&Kernel::Guard(GuardState::Absent), true);
        let workstation = settings("workstation", "profile");
        assert_eq!(stance(&workstation, &active, true), Stance::Act);
        assert!(matches!(
            stance(&workstation, &active, false),
            Stance::Propose(_)
        ));
        match stance(&workstation, &absent, false) {
            Stance::Propose(why) => assert!(why.contains("guard is not loaded"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_server_proposes_unless_an_operator_raises_it() {
        let active = decide(&Kernel::Guard(GuardState::Active), true);
        match stance(&settings("server", "profile"), &active, true) {
            Stance::Propose(why) => assert!(why.contains("On a server"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            stance(&settings("server", "auto"), &active, true),
            Stance::Act
        );
        assert!(matches!(
            stance(&settings("workstation", "off"), &active, true),
            Stance::Off(_)
        ));
    }
}
