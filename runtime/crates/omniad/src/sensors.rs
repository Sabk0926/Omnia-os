//! What the daemon watches from userspace.
//!
//! The kernel module's ring carries events, but most of what matters on a
//! machine is level-triggered state no BPF program needs to see: a unit that
//! has failed, a disk that is nearly full, memory under pressure, a part
//! running hot. These read it, every tick, and turn changes into events.
//!
//! Each one fires on the edge, not the level. A disk at 96% is reported once
//! when it crosses 90%, and again only after it has dropped back under 85%
//! and crossed again: an event every five seconds for the same full disk
//! would bury everything else in the journal.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use omnia_abi::{Event, EventType, Severity};

pub trait Sensor {
    fn name(&self) -> &'static str;
    fn sense(&mut self) -> Vec<Event>;
}

pub fn all() -> Vec<Box<dyn Sensor + Send>> {
    vec![
        Box::new(UnitFailures::default()),
        Box::new(Disk::default()),
        Box::new(Memory::default()),
        Box::new(Thermal::default()),
    ]
}

// --- failed units ------------------------------------------------------------

/// A systemd unit that entered the failed state. Reported once per failure:
/// a unit that recovers and fails again is reported again.
#[derive(Default)]
pub struct UnitFailures {
    known: HashSet<String>,
}

impl Sensor for UnitFailures {
    fn name(&self) -> &'static str {
        "failed units"
    }

    fn sense(&mut self) -> Vec<Event> {
        let Some(out) = run(
            "systemctl",
            &["--failed", "--plain", "--no-legend", "--no-pager"],
        ) else {
            return Vec::new();
        };
        self.update(&failed_units(&out))
    }
}

impl UnitFailures {
    fn update(&mut self, failed: &[String]) -> Vec<Event> {
        let now: HashSet<String> = failed.iter().cloned().collect();
        let new: Vec<Event> = failed
            .iter()
            .filter(|unit| !self.known.contains(*unit))
            .map(|unit| Event::emit(EventType::UnitFail, Severity::Error, unit))
            .collect();
        self.known = now;
        new
    }
}

/// Unit names from `systemctl --failed --plain --no-legend`.
pub fn failed_units(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.contains('.'))
        .map(str::to_string)
        .collect()
}

// --- disk --------------------------------------------------------------------

const DISK_FULL: f64 = 0.90;
const DISK_REARM: f64 = 0.85;

/// A filesystem crossing 90% used. Pseudo-filesystems and the read-only
/// image a live session runs from are not counted: they are always full.
#[derive(Default)]
pub struct Disk {
    tripped: HashSet<String>,
}

impl Sensor for Disk {
    fn name(&self) -> &'static str {
        "disk space"
    }

    fn sense(&mut self) -> Vec<Event> {
        let Some(out) = run(
            "df",
            &[
                "-B1",
                "--output=target,size,avail",
                "-x",
                "tmpfs",
                "-x",
                "devtmpfs",
                "-x",
                "squashfs",
                "-x",
                "efivarfs",
                "-x",
                "iso9660",
            ],
        ) else {
            return Vec::new();
        };
        self.update(&filesystems(&out))
    }
}

impl Disk {
    fn update(&mut self, filesystems: &[(String, u64, u64)]) -> Vec<Event> {
        let mut events = Vec::new();
        for (mount, size, free) in filesystems {
            if *size == 0 {
                continue;
            }
            let used = 1.0 - (*free as f64 / *size as f64);
            if used >= DISK_FULL && self.tripped.insert(mount.clone()) {
                let severity = if used >= 0.98 {
                    Severity::Crit
                } else {
                    Severity::Warn
                };
                events.push(
                    Event::emit(EventType::DiskPressure, severity, mount).with_args(*free, *size),
                );
            } else if used < DISK_REARM {
                self.tripped.remove(mount);
            }
        }
        events
    }
}

/// `(mount point, size, available)` from `df -B1 --output=target,size,avail`.
pub fn filesystems(output: &str) -> Vec<(String, u64, u64)> {
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 3 {
                return None;
            }
            let n = fields.len();
            Some((
                fields[..n - 2].join(" "),
                fields[n - 2].parse().ok()?,
                fields[n - 1].parse().ok()?,
            ))
        })
        .collect()
}

// --- memory ------------------------------------------------------------------

/// PSI's "some avg10": the share of the last ten seconds in which at least
/// one task waited on memory. 20% is a machine visibly struggling.
const PSI_HIGH: f64 = 20.0;
const PSI_REARM: f64 = 10.0;

#[derive(Default)]
pub struct Memory {
    tripped: bool,
}

impl Sensor for Memory {
    fn name(&self) -> &'static str {
        "memory pressure"
    }

    fn sense(&mut self) -> Vec<Event> {
        let psi = std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|text| some_avg10(&text));
        let Some(avg10) = psi else {
            return Vec::new();
        };
        self.update(avg10)
    }
}

impl Memory {
    fn update(&mut self, avg10: f64) -> Vec<Event> {
        if avg10 >= PSI_HIGH && !self.tripped {
            self.tripped = true;
            return vec![Event::emit(
                EventType::MemPressure,
                Severity::Warn,
                "tasks are waiting on memory",
            )
            .with_args((avg10 * 100.0) as u64, 0)];
        }
        if avg10 < PSI_REARM {
            self.tripped = false;
        }
        Vec::new()
    }
}

/// "some avg10=1.23 avg60=..." from /proc/pressure/memory.
pub fn some_avg10(text: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

// --- temperature ---------------------------------------------------------------

/// A thermal zone within 5 °C of its first hot or critical trip point.
#[derive(Default)]
pub struct Thermal {
    tripped: HashMap<String, bool>,
}

/// One zone as read: its name, temperature and lowest hot or critical trip,
/// in millidegrees.
pub struct Zone {
    pub name: String,
    pub temp: i64,
    pub trip: Option<(i64, bool)>,
}

impl Sensor for Thermal {
    fn name(&self) -> &'static str {
        "temperature"
    }

    fn sense(&mut self) -> Vec<Event> {
        let zones = read_zones();
        self.update(&zones)
    }
}

impl Thermal {
    fn update(&mut self, zones: &[Zone]) -> Vec<Event> {
        let mut events = Vec::new();
        for zone in zones {
            let Some((trip, critical)) = zone.trip else {
                continue;
            };
            let tripped = self.tripped.entry(zone.name.clone()).or_default();
            if zone.temp >= trip - 5_000 && !*tripped {
                *tripped = true;
                let severity = if critical && zone.temp >= trip {
                    Severity::Crit
                } else {
                    Severity::Warn
                };
                events.push(
                    Event::emit(EventType::Thermal, severity, &zone.name)
                        .with_args(zone.temp.max(0) as u64, trip.max(0) as u64),
                );
            } else if zone.temp < trip - 10_000 {
                *tripped = false;
            }
        }
        events
    }
}

fn read_zones() -> Vec<Zone> {
    let Ok(entries) = std::fs::read_dir("/sys/class/thermal") else {
        return Vec::new();
    };
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok();
    let mut zones = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("thermal_zone") {
            continue;
        }
        let Some(temp) = read(path.join("temp")).and_then(|t| t.trim().parse().ok()) else {
            continue;
        };
        let mut trip: Option<(i64, bool)> = None;
        for n in 0..16 {
            let Some(kind) = read(path.join(format!("trip_point_{n}_type"))) else {
                break;
            };
            let kind = kind.trim();
            if kind != "hot" && kind != "critical" {
                continue;
            }
            let Some(at) = read(path.join(format!("trip_point_{n}_temp")))
                .and_then(|t| t.trim().parse::<i64>().ok())
            else {
                continue;
            };
            if at > 0 && trip.map_or(true, |(lowest, _)| at < lowest) {
                trip = Some((at, kind == "critical"));
            }
        }
        let label = read(path.join("type"))
            .map(|t| format!("{} ({name})", t.trim()))
            .unwrap_or(name);
        zones.push(Zone {
            name: label,
            temp,
            trip,
        });
    }
    zones
}

// --- running a command -----------------------------------------------------------

/// Run a read-only command with a deadline. `None` on failure or timeout, so
/// a hung `systemctl` costs one reading, not the daemon.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("SYSTEMD_COLORS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    reader.join().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_unit_is_reported_once_and_again_if_it_fails_again() {
        let mut sensor = UnitFailures::default();
        let failed = failed_units("nginx.service loaded failed failed A web server\n");
        assert_eq!(failed, ["nginx.service"]);
        assert_eq!(sensor.update(&failed).len(), 1);
        assert!(sensor.update(&failed).is_empty(), "still failed: not news");
        assert!(sensor.update(&[]).is_empty());
        let again = sensor.update(&failed);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].payload, "nginx.service");
        assert_eq!(again[0].kind, EventType::UnitFail);
    }

    #[test]
    fn a_full_disk_is_reported_on_the_way_up_only() {
        let df = "Mounted on            1B-blocks         Avail\n\
                  /                  1000000000      50000000\n\
                  /mnt/my disk       1000000000     500000000\n";
        let parsed = filesystems(df);
        assert_eq!(parsed[1].0, "/mnt/my disk", "mount points can have spaces");
        let mut sensor = Disk::default();
        let first = sensor.update(&parsed);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].payload, "/");
        assert_eq!((first[0].arg0, first[0].arg1), (50_000_000, 1_000_000_000));
        assert!(sensor.update(&parsed).is_empty());
        // Down to 80%, then back up past 90%: reported again.
        sensor.update(&[("/".into(), 100, 20)]);
        assert_eq!(sensor.update(&[("/".into(), 100, 5)]).len(), 1);
    }

    #[test]
    fn memory_pressure_reads_psi() {
        let psi = "some avg10=31.50 avg60=12.00 avg300=3.00 total=123\n\
                   full avg10=4.00 avg60=1.00 avg300=0.50 total=45\n";
        assert_eq!(some_avg10(psi), Some(31.5));
        let mut sensor = Memory::default();
        let events = sensor.update(31.5);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].arg0, 3150);
        assert!(sensor.update(40.0).is_empty());
        sensor.update(2.0);
        assert_eq!(sensor.update(25.0).len(), 1);
    }

    #[test]
    fn a_hot_zone_is_reported_near_its_trip_point() {
        let mut sensor = Thermal::default();
        let zone = |temp| Zone {
            name: "x86_pkg_temp (thermal_zone0)".into(),
            temp,
            trip: Some((100_000, true)),
        };
        assert!(sensor.update(&[zone(60_000)]).is_empty());
        let hot = sensor.update(&[zone(96_000)]);
        assert_eq!(hot.len(), 1);
        assert_eq!(hot[0].severity, Severity::Warn);
        assert!(
            sensor.update(&[zone(101_000)]).is_empty(),
            "already reported"
        );
        sensor.update(&[zone(80_000)]);
        let critical = sensor.update(&[zone(101_000)]);
        assert_eq!(critical[0].severity, Severity::Crit);
    }
}
