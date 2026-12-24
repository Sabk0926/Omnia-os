//! The Omnia command line.
//!
//! # What this is, and what it is not
//!
//! The premise of the system is that you never need to know a command. `omni`
//! is a command, so the honest version is narrower: you never need to know the
//! four hundred commands Linux otherwise demands — `tar`, `systemctl`,
//! `iptables`, `lvm`, `dd` — or their flags. You say what you want.
//!
//! `omni` is the escape hatch, the inspection tool, and the thing scripts call.
//! The front door is the shell handler and the desktop overlay, which arrive
//! with the autonomous daemon. Everything they will do goes through here.
//!
//! # Exit codes are interface
//!
//! The shell integration branches on them, so they come from
//! `omnia_core::error::Error::exit_code` and are fixed. In particular a caller
//! must be able to tell "the model backend is down" (5) from "nothing survived
//! validation" (8), because the first is worth waiting on and the second is
//! not.

#![forbid(unsafe_op_in_unsafe_fn)]

mod actions;
mod agents;
mod args;
mod ask;
mod bench;
mod changes;
mod chat;
mod context;
mod decide;
mod devices;
mod doctor;
mod drivers;
mod eval;
mod events;
mod list;
mod mcp;
mod render;
mod router;
mod start;
mod update;
mod why;
mod wifi;

use args::{Command, Invocation};
use context::Context;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let invocation = match args::parse(std::env::args().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            eprintln!("omni: {message}");
            return 2;
        }
    };

    // Before anything else, so a parse-level request for help works on a
    // machine whose configuration is broken.
    match invocation.command {
        Command::Help => {
            print!("{}", args::HELP);
            return 0;
        }
        Command::Version => {
            println!("omni {VERSION}");
            return 0;
        }
        _ => {}
    }

    if invocation.verbose {
        std::env::set_var("OMNIA_GENERAL_LOG_LEVEL", "debug");
    }

    // Before the context, which asks dpkg about every capability: `why` is
    // typed straight after something went wrong, and should answer at once.
    // Questions too: the person is waiting, and none of these need it.
    let early = match invocation.command {
        Command::Why(ref why) => Some(why::run(why, invocation.json)),
        Command::Chat { ref question } => Some(chat::run(question, invocation.json)),
        Command::Decide(ref decide) => Some(decide::run(decide, invocation.json)),
        Command::Start { brief } => Some(start::run(brief)),
        Command::Wifi(ref wifi) => Some(wifi::run(wifi, invocation.json)),
        Command::Intent { ref words } => Some(router::run(words)),
        Command::Act {
            ref id,
            ref arg,
            yes,
            ref from,
            daemon,
        } => Some(actions::act(
            id,
            arg.as_deref(),
            yes,
            from.as_deref(),
            daemon,
            invocation.json,
        )),
        Command::Actions => Some(actions::list(invocation.json)),
        Command::EvalRouter { ref decider } => {
            Some(router::eval::run(invocation.json, decider.as_deref()))
        }
        Command::Events => Some(events::run(invocation.json)),
        Command::SecureBoot { setup } => Some(secure_boot(setup)),
        _ => None,
    };
    if let Some(result) = early {
        return match result {
            Ok(code) => code,
            Err(error) => {
                eprintln!("omni: {error}");
                error.exit_code()
            }
        };
    }

    match dispatch(invocation) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("omni: {error}");
            error.exit_code()
        }
    }
}

fn dispatch(invocation: Invocation) -> omnia_core::Result<i32> {
    let mut context = Context::load()?;
    let json = invocation.json;

    match invocation.command {
        Command::Inbox => list::inbox(&context, json),
        Command::Agent(ref command) => agents::run(command, &context, json),
        Command::Capabilities => list::capabilities(&context, json),
        Command::Show { ref name } => list::show(name, &context, json),
        Command::Parts => list::parts(&context, json),
        Command::Devices => devices::survey(&context, json),
        Command::Fix { ref name, dry_run } => devices::fix(name, &context, json, dry_run),
        Command::Doctor {
            benchmark: true, ..
        } => bench::run(&context, json),
        Command::Doctor { offline, .. } => doctor::run(&context, offline, json),
        Command::Eval { planner } => eval::run(planner, &context, json),
        Command::Ask(ref ask) => ask::run(ask, &mut context, json),
        Command::Mcp => mcp::run(context),
        Command::Changes { id: None } => changes::list(json),
        Command::Changes { id: Some(ref id) } => changes::show(id, json),
        Command::Approve { ref id } => changes::approve(id, &mut context, json),
        Command::Reject { ref id, ref reason } => changes::reject(id, reason, json),
        Command::Undo { ref id } => changes::undo(id, &mut context, json),
        Command::Update {
            check,
            yes,
            ref restore,
        } => update::run(check, yes, restore.as_deref(), json),
        // Handled in `run`, before the context is loaded.
        Command::Help
        | Command::Version
        | Command::Why(_)
        | Command::Chat { .. }
        | Command::Decide(_)
        | Command::Start { .. }
        | Command::Wifi(_)
        | Command::Intent { .. }
        | Command::Act { .. }
        | Command::Actions
        | Command::EvalRouter { .. }
        | Command::Events
        | Command::SecureBoot { .. } => {
            unreachable!("handled before dispatch")
        }
    }
}

/// `omni secure-boot`: the work is the boot loaders', mokutil's and DKMS's, so
/// it is a shell script shipped beside the module, which the installer runs
/// too; this only finds it and passes the terminal through.
fn secure_boot(setup: bool) -> omnia_core::Result<i32> {
    let script = std::path::Path::new("/usr/lib/omnia/omnia-secure-boot");
    if !script.exists() {
        return Err(omnia_core::Error::config_detail(
            "omnia-secure-boot is not installed",
            "it comes with Omnia's module: sudo apt install omnia-kmod-dkms",
        ));
    }
    let status = std::process::Command::new(script)
        .arg(if setup { "setup" } else { "status" })
        .status()
        .map_err(|e| omnia_core::Error::io("running omnia-secure-boot", e))?;
    Ok(status.code().unwrap_or(1))
}
