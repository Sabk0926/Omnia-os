//! The read-only commands: the inbox, what this machine can do, and the parts
//! a plan may be built from.
//!
//! A system that installs software on its own has to be able to answer "what
//! is on my machine and why" without the user going digging. These commands
//! are that answer.

use omnia_core::{Error, Result};
use omnia_registry::Capability;

use crate::context::Context;
use crate::render;

/// `omni` with no arguments.
///
/// The inbox is one queue: what needs you, what the daemon did on its own,
/// and what the forge built. The first two come from the change ledger, which
/// only root reads; anyone else is shown the copy omniad keeps in its status
/// file, so the inbox does not depend on who asks.
pub fn inbox(context: &Context, json: bool) -> Result<i32> {
    let now = omnia_registry::now_epoch_seconds();
    let mut capabilities = context.registry.all();
    capabilities.sort_by_key(|capability| std::cmp::Reverse(capability.installed_at));
    let from_ledger = daemon_inbox(now);
    let empty = Vec::new();
    let did = from_ledger["did"].as_array().unwrap_or(&empty);
    let needs_you = from_ledger["needs_you"].as_array().unwrap_or(&empty);

    if json {
        let entries: Vec<_> = capabilities
            .iter()
            .map(|capability| {
                serde_json::json!({
                    "kind": "built",
                    "name": capability.name,
                    "version": capability.version,
                    "intent": capability.intent,
                    "at": capability.installed_at,
                    "test_passed": capability.test.passed,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({ "entries": entries, "did": did, "needs_you": needs_you })
        );
        return Ok(0);
    }

    if capabilities.is_empty() && did.is_empty() && needs_you.is_empty() {
        println!("Nothing yet. Ask for something: omni ask \"back up my photos nightly\"");
        return Ok(0);
    }

    let happened = capabilities.len() + did.len();
    let waiting = if needs_you.is_empty() {
        "nothing needs you".to_string()
    } else {
        format!(
            "{} {} you",
            needs_you.len(),
            if needs_you.len() == 1 {
                "needs"
            } else {
                "need"
            }
        )
    };
    println!(
        "{} · {waiting}\n",
        render::plural(happened, "thing happened", "things happened")
    );
    for item in needs_you {
        print!("{}", needs_you_line(item));
    }
    for item in did {
        println!("{}", did_line(item, now));
    }
    for capability in &capabilities {
        // A capability whose retained test is recorded as failing is the one
        // line in this list that matters, so it is marked here rather than
        // waiting for someone to run doctor.
        let marker = if capability.test.passed {
            "built"
        } else {
            "FAILING"
        };
        println!(
            "  {marker:<10}{} {} — {}   {}",
            capability.name,
            capability.version,
            capability.intent,
            render::relative(capability.installed_at, now)
        );
    }
    println!("\nomni actions  ·  omni capabilities  ·  omni doctor");
    Ok(0)
}

/// What needs you and what omniad did: from the ledger when this account can
/// read it, else from omniad's status file, else nothing.
fn daemon_inbox(now: u64) -> serde_json::Value {
    let week_ago = now.saturating_sub(7 * 24 * 3600);
    if let Ok(records) = crate::changes::ledger().actions() {
        return omnia_audit::inbox(&records, crate::actions::DAEMON, week_ago, 10);
    }
    std::fs::read_to_string(omnia_core::paths::daemon_status())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map(|status| status["inbox"].clone())
        .unwrap_or(serde_json::Value::Null)
}

fn text(item: &serde_json::Value, key: &str) -> String {
    item[key].as_str().unwrap_or("").to_string()
}

/// One thing waiting, and the commands that settle it.
fn needs_you_line(item: &serde_json::Value) -> String {
    let id = text(item, "id");
    let argument = text(item, "argument");
    let mut out = format!("  {:<10}{}\n", "needs you", text(item, "because"));
    let verb = match text(item, "action").as_str() {
        "service.restart" => format!("to restart {argument}"),
        "packages.clean" => "to clear apt's downloaded packages".to_string(),
        "logs.trim" => "to shrink the system journal to 100 MB".to_string(),
        other => format!("to run {other} {argument}").trim_end().to_string(),
    };
    out.push_str(&format!(
        "  {:<10}sudo omni approve {id} {verb}  ·  sudo omni reject {id}\n",
        ""
    ));
    if text(item, "action").starts_with("service.") && !argument.is_empty() {
        out.push_str(&format!(
            "  {:<10}why it failed: journalctl -u {argument} -n 50\n",
            ""
        ));
    }
    out
}

/// One thing omniad did, how it went, and why it did it.
fn did_line(item: &serde_json::Value, now: u64) -> String {
    let argument = text(item, "argument");
    let what = match text(item, "action").as_str() {
        "service.restart" => format!("restarting {argument}"),
        "packages.clean" => "clearing apt's downloaded packages".to_string(),
        "logs.trim" => "shrinking the system journal".to_string(),
        other => format!("{other} {argument}").trim().to_string(),
    };
    let (marker, outcome) = match text(item, "state").as_str() {
        "acted" => (
            "did",
            match text(item, "action").as_str() {
                "service.restart" => format!("restarted {argument}"),
                "packages.clean" => "cleared apt's downloaded packages".to_string(),
                "logs.trim" => "shrank the system journal to 100 MB".to_string(),
                _ => what.clone(),
            },
        ),
        "failed" => (
            "tried",
            format!("{what}; it did not hold: {}", text(item, "detail")),
        ),
        "reverted" => ("did", format!("{what}, since taken back")),
        _ => ("started", format!("{what}; how it ended was not recorded")),
    };
    let when = item["at"]
        .as_u64()
        .map(|at| render::relative(at, now))
        .unwrap_or_default();
    format!("  {marker:<10}{outcome} ({})   {when}", text(item, "line"))
}

/// `omni capabilities` — what this machine has taught itself.
pub fn capabilities(context: &Context, json: bool) -> Result<i32> {
    let capabilities = context.registry.all();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&capabilities)
                .map_err(|e| Error::config(format!("cannot render capabilities: {e}")))?
        );
        return Ok(0);
    }

    if capabilities.is_empty() {
        println!("This machine has not built anything yet.");
        return Ok(0);
    }

    println!(
        "{}\n",
        render::plural(capabilities.len(), "capability", "capabilities")
    );
    for capability in capabilities {
        print!("{}", render::capability_detail(capability));
        println!();
    }
    Ok(0)
}

/// `omni show <name>` — one capability, including what it actually runs.
pub fn show(name: &str, context: &Context, json: bool) -> Result<i32> {
    let Some(capability) = context.registry.get(name) else {
        return Err(not_found(name, &context.registry.all()));
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(capability)
                .map_err(|e| Error::config(format!("cannot render {name}: {e}")))?
        );
        return Ok(0);
    }

    print!("{}", render::capability_detail(capability));
    println!("\n  what it runs");
    print!("{}", render::capability_steps(capability));
    println!("\n  to remove it:  sudo apt remove {}", capability.package);
    Ok(0)
}

/// `omni parts` — the vetted library a plan may draw from.
///
/// Worth showing because of what the parts library *is*: permissions are
/// derived from these manifests, never declared by the model, so this list is
/// the actual bound on what any generated capability can touch.
pub fn parts(context: &Context, json: bool) -> Result<i32> {
    let names = context.catalog.names();

    if json {
        let entries: Vec<_> = names
            .iter()
            .filter_map(|name| context.catalog.get(name).ok())
            .map(|part| {
                serde_json::json!({
                    "name": part.name,
                    "version": part.version,
                    "summary": part.summary,
                    "requires": part.requires,
                    "missing": context.catalog.missing_binaries(part),
                    "params": part.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::json!({ "parts": entries }));
        return Ok(0);
    }

    println!(
        "{} ({} from disk, the rest built in)\n",
        render::plural(names.len(), "part", "parts"),
        context.installed_parts
    );

    for name in &names {
        let Ok(part) = context.catalog.get(name) else {
            continue;
        };
        println!("  {} {} — {}", part.name, part.version, part.summary);
        for param in &part.params {
            let requirement = if param.required {
                "required"
            } else {
                "optional"
            };
            println!("    {} ({requirement}) — {}", param.name, param.doc);
        }
        let missing = context.catalog.missing_binaries(part);
        if !missing.is_empty() {
            println!(
                "    unusable here: needs {} which is not installed",
                missing.join(", ")
            );
        }
        println!("    reach: {}", render::reach(&part.permissions));
        println!();
    }
    Ok(0)
}

/// Not found, with the near miss named if there is one. A capability name is
/// something the machine chose, so getting it slightly wrong is normal.
fn not_found(name: &str, known: &[&Capability]) -> Error {
    let suggestion = known
        .iter()
        .find(|capability| capability.name.contains(name) || name.contains(&capability.name));
    match suggestion {
        Some(capability) => Error::config_detail(
            format!("no capability called '{name}'"),
            format!("did you mean '{}'?", capability.name),
        ),
        None => Error::config_detail(
            format!("no capability called '{name}'"),
            "omni capabilities lists what this machine has".to_string(),
        ),
    }
}

#[cfg(test)]
mod inbox_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_suggestion_says_why_and_how_to_settle_it() {
        let item = json!({
            "id": "ch-1", "state": "suggested", "at": 1, "by": "omniad",
            "action": "service.restart", "argument": "pg.service", "line": "",
            "because": "pg.service failed. On a server Omnia writes the fix down and you decide ([daemon] act).",
            "detail": ""
        });
        let shown = needs_you_line(&item);
        assert!(
            shown.starts_with("  needs you pg.service failed. On a server"),
            "{shown}"
        );
        assert!(
            shown.contains("sudo omni approve ch-1 to restart pg.service"),
            "{shown}"
        );
        assert!(shown.contains("sudo omni reject ch-1"));
        assert!(shown.contains("journalctl -u pg.service"));
    }

    #[test]
    fn what_the_daemon_did_reads_as_done_or_tried() {
        let restarted = json!({
            "id": "ch-2", "state": "acted", "at": 100, "by": "omniad",
            "action": "service.restart", "argument": "web.service",
            "line": "web.service failed", "because": null, "detail": ""
        });
        assert_eq!(
            did_line(&restarted, 100),
            format!(
                "  did       restarted web.service (web.service failed)   {}",
                render::relative(100, 100)
            )
        );
        let failed = json!({
            "id": "ch-3", "state": "failed", "at": 100, "by": "omniad",
            "action": "service.restart", "argument": "db.service",
            "line": "db.service failed", "because": null,
            "detail": "db.service failed again (exit-code)"
        });
        let cleaned = json!({
            "id": "ch-4", "state": "acted", "at": 100, "by": "omniad",
            "action": "packages.clean", "argument": null,
            "line": "/ was 93% full", "because": null, "detail": ""
        });
        assert!(did_line(&cleaned, 100)
            .starts_with("  did       cleared apt's downloaded packages (/ was 93% full)"));
        let shown = did_line(&failed, 100);
        assert!(
            shown.starts_with(
                "  tried     restarting db.service; it did not hold: db.service failed again"
            ),
            "{shown}"
        );
    }
}
