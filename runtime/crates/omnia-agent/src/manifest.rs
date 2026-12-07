//! An agent's manifest: what it is, how it runs, and what it may have.
//!
//! ```toml
//! name = "hello"
//! version = "0.1.0"
//! description = "Asks the model for a sentence and keeps the last one"
//!
//! [run]
//! exec = ["./hello.sh"]        # relative to the agent's directory, or absolute
//! schedule = "hourly"          # optional: run on a timer instead of always
//!
//! [model]                      # optional: without it, no model at all
//! tokens_per_day = 20000
//! max_tokens_per_request = 256
//!
//! [reach]                      # optional
//! read = ["/var/lib/omnia/events.jsonl"]
//! network = false
//!
//! [resources]                  # optional; these are the defaults
//! memory_max = "512M"
//! cpu_quota = "50%"
//! tasks_max = 64
//! ```
//!
//! Everything an agent may do is read from here and checked; none of it is
//! written into its unit by hand. It writes only to its own state directory:
//! a dynamic user owns nothing else on the machine, and handing it a path to
//! write would hand it whatever is already there.

use std::path::{Component, Path};

use serde::Deserialize;

use crate::{budget_from, valid_name, ModelBudget};

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub run: Run,
    #[serde(default)]
    pub model: Option<toml::Table>,
    #[serde(default)]
    pub reach: Reach,
    #[serde(default)]
    pub resources: Resources,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub exec: Vec<String>,
    #[serde(default)]
    pub schedule: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reach {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub network: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub memory_max: Option<String>,
    pub cpu_quota: Option<String>,
    pub tasks_max: Option<u32>,
}

/// The limits an agent runs under, defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub memory_max: String,
    pub cpu_quota: String,
    pub tasks_max: u32,
}

/// Paths an agent may never read, whatever it declares. The secrets floor in
/// omnia-sandbox applies on top of this; these are the system's own records
/// and the doors to the model server's insides.
const UNREADABLE: [&str; 5] = [
    "/var/lib/omnia/changes.jsonl",
    "/run/omnia-modeld/llama",
    "/etc/omnia/agents",
    "/var/lib/private",
    "/sys/fs/bpf",
];

impl Manifest {
    pub fn parse(text: &str) -> Result<Manifest, String> {
        let manifest: Manifest =
            toml::from_str(text).map_err(|e| format!("agent.toml does not parse: {e}"))?;
        manifest.check()?;
        // The [model] section is read by the model server with its own
        // parser; check it here with the same one, so a bad budget is
        // refused at install and not at the first request.
        budget_from(text, None)?;
        Ok(manifest)
    }

    pub fn budget(&self) -> Option<ModelBudget> {
        let text = toml::to_string(&toml::Table::from_iter(
            self.model
                .clone()
                .map(|m| ("model".to_string(), toml::Value::Table(m))),
        ))
        .ok()?;
        budget_from(&text, None).ok().flatten()
    }

    pub fn package(&self) -> String {
        format!("omnia-agent-{}", self.name)
    }

    pub fn unit(&self) -> String {
        format!("omnia-agent-{}.service", self.name)
    }

    pub fn timer(&self) -> Option<String> {
        self.run
            .schedule
            .as_ref()
            .map(|_| format!("omnia-agent-{}.timer", self.name))
    }

    /// Where its files are installed.
    pub fn home(&self) -> String {
        format!("/usr/lib/omnia/agents/{}", self.name)
    }

    pub fn limits(&self) -> Limits {
        Limits {
            memory_max: self
                .resources
                .memory_max
                .clone()
                .unwrap_or_else(|| "512M".into()),
            cpu_quota: self
                .resources
                .cpu_quota
                .clone()
                .unwrap_or_else(|| "50%".into()),
            tasks_max: self.resources.tasks_max.unwrap_or(64),
        }
    }

    fn check(&self) -> Result<(), String> {
        if !valid_name(&self.name) {
            return Err(format!(
                "name {:?}: lower case letters, digits and single dashes, starting with a \
                 letter, at most 32",
                self.name
            ));
        }
        if !valid_version(&self.version) {
            return Err(format!(
                "version {:?}: start with a digit; letters, digits and . + ~ - after that",
                self.version
            ));
        }
        let description = self.description.trim();
        if description.is_empty() || description.len() > 120 || description.contains('\n') {
            return Err("description: one line, 1 to 120 characters".into());
        }

        let Some(program) = self.run.exec.first() else {
            return Err("run.exec is empty: it names the program and its arguments".into());
        };
        for word in &self.run.exec {
            if word.is_empty() || word.contains(['\n', '\0']) {
                return Err(format!("run.exec: {word:?} is not a usable argument"));
            }
        }
        let program_path = Path::new(program);
        if program_path.is_relative() && !inside(program_path) {
            return Err(format!(
                "run.exec: {program} must stay inside the agent's directory"
            ));
        }
        if let Some(schedule) = &self.run.schedule {
            let ok = !schedule.is_empty()
                && schedule.len() <= 64
                && schedule
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " :*,./-~".contains(c));
            if !ok {
                return Err(format!(
                    "run.schedule {schedule:?} is not a systemd calendar (e.g. hourly, daily, \
                     *:0/15)"
                ));
            }
        }

        for path in &self.reach.read {
            check_read(path)?;
        }

        let limits = self.limits();
        let memory_ok = limits
            .memory_max
            .strip_suffix(['K', 'M', 'G'])
            .unwrap_or(&limits.memory_max)
            .parse::<u64>()
            .is_ok_and(|n| n > 0);
        if !memory_ok {
            return Err(format!(
                "resources.memory_max {:?}: a number with K, M or G, like 256M",
                limits.memory_max
            ));
        }
        let cpu_ok = limits
            .cpu_quota
            .strip_suffix('%')
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|n| (1..=400).contains(&n));
        if !cpu_ok {
            return Err(format!(
                "resources.cpu_quota {:?}: a percentage of one CPU, 1% to 400%",
                limits.cpu_quota
            ));
        }
        if !(1..=4096).contains(&limits.tasks_max) {
            return Err(format!(
                "resources.tasks_max {}: 1 to 4096",
                limits.tasks_max
            ));
        }
        Ok(())
    }
}

fn inside(path: &Path) -> bool {
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn check_read(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !p.is_absolute()
        || path == "/"
        || p.components().any(|c| matches!(c, Component::ParentDir))
        || path.contains(['\n', '\0', ' '])
    {
        return Err(format!(
            "reach.read: {path:?} must be an absolute path, without .. or spaces, and not /"
        ));
    }
    if path.starts_with("/dev") {
        return Err(format!(
            "reach.read: {path} is a device; agents are given no hardware"
        ));
    }
    for refused in UNREADABLE {
        if p.starts_with(refused) || Path::new(refused).starts_with(p) {
            return Err(format!(
                "reach.read: {path} would show an agent {refused}, which no agent may read"
            ));
        }
    }
    Ok(())
}

fn valid_version(version: &str) -> bool {
    let mut chars = version.chars();
    chars.next().is_some_and(|c| c.is_ascii_digit())
        && version.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || ".+~-".contains(c))
}

/// Debian's version order, asked of dpkg itself, which is the authority on
/// it. Plain text order only where there is no dpkg.
pub fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let status = std::process::Command::new("dpkg")
        .args(["--compare-versions", left, "lt", right])
        .status();
    match status {
        Ok(s) if s.success() => std::cmp::Ordering::Less,
        Ok(_) if left == right => std::cmp::Ordering::Equal,
        Ok(_) => {
            let equal = std::process::Command::new("dpkg")
                .args(["--compare-versions", left, "eq", right])
                .status()
                .is_ok_and(|s| s.success());
            if equal {
                std::cmp::Ordering::Equal
            } else {
                std::cmp::Ordering::Greater
            }
        }
        Err(_) => left.cmp(right),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
name = "hello"
version = "0.1.0"
description = "Asks the model for a sentence"

[run]
exec = ["./hello.sh", "--once"]

[model]
tokens_per_day = 2000
max_tokens_per_request = 32

[reach]
read = ["/var/lib/omnia/events.jsonl"]
"#;

    #[test]
    fn a_good_manifest_reads_with_its_defaults() {
        let manifest = Manifest::parse(GOOD).unwrap();
        assert_eq!(manifest.package(), "omnia-agent-hello");
        assert_eq!(manifest.unit(), "omnia-agent-hello.service");
        assert_eq!(manifest.timer(), None);
        assert_eq!(
            manifest.budget(),
            Some(ModelBudget {
                tokens_per_day: 2000,
                max_tokens_per_request: 32
            })
        );
        assert_eq!(
            manifest.limits(),
            Limits {
                memory_max: "512M".into(),
                cpu_quota: "50%".into(),
                tasks_max: 64
            }
        );
    }

    fn with(replace: &str, by: &str) -> Result<Manifest, String> {
        assert!(GOOD.contains(replace), "{replace}");
        Manifest::parse(&GOOD.replace(replace, by))
    }

    #[test]
    fn what_a_manifest_may_not_say() {
        let refused = [
            ("name = \"hello\"", "name = \"Hello\""),
            ("version = \"0.1.0\"", "version = \"v1\""),
            (
                "description = \"Asks the model for a sentence\"",
                "description = \"\"",
            ),
            ("exec = [\"./hello.sh\", \"--once\"]", "exec = []"),
            (
                "exec = [\"./hello.sh\", \"--once\"]",
                "exec = [\"../escape.sh\"]",
            ),
            ("[run]", "[run]\nschedule = \"daily; rm -rf /\""),
            ("tokens_per_day = 2000", "tokens_per_day = 2000\nmax = 1"),
            ("max_tokens_per_request = 32", "max_tokens_per_request = 0"),
            (
                "read = [\"/var/lib/omnia/events.jsonl\"]",
                "read = [\"/var/lib/omnia/changes.jsonl\"]",
            ),
            (
                "read = [\"/var/lib/omnia/events.jsonl\"]",
                "read = [\"/run/omnia-modeld\"]",
            ),
            ("read = [\"/var/lib/omnia/events.jsonl\"]", "read = [\"/\"]"),
            (
                "read = [\"/var/lib/omnia/events.jsonl\"]",
                "read = [\"/dev/sda\"]",
            ),
            (
                "read = [\"/var/lib/omnia/events.jsonl\"]",
                "read = [\"/etc/../etc/shadow\"]",
            ),
            ("[reach]", "[reach]\nwrite = [\"/tmp\"]"),
            ("[reach]", "[resources]\nmemory_max = \"lots\"\n[reach]"),
            ("[reach]", "[resources]\ncpu_quota = \"900%\"\n[reach]"),
            ("[reach]", "[resources]\ntasks_max = 0\n[reach]"),
            ("[reach]", "[privileges]\nroot = true\n[reach]"),
        ];
        for (from, to) in refused {
            assert!(with(from, to).is_err(), "accepted: {to}");
        }
    }

    #[test]
    fn a_schedule_makes_a_timer() {
        let manifest = with("[run]", "[run]\nschedule = \"*:0/15\"").unwrap();
        assert_eq!(manifest.timer().as_deref(), Some("omnia-agent-hello.timer"));
    }

    #[test]
    fn no_model_section_is_no_budget() {
        let manifest = Manifest::parse(&GOOD.replace(
            "[model]\ntokens_per_day = 2000\nmax_tokens_per_request = 32\n",
            "",
        ))
        .unwrap();
        assert_eq!(manifest.budget(), None);
    }

    #[test]
    fn versions_compare_as_debian_does() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("0.2.0", "0.10.0"), Less);
        assert_eq!(compare_versions("1.0", "1.0"), Equal);
        assert_eq!(compare_versions("1.0~rc1", "1.0"), Less);
        assert_eq!(compare_versions("2", "1.9"), Greater);
    }
}
