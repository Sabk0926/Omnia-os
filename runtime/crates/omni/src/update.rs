//! `omni update`: Ubuntu's updates and Omnia's own in one step, with
//! Omnia's part taken back if the machine is worse afterwards.
//!
//! Omnia publishes its packages on its GitHub releases as a signed apt
//! repository (DESIGN.md, decision 39). Every machine trusts one pinned key,
//! shipped in `omnia-archive-keyring`, and apt refuses anything that key did
//! not sign. Ubuntu's updates come from Ubuntu's archive, as they always do.
//!
//! An update is one apt transaction, recorded in the ledger before it runs.
//! What makes it safe to take is what happens around it:
//!
//! * **Signatures first.** If any repository fails its signature check while
//!   the lists are refreshed, nothing is changed at all.
//! * **The way back is kept before the way forward is taken.** Every Omnia
//!   package being replaced must have its current `.deb` in the cache, and
//!   every new one is cached as it arrives, so the next update can be taken
//!   back too. The ledger records `omni update --restore <snapshot>` as the
//!   update's undo.
//! * **Health is compared, not assumed.** Omnia's services, failed units, the
//!   guard and the daemon's heartbeat are read before and watched after. A
//!   service that was running and stops, or restarts by itself, or a guard
//!   that was active and is not, takes Omnia's part back at once.
//!
//! Ubuntu's part is not taken back: its archive keeps only the newest
//! version, and the cure for a bad Ubuntu update is Ubuntu's next one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use omnia_core::{paths, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::actions::{confirmed, record_and_run, revert};
use crate::changes::{ledger, ledger_error};
use crate::context::effective_uid;

/// Every Omnia package this machine has had, so any of them can come back.
pub const CACHE: &str = "/var/cache/omnia/packages";
/// What each update replaced, for its undo.
const SNAPSHOTS: &str = "/var/lib/omnia/updates";
const SOURCES_DIR: &str = "/etc/apt/sources.list.d";
const ARCHIVES: &str = "/var/cache/apt/archives";
/// Omnia's own services. One that ran before an update must run after it.
const SERVICES: [&str; 2] = ["omniad.service", "omnia-modeld.service"];
/// apt's upgrade: never removes a package, but may install one a new
/// version depends on.
const UPGRADE: [&str; 2] = ["upgrade", "--with-new-pkgs"];

// --- what apt says ---------------------------------------------------------

/// One package an upgrade would install, from `apt-get -s`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub name: String,
    /// `None`: newly installed.
    pub from: Option<String>,
    pub to: String,
    /// Where it comes from: `Omnia:stable`, `Ubuntu:24.04/noble-updates`.
    pub origin: String,
    pub arch: String,
}

impl Planned {
    /// Omnia's own packages, the part an update can take back.
    pub fn is_omnia(&self) -> bool {
        self.name == "omnia" || self.name.starts_with("omnia-")
    }

    pub fn deb(&self) -> String {
        cache_name(&self.name, &self.to, &self.arch)
    }
}

/// `Inst NAME [OLD] (NEW ORIGIN... [ARCH])` lines of a simulated upgrade.
pub fn parse_simulation(text: &str) -> Vec<Planned> {
    text.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("Inst ")?;
            let (name, rest) = rest.split_once(' ')?;
            let (from, rest) = match rest.strip_prefix('[') {
                Some(after) => {
                    let (old, after) = after.split_once("] ")?;
                    (Some(old.to_string()), after)
                }
                None => (None, rest),
            };
            let inner = rest.strip_prefix('(')?;
            let inner = &inner[..inner.find(')')?];
            let words: Vec<&str> = inner.split_whitespace().collect();
            let to = words.first()?.to_string();
            let arch = match words.last() {
                Some(last) if words.len() > 1 && last.starts_with('[') => {
                    last.trim_matches(['[', ']']).to_string()
                }
                _ => String::new(),
            };
            let end = if arch.is_empty() {
                words.len()
            } else {
                words.len() - 1
            };
            Some(Planned {
                name: name.split(':').next().unwrap_or(name).to_string(),
                from,
                to,
                origin: words[1..end].join(" "),
                arch,
            })
        })
        .collect()
}

/// What went wrong while the lists were refreshed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Refresh {
    /// A repository whose signature did not check out. Nothing is changed.
    pub untrusted: Vec<String>,
    /// A repository that could not be reached. Its old lists are used.
    pub unreachable: Vec<String>,
}

pub fn parse_refresh(text: &str) -> Refresh {
    const SIGNATURE: [&str; 7] = [
        "GPG error",
        "is not signed",
        "NO_PUBKEY",
        "BADSIG",
        "EXPKEYSIG",
        "does not have a Release file",
        "signatures were invalid",
    ];
    let mut refresh = Refresh::default();
    for line in text.lines().map(str::trim) {
        if SIGNATURE.iter().any(|s| line.contains(s)) {
            if !refresh.untrusted.iter().any(|l| l == line) {
                refresh.untrusted.push(line.to_string());
            }
        } else if line.starts_with("Err:") || line.contains("Failed to fetch") {
            refresh.unreachable.push(line.to_string());
        }
    }
    refresh
}

/// `'URI' FILENAME SIZE HASH` lines of `apt-get --print-uris`.
pub fn parse_print_uris(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix('\'')?;
            let (uri, rest) = rest.split_once('\'')?;
            let file = rest.split_whitespace().next()?;
            Some((file.to_string(), uri.to_string()))
        })
        .collect()
}

/// The file behind a `file:` URI, which apt uses in place instead of
/// copying into its archive.
pub fn local_path(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file:")?;
    let path = path.strip_prefix("//").unwrap_or(path);
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(String::from_utf8(out).ok()?))
}

/// The name apt and the cache give a package file. An epoch's colon is
/// written as `%3a`, as apt does.
pub fn cache_name(name: &str, version: &str, arch: &str) -> String {
    format!("{name}_{}_{arch}.deb", version.replace(':', "%3a"))
}

/// The URIs a sources file names, in either format.
pub fn uris_of(text: &str) -> Vec<String> {
    let mut uris = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("URIs:") {
            uris.extend(rest.split_whitespace().map(str::to_string));
        } else if let Some(rest) = line.strip_prefix("deb ") {
            let rest = match rest.trim_start().strip_prefix('[') {
                Some(options) => options.split_once(']').map_or("", |(_, r)| r),
                None => rest,
            };
            uris.extend(rest.split_whitespace().next().map(str::to_string));
        }
    }
    uris
}

/// Omnia's repository, as this machine has it configured.
fn omnia_uris() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(SOURCES_DIR) else {
        return Vec::new();
    };
    let mut uris = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("omnia") && (name.ends_with(".sources") || name.ends_with(".list")) {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                uris.extend(uris_of(&text));
            }
        }
    }
    uris
}

// --- health ----------------------------------------------------------------

/// What an update must not make worse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    /// Omnia's services: their state and how often systemd restarted them.
    pub services: BTreeMap<String, (String, u64)>,
    pub failed: BTreeSet<String>,
    /// The guard, as the daemon last reported it.
    pub guard: Option<String>,
    /// The daemon wrote its status in the last thirty seconds.
    pub daemon_fresh: bool,
}

/// What got worse, and what has not settled yet.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub worse: Vec<String>,
    pub waiting: Vec<String>,
}

pub fn compare(before: &Health, after: &Health) -> Verdict {
    let mut verdict = Verdict::default();
    for (unit, (was, restarts_before)) in &before.services {
        if was != "active" {
            continue;
        }
        let (now, restarts) = after
            .services
            .get(unit)
            .cloned()
            .unwrap_or_else(|| ("inactive".into(), 0));
        if restarts > *restarts_before {
            verdict.worse.push(format!(
                "{unit} has restarted by itself {} time{} since the update",
                restarts - restarts_before,
                if restarts - restarts_before == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        } else if matches!(now.as_str(), "failed" | "inactive") {
            verdict
                .worse
                .push(format!("{unit} was running and now is {now}"));
        } else if now != "active" {
            verdict.waiting.push(format!("{unit} is {now}"));
        }
    }
    for unit in after.failed.difference(&before.failed) {
        verdict
            .worse
            .push(format!("{unit} failed after the update"));
    }
    if before.daemon_fresh && !after.daemon_fresh {
        verdict
            .waiting
            .push("omniad has not reported itself since the update".into());
    }
    if before.guard.as_deref() == Some("active") && after.guard.as_deref() != Some("active") {
        let line = format!(
            "the guard was active and is now {}",
            after.guard.as_deref().unwrap_or("unreported")
        );
        if after.daemon_fresh {
            verdict.worse.push(line);
        } else {
            verdict.waiting.push(line);
        }
    }
    verdict
}

fn health_now() -> Health {
    let mut health = Health::default();
    for unit in SERVICES {
        let out = Command::new("systemctl")
            .args(["show", unit, "-p", "ActiveState", "-p", "NRestarts"])
            .output();
        let text = out
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let field = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or_default()
                .to_string()
        };
        health.services.insert(
            unit.to_string(),
            (
                field("ActiveState="),
                field("NRestarts=").parse().unwrap_or(0),
            ),
        );
    }
    if let Ok(out) = Command::new("systemctl")
        .args(["--failed", "--plain", "--no-legend", "--no-pager"])
        .output()
    {
        health.failed = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|u| u.contains('.'))
            .map(str::to_string)
            .collect();
    }
    if let Some(status) = std::fs::read_to_string(paths::daemon_status())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    {
        let updated = status["updated_at"].as_u64().unwrap_or(0);
        health.daemon_fresh = omnia_registry::now_epoch_seconds().saturating_sub(updated) <= 30;
        health.guard = status["guard"]["state"].as_str().map(str::to_string);
    }
    health
}

/// Watch until the machine is as healthy as before, or plainly is not.
/// Services restart as their packages are configured, and a model can take
/// a minute to load, so one look is not enough either way.
fn settle(before: &Health) -> Vec<String> {
    let started = Instant::now();
    let (mut clean, mut bad) = (0, 0);
    let mut last = Verdict::default();
    std::thread::sleep(Duration::from_secs(3));
    while started.elapsed() < Duration::from_secs(120) {
        last = compare(before, &health_now());
        if !last.worse.is_empty() {
            clean = 0;
            bad += 1;
            if bad >= 2 {
                return last.worse;
            }
        } else if last.waiting.is_empty() {
            bad = 0;
            clean += 1;
            if clean >= 3 && started.elapsed() >= Duration::from_secs(10) {
                return Vec::new();
            }
        } else {
            clean = 0;
            bad = 0;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    last.worse.into_iter().chain(last.waiting).collect()
}

// --- running apt -----------------------------------------------------------

fn apt(args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new("apt-get")
        .args(args)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io("cannot run apt-get", e))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

/// What an update replaced and what it added, so it can be put back.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub install: Vec<PathBuf>,
    pub purge: Vec<String>,
}

/// `omni update --restore`: Omnia's packages as they were before an update.
pub fn restore(snapshot: &Path) -> Result<i32> {
    if effective_uid() != 0 {
        return Err(Error::config("restoring Omnia's packages needs root"));
    }
    let text = std::fs::read_to_string(snapshot)
        .map_err(|e| Error::io(format!("reading {}", snapshot.display()), e))?;
    let snapshot: Snapshot =
        serde_json::from_str(&text).map_err(|e| Error::config(format!("{e}")))?;
    let dpkg = |args: Vec<String>| -> Result<bool> {
        Command::new("dpkg")
            .args(args)
            .env("DEBIAN_FRONTEND", "noninteractive")
            .stdin(Stdio::null())
            .status()
            .map(|s| s.success())
            .map_err(|e| Error::io("cannot run dpkg", e))
    };
    let mut ok = true;
    if !snapshot.install.is_empty() {
        let mut args: Vec<String> = ["--force-confdef", "--force-confold", "-i"]
            .map(String::from)
            .to_vec();
        args.extend(snapshot.install.iter().map(|p| p.display().to_string()));
        ok &= dpkg(args)?;
    }
    if !snapshot.purge.is_empty() {
        let mut args = vec!["--purge".to_string()];
        args.extend(snapshot.purge.iter().cloned());
        ok &= dpkg(args)?;
    }
    Ok(if ok { 0 } else { 1 })
}

// --- omni update -------------------------------------------------------------

fn describe(plan: &[Planned]) -> String {
    let (omnia, ubuntu): (Vec<&Planned>, Vec<&Planned>) = plan.iter().partition(|p| p.is_omnia());
    let mut text = String::new();
    if !ubuntu.is_empty() {
        let names: Vec<&str> = ubuntu.iter().take(8).map(|p| p.name.as_str()).collect();
        text.push_str(&format!(
            "Ubuntu: {} package{} ({}{})\n",
            ubuntu.len(),
            if ubuntu.len() == 1 { "" } else { "s" },
            names.join(", "),
            if ubuntu.len() > 8 { ", ..." } else { "" }
        ));
    }
    if !omnia.is_empty() {
        text.push_str("Omnia:\n");
        for p in omnia {
            text.push_str(&format!(
                "  {:<20} {} -> {}\n",
                p.name,
                p.from.as_deref().unwrap_or("(new)"),
                p.to
            ));
        }
    }
    text
}

fn plan_json(plan: &[Planned]) -> serde_json::Value {
    json!(plan
        .iter()
        .map(|p| json!({
            "package": p.name, "from": p.from, "to": p.to,
            "origin": p.origin, "omnia": p.is_omnia(),
        }))
        .collect::<Vec<_>>())
}

pub fn run(check: bool, yes: bool, restore_from: Option<&str>, json: bool) -> Result<i32> {
    if let Some(path) = restore_from {
        return restore(Path::new(path));
    }
    let root = effective_uid() == 0;
    if !root && !check {
        return Err(Error::config_detail(
            "updating changes the machine, so it needs root",
            "run it as: sudo omni update   (or omni update --check to see what would change)",
        ));
    }

    let omnia = omnia_uris();
    if root {
        let (_, text) = apt(&["update"])?;
        let refresh = parse_refresh(&text);
        if !refresh.untrusted.is_empty() {
            for line in &refresh.untrusted {
                eprintln!("  {line}");
            }
            let ours = refresh.untrusted.iter().any(|line| {
                omnia
                    .iter()
                    .any(|uri| line.contains(uri.trim_end_matches('/')))
            });
            return Err(Error::config_detail(
                if ours {
                    "Omnia's repository failed its signature check, so nothing was changed"
                } else {
                    "a repository failed its signature check, so nothing was changed"
                },
                "an update is taken only from repositories this machine's keys vouch for",
            ));
        }
        for line in &refresh.unreachable {
            eprintln!("could not reach: {line}");
        }
    }
    if omnia.is_empty() && !json {
        println!(
            "Omnia's repository is not set up on this machine (its image was built without \
             Omnia's signing key), so only Ubuntu's updates apply."
        );
    }

    let mut simulate = vec!["-s"];
    simulate.extend(UPGRADE);
    let (ok, text) = apt(&simulate)?;
    if !ok {
        return Err(Error::config(format!(
            "apt could not plan the update:\n{}",
            text.lines()
                .filter(|l| l.starts_with("E:"))
                .collect::<Vec<_>>()
                .join("\n")
        )));
    }
    let plan = parse_simulation(&text);
    if plan.is_empty() {
        if json {
            println!("{}", json!({"state": "current"}));
        } else {
            println!("Everything is up to date.");
        }
        return Ok(0);
    }
    if check {
        if json {
            println!(
                "{}",
                json!({"state": "available", "updates": plan_json(&plan)})
            );
        } else {
            print!("{}", describe(&plan));
            if !root {
                println!("(as of the last refresh; sudo omni update --check refreshes first)");
            }
        }
        return Ok(0);
    }

    if !json {
        print!("{}", describe(&plan));
    }
    if !yes && !confirmed("Install these updates? [y/N] ") {
        println!("Nothing was changed.");
        return Ok(1);
    }

    // The way back, before the way forward.
    let omnia_plan: Vec<&Planned> = plan.iter().filter(|p| p.is_omnia()).collect();
    let mut snapshot = Snapshot::default();
    for p in &omnia_plan {
        match &p.from {
            Some(old) => {
                let name = cache_name(&p.name, old, &p.arch);
                let cached = Path::new(CACHE).join(&name);
                let archived = Path::new(ARCHIVES).join(&name);
                if !cached.is_file() && archived.is_file() {
                    std::fs::create_dir_all(CACHE)
                        .and_then(|()| std::fs::copy(&archived, &cached).map(|_| ()))
                        .map_err(|e| Error::io(format!("caching {name}"), e))?;
                }
                if !cached.is_file() {
                    return Err(Error::config_detail(
                        format!(
                            "there is no copy of {} {old} to go back to, so nothing was changed",
                            p.name
                        ),
                        format!(
                            "Omnia keeps one in {CACHE}; this one was installed some other way"
                        ),
                    ));
                }
                snapshot.install.push(cached);
            }
            None => snapshot.purge.push(p.name.clone()),
        }
    }

    // Fetch everything first, and keep Omnia's new packages, so this update
    // can be taken back by the next.
    let mut print = vec!["--print-uris", "-y"];
    print.extend(UPGRADE);
    let uris = parse_print_uris(&apt(&print)?.1);
    let mut download = vec!["--download-only", "-y"];
    download.extend(UPGRADE);
    let (ok, text) = apt(&download)?;
    if !ok {
        return Err(Error::config(format!(
            "the updates could not be downloaded, so nothing was changed:\n{}",
            text.lines()
                .filter(|l| l.starts_with("E:") || l.starts_with("Err:"))
                .collect::<Vec<_>>()
                .join("\n")
        )));
    }
    std::fs::create_dir_all(CACHE).map_err(|e| Error::io(format!("creating {CACHE}"), e))?;
    for p in &omnia_plan {
        let name = p.deb();
        let source = Some(Path::new(ARCHIVES).join(&name))
            .filter(|path| path.is_file())
            .or_else(|| uris.get(&name).and_then(|uri| local_path(uri)));
        match source {
            Some(source) => {
                std::fs::copy(&source, Path::new(CACHE).join(&name))
                    .map_err(|e| Error::io(format!("caching {name}"), e))?;
            }
            None => {
                eprintln!("could not keep a copy of {name}; the next update cannot go back to it")
            }
        }
    }

    let before = health_now();
    let undo = if omnia_plan.is_empty() {
        None
    } else {
        std::fs::create_dir_all(SNAPSHOTS)
            .map_err(|e| Error::io(format!("creating {SNAPSHOTS}"), e))?;
        let path = Path::new(SNAPSHOTS).join(format!(
            "{}-{}.json",
            omnia_registry::now_epoch_seconds(),
            std::process::id()
        ));
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&snapshot).unwrap_or_default(),
        )
        .map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "/usr/bin/omni".into());
        Some(vec![
            exe,
            "update".into(),
            "--restore".into(),
            path.display().to_string(),
        ])
    };
    let mut command: Vec<String> = vec!["apt-get".into(), "upgrade".into(), "-y".into()];
    command.push("--with-new-pkgs".into());
    let line = format!(
        "omni update: {} Ubuntu, {} Omnia",
        plan.len() - omnia_plan.len(),
        omnia_plan.len()
    );
    let ran = record_and_run("update", None, &line, &command, undo.clone())?;

    let take_back = |why: &str| -> Result<i32> {
        if undo.is_none() {
            eprintln!(
                "\nThe update made this machine worse ({why}), and it changed nothing of \
                 Omnia's to take back. Ubuntu's updates stay."
            );
            return Ok(1);
        }
        eprintln!("\nThe update made this machine worse: {why}\nTaking Omnia's part back.");
        let record = ledger().action(&ran.change).map_err(ledger_error)?;
        if record.state == omnia_audit::State::Acted {
            revert(&record, false)?;
        } else if let Some(command) = &undo {
            restore(Path::new(&command[3]))?;
        }
        let after = compare(&before, &health_now());
        if after.worse.is_empty() {
            eprintln!("Omnia's packages are back as they were. Ubuntu's updates stay.");
        } else {
            eprintln!(
                "Omnia's packages are back as they were, and still: {}",
                after.worse.join("; ")
            );
        }
        if json {
            println!(
                "{}",
                json!({"state": "rolled-back", "change": ran.change, "why": why})
            );
        }
        Ok(1)
    };

    if !ran.succeeded {
        return take_back(&format!("apt-get failed: {}", ran.detail));
    }
    let worse = settle(&before);
    if !worse.is_empty() {
        return take_back(&worse.join("; "));
    }

    if json {
        println!(
            "{}",
            json!({"state": "updated", "change": ran.change, "updates": plan_json(&plan)})
        );
    } else {
        println!(
            "\nUpdated: {} package{}. Omnia's services, the guard and the daemon are as \
             healthy as before.",
            plan.len(),
            if plan.len() == 1 { "" } else { "s" }
        );
        if undo.is_some() {
            println!("To take Omnia's part back:  sudo omni undo {}", ran.change);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_simulated_upgrade_is_read_package_by_package() {
        let text = "\
Reading package lists...
Inst omnia-cli [0.1.0] (0.2.0 Omnia:stable [amd64])
Inst libssl3t64 [3.0.13-0ubuntu3.4] (3.0.13-0ubuntu3.5 Ubuntu:24.04/noble-updates, Ubuntu:24.04/noble-security [amd64]) []
Inst omnia-archive-keyring (0.2.0 Omnia:stable [all])
Inst libc6:i386 [2.39-0ubuntu8] (2.39-0ubuntu8.1 Ubuntu:24.04/noble-updates [i386])
Conf omnia-cli (0.2.0 Omnia:stable [amd64])
";
        let plan = parse_simulation(text);
        assert_eq!(plan.len(), 4);
        assert_eq!(
            plan[0],
            Planned {
                name: "omnia-cli".into(),
                from: Some("0.1.0".into()),
                to: "0.2.0".into(),
                origin: "Omnia:stable".into(),
                arch: "amd64".into(),
            }
        );
        assert!(plan[0].is_omnia() && !plan[1].is_omnia());
        assert_eq!(
            plan[1].origin,
            "Ubuntu:24.04/noble-updates, Ubuntu:24.04/noble-security"
        );
        assert_eq!(plan[2].from, None);
        assert_eq!(plan[2].arch, "all");
        assert_eq!(plan[3].name, "libc6");
        assert_eq!(plan[0].deb(), "omnia-cli_0.2.0_amd64.deb");
        assert!(!Planned {
            name: "omniafake".into(),
            ..plan[0].clone()
        }
        .is_omnia());
    }

    #[test]
    fn a_bad_signature_stops_everything_and_an_unreachable_mirror_does_not() {
        // What apt 2.8 prints for a repository signed by a key it does not
        // trust, and for one it cannot reach.
        let text = "\
Err:1 file:/srv/forged ./ InRelease
  The following signatures couldn't be verified because the public key is not available: NO_PUBKEY BA7DD57D76D8FAA8
Reading package lists...
W: GPG error: file:/srv/forged ./ InRelease: The following signatures couldn't be verified because the public key is not available: NO_PUBKEY BA7DD57D76D8FAA8
E: The repository 'file:/srv/forged ./ InRelease' is not signed.
";
        let refresh = parse_refresh(text);
        assert_eq!(refresh.untrusted.len(), 3, "{refresh:?}");
        let offline = "\
Ign:1 http://archive.ubuntu.com/ubuntu noble InRelease
Err:2 http://archive.ubuntu.com/ubuntu noble-updates InRelease
  Temporary failure resolving 'archive.ubuntu.com'
W: Failed to fetch http://archive.ubuntu.com/ubuntu/dists/noble-updates/InRelease  Temporary failure resolving 'archive.ubuntu.com'
";
        let refresh = parse_refresh(offline);
        assert!(refresh.untrusted.is_empty());
        assert_eq!(refresh.unreachable.len(), 2);
    }

    #[test]
    fn where_apt_finds_each_package_is_read() {
        let text = "\
'file:/srv/repo/./omnia-cli_0.1.0%2bupdate1_amd64.deb' omnia-cli_0.1.0+update1_amd64.deb 790124 MD5Sum:fbc7
'https://github.com/o/r/releases/latest/download/./omnia_0.2.0_all.deb' omnia_0.2.0_all.deb 1460 SHA256:ab
";
        let uris = parse_print_uris(text);
        assert_eq!(uris.len(), 2);
        assert_eq!(
            local_path(&uris["omnia-cli_0.1.0+update1_amd64.deb"]),
            Some(PathBuf::from(
                "/srv/repo/./omnia-cli_0.1.0+update1_amd64.deb"
            ))
        );
        assert_eq!(local_path(&uris["omnia_0.2.0_all.deb"]), None);
        assert_eq!(
            local_path("file:///a%20b/c%25d"),
            Some(PathBuf::from("/a b/c%d"))
        );
        assert_eq!(local_path("file:/x%2"), Some(PathBuf::from("/x%2")));
        assert_eq!(cache_name("p", "1:2.0", "amd64"), "p_1%3a2.0_amd64.deb");
    }

    #[test]
    fn omnias_repository_is_found_in_either_format() {
        let deb822 =
            "Types: deb\nURIs: https://github.com/o/r/releases/latest/download/\nSuites: ./\n";
        assert_eq!(
            uris_of(deb822),
            ["https://github.com/o/r/releases/latest/download/"]
        );
        let one_line = "deb [signed-by=/k.gpg arch=amd64] file:/srv/repo ./\n# deb http://x y\n";
        assert_eq!(uris_of(one_line), ["file:/srv/repo"]);
    }

    fn healthy() -> Health {
        Health {
            services: BTreeMap::from([
                ("omniad.service".into(), ("active".into(), 0)),
                ("omnia-modeld.service".into(), ("inactive".into(), 0)),
            ]),
            failed: BTreeSet::new(),
            guard: Some("active".into()),
            daemon_fresh: true,
        }
    }

    #[test]
    fn what_counts_as_worse_after_an_update() {
        let before = healthy();
        assert_eq!(compare(&before, &before), Verdict::default());

        // A daemon that crash-loops reads as "activating" between attempts;
        // its restart count gives it away.
        let mut after = healthy();
        after
            .services
            .insert("omniad.service".into(), ("activating".into(), 3));
        after.daemon_fresh = false;
        let verdict = compare(&before, &after);
        assert!(
            verdict.worse[0].contains("restarted by itself 3 times"),
            "{verdict:?}"
        );
        after
            .services
            .insert("omniad.service".into(), ("activating".into(), 1));
        assert!(compare(&before, &after).worse[0].contains("restarted by itself 1 time since"));

        let mut after = healthy();
        after
            .services
            .insert("omniad.service".into(), ("failed".into(), 0));
        assert!(!compare(&before, &after).worse.is_empty());

        // Still starting is not worse yet, only not settled.
        let mut after = healthy();
        after
            .services
            .insert("omniad.service".into(), ("activating".into(), 0));
        let verdict = compare(&before, &after);
        assert!(verdict.worse.is_empty() && !verdict.waiting.is_empty());

        // A service that was not running before is not held to running after.
        let mut after = healthy();
        after
            .services
            .insert("omnia-modeld.service".into(), ("failed".into(), 0));
        assert!(compare(&before, &after).worse.is_empty());

        let mut after = healthy();
        after.failed.insert("nginx.service".into());
        assert!(compare(&before, &after).worse[0].contains("nginx.service"));

        let mut after = healthy();
        after.guard = Some("degraded".into());
        assert!(compare(&before, &after).worse[0].contains("guard"));
        after.daemon_fresh = false;
        assert!(compare(&before, &after).worse.is_empty());
    }

    #[test]
    fn a_snapshot_reads_back_as_it_was_written() {
        let snapshot = Snapshot {
            install: vec![PathBuf::from(
                "/var/cache/omnia/packages/omnia-cli_0.1.0_amd64.deb",
            )],
            purge: vec!["omnia-new".into()],
        };
        let text = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(serde_json::from_str::<Snapshot>(&text).unwrap(), snapshot);
    }
}
