//! Looking at the machine before guessing.
//!
//! A model asked "why did `cp a /etc/hosts` fail?" with nothing else will
//! say "probably permissions", and be right often enough to be dangerous.
//! Asked the same question alongside "/etc/hosts is owned by root, mode 0644,
//! and you are uid 1000 with no sudo in this command", it has nothing left to
//! guess. So this module runs first, and everything it finds is numbered so an
//! explanation can cite it.
//!
//! Every probe is read-only and bounded by a timeout. None of them re-runs the
//! command that failed: that command may have been `rm`, or a deploy, or
//! anything else whose second run is not free.
//!
//! Some failures are fully explained by what the probes find: a command that
//! is not installed, a full disk, a lock another apt holds. [`conclude`] turns
//! those into an answer with no model at all, which is faster than any model
//! and cannot be wrong in the way a model can.

use std::collections::HashSet;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex_lite::Regex;

use super::Failure;

/// How long any one probe may take. The whole point is to answer in the time
/// it takes to read the question; a probe that hangs on a dead NFS mount must
/// not hold the answer hostage.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How much of a probe's output is kept. Evidence is for citing, not reading
/// in full, and it all goes into a prompt.
const PROBE_OUTPUT_LIMIT: usize = 2000;

/// The most paths looked at. A command line with forty file arguments is a
/// glob, and the first few say as much as all of them.
const MAX_PATHS: usize = 4;

/// One numbered thing that was checked, and what it showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub check: String,
    pub finding: String,
}

/// Everything found, in citation order: `[E1]` is `items[0]`.
#[derive(Debug, Default)]
pub struct Evidence {
    pub items: Vec<Item>,
    facts: Facts,
}

/// What the rules need to know, kept as data rather than re-read from the
/// text of the findings.
#[derive(Debug, Default)]
struct Facts {
    program: Option<String>,
    program_path: Option<PathBuf>,
    program_executable: Option<bool>,
    install_hint: Option<String>,
    similar_commands: Vec<String>,
    missing_paths: Vec<MissingPath>,
    denied_paths: Vec<(PathBuf, String)>,
    full_filesystem: Option<(String, u8, &'static str)>,
    lock_holder: Option<String>,
    lock_checked: bool,
    oom_killed: Option<String>,
    refused_port: Option<(u16, bool)>,
    busy_port: Option<(u16, Option<String>)>,
    apparmor_denial: Option<String>,
    evidence_index: Vec<(&'static str, usize)>,
}

#[derive(Debug)]
struct MissingPath {
    path: PathBuf,
    nearest: PathBuf,
    similar: Vec<String>,
    /// Named on the command line as something to read, so its absence is
    /// a failure even when the error message was not captured. A
    /// destination `cp` was about to create is not one.
    input: bool,
}

/// An answer the evidence settles on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conclusion {
    pub what: String,
    pub why: String,
    pub try_these: Vec<String>,
}

impl Evidence {
    fn add(&mut self, key: &'static str, check: impl Into<String>, finding: impl Into<String>) {
        let finding = clip(&finding.into(), PROBE_OUTPUT_LIMIT);
        self.items.push(Item {
            check: check.into(),
            finding,
        });
        self.facts.evidence_index.push((key, self.items.len()));
    }

    /// The citation for a finding recorded under `key`, like `[E2]`.
    fn cite(&self, key: &str) -> String {
        self.facts
            .evidence_index
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, n)| format!(" [E{n}]"))
            .unwrap_or_default()
    }

    /// The numbered list, as it goes into a prompt and onto the screen.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (n, item) in self.items.iter().enumerate() {
            out.push_str(&format!("[E{}] {}\n", n + 1, item.check));
            for line in item.finding.lines() {
                out.push_str(&format!("     {line}\n"));
            }
        }
        out
    }
}

/// Run every probe that could bear on this failure.
pub fn gather(failure: &Failure) -> Evidence {
    let mut evidence = Evidence::default();
    let words = command_words(&failure.command);
    let output = failure.output.as_deref().unwrap_or("");
    let lower = output.to_lowercase();
    let program = program_of(&words);

    if let Some(status) = failure.status {
        evidence.add(
            "status",
            "What the exit status means",
            status_meaning(status),
        );
    }

    if let Some(program) = &program {
        probe_program(&mut evidence, program, failure);
    }

    probe_paths(&mut evidence, failure, &words, output);

    let permission = lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("eacces")
        || lower.contains("eperm");
    if permission || !evidence.facts.denied_paths.is_empty() {
        if let Some(id) = probe("id", &[]) {
            evidence.add("user", "Who you are (id)", id);
        }
        probe_apparmor(&mut evidence, failure);
    }

    let space_words = [
        "no space left",
        "enospc",
        "disk full",
        "quota exceeded",
        "edquot",
    ];
    probe_disk(
        &mut evidence,
        failure,
        &words,
        space_words.iter().any(|w| lower.contains(w)),
    );

    let packaging = matches!(
        program.as_deref(),
        Some("apt" | "apt-get" | "dpkg" | "aptitude" | "add-apt-repository" | "do-release-upgrade")
    );
    if packaging || (lower.contains("lock") && (lower.contains("dpkg") || lower.contains("apt"))) {
        probe_package_lock(&mut evidence);
    }

    if refused(&lower) || lower.contains("address already in use") || lower.contains("eaddrinuse") {
        probe_ports(&mut evidence, &failure.command, output);
    }

    let units = unit_names(&failure.command, output);
    if !units.is_empty() || program.as_deref() == Some("systemctl") {
        probe_units(&mut evidence, &units);
    }

    if matches!(failure.status, Some(137)) || lower.contains("killed") {
        probe_oom(&mut evidence, failure);
    }

    evidence.facts.program = program;
    evidence
}

/// What the evidence proves on its own, if anything.
///
/// Each rule fires only on a combination that leaves no room for doubt: an
/// error message *and* a machine state that explains it. An error message
/// alone is a claim by the program that failed, and programs lie about why
/// they failed more often than the state of the machine does.
pub fn conclude(failure: &Failure, evidence: &Evidence) -> Option<Conclusion> {
    let facts = &evidence.facts;
    let output = failure.output.as_deref().unwrap_or("").to_lowercase();
    let status = failure.status;

    // Not installed, or not on PATH.
    if let (Some(127), Some(program), None) = (status, &facts.program, &facts.program_path) {
        if !program.contains('/') {
            let mut try_these = Vec::new();
            if let Some(hint) = &facts.install_hint {
                try_these.push(hint.clone());
            }
            for similar in &facts.similar_commands {
                try_these.push(format!("did you mean `{similar}`?"));
            }
            if try_these.is_empty() {
                try_these.push(format!(
                    "if `{program}` is installed somewhere unusual, add its directory to PATH"
                ));
            }
            return Some(Conclusion {
                what: format!("`{program}` is not a command on this machine"),
                why: format!(
                    "The shell looked for `{program}` in every directory on your PATH and found \
                     nothing{}, so it never ran. Exit status 127 means exactly that{}.",
                    evidence.cite("program"),
                    evidence.cite("status"),
                ),
                try_these,
            });
        }
    }

    // Found, but not executable.
    if let (Some(126), Some(path), Some(false)) =
        (status, &facts.program_path, facts.program_executable)
    {
        return Some(Conclusion {
            what: format!("{} exists but is not executable", path.display()),
            why: format!(
                "The file is there, but nobody has permission to run it{}. Exit status 126 \
                 means the shell found the command and could not execute it{}.",
                evidence.cite("program"),
                evidence.cite("status"),
            ),
            try_these: vec![format!(
                "chmod +x {}",
                shell_quote(&path.display().to_string())
            )],
        });
    }

    // A full filesystem.
    if let Some((mount, percent, what)) = &facts.full_filesystem {
        if output.contains("no space left") || output.contains("enospc") {
            let culprit = if *what == "inodes" {
                format!(
                    "{mount} has run out of inodes ({percent}% used): there is room for data but \
                     no room for more files, which usually means millions of small ones"
                )
            } else {
                format!("{mount} is {percent}% full")
            };
            let mut try_these = vec![format!(
                "see what is using it: sudo du -xh --max-depth=1 {} | sort -h | tail",
                shell_quote(mount)
            )];
            if mount == "/" || mount == "/var" {
                try_these.push("sudo apt clean".into());
                try_these.push("sudo journalctl --vacuum-size=200M".into());
            }
            return Some(Conclusion {
                what: "the disk is full".into(),
                why: format!(
                    "The command could not write because {culprit}{}.",
                    evidence.cite("disk")
                ),
                try_these,
            });
        }
    }

    // Another package manager holds the lock.
    if let Some(holder) = &facts.lock_holder {
        if output.contains("could not get lock")
            || output.contains("unable to acquire the dpkg")
            || output.contains("is another process using it")
        {
            return Some(Conclusion {
                what: "another package manager is already running".into(),
                why: format!(
                    "apt and dpkg allow one of themselves at a time, and one is running now{}: \
                     {holder}. On Ubuntu that is very often unattended-upgrades installing \
                     security updates in the background.",
                    evidence.cite("lock")
                ),
                try_these: vec![
                    "wait for it to finish, then run your command again".into(),
                    "watch it: tail -f /var/log/unattended-upgrades/unattended-upgrades.log".into(),
                ],
            });
        }
    }

    // It held the lock then, and has let go of it since.
    if facts.lock_checked
        && facts.lock_holder.is_none()
        && (output.contains("could not get lock") || output.contains("unable to acquire the dpkg"))
    {
        return Some(Conclusion {
            what: "another package manager was running at the time".into(),
            why: format!(
                "apt and dpkg allow one of themselves at a time, and another held the lock when \
                 this ran. Nothing holds it now{}: the lock is released the moment its holder \
                 exits, so that one has finished. On Ubuntu it is very often unattended-upgrades.",
                evidence.cite("lock")
            ),
            try_these: vec!["run your command again".into()],
        });
    }

    // Killed by the kernel for memory.
    if let (Some(137), Some(line)) = (status, &facts.oom_killed) {
        return Some(Conclusion {
            what: "the kernel killed it for using too much memory".into(),
            why: format!(
                "Exit status 137 is SIGKILL{}, and the kernel log shows the out-of-memory \
                 killer chose it{}: {line}",
                evidence.cite("status"),
                evidence.cite("oom"),
            ),
            try_these: vec![
                "see what else is using memory: ps aux --sort=-rss | head".into(),
                "run it with less parallelism (for builds, a lower -j)".into(),
                "add swap if this machine has none: swapon --show".into(),
            ],
        });
    }

    // Nothing listening where it tried to connect.
    if let Some((port, false)) = facts.refused_port {
        return Some(Conclusion {
            what: format!("nothing is listening on port {port}"),
            why: format!(
                "The connection was refused because no program on this machine is accepting \
                 connections on port {port}{}. The service it was trying to reach is stopped, \
                 crashed, or listening somewhere else.",
                evidence.cite("ports")
            ),
            try_these: vec![
                "see what is listening: ss -ltnp".into(),
                "if it is a service, check it: systemctl status <name>".into(),
            ],
        });
    }

    // The port it wanted is taken.
    if let Some((port, Some(owner))) = &facts.busy_port {
        return Some(Conclusion {
            what: format!("port {port} is already in use"),
            why: format!(
                "It tried to listen on port {port}, but {owner} is already listening there{}. Only one \
                 program can listen on a port at a time.",
                evidence.cite("ports")
            ),
            try_these: vec![
                "stop the other one, or pick another port for this one".to_string(),
                format!("see it in full: ss -ltnp 'sport = :{port}'"),
            ],
        });
    }

    // A confinement profile refused it.
    if let Some(denial) = &facts.apparmor_denial {
        return Some(Conclusion {
            what: "AppArmor blocked it".into(),
            why: format!(
                "The file permissions may allow this, but an AppArmor profile confining the \
                 program refused it{}: {denial}",
                evidence.cite("apparmor")
            ),
            try_these: vec![
                "if the program is a snap, it can only reach what its interfaces allow: \
                 snap connections <name>"
                    .into(),
                "otherwise see the profile: sudo aa-status".into(),
            ],
        });
    }

    // A path that is not there: said so by the program, or, when what it
    // printed was not kept, an input on its command line that is plainly
    // missing.
    let said_missing = output.contains("no such file or directory") || output.contains("enoent");
    let missing = if said_missing {
        facts.missing_paths.first()
    } else if failure.output.is_none() {
        facts.missing_paths.iter().find(|missing| missing.input)
    } else {
        None
    };
    {
        if let Some(missing) = missing {
            let mut try_these: Vec<String> = missing
                .similar
                .iter()
                .map(|name| format!("did you mean {}?", missing.nearest.join(name).display()))
                .collect();
            try_these.push(format!(
                "see what is there: ls -la {}",
                shell_quote(&missing.nearest.display().to_string())
            ));
            let mut why = format!(
                "Nothing exists at {}{}. The deepest part of that path that does exist is {}.",
                missing.path.display(),
                evidence.cite("paths"),
                missing.nearest.display(),
            );
            if !said_missing {
                why.push_str(
                    " Its error message was not kept, but it was given that path to read, and \
                     a missing input is the usual reason for a failure like this.",
                );
            }
            return Some(Conclusion {
                what: format!("{} does not exist", missing.path.display()),
                why,
                try_these,
            });
        }
    }

    // Permission denied on a file it does not own.
    if output.contains("permission denied") {
        if let Some((path, why)) = facts.denied_paths.first() {
            let sudo = failure.command.trim_start().starts_with("sudo ");
            if !sudo {
                let mut try_these = vec![format!(
                    "if this is a system file you mean to change, run it with sudo: sudo {}",
                    failure.command.trim()
                )];
                let home = std::env::var_os("HOME").map(PathBuf::from);
                if home.is_some_and(|home| path.starts_with(home)) {
                    try_these = vec![format!(
                        "it is in your home but not yours, which usually means an earlier sudo \
                         created it. Check before taking it back: ls -la {}",
                        shell_quote(&path.display().to_string())
                    )];
                }
                return Some(Conclusion {
                    what: format!("you do not have permission to change {}", path.display()),
                    why: format!("{why}{}{}.", evidence.cite("paths"), evidence.cite("user")),
                    try_these,
                });
            }
        }
    }

    None
}

// --- probes ----------------------------------------------------------------

fn probe_program(evidence: &mut Evidence, program: &str, failure: &Failure) {
    let found = if program.contains('/') {
        let path = resolve(program, &failure.cwd);
        path.exists().then_some(path)
    } else {
        find_on_path(program)
    };

    match found {
        Some(path) => {
            let mut finding = format!("{program} is {}", path.display());
            if let Ok(meta) = std::fs::metadata(&path) {
                let mode = meta.permissions().mode() & 0o7777;
                let executable = mode & 0o111 != 0 && meta.is_file();
                finding.push_str(&format!(
                    ", owner {}, mode {mode:04o}{}",
                    owner_name(meta.uid()),
                    if executable { "" } else { ", not executable" }
                ));
                evidence.facts.program_executable = Some(executable);
                if executable {
                    if let Some(interpreter) = missing_interpreter(&path) {
                        finding.push_str(&format!(
                            "\nits first line asks for {interpreter}, which does not exist"
                        ));
                    }
                }
            }
            evidence.add("program", format!("Where `{program}` is"), finding);
            evidence.facts.program_path = Some(path);
        }
        None => {
            let mut finding = format!("no `{program}` in any PATH directory");
            if let Some(hint) = command_not_found(program) {
                finding.push_str(&format!("\n{hint}"));
                evidence.facts.install_hint = install_line(&hint);
            }
            let similar = similar_commands(program);
            if !similar.is_empty() {
                finding.push_str(&format!("\nsimilar commands: {}", similar.join(", ")));
            }
            evidence.facts.similar_commands = similar;
            evidence.add("program", format!("Where `{program}` is"), finding);
        }
    }
}

fn probe_paths(evidence: &mut Evidence, failure: &Failure, words: &[String], output: &str) {
    let mut seen = HashSet::new();
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();

    for (word, input) in path_arguments(words) {
        let path = resolve(&word, &failure.cwd);
        if seen.insert(path.clone()) {
            candidates.push((path, input));
        }
    }
    for path in paths_in_text(output) {
        let path = resolve(&path, &failure.cwd);
        if seen.insert(path.clone()) {
            candidates.push((path, false));
        }
    }

    let euid = crate::context::effective_uid();
    let groups = my_groups();
    let mut findings = Vec::new();
    for (path, input) in candidates.into_iter().take(MAX_PATHS) {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o7777;
                let kind = if meta.is_dir() {
                    "directory"
                } else if meta.file_type().is_symlink() {
                    "symlink"
                } else {
                    "file"
                };
                findings.push(format!(
                    "{}: {kind}, owner {}:{}, mode {mode:04o}",
                    path.display(),
                    owner_name(meta.uid()),
                    group_name(meta.gid()),
                ));
                if !may_write(meta.uid(), meta.gid(), mode, euid, &groups) {
                    // Where the denial would bite: the file itself when it
                    // exists, or its directory when creating inside it.
                    evidence.facts.denied_paths.push((
                        path.clone(),
                        format!(
                            "{} belongs to {}:{} with mode {mode:04o}, which gives you (uid \
                             {euid}) no write access",
                            path.display(),
                            owner_name(meta.uid()),
                            group_name(meta.gid()),
                        ),
                    ));
                }
            }
            Err(_) => {
                let nearest = nearest_existing(&path);
                let similar = similar_names(&path, &nearest);
                let mut line = format!(
                    "{}: does not exist; deepest existing part is {}",
                    path.display(),
                    nearest.display()
                );
                if !similar.is_empty() {
                    line.push_str(&format!(", which holds: {}", similar.join(", ")));
                }
                if let Ok(meta) = std::fs::metadata(&nearest) {
                    let mode = meta.permissions().mode() & 0o7777;
                    line.push_str(&format!(
                        " (owner {}, mode {mode:04o})",
                        owner_name(meta.uid())
                    ));
                    if !may_write(meta.uid(), meta.gid(), mode, euid, &groups) {
                        evidence.facts.denied_paths.push((
                            nearest.clone(),
                            format!(
                                "creating {} needs write access to {}, which is owned by {} \
                                 with mode {mode:04o}",
                                path.display(),
                                nearest.display(),
                                owner_name(meta.uid()),
                            ),
                        ));
                    }
                }
                findings.push(line);
                evidence.facts.missing_paths.push(MissingPath {
                    path,
                    nearest,
                    similar,
                    input,
                });
            }
        }
    }

    if !findings.is_empty() {
        evidence.add("paths", "The paths it mentions", findings.join("\n"));
    }
}

fn probe_disk(evidence: &mut Evidence, failure: &Failure, words: &[String], mentioned: bool) {
    // Where it ran, and wherever its path arguments point: `cp big /mnt/usb/`
    // fills the stick, not the working directory.
    let mut targets = vec![failure.cwd.display().to_string()];
    for (word, _) in path_arguments(words).into_iter().take(2) {
        let target = nearest_existing(&resolve(&word, &failure.cwd));
        targets.push(target.display().to_string());
    }
    let targets: Vec<&str> = targets.iter().map(String::as_str).collect();

    let mut worst: Option<(String, u8, &'static str)> = None;
    for (flag, what) in [("-P", "space"), ("-Pi", "inodes")] {
        let mut args = vec![flag, "--"];
        args.extend(&targets);
        let Some(out) = probe("df", &args) else {
            continue;
        };
        for (mount, percent) in parse_df(&out) {
            if percent >= 95 && worst.as_ref().map_or(true, |w| percent > w.1) {
                worst = Some((mount, percent, what));
            }
        }
    }

    // A healthy disk is only worth mentioning when the error talked about
    // space; otherwise it is noise in every explanation.
    match &worst {
        Some((mount, percent, what)) => evidence.add(
            "disk",
            "Free space where it ran (df)",
            format!("{mount}: {percent}% of {what} used"),
        ),
        None if mentioned => evidence.add(
            "disk",
            "Free space where it ran (df)",
            "the filesystem holding the working directory is not full",
        ),
        None => {}
    }
    evidence.facts.full_filesystem = worst;
}

fn probe_package_lock(evidence: &mut Evidence) {
    evidence.facts.lock_checked = true;
    let me = std::process::id().to_string();
    let holders: Vec<String> = probe("pgrep", &["-a", "-f", "apt|dpkg|unattended-upgr"])
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.starts_with(&format!("{me} ")))
        .filter(|line| !line.contains("pgrep"))
        .filter(|line| !line.contains("omni why"))
        // apt-daily's timer wrapper and similar sit idle without holding it.
        .filter(|line| !line.contains("apt.systemd.daily lock_is_held") || line.contains("install"))
        .map(|line| line.chars().take(160).collect())
        .collect();

    if holders.is_empty() {
        evidence.add(
            "lock",
            "Package managers running now",
            "none. dpkg's lock is released when its holder exits, so whatever held it has \
             finished since",
        );
    } else {
        evidence.facts.lock_holder = Some(holders[0].clone());
        evidence.add("lock", "Package managers running now", holders.join("\n"));
    }
}

fn probe_ports(evidence: &mut Evidence, command: &str, output: &str) {
    let listening = listeners();
    let mut ports = ports_in(&format!("{command}\n{output}"));
    let lower = output.to_lowercase();
    let refused = refused(&lower);
    // A server told where to listen often takes the port as a bare number:
    // `python3 -m http.server 8000`.
    if !refused {
        for word in command_words(command) {
            if let Ok(port) = word.parse::<u16>() {
                if port > 0 && !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    let remote = remote_host_in(&format!("{command}\n{output}"));

    let mut lines = Vec::new();
    for port in ports.iter().take(3) {
        let found = listening.iter().find(|l| l.port == *port);
        let owner = found
            .map(|l| socket_owner(l.inode).unwrap_or_else(|| format!("uid {}'s process", l.uid)));
        match (found, &owner) {
            (Some(l), Some(owner)) => {
                lines.push(format!(
                    "port {port}: {owner} is listening on {}",
                    l.address
                ));
            }
            _ => lines.push(format!("port {port}: nothing on this machine is listening")),
        }
        if refused && !remote && evidence.facts.refused_port.is_none() {
            evidence.facts.refused_port = Some((*port, found.is_some()));
        }
        if !refused && evidence.facts.busy_port.is_none() {
            evidence.facts.busy_port = Some((*port, owner));
        }
    }
    if remote {
        lines.push("it was connecting to another machine, so local listeners prove nothing".into());
    }
    if !lines.is_empty() {
        evidence.add(
            "ports",
            "What is listening (/proc/net/tcp)",
            lines.join("\n"),
        );
    }
}

/// One listening TCP socket.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Listener {
    pub(crate) address: String,
    pub(crate) port: u16,
    pub(crate) uid: u32,
    pub(crate) inode: u64,
}

/// Listening sockets, read from the kernel rather than from `ss`, which a
/// minimal image may not have.
pub(crate) fn listeners() -> Vec<Listener> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| std::fs::read_to_string(table).ok())
        .flat_map(|text| parse_listeners(&text))
        .collect()
}

fn parse_listeners(table: &str) -> Vec<Listener> {
    // sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(3) != Some(&"0A") {
                return None; // not LISTEN
            }
            let (address, port) = fields.get(1)?.split_once(':')?;
            Some(Listener {
                address: hex_address(address),
                port: u16::from_str_radix(port, 16).ok()?,
                uid: fields.get(7)?.parse().ok()?,
                inode: fields.get(9)?.parse().ok()?,
            })
        })
        .collect()
}

/// The kernel prints IPv4 addresses as one little-endian hex word.
fn hex_address(hex: &str) -> String {
    if hex.len() == 8 {
        if let Ok(word) = u32::from_str_radix(hex, 16) {
            return std::net::Ipv4Addr::from(word.swap_bytes()).to_string();
        }
    }
    if hex.chars().all(|c| c == '0') {
        return "[::]".into();
    }
    "an IPv6 address".into()
}

/// Which process holds a socket. Only processes this user may inspect are
/// looked at, which as root is all of them.
fn socket_owner(inode: u64) -> Option<String> {
    let wanted = format!("socket:[{inode}]");
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.filter_map(Result::ok) {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let holds = fds.filter_map(Result::ok).any(|fd| {
            std::fs::read_link(fd.path()).is_ok_and(|link| link.as_os_str() == wanted.as_str())
        });
        if holds {
            let name = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            return Some(format!("{} (pid {pid})", name.trim()));
        }
    }
    None
}

fn probe_units(evidence: &mut Evidence, units: &[String]) {
    for unit in units.iter().take(2) {
        if let Some(status) = probe(
            "systemctl",
            &["status", "--no-pager", "--lines=0", "--", unit],
        ) {
            evidence.add("unit", format!("systemctl status {unit}"), status);
        }
        if let Some(log) = probe(
            "journalctl",
            &["--no-pager", "-o", "cat", "-n", "15", "-u", unit],
        ) {
            if !log.trim().is_empty() && !log.contains("No entries") {
                evidence.add("journal", format!("Last log lines of {unit}"), log);
            }
        }
    }
}

fn probe_oom(evidence: &mut Evidence, failure: &Failure) {
    let since = since_arg(failure, 120);
    let Some(log) = probe(
        "journalctl",
        &["-k", "--no-pager", "-o", "cat", "--since", &since],
    ) else {
        return;
    };
    let kills: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("Out of memory") || line.contains("oom-kill"))
        .collect();
    if kills.is_empty() {
        evidence.add(
            "oom",
            "Kernel out-of-memory kills around then",
            "none in the kernel log (or the log is not readable as this user)",
        );
        return;
    }
    let program = program_of(&command_words(&failure.command));
    let matching = kills
        .iter()
        .rev()
        .find(|line| {
            program
                .as_deref()
                .is_some_and(|p| line.contains(&clip(p, 15)))
        })
        .or(kills.last())
        .copied();
    if let Some(line) = matching {
        if program
            .as_deref()
            .is_some_and(|p| line.contains(&clip(p, 15)))
        {
            evidence.facts.oom_killed = Some(line.trim().to_string());
        }
    }
    evidence.add(
        "oom",
        "Kernel out-of-memory kills around then",
        kills
            .iter()
            .rev()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

fn probe_apparmor(evidence: &mut Evidence, failure: &Failure) {
    let since = since_arg(failure, 120);
    let Some(log) = probe(
        "journalctl",
        &["-k", "--no-pager", "-o", "cat", "--since", &since],
    ) else {
        return;
    };
    let denials: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("apparmor=\"DENIED\""))
        .collect();
    if denials.is_empty() {
        return;
    }
    let program = program_of(&command_words(&failure.command));
    if let Some(line) = denials
        .iter()
        .rev()
        .find(|line| program.as_deref().is_some_and(|p| line.contains(p)))
    {
        evidence.facts.apparmor_denial = Some(line.trim().to_string());
    }
    evidence.add(
        "apparmor",
        "AppArmor denials around then",
        denials
            .iter()
            .rev()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

// --- running a probe -------------------------------------------------------

/// Run a read-only command with a deadline. `None` when it is not installed,
/// timed out, or printed nothing.
pub(crate) fn probe(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Probes describe the machine in a language the rules can match.
        .env("LC_ALL", "C")
        .env("SYSTEMD_PAGER", "")
        .env("SYSTEMD_COLORS", "0")
        .spawn()
        .ok()?;

    // Read both pipes on threads, so a chatty probe cannot fill one and stall
    // while the deadline loop waits for it to exit.
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }

    let mut text = String::from_utf8_lossy(&out.join().ok()?).into_owned();
    let err = String::from_utf8_lossy(&err.join().ok()?).into_owned();
    // Some tools answer on stderr: command-not-found does, and systemctl
    // explains a missing unit there.
    if !err.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let text = text.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

fn since_arg(failure: &Failure, slack: u64) -> String {
    match failure.time {
        Some(time) => format!("@{}", time.saturating_sub(slack)),
        None => "-10min".into(),
    }
}

// --- reading the command line ----------------------------------------------

/// Split a command line into words, roughly as the shell would.
///
/// Rough on purpose: quotes are honoured, but expansions, redirections and
/// pipelines are not interpreted. The words feed probes that only ever look
/// at things, so a misparse costs a less useful probe, never a wrong action.
pub fn command_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    in_word = true;
                }
            }
            // The first command of a pipeline or list is the one worth
            // probing; what follows a separator is another command.
            (None, '|' | ';' | '&' | '\n') => break,
            (None, c) if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// The program that ran, past `sudo`, `env`, variable assignments and other
/// wrappers that run something else.
fn program_of(words: &[String]) -> Option<String> {
    let mut iter = words.iter().peekable();
    while let Some(word) = iter.next() {
        if is_assignment(word) {
            continue;
        }
        match word.as_str() {
            "sudo" | "doas" => {
                // Options to sudo, and their values for the ones that take one.
                while let Some(next) = iter.peek() {
                    if !next.starts_with('-') {
                        break;
                    }
                    let takes_value = matches!(next.as_str(), "-u" | "-g" | "-C" | "-D" | "-h");
                    iter.next();
                    if takes_value {
                        iter.next();
                    }
                }
            }
            "env" | "nohup" | "time" | "nice" | "ionice" | "command" | "exec" | "stdbuf" => {
                while iter.peek().is_some_and(|next| next.starts_with('-')) {
                    iter.next();
                }
            }
            _ => return Some(word.clone()),
        }
    }
    None
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

/// The words that look like paths, each with whether it is an input: a file
/// the command reads, as opposed to one it creates.
fn path_arguments(words: &[String]) -> Vec<(String, bool)> {
    let program = program_of(words);
    let program = program
        .as_deref()
        .map(|p| p.rsplit('/').next().unwrap_or(p));
    let creates_all = matches!(
        program,
        Some("mkdir" | "touch" | "tee" | "mktemp" | "truncate")
    );
    let creates_last = matches!(
        program,
        Some("cp" | "mv" | "ln" | "install" | "rsync" | "scp" | "dd" | "tar" | "curl" | "wget")
    );

    let mut found = Vec::new();
    let mut after_redirect = false;
    let last = words.len().saturating_sub(1);
    for (i, word) in words.iter().enumerate().skip(1) {
        // `> out`, `2>/dev/null`, `<in`: the shell's business, not an argument.
        let redirect = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if redirect.starts_with(['>', '<']) {
            let target = redirect.trim_start_matches(['>', '<', '&', '|']);
            after_redirect = target.is_empty();
            if !target.is_empty() && redirect.starts_with('<') && looks_like_path(target) {
                found.push((target.to_string(), true));
            }
            continue;
        }
        if std::mem::take(&mut after_redirect) {
            continue;
        }
        if looks_like_path(word) {
            let input = !creates_all && !(creates_last && i == last);
            found.push((word.clone(), input));
        }
    }
    found
}

fn looks_like_path(word: &str) -> bool {
    if word.starts_with('-') || word.contains("://") || word.contains('=') || word.len() > 4096 {
        return false;
    }
    // user@host:path is scp, and refers to another machine.
    if word.contains('@') && word.contains(':') {
        return false;
    }
    word.contains('/') || word.starts_with('.') || word.starts_with('~')
}

/// Paths an error message names: absolute ones wherever they stand, and
/// relative ones where the message says they are missing or refused, as in
/// `gcc: error: main.c: No such file or directory`.
fn paths_in_text(text: &str) -> Vec<String> {
    static PATHS: OnceLock<[Regex; 2]> = OnceLock::new();
    let patterns = PATHS.get_or_init(|| {
        [
            Regex::new(
                r#"(?i)(?:^|[\s'"‘`(])([A-Za-z0-9._@+~-][A-Za-z0-9._@+~/-]*)['"’`]?: (?:no such file or directory|permission denied|not a directory|is a directory|read-only file system)"#,
            )
            .expect("relative path pattern is valid"),
            Regex::new(r#"(?:^|[\s'"‘`(])(/[A-Za-z0-9._@+~-][A-Za-z0-9._@+~/-]*)"#)
                .expect("path pattern is valid"),
        ]
    });
    let mut paths = Vec::new();
    let captures = patterns
        .iter()
        .flat_map(|pattern| pattern.captures_iter(text));
    for captures in captures {
        let path = captures[1]
            .trim_end_matches(['.', ',', ':', ';'])
            .to_string();
        if path.len() > 1 && !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() >= MAX_PATHS {
            break;
        }
    }
    paths
}

fn unit_names(command: &str, output: &str) -> Vec<String> {
    static UNITS: OnceLock<Regex> = OnceLock::new();
    let pattern = UNITS.get_or_init(|| {
        Regex::new(r"\b([A-Za-z0-9][A-Za-z0-9@_.:-]*\.(?:service|socket|timer|mount))\b")
            .expect("unit pattern is valid")
    });
    let mut units: Vec<String> = Vec::new();
    for text in [command, output] {
        for captures in pattern.captures_iter(text) {
            let unit = captures[1].to_string();
            if !units.contains(&unit) {
                units.push(unit);
            }
        }
    }
    // `systemctl restart nginx` names the unit without its suffix.
    let words = command_words(command);
    if program_of(&words).as_deref() == Some("systemctl") {
        let verbs = [
            "start", "stop", "restart", "reload", "status", "enable", "disable",
        ];
        if let Some(i) = words.iter().position(|w| verbs.contains(&w.as_str())) {
            for word in words.iter().skip(i + 1).filter(|w| !w.starts_with('-')) {
                let unit = if word.contains('.') {
                    word.clone()
                } else {
                    format!("{word}.service")
                };
                if !units.contains(&unit) {
                    units.push(unit);
                }
            }
        }
    }
    units
}

fn ports_in(text: &str) -> Vec<u16> {
    static PORTS: OnceLock<Regex> = OnceLock::new();
    let pattern = PORTS.get_or_init(|| {
        Regex::new(r"(?i)(?:port\s+|:)(\d{2,5})\b").expect("port pattern is valid")
    });
    let mut ports = Vec::new();
    for captures in pattern.captures_iter(text) {
        if let Ok(port) = captures[1].parse::<u16>() {
            if port > 0 && !ports.contains(&port) {
                ports.push(port);
            }
        }
    }
    ports
}

/// Was the connection to some other machine? Then a local listener table says
/// nothing about it.
fn remote_host_in(text: &str) -> bool {
    static HOSTS: OnceLock<Regex> = OnceLock::new();
    let pattern = HOSTS.get_or_init(|| {
        Regex::new(r"(?i)(?:://|\bto\s+|\bhost\s+)([A-Za-z0-9.-]+|\[[0-9a-f:]+\])")
            .expect("host pattern is valid")
    });
    pattern.captures_iter(text).any(|captures| {
        let host = captures[1].trim_matches(['[', ']']).to_lowercase();
        let local = ["localhost", "127.0.0.1", "::1", "0.0.0.0", "port"];
        !local.contains(&host.as_str()) && !host.starts_with("127.") && host.contains(['.', ':'])
    })
}

/// The ways programs say a connection was refused. curl 8 stopped saying
/// "refused" and says it "couldn't connect".
fn refused(lower: &str) -> bool {
    lower.contains("connection refused")
        || lower.contains("econnrefused")
        || lower.contains("couldn't connect to server")
}

// --- the filesystem --------------------------------------------------------

fn resolve(word: &str, cwd: &Path) -> PathBuf {
    if let Some(rest) = word.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    if word == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    let path = Path::new(word);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    // `./x` reads better as `x`. `..` is left alone: through a symlink it
    // does not mean the lexical parent.
    joined
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect()
}

fn nearest_existing(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    while !current.exists() {
        if !current.pop() {
            return PathBuf::from("/");
        }
    }
    current
}

/// Names in `nearest` close to the missing component under it.
fn similar_names(path: &Path, nearest: &Path) -> Vec<String> {
    let Ok(rest) = path.strip_prefix(nearest) else {
        return Vec::new();
    };
    let Some(wanted) = rest.components().next() else {
        return Vec::new();
    };
    let wanted = wanted.as_os_str().to_string_lossy().to_lowercase();
    let Ok(entries) = std::fs::read_dir(nearest) else {
        return Vec::new();
    };
    let mut close: Vec<(usize, String)> = entries
        .filter_map(Result::ok)
        .take(5000)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter_map(|name| {
            let distance = crate::args::edit_distance(&wanted, &name.to_lowercase());
            let limit = if wanted.len() <= 4 { 1 } else { 2 };
            (distance <= limit).then_some((distance, name))
        })
        .collect();
    close.sort();
    close.into_iter().take(3).map(|(_, name)| name).collect()
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Commands on PATH within one or two edits of what was typed.
fn similar_commands(program: &str) -> Vec<String> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let limit = if program.chars().count() <= 3 { 1 } else { 2 };
    let mut close: Vec<(usize, String)> = Vec::new();
    for dir in std::env::split_paths(&path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len().abs_diff(program.len()) > limit {
                continue;
            }
            let distance = crate::args::edit_distance(program, &name);
            if distance <= limit && !close.iter().any(|(_, n)| *n == name) {
                close.push((distance, name));
            }
        }
    }
    close.sort();
    close.into_iter().take(3).map(|(_, name)| name).collect()
}

/// Ubuntu's own answer to "which package has this command".
fn command_not_found(program: &str) -> Option<String> {
    let helper = Path::new("/usr/lib/command-not-found");
    if !helper.exists() {
        return None;
    }
    let text = probe(
        "/usr/lib/command-not-found",
        &["--no-failure-msg", "--", program],
    )?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(6)
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn install_line(hint: &str) -> Option<String> {
    hint.lines()
        .map(str::trim)
        .find(|line| line.starts_with("sudo apt install") || line.starts_with("sudo snap install"))
        .map(str::to_string)
}

/// A script whose `#!` names an interpreter that is not there fails with
/// "No such file or directory" about a file that plainly exists.
fn missing_interpreter(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 256];
    let n = file.read(&mut head).ok()?;
    let head = String::from_utf8_lossy(&head[..n]);
    let line = head.strip_prefix("#!")?.lines().next()?.trim();
    let interpreter = line.split_whitespace().next()?;
    (!Path::new(interpreter).exists()).then(|| interpreter.trim_end_matches('\r').to_string())
}

fn owner_name(uid: u32) -> String {
    id_name("/etc/passwd", uid).unwrap_or_else(|| uid.to_string())
}

fn group_name(gid: u32) -> String {
    id_name("/etc/group", gid).unwrap_or_else(|| gid.to_string())
}

/// The name for a numeric id from a local database file. Accounts that only
/// exist in LDAP come back as numbers, which is still correct.
fn id_name(database: &str, id: u32) -> Option<String> {
    let text = std::fs::read_to_string(database).ok()?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        (fields.next()?.parse::<u32>().ok()? == id).then(|| name.to_string())
    })
}

/// Mount point and percentage used, one per filesystem row of `df -P`.
fn parse_df(output: &str) -> Vec<(String, u8)> {
    // Filesystem 1024-blocks Used Available Capacity Mounted-on
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let percent = fields.get(4)?.trim_end_matches('%').parse::<u8>().ok()?;
            let mount = fields.get(5..)?.join(" ");
            Some((mount, percent))
        })
        .collect()
}

/// The groups this process is in, from the kernel's own record of it.
fn my_groups() -> Vec<u32> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Groups:"))
                .map(|groups| {
                    groups
                        .split_whitespace()
                        .filter_map(|g| g.parse().ok())
                        .collect()
                })
        })
        .unwrap_or_default()
}

/// Can this process write to something with this owner, group and mode?
/// Root aside, the same order the kernel checks in.
fn may_write(uid: u32, gid: u32, mode: u32, euid: u32, groups: &[u32]) -> bool {
    if euid == 0 {
        return true;
    }
    if uid == euid {
        return mode & 0o200 != 0;
    }
    if groups.contains(&gid) {
        return mode & 0o020 != 0;
    }
    mode & 0o002 != 0
}

// --- small helpers ---------------------------------------------------------

/// What an exit status means, as far as the status alone can say.
pub fn status_meaning(status: i32) -> String {
    match status {
        1 => "1: a general failure; the program's own message says which".into(),
        2 => "2: often a usage error (a wrong option or argument), though some programs, \
              make and grep among them, use it for any error"
            .into(),
        126 => "126: the command was found but could not be executed (permission, or not a \
                program)"
            .into(),
        127 => "127: command not found".into(),
        n if n > 128 && n < 160 => {
            let signal = n - 128;
            format!("{n}: killed by signal {signal} ({})", signal_name(signal))
        }
        n => format!("{n}: chosen by the program; only its own documentation says what it means"),
    }
}

fn signal_name(signal: i32) -> &'static str {
    match signal {
        1 => "SIGHUP: its terminal went away",
        2 => "SIGINT: Ctrl-C",
        3 => "SIGQUIT",
        4 => "SIGILL: an illegal instruction, often a binary built for another CPU",
        6 => "SIGABRT: it aborted itself, usually after a failed internal check",
        7 => "SIGBUS: a bad memory access, often a file truncated while mapped",
        8 => "SIGFPE: an arithmetic error",
        9 => "SIGKILL: killed outright, often by the kernel's out-of-memory killer",
        11 => "SIGSEGV: it crashed on a bad memory access",
        13 => "SIGPIPE: it wrote to a pipe whose reader had gone",
        15 => "SIGTERM: asked to stop",
        24 => "SIGXCPU: it hit its CPU time limit",
        25 => "SIGXFSZ: it hit its file size limit",
        _ => "see man 7 signal",
    }
}

pub(crate) fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@%:,".contains(c))
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(command: &str, status: i32, output: Option<&str>) -> Failure {
        Failure {
            command: command.into(),
            status: Some(status),
            cwd: std::env::temp_dir(),
            time: None,
            output: output.map(str::to_string),
        }
    }

    #[test]
    fn words_honour_quotes_and_stop_at_the_first_pipe() {
        assert_eq!(
            command_words(r#"cp "my file.txt" '/tmp/a b' | tee log"#),
            vec!["cp", "my file.txt", "/tmp/a b"]
        );
        assert_eq!(command_words(r"ls my\ dir"), vec!["ls", "my dir"]);
    }

    #[test]
    fn the_program_is_found_past_sudo_and_assignments() {
        let program = |line: &str| program_of(&command_words(line));
        assert_eq!(
            program("sudo -u www-data php x.php").as_deref(),
            Some("php")
        );
        assert_eq!(program("FOO=1 BAR=2 make -j8").as_deref(), Some("make"));
        assert_eq!(
            program("env -i nohup ./run.sh").as_deref(),
            Some("./run.sh")
        );
        assert_eq!(program("sudo").as_deref(), None);
    }

    #[test]
    fn signals_are_named() {
        assert!(status_meaning(137).contains("SIGKILL"));
        assert!(status_meaning(139).contains("SIGSEGV"));
        assert!(status_meaning(127).contains("not found"));
    }

    #[test]
    fn a_missing_command_is_concluded_without_a_model() {
        let failure = failure("definitely-not-a-command-omnia --flag", 127, None);
        let evidence = gather(&failure);
        let conclusion = conclude(&failure, &evidence).expect("conclusive");
        assert!(conclusion.what.contains("definitely-not-a-command-omnia"));
        assert!(
            conclusion.why.contains("[E"),
            "cites evidence: {}",
            conclusion.why
        );
    }

    #[test]
    fn a_missing_path_is_found_with_its_nearest_ancestor() {
        let dir = std::env::temp_dir().join(format!("omnia-why-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        let missing = dir.join("reprots/q3.csv");
        let command = format!("cat {}", missing.display());
        let output = format!("cat: {}: No such file or directory", missing.display());
        let failure = failure(&command, 1, Some(&output));
        let evidence = gather(&failure);
        let conclusion = conclude(&failure, &evidence).expect("conclusive");
        assert!(conclusion.what.contains("does not exist"), "{conclusion:?}");
        assert!(
            conclusion.try_these.iter().any(|t| t.contains("reports")),
            "suggests the near miss: {conclusion:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_ordinary_failure_is_left_to_a_model() {
        let failure = failure(
            "make",
            2,
            Some("main.c:3:1: error: expected ';' before '}'"),
        );
        let evidence = gather(&failure);
        assert_eq!(conclude(&failure, &evidence), None);
    }

    #[test]
    fn paths_are_pulled_out_of_error_text() {
        assert_eq!(
            paths_in_text("cp: cannot create regular file '/etc/hosts': Permission denied"),
            vec!["/etc/hosts"]
        );
        assert_eq!(
            paths_in_text("open /var/lib/dpkg/lock-frontend. It is held"),
            vec!["/var/lib/dpkg/lock-frontend"]
        );
        assert_eq!(
            paths_in_text("cc1: fatal error: src/main.c: No such file or directory"),
            vec!["src/main.c"]
        );
    }

    #[test]
    fn inputs_are_told_apart_from_what_a_command_creates() {
        let args = |line: &str| path_arguments(&command_words(line));
        assert_eq!(
            args("cp ./a.txt /srv/new/"),
            vec![("./a.txt".into(), true), ("/srv/new/".into(), false)]
        );
        assert_eq!(args("mkdir -p ./x/y"), vec![("./x/y".into(), false)]);
        assert_eq!(
            args("sort ./in.txt > ./out.txt 2>/dev/null"),
            vec![("./in.txt".into(), true)]
        );
        assert_eq!(args("wc -l <./in.txt"), vec![("./in.txt".into(), true)]);
    }

    #[test]
    fn a_missing_input_is_named_even_when_nothing_was_captured() {
        let failure = failure("cat ./omnia-definitely-missing.txt", 1, None);
        let evidence = gather(&failure);
        let conclusion = conclude(&failure, &evidence).expect("conclusive");
        assert!(conclusion.what.contains("does not exist"), "{conclusion:?}");
        assert!(conclusion.why.contains("not kept"), "{conclusion:?}");

        let failure = self::failure("cp ./omnia-missing-src ./omnia-missing-dst", 1, None);
        let conclusion = conclude(&failure, &gather(&failure)).expect("conclusive");
        assert!(
            conclusion.what.contains("omnia-missing-src"),
            "{conclusion:?}"
        );
    }

    #[test]
    fn ports_and_hosts_are_read_from_connection_errors() {
        assert_eq!(
            ports_in("curl: (7) Failed to connect to localhost port 8080: Connection refused"),
            vec![8080]
        );
        assert!(!remote_host_in("Failed to connect to localhost port 8080"));
        assert!(remote_host_in(
            "Failed to connect to api.example.com port 443"
        ));
        assert!(!remote_host_in("connect to 127.0.0.1:5432 failed"));
    }

    #[test]
    fn listening_sockets_are_read_from_the_kernel_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F99 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41234 1 0
   1: 0100007F:9C40 0100007F:1F99 01 00000000:00000000 00:00000000 00000000  1000        0 41299 1 0
";
        assert_eq!(
            parse_listeners(table),
            vec![Listener {
                address: "127.0.0.1".into(),
                port: 8089,
                uid: 1000,
                inode: 41234,
            }]
        );
    }

    #[test]
    fn units_are_named_with_or_without_their_suffix() {
        assert_eq!(
            unit_names("sudo systemctl restart nginx", ""),
            vec!["nginx.service"]
        );
        assert_eq!(
            unit_names("x", "Job for postgresql@16-main.service failed"),
            vec!["postgresql@16-main.service"]
        );
    }

    #[test]
    fn df_output_is_parsed() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                   /dev/sda2 100 97 3 97% /\n";
        assert_eq!(parse_df(out), vec![("/".into(), 97)]);
    }

    #[test]
    fn write_access_follows_owner_then_group_then_other() {
        assert!(may_write(1000, 1000, 0o644, 1000, &[]));
        assert!(!may_write(0, 0, 0o644, 1000, &[1000]));
        assert!(may_write(0, 27, 0o664, 1000, &[27]));
        // The owner bits decide for the owner, even when other is wider.
        assert!(!may_write(1000, 0, 0o446, 1000, &[]));
        assert!(may_write(0, 0, 0o600, 0, &[]));
    }

    #[test]
    fn quoting_is_only_added_when_needed() {
        assert_eq!(shell_quote("/var/log"), "/var/log");
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
    }
}
