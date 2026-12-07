//! Tokens used today, per agent.
//!
//! A token here is one the model worked on: a prompt token it read (not one
//! it found in its cache) or one it generated. On a CPU, reading a long prompt
//! is most of the work, so a budget that only counted generated tokens would
//! let an agent send 8000-token prompts for free.
//!
//! Kept in the service's state directory (`$STATE_DIRECTORY`, which systemd
//! sets) so a restart does not hand every agent a fresh day. Without one --
//! run by hand -- it is kept in memory only.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const SECONDS_PER_DAY: u64 = 86_400;

pub fn today() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / SECONDS_PER_DAY)
        .unwrap_or(0)
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Day {
    /// Days since 1970-01-01, UTC.
    day: u64,
    people: u64,
    agents: BTreeMap<String, u64>,
}

#[derive(Debug)]
pub struct Usage {
    current: Day,
    path: Option<PathBuf>,
}

impl Usage {
    pub fn load(path: Option<PathBuf>) -> Usage {
        let current = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut usage = Usage { current, path };
        usage.roll(today());
        usage
    }

    /// From `$STATE_DIRECTORY`, when systemd set one.
    pub fn from_environment() -> Usage {
        let path = std::env::var_os("STATE_DIRECTORY")
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("usage.json"));
        Usage::load(path)
    }

    fn roll(&mut self, day: u64) {
        if self.current.day != day {
            self.current = Day {
                day,
                ..Day::default()
            };
        }
    }

    pub fn used(&mut self, agent: &str) -> u64 {
        self.used_on(today(), agent)
    }

    fn used_on(&mut self, day: u64, agent: &str) -> u64 {
        self.roll(day);
        self.current.agents.get(agent).copied().unwrap_or(0)
    }

    /// Count tokens against an agent, or against people when `agent` is
    /// `None`, and write it down.
    pub fn charge(&mut self, agent: Option<&str>, tokens: u64) {
        self.charge_on(today(), agent, tokens);
        self.save();
    }

    fn charge_on(&mut self, day: u64, agent: Option<&str>, tokens: u64) {
        self.roll(day);
        match agent {
            Some(name) => {
                let used = self.current.agents.entry(name.to_string()).or_default();
                *used = used.saturating_add(tokens);
            }
            None => self.current.people = self.current.people.saturating_add(tokens),
        }
    }

    pub fn people(&mut self) -> u64 {
        self.roll(today());
        self.current.people
    }

    pub fn agents(&mut self) -> BTreeMap<String, u64> {
        self.roll(today());
        self.current.agents.clone()
    }

    /// Written whole and renamed into place.
    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let Ok(text) = serde_json::to_string(&self.current) else {
            return;
        };
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, text).is_ok() {
            let _ = std::fs::rename(&temporary, path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_day_starts_at_zero() {
        let mut usage = Usage::load(None);
        usage.charge_on(100, Some("a"), 40);
        usage.charge_on(100, Some("a"), 2);
        usage.charge_on(100, None, 7);
        assert_eq!(usage.used_on(100, "a"), 42);
        assert_eq!(usage.current.people, 7);
        assert_eq!(usage.used_on(101, "a"), 0);
        assert_eq!(usage.current.people, 0);
    }

    #[test]
    fn it_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("omnia-usage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        let mut usage = Usage::load(Some(path.clone()));
        usage.charge(Some("a"), 5);
        let mut again = Usage::load(Some(path));
        assert_eq!(again.used("a"), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_file_is_a_fresh_day() {
        let dir = std::env::temp_dir().join(format!("omnia-usage-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        std::fs::write(&path, "{not json").unwrap();
        let mut usage = Usage::load(Some(path));
        assert_eq!(usage.used("a"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
