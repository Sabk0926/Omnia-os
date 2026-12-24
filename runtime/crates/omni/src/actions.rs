//! Vetted actions: the operating-system things a sentence may ask for.
//!
//! "Restart nginx" is not a question and not something to build; it is one
//! command, run once. This is the fixed list of such commands Omnia will
//! offer. Nothing outside it is ever run on a typed request, and no model
//! writes a command line: the router picks an action from this list and an
//! argument, the argument is checked against the machine (a service that is
//! loaded, a package that exists), and the command is built here.
//!
//! Every action is shown before it runs, runs only on a yes, and is recorded
//! in the change ledger with the command and the command that reverses it,
//! so `omni undo` can take it back.
//!
//! `omni act` is where they run. It needs root, checks everything again
//! rather than trusting whoever called it, and asks again unless told the
//! person already said yes.

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::process::Command;
use std::time::{Duration, Instant};

use omnia_audit::{ActionRecord, Event, State};
use omnia_core::{Error, Result};
use serde_json::json;

use crate::changes::{ledger, ledger_error};
use crate::context::{effective_uid, requester};
use crate::why::evidence::probe;

/// One kind of action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    ServiceStart,
    ServiceStop,
    ServiceRestart,
    ServiceEnable,
    ServiceDisable,
    PackageInstall,
    PackageRemove,
    TimezoneSet,
    HostnameSet,
    LogsTrim,
    PackagesClean,
    Reboot,
    PowerOff,
}

/// What an action's one argument is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Param {
    None,
    Unit,
    Package,
    InstalledPackage,
    Timezone,
    Hostname,
}

pub struct Spec {
    pub kind: Kind,
    pub id: &'static str,
    pub summary: &'static str,
    pub param: Param,
}

pub const CATALOGUE: &[Spec] = &[
    Spec {
        kind: Kind::ServiceStart,
        id: "service.start",
        summary: "start a service",
        param: Param::Unit,
    },
    Spec {
        kind: Kind::ServiceStop,
        id: "service.stop",
        summary: "stop a service",
        param: Param::Unit,
    },
    Spec {
        kind: Kind::ServiceRestart,
        id: "service.restart",
        summary: "restart a service",
        param: Param::Unit,
    },
    Spec {
        kind: Kind::ServiceEnable,
        id: "service.enable",
        summary: "start a service now and at every boot",
        param: Param::Unit,
    },
    Spec {
        kind: Kind::ServiceDisable,
        id: "service.disable",
        summary: "stop a service now and not start it at boot",
        param: Param::Unit,
    },
    Spec {
        kind: Kind::PackageInstall,
        id: "package.install",
        summary: "install a package from the Ubuntu archive",
        param: Param::Package,
    },
    Spec {
        kind: Kind::PackageRemove,
        id: "package.remove",
        summary: "remove an installed package",
        param: Param::InstalledPackage,
    },
    Spec {
        kind: Kind::TimezoneSet,
        id: "timezone.set",
        summary: "set the time zone",
        param: Param::Timezone,
    },
    Spec {
        kind: Kind::HostnameSet,
        id: "hostname.set",
        summary: "set this machine's name",
        param: Param::Hostname,
    },
    Spec {
        kind: Kind::LogsTrim,
        id: "logs.trim",
        summary: "shrink the system journal to 100 MB",
        param: Param::None,
    },
    Spec {
        kind: Kind::PackagesClean,
        id: "packages.clean",
        summary: "delete downloaded package files from apt's cache",
        param: Param::None,
    },
    Spec {
        kind: Kind::Reboot,
        id: "power.reboot",
        summary: "restart the machine",
        param: Param::None,
    },
    Spec {
        kind: Kind::PowerOff,
        id: "power.off",
        summary: "shut the machine down",
        param: Param::None,
    },
];

impl Kind {
    pub fn spec(self) -> &'static Spec {
        CATALOGUE
            .iter()
            .find(|s| s.kind == self)
            .expect("every kind is in the catalogue")
    }

    pub fn id(self) -> &'static str {
        self.spec().id
    }

    pub fn from_id(id: &str) -> Option<Kind> {
        CATALOGUE.iter().find(|s| s.id == id).map(|s| s.kind)
    }
}

/// An action whose argument has been checked against the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub kind: Kind,
    pub arg: Option<String>,
}

impl Action {
    pub fn describe(&self) -> String {
        let arg = self.arg.as_deref().unwrap_or("");
        match self.kind {
            Kind::ServiceStart => format!("Start {arg}"),
            Kind::ServiceStop => format!("Stop {arg}"),
            Kind::ServiceRestart => format!("Restart {arg}"),
            Kind::ServiceEnable => format!("Start {arg}, and start it at every boot"),
            Kind::ServiceDisable => format!("Stop {arg}, and stop starting it at boot"),
            Kind::PackageInstall => format!("Install {arg}"),
            Kind::PackageRemove => format!("Remove {arg}"),
            Kind::TimezoneSet => format!("Set the time zone to {arg}"),
            Kind::HostnameSet => format!("Rename this machine to {arg}"),
            Kind::LogsTrim => "Shrink the system journal to 100 MB".into(),
            Kind::PackagesClean => "Delete downloaded package files from apt's cache".into(),
            Kind::Reboot => "Restart this machine".into(),
            Kind::PowerOff => "Shut this machine down".into(),
        }
    }

    /// The command, as an argument vector. Never passed through a shell.
    pub fn command(&self) -> Vec<String> {
        let arg = self.arg.clone().unwrap_or_default();
        let argv: Vec<&str> = match self.kind {
            Kind::ServiceStart => vec!["systemctl", "start", &arg],
            Kind::ServiceStop => vec!["systemctl", "stop", &arg],
            Kind::ServiceRestart => vec!["systemctl", "restart", &arg],
            Kind::ServiceEnable => vec!["systemctl", "enable", "--now", &arg],
            Kind::ServiceDisable => vec!["systemctl", "disable", "--now", &arg],
            Kind::PackageInstall => vec!["apt-get", "install", "-y", &arg],
            Kind::PackageRemove => vec!["apt-get", "remove", "-y", &arg],
            Kind::TimezoneSet => vec!["timedatectl", "set-timezone", &arg],
            Kind::HostnameSet => vec!["hostnamectl", "set-hostname", &arg],
            Kind::LogsTrim => vec!["journalctl", "--vacuum-size=100M"],
            Kind::PackagesClean => vec!["apt-get", "clean"],
            Kind::Reboot => vec!["systemctl", "reboot"],
            Kind::PowerOff => vec!["systemctl", "poweroff"],
        };
        argv.into_iter().map(str::to_string).collect()
    }

    /// The command that reverses it, worked out before it runs: the time
    /// zone and the name it replaces are read now, not remembered later.
    pub fn undo(&self, machine: &dyn Machine) -> Option<Vec<String>> {
        let arg = self.arg.clone().unwrap_or_default();
        let argv: Vec<String> = match self.kind {
            Kind::ServiceStart => vec!["systemctl".into(), "stop".into(), arg],
            Kind::ServiceStop => vec!["systemctl".into(), "start".into(), arg],
            Kind::ServiceEnable => {
                vec!["systemctl".into(), "disable".into(), "--now".into(), arg]
            }
            Kind::ServiceDisable => {
                vec!["systemctl".into(), "enable".into(), "--now".into(), arg]
            }
            Kind::PackageInstall => vec!["apt-get".into(), "remove".into(), "-y".into(), arg],
            Kind::PackageRemove => vec!["apt-get".into(), "install".into(), "-y".into(), arg],
            Kind::TimezoneSet => vec![
                "timedatectl".into(),
                "set-timezone".into(),
                machine.current_timezone()?,
            ],
            Kind::HostnameSet => vec![
                "hostnamectl".into(),
                "set-hostname".into(),
                machine.hostname()?,
            ],
            Kind::ServiceRestart
            | Kind::LogsTrim
            | Kind::PackagesClean
            | Kind::Reboot
            | Kind::PowerOff => return None,
        };
        Some(argv)
    }
}

/// What actions need to know about the machine. A trait, so the router's
/// rules and its frozen test set can run against a machine described in a
/// file rather than whatever this one happens to have.
pub trait Machine {
    /// The canonical name of a loaded service, from what someone called it.
    fn unit(&self, name: &str) -> Option<String>;
    /// Service names, for the model to choose from.
    fn units(&self) -> Vec<String>;
    fn package_available(&self, name: &str) -> bool;
    fn package_installed(&self, name: &str) -> bool;
    /// Why a package may not be removed from a typed line, if it may not.
    fn package_protected(&self, name: &str) -> Option<String>;
    fn timezone(&self, query: &str) -> Option<String>;
    fn current_timezone(&self) -> Option<String>;
    fn hostname(&self) -> Option<String>;
}

/// Services a typed line may not stop, and why. Restarting most of them is
/// also refused: each one is something the session itself stands on.
fn protected_unit(kind: Kind, unit: &str) -> Option<String> {
    let name = unit.trim_end_matches(".service");
    let always = [
        "dbus",
        "systemd-journald",
        "systemd-logind",
        "systemd-udevd",
        "getty@",
        "serial-getty@",
        "user@",
        "omnia-guard",
    ];
    let not_stopped = [
        "ssh",
        "sshd",
        "NetworkManager",
        "wpa_supplicant",
        "systemd-networkd",
        "systemd-resolved",
    ];
    let stopping = matches!(
        kind,
        Kind::ServiceStop | Kind::ServiceDisable | Kind::ServiceRestart
    );
    if stopping && always.iter().any(|p| name == *p || name.starts_with(p)) {
        return Some(format!(
            "{unit} is part of what this session runs on, so Omnia will not {} it from a \
             typed line. Run systemctl yourself if you mean it",
            kind.id().trim_start_matches("service.")
        ));
    }
    if matches!(kind, Kind::ServiceStop | Kind::ServiceDisable) && not_stopped.contains(&name) {
        return Some(format!(
            "stopping {unit} can cut this machine off, so Omnia will not do it from a typed \
             line. Run systemctl yourself if you mean it"
        ));
    }
    None
}

fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn valid_package_name(name: &str) -> bool {
    name.len() >= 2
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+-.".contains(c))
}

/// Check an argument against the machine and the rules, and make it an
/// action. The error says why not, in words for the person who asked.
pub fn resolve(
    kind: Kind,
    arg: Option<&str>,
    machine: &dyn Machine,
) -> std::result::Result<Action, String> {
    let spec = kind.spec();
    let arg = arg.map(str::trim).filter(|a| !a.is_empty());
    let checked = match spec.param {
        Param::None => None,
        Param::Unit => {
            let named = arg.ok_or("which service?")?;
            let unit = machine
                .unit(named)
                .ok_or_else(|| format!("there is no service called {named} on this machine"))?;
            if let Some(why) = protected_unit(kind, &unit) {
                return Err(why);
            }
            Some(unit)
        }
        Param::Package => {
            let name = arg.ok_or("which package?")?;
            if !valid_package_name(name) || !machine.package_available(name) {
                return Err(format!("the archive has no package called {name}"));
            }
            if machine.package_installed(name) {
                return Err(format!("{name} is already installed"));
            }
            Some(name.to_string())
        }
        Param::InstalledPackage => {
            let name = arg.ok_or("which package?")?;
            if !valid_package_name(name) || !machine.package_installed(name) {
                return Err(format!("no package called {name} is installed"));
            }
            if let Some(why) = machine.package_protected(name) {
                return Err(why);
            }
            Some(name.to_string())
        }
        Param::Timezone => {
            let query = arg.ok_or("which time zone?")?;
            Some(
                machine
                    .timezone(query)
                    .ok_or_else(|| format!("{query} is not a time zone this machine knows"))?,
            )
        }
        Param::Hostname => {
            let name = arg.ok_or("which name?")?.to_lowercase();
            if !valid_hostname(&name) {
                return Err(format!(
                    "{name} cannot be a machine name: letters, digits and hyphens only, up to \
                     63 of them"
                ));
            }
            Some(name)
        }
    };
    Ok(Action { kind, arg: checked })
}

// --- the machine as it is ---------------------------------------------------

pub struct Live;

impl Machine for Live {
    fn unit(&self, name: &str) -> Option<String> {
        let name = name.trim_end_matches(".service");
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.@".contains(c))
        {
            return None;
        }
        let shown = probe(
            "systemctl",
            &[
                "show",
                "--property=LoadState,Id",
                "--",
                &format!("{name}.service"),
            ],
        )?;
        let field = |key: &str| {
            shown
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .map(str::to_string)
        };
        (field("LoadState=")? == "loaded")
            .then(|| field("Id="))
            .flatten()
    }

    fn units(&self) -> Vec<String> {
        let mut names: Vec<String> = probe(
            "systemctl",
            &[
                "list-unit-files",
                "--type=service",
                "--no-legend",
                "--no-pager",
            ],
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| n.ends_with(".service") && !n.contains('@'))
        .map(str::to_string)
        .collect();
        names.sort();
        names.dedup();
        names.truncate(300);
        names
    }

    fn package_available(&self, name: &str) -> bool {
        probe("apt-cache", &["policy", "--", name]).is_some_and(|out| {
            out.lines()
                .find_map(|l| l.trim().strip_prefix("Candidate:"))
                .is_some_and(|c| c.trim() != "(none)")
        })
    }

    fn package_installed(&self, name: &str) -> bool {
        probe(
            "dpkg-query",
            &["-W", "-f", "${db:Status-Status}", "--", name],
        )
        .is_some_and(|s| s.trim() == "installed")
    }

    fn package_protected(&self, name: &str) -> Option<String> {
        let core = [
            "omnia",
            "linux-image",
            "linux-generic",
            "linux-modules",
            "systemd",
            "sudo",
            "apt",
            "dpkg",
            "bash",
            "coreutils",
            "libc6",
            "openssh-server",
        ];
        if core
            .iter()
            .any(|p| name == *p || name.starts_with(&format!("{p}-")))
        {
            return Some(format!(
                "{name} is part of what this machine needs to run, so Omnia will not remove it \
                 from a typed line"
            ));
        }
        let fields = probe(
            "dpkg-query",
            &["-W", "-f", "${Essential} ${Priority}", "--", name],
        )
        .unwrap_or_default();
        if fields.starts_with("yes") || fields.contains("required") || fields.contains("important")
        {
            return Some(format!(
                "{name} is marked essential or important by Ubuntu, so Omnia will not remove it \
                 from a typed line"
            ));
        }
        None
    }

    fn timezone(&self, query: &str) -> Option<String> {
        let wanted = query.trim().replace(' ', "_").to_lowercase();
        let zones = probe("timedatectl", &["list-timezones", "--no-pager"])?;
        let zones: Vec<&str> = zones.lines().map(str::trim).collect();
        zones
            .iter()
            .find(|z| z.to_lowercase() == wanted)
            .or_else(|| {
                zones
                    .iter()
                    .find(|z| z.rsplit('/').next().unwrap_or("").to_lowercase() == wanted)
            })
            .map(|z| z.to_string())
    }

    fn current_timezone(&self) -> Option<String> {
        probe("timedatectl", &["show", "--property=Timezone", "--value"])
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    fn hostname(&self) -> Option<String> {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|h| h.trim().to_string())
    }
}

/// What a package change pulls in or takes out, from apt's own simulation.
/// Read-only, and works without root.
pub fn preview(action: &Action) -> Option<String> {
    let (verb, marker, word) = match action.kind {
        Kind::PackageInstall => ("install", "Inst ", "installs"),
        Kind::PackageRemove => ("remove", "Remv ", "removes"),
        _ => return None,
    };
    let name = action.arg.as_deref()?;
    let out = probe("apt-get", &["-s", verb, "--", name])?;
    let names: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix(marker))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    if names.is_empty() {
        return None;
    }
    let shown: Vec<&str> = names.iter().take(8).copied().collect();
    Some(format!(
        "This {word} {} package{}: {}{}",
        names.len(),
        if names.len() == 1 { "" } else { "s" },
        shown.join(", "),
        if names.len() > shown.len() {
            ", ..."
        } else {
            ""
        }
    ))
}

// --- running them -------------------------------------------------------------

/// `omni act <action> [argument]`.
pub fn act(
    id: &str,
    arg: Option<&str>,
    yes: bool,
    from: Option<&str>,
    daemon: bool,
    json: bool,
) -> Result<i32> {
    let kind = Kind::from_id(id)
        .ok_or_else(|| Error::config(format!("no action called {id}. omni actions lists them")))?;
    if effective_uid() != 0 {
        let mut shown = format!("sudo omni act {id}");
        if let Some(arg) = arg {
            let _ = write!(shown, " {arg}");
        }
        return Err(Error::config_detail(
            format!("{} changes the machine, so it needs root", kind.id()),
            format!("run it as: {shown}"),
        ));
    }
    // omniad runs as root from systemd, with no one behind it. A person who
    // went through sudo is a person, whatever they pass.
    if daemon && std::env::var_os("SUDO_USER").is_some() {
        return Err(Error::config(
            "--daemon is how omniad records what it did on its own; a person's action is \
             recorded as theirs",
        ));
    }
    // Everything again, as root: whoever called this is not trusted to have
    // checked.
    let action = resolve(kind, arg, &Live).map_err(Error::config)?;
    let command = action.command();
    let undo = action.undo(&Live);

    if !yes {
        println!("{}\n\n    {}\n", action.describe(), command.join(" "));
        if let Some(preview) = preview(&action) {
            println!("{preview}\n");
        }
        if !confirmed("Run it? [y/N] ") {
            println!("Nothing was run.");
            return Ok(0);
        }
    }

    let Ran {
        change,
        succeeded,
        detail,
    } = record_and_run_as(
        Run {
            change: None,
            by: if daemon {
                DAEMON.to_string()
            } else {
                requester().name
            },
            hold: hold_for(kind, daemon),
        },
        kind.id(),
        action.arg.clone(),
        from.unwrap_or(""),
        &command,
        undo.clone(),
    )?;

    if json {
        println!(
            "{}",
            json!({
                "change": change,
                "action": kind.id(),
                "argument": action.arg,
                "command": command,
                "succeeded": succeeded,
                "undo": undo,
            })
        );
    } else if succeeded {
        match &undo {
            Some(_) => println!("\nDone. To take it back: sudo omni undo {change}"),
            None => println!("\nDone. Recorded as {change}; this one cannot be undone."),
        }
    } else {
        println!("\nIt did not work: {detail}. Recorded as {change}.");
    }
    Ok(if succeeded { 0 } else { 1 })
}

/// What running a recorded command came to.
pub struct Ran {
    pub change: String,
    pub succeeded: bool,
    pub detail: String,
}

/// Run a command that changes the machine, with the ledger told before and
/// after: a process killed halfway, or a reboot, still leaves a record that
/// it started. `undo` is what `omni undo` will run to take it back.
pub fn record_and_run(
    action: &str,
    argument: Option<String>,
    line: &str,
    command: &[String],
    undo: Option<Vec<String>>,
) -> Result<Ran> {
    record_and_run_as(
        Run {
            change: None,
            by: requester().name,
            hold: None,
        },
        action,
        argument,
        line,
        command,
        undo,
    )
}

/// How omniad is named in the ledger.
pub const DAEMON: &str = "omniad";

/// Who is running it, into which change, and how long what it started must
/// stay up to count as working.
pub struct Run {
    /// A suggestion being run is recorded on the suggestion's own change.
    pub change: Option<String>,
    pub by: String,
    pub hold: Option<Duration>,
}

/// A service that was started has to still be running this long later. A
/// unit that crashes a second after `systemctl` returns has not been fixed,
/// and the daemon, which nobody is watching, waits longer than a person.
fn hold_for(kind: Kind, daemon: bool) -> Option<Duration> {
    matches!(
        kind,
        Kind::ServiceStart | Kind::ServiceRestart | Kind::ServiceEnable
    )
    .then(|| Duration::from_secs(if daemon { 10 } else { 5 }))
}

pub fn record_and_run_as(
    run: Run,
    action: &str,
    argument: Option<String>,
    line: &str,
    command: &[String],
    undo: Option<Vec<String>>,
) -> Result<Ran> {
    let ledger = ledger();
    let change = run.change.unwrap_or_else(omnia_audit::new_change_id);
    let unit = argument.clone();
    ledger
        .record(
            &change,
            Event::Acting {
                by: run.by,
                line: line.to_string(),
                action: action.to_string(),
                argument,
                command: command.to_vec(),
                undo,
            },
        )
        .map_err(ledger_error)?;

    let status = noninteractive(command)
        .status()
        .map_err(|e| Error::io(format!("running {}", command[0]), e))?;
    let mut succeeded = status.success();
    let mut detail = match status.code() {
        Some(0) => String::new(),
        Some(code) => format!("{} exited {code}", command[0]),
        None => format!("{} was killed", command[0]),
    };
    if let (true, Some(hold), Some(unit)) = (succeeded, run.hold, unit.as_deref()) {
        if let Err(why) = stays_up(unit, hold) {
            succeeded = false;
            detail = why;
        }
    }
    ledger
        .record(
            &change,
            Event::Acted {
                succeeded,
                detail: detail.clone(),
            },
        )
        .map_err(ledger_error)?;
    Ok(Ran {
        change,
        succeeded,
        detail,
    })
}

/// Watch a unit that was just started for `hold`. `Err` says how it fell
/// over, in words.
fn stays_up(unit: &str, hold: Duration) -> std::result::Result<(), String> {
    let started = Instant::now();
    loop {
        let last = started.elapsed() >= hold;
        let shown = probe(
            "systemctl",
            &[
                "show",
                "--property=ActiveState,SubState,Type,Result",
                "--",
                unit,
            ],
        )
        .unwrap_or_default();
        match judge(unit, &shown, last) {
            Verdict::Down(why) => return Err(why),
            Verdict::Up if last => return Ok(()),
            Verdict::Up => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Up,
    Down(String),
}

/// What `systemctl show` says about a unit that was started. Failed, or
/// waiting to be restarted by systemd, is down at once. At the end of the
/// wait a service must be active, or still starting; a one-shot job must have
/// finished well.
fn judge(unit: &str, shown: &str, last: bool) -> Verdict {
    let field = |key: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (active, sub, kind, result) = (
        field("ActiveState="),
        field("SubState="),
        field("Type="),
        field("Result="),
    );
    let because = if result.is_empty() || result == "success" {
        String::new()
    } else {
        format!(" ({result})")
    };
    if active == "failed" {
        return Verdict::Down(format!("{unit} failed again{because}"));
    }
    if sub == "auto-restart" {
        return Verdict::Down(format!(
            "{unit} stopped again and systemd is restarting it{because}"
        ));
    }
    if !last {
        return Verdict::Up;
    }
    match (kind.as_str(), active.as_str()) {
        (_, "active" | "activating" | "reloading") => Verdict::Up,
        ("oneshot", "inactive") if result == "success" => Verdict::Up,
        (_, "") => Verdict::Down(format!("systemd says nothing about {unit}")),
        (_, state) => Verdict::Down(format!("{unit} is {state} again{because}")),
    }
}

/// The command, with nothing to read from: the person already answered the
/// only question there is, and a tool that stops to ask another one (dpkg
/// about a configuration file, debconf about anything) would otherwise read
/// whatever is typed next at the shell, or wait for ever.
fn noninteractive(command: &[String]) -> Command {
    let mut process = Command::new(&command[0]);
    if command[0] == "dpkg" {
        process.env("DEBIAN_FRONTEND", "noninteractive");
    }
    if command[0] == "apt-get" {
        process
            .args(&command[1..2])
            .args([
                "-o",
                "Dpkg::Options::=--force-confdef",
                "-o",
                "Dpkg::Options::=--force-confold",
            ])
            .args(&command[2..])
            .env("DEBIAN_FRONTEND", "noninteractive");
    } else {
        process.args(&command[1..]);
    }
    process.stdin(std::process::Stdio::null());
    process
}

/// `omni approve <id>` for something the daemon suggested: a person runs it.
///
/// The suggestion names an action from the catalogue and its argument, not a
/// command to trust: both are checked against the machine again now, and the
/// command run is the one built from them here, as for `omni act`.
pub fn run_suggestion(record: &ActionRecord, json: bool) -> Result<i32> {
    if record.state != State::Suggested {
        return Err(Error::config(format!(
            "{} is {}; only something waiting for you can be approved",
            record.id, record.state
        )));
    }
    if effective_uid() != 0 {
        return Err(Error::config_detail(
            "this changes the machine, so it needs root",
            format!("run it as: sudo omni approve {}", record.id),
        ));
    }
    let kind = Kind::from_id(&record.action).ok_or_else(|| {
        Error::config(format!(
            "{} names an action this omni does not know ({}). To close it: sudo omni reject {}",
            record.id, record.action, record.id
        ))
    })?;
    let action = resolve(kind, record.argument.as_deref(), &Live).map_err(|why| {
        Error::config_detail(
            format!("{} cannot run now: {why}", record.id),
            format!("to close it: sudo omni reject {}", record.id),
        )
    })?;
    let command = action.command();
    let undo = action.undo(&Live);

    let because = record.because.clone().unwrap_or_default();
    println!(
        "{} suggested this: {because}\n\n{}\n\n    {}\n",
        record.by,
        action.describe(),
        command.join(" ")
    );
    if !confirmed("Run it? [y/N] ") {
        println!(
            "Nothing was run. It is still waiting; to close it: sudo omni reject {}",
            record.id
        );
        return Ok(3);
    }
    let Ran {
        change,
        succeeded,
        detail,
    } = record_and_run_as(
        Run {
            change: Some(record.id.clone()),
            by: requester().name,
            hold: hold_for(kind, false),
        },
        kind.id(),
        action.arg.clone(),
        &because,
        &command,
        undo.clone(),
    )?;
    if json {
        println!(
            "{}",
            json!({"change": change, "action": kind.id(), "argument": action.arg,
                   "command": command, "succeeded": succeeded, "undo": undo})
        );
    } else if succeeded {
        println!("\nDone. Recorded as {change}.");
    } else {
        println!("\nIt did not work: {detail}. Recorded as {change}.");
    }
    Ok(if succeeded { 0 } else { 1 })
}

/// Take an action back by running the undo command it was recorded with.
pub fn revert(record: &ActionRecord, json: bool) -> Result<i32> {
    if effective_uid() != 0 {
        return Err(Error::config_detail(
            "taking an action back changes the machine, so it needs root",
            format!("run it as: sudo omni undo {}", record.id),
        ));
    }
    if record.state != State::Acted {
        return Err(Error::config(format!(
            "{} is {}; only an action that worked, and has not been taken back, can be",
            record.id, record.state
        )));
    }
    let Some(command) = record.undo.clone() else {
        return Err(Error::config(format!(
            "{} ({}) cannot be taken back",
            record.id, record.action
        )));
    };
    let status = noninteractive(&command)
        .status()
        .map_err(|e| Error::io(format!("running {}", command[0]), e))?;
    let succeeded = status.success();
    let detail = if succeeded {
        String::new()
    } else {
        format!("{} exited {}", command[0], status.code().unwrap_or(-1))
    };
    ledger()
        .record(
            &record.id,
            Event::Reverted {
                by: requester().name,
                command: command.clone(),
                succeeded,
                detail: detail.clone(),
            },
        )
        .map_err(ledger_error)?;
    if json {
        println!(
            "{}",
            json!({"change": record.id, "reverted": succeeded, "command": command})
        );
    } else if succeeded {
        println!("Taken back: {}", command.join(" "));
    } else {
        println!("Could not take it back: {detail}. It still stands.");
    }
    Ok(if succeeded { 0 } else { 1 })
}

/// `omni actions`: what can be asked for, and what was done.
pub fn list(json: bool) -> Result<i32> {
    let done = ledger().actions().map_err(ledger_error)?;
    if json {
        let catalogue: Vec<_> = CATALOGUE
            .iter()
            .map(|s| json!({"id": s.id, "summary": s.summary}))
            .collect();
        // Serialised straight from the records, so each keeps its fields in
        // the order they are declared rather than sorted by name.
        #[derive(serde::Serialize)]
        struct Listing<'a> {
            catalogue: Vec<serde_json::Value>,
            done: &'a [ActionRecord],
        }
        let listing = Listing {
            catalogue,
            done: &done,
        };
        println!(
            "{}",
            serde_json::to_string(&listing).expect("action records serialise")
        );
        return Ok(0);
    }
    println!("What you can ask for at the prompt, by saying it:\n");
    for spec in CATALOGUE {
        println!("  {:<17} {}", spec.id, spec.summary);
    }
    println!();
    if done.is_empty() {
        println!("Nothing has been done this way on this machine yet.");
        return Ok(0);
    }
    println!("Done most recently:\n");
    let now = omnia_registry::now_epoch_seconds();
    for record in done.iter().take(10) {
        let undo = match (record.state, &record.undo) {
            (State::Acted, Some(_)) => format!("   sudo omni undo {}", record.id),
            (State::Acting, _) => "   (its outcome was not recorded)".to_string(),
            _ => String::new(),
        };
        println!(
            "  {:<15} {:<9} {}  {}{undo}",
            record.id,
            record.state.as_str(),
            record.command.join(" "),
            crate::render::relative(record.at, now),
        );
    }
    Ok(0)
}

/// A yes from the person at the terminal; anything else, or no terminal, is
/// no. A byte at a time, so nothing typed ahead is taken from the shell.
pub fn confirmed(question: &str) -> bool {
    let Ok(tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return false;
    };
    let mut handle = &tty;
    let _ = handle.write_all(question.as_bytes());
    let _ = handle.flush();
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while let Ok(1) = handle.read(&mut byte) {
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
        if answer.len() > 64 {
            return false;
        }
    }
    let answer = String::from_utf8_lossy(&answer).trim().to_lowercase();
    matches!(answer.as_str(), "y" | "yes")
}

// --- a machine described in data ---------------------------------------------

/// A machine described in data, for the router's rules, its frozen test set
/// and `omni eval router`, so their results do not depend on what this
/// machine happens to have installed.
#[derive(Default)]
pub struct Fake {
    pub units: Vec<&'static str>,
    pub available: Vec<&'static str>,
    pub installed: Vec<&'static str>,
    pub zones: Vec<&'static str>,
}

impl Fake {
    pub fn typical() -> Fake {
        Fake {
            units: vec![
                "nginx.service",
                "ssh.service",
                "cron.service",
                "docker.service",
                "dbus.service",
                "omnia-modeld.service",
                "postgresql.service",
            ],
            available: vec!["htop", "nginx", "tree", "curl", "git"],
            installed: vec!["nginx", "curl", "bash", "sudo"],
            zones: vec!["Europe/Berlin", "America/New_York", "Asia/Karachi", "UTC"],
        }
    }
}

impl Machine for Fake {
    fn unit(&self, name: &str) -> Option<String> {
        let name = name.trim_end_matches(".service");
        let alias = if name == "sshd" { "ssh" } else { name };
        self.units
            .iter()
            .find(|u| u.trim_end_matches(".service") == alias)
            .map(|u| u.to_string())
    }
    fn units(&self) -> Vec<String> {
        self.units.iter().map(|u| u.to_string()).collect()
    }
    fn package_available(&self, name: &str) -> bool {
        self.available.contains(&name)
    }
    fn package_installed(&self, name: &str) -> bool {
        self.installed.contains(&name)
    }
    fn package_protected(&self, name: &str) -> Option<String> {
        ["bash", "sudo"]
            .contains(&name)
            .then(|| format!("{name} is protected"))
    }
    fn timezone(&self, query: &str) -> Option<String> {
        let wanted = query.replace(' ', "_").to_lowercase();
        self.zones
            .iter()
            .find(|z| {
                z.to_lowercase() == wanted || z.rsplit('/').next().unwrap().to_lowercase() == wanted
            })
            .map(|z| z.to_string())
    }
    fn current_timezone(&self) -> Option<String> {
        Some("UTC".into())
    }
    fn hostname(&self) -> Option<String> {
        Some("omnia".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(active: &str, sub: &str, kind: &str, result: &str) -> String {
        format!("ActiveState={active}\nSubState={sub}\nType={kind}\nResult={result}\n")
    }

    #[test]
    fn a_service_must_still_be_running_when_the_wait_ends() {
        let up = shown("active", "running", "simple", "success");
        assert_eq!(judge("a.service", &up, false), Verdict::Up);
        assert_eq!(judge("a.service", &up, true), Verdict::Up);
        // Slow to start is not down.
        let starting = shown("activating", "start", "notify", "success");
        assert_eq!(judge("a.service", &starting, true), Verdict::Up);
        // Down at once, without waiting out the hold.
        let failed = shown("failed", "failed", "simple", "exit-code");
        assert_eq!(
            judge("a.service", &failed, false),
            Verdict::Down("a.service failed again (exit-code)".into())
        );
        let looping = shown("activating", "auto-restart", "simple", "exit-code");
        assert!(matches!(
            judge("a.service", &looping, false),
            Verdict::Down(_)
        ));
        // Exited cleanly is still not running.
        let gone = shown("inactive", "dead", "simple", "success");
        assert_eq!(judge("a.service", &gone, false), Verdict::Up);
        assert_eq!(
            judge("a.service", &gone, true),
            Verdict::Down("a.service is inactive again".into())
        );
        assert!(matches!(judge("a.service", "", true), Verdict::Down(_)));
    }

    #[test]
    fn a_job_that_finished_well_counts_as_working() {
        let done = shown("inactive", "dead", "oneshot", "success");
        assert_eq!(judge("backup.service", &done, true), Verdict::Up);
        let bad = shown("inactive", "dead", "oneshot", "exit-code");
        assert!(matches!(
            judge("backup.service", &bad, true),
            Verdict::Down(_)
        ));
    }

    #[test]
    fn only_started_services_are_watched_and_the_daemon_waits_longer() {
        assert_eq!(
            hold_for(Kind::ServiceRestart, true),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            hold_for(Kind::ServiceStart, false),
            Some(Duration::from_secs(5))
        );
        assert_eq!(hold_for(Kind::ServiceStop, true), None);
        assert_eq!(hold_for(Kind::PackagesClean, true), None);
    }

    #[test]
    fn arguments_are_checked_against_the_machine() {
        let m = Fake::typical();
        let ok = resolve(Kind::ServiceRestart, Some("nginx"), &m).unwrap();
        assert_eq!(ok.command(), ["systemctl", "restart", "nginx.service"]);
        assert!(resolve(Kind::ServiceRestart, Some("apache2"), &m).is_err());
        assert!(resolve(Kind::PackageInstall, Some("htop"), &m).is_ok());
        assert!(resolve(Kind::PackageInstall, Some("nginx"), &m)
            .unwrap_err()
            .contains("already installed"));
        assert!(resolve(Kind::PackageInstall, Some("rm -rf /"), &m).is_err());
        assert!(resolve(Kind::PackageRemove, Some("sudo"), &m).is_err());
        assert_eq!(
            resolve(Kind::TimezoneSet, Some("berlin"), &m).unwrap().arg,
            Some("Europe/Berlin".into())
        );
        assert_eq!(
            resolve(Kind::TimezoneSet, Some("new york"), &m)
                .unwrap()
                .arg,
            Some("America/New_York".into())
        );
        assert!(resolve(Kind::HostnameSet, Some("my box"), &m).is_err());
        assert!(resolve(Kind::HostnameSet, Some("-bad"), &m).is_err());
    }

    #[test]
    fn what_a_session_stands_on_is_not_stopped() {
        let m = Fake::typical();
        assert!(resolve(Kind::ServiceStop, Some("dbus"), &m).is_err());
        assert!(resolve(Kind::ServiceRestart, Some("dbus"), &m).is_err());
        assert!(resolve(Kind::ServiceStop, Some("ssh"), &m).is_err());
        assert!(resolve(Kind::ServiceDisable, Some("sshd"), &m).is_err());
        assert!(
            resolve(Kind::ServiceRestart, Some("ssh"), &m).is_ok(),
            "restarting ssh after a config change is ordinary"
        );
        let mut m = Fake::typical();
        m.units.push("NetworkManager.service");
        assert!(
            resolve(Kind::ServiceStop, Some("NetworkManager"), &m).is_err(),
            "a session over Wi-Fi or SSH would lose its network"
        );
        assert!(resolve(Kind::ServiceRestart, Some("NetworkManager"), &m).is_ok());
    }

    #[test]
    fn each_action_knows_how_it_is_taken_back() {
        let m = Fake::typical();
        let undo = |kind, arg: Option<&str>| resolve(kind, arg, &m).unwrap().undo(&m);
        assert_eq!(
            undo(Kind::ServiceStop, Some("nginx")).unwrap(),
            ["systemctl", "start", "nginx.service"]
        );
        assert_eq!(
            undo(Kind::PackageInstall, Some("htop")).unwrap(),
            ["apt-get", "remove", "-y", "htop"]
        );
        assert_eq!(
            undo(Kind::TimezoneSet, Some("berlin")).unwrap(),
            ["timedatectl", "set-timezone", "UTC"],
            "the zone it replaces, read before"
        );
        assert!(undo(Kind::ServiceRestart, Some("nginx")).is_none());
        assert!(undo(Kind::Reboot, None).is_none());
    }

    #[test]
    fn every_kind_has_one_id_and_round_trips() {
        for spec in CATALOGUE {
            assert_eq!(Kind::from_id(spec.id), Some(spec.kind));
            assert_eq!(spec.kind.id(), spec.id);
        }
        assert_eq!(Kind::from_id("rm.everything"), None);
    }
}
