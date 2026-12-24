//! `omni doctor` — re-establish that what this machine claims it can do, it
//! can still do.
//!
//! Ordinary monitoring tells you the backup unit exited 0. It cannot tell you
//! the backup can be restored. Because every capability keeps the test that
//! proved it, this machine has a growing, specific definition of "healthy", and
//! doctor is what runs it.
//!
//! Re-running a retained test is not a simulation: it is the same `prove` call
//! the forge gates on, against a scratch directory, with the same hostile
//! canary. A capability that passes here is one whose behaviour is unchanged
//! since the day it was kept.

use omnia_core::{paths, Result};
use omnia_forge::{prove, Scratch};
use omnia_model::ModelClient;

use crate::context::Context;
use crate::render;

pub fn run(context: &Context, offline: bool, json: bool) -> Result<i32> {
    let mut report = Report::default();

    configuration(context, &mut report);
    parts(context, &mut report);
    if offline {
        report.section("model", vec![("checked".into(), "no (--offline)".into())]);
    } else {
        model(context, &mut report);
        decisions(context, &mut report);
    }
    let mismatch = kernel(&mut report);
    network(&mut report);
    workspace(context, &mut report);
    packages(context, &mut report);
    let failures = capabilities(context, &mut report);

    if json {
        println!(
            "{}",
            serde_json::json!({
                "sections": report.as_json(),
                "capabilities_checked": report.checked,
                "capabilities_failing": failures,
            })
        );
    } else {
        print!("{}", report.render());
        println!("{}", report.verdict(failures));
        if mismatch {
            println!(
                "The change ledger and the kernel disagree about what omniad did (kernel, above)."
            );
        }
    }

    // Non-zero when a retained test fails, or the ledger and the kernel
    // disagree, so this is usable from a cron job or a monitoring check
    // without parsing the output.
    Ok(if failures > 0 || mismatch { 6 } else { 0 })
}

fn configuration(context: &Context, report: &mut Report) {
    let settings = &context.config.settings;
    let mut rows = vec![
        ("sources".into(), context.config.sources.join(", ")),
        ("profile".into(), settings.general.profile.clone()),
        ("model tier".into(), settings.model.tier.clone()),
    ];
    if context.config.suppressed.is_empty() {
        rows.push(("suppressed".into(), "nothing".into()));
    } else {
        // Silent suppression is how you get a bug report that takes a week to
        // diagnose. This is the whole reason Config records it.
        rows.push((
            "suppressed".into(),
            format!(
                "{} (locked by machine policy, so your setting had no effect)",
                context.config.suppressed.join(", ")
            ),
        ));
    }
    report.section("configuration", rows);
}

fn parts(context: &Context, report: &mut Report) {
    let names = context.catalog.names();
    let mut unusable = Vec::new();
    for name in &names {
        if let Ok(part) = context.catalog.get(name) {
            let missing = context.catalog.missing_binaries(part);
            if !missing.is_empty() {
                unusable.push(format!("{name} needs {}", missing.join(", ")));
            }
        }
    }

    report.section(
        "parts",
        vec![
            (
                "available".into(),
                format!("{} ({} from disk)", names.len(), context.installed_parts),
            ),
            (
                "usable here".into(),
                if unusable.is_empty() {
                    "all of them".into()
                } else {
                    unusable.join("; ")
                },
            ),
        ],
    );
}

fn model(context: &Context, report: &mut Report) {
    let settings = &context.config.settings.model;
    let client = ModelClient::from_config(settings);
    let reachable = client.reachable();

    let status = if !reachable {
        "not answering. Fetch a model and start the server: sudo omnia-modeld fetch".to_string()
    } else {
        match client.loaded_model() {
            Ok(Some(name)) => format!("answering, {name} loaded"),
            Ok(None) => "answering, but no model is loaded yet".into(),
            Err(e) => format!("answering, but /props did not parse: {e}"),
        }
    };

    let mut rows = vec![
        ("endpoint".into(), settings.base_url()),
        ("status".into(), status),
    ];
    if reachable {
        if let Ok(queue) = client.scheduler() {
            // Where the server put the model: the GPU, or the CPU and why.
            if let Some(runs) = queue["compute"]["sentence"].as_str() {
                rows.push(("runs".into(), runs.to_string()));
            }
            rows.extend(queue_rows(&queue));
        }
    }
    rows.push((
        "kv cache".into(),
        if settings.cache_static_prefix {
            "static prefix reused (this is what keeps planning fast without a GPU)".into()
        } else {
            "DISABLED — every request re-prefills the whole prompt".into()
        },
    ));
    report.section("model", rows);
}

/// The decision model: whether it answers, and whether the router uses it.
fn decisions(context: &Context, report: &mut Report) {
    let settings = &context.config.settings;
    let client = crate::router::decision_client(settings);
    let status = if client.reachable() {
        "answering".to_string()
    } else {
        "not running. Fetch it with: sudo omnia-modeld fetch decisions".to_string()
    };
    let router = if settings.router.decider == "decisions" {
        format!(
            "decides the lines the rules leave unclear; asks you when it is less sure \
             of an action or a build than {}, or of a service than {}",
            settings.router.min_confidence, settings.router.min_service_confidence
        )
    } else {
        "not used by the router ([router] decider is model)".into()
    };
    report.section(
        "decisions",
        vec![
            ("socket".into(), settings.decisions.socket.clone()),
            ("status".into(), status),
            ("router".into(), router),
        ],
    );
}

/// The scheduler's queue and today's use, as doctor rows.
fn queue_rows(queue: &serde_json::Value) -> Vec<(String, String)> {
    let people = queue["waiting"]["people"].as_u64().unwrap_or(0);
    let agents: u64 = queue["waiting"]["agents"]
        .as_object()
        .map(|waiting| waiting.values().filter_map(serde_json::Value::as_u64).sum())
        .unwrap_or(0);
    let running = match queue["running"]["who"].as_str() {
        Some(who) => format!("{who} has the model; "),
        None => String::new(),
    };
    let mut rows = vec![(
        "queue".into(),
        format!(
            "{running}{people} people and {agents} agent requests waiting; {} resumed after \
             a person",
            queue["resumed_after_a_person"].as_u64().unwrap_or(0)
        ),
    )];
    if let Some(today) = queue["today"]["agents"].as_object() {
        for (name, use_) in today {
            let used = use_["used"].as_u64().unwrap_or(0);
            let budget = match use_["tokens_per_day"].as_u64() {
                Some(budget) => format!("{used} of {budget} tokens today"),
                None => format!("{used} tokens today; no manifest now"),
            };
            rows.push((format!("agent {name}"), budget));
        }
    }
    rows
}

/// The network: whether the machine is online, and each device's state.
fn network(report: &mut Report) {
    let devices = crate::wifi::devices();
    if devices.is_empty() {
        report.section(
            "network",
            vec![(
                "status".into(),
                "unknown: NetworkManager is not answering".into(),
            )],
        );
        return;
    }
    let mut rows = vec![("status".into(), crate::wifi::summary(&devices))];
    for d in &devices {
        let what = if d.connection.is_empty() {
            format!("{}, {}", d.kind, d.state)
        } else {
            format!("{}, {}, {}", d.kind, d.state, d.connection)
        };
        rows.push((d.name.clone(), what));
    }
    report.section("network", rows);
}

/// The kernel section. True when the ledger and the kernel's count of the
/// daemon's actions disagree.
fn kernel(report: &mut Report) -> bool {
    let device = std::path::Path::new("/dev/omnia");
    let mut rows = vec![(
        "/dev/omnia".into(),
        if device.exists() {
            "present".into()
        } else {
            match omnia_core::firmware::module_refused_because() {
                Some(why) => format!("absent — {why}"),
                None => "absent — the kernel module is not loaded".into(),
            }
        },
    )];
    rows.push((
        "secure boot".into(),
        match omnia_core::firmware::secure_boot() {
            None => "does not apply: this machine booted by BIOS".into(),
            Some(true) => "on (omni secure-boot for the details)".into(),
            Some(false) => "off; to turn it on, first: sudo omni secure-boot setup".into(),
        },
    ));
    rows.extend(daemon_rows(
        std::fs::read_to_string(paths::daemon_status())
            .ok()
            .as_deref(),
        omnia_registry::now_epoch_seconds(),
    ));
    let (row, mismatch) = ledger_against_kernel(kernel_count(), ledger_count());
    rows.push(("actions".into(), row));
    report.section("kernel", rows);
    mismatch
}

/// What the kernel counted of the executor's actions since boot.
fn kernel_count() -> std::result::Result<u64, String> {
    if crate::context::effective_uid() != 0 {
        return Err("only root can ask the kernel: sudo omni doctor".into());
    }
    let device = omnia_kernel::OmniaDevice::open(std::path::Path::new("/dev/omnia"))
        .map_err(|e| format!("cannot open /dev/omnia: {e}"))?;
    device.actions().map_err(|e| e.to_string())
}

/// What the ledger shows of omniad's actions since boot: each one is
/// recorded as it starts.
fn ledger_count() -> Option<u64> {
    let entries = crate::changes::ledger().entries().ok()?;
    Some(actions_since(&entries, boot_time()?))
}

/// omniad's actions since boot whose outcome is recorded. The daemon tells
/// the kernel of one when `omni act` returns, just after that outcome is
/// written, so one still running is in neither count, and one whose process
/// was killed before it finished is in neither.
fn actions_since(entries: &[omnia_audit::Entry], boot: u64) -> u64 {
    use omnia_audit::Event;
    let started: std::collections::BTreeSet<&str> = entries
        .iter()
        .filter(|e| e.at >= boot)
        .filter(|e| matches!(&e.event, Event::Acting { by, .. } if by == crate::actions::DAEMON))
        .map(|e| e.change.as_str())
        .collect();
    entries
        .iter()
        .filter(|e| matches!(e.event, Event::Acted { .. }) && started.contains(e.change.as_str()))
        .count() as u64
}

/// When this boot began, in seconds since the epoch (`btime` in /proc/stat).
fn boot_time() -> Option<u64> {
    std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|t| t.trim().parse().ok())
}

/// The cross-check DESIGN.md asks for: the kernel counts the executor's
/// actions where the daemon cannot lower the count, so a ledger whose last
/// lines were cut off, which its hash chain alone cannot show, falls short
/// of it.
fn ledger_against_kernel(
    kernel: std::result::Result<u64, String>,
    ledger: Option<u64>,
) -> (String, bool) {
    match (kernel, ledger) {
        (Err(why), _) => (format!("not compared: {why}"), false),
        (Ok(counted), None) => (
            format!("{counted} since boot by the kernel's count; the ledger could not be read"),
            false,
        ),
        (Ok(counted), Some(shown)) if counted == shown => (
            format!("{counted} by omniad since boot, the same in the change ledger and the kernel"),
            false,
        ),
        (Ok(counted), Some(shown)) if shown < counted => (
            format!(
                "MISMATCH — the kernel counted {counted} of omniad's actions since boot and the \
                 ledger shows {shown}: entries are missing from the ledger"
            ),
            true,
        ),
        (Ok(counted), Some(shown)) => (
            format!(
                "MISMATCH — the ledger shows {shown} of omniad's actions since boot and the \
                 kernel counted {counted}: one was recorded that omniad did not report, or \
                 omniad stopped in the middle of one"
            ),
            true,
        ),
    }
}

/// What omniad last wrote about itself. It rewrites the file every five
/// seconds, so one much older than that is a daemon that has stopped.
fn daemon_rows(status: Option<&str>, now: u64) -> Vec<(String, String)> {
    let Some(status) = status.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
    else {
        return vec![(
            "omniad".into(),
            "not running — nothing is watching the kernel or the machine".into(),
        )];
    };
    let text = |key: &str| status[key].as_str().unwrap_or("?").to_string();
    let updated = status["updated_at"].as_u64().unwrap_or(0);
    let mut rows = Vec::new();
    if now.saturating_sub(updated) > 30 {
        rows.push((
            "omniad".into(),
            format!(
                "STALE — its status was last written {}s ago; it has stopped or hung",
                now.saturating_sub(updated)
            ),
        ));
    } else {
        rows.push((
            "omniad".into(),
            format!("{} — {}", text("mode"), text("reason")),
        ));
    }
    if let Some(guard) = status["guard"]["state"].as_str() {
        rows.push(("guard".into(), guard.to_string()));
    }
    rows.push((
        "executor".into(),
        if status["executor_claimed"].as_bool() == Some(true) {
            "claimed by omniad, heartbeating".into()
        } else {
            "not claimed: nothing on this machine may act on its own".into()
        },
    ));
    if let Some(dropped) = status["kernel"]["events_dropped"].as_u64() {
        if dropped > 0 {
            rows.push((
                "event ring".into(),
                format!("{dropped} events dropped: the reader fell behind"),
            ));
        }
    }
    rows.push((
        "events".into(),
        format!(
            "{} recorded since it started (omni events)",
            status["events_journaled"].as_u64().unwrap_or(0)
        ),
    ));
    rows
}

/// The forge needs somewhere to stage a package. Finding out it cannot write
/// there at 03:00, mid-build, is worse than finding out here.
fn workspace(context: &Context, report: &mut Report) {
    let dir = context.build_dir();
    let status = match std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join(".omni-doctor-probe"), b"probe"))
    {
        Ok(()) => {
            let _ = std::fs::remove_file(dir.join(".omni-doctor-probe"));
            "writable".to_string()
        }
        Err(e) => format!("NOT writable: {e}"),
    };
    report.section(
        "workspace",
        vec![
            ("build".into(), format!("{} — {status}", dir.display())),
            (
                "registry".into(),
                paths::registry_dir().display().to_string(),
            ),
        ],
    );
}

/// Does dpkg agree with the registry about what is installed?
///
/// The two can legitimately drift: `omni ask --no-install` records a
/// capability and leaves the package on disk, and `apt remove` takes a package
/// away without telling the registry. Neither is an error, and neither should
/// be silent — "the machine says it can do this, and the thing that does it is
/// not installed" is exactly the state a human needs told.
///
/// Reported, not counted as a test failure. dpkg is the source of truth for
/// what is on disk; this is the layer beneath the registry checking it, which
/// is the same rule as everywhere else: nothing audits itself.
fn packages(context: &Context, report: &mut Report) {
    let capabilities = context.registry.all();
    if capabilities.is_empty() {
        return;
    }

    let mut rows = Vec::new();
    for capability in capabilities {
        rows.push((
            capability.name.clone(),
            match installed_version(&capability.package) {
                Some(version) if version == capability.version => "installed".to_string(),
                Some(version) => format!(
                    "installed as {version}, but the record says {}",
                    capability.version
                ),
                None => format!(
                    "NOT installed — '{}' is not known to dpkg, so nothing will run",
                    capability.package
                ),
            },
        ));
    }
    report.section("packages", rows);
}

/// The installed version of a package, or `None` if dpkg does not have it.
///
/// A missing or unhappy dpkg also yields `None`, which reads as "not
/// installed". That is the safe direction: claiming a package is present when
/// it cannot be confirmed is the failure mode worth avoiding.
fn installed_version(package: &str) -> Option<String> {
    let output = std::process::Command::new("dpkg-query")
        .args(["-W", "-f=${db:Status-Status} ${Version}"])
        .arg(package)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (status, version) = text.trim().split_once(' ')?;
    (status == "installed").then(|| version.to_string())
}

/// Re-run every retained test. Returns how many failed.
fn capabilities(context: &Context, report: &mut Report) -> usize {
    let capabilities = context.registry.all();
    report.checked = capabilities.len();

    if capabilities.is_empty() {
        report.section(
            "capabilities",
            vec![("checked".into(), "nothing built yet".into())],
        );
        return 0;
    }

    let mut rows = Vec::new();
    let mut failures = 0;
    for capability in capabilities {
        let result = Scratch::new(&format!("doctor-{}", capability.name))
            .and_then(|scratch| prove(&capability.steps, scratch.path()));
        let status = match result {
            Ok(proof) if proof.passed => format!("passes — {}", proof.asserts),
            Ok(proof) => {
                failures += 1;
                format!("FAILS — {}", proof.detail)
            }
            Err(e) => {
                // Could not run the test at all. Counted as a failure: an
                // unverifiable capability is not a working one.
                failures += 1;
                format!("COULD NOT CHECK — {e}")
            }
        };
        rows.push((capability.name.clone(), status));
    }

    report.section("capabilities", rows);
    failures
}

#[derive(Default)]
struct Report {
    sections: Vec<(String, Vec<(String, String)>)>,
    checked: usize,
}

impl Report {
    fn section(&mut self, name: &str, rows: Vec<(String, String)>) {
        self.sections.push((name.to_string(), rows));
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (name, rows) in &self.sections {
            out.push_str(name);
            out.push('\n');
            let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
            for (label, value) in rows {
                out.push_str(&format!("    {label:<width$}  {value}\n"));
            }
            out.push('\n');
        }
        out
    }

    fn verdict(&self, failures: usize) -> String {
        if self.checked == 0 {
            return "Nothing to verify yet.".into();
        }
        if failures == 0 {
            format!(
                "{} checked, all passing.",
                render::plural(self.checked, "capability", "capabilities")
            )
        } else {
            format!(
                "{} checked, {failures} FAILING. Those capabilities no longer do what \
                 they claimed.",
                render::plural(self.checked, "capability", "capabilities")
            )
        }
    }

    fn as_json(&self) -> serde_json::Value {
        let sections: serde_json::Map<String, serde_json::Value> = self
            .sections
            .iter()
            .map(|(name, rows)| {
                let table: serde_json::Map<String, serde_json::Value> = rows
                    .iter()
                    .map(|(label, value)| (label.clone(), serde_json::Value::String(value.clone())))
                    .collect();
                (name.clone(), serde_json::Value::Object(table))
            })
            .collect();
        serde_json::Value::Object(sections)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_ledger_is_checked_against_the_kernels_count() {
        let (row, mismatch) = ledger_against_kernel(Ok(3), Some(3));
        assert!(!mismatch && row.contains("the same"), "{row}");
        let (row, mismatch) = ledger_against_kernel(Ok(5), Some(3));
        assert!(mismatch && row.contains("missing from the ledger"), "{row}");
        let (row, mismatch) = ledger_against_kernel(Ok(2), Some(3));
        assert!(mismatch && row.contains("did not report"), "{row}");
        let (row, mismatch) = ledger_against_kernel(Err("needs root".into()), Some(3));
        assert!(!mismatch && row.contains("not compared"), "{row}");
    }

    #[test]
    fn only_omniads_actions_since_boot_are_counted() {
        let ledger = omnia_audit::Ledger::open(
            &std::env::temp_dir().join(format!("omni-doctor-{}/changes.jsonl", std::process::id())),
        );
        let acting = |by: &str| omnia_audit::Event::Acting {
            by: by.into(),
            line: String::new(),
            action: "service.restart".into(),
            argument: Some("a.service".into()),
            command: vec!["systemctl".into()],
            undo: None,
        };
        let acted = || omnia_audit::Event::Acted {
            succeeded: true,
            detail: String::new(),
        };
        ledger.record("ch-a", acting("omniad")).unwrap();
        ledger.record("ch-a", acted()).unwrap();
        ledger.record("ch-b", acting("sam")).unwrap();
        ledger.record("ch-b", acted()).unwrap();
        ledger.record("ch-c", acting("omniad")).unwrap();
        ledger.record("ch-c", acted()).unwrap();
        // Still running: not counted until its outcome is.
        ledger.record("ch-d", acting("omniad")).unwrap();
        let entries = ledger.entries().unwrap();
        assert_eq!(actions_since(&entries, 0), 2);
        assert_eq!(actions_since(&entries, u64::MAX), 0);
        let _ = std::fs::remove_dir_all(ledger.path().parent().unwrap());
    }
    use super::*;

    #[test]
    fn the_queue_reads_as_a_sentence_and_each_agent_as_a_row() {
        let queue: serde_json::Value = serde_json::from_str(
            r#"{"running":{"who":"agent writer","resumable":true,"seconds":1.5},
                "waiting":{"people":1,"agents":{"writer":2,"other":1}},
                "resumed_after_a_person":4,
                "today":{"people_tokens":10,"agents":{
                    "writer":{"used":120,"tokens_per_day":1000},
                    "gone":{"used":5,"tokens_per_day":null}}}}"#,
        )
        .unwrap();
        let rows = queue_rows(&queue);
        assert_eq!(rows[0].0, "queue");
        assert_eq!(
            rows[0].1,
            "agent writer has the model; 1 people and 3 agent requests waiting; 4 resumed \
             after a person"
        );
        assert!(rows.contains(&("agent writer".into(), "120 of 1000 tokens today".into())));
        assert!(rows.contains(&(
            "agent gone".into(),
            "5 tokens today; no manifest now".into()
        )));
    }

    #[test]
    fn a_section_aligns_its_labels() {
        let mut report = Report::default();
        report.section(
            "model",
            vec![
                ("endpoint".into(), "http://127.0.0.1:9111".into()),
                ("kv cache".into(), "on".into()),
            ],
        );
        let text = report.render();
        let endpoint = text.find("http://").unwrap();
        let cache = text.find("on\n").unwrap();
        let column = |index: usize| index - text[..index].rfind('\n').unwrap();
        assert_eq!(
            column(endpoint),
            column(cache),
            "values must line up:\n{text}"
        );
    }

    #[test]
    fn the_daemon_is_reported_from_its_own_status_and_staleness_is_caught() {
        let missing = daemon_rows(None, 100);
        assert!(missing[0].1.starts_with("not running"));

        let status = r#"{"mode":"observe","reason":"the guard is not loaded","updated_at":95,
            "guard":{"state":"absent"},"executor_claimed":false,
            "kernel":{"events_dropped":0},"events_journaled":4}"#;
        let rows = daemon_rows(Some(status), 100);
        assert_eq!(rows[0].1, "observe — the guard is not loaded");
        assert_eq!(rows[1], ("guard".into(), "absent".into()));
        assert!(rows[2].1.starts_with("not claimed"));
        assert!(rows[3].1.starts_with("4 recorded"));

        let stale = daemon_rows(Some(status), 1000);
        assert!(stale[0].1.starts_with("STALE"), "{stale:?}");
    }

    #[test]
    fn a_package_dpkg_does_not_have_reads_as_not_installed() {
        // Including when dpkg itself is absent: an unconfirmable package must
        // never be reported as present.
        assert_eq!(installed_version("omnia-cap-no-such-thing-9c1f"), None);
    }

    #[test]
    fn the_verdict_distinguishes_nothing_to_check_from_everything_passing() {
        let mut report = Report::default();
        assert!(report.verdict(0).contains("Nothing to verify"));
        report.checked = 2;
        assert!(report.verdict(0).contains("all passing"));
        let failing = report.verdict(1);
        assert!(failing.contains("FAILING"), "{failing}");
        assert!(
            failing.contains("no longer do what they claimed"),
            "says what a failure means: {failing}"
        );
    }
}
