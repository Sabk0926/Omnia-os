//! The event journal: everything the daemon saw, one JSON line each.
//!
//! Kernel events carry a monotonic timestamp, which orders them but means
//! nothing to a person; the journal adds the wall-clock second it arrived.
//! It is bounded: at 5 MB it moves to `events.jsonl.1`, replacing the one
//! before, so a machine that is unhappy for a month does not fill its own
//! disk describing it.
//!
//! Readable by everyone. What it holds today (failed units, pressure,
//! temperature) is what `systemctl --failed` and `df` already show any user.
//! An event kind that names other people's processes must change that first.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use omnia_abi::Event;
use serde_json::json;

const LIMIT: u64 = 5 * 1024 * 1024;

pub struct Journal {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    /// Lines written since the daemon started.
    pub written: u64,
}

impl Journal {
    pub fn open(path: &Path) -> Journal {
        let mut journal = Journal {
            path: path.to_path_buf(),
            file: None,
            size: 0,
            written: 0,
        };
        journal.reopen();
        journal
    }

    fn reopen(&mut self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o644)
            .open(&self.path)
            .map_err(|e| {
                omnia_core::warn!(
                    "omniad",
                    "cannot write {}: {e}; events are logged only",
                    self.path.display()
                )
            })
            .ok();
        self.size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
    }

    /// Record one event. `via` says how it arrived: "kernel" through the
    /// module's ring, "daemon" straight from a sensor when there is no ring.
    pub fn record(&mut self, event: &Event, via: &str) {
        let line = entry(event, via, omnia_registry::now_epoch_seconds()).to_string();
        omnia_core::info!("omniad", "{}", event.describe());
        if self.size + line.len() as u64 > LIMIT {
            let _ = std::fs::rename(&self.path, rotated(&self.path));
            self.reopen();
        }
        if let Some(file) = &mut self.file {
            if writeln!(file, "{line}").is_ok() {
                self.size += line.len() as u64 + 1;
                self.written += 1;
            }
        }
    }
}

pub fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

pub fn entry(event: &Event, via: &str, at: u64) -> serde_json::Value {
    json!({
        "at": at,
        "seq": event.seq,
        "type": event.kind.label(),
        "severity": event.severity.label(),
        "pid": event.pid,
        "uid": event.uid,
        "comm": event.comm,
        "arg0": event.arg0,
        "arg1": event.arg1,
        "payload": event.payload,
        "via": via,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_abi::{EventType, Severity};

    #[test]
    fn events_are_appended_as_json_lines_and_rotated_when_large() {
        let dir = std::env::temp_dir().join(format!("omniad-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("events.jsonl");
        let mut journal = Journal::open(&path);
        let event = Event::emit(EventType::UnitFail, Severity::Error, "nginx.service");
        journal.record(&event, "kernel");
        let text = std::fs::read_to_string(&path).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(line["type"], "unit_fail");
        assert_eq!(line["payload"], "nginx.service");
        assert_eq!(line["via"], "kernel");

        // Force the limit: the next line moves the file aside.
        journal.size = LIMIT;
        journal.record(&event, "daemon");
        assert!(rotated(&path).exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        assert_eq!(journal.written, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
