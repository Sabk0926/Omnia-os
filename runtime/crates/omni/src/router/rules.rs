//! System 1: the router's rules. Fast, fixed, and easy to predict.
//!
//! They settle what is clear and say when something is not, rather than
//! guess. A line is language only when it plainly is (two or more words, a
//! first word from a fixed list, or a trailing `?`), so a typo or a missing
//! program fails as it always has. Language is then a question, something to
//! build, or one of the vetted actions, read from its first real word. What
//! the rules cannot settle -- an action verb with an object they cannot find
//! on the machine, or a sentence that starts "my ..." or "the ..." -- is
//! `Unclear`, and goes to the model if there is one.

use crate::actions::{resolve, Action, Kind, Machine, Param};

use super::Route;

/// What the rules made of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    /// A route the rules are sure of.
    Settled(Route),
    /// Language the rules cannot settle. Without a model it is answered as a
    /// question, which only reads. `may_be` is the actions the line's verb
    /// could mean, and the only ones the model is offered: a line with no
    /// action verb gets none, so the model cannot turn "my disk is full"
    /// into a command nobody asked for.
    Unclear { may_be: Vec<Kind> },
}

/// How a question starts.
const QUESTION_WORDS: &[&str] = &[
    "what", "what's", "whats", "how", "how's", "hows", "why", "where", "where's", "which", "who",
    "who's", "whose", "when", "is", "are", "am", "was", "were", "does", "did", "do", "can",
    "could", "should", "would", "will", "has", "have", "tell", "show", "explain", "describe",
    "list", "check", "any", "give", "hi", "hello", "hey", "thanks", "thank",
];

/// How a request to build something lasting starts.
const BUILD_WORDS: &[&str] = &[
    "back", "backup", "sync", "keep", "schedule", "setup", "make", "build", "create", "add",
    "monitor", "automate", "rotate", "archive", "mirror", "copy", "move", "organize", "organise",
    "snapshot", "watch", "protect", "save", "download", "encrypt", "compress", "share", "serve",
];

/// How a request for one of the vetted actions starts.
const ACTION_WORDS: &[&str] = &[
    "restart",
    "reboot",
    "start",
    "launch",
    "stop",
    "enable",
    "disable",
    "install",
    "uninstall",
    "remove",
    "purge",
    "shut",
    "power",
    "turn",
    "set",
    "change",
    "rename",
    "clean",
    "clear",
    "trim",
    "shrink",
    "vacuum",
    "empty",
    "free",
    "delete",
    "update",
    "upgrade",
    "block",
    "allow",
    "limit",
    "connect",
    "mount",
    "run",
];

/// Words a sentence can start with that are none of those, but are not
/// commands either. A line starting with one is language whose intent the
/// rules cannot read.
const OTHER_STARTERS: &[&str] = &[
    "please",
    "i",
    "i'd",
    "i'm",
    "i'll",
    "we",
    "my",
    "our",
    "the",
    "this",
    "there",
    "it",
    "it's",
    "everything",
    "all",
    "help",
    "let's",
    "lets",
    "something",
    "nothing",
    // "every morning clean the downloads folder": a schedule first, which
    // makes it something to build.
    "every",
    "each",
];

/// Openings that say nothing about what is wanted, taken off first.
const POLITE_OPENINGS: &[&[&str]] = &[
    &["please"],
    &["can", "you"],
    &["could", "you"],
    &["would", "you"],
    &["will", "you"],
    &["i", "want", "to"],
    &["i", "need", "to"],
    &["i'd", "like", "to"],
    &["i", "would", "like", "to"],
    &["help", "me"],
    &["let's"],
    &["lets"],
    &["go", "ahead", "and"],
];

/// Words that are never the object of an action.
const FILLER: &[&str] = &[
    "the",
    "a",
    "an",
    "my",
    "this",
    "that",
    "please",
    "service",
    "server",
    "daemon",
    "package",
    "program",
    "app",
    "application",
    "now",
    "up",
    "it",
    "for",
    "me",
    "again",
    "on",
    "of",
    "right",
    "away",
    "down",
    "off",
    "our",
    "its",
    "thing",
];

/// What "the machine" is called.
const MACHINE_WORDS: &[&str] = &[
    "computer",
    "machine",
    "pc",
    "system",
    "box",
    "laptop",
    "desktop",
    "workstation",
];

/// What a service is called by what it does, for lines that do not name it:
/// the words, and the units they can mean. Fixed, like the rest of the
/// rules, so what a line can be read as is predictable; a description that is
/// not here makes the router ask.
const KINDS: &[(&[&str], &[&str])] = &[
    (
        &["web", "website", "websites", "http", "https", "www"],
        &["nginx", "apache2", "httpd", "caddy", "lighttpd"],
    ),
    (
        &["database", "databases", "db", "sql", "postgres"],
        &["postgresql", "mysql", "mariadb", "mongod", "redis-server"],
    ),
    (
        &["container", "containers"],
        &["docker", "containerd", "podman"],
    ),
    (
        &["scheduler", "cron", "crontab", "jobs"],
        &["cron", "anacron", "atd"],
    ),
    (
        &["mail", "email", "smtp", "imap"],
        &["postfix", "exim4", "dovecot", "sendmail"],
    ),
    (&["printer", "printers", "printing", "print"], &["cups"]),
    (&["firewall"], &["ufw", "firewalld", "nftables"]),
    (&["bluetooth"], &["bluetooth"]),
    (&["dns"], &["systemd-resolved", "dnsmasq", "named", "bind9"]),
    (
        &["network", "networking", "wifi", "internet"],
        &["networkmanager", "systemd-networkd", "wpa_supplicant"],
    ),
    (
        &["sound", "audio"],
        &["pipewire", "pulseaudio", "wireplumber"],
    ),
    (&["remote", "login"], &["ssh"]),
];

/// The words of a line that can say what an action is on: after any polite
/// opening and the verb, less filler.
fn objects(words: &[String]) -> Vec<String> {
    let lower: Vec<String> = words.iter().map(|w| normalise(w)).collect();
    let mut rest: &[String] = &lower;
    while let Some(opening) = POLITE_OPENINGS
        .iter()
        .find(|o| rest.len() > o.len() && rest.iter().zip(o.iter()).all(|(w, o)| w == o))
    {
        rest = &rest[opening.len()..];
    }
    rest.iter()
        .skip(1)
        .filter(|w| !FILLER.contains(&w.as_str()))
        .cloned()
        .collect()
}

/// Does the line name what this action, picked by a second system, acts on?
///
/// The grammar keeps an action to what the line's verb can mean, but not to
/// what the line is about: told "restart the mail server" on a machine with
/// no mail server, a model can still pick one that is there. So an action
/// stands only when the line names its object: the unit by its name or an
/// alias, or by a word in [`KINDS`] for what it does; the package, the
/// zone's city or the host name itself; the journal or apt's cache for the
/// two cleanups. Otherwise the person is asked.
pub fn grounded(action: &Action, words: &[String], machine: &dyn Machine) -> bool {
    let objects = objects(words);
    let says = |options: &[&str]| objects.iter().any(|w| options.contains(&w.as_str()));
    let Some(arg) = action.arg.as_deref() else {
        return match action.kind {
            Kind::LogsTrim => says(&["log", "logs", "journal", "journald"]),
            Kind::PackagesClean => says(&["apt", "cache", "package", "packages"]),
            // Offered only for a line that names the machine (`family`).
            _ => true,
        };
    };
    match action.kind.spec().param {
        Param::Unit => names_unit(&objects, arg, machine),
        Param::Package | Param::InstalledPackage => objects.iter().any(|w| w == arg),
        Param::Timezone => {
            let city = arg.rsplit('/').next().unwrap_or(arg).replace('_', " ");
            objects.join(" ").contains(&city.to_lowercase())
        }
        Param::Hostname => objects.iter().any(|w| w == arg),
        Param::None => true,
    }
}

/// Do these words name this unit, by its name, an alias, or what it does?
fn names_unit(objects: &[String], unit: &str, machine: &dyn Machine) -> bool {
    let stem = unit.trim_end_matches(".service").to_lowercase();
    objects.iter().any(|w| {
        let singular = w.strip_suffix('s').unwrap_or(w);
        machine.unit(w).as_deref() == Some(unit)
            || KINDS.iter().any(|(said, units)| {
                (said.contains(&w.as_str()) || said.contains(&singular))
                    && units.contains(&stem.as_str())
            })
    })
}

/// The units a line could be naming: the only ones a second system's pick
/// would stand on (`grounded`), so the only ones worth offering it.
pub fn named_units(words: &[String], units: &[String], machine: &dyn Machine) -> Vec<String> {
    let objects = objects(words);
    units
        .iter()
        .filter(|unit| names_unit(&objects, unit, machine))
        .cloned()
        .collect()
}

fn normalise(word: &str) -> String {
    word.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | '"'))
        .to_lowercase()
        .replace('’', "'")
}

/// Is this line language at all? The gate in front of everything else.
pub fn is_language(words: &[String]) -> bool {
    if words.len() < 2 {
        return false;
    }
    let first = &words[0];
    if first.starts_with('-') || first.contains('/') || first.contains('=') {
        return false;
    }
    let lead = normalise(first);
    let asks = words.last().is_some_and(|w| w.ends_with('?'));
    asks || [QUESTION_WORDS, BUILD_WORDS, ACTION_WORDS, OTHER_STARTERS]
        .iter()
        .any(|list| list.contains(&lead.as_str()))
}

pub fn decide(words: &[String], machine: &dyn Machine) -> Option<Rule> {
    if !is_language(words) {
        return None;
    }
    let lower: Vec<String> = words.iter().map(|w| normalise(w)).collect();
    let asks = words.last().is_some_and(|w| w.ends_with('?'));

    let mut rest: &[String] = &lower;
    while let Some(opening) = POLITE_OPENINGS
        .iter()
        .find(|o| rest.len() > o.len() && rest.iter().zip(o.iter()).all(|(w, o)| w == o))
    {
        rest = &rest[opening.len()..];
    }
    let lead = rest[0].as_str();

    // Anything that recurs is a standing order, whatever its verb: "restart
    // nginx every night" is something to build, not to do once.
    let recurring = lower.iter().any(|w| {
        matches!(
            w.as_str(),
            "nightly" | "daily" | "weekly" | "hourly" | "monthly" | "every" | "whenever"
        )
    });
    if recurring && !QUESTION_WORDS.contains(&lead) && !asks {
        return Some(Rule::Settled(Route::Build));
    }

    if ACTION_WORDS.contains(&lead) {
        return Some(match action(rest, machine) {
            Some(Ok(route)) => Rule::Settled(route),
            Some(Err(())) | None => Rule::Unclear {
                may_be: family(lead, rest),
            },
        });
    }
    if BUILD_WORDS.contains(&lead) {
        return Some(Rule::Settled(Route::Build));
    }
    if QUESTION_WORDS.contains(&lead) || asks {
        return Some(Rule::Settled(Route::Question));
    }
    Some(Rule::Unclear { may_be: Vec::new() })
}

/// The actions a verb can mean. The model chooses among these or none.
/// Restarting or shutting down the machine is offered only when the line
/// names the machine: "restart the web server" must never become a reboot.
fn family(verb: &str, rest: &[String]) -> Vec<Kind> {
    let off = rest.iter().any(|w| w == "off" || w == "down");
    let names_machine = rest.iter().any(|w| MACHINE_WORDS.contains(&w.as_str()));
    match verb {
        "restart" | "reboot" if names_machine => vec![Kind::Reboot],
        "restart" | "reboot" => vec![Kind::ServiceRestart],
        "start" | "launch" | "run" => vec![Kind::ServiceStart],
        "stop" => vec![Kind::ServiceStop, Kind::ServiceDisable],
        "enable" => vec![Kind::ServiceEnable],
        "disable" => vec![Kind::ServiceDisable],
        "install" => vec![Kind::PackageInstall],
        "uninstall" | "purge" | "remove" | "delete" => vec![Kind::PackageRemove],
        "shut" | "power" | "turn" if off && names_machine => vec![Kind::PowerOff],
        "shut" | "power" | "turn" if off => vec![Kind::ServiceStop, Kind::ServiceDisable],
        "set" | "change" | "rename" => vec![Kind::TimezoneSet, Kind::HostnameSet],
        "clean" | "clear" | "trim" | "shrink" | "vacuum" | "empty" | "free" => {
            vec![Kind::LogsTrim, Kind::PackagesClean]
        }
        _ => Vec::new(),
    }
}

/// Read an action from a line that starts with an action word. `None`: not
/// an action after all. `Err`: an action word, but not one the rules can
/// finish on their own.
fn action(rest: &[String], machine: &dyn Machine) -> Option<Result<Route, ()>> {
    let verb = rest[0].as_str();
    let has = |w: &str| rest.iter().any(|r| r == w);
    let objects: Vec<&str> = rest[1..]
        .iter()
        .map(String::as_str)
        .filter(|w| !FILLER.contains(w))
        .collect();
    let only_the_machine = !objects.is_empty() && objects.iter().all(|w| MACHINE_WORDS.contains(w));
    // "... to <value>", for setting things.
    let value = rest
        .iter()
        .position(|w| w == "to")
        .map(|at| rest[at + 1..].join(" "))
        .filter(|v| !v.is_empty());

    let kind = match verb {
        "restart" | "reboot" if only_the_machine => Kind::Reboot,
        "restart" | "reboot" => Kind::ServiceRestart,
        "start" | "launch" => Kind::ServiceStart,
        "stop" => Kind::ServiceStop,
        "enable" => Kind::ServiceEnable,
        "disable" => Kind::ServiceDisable,
        "install" => Kind::PackageInstall,
        "uninstall" | "purge" => Kind::PackageRemove,
        "remove" | "delete" => {
            // Only a package that is installed; "remove old files" is not one.
            if objects.iter().any(|o| machine.package_installed(o)) {
                Kind::PackageRemove
            } else {
                return Some(Err(()));
            }
        }
        "shut" | "power" | "turn" if has("off") || has("down") => {
            if objects.is_empty() || only_the_machine {
                Kind::PowerOff
            } else {
                return Some(Err(()));
            }
        }
        "set" | "change" => {
            let joined = rest.join(" ");
            if joined.contains("timezone") || joined.contains("time zone") {
                return Some(finish(Kind::TimezoneSet, value.as_deref(), machine));
            }
            if joined.contains("hostname")
                || joined.contains("host name")
                || MACHINE_WORDS
                    .iter()
                    .any(|m| joined.contains(&format!("{m} name")))
            {
                return Some(finish(Kind::HostnameSet, value.as_deref(), machine));
            }
            return Some(Err(()));
        }
        "rename" if objects.iter().any(|o| MACHINE_WORDS.contains(o)) => {
            return Some(finish(Kind::HostnameSet, value.as_deref(), machine));
        }
        "clean" | "clear" | "trim" | "shrink" | "vacuum" | "empty" => {
            if has("log") || has("logs") || has("journal") {
                Kind::LogsTrim
            } else if has("cache") && (has("apt") || has("package") || has("packages")) {
                Kind::PackagesClean
            } else {
                return Some(Err(()));
            }
        }
        _ => return Some(Err(())),
    };

    let spec = kind.spec();
    match spec.param {
        crate::actions::Param::None => {
            // "restart the computer" is a reboot; "restart" alone is unclear.
            if matches!(kind, Kind::LogsTrim | Kind::PackagesClean)
                || objects.is_empty()
                || only_the_machine
            {
                Some(finish(kind, None, machine))
            } else {
                Some(Err(()))
            }
        }
        _ => {
            // The first word the machine recognises is the object.
            for object in &objects {
                match resolve(kind, Some(object), machine) {
                    Ok(action) => return Some(Ok(Route::Action(action))),
                    // It exists, and may not be touched: say so, do not guess.
                    Err(why) if refusal(&why) => return Some(Ok(Route::Refused(why))),
                    Err(_) => continue,
                }
            }
            Some(Err(()))
        }
    }
}

fn finish(kind: Kind, value: Option<&str>, machine: &dyn Machine) -> Result<Route, ()> {
    match resolve(kind, value, machine) {
        Ok(action) => Ok(Route::Action(action)),
        Err(why) if refusal(&why) => Ok(Route::Refused(why)),
        Err(_) => Err(()),
    }
}

/// A resolve error that is a refusal rather than a miss: the thing exists,
/// and Omnia will not do that to it.
pub fn refusal(why: &str) -> bool {
    why.contains("will not") || why.contains("already installed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_machine_is_only_offered_for_shutting_down_when_it_is_named() {
        let lower = |l: &str| words(l);
        assert_eq!(
            family("restart", &lower("restart the web server")),
            vec![Kind::ServiceRestart]
        );
        assert_eq!(
            family("turn", &lower("turn off bluetooth")),
            vec![Kind::ServiceStop, Kind::ServiceDisable]
        );
        assert_eq!(
            family("turn", &lower("turn off the laptop please")),
            vec![Kind::PowerOff]
        );
        assert!(family("update", &lower("update everything")).is_empty());
    }

    #[test]
    fn a_picked_action_must_be_on_what_the_line_names() {
        let m = crate::actions::Fake::typical();
        let on = |kind, arg: Option<&str>, line: &str| {
            let words: Vec<String> = line.split_whitespace().map(String::from).collect();
            grounded(
                &Action {
                    kind,
                    arg: arg.map(String::from),
                },
                &words,
                &m,
            )
        };
        let nginx = Some("nginx.service");
        // Named, by name, alias, or by what it does.
        assert!(on(Kind::ServiceStop, nginx, "turn off nginx"));
        assert!(on(
            Kind::ServiceRestart,
            Some("ssh.service"),
            "restart sshd please"
        ));
        assert!(on(Kind::ServiceRestart, nginx, "restart the web server"));
        assert!(on(
            Kind::ServiceRestart,
            nginx,
            "restart the thing that serves websites"
        ));
        assert!(on(
            Kind::ServiceStart,
            Some("postgresql.service"),
            "start the database"
        ));
        assert!(on(
            Kind::ServiceStop,
            Some("cron.service"),
            "stop the scheduler"
        ));
        assert!(on(
            Kind::ServiceRestart,
            Some("docker.service"),
            "restart the container service"
        ));
        // Not named: what models picked on the frozen set.
        assert!(!on(
            Kind::ServiceRestart,
            Some("omnia-modeld.service"),
            "restart the mail server"
        ));
        assert!(!on(Kind::ServiceRestart, nginx, "restart the mail server"));
        assert!(!on(Kind::ServiceRestart, nginx, "restart everything"));
        assert!(!on(Kind::ServiceDisable, nginx, "turn off the firewall"));
        assert!(!on(
            Kind::ServiceStart,
            Some("cron.service"),
            "run the backup now"
        ));
        assert!(!on(Kind::LogsTrim, None, "clean up my home folder"));
        assert!(on(Kind::LogsTrim, None, "clean up the old logs"));
        assert!(on(Kind::PackagesClean, None, "please empty the apt cache"));
        // Values the line must contain.
        assert!(on(
            Kind::PackageInstall,
            Some("htop"),
            "please install htop for me"
        ));
        assert!(!on(
            Kind::PackageInstall,
            Some("htop"),
            "please install a web browser"
        ));
        assert!(on(
            Kind::TimezoneSet,
            Some("America/New_York"),
            "change the zone to new york"
        ));
        assert!(!on(
            Kind::TimezoneSet,
            Some("Asia/Karachi"),
            "change my password"
        ));
        assert!(!on(
            Kind::HostnameSet,
            Some("workbench"),
            "change my password"
        ));
        // The machine itself, which `family` only offers when it is named.
        assert!(on(Kind::Reboot, None, "restart the computer"));
    }

    #[test]
    fn only_the_units_a_line_could_name_are_offered() {
        let m = crate::actions::Fake::typical();
        let units = crate::actions::Machine::units(&m);
        let named = |line: &str| {
            let words: Vec<String> = line.split_whitespace().map(String::from).collect();
            named_units(&words, &units, &m)
        };
        assert_eq!(named("restart the database"), ["postgresql.service"]);
        assert_eq!(named("stop the web server"), ["nginx.service"]);
        assert_eq!(named("turn off nginx"), ["nginx.service"]);
        assert!(named("restart the mail server").is_empty());
        assert!(named("restart everything").is_empty());
    }
}
