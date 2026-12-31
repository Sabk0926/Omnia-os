//! The change ledger: one append-only JSON-lines file per machine.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::chain::{hash_hex, GENESIS};

/// The agent that asked, as it named itself.
///
/// Self-reported, so it is a label rather than an identity: it says which
/// client was connected, not that the client is who it claims. It is recorded
/// separately from the requester on purpose. An agent acting under a person's
/// account is still an agent, and an auditor needs to tell the two apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    #[serde(default)]
    pub version: String,
}

/// What the capability's own test showed when it was proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub asserts: String,
    pub passed: bool,
    pub detail: String,
}

/// One thing that happened to a change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// An agent asked for a change and it was validated and proven, but
    /// nothing on the machine has changed yet.
    Proposed {
        agent: Agent,
        /// The account the change would run as.
        requester: String,
        intent: String,
        /// The plan exactly as submitted: parts and their arguments.
        plan: serde_json::Value,
        /// What it may touch, derived from the parts rather than claimed.
        reach: serde_json::Value,
        proof: ProofRecord,
    },
    /// A person said yes. `via` is how: a terminal confirmation, for now.
    Approved {
        approver: String,
        via: String,
    },
    Rejected {
        by: String,
        reason: String,
    },
    /// The package is installed.
    Applied {
        package: String,
        version: String,
    },
    /// Approved but did not make it onto the machine.
    Failed {
        stage: String,
        reason: String,
    },
    /// Taken back off the machine.
    Removed {
        by: String,
        package: String,
    },
    /// A person said yes to one of the vetted actions, and it is about to
    /// run. Recorded before it runs, with the command and how to reverse it,
    /// so an action whose process dies -- the terminal closed, the machine
    /// rebooted -- still shows that it started.
    Acting {
        by: String,
        /// What they typed, when it came from the shell.
        line: String,
        action: String,
        argument: Option<String>,
        command: Vec<String>,
        undo: Option<Vec<String>>,
    },
    /// How it went.
    Acted {
        succeeded: bool,
        detail: String,
    },
    /// The daemon found something it would fix but may not on its own, and
    /// wrote down exactly what it would run. Nothing has changed. A person
    /// runs it with `omni approve`, which records `Acting` on the same change,
    /// or declines it with `omni reject`; the daemon withdraws it, as a
    /// rejection by itself, when the problem goes away on its own.
    Suggested {
        by: String,
        /// Why, in words: what it saw and why it did not act.
        because: String,
        action: String,
        argument: Option<String>,
        command: Vec<String>,
        undo: Option<Vec<String>>,
    },
    /// An action taken back, by running its recorded undo command.
    Reverted {
        by: String,
        command: Vec<String>,
        succeeded: bool,
        detail: String,
    },
    /// An event a newer version of Omnia wrote, which this one does not know.
    /// An update replaces `omni` while it runs, so the old one can meet what
    /// the new daemon has already written. It is checked by its hash like any
    /// other entry, so editing it is still caught; its change is left alone,
    /// since only a version that knows the event can say what may follow it.
    #[serde(other)]
    Unknown,
}

impl Event {
    fn name(&self) -> &'static str {
        match self {
            Event::Proposed { .. } => "proposed",
            Event::Approved { .. } => "approved",
            Event::Rejected { .. } => "rejected",
            Event::Applied { .. } => "applied",
            Event::Failed { .. } => "failed",
            Event::Removed { .. } => "removed",
            Event::Acting { .. } => "acting",
            Event::Acted { .. } => "acted",
            Event::Reverted { .. } => "reverted",
            Event::Suggested { .. } => "suggested",
            Event::Unknown => "unknown",
        }
    }
}

/// Where a change stands, after folding its events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Proposed,
    Approved,
    Rejected,
    Applied,
    Failed,
    Removed,
    /// An action started, and how it ended is not recorded: its process
    /// was killed, or it was a reboot.
    Acting,
    /// An action ran.
    Acted,
    /// An action was taken back.
    Reverted,
    /// An action written down for a person to run or decline.
    Suggested,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Proposed => "proposed",
            State::Approved => "approved",
            State::Rejected => "rejected",
            State::Applied => "applied",
            State::Failed => "failed",
            State::Removed => "removed",
            State::Acting => "started",
            State::Acted => "acted",
            State::Reverted => "reverted",
            State::Suggested => "needs you",
        }
    }

    /// The state `event` moves a change into, or `None` if it may not happen
    /// from here. This table is the whole policy: nothing is applied that was
    /// not approved, nothing is approved twice, and nothing comes back from
    /// rejected or removed.
    fn after(current: Option<State>, event: &Event) -> Option<State> {
        match (current, event) {
            (None, Event::Proposed { .. }) => Some(State::Proposed),
            (Some(State::Proposed), Event::Approved { .. }) => Some(State::Approved),
            (Some(State::Proposed), Event::Rejected { .. }) => Some(State::Rejected),
            (Some(State::Approved), Event::Applied { .. }) => Some(State::Applied),
            (Some(State::Approved), Event::Failed { .. }) => Some(State::Failed),
            (Some(State::Applied), Event::Removed { .. }) => Some(State::Removed),
            // An action is recorded as it starts, then its outcome. Only one
            // that worked can be taken back, and a failed undo leaves it where
            // it was.
            (None, Event::Acting { .. }) => Some(State::Acting),
            // A suggestion runs only as an action a person starts, and its
            // `Acting` entry names them: that entry is the approval.
            (None, Event::Suggested { .. }) => Some(State::Suggested),
            (Some(State::Suggested), Event::Acting { .. }) => Some(State::Acting),
            (Some(State::Suggested), Event::Rejected { .. }) => Some(State::Rejected),
            (Some(State::Acting), Event::Acted { succeeded, .. }) => Some(if *succeeded {
                State::Acted
            } else {
                State::Failed
            }),
            (
                Some(State::Acted),
                Event::Reverted {
                    succeeded: true, ..
                },
            ) => Some(State::Reverted),
            (
                Some(State::Acted),
                Event::Reverted {
                    succeeded: false, ..
                },
            ) => Some(State::Acted),
            _ => None,
        }
    }
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The hashed part of an entry. Field order is the serialisation order, and
/// so part of the hash: do not reorder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Body {
    seq: u64,
    at: u64,
    change: String,
    #[serde(flatten)]
    event: Event,
    prev: String,
}

/// One line of the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub seq: u64,
    /// Seconds since the epoch, UTC.
    pub at: u64,
    pub change: String,
    #[serde(flatten)]
    pub event: Event,
    pub prev: String,
    pub hash: String,
}

impl Entry {
    fn body(&self) -> Body {
        Body {
            seq: self.seq,
            at: self.at,
            change: self.change.clone(),
            event: self.event.clone(),
            prev: self.prev.clone(),
        }
    }
}

/// Everything known about one change, folded from its entries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub id: String,
    pub state: State,
    pub agent: Agent,
    pub requester: String,
    pub intent: String,
    pub plan: serde_json::Value,
    pub reach: serde_json::Value,
    pub proof: ProofRecord,
    pub proposed_at: u64,
    pub package: Option<String>,
    pub history: Vec<Entry>,
}

/// One action, folded from its entries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionRecord {
    pub id: String,
    pub state: State,
    pub at: u64,
    pub by: String,
    pub line: String,
    pub action: String,
    pub argument: Option<String>,
    pub command: Vec<String>,
    pub undo: Option<Vec<String>>,
    pub detail: String,
    /// For one the daemon suggested: what it saw, and why it did not act.
    pub because: Option<String>,
    pub history: Vec<Entry>,
}

impl ActionRecord {
    /// The few fields the inbox shows, for omniad's status file: the ledger
    /// itself is root's, and `omni` run by anyone should still say what was
    /// done and what is waiting.
    pub fn brief(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "state": self.state,
            "at": self.at,
            "by": self.by,
            "action": self.action,
            "argument": self.argument,
            "line": self.line,
            "because": self.because,
            "detail": self.detail,
        })
    }
}

/// What the inbox shows from the ledger: everything waiting for a person, and
/// what `by` did on its own since `since`, newest first, at most `limit`.
pub fn inbox(records: &[ActionRecord], by: &str, since: u64, limit: usize) -> serde_json::Value {
    let needs_you: Vec<_> = records
        .iter()
        .filter(|r| r.state == State::Suggested)
        .map(ActionRecord::brief)
        .collect();
    let did: Vec<_> = records
        .iter()
        .filter(|r| r.by == by && r.at >= since)
        .filter(|r| {
            matches!(
                r.state,
                State::Acting | State::Acted | State::Failed | State::Reverted
            )
        })
        .take(limit)
        .map(ActionRecord::brief)
        .collect();
    serde_json::json!({ "did": did, "needs_you": needs_you })
}

/// The chain checked out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verified {
    pub entries: u64,
}

#[derive(Debug)]
pub enum LedgerError {
    Io {
        context: String,
        source: std::io::Error,
    },
    /// The file does not hash the way it was written. Something edited it.
    Broken {
        line: u64,
        reason: String,
    },
    /// The event cannot happen from where the change is now.
    Transition {
        change: String,
        from: Option<State>,
        event: &'static str,
    },
    UnknownChange(String),
    /// The change has an event this version does not know.
    Newer(String),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LedgerError::Io { context, source } => write!(f, "{context}: {source}"),
            LedgerError::Broken { line, reason } => write!(
                f,
                "the change ledger is broken at line {line}: {reason}. \
                 Something other than omni has edited it"
            ),
            LedgerError::Transition {
                change,
                from: Some(state),
                event,
            } => write!(f, "change {change} is {state}; it cannot be {event} now"),
            LedgerError::Transition {
                change,
                from: None,
                event,
            } => write!(f, "there is no change {change} to mark {event}"),
            LedgerError::UnknownChange(id) => write!(f, "no change '{id}' in the ledger"),
            LedgerError::Newer(id) => write!(
                f,
                "change {id} was recorded by a newer version of Omnia than this one; \
                 update it (sudo omni update) to act on it"
            ),
        }
    }
}

impl std::error::Error for LedgerError {}

pub type Result<T> = std::result::Result<T, LedgerError>;

fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> LedgerError {
    let context = context.into();
    move |source| LedgerError::Io { context, source }
}

/// The ledger file.
///
/// Opening it does not read it; every operation reads what it needs, so two
/// processes appending at once (the MCP server and a person approving) see
/// each other's entries. Appends hold an exclusive lock for the read of the
/// last hash and the write of the new line, which is what keeps the chain a
/// chain under concurrency.
#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub fn open(path: &Path) -> Ledger {
        Ledger {
            path: path.to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Record `event` for `change`, if the change may move that way.
    pub fn record(&self, change: &str, event: Event) -> Result<Entry> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(io(format!("cannot create {}", parent.display())))?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o640)
            .open(&self.path)
            .map_err(io(format!("cannot open {}", self.path.display())))?;
        let _lock =
            Lock::exclusive(&file).map_err(io(format!("cannot lock {}", self.path.display())))?;

        file.seek(SeekFrom::Start(0))
            .map_err(io(format!("cannot read {}", self.path.display())))?;
        let entries = read_entries(&file, &self.path)?;

        if entries
            .iter()
            .any(|entry| entry.change == change && entry.event == Event::Unknown)
        {
            return Err(LedgerError::Newer(change.to_string()));
        }
        let current = fold_state(&entries, change);
        if State::after(current, &event).is_none() {
            return Err(LedgerError::Transition {
                change: change.to_string(),
                from: current,
                event: event.name(),
            });
        }

        let (seq, prev) = match entries.last() {
            Some(last) => (last.seq + 1, last.hash.clone()),
            None => (1, GENESIS.to_string()),
        };
        let body = Body {
            seq,
            at: now(),
            change: change.to_string(),
            event,
            prev,
        };
        let entry = seal(body);
        let mut line = serde_json::to_string(&entry).expect("entries always serialise");
        line.push('\n');
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_data())
            .map_err(io(format!("cannot write {}", self.path.display())))?;
        Ok(entry)
    }

    /// Every entry, after checking the whole chain.
    pub fn entries(&self) -> Result<Vec<Entry>> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io(format!("cannot open {}", self.path.display()))(e)),
        };
        read_entries(&file, &self.path)
    }

    /// Check every hash and link without folding anything.
    pub fn verify(&self) -> Result<Verified> {
        let entries = self.entries()?;
        Ok(Verified {
            entries: entries.len() as u64,
        })
    }

    /// Every change, newest first.
    pub fn changes(&self) -> Result<Vec<Change>> {
        let entries = self.entries()?;
        let mut order: Vec<String> = Vec::new();
        let mut by_id: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
        for entry in entries {
            if !by_id.contains_key(&entry.change) {
                order.push(entry.change.clone());
            }
            by_id.entry(entry.change.clone()).or_default().push(entry);
        }
        let mut changes: Vec<Change> = order
            .into_iter()
            .filter_map(|id| by_id.remove(&id).and_then(fold))
            .collect();
        changes.reverse();
        Ok(changes)
    }

    /// Every action, newest first.
    pub fn actions(&self) -> Result<Vec<ActionRecord>> {
        let entries = self.entries()?;
        let mut records: Vec<ActionRecord> = Vec::new();
        for entry in entries {
            match &entry.event {
                Event::Acting {
                    by,
                    line,
                    action,
                    argument,
                    command,
                    undo,
                } => match records.iter_mut().find(|r| r.id == entry.change) {
                    // A suggestion someone ran: it is that action now, and
                    // its history keeps why it was suggested.
                    Some(record) => {
                        record.state = State::Acting;
                        record.at = entry.at;
                        record.by = by.clone();
                        record.line = line.clone();
                        record.command = command.clone();
                        record.undo = undo.clone();
                        record.history.push(entry.clone());
                    }
                    None => records.push(ActionRecord {
                        id: entry.change.clone(),
                        state: State::Acting,
                        at: entry.at,
                        by: by.clone(),
                        line: line.clone(),
                        action: action.clone(),
                        argument: argument.clone(),
                        command: command.clone(),
                        undo: undo.clone(),
                        detail: String::new(),
                        because: None,
                        history: vec![entry.clone()],
                    }),
                },
                Event::Suggested {
                    by,
                    because,
                    action,
                    argument,
                    command,
                    undo,
                } => records.push(ActionRecord {
                    id: entry.change.clone(),
                    state: State::Suggested,
                    at: entry.at,
                    by: by.clone(),
                    line: String::new(),
                    action: action.clone(),
                    argument: argument.clone(),
                    command: command.clone(),
                    undo: undo.clone(),
                    detail: String::new(),
                    because: Some(because.clone()),
                    history: vec![entry.clone()],
                }),
                Event::Rejected { by, reason } => {
                    if let Some(record) = records.iter_mut().find(|r| r.id == entry.change) {
                        record.state = State::Rejected;
                        record.detail = format!("{by}: {reason}");
                        record.history.push(entry.clone());
                    }
                }
                Event::Acted { succeeded, detail } => {
                    if let Some(record) = records.iter_mut().find(|r| r.id == entry.change) {
                        record.state = if *succeeded {
                            State::Acted
                        } else {
                            State::Failed
                        };
                        record.detail = detail.clone();
                        record.history.push(entry.clone());
                    }
                }
                Event::Reverted { succeeded, .. } => {
                    if let Some(record) = records.iter_mut().find(|r| r.id == entry.change) {
                        if *succeeded {
                            record.state = State::Reverted;
                        }
                        record.history.push(entry.clone());
                    }
                }
                _ => {}
            }
        }
        records.reverse();
        Ok(records)
    }

    pub fn action(&self, id: &str) -> Result<ActionRecord> {
        self.actions()?
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| LedgerError::UnknownChange(id.to_string()))
    }

    pub fn change(&self, id: &str) -> Result<Change> {
        self.changes()?
            .into_iter()
            .find(|change| change.id == id)
            .ok_or_else(|| LedgerError::UnknownChange(id.to_string()))
    }
}

fn seal(body: Body) -> Entry {
    let bytes = serde_json::to_vec(&body).expect("bodies always serialise");
    let hash = hash_hex(&body.prev, &bytes);
    Entry {
        seq: body.seq,
        at: body.at,
        change: body.change,
        event: body.event,
        prev: body.prev,
        hash,
    }
}

/// Read and check every line. Any break is an error, not a skipped line: a
/// ledger that quietly drops what it cannot verify is worse than none.
fn read_entries(file: &File, path: &Path) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut expected_prev = GENESIS.to_string();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let number = index as u64 + 1;
        let line = line.map_err(io(format!("cannot read {}", path.display())))?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Entry = serde_json::from_str(&line).map_err(|e| LedgerError::Broken {
            line: number,
            reason: format!("not a ledger entry ({e})"),
        })?;
        let want_seq = entries.last().map_or(1, |last| last.seq + 1);
        if entry.seq != want_seq {
            return Err(LedgerError::Broken {
                line: number,
                reason: format!("expected entry {want_seq}, found {}", entry.seq),
            });
        }
        if entry.prev != expected_prev {
            return Err(LedgerError::Broken {
                line: number,
                reason: "it does not follow from the entry before it".into(),
            });
        }
        let body = match entry.event {
            // Its fields are not known here, so it cannot be written out again
            // to hash: its line is what was hashed, less the hash at its end.
            Event::Unknown => {
                as_written(&line, &entry.hash).ok_or_else(|| LedgerError::Broken {
                    line: number,
                    reason: "it does not end with its hash".into(),
                })?
            }
            _ => serde_json::to_vec(&entry.body()).expect("bodies always serialise"),
        };
        if hash_hex(&entry.prev, &body) != entry.hash {
            return Err(LedgerError::Broken {
                line: number,
                reason: "its contents do not match its hash".into(),
            });
        }
        expected_prev = entry.hash.clone();
        entries.push(entry);
    }
    Ok(entries)
}

/// The body of an entry as `seal` hashed it: its line without the hash,
/// which `Entry` writes last.
fn as_written(line: &str, hash: &str) -> Option<Vec<u8>> {
    let tail = format!(",\"hash\":\"{hash}\"}}");
    let head = line.trim_end().strip_suffix(tail.as_str())?;
    let mut body = head.as_bytes().to_vec();
    body.push(b'}');
    Some(body)
}

fn fold_state(entries: &[Entry], change: &str) -> Option<State> {
    entries
        .iter()
        .filter(|entry| entry.change == change)
        .try_fold(None, |state, entry| {
            State::after(state, &entry.event).map(Some)
        })
        .flatten()
}

fn fold(history: Vec<Entry>) -> Option<Change> {
    let first = history.first()?;
    let Event::Proposed {
        agent,
        requester,
        intent,
        plan,
        reach,
        proof,
    } = &first.event
    else {
        return None;
    };
    let mut change = Change {
        id: first.change.clone(),
        state: State::Proposed,
        agent: agent.clone(),
        requester: requester.clone(),
        intent: intent.clone(),
        plan: plan.clone(),
        reach: reach.clone(),
        proof: proof.clone(),
        proposed_at: first.at,
        package: None,
        history: Vec::new(),
    };
    let mut state = None;
    for entry in &history {
        state = State::after(state, &entry.event);
        if let Event::Applied { package, .. } = &entry.event {
            change.package = Some(package.clone());
        }
    }
    change.state = state?;
    change.history = history;
    Some(change)
}

/// A short, unguessable change id, e.g. `ch-3f9a0c41d2`.
///
/// Unguessable matters a little: it is what a person types to approve, so an
/// agent should not be able to predict the id of a change it has not seen.
pub fn new_change_id() -> String {
    let mut bytes = [0u8; 5];
    let filled = File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled {
        // No /dev/urandom is not a machine this runs on, but an id must still
        // be unique. Time plus pid is that, if not unguessable.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let mixed = nanos ^ (u128::from(std::process::id()) << 64);
        bytes.copy_from_slice(&mixed.to_le_bytes()[..5]);
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("ch-{hex}")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// An flock held for as long as this lives.
///
/// Holds the descriptor rather than a borrow of the file, so the file can
/// still be read and written while locked. Declare it after the file it
/// locks, so it is dropped first.
struct Lock {
    fd: std::os::fd::RawFd,
}

impl Lock {
    fn exclusive(file: &File) -> std::io::Result<Lock> {
        let fd = file.as_raw_fd();
        // SAFETY: flock on a descriptor the caller keeps open for the lock's
        // lifetime; no memory is passed.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Lock { fd })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: as above. Closing the file would release it anyway.
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omnia-ledger-{name}-{}-{}",
            std::process::id(),
            now()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("changes.jsonl")
    }

    fn proposed(intent: &str) -> Event {
        Event::Proposed {
            agent: Agent {
                name: "claude-code".into(),
                version: "2.1".into(),
            },
            requester: "sam".into(),
            intent: intent.into(),
            plan: serde_json::json!({"steps":[{"part":"snapshot","args":{"source":"~/Pictures"}}]}),
            reach: serde_json::json!({"read_paths":["/home/sam/Pictures"]}),
            proof: ProofRecord {
                asserts: "a file restores byte for byte".into(),
                passed: true,
                detail: "ok".into(),
            },
        }
    }

    fn approved() -> Event {
        Event::Approved {
            approver: "sam".into(),
            via: "terminal".into(),
        }
    }

    fn applied() -> Event {
        Event::Applied {
            package: "omnia-cap-backup-pictures-sam".into(),
            version: "1.0.0".into(),
        }
    }

    fn acting() -> Event {
        Event::Acting {
            by: "sam".into(),
            line: "stop nginx".into(),
            action: "service.stop".into(),
            argument: Some("nginx.service".into()),
            command: vec!["systemctl".into(), "stop".into(), "nginx.service".into()],
            undo: Some(vec![
                "systemctl".into(),
                "start".into(),
                "nginx.service".into(),
            ]),
        }
    }

    fn acted(succeeded: bool) -> Event {
        Event::Acted {
            succeeded,
            detail: String::new(),
        }
    }

    fn reverted(succeeded: bool) -> Event {
        Event::Reverted {
            by: "sam".into(),
            command: vec!["systemctl".into(), "start".into(), "nginx.service".into()],
            succeeded,
            detail: String::new(),
        }
    }

    #[test]
    fn an_action_is_recorded_reverted_once_and_kept_apart_from_changes() {
        let ledger = Ledger::open(&scratch("actions"));
        ledger.record("ch-p", proposed("back up photos")).unwrap();
        ledger.record("ch-a", acting()).unwrap();
        assert_eq!(
            ledger.action("ch-a").unwrap().state,
            State::Acting,
            "started, outcome not yet known"
        );
        assert!(
            ledger.record("ch-a", reverted(true)).is_err(),
            "nothing is taken back before it is known to have worked"
        );
        ledger.record("ch-a", acted(true)).unwrap();

        let record = ledger.action("ch-a").unwrap();
        assert_eq!(record.state, State::Acted);
        assert_eq!(record.command, ["systemctl", "stop", "nginx.service"]);
        assert_eq!(record.line, "stop nginx");

        // A failed undo leaves it undoable; a good one ends it.
        ledger.record("ch-a", reverted(false)).unwrap();
        assert_eq!(ledger.action("ch-a").unwrap().state, State::Acted);
        ledger.record("ch-a", reverted(true)).unwrap();
        assert_eq!(ledger.action("ch-a").unwrap().state, State::Reverted);
        assert!(
            ledger.record("ch-a", reverted(true)).is_err(),
            "nothing is taken back twice"
        );

        // Agent changes and actions are separate lists over one chain.
        assert_eq!(ledger.changes().unwrap().len(), 1);
        assert_eq!(ledger.actions().unwrap().len(), 1);
        assert_eq!(ledger.verify().unwrap().entries, 5);
    }

    #[test]
    fn a_failed_action_cannot_be_reverted_and_an_action_is_not_a_proposal() {
        let ledger = Ledger::open(&scratch("failed-action"));
        assert!(
            ledger.record("ch-f", acted(true)).is_err(),
            "an outcome needs a start"
        );
        ledger.record("ch-f", acting()).unwrap();
        ledger.record("ch-f", acted(false)).unwrap();
        assert_eq!(ledger.action("ch-f").unwrap().state, State::Failed);
        assert!(ledger.record("ch-f", reverted(true)).is_err());
        assert!(
            ledger.record("ch-f", approved()).is_err(),
            "an action cannot be approved into an install"
        );
    }

    fn suggested() -> Event {
        Event::Suggested {
            by: "omniad".into(),
            because: "nginx.service failed 3 times in an hour".into(),
            action: "service.restart".into(),
            argument: Some("nginx.service".into()),
            command: vec!["systemctl".into(), "restart".into(), "nginx.service".into()],
            undo: None,
        }
    }

    #[test]
    fn a_suggestion_runs_only_as_an_action_someone_starts() {
        let ledger = Ledger::open(&scratch("suggested"));
        ledger.record("ch-s", suggested()).unwrap();
        let record = ledger.action("ch-s").unwrap();
        assert_eq!(record.state, State::Suggested);
        assert_eq!(record.by, "omniad");
        assert!(record.because.as_deref().unwrap().contains("3 times"));
        assert!(
            ledger.record("ch-s", acted(true)).is_err(),
            "nothing ran, so there is no outcome"
        );
        assert!(
            ledger.record("ch-s", approved()).is_err(),
            "a suggestion is not a package to approve into an install"
        );

        ledger.record("ch-s", acting()).unwrap();
        ledger.record("ch-s", acted(true)).unwrap();
        let record = ledger.action("ch-s").unwrap();
        assert_eq!(record.state, State::Acted);
        assert_eq!(record.by, "sam", "the person who ran it");
        assert!(record.because.is_some(), "and why it was suggested");
        assert_eq!(record.history.len(), 3);
        assert_eq!(ledger.actions().unwrap().len(), 1, "one action, not two");
        assert!(ledger.changes().unwrap().is_empty());
    }

    #[test]
    fn the_inbox_is_what_waits_and_what_the_daemon_did_lately() {
        let ledger = Ledger::open(&scratch("inbox"));
        ledger.record("ch-s", suggested()).unwrap();
        ledger.record("ch-p", acting()).unwrap(); // a person's, not shown
        let by_daemon = Event::Acting {
            by: "omniad".into(),
            line: "web.service failed".into(),
            action: "service.restart".into(),
            argument: Some("web.service".into()),
            command: vec!["systemctl".into(), "restart".into(), "web.service".into()],
            undo: None,
        };
        ledger.record("ch-d", by_daemon).unwrap();
        ledger.record("ch-d", acted(true)).unwrap();
        let records = ledger.actions().unwrap();

        let shown = inbox(&records, "omniad", 0, 10);
        assert_eq!(shown["needs_you"].as_array().unwrap().len(), 1);
        assert_eq!(shown["needs_you"][0]["id"], "ch-s");
        assert_eq!(shown["needs_you"][0]["state"], "suggested");
        assert_eq!(shown["did"].as_array().unwrap().len(), 1);
        assert_eq!(shown["did"][0]["line"], "web.service failed");
        assert_eq!(shown["did"][0]["state"], "acted");
        let later = inbox(&records, "omniad", now() + 60, 10);
        assert!(later["did"].as_array().unwrap().is_empty());
    }

    #[test]
    fn an_action_record_serialises_in_the_order_it_is_declared() {
        // The self-test finds records in `omni actions --json` by this order.
        let ledger = Ledger::open(&scratch("field-order"));
        ledger.record("ch-o", suggested()).unwrap();
        let text = serde_json::to_string(&ledger.action("ch-o").unwrap()).unwrap();
        let head = r#"{"id":"ch-o","state":"suggested","at":"#;
        assert!(text.starts_with(head), "{text}");
        assert!(
            text.contains(r#","by":"omniad","line":"","action":"service.restart","argument":"nginx.service","command":["#),
            "{text}"
        );
    }

    #[test]
    fn a_suggestion_can_be_declined_once() {
        let ledger = Ledger::open(&scratch("declined"));
        ledger.record("ch-d", suggested()).unwrap();
        let rejected = || Event::Rejected {
            by: "omniad".into(),
            reason: "it is running again".into(),
        };
        ledger.record("ch-d", rejected()).unwrap();
        let record = ledger.action("ch-d").unwrap();
        assert_eq!(record.state, State::Rejected);
        assert!(record.detail.contains("running again"));
        assert!(ledger.record("ch-d", rejected()).is_err());
        assert!(
            ledger.record("ch-d", acting()).is_err(),
            "nothing declined runs later"
        );
    }

    #[test]
    fn a_change_moves_through_its_states_and_folds_back() {
        let ledger = Ledger::open(&scratch("states"));
        ledger.record("ch-1", proposed("back up photos")).unwrap();
        ledger.record("ch-1", approved()).unwrap();
        ledger.record("ch-1", applied()).unwrap();

        let change = ledger.change("ch-1").unwrap();
        assert_eq!(change.state, State::Applied);
        assert_eq!(change.agent.name, "claude-code");
        assert_eq!(change.requester, "sam");
        assert_eq!(
            change.package.as_deref(),
            Some("omnia-cap-backup-pictures-sam")
        );
        assert_eq!(change.history.len(), 3);
        assert_eq!(ledger.verify().unwrap().entries, 3);
    }

    #[test]
    fn nothing_is_applied_that_was_not_approved() {
        let ledger = Ledger::open(&scratch("unapproved"));
        ledger.record("ch-1", proposed("x")).unwrap();
        let err = ledger.record("ch-1", applied()).unwrap_err();
        assert!(
            matches!(
                err,
                LedgerError::Transition {
                    from: Some(State::Proposed),
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(ledger.change("ch-1").unwrap().state, State::Proposed);
    }

    #[test]
    fn nothing_is_approved_twice_or_after_rejection() {
        let ledger = Ledger::open(&scratch("twice"));
        ledger.record("ch-1", proposed("x")).unwrap();
        ledger.record("ch-1", approved()).unwrap();
        assert!(ledger.record("ch-1", approved()).is_err());

        ledger.record("ch-2", proposed("y")).unwrap();
        ledger
            .record(
                "ch-2",
                Event::Rejected {
                    by: "sam".into(),
                    reason: "not now".into(),
                },
            )
            .unwrap();
        assert!(ledger.record("ch-2", approved()).is_err());
    }

    #[test]
    fn an_event_for_a_change_that_was_never_proposed_is_refused() {
        let ledger = Ledger::open(&scratch("unknown"));
        let err = ledger.record("ch-nope", approved()).unwrap_err();
        assert!(err.to_string().contains("no change ch-nope"), "{err}");
    }

    #[test]
    fn editing_a_line_breaks_the_chain_and_says_where() {
        let path = scratch("edit");
        let ledger = Ledger::open(&path);
        ledger.record("ch-1", proposed("back up photos")).unwrap();
        ledger.record("ch-1", approved()).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replacen("\"sam\"", "\"mallory\"", 1)).unwrap();

        let err = ledger.verify().unwrap_err();
        assert!(matches!(err, LedgerError::Broken { line: 1, .. }), "{err}");
    }

    #[test]
    fn deleting_a_line_breaks_the_chain() {
        let path = scratch("delete");
        let ledger = Ledger::open(&path);
        ledger.record("ch-1", proposed("a")).unwrap();
        ledger.record("ch-2", proposed("b")).unwrap();
        ledger.record("ch-3", proposed("c")).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let kept: Vec<&str> = text
            .lines()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, l)| l)
            .collect();
        fs::write(&path, kept.join("\n") + "\n").unwrap();

        let err = ledger.verify().unwrap_err();
        assert!(matches!(err, LedgerError::Broken { line: 2, .. }), "{err}");
    }

    #[test]
    fn a_broken_ledger_refuses_new_entries_rather_than_extending_a_lie() {
        let path = scratch("extend");
        let ledger = Ledger::open(&path);
        ledger.record("ch-1", proposed("a")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace("\"a\"", "\"b\"")).unwrap();
        assert!(ledger.record("ch-2", proposed("c")).is_err());
    }

    /// Append an entry as a later version of Omnia would write one, with an
    /// event and fields this version has never heard of.
    fn append_from_a_newer_version(path: &Path, change: &str) {
        let last = Ledger::open(path).entries().unwrap().pop().unwrap();
        let body = format!(
            "{{\"seq\":{},\"at\":{},\"change\":\"{change}\",\"event\":\"frobbed\",\
             \"by\":\"omniad\",\"what\":[\"x\"],\"prev\":\"{}\"}}",
            last.seq + 1,
            last.at,
            last.hash
        );
        let hash = hash_hex(&last.hash, body.as_bytes());
        let line = format!("{},\"hash\":\"{hash}\"}}\n", &body[..body.len() - 1]);
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(line.as_bytes()).unwrap();
    }

    #[test]
    fn an_event_from_a_newer_version_is_checked_and_its_change_left_alone() {
        let path = scratch("newer");
        let ledger = Ledger::open(&path);
        ledger.record("ch-1", proposed("a")).unwrap();
        append_from_a_newer_version(&path, "ch-2");

        assert_eq!(ledger.verify().unwrap().entries, 2);
        assert_eq!(ledger.entries().unwrap()[1].event, Event::Unknown);
        // The chain goes on past it...
        ledger.record("ch-3", proposed("c")).unwrap();
        assert_eq!(ledger.verify().unwrap().entries, 3);
        assert!(ledger.changes().is_ok() && ledger.actions().is_ok());
        // ...but what may follow it is not this version's to say.
        let err = ledger.record("ch-2", approved()).unwrap_err();
        assert!(matches!(err, LedgerError::Newer(_)), "{err}");
        assert!(err.to_string().contains("sudo omni update"), "{err}");
    }

    #[test]
    fn editing_an_event_from_a_newer_version_still_breaks_the_chain() {
        let path = scratch("newer-edit");
        let ledger = Ledger::open(&path);
        ledger.record("ch-1", proposed("a")).unwrap();
        append_from_a_newer_version(&path, "ch-2");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace("[\"x\"]", "[\"y\"]")).unwrap();
        let err = ledger.verify().unwrap_err();
        assert!(matches!(err, LedgerError::Broken { line: 2, .. }), "{err}");
    }

    #[test]
    fn changes_are_listed_newest_first() {
        let ledger = Ledger::open(&scratch("order"));
        ledger.record("ch-1", proposed("first")).unwrap();
        ledger.record("ch-2", proposed("second")).unwrap();
        ledger.record("ch-1", approved()).unwrap();
        let ids: Vec<String> = ledger
            .changes()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["ch-2", "ch-1"]);
    }

    #[test]
    fn a_missing_ledger_is_empty_not_an_error() {
        let ledger = Ledger::open(Path::new("/nonexistent/omnia/changes.jsonl"));
        assert!(ledger.changes().unwrap().is_empty());
        assert_eq!(ledger.verify().unwrap().entries, 0);
    }

    #[test]
    fn change_ids_look_right_and_differ() {
        let a = new_change_id();
        let b = new_change_id();
        assert!(a.starts_with("ch-") && a.len() == 13, "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn concurrent_appends_keep_one_chain() {
        let path = scratch("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    Ledger::open(&path)
                        .record(&format!("ch-{i}"), proposed("x"))
                        .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(Ledger::open(&path).verify().unwrap().entries, 8);
    }
}
