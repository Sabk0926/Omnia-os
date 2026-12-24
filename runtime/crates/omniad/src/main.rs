//! `omniad`: the Omnia daemon.
//!
//! It watches the machine and the kernel, and it fixes what it knows how to
//! fix only when something below it can stop it from doing the
//! unrecoverable: the BPF guard (DESIGN.md, Safety). It watches:
//!
//! * **the kernel**: it opens `/dev/omnia`, checks the module speaks this
//!   ABI, reads the guard's state, and reads the module's event ring;
//! * **the machine**: failed units, full disks, memory pressure and heat,
//!   read every five seconds by [`sensors`] and posted into the ring, so the
//!   kernel stamps them with who sent them, then read back;
//! * **itself**: a status file for `omni doctor` and `omni`, and the systemd
//!   watchdog.
//!
//! Everything seen goes to the event journal (`omni events`).
//!
//! The executor role -- the one process the kernel recognises as entitled
//! to act, which it watches with a heartbeat -- is claimed only when the
//! guard reports it is enforcing (see [`gate`]). With it, a service that
//! failed is restarted through `omni act`, and recorded in the change ledger
//! (see [`heal`]); without it, or on a server, the restart is written down
//! for a person to run with `omni approve`.

#![forbid(unsafe_op_in_unsafe_fn)]

mod gate;
mod heal;
mod journal;
mod sensors;

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omnia_abi::{EventType, GuardStatus, Stats, DEVICE_PATH};
use omnia_core::config::{Config, Settings};
use omnia_core::{notify, paths};
use omnia_kernel::OmniaDevice;
use serde_json::json;

use gate::{Kernel, Mode};
use heal::Heal;
use journal::Journal;
use omnia_autonomy::Stance;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How often the sensors read, the heartbeat beats and the status is
/// written. The module's watchdog fires after sixty seconds of silence.
const TICK: Duration = Duration::from_secs(5);

const HELP: &str = "\
omniad — the Omnia daemon.

USAGE
  omniad            run (what omniad.service does)
  omniad status     print what the running daemon last said about itself

It watches the kernel module's event ring, failed units, disk space, memory
pressure and temperature, and records what it sees for `omni events`. A
service that fails is restarted, at most three times an hour, and a disk
over 90% full has apt's package cache cleared, and its logs shrunk past
[daemon] trim_logs_at; each is recorded for `omni` and counted by the
kernel. It acts only while the guard is enforcing the never-list. On a server, or with [daemon] act = \"propose\", it writes the
restart down for `sudo omni approve` instead.
";

fn main() {
    // Before any thread: what it runs (omni, systemctl) must not inherit it.
    notify::keep_to_self();
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["-h" | "--help" | "help"] => {
            print!("{HELP}");
            0
        }
        ["-V" | "--version" | "version"] => {
            println!("omniad {VERSION}");
            0
        }
        ["status"] => status(),
        [] | ["run"] => {
            let config = match Config::load(false) {
                Ok(config) => config,
                Err(e) => {
                    eprintln!("omniad: {e}");
                    return 78;
                }
            };
            omnia_core::log::init(&config.settings.general.log_level);
            daemon(&config.settings)
        }
        _ => {
            eprintln!("omniad: unknown arguments: {}\n\n{HELP}", args.join(" "));
            2
        }
    }
}

fn status() -> i32 {
    match std::fs::read_to_string(paths::daemon_status()) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(_) => {
            eprintln!(
                "omniad is not running (no {})",
                paths::daemon_status().display()
            );
            3
        }
    }
}

/// What the kernel side looks like right now.
fn look(device: Option<&OmniaDevice>, opened: &Option<String>) -> (Kernel, Option<GuardStatus>) {
    match device {
        None => (
            Kernel::NoDevice(opened.clone().unwrap_or_else(|| "no device".into())),
            None,
        ),
        Some(device) => match device.guard() {
            Ok(guard) => (Kernel::Guard(guard.state()), Some(guard)),
            Err(e) => (
                Kernel::NoDevice(format!("the guard status is unreadable: {e}")),
                None,
            ),
        },
    }
}

fn daemon(settings: &Settings) -> i32 {
    let autonomy_allowed = settings.daemon.autonomy;
    let journal = Arc::new(Mutex::new(Journal::open(&paths::events_journal())));
    let (device, open_error) = match OmniaDevice::open(Path::new(DEVICE_PATH)) {
        Ok(device) => (Some(device), None),
        Err(e) => (None, Some(describe_open_error(&e))),
    };

    // The ring is read on its own thread: a read blocks until there is
    // something to read.
    if let Some(device) = &device {
        match device.try_clone() {
            Ok(mut reader) => {
                let journal = Arc::clone(&journal);
                std::thread::spawn(move || loop {
                    match reader.read_events() {
                        Ok(events) => {
                            let mut journal = journal.lock().unwrap_or_else(|p| p.into_inner());
                            for event in &events {
                                journal.record(event, "kernel");
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            omnia_core::warn!("omniad", "reading the event ring: {e}");
                            std::thread::sleep(Duration::from_secs(1));
                        }
                    }
                });
            }
            Err(e) => omnia_core::warn!("omniad", "cannot read the event ring: {e}"),
        }
    }

    let started = omnia_registry::now_epoch_seconds();
    let mut sensors = sensors::all();
    let mut heal = Heal::new();
    let mut claimed = false;
    let mut announced: Option<Mode> = None;
    loop {
        // The guard is read every tick: it can be loaded, or fail, while
        // the daemon runs, and the mode follows it.
        let (kernel, guard) = look(device.as_ref(), &open_error);
        let mut mode = gate::decide(&kernel, autonomy_allowed);
        if mode == Mode::Autonomous && !claimed {
            if let Some(device) = &device {
                match device.claim() {
                    Ok(()) => claimed = true,
                    Err(e) => {
                        mode = Mode::Observe(format!("the kernel refused the executor claim: {e}"))
                    }
                }
            }
        }
        if announced.as_ref() != Some(&mode) {
            omnia_core::info!("omniad", "{}: {}", mode.name(), mode.reason());
            announced = Some(mode.clone());
        }

        let stance = heal::stance(settings, &mode, claimed);
        let trim_at = settings.daemon.trim_logs_at;
        heal.tick(&stance, trim_at);
        // Every action that reached the ledger, counted where this daemon
        // cannot take the count back.
        for _ in 0..heal.recorded() {
            if let Some(Err(e)) = device.as_ref().filter(|_| claimed).map(OmniaDevice::acted) {
                omnia_core::warn!("omniad", "the kernel did not count an action: {e}");
            }
        }
        for sensor in sensors.iter_mut() {
            for event in sensor.sense() {
                match event.kind {
                    EventType::UnitFail => heal.failed(&event.payload, &stance),
                    EventType::DiskPressure => heal.full(&event.payload, &stance, trim_at),
                    _ => {}
                }
                // Through the kernel when there is one, so the event is
                // stamped with who sent it and counted where this daemon
                // cannot rewrite the count. Straight to the journal if not.
                let posted = device.as_ref().map(|d| d.emit(&event));
                if !matches!(posted, Some(Ok(()))) {
                    if let Some(Err(e)) = posted {
                        omnia_core::warn!("omniad", "posting to the ring: {e}");
                    }
                    let mut journal = journal.lock().unwrap_or_else(|p| p.into_inner());
                    journal.record(&event, "daemon");
                }
            }
        }

        if claimed {
            if let Some(Err(e)) = device.as_ref().map(OmniaDevice::heartbeat) {
                omnia_core::error!("omniad", "heartbeat refused: {e}; no longer the executor");
                claimed = false;
            }
        }

        let stats = device.as_ref().and_then(|d| d.stats().ok());
        let actions = device.as_ref().and_then(|d| d.actions().ok());
        let written = journal.lock().map(|j| j.written).unwrap_or(0);
        let names: Vec<&str> = sensors.iter().map(|s| s.name()).collect();
        write_status(&Status {
            started,
            mode: &mode,
            guard: guard.as_ref(),
            device_error: open_error.as_deref(),
            claimed,
            stats: stats.as_ref(),
            actions,
            journaled: written,
            sensors: &names,
            stance: &stance,
            inbox: heal.inbox(),
        });

        notify::send(&format!(
            "READY=1\nWATCHDOG=1\nSTATUS={}: {}",
            mode.name(),
            mode.reason()
        ));
        std::thread::sleep(TICK);
    }
}

fn describe_open_error(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => {
            format!("no {DEVICE_PATH}: the omnia_kmod module is not loaded")
        }
        io::ErrorKind::PermissionDenied => format!("{DEVICE_PATH}: permission denied"),
        _ => format!("{DEVICE_PATH}: {e}"),
    }
}

struct Status<'a> {
    started: u64,
    mode: &'a Mode,
    guard: Option<&'a GuardStatus>,
    device_error: Option<&'a str>,
    claimed: bool,
    stats: Option<&'a Stats>,
    /// The executor's actions since boot, as the kernel counted them; none
    /// from a module that does not count.
    actions: Option<u64>,
    journaled: u64,
    sensors: &'a [&'a str],
    stance: &'a Stance,
    inbox: &'a serde_json::Value,
}

fn status_json(status: &Status) -> serde_json::Value {
    json!({
        "pid": std::process::id(),
        "version": VERSION,
        "started_at": status.started,
        "updated_at": omnia_registry::now_epoch_seconds(),
        "mode": status.mode.name(),
        "reason": status.mode.reason(),
        "device": {
            "present": status.device_error.is_none(),
            "error": status.device_error,
        },
        "guard": status.guard.map(|g| json!({
            "state": g.state().label(),
            "hooks_attached": g.hooks_attached,
            "denials": g.denials,
        })),
        "executor_claimed": status.claimed,
        "kernel": status.stats.map(|s| json!({
            "events_emitted": s.events_emitted,
            "events_dropped": s.events_dropped,
            "executor_pid": s.executor_pid,
            "readers": s.readers,
            "executor_actions": status.actions,
        })),
        "events_journaled": status.journaled,
        "journal": paths::events_journal(),
        "sensors": status.sensors,
        "acting": match status.stance {
            Stance::Act => json!({"stance": "act", "reason": "it fixes what it can and records it"}),
            Stance::Propose(why) => json!({"stance": "propose", "reason": why}),
            Stance::Off(why) => json!({"stance": "off", "reason": why}),
        },
        "inbox": status.inbox,
    })
}

/// Written whole and renamed into place, so a reader never sees half.
fn write_status(status: &Status) {
    let path = paths::daemon_status();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let temporary = path.with_extension("json.tmp");
    let text = format!("{:#}\n", status_json(status));
    if std::fs::write(&temporary, text).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_says_why_it_is_not_acting() {
        let mode = gate::decide(&Kernel::Guard(omnia_abi::GuardState::Absent), true);
        let status = status_json(&Status {
            started: 1,
            mode: &mode,
            guard: Some(&GuardStatus::default()),
            device_error: None,
            claimed: false,
            stats: Some(&Stats::default()),
            actions: Some(0),
            journaled: 3,
            sensors: &["failed units"],
            stance: &Stance::Propose("the guard is not loaded".into()),
            inbox: &json!({"did": [], "needs_you": []}),
        });
        assert_eq!(status["mode"], "observe");
        assert!(status["reason"]
            .as_str()
            .unwrap()
            .contains("guard is not loaded"));
        assert_eq!(status["guard"]["state"], "absent");
        assert_eq!(status["executor_claimed"], false);
        assert_eq!(status["kernel"]["executor_pid"], 0);
        assert_eq!(status["acting"]["stance"], "propose");
    }

    #[test]
    fn a_missing_module_is_described_plainly() {
        let e = io::Error::from(io::ErrorKind::NotFound);
        assert!(describe_open_error(&e).contains("not loaded"));
    }
}
