//! Looking at the machine before answering a question about it.
//!
//! The same idea as `why`'s evidence, pointed the other way: there the
//! failure chooses the probes, here the question's words do. "Is my disk
//! full?" reads `df`; "what is listening on 8080?" reads the kernel's socket
//! table. A small model asked about a machine it cannot see will describe a
//! typical machine, confidently. Given what this one shows, it has nothing to
//! guess.
//!
//! Every probe is read-only and bounded, by `why`'s `probe` and its timeout.
//! Nothing here changes the machine or runs anything the question named.

use std::collections::HashMap;
use std::time::Duration;

use crate::why::evidence::{clip, listeners, probe};

/// The most of any one finding that is kept. Evidence is for citing, and it
/// all goes into a prompt with a fixed window.
const FINDING_LIMIT: usize = 1500;

/// One numbered thing that was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Short, for the "Looked at" line: "free space (df)".
    pub label: String,
    pub finding: String,
}

#[derive(Debug, Default)]
pub struct Evidence {
    pub items: Vec<Item>,
}

impl Evidence {
    fn add(&mut self, label: impl Into<String>, finding: impl Into<String>) {
        let finding = finding.into();
        let finding = finding.trim();
        if finding.is_empty() {
            return;
        }
        self.items.push(Item {
            label: label.into(),
            finding: clip(finding, FINDING_LIMIT),
        });
    }

    /// The numbered list, as the model sees it.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (n, item) in self.items.iter().enumerate() {
            out.push_str(&format!("[E{}] {}\n", n + 1, item.label));
            for line in item.finding.lines() {
                out.push_str(&format!("     {line}\n"));
            }
        }
        out
    }
}

/// What a question can be about, and so what to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Topic {
    Disk,
    BigFiles,
    Memory,
    Processes,
    Ports,
    Network,
    Services,
    Packages,
    Upgrades,
    Users,
    Time,
    Logs,
    Omnia,
    Hardware,
}

const KEYWORDS: &[(Topic, &[&str])] = &[
    (
        Topic::Disk,
        &[
            "disk",
            "disks",
            "space",
            "storage",
            "full",
            "drive",
            "drives",
            "partition",
            "partitions",
            "mount",
            "mounted",
            "mounts",
            "filesystem",
            "filesystems",
            "ssd",
            "hdd",
            "nvme",
            "free",
        ],
    ),
    (
        Topic::BigFiles,
        &[
            "biggest",
            "largest",
            "big",
            "large",
            "taking",
            "eating",
            "hogging",
            "folder",
            "folders",
            "directory",
            "directories",
        ],
    ),
    (Topic::Memory, &["memory", "ram", "swap", "mem", "oom"]),
    (
        Topic::Processes,
        &[
            "cpu",
            "load",
            "slow",
            "sluggish",
            "busy",
            "hot",
            "fan",
            "process",
            "processes",
            "program",
            "programs",
            "hog",
            "top",
            "running",
            "using",
        ],
    ),
    (
        Topic::Ports,
        &[
            "port",
            "ports",
            "listening",
            "listen",
            "listens",
            "socket",
            "sockets",
        ],
    ),
    (
        Topic::Network,
        &[
            "network",
            "internet",
            "online",
            "offline",
            "ip",
            "address",
            "addresses",
            "wifi",
            "ethernet",
            "connected",
            "connection",
            "dns",
            "gateway",
            "route",
            "interface",
            "interfaces",
            "hostname",
        ],
    ),
    (
        Topic::Services,
        &[
            "service", "services", "daemon", "daemons", "systemd", "unit", "units", "failed",
            "failing", "enabled", "started", "boot",
        ],
    ),
    (
        Topic::Packages,
        &[
            "package",
            "packages",
            "installed",
            "version",
            "versions",
            "apt",
            "dpkg",
            "snap",
        ],
    ),
    (
        Topic::Upgrades,
        &[
            "upgrade",
            "upgrades",
            "upgradable",
            "updates",
            "outdated",
            "patches",
        ],
    ),
    (
        Topic::Users,
        &[
            "user", "users", "logged", "login", "account", "accounts", "who", "sudo", "admin",
            "group", "groups",
        ],
    ),
    (Topic::Time, &["time", "date", "timezone", "clock", "today"]),
    (
        Topic::Logs,
        &[
            "log", "logs", "error", "errors", "journal", "crash", "crashed", "crashes", "warning",
            "warnings", "happened", "wrong",
        ],
    ),
    (
        Topic::Omnia,
        &[
            "omni",
            "omnia",
            "capability",
            "capabilities",
            "backup",
            "backups",
            "built",
            "model",
            "llm",
            "ai",
            "assistant",
        ],
    ),
    (
        Topic::Hardware,
        &[
            "hardware",
            "gpu",
            "graphics",
            "usb",
            "device",
            "devices",
            "battery",
            "temperature",
            "sensors",
            "kernel",
            "driver",
            "drivers",
            "specs",
            "processor",
            "cores",
        ],
    ),
];

/// The question's words, lowercased, without punctuation.
pub fn words(question: &str) -> Vec<String> {
    question
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '.' || c == '_' || c == '\''))
        .map(|w| {
            w.trim_matches(|c: char| c == '.' || c == '\'' || c == '-')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// The topics a question touches, in a fixed order.
pub fn topics(question: &str) -> Vec<Topic> {
    let words = words(question);
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    let mut found: Vec<Topic> = KEYWORDS
        .iter()
        .filter(|(_, list)| has(list))
        .map(|(topic, _)| *topic)
        .collect();
    // "Big" and "folder" mean something only about storage; "free" only
    // about storage or memory.
    if found.contains(&Topic::BigFiles) && !found.contains(&Topic::Disk) {
        found.retain(|t| *t != Topic::BigFiles);
    }
    // "Free memory" is not a question about disks: when "free" was the only
    // storage word, it was about the memory.
    let storage_words = KEYWORDS[0].1;
    if found.contains(&Topic::Memory)
        && words
            .iter()
            .filter(|w| storage_words.contains(&w.as_str()))
            .all(|w| w == "free")
    {
        found.retain(|t| *t != Topic::Disk);
    }
    if !ports_in(question).is_empty() && !found.contains(&Topic::Ports) {
        found.push(Topic::Ports);
    }
    found
}

/// Port numbers named in a question: "port 22", ":443", or any number from
/// 1024 up, which is too big to be a count of disks or users.
fn ports_in(question: &str) -> Vec<u16> {
    let words = words(question);
    let mut ports = Vec::new();
    let mut add = |port: u16| {
        if port > 0 && !ports.contains(&port) {
            ports.push(port);
        }
    };
    for (i, word) in words.iter().enumerate() {
        let after_port = i > 0 && matches!(words[i - 1].as_str(), "port" | "ports");
        if let Ok(port) = word.parse::<u16>() {
            if after_port || port >= 1024 {
                add(port);
            }
        }
    }
    for (at, _) in question.match_indices(':') {
        let digits: String = question[at + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(port) = digits.parse::<u16>() {
            add(port);
        }
    }
    ports
}

/// Things a question names that the machine may know by that name: a
/// service, a package. Short and common words are left out, so "is the
/// time right" does not look up a package called "the".
fn named_things(words: &[String]) -> Vec<String> {
    const COMMON: &[&str] = &[
        "the",
        "and",
        "for",
        "are",
        "was",
        "how",
        "what",
        "why",
        "who",
        "when",
        "where",
        "which",
        "this",
        "that",
        "with",
        "from",
        "have",
        "has",
        "does",
        "did",
        "can",
        "could",
        "should",
        "would",
        "will",
        "there",
        "their",
        "they",
        "them",
        "your",
        "you",
        "mine",
        "much",
        "many",
        "running",
        "installed",
        "version",
        "service",
        "package",
        "status",
        "using",
        "about",
        "show",
        "tell",
        "list",
        "check",
        "find",
        "any",
        "all",
        "now",
        "here",
        "right",
        "wrong",
        "machine",
        "computer",
        "system",
        "server",
        "please",
        "into",
        "out",
        "not",
        "use",
        "its",
        "it's",
        "what's",
        "whats",
        "is",
        "my",
        "on",
        "of",
        "in",
        "to",
        "a",
        "an",
        "it",
        "be",
        "do",
        "i",
        "me",
        "we",
        "our",
        "up",
        "down",
        "get",
        "got",
    ];
    let mut names = Vec::new();
    for word in words {
        let word = word.trim_end_matches(".service");
        if word.len() < 3 || COMMON.contains(&word) || word.parse::<u64>().is_ok() {
            continue;
        }
        if !names.iter().any(|n: &String| n == word) {
            names.push(word.to_string());
        }
    }
    names.truncate(8);
    names
}

/// Read what bears on the question. Always a short overview, so even a
/// vague question ("how is this machine doing?") has something to stand on.
pub fn gather(question: &str, home: Option<&str>) -> Evidence {
    let mut evidence = Evidence::default();
    let topics = topics(question);
    let words = words(question);
    let named = named_things(&words);

    evidence.add("overview (/proc)", overview());

    // A service named in the question gets its status whatever the topic:
    // "is nginx ok" names no topic at all.
    let units = matching_units(&named);
    let packages = matching_packages(&named);

    for topic in &topics {
        match topic {
            Topic::Disk => disk(&mut evidence),
            Topic::BigFiles => big_files(&mut evidence, home),
            Topic::Memory => memory(&mut evidence),
            Topic::Processes => processes(&mut evidence),
            Topic::Ports => ports(&mut evidence, &ports_in(question)),
            Topic::Network => network(&mut evidence),
            Topic::Services => services(&mut evidence),
            Topic::Packages => package_count(&mut evidence),
            Topic::Upgrades => upgrades(&mut evidence),
            Topic::Users => users(&mut evidence),
            Topic::Time => time(&mut evidence),
            Topic::Logs => logs(&mut evidence),
            Topic::Omnia => omnia(&mut evidence),
            Topic::Hardware => hardware(&mut evidence),
        }
    }
    for unit in units.iter().take(2) {
        unit_status(&mut evidence, unit);
    }
    if !packages.is_empty() {
        evidence.add("named packages (dpkg-query)", packages.join("\n"));
    }
    evidence
}

// --- the probes ------------------------------------------------------------

fn overview() -> String {
    let mut lines = Vec::new();
    if let Some(seconds) = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
    {
        lines.push(format!("up for {}", human_duration(seconds as u64)));
    }
    if let Ok(load) = std::fs::read_to_string("/proc/loadavg") {
        let parts: Vec<&str> = load.split_whitespace().take(3).collect();
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        lines.push(format!(
            "load average {} (1, 5, 15 min) on {cores} cores",
            parts.join(" ")
        ));
    }
    let meminfo = meminfo();
    if let (Some(total), Some(available)) = (meminfo.get("MemTotal"), meminfo.get("MemAvailable")) {
        lines.push(format!(
            "memory: {} available of {}",
            kib(*available),
            kib(*total)
        ));
    }
    if let Some(df) = probe("df", &["-hP", "/"]) {
        if let Some(line) = df.lines().nth(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 5 {
                lines.push(format!("/ is {} full ({} free of {})", f[4], f[3], f[1]));
            }
        }
    }
    lines.join("\n")
}

fn disk(evidence: &mut Evidence) {
    if let Some(df) = probe(
        "df",
        &[
            "-hP", "-x", "tmpfs", "-x", "devtmpfs", "-x", "squashfs", "-x", "efivarfs",
        ],
    ) {
        evidence.add("free space per filesystem (df -h)", df);
    }
    if let Some(lsblk) = probe("lsblk", &["-o", "NAME,SIZE,TYPE,FSTYPE,MOUNTPOINTS"]) {
        evidence.add("disks and partitions (lsblk)", lsblk);
    }
}

/// The biggest directories in the person's home. `du` is bounded by the
/// probe timeout, so a huge home gives no answer rather than a slow one.
fn big_files(evidence: &mut Evidence, home: Option<&str>) {
    let Some(home) = home else { return };
    let Some(du) = probe("du", &["-xk", "--max-depth=1", "--", home]) else {
        evidence.add(
            format!("biggest directories in {home} (du)"),
            "du did not finish in time; the home directory is large",
        );
        return;
    };
    let mut sizes: Vec<(u64, String)> = du
        .lines()
        .filter_map(|line| {
            let (size, path) = line.split_once('\t')?;
            Some((size.trim().parse().ok()?, path.to_string()))
        })
        .collect();
    sizes.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let lines: Vec<String> = sizes
        .iter()
        .take(9)
        .map(|(size, path)| format!("{:>9}  {path}", kib(*size)))
        .collect();
    evidence.add(
        format!("biggest directories in {home} (du)"),
        lines.join("\n"),
    );
}

fn memory(evidence: &mut Evidence) {
    let info = meminfo();
    let get = |k: &str| info.get(k).copied().unwrap_or(0);
    evidence.add(
        "memory (/proc/meminfo)",
        format!(
            "total {}, available {}, used by programs {}, cache {}\nswap: {} used of {}",
            kib(get("MemTotal")),
            kib(get("MemAvailable")),
            kib(get("MemTotal").saturating_sub(get("MemAvailable"))),
            kib(get("Cached") + get("Buffers")),
            kib(get("SwapTotal").saturating_sub(get("SwapFree"))),
            kib(get("SwapTotal")),
        ),
    );
    let top = top_by_memory(6);
    if !top.is_empty() {
        evidence.add("programs using the most memory (/proc)", top.join("\n"));
    }
}

fn processes(evidence: &mut Evidence) {
    let top = top_by_cpu(6, Duration::from_millis(400));
    if !top.is_empty() {
        evidence.add(
            "programs using the CPU now (/proc, 0.4 s sample)",
            top.join("\n"),
        );
    } else {
        evidence.add(
            "programs using the CPU now (/proc, 0.4 s sample)",
            "nothing used a noticeable share of the CPU while sampled",
        );
    }
    let top = top_by_memory(4);
    if !top.is_empty() {
        evidence.add("programs using the most memory (/proc)", top.join("\n"));
    }
}

fn ports(evidence: &mut Evidence, wanted: &[u16]) {
    let listening = listeners();
    let owners = socket_owners();
    let describe = |l: &crate::why::evidence::Listener| {
        let owner = owners
            .get(&l.inode)
            .cloned()
            .unwrap_or_else(|| format!("a process of uid {} (not visible to this user)", l.uid));
        format!("{}:{}  {owner}", l.address, l.port)
    };
    let mut lines: Vec<String> = Vec::new();
    for port in wanted {
        match listening.iter().find(|l| l.port == *port) {
            Some(l) => lines.push(format!("port {port}: {}", describe(l))),
            None => lines.push(format!("port {port}: nothing on this machine is listening")),
        }
    }
    let mut all: Vec<String> = listening.iter().map(describe).collect();
    all.sort();
    all.dedup();
    if !all.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push("everything listening for TCP connections:".into());
        lines.extend(all.into_iter().take(20));
    } else if lines.is_empty() {
        lines.push("nothing is listening for TCP connections".into());
    }
    evidence.add("listening ports (/proc/net/tcp)", lines.join("\n"));
}

fn network(evidence: &mut Evidence) {
    if let Some(addresses) = probe("ip", &["-brief", "address"]) {
        evidence.add("network interfaces (ip -brief address)", addresses);
    }
    match probe("ip", &["route", "show", "default"]) {
        Some(route) => evidence.add("default route (ip route)", route),
        None => evidence.add(
            "default route (ip route)",
            "none: this machine has no route to the internet",
        ),
    }
    if let Ok(resolv) = std::fs::read_to_string("/etc/resolv.conf") {
        let servers: Vec<&str> = resolv
            .lines()
            .filter(|l| l.starts_with("nameserver"))
            .collect();
        if !servers.is_empty() {
            evidence.add("DNS servers (/etc/resolv.conf)", servers.join("\n"));
        }
    }
    if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        evidence.add("hostname", name.trim());
    }
}

fn services(evidence: &mut Evidence) {
    match probe(
        "systemctl",
        &["--failed", "--plain", "--no-legend", "--no-pager"],
    ) {
        Some(failed) => evidence.add("failed units (systemctl --failed)", failed),
        None => evidence.add("failed units (systemctl --failed)", "none"),
    }
    if let Some(running) = probe(
        "systemctl",
        &[
            "list-units",
            "--type=service",
            "--state=running",
            "--plain",
            "--no-legend",
            "--no-pager",
        ],
    ) {
        let names: Vec<&str> = running
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        evidence.add(
            "running services (systemctl list-units)",
            format!("{} running: {}", names.len(), names.join(", ")),
        );
    }
}

/// Services whose name is a word of the question: "is ssh running".
fn matching_units(named: &[String]) -> Vec<String> {
    if named.is_empty() {
        return Vec::new();
    }
    let Some(units) = probe(
        "systemctl",
        &[
            "list-units",
            "--type=service",
            "--all",
            "--plain",
            "--no-legend",
            "--no-pager",
        ],
    ) else {
        return Vec::new();
    };
    let loaded: Vec<&str> = units
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    named
        .iter()
        .filter_map(|name| {
            loaded
                .iter()
                .find(|unit| unit.trim_end_matches(".service") == name)
                .map(|unit| unit.to_string())
        })
        .collect()
}

fn unit_status(evidence: &mut Evidence, unit: &str) {
    if let Some(status) = probe(
        "systemctl",
        &["status", "--no-pager", "--lines=8", "--", unit],
    ) {
        evidence.add(format!("systemctl status {unit}"), status);
    }
}

/// Installed packages whose name is a word of the question.
fn matching_packages(named: &[String]) -> Vec<String> {
    if named.is_empty() {
        return Vec::new();
    }
    let mut args = vec![
        "-W",
        "-f",
        "${Package} ${Version} ${db:Status-Status}\\n",
        "--",
    ];
    args.extend(named.iter().map(String::as_str));
    probe("dpkg-query", &args)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.ends_with(" installed"))
        .map(|l| l.trim_end_matches(" installed").to_string())
        .collect()
}

fn package_count(evidence: &mut Evidence) {
    if let Some(all) = probe("dpkg-query", &["-W", "-f", "${db:Status-Status}\\n"]) {
        let installed = all.lines().filter(|l| *l == "installed").count();
        evidence.add(
            "installed packages (dpkg-query)",
            format!("{installed} packages installed"),
        );
    }
}

fn upgrades(evidence: &mut Evidence) {
    match probe("apt", &["list", "--upgradable"]) {
        Some(list) => {
            let lines: Vec<&str> = list
                .lines()
                .filter(|l| l.contains('/') && !l.starts_with("WARNING"))
                .collect();
            let finding = if lines.is_empty() {
                "none, as of the last `apt update`".to_string()
            } else {
                format!(
                    "{} upgradable, as of the last `apt update`:\n{}",
                    lines.len(),
                    lines
                        .iter()
                        .take(12)
                        .copied()
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            };
            evidence.add("upgradable packages (apt list --upgradable)", finding);
        }
        None => evidence.add(
            "upgradable packages (apt list --upgradable)",
            "apt did not answer in time",
        ),
    }
}

fn users(evidence: &mut Evidence) {
    if let Some(who) = probe("who", &[]) {
        evidence.add("logged in now (who)", who);
    }
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        let people: Vec<String> = passwd
            .lines()
            .filter_map(|line| {
                let f: Vec<&str> = line.split(':').collect();
                let uid: u32 = f.get(2)?.parse().ok()?;
                ((1000..65534).contains(&uid)).then(|| format!("{} (uid {uid})", f[0]))
            })
            .collect();
        evidence.add(
            "people's accounts (/etc/passwd, uid 1000 and up)",
            if people.is_empty() {
                "none".to_string()
            } else {
                people.join(", ")
            },
        );
    }
    if let Ok(group) = std::fs::read_to_string("/etc/group") {
        if let Some(sudo) = group.lines().find(|l| l.starts_with("sudo:")) {
            let members = sudo.rsplit(':').next().unwrap_or("");
            evidence.add(
                "members of the sudo group (/etc/group)",
                if members.is_empty() { "none" } else { members },
            );
        }
    }
}

fn time(evidence: &mut Evidence) {
    if let Some(date) = probe("date", &["+%A %d %B %Y, %H:%M:%S %Z (UTC%z)"]) {
        evidence.add("the time here (date)", date);
    }
    let zone = std::fs::read_to_string("/etc/timezone")
        .ok()
        .map(|z| z.trim().to_string())
        .or_else(|| {
            std::fs::read_link("/etc/localtime").ok().map(|p| {
                p.to_string_lossy()
                    .rsplit("zoneinfo/")
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
        });
    if let Some(zone) = zone.filter(|z| !z.is_empty()) {
        evidence.add("time zone", zone);
    }
}

fn logs(evidence: &mut Evidence) {
    match probe(
        "journalctl",
        &["-p", "err", "-b", "--no-pager", "-o", "short", "-n", "15"],
    ) {
        Some(log) if !log.contains("No entries") => {
            evidence.add("errors logged since boot (journalctl -p err -b)", log)
        }
        Some(_) => evidence.add("errors logged since boot (journalctl -p err -b)", "none"),
        None => evidence.add(
            "errors logged since boot (journalctl -p err -b)",
            "the journal is not readable as this user; sudo journalctl -p err -b shows it",
        ),
    }
}

fn omnia(evidence: &mut Evidence) {
    let caps = probe(
        "dpkg-query",
        &[
            "-W",
            "-f",
            "${Package} ${Version} ${db:Status-Status}\\n",
            "omnia-cap-*",
        ],
    )
    .unwrap_or_default();
    let caps: Vec<&str> = caps
        .lines()
        .filter(|l| l.ends_with(" installed"))
        .map(|l| l.trim_end_matches(" installed"))
        .collect();
    evidence.add(
        "capabilities this machine has built (dpkg-query omnia-cap-*)",
        if caps.is_empty() {
            "none yet".to_string()
        } else {
            caps.join("\n")
        },
    );
}

fn hardware(evidence: &mut Evidence) {
    if let Some(lsblk) = probe("lsblk", &["-d", "-o", "NAME,SIZE,MODEL,TRAN"]) {
        evidence.add("disks (lsblk -d)", lsblk);
    }
    let mut sensors = Vec::new();
    if let Ok(zones) = std::fs::read_dir("/sys/class/thermal") {
        for zone in zones.flatten() {
            let path = zone.path();
            let kind = std::fs::read_to_string(path.join("type")).unwrap_or_default();
            if let Some(milli) = std::fs::read_to_string(path.join("temp"))
                .ok()
                .and_then(|t| t.trim().parse::<i64>().ok())
            {
                sensors.push(format!("{}: {:.0} °C", kind.trim(), milli as f64 / 1000.0));
            }
        }
    }
    if !sensors.is_empty() {
        sensors.sort();
        evidence.add("temperatures (/sys/class/thermal)", sensors.join("\n"));
    }
    if let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") {
        for supply in supplies.flatten() {
            let path = supply.path();
            if let Ok(capacity) = std::fs::read_to_string(path.join("capacity")) {
                let status = std::fs::read_to_string(path.join("status")).unwrap_or_default();
                evidence.add(
                    "battery (/sys/class/power_supply)",
                    format!("{}% {}", capacity.trim(), status.trim().to_lowercase()),
                );
            }
        }
    }
    if let Ok(net) = std::fs::read_dir("/sys/class/net") {
        let mut names: Vec<String> = net
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "lo")
            .collect();
        names.sort();
        evidence.add(
            "network adapters (/sys/class/net)",
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            },
        );
    }
}

// --- reading /proc -----------------------------------------------------------

fn meminfo() -> HashMap<String, u64> {
    std::fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            Some((
                key.to_string(),
                rest.split_whitespace().next()?.parse().ok()?,
            ))
        })
        .collect()
}

fn pids() -> Vec<u32> {
    std::fs::read_dir("/proc")
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn comm(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|c| c.trim().to_string())
        .unwrap_or_else(|_| "?".into())
}

/// Programs by resident memory, largest first.
fn top_by_memory(count: usize) -> Vec<String> {
    let mut sizes: Vec<(u64, u32)> = pids()
        .into_iter()
        .filter_map(|pid| {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let rss = status
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            Some((rss, pid))
        })
        .collect();
    sizes.sort_by(|a, b| b.cmp(a));
    sizes
        .into_iter()
        .take(count)
        .map(|(rss, pid)| format!("{:>9}  {} (pid {pid})", kib(rss), comm(pid)))
        .collect()
}

/// CPU time a process has used, in clock ticks.
fn cpu_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in parentheses and may contain spaces; fields follow it.
    let after = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    // utime and stime are fields 14 and 15 of the whole line, 12 and 13 here.
    Some(fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?)
}

/// Programs by share of one CPU over a short sample, busiest first.
fn top_by_cpu(count: usize, sample: Duration) -> Vec<String> {
    let before: HashMap<u32, u64> = pids()
        .into_iter()
        .filter_map(|pid| Some((pid, cpu_ticks(pid)?)))
        .collect();
    std::thread::sleep(sample);
    // Linux reports in USER_HZ, which is 100 on every architecture it ships.
    let ticks_per_second = 100.0;
    let mut busy: Vec<(f64, u32)> = before
        .iter()
        .filter_map(|(pid, then)| {
            let now = cpu_ticks(*pid)?;
            let percent =
                (now.saturating_sub(*then)) as f64 / ticks_per_second / sample.as_secs_f64()
                    * 100.0;
            (percent >= 1.0).then_some((percent, *pid))
        })
        .collect();
    busy.sort_by(|a, b| b.0.total_cmp(&a.0));
    busy.into_iter()
        .take(count)
        .map(|(percent, pid)| format!("{percent:>5.0}% of a core  {} (pid {pid})", comm(pid)))
        .collect()
}

/// Which process holds each socket, in one pass over /proc. Only processes
/// this user may inspect are seen, which as root is all of them.
fn socket_owners() -> HashMap<u64, String> {
    let mut owners = HashMap::new();
    for pid in pids() {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(link) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let link = link.to_string_lossy();
            if let Some(inode) = link
                .strip_prefix("socket:[")
                .and_then(|r| r.strip_suffix(']'))
                .and_then(|n| n.parse::<u64>().ok())
            {
                owners
                    .entry(inode)
                    .or_insert_with(|| format!("{} (pid {pid})", comm(pid)));
            }
        }
    }
    owners
}

fn kib(kib: u64) -> String {
    let bytes = kib as f64 * 1024.0;
    if bytes >= 1e12 {
        format!("{:.1} TB", bytes / 1e12)
    } else if bytes >= 1e9 {
        format!("{:.1} GB", bytes / 1e9)
    } else if bytes >= 1e6 {
        format!("{:.0} MB", bytes / 1e6)
    } else {
        format!("{:.0} kB", bytes / 1e3)
    }
}

fn human_duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3600;
    let minutes = seconds % 3600 / 60;
    match (days, hours) {
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{hours} h {minutes} min"),
        _ => format!("{days} d {hours} h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_choose_what_to_look_at() {
        assert_eq!(topics("is my disk full?"), vec![Topic::Disk]);
        assert_eq!(
            topics("what is taking up space in my home folder"),
            vec![Topic::Disk, Topic::BigFiles]
        );
        assert_eq!(
            topics("how much free memory do I have"),
            vec![Topic::Memory]
        );
        assert_eq!(topics("what is listening on port 8080"), vec![Topic::Ports]);
        assert_eq!(topics("what's on :443"), vec![Topic::Ports]);
        assert_eq!(
            topics("why is the computer so slow"),
            vec![Topic::Processes]
        );
        assert_eq!(
            topics("which services failed since boot"),
            vec![Topic::Services]
        );
        assert_eq!(
            topics("am I connected to the internet"),
            vec![Topic::Network]
        );
        assert!(
            topics("hello there").is_empty(),
            "small talk looks at nothing extra"
        );
    }

    #[test]
    fn big_and_folder_mean_nothing_without_storage() {
        assert!(!topics("open a big folder").contains(&Topic::BigFiles));
    }

    #[test]
    fn port_numbers_are_found_only_where_they_are_ports() {
        assert_eq!(ports_in("what is on port 22"), vec![22]);
        assert_eq!(ports_in("is 8080 open"), vec![8080]);
        assert_eq!(ports_in("what's on :443"), vec![443]);
        assert_eq!(ports_in("I have 3 disks"), Vec::<u16>::new());
    }

    #[test]
    fn named_things_skip_common_words_and_numbers() {
        let names = named_things(&words("is the nginx.service running on 80 and is ssh ok"));
        assert_eq!(names, vec!["nginx", "ssh"]);
    }

    #[test]
    fn words_keep_contractions_and_dotted_names() {
        assert_eq!(
            words("What's using nginx.service?"),
            vec!["what's", "using", "nginx.service"]
        );
    }

    #[test]
    fn cpu_time_is_read_past_a_name_with_spaces() {
        // The real file for this process parses; the format is checked by
        // reading our own.
        assert!(cpu_ticks(std::process::id()).is_some());
    }

    #[test]
    fn the_overview_is_always_there() {
        let evidence = gather("hello", None);
        assert_eq!(evidence.items[0].label, "overview (/proc)");
        assert!(evidence.items[0].finding.contains("load average"));
        let rendered = evidence.render();
        assert!(
            rendered.starts_with("[E1] overview (/proc)\n"),
            "{rendered}"
        );
    }

    #[test]
    fn sizes_and_durations_read_naturally() {
        assert_eq!(kib(2_097_152), "2.1 GB");
        assert_eq!(kib(500), "512 kB");
        assert_eq!(human_duration(3 * 3600 + 120), "3 h 2 min");
        assert_eq!(human_duration(90_000), "1 d 1 h");
    }
}
