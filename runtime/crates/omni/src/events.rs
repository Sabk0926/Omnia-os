//! `omni events`: what the daemon has seen, newest first.
//!
//! Read straight from the journal `omniad` writes, so it works whether or
//! not the daemon is running, and needs nothing from it.

use std::fmt::Write as _;
use std::path::Path;

use omnia_core::{paths, Result};
use serde_json::Value;

use crate::render;

/// How many are shown without --json.
const SHOWN: usize = 20;

pub fn run(json: bool) -> Result<i32> {
    let journal = paths::events_journal();
    let events = read(&journal);
    if json {
        println!("{}", serde_json::json!({ "events": events }));
        return Ok(0);
    }
    if events.is_empty() {
        println!(
            "Nothing recorded yet. omniad writes to {} as it sees things.",
            journal.display()
        );
        return Ok(0);
    }
    print!(
        "{}",
        render_list(&events, omnia_registry::now_epoch_seconds(), SHOWN)
    );
    Ok(0)
}

/// Every event in the journal and the one before it, newest first. Lines
/// that do not parse are skipped: a torn last line after a power cut must
/// not hide everything before it.
pub fn read(journal: &Path) -> Vec<Value> {
    let mut older = journal.as_os_str().to_owned();
    older.push(".1");
    let mut events: Vec<Value> = [Path::new(&older), journal]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect::<Vec<_>>()
        })
        .collect();
    events.reverse();
    events
}

fn render_list(events: &[Value], now: u64, limit: usize) -> String {
    let mut out = String::new();
    for event in events.iter().take(limit) {
        let at = event["at"].as_u64().unwrap_or(0);
        let _ = writeln!(
            out,
            "  {:<9} {:<14} {:<6} {}",
            render::relative(at, now),
            event["type"].as_str().unwrap_or("?"),
            event["severity"].as_str().unwrap_or("?"),
            describe(event),
        );
    }
    if events.len() > limit {
        let _ = writeln!(
            out,
            "\n  {} older; omni events --json lists them all",
            events.len() - limit
        );
    }
    out
}

/// The event's own words, with its numbers made readable.
fn describe(event: &Value) -> String {
    let payload = event["payload"].as_str().unwrap_or("");
    let arg0 = event["arg0"].as_u64().unwrap_or(0);
    let arg1 = event["arg1"].as_u64().unwrap_or(0);
    match event["type"].as_str().unwrap_or("") {
        "disk_pressure" if arg1 > 0 => format!(
            "{payload} is {:.0}% full ({} free)",
            100.0 - (arg0 as f64 / arg1 as f64 * 100.0),
            bytes(arg0)
        ),
        "thermal" => format!(
            "{payload} at {:.0} °C (trips at {:.0} °C)",
            arg0 as f64 / 1000.0,
            arg1 as f64 / 1000.0
        ),
        "mem_pressure" => format!("{payload} ({:.0}% of the last 10 s)", arg0 as f64 / 100.0),
        "unit_fail" => format!("{payload} failed"),
        _ => payload.to_string(),
    }
}

fn bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1e9 {
        format!("{:.1} GB", n / 1e9)
    } else {
        format!("{:.0} MB", n / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_journal_and_the_one_before_it_are_read_newest_first() {
        let dir = std::env::temp_dir().join(format!("omni-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let journal = dir.join("events.jsonl");
        std::fs::write(
            dir.join("events.jsonl.1"),
            "{\"at\":1,\"type\":\"unit_fail\",\"payload\":\"old.service\"}\n",
        )
        .unwrap();
        std::fs::write(
            &journal,
            "{\"at\":2,\"type\":\"unit_fail\",\"payload\":\"new.service\"}\n{torn",
        )
        .unwrap();
        let events = read(&journal);
        assert_eq!(events.len(), 2, "the torn line is skipped, not fatal");
        assert_eq!(events[0]["payload"], "new.service");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbers_read_as_a_person_would_say_them() {
        let disk = serde_json::json!({"type":"disk_pressure","payload":"/",
            "arg0":29_888_512u64,"arg1":465_395_712u64});
        assert_eq!(describe(&disk), "/ is 94% full (30 MB free)");
        let heat =
            serde_json::json!({"type":"thermal","payload":"cpu","arg0":96_000,"arg1":100_000});
        assert_eq!(describe(&heat), "cpu at 96 °C (trips at 100 °C)");
        let listing = render_list(&[disk.clone(), disk], 10, 1);
        assert!(listing.contains("1 older"));
    }
}
