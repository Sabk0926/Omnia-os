//! The human side of agent changes: see them, approve them, reject them, undo
//! them.
//!
//! An agent proposes through `omni mcp`; it never decides. Everything that
//! moves a change on the machine is here, and approving needs a person at a
//! terminal, because the separation between whoever asks for a change and
//! whoever allows it is the property an auditor is checking for.

use std::fmt::Write as _;

use omnia_audit::{Change, Event, Ledger, LedgerError, State};
use omnia_core::{paths, Error, Result};
use omnia_forge::{Checked, Forge, Planner, Provenance, SubmittedPlan};
use omnia_parts::{Composition, Permissions};

use crate::args::Install;
use crate::ask::{self, Installed};
use crate::context::{self, effective_uid, Context};
use crate::render;

pub fn ledger() -> Ledger {
    Ledger::open(&paths::changes_ledger())
}

pub fn ledger_error(error: LedgerError) -> Error {
    match error {
        LedgerError::Io { context, source } => Error::io(context, source),
        other => Error::config(other.to_string()),
    }
}

/// `omni changes` — every change an agent proposed, newest first.
pub fn list(json: bool) -> Result<i32> {
    let ledger = ledger();
    let changes = ledger.changes().map_err(ledger_error)?;

    if json {
        let entries: Vec<_> = changes.iter().map(summary_json).collect();
        println!("{}", serde_json::json!({ "changes": entries }));
        return Ok(0);
    }

    if changes.is_empty() {
        println!("No agent has proposed a change on this machine.");
        return Ok(0);
    }

    let now = omnia_registry::now_epoch_seconds();
    let waiting = changes
        .iter()
        .filter(|c| c.state == State::Proposed)
        .count();
    println!(
        "{} · {} waiting for you · ledger intact\n",
        render::plural(changes.len(), "change", "changes"),
        waiting
    );
    for change in &changes {
        println!(
            "  {:<10}{}  {} — {}   {}",
            change.state.as_str(),
            change.id,
            change.agent.name,
            change.intent,
            render::relative(change.proposed_at, now)
        );
    }
    if waiting > 0 {
        println!("\nomni changes <id>  ·  sudo omni approve <id>  ·  sudo omni reject <id>");
    }
    Ok(0)
}

/// `omni changes <id>` — one change in full, with its history.
pub fn show(id: &str, json: bool) -> Result<i32> {
    let change = ledger().change(id).map_err(ledger_error)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&change)
                .map_err(|e| Error::config(format!("cannot render {id}: {e}")))?
        );
        return Ok(0);
    }
    print!("{}", detail(&change));
    println!("\n  history");
    for entry in &change.history {
        println!(
            "    {}  {}",
            omnia_registry::format_utc(entry.at),
            describe_event(&entry.event)
        );
    }
    match change.state {
        State::Proposed => println!("\n  sudo omni approve {id}  ·  sudo omni reject {id}"),
        State::Applied => println!("\n  to undo it:  sudo omni undo {id}"),
        _ => {}
    }
    Ok(0)
}

/// `omni approve <id>` — a person says yes, and the change is applied.
///
/// The plan is checked and proven again first rather than trusting the
/// proposal: time has passed, the machine may have changed, and what gets
/// installed should be what was tested just now, not what was tested when
/// the agent asked.
pub fn approve(id: &str, context: &mut Context, json: bool) -> Result<i32> {
    // Something the daemon wrote down for a person to run.
    if let Ok(record) = ledger().action(id) {
        return crate::actions::run_suggestion(&record, json);
    }
    require_root("approving a change")?;
    let ledger = ledger();
    let change = ledger.change(id).map_err(ledger_error)?;
    if change.state != State::Proposed {
        return Err(Error::config(format!(
            "change {id} is {}; only a proposed change can be approved",
            change.state
        )));
    }

    if !context::interactive() {
        return Err(Error::config_detail(
            "approving a change needs a person at a terminal",
            format!(
                "omni approve reads its confirmation from the terminal, so an agent or a \
                 script cannot approve on someone's behalf. Run it yourself: sudo omni approve {id}"
            ),
        ));
    }

    print!("{}", detail(&change));
    println!();
    let answer = prompt(&format!("Type {id} to approve it, anything else to stop: "))?;
    if answer.trim() != id {
        println!("Not approved. Nothing changed.");
        return Ok(3);
    }

    let approver = context::requester().name;
    apply(&change, &approver, context, json)
}

/// Check, record the approval, then build and install.
fn apply(change: &Change, approver: &str, context: &mut Context, json: bool) -> Result<i32> {
    let ledger = ledger();
    let id = change.id.as_str();

    if crate::drivers::is_driver_plan(&change.plan) {
        return crate::drivers::apply(change, approver, context, json);
    }

    // The change runs as whoever it was proposed for, not whoever approved it.
    let (run_as, home) = account(&change.requester)?;
    let composition: Composition = serde_json::from_value(change.plan.clone())
        .map_err(|e| Error::config(format!("change {id} has an unreadable plan: {e}")))?;
    let planner = SubmittedPlan {
        composition: composition.clone(),
        author: agent_label(change),
    };

    let workdir = context.build_dir();
    std::fs::create_dir_all(&workdir)
        .map_err(|e| Error::io(format!("cannot create {}", workdir.display()), e))?;
    let forge_config = context.config.settings.forge.clone();
    let catalog = &context.catalog;
    let mut forge = Forge {
        catalog,
        registry: &mut context.registry,
        planner: &planner,
        config: &forge_config,
        home,
        run_as,
        workdir,
    };

    let proposal = match forge
        .check(&composition, id)
        .map_err(|e| Error::config(e.to_string()))?
    {
        Checked::Proven(proposal) => proposal,
        Checked::AlreadyHave(existing) => {
            return Err(Error::config_detail(
                format!(
                    "this machine already has '{}', which does exactly this",
                    existing.name
                ),
                format!("nothing to approve. To close it: sudo omni reject {id}"),
            ));
        }
        Checked::Rejected { reason, .. } => {
            return Err(Error::config_detail(
                format!("change {id} no longer passes: {reason}"),
                format!("nothing was changed. To close it: sudo omni reject {id}"),
            ));
        }
    };

    ledger
        .record(
            id,
            Event::Approved {
                approver: approver.to_string(),
                via: "terminal".into(),
            },
        )
        .map_err(ledger_error)?;

    let provenance = Provenance {
        intent: change.intent.clone(),
        tier: "agent".into(),
        model: planner.describe(),
        attempts: 1,
    };
    let (capability, deb) = match forge.declare(&change.intent, proposal, provenance) {
        Ok(built) => built,
        Err(e) => {
            fail(&ledger, id, "package", &e.to_string());
            return Err(Error::config(e.to_string()));
        }
    };

    match ask::install(&deb, Install::Always) {
        Ok(Installed::Yes) => {}
        Ok(Installed::Skipped(reason)) => {
            fail(&ledger, id, "install", &reason);
            return Err(Error::config(reason));
        }
        Err(e) => {
            fail(&ledger, id, "install", &e.to_string());
            // A package that did not install must not be listed as something
            // this machine can do.
            let _ = context.registry.remove(&capability.name);
            return Err(e);
        }
    }

    ledger
        .record(
            id,
            Event::Applied {
                package: capability.package.clone(),
                version: capability.version.clone(),
            },
        )
        .map_err(ledger_error)?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "change": id,
                "state": "applied",
                "package": capability.package,
                "capability": capability,
            })
        );
    } else {
        println!(
            "\napproved and applied: {} {}",
            capability.package, capability.version
        );
        println!("to undo it:  sudo omni undo {id}");
    }
    Ok(0)
}

/// `omni reject <id> [reason]`.
pub fn reject(id: &str, reason: &str, json: bool) -> Result<i32> {
    require_root("rejecting a change")?;
    let by = context::requester().name;
    let reason = if reason.trim().is_empty() {
        "no reason given".to_string()
    } else {
        reason.trim().to_string()
    };
    ledger()
        .record(
            id,
            Event::Rejected {
                by,
                reason: reason.clone(),
            },
        )
        .map_err(ledger_error)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "change": id, "state": "rejected" })
        );
    } else {
        println!("rejected {id}: {reason}. Nothing on this machine changed.");
    }
    Ok(0)
}

/// `omni undo <id>` — take an applied change back off the machine.
pub fn undo(id: &str, context: &mut Context, json: bool) -> Result<i32> {
    // An action is taken back by the command it was recorded with.
    if let Ok(record) = ledger().action(id) {
        return crate::actions::revert(&record, json);
    }
    require_root("undoing a change")?;
    let ledger = ledger();
    let change = ledger.change(id).map_err(ledger_error)?;
    let Some(package) = change
        .package
        .clone()
        .filter(|_| change.state == State::Applied)
    else {
        return Err(Error::config(format!(
            "change {id} is {}; only an applied change can be undone",
            change.state
        )));
    };

    let output = std::process::Command::new("dpkg")
        .args(["--remove", &package])
        .output()
        .map_err(|e| Error::io("cannot run dpkg", e))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::config(format!(
            "dpkg could not remove {package}: {}",
            if detail.is_empty() {
                "no diagnostic"
            } else {
                &detail
            }
        )));
    }
    if let Some(name) = package.strip_prefix("omnia-cap-") {
        context
            .registry
            .remove(name)
            .map_err(|e| Error::config(e.to_string()))?;
    }

    let by = context::requester().name;
    ledger
        .record(
            id,
            Event::Removed {
                by,
                package: package.clone(),
            },
        )
        .map_err(ledger_error)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "change": id, "state": "removed", "package": package })
        );
    } else {
        println!("undone: {package} is no longer installed.");
    }
    Ok(0)
}

/// Who a change runs as, and that account's home.
fn account(requester: &str) -> Result<(Option<String>, Option<String>)> {
    if requester == "root" {
        return Ok((None, Some("/root".into())));
    }
    let found = context::user(requester).ok_or_else(|| {
        Error::config(format!(
            "the change was proposed for '{requester}', and there is no such account now"
        ))
    })?;
    Ok((Some(found.name), found.home))
}

fn agent_label(change: &Change) -> String {
    if change.agent.version.is_empty() {
        change.agent.name.clone()
    } else {
        format!("{} {}", change.agent.name, change.agent.version)
    }
}

pub(crate) fn fail(ledger: &Ledger, id: &str, stage: &str, reason: &str) {
    if let Err(e) = ledger.record(
        id,
        Event::Failed {
            stage: stage.into(),
            reason: reason.into(),
        },
    ) {
        omnia_core::warn!("changes", "could not record that {id} failed: {e}");
    }
}

fn require_root(what: &str) -> Result<()> {
    if effective_uid() == 0 {
        Ok(())
    } else {
        Err(Error::config_detail(
            format!("{what} needs root"),
            "it writes the change ledger and may install a package. Run it with sudo.".to_string(),
        ))
    }
}

fn prompt(question: &str) -> Result<String> {
    use std::io::Write as _;
    print!("{question}");
    std::io::stdout()
        .flush()
        .map_err(|e| Error::io("cannot write to the terminal", e))?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error::io("cannot read from the terminal", e))?;
    Ok(line)
}

/// The block a person reads before saying yes.
pub fn detail(change: &Change) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "  {}  {}", change.id, change.state);
    render::field(&mut out, "asked for", &change.intent);
    render::field(&mut out, "asked by", &agent_label(change));
    render::field(&mut out, "runs as", &change.requester);
    render::field(
        &mut out,
        "proposed",
        &omnia_registry::format_utc(change.proposed_at),
    );
    let reach = match &change.reach {
        serde_json::Value::String(text) => text.clone(),
        other => serde_json::from_value::<Permissions>(other.clone())
            .map(|permissions| render::reach(&permissions))
            .unwrap_or_else(|_| other.to_string()),
    };
    render::field(&mut out, "reaches", &reach);
    let outcome = if change.proof.passed {
        "passed"
    } else if crate::drivers::is_driver_plan(&change.plan) {
        // A driver is tested on its device, which happens when it is applied.
        match change.state {
            State::Applied | State::Removed => "passed on the device",
            State::Failed => "did not pass on the device",
            _ => "runs on the device when approved",
        }
    } else {
        "FAILED"
    };
    render::field(
        &mut out,
        "proves",
        &format!("{} — {outcome}", change.proof.asserts),
    );
    render::field(&mut out, "plan", &plan_summary(&change.plan));
    if let Some(package) = &change.package {
        render::field(&mut out, "package", package);
    }
    out
}

/// `snapshot(source=~/Pictures, destination=/var/backups/pictures) → schedule(at=02:00)`
pub fn plan_summary(plan: &serde_json::Value) -> String {
    if crate::drivers::is_driver_plan(plan) {
        return crate::drivers::summary(plan);
    }
    let Ok(composition) = serde_json::from_value::<Composition>(plan.clone()) else {
        return plan.to_string();
    };
    composition
        .steps
        .iter()
        .map(|step| {
            let args: Vec<String> = step.args.iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("{}({})", step.part, args.join(", "))
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

pub fn describe_event(event: &Event) -> String {
    match event {
        Event::Proposed { agent, .. } => format!("proposed by {}", agent.name),
        Event::Approved { approver, via } => format!("approved by {approver} ({via})"),
        Event::Rejected { by, reason } => format!("rejected by {by}: {reason}"),
        Event::Applied { package, version } => format!("applied as {package} {version}"),
        Event::Failed { stage, reason } => format!("failed at {stage}: {reason}"),
        Event::Removed { by, package } => format!("{package} removed by {by}"),
        Event::Acting { by, command, .. } => {
            format!("{by} said yes, and `{}` started", command.join(" "))
        }
        Event::Acted { succeeded, detail } => {
            if *succeeded {
                "it worked".to_string()
            } else {
                format!("it failed: {detail}")
            }
        }
        Event::Suggested { by, because, .. } => format!("{by} suggested it: {because}"),
        Event::Reverted {
            by,
            command,
            succeeded,
            ..
        } => format!(
            "{} took it back with `{}`{}",
            by,
            command.join(" "),
            if *succeeded { "" } else { ", which failed" }
        ),
        Event::Unknown => {
            "something a newer version of Omnia recorded (sudo omni update to read it)".into()
        }
    }
}

pub fn summary_json(change: &Change) -> serde_json::Value {
    serde_json::json!({
        "id": change.id,
        "state": change.state,
        "agent": change.agent,
        "requester": change.requester,
        "intent": change.intent,
        "proposed_at": change.proposed_at,
        "package": change.package,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_reads_as_parts_and_arguments() {
        let plan = serde_json::json!({"steps":[
            {"part":"snapshot","args":{"source":"~/Pictures","destination":"/var/backups/p"}},
            {"part":"schedule","args":{"at":"02:00"}}
        ]});
        assert_eq!(
            plan_summary(&plan),
            "snapshot(destination=/var/backups/p, source=~/Pictures) → schedule(at=02:00)"
        );
    }
}
