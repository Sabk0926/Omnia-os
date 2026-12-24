//! Acting on what the sensors saw: restarting a service that failed, and
//! making room on a disk that is filling up.
//!
//! The rules are in `omnia-autonomy`. This module does what they decide:
//!
//! * an action runs as `omni act <action> [argument] --yes --daemon`, the
//!   same vetted action, checks and ledger a person's goes through, recorded
//!   as done by omniad, with why. It runs on a worker thread, since a restart
//!   waits ten seconds to see the service stay up, and the daemon must keep
//!   watching and petting its watchdog meanwhile;
//! * each action that reached the ledger is reported to the kernel, which
//!   counts them where the daemon cannot lower the count (`omni doctor`
//!   compares the two);
//! * a suggestion is written to the change ledger for `omni approve`;
//! * a suggestion whose problem went away by itself is withdrawn.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};

use omnia_audit::{Event, Ledger, State};
use omnia_autonomy::reclaim::{self, Full, Reclaimer, Step};
use omnia_autonomy::{Decision, Facts, Healer, Stance};
use omnia_core::config::{Acting, Settings};
use omnia_core::paths;
use omnia_kernel::OmniaDevice;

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

/// What the worker is asked to run: an action from the catalogue, for a
/// service or a filesystem.
struct Job {
    action: &'static str,
    argument: Option<String>,
    because: String,
    about: About,
}

#[derive(Debug, Clone)]
enum About {
    Unit(String),
    Disk(String),
}

/// A job that finished.
struct Done {
    about: About,
    held: bool,
    said: String,
}

/// Where apt keeps downloaded packages, and the system journal.
const CACHE: &str = "/var/cache/apt/archives";
const JOURNAL: &str = "/var/log/journal";
/// A disk counts as full from here, as the disk sensor reports it; and no
/// longer full below the second.
const FULL: f64 = 0.90;
const ROOMY: f64 = 0.85;

pub struct Heal {
    healer: Healer,
    reclaimer: Reclaimer,
    ledger: Ledger,
    jobs: Sender<Job>,
    done: Receiver<Done>,
    /// Being worked on now: a failure or a full disk seen meanwhile is the
    /// same one. "unit" or "disk:/mount".
    busy: BTreeSet<String>,
    ticks: u64,
    /// What `omni` shows from the ledger, for anyone: see [`Heal::inbox`].
    inbox: serde_json::Value,
    stale: bool,
}

impl Heal {
    /// `kernel` is the module's device, which the worker tells of each action
    /// that reached the ledger the moment `omni act` returns, so the ledger
    /// and the kernel's count are apart only for that moment. The worker is a
    /// thread of the executor, which is what the kernel accepts it from.
    pub fn new(kernel: Option<OmniaDevice>) -> Heal {
        let omni = std::env::var_os("OMNIA_OMNI")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/bin/omni"));
        let (jobs, inbox) = channel::<Job>();
        let (outbox, done) = channel::<Done>();
        std::thread::spawn(move || {
            for job in inbox {
                let (held, recorded, said) =
                    act(&omni, job.action, job.argument.as_deref(), &job.because);
                if recorded {
                    if let Some(Err(e)) = kernel.as_ref().map(OmniaDevice::acted) {
                        omnia_core::warn!("omniad", "the kernel did not count an action: {e}");
                    }
                }
                let done = Done {
                    about: job.about,
                    held,
                    said,
                };
                if outbox.send(done).is_err() {
                    return;
                }
            }
        });

        let ledger = Ledger::open(&paths::changes_ledger());
        let mut healer = Healer::new();
        let mut reclaimer = Reclaimer::new();
        // What it suggested before a restart of the daemon is still waiting.
        match ledger.actions() {
            Ok(records) => {
                for record in records {
                    if record.state != State::Suggested || record.by != DAEMON {
                        continue;
                    }
                    if let Some(action) = reclaim::action(&record.action) {
                        let mount = mount_of(home_of(action)).unwrap_or_else(|| "/".into());
                        reclaimer.waiting(action, &record.id, &mount);
                    } else if let Some(unit) = &record.argument {
                        healer.waiting(unit, &record.id);
                    }
                }
            }
            Err(e) => omnia_core::warn!("omniad", "reading the change ledger: {e}"),
        }
        Heal {
            healer,
            reclaimer,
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
                self.run(Job {
                    action: "service.restart",
                    argument: Some(unit.clone()),
                    because,
                    about: About::Unit(unit),
                });
            }
            Decision::Suggest { unit, because } => {
                let command = vec!["systemctl".into(), "restart".into(), unit.clone()];
                if let Some(change) =
                    self.suggest("service.restart", Some(&unit), command, &because)
                {
                    self.healer.waiting(&unit, &change);
                }
            }
            Decision::Leave { unit, why } => {
                omnia_core::info!("omniad", "leaving {unit}: {why}");
            }
        }
    }

    /// The disk sensor found `mount` full, or a step to make room on it
    /// finished and it is still full.
    pub fn full(&mut self, mount: &str, stance: &Stance, trim_at: u8) {
        let key = format!("disk:{mount}");
        if self.busy.contains(&key) {
            return;
        }
        let Some(used) = usage(mount) else {
            return;
        };
        if used < FULL {
            return;
        }
        let full = Full {
            mount: mount.to_string(),
            used,
            holds_cache: mount_of(CACHE).as_deref() == Some(mount),
            holds_journal: mount_of(JOURNAL).as_deref() == Some(mount),
        };
        let now = omnia_registry::now_epoch_seconds();
        match self.reclaimer.next(&full, trim_at, stance, now) {
            Step::Run { action, because } => {
                omnia_core::info!("omniad", "{action} on {mount}: {because}");
                self.busy.insert(key);
                self.run(Job {
                    action,
                    argument: None,
                    because,
                    about: About::Disk(mount.to_string()),
                });
            }
            Step::Suggest { action, because } => {
                if let Some(change) = self.suggest(action, None, command_of(action), &because) {
                    self.reclaimer.waiting(action, &change, mount);
                }
            }
            Step::Leave(why) => omnia_core::info!("omniad", "leaving {mount}: {why}"),
        }
    }

    fn run(&mut self, job: Job) {
        let key = match &job.about {
            About::Unit(unit) => unit.clone(),
            About::Disk(mount) => format!("disk:{mount}"),
        };
        self.busy.insert(key.clone());
        if self.jobs.send(job).is_err() {
            omnia_core::error!("omniad", "the worker is gone");
            self.busy.remove(&key);
        }
    }

    /// Every tick: collect finished jobs, try again what is due, and every
    /// half minute check the suggestions still waiting.
    pub fn tick(&mut self, stance: &Stance, trim_at: u8) {
        let now = omnia_registry::now_epoch_seconds();
        while let Ok(done) = self.done.try_recv() {
            self.stale = true;
            match done.about {
                About::Unit(unit) => {
                    self.busy.remove(&unit);
                    if done.held {
                        omnia_core::info!("omniad", "{unit} is running again: {}", done.said);
                    } else {
                        omnia_core::warn!(
                            "omniad",
                            "restarting {unit} did not hold: {}",
                            done.said
                        );
                    }
                    self.healer.outcome(&unit, done.held, now);
                }
                About::Disk(mount) => {
                    self.busy.remove(&format!("disk:{mount}"));
                    let shown = usage(&mount)
                        .map(|u| format!("{}% full now", (u * 100.0).floor()))
                        .unwrap_or_default();
                    omnia_core::info!("omniad", "{mount}: {}; {shown}", done.said);
                    // Still full: the next step, if there is one.
                    self.full(&mount, stance, trim_at);
                }
            }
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

    /// Write a fix down for a person. Its change id, if it was written.
    fn suggest(
        &mut self,
        action: &str,
        argument: Option<&str>,
        command: Vec<String>,
        because: &str,
    ) -> Option<String> {
        let change = omnia_audit::new_change_id();
        let event = Event::Suggested {
            by: DAEMON.into(),
            because: because.to_string(),
            action: action.into(),
            argument: argument.map(str::to_string),
            command,
            undo: None,
        };
        match self.ledger.record(&change, event) {
            Ok(_) => {
                omnia_core::info!("omniad", "needs you ({change}): {because}");
                self.stale = true;
                Some(change)
            }
            Err(e) => {
                omnia_core::warn!("omniad", "could not write down {action}: {e}");
                None
            }
        }
    }

    /// A suggestion a person ran or declined is settled; one whose problem
    /// went away is withdrawn, so `omni` does not ask about it.
    fn settle(&mut self) {
        for (unit, change) in self.healer.waiting_for() {
            match self.still_waiting(
                &change,
                || !is_failed(&unit),
                &format!("{unit} is no longer failed"),
            ) {
                Waiting::Yes => {}
                Waiting::No => self.healer.settled(&unit),
            }
        }
        for (action, change, mount) in self.reclaimer.waiting_for() {
            let roomy = || usage(&mount).is_some_and(|u| u < ROOMY);
            match self.still_waiting(&change, roomy, &format!("{mount} is no longer full")) {
                Waiting::Yes => {}
                Waiting::No => self.reclaimer.settled(action),
            }
        }
    }

    /// Whether a suggestion is still waiting, withdrawing it if `gone` says
    /// its problem went away.
    fn still_waiting(&self, change: &str, gone: impl Fn() -> bool, why: &str) -> Waiting {
        match self.ledger.action(change).map(|r| r.state) {
            Ok(State::Suggested) if gone() => {
                let withdrawn = Event::Rejected {
                    by: DAEMON.into(),
                    reason: why.to_string(),
                };
                match self.ledger.record(change, withdrawn) {
                    Ok(_) => Waiting::No,
                    Err(e) => {
                        omnia_core::warn!("omniad", "could not withdraw {change}: {e}");
                        Waiting::Yes
                    }
                }
            }
            Ok(State::Suggested) => Waiting::Yes,
            // Run, declined, or gone from a ledger that was replaced.
            _ => Waiting::No,
        }
    }
}

enum Waiting {
    Yes,
    No,
}

/// The command `omni act` runs for one of the disk actions, for the
/// suggestion's record; `omni approve` builds its own from the catalogue.
fn command_of(action: &str) -> Vec<String> {
    let argv: &[&str] = match action {
        reclaim::CLEAN => &["apt-get", "clean"],
        _ => &["journalctl", "--vacuum-size=100M"],
    };
    argv.iter().map(|a| a.to_string()).collect()
}

fn home_of(action: &str) -> &'static str {
    if action == reclaim::CLEAN {
        CACHE
    } else {
        JOURNAL
    }
}

/// The mount point a path is on, from `df`.
fn mount_of(path: &str) -> Option<String> {
    let out = Command::new("df")
        .args(["--output=target", "--", path])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

/// How full a mounted filesystem is, 0 to 1.
fn usage(mount: &str) -> Option<f64> {
    let out = Command::new("df")
        .args(["-B1", "--output=size,avail", "--", mount])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<u64> = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .filter_map(|f| f.parse().ok())
        .collect();
    match fields.as_slice() {
        [size, avail] if *size > 0 => Some(1.0 - *avail as f64 / *size as f64),
        _ => None,
    }
}

/// Run an action through omni. Whether it worked, whether it reached the
/// ledger, and what was said.
fn act(omni: &Path, action: &str, argument: Option<&str>, because: &str) -> (bool, bool, String) {
    let mut args = vec!["act", action];
    if let Some(argument) = argument {
        args.push(argument);
    }
    args.extend(["--yes", "--daemon", "--json", "--from", because]);
    let output = Command::new(omni)
        .args(&args)
        .env_remove("SUDO_USER")
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => return (false, false, format!("cannot run {}: {e}", omni.display())),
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
            (held, true, format!("recorded as {change}"))
        }
        None => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let said = stderr.lines().last().unwrap_or("no output").trim();
            (false, false, said.to_string())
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
