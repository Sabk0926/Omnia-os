//! The shared model server.
//!
//! One model, resident, for every program on the machine: `omni ask` plans
//! with it, `omni why` explains with it, and the doctor checks it. It is
//! llama.cpp's own server, run by this process, which decides what to run
//! before running it:
//!
//! * **which file**: the pinned model for `[model] tier`, checked against its
//!   SHA-256 (see `omnia_model::catalog`), or a file an admin named;
//! * **where**: loopback only, because the server has no authentication;
//! * **whether the machine can hold it**: memory against the file's size.
//!
//! and then tells systemd it is ready only once the model has loaded.
//!
//! ```text
//! omnia-modeld [serve]       run the server (what the unit does)
//! omnia-modeld fetch [tier]  download the pinned model and verify it
//! omnia-modeld check         say what serve would do, and change nothing
//! omnia-modeld decisions     run the decision model's server (its own unit)
//! omnia-modeld setup         first-boot setup: fetch the models this machine fits
//! omnia-modeld gpu [on|off]  the GPU: what there is, and whether the server may use it
//! ```
//!
//! `fetch decisions` and `check decisions` do the same for the decision
//! model, which `omnia-decisions.service` serves (see `decisions.rs`).
//!
//! # Exit codes
//!
//! `check` is the unit's `ExecCondition`, so its codes follow systemd's rule
//! for one: 0 starts the server, 1 to 254 skip the unit without failing it,
//! 255 fails it. Nothing fetched yet is a skip, not a failure, because that is
//! what every machine looks like before someone asks for a model. A broken
//! configuration is a failure, because someone has to fix it.

#![forbid(unsafe_op_in_unsafe_fn)]

mod cpu;
mod decisions;
mod fetch;
mod front;
mod gpu;
mod gpucmd;
mod gpusetup;
mod plan;
mod queue;
mod serve;
mod setup;
mod usage;
mod verify;

use omnia_core::config::{Config, Settings};
use omnia_model::Tier;
use plan::{Machine, Refusal};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
omnia-modeld — the shared model server.

USAGE
  omnia-modeld [serve]       run llama-server with this machine's model, on
                             loopback. This is what omnia-modeld.service runs
  omnia-modeld fetch [tier]  download the pinned model for a tier (default: the
                             configured one) and verify it. Needs root
  omnia-modeld check         say what serve would run, or why it would not.
                             --quiet prints only problems
  omnia-modeld queue         who has the model, who is waiting, and what each
                             agent has used today
  omnia-modeld decisions     run the decision model's server, on its own unix
                             socket. This is what omnia-decisions.service runs
  omnia-modeld fetch decisions
  omnia-modeld check decisions
                             the same as fetch and check, for the decision model
  omnia-modeld setup         fetch the models this machine has the memory for:
                             Laya, and Gemma E2B from 8 GB or E4B from 16 GB.
                             What omnia-firstboot.service runs. Needs root
  omnia-modeld gpu [status]  the GPU: its backend and device files, what the
                             server was given, and where the model runs
  omnia-modeld gpu on [FILE...]
                             give the server this machine's GPU, or only the
                             device files named, and restart it. Puts things
                             back if it does not come up. Needs root
  omnia-modeld gpu off       take the GPU back: the model runs on the CPU.
                             Needs root

TIERS
  orchestrator   Gemma 4 E2B, 3.3 GB. The default, and the floor
  desktop        Gemma 4 E4B, 5.2 GB
  large          Gemma 4 12B, 7.0 GB: for a GPU that holds it
  xlarge         Gemma 4 26B-A4B, 14.4 GB: 4B of it active per token
  decisions      Laya, 0.4 GB: not a tier, a classifier that picks among
                 answers and says how sure it is

Configured under [model] and [modeld] in /etc/omnia/config.toml.
";

/// sysexits' EX_CONFIG. The unit does not restart on it: a restart cannot
/// fix a configuration.
const EX_CONFIG: i32 = 78;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quiet = args.iter().any(|a| a == "--quiet" || a == "-q");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|w| *w != "--quiet" && *w != "-q")
        .collect();

    match words.as_slice() {
        ["-h" | "--help" | "help"] => {
            print!("{HELP}");
            return 0;
        }
        ["-V" | "--version" | "version"] => {
            println!("omnia-modeld {VERSION}");
            return 0;
        }
        _ => {}
    }

    // Machine configuration only. The service has no user, and a fetch run
    // through sudo is for the machine, not for whoever typed it.
    let config = match Config::load(false) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("omnia-modeld: {e}");
            return if words.first() == Some(&"check") {
                255
            } else {
                EX_CONFIG
            };
        }
    };
    omnia_core::log::init(&config.settings.general.log_level);
    let settings = &config.settings;

    match words.as_slice() {
        [] | ["serve"] => serve(settings),
        ["check"] => check(settings, quiet),
        ["check", "decisions"] => check_decisions(settings, quiet),
        ["decisions"] => serve_decisions(settings),
        ["setup"] => setup::run(settings),
        ["gpu", rest @ ..] => gpucmd::run(settings, rest),
        ["queue"] => queue(settings),
        ["fetch"] => fetch(settings, &settings.model.tier),
        ["fetch", "decisions"] => {
            let headroom = settings.modeld.memory_headroom_mb.saturating_mul(1 << 20);
            fetch::run(
                &fetch::Wanted::decisions(),
                &omnia_core::paths::models_dir(),
                headroom,
                false,
            )
        }
        ["fetch", tier] => fetch(settings, tier),
        _ => {
            eprintln!(
                "omnia-modeld: unknown arguments: {}\n\n{HELP}",
                args.join(" ")
            );
            2
        }
    }
}

fn serve(settings: &Settings) -> i32 {
    let plan = match plan::resolve(settings, &Machine::this_one()) {
        Ok(plan) => plan,
        Err(refusal) => {
            omnia_core::error!("modeld", "{refusal}");
            return EX_CONFIG;
        }
    };

    match plan.pinned {
        Some(pin) if !verify::stamped(&plan.model, pin) => {
            // Changed since it was last checked, or never checked here.
            omnia_core::info!(
                "modeld",
                "checking {} against its pin before serving it",
                pin.file
            );
            if let Err(why) = verify::check(&plan.model, pin, &mut |_| {}) {
                omnia_core::error!("modeld", "{why}. Fetch it again: sudo omnia-modeld fetch");
                return EX_CONFIG;
            }
            // Not writable from the sandbox; the next start hashes again.
            let _ = verify::stamp(&plan.model, pin);
        }
        Some(_) => {}
        None => omnia_core::warn!(
            "modeld",
            "serving {} from [modeld] model_file, which is not checked against any pin",
            plan.model.display()
        ),
    }

    serve::run(
        &plan,
        std::time::Duration::from_secs(settings.model.request_timeout_seconds.max(1)),
    )
}

fn check(settings: &Settings, quiet: bool) -> i32 {
    match plan::resolve(settings, &Machine::this_one()) {
        Ok(plan) => {
            if !quiet {
                let size = std::fs::metadata(&plan.model).map(|m| m.len()).unwrap_or(0);
                let provenance = match plan.pinned {
                    Some(pin) if verify::stamped(&plan.model, pin) => {
                        format!("pinned to {}@{}, verified", pin.repo, &pin.revision[..12])
                    }
                    Some(pin) => format!(
                        "pinned to {}@{}, checked again when the server starts",
                        pin.repo,
                        &pin.revision[..12]
                    ),
                    None => "named in [modeld] model_file, not pinned".into(),
                };
                println!("    tier        {}", plan.tier);
                println!(
                    "    model       {} ({})",
                    plan.model.display(),
                    plan::human_size(size)
                );
                println!("                {provenance}");
                println!(
                    "    listens on  {}:{} and {}",
                    plan.host,
                    plan.port,
                    plan.socket.display()
                );
                println!("    server on   {}", plan.upstream.display());
                println!("    runs on     {}", plan.compute.describe());
                println!("    command     {}", plan.command_line());
            }
            0
        }
        Err(refusal @ Refusal::NotFetched { .. }) => {
            if !quiet {
                println!("{refusal}");
            }
            1
        }
        Err(refusal) => {
            eprintln!("omnia-modeld: {refusal}");
            255
        }
    }
}

/// The running server's `GET /scheduler`, as the doctor reads it.
fn queue(settings: &Settings) -> i32 {
    let client = omnia_http::Client::new(
        settings.model.host.clone(),
        settings.model.port,
        std::time::Duration::from_secs(5),
    );
    match client.get("/scheduler") {
        Ok(response) => {
            match serde_json::from_str::<serde_json::Value>(&response.body) {
                Ok(value) => println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or(response.body)
                ),
                Err(_) => println!("{}", response.body),
            }
            0
        }
        Err(e) => {
            eprintln!("omnia-modeld: the server is not answering: {e}");
            3
        }
    }
}

fn fetch(settings: &Settings, tier: &str) -> i32 {
    let tier: Tier = match tier.parse() {
        Ok(tier) => tier,
        Err(e) => {
            eprintln!("omnia-modeld: {e}");
            return 2;
        }
    };
    let Some(wanted) = fetch::Wanted::tier(tier) else {
        eprintln!("omnia-modeld: the {tier} tier has no model to fetch");
        return 2;
    };
    let headroom = settings.modeld.memory_headroom_mb.saturating_mul(1 << 20);
    fetch::run(
        &wanted,
        &omnia_core::paths::models_dir(),
        headroom,
        plan::on_gpu(settings),
    )
}

fn serve_decisions(settings: &Settings) -> i32 {
    let plan = match decisions::resolve(settings, &Machine::this_one()) {
        Ok(plan) => plan,
        Err(refusal) => {
            omnia_core::error!("modeld", "{refusal}");
            return EX_CONFIG;
        }
    };
    match plan.pinned {
        Some(pin) if !verify::stamped(&plan.model, pin) => {
            omnia_core::info!(
                "modeld",
                "checking {} against its pin before serving it",
                pin.file
            );
            if let Err(why) = verify::check(&plan.model, pin, &mut |_| {}) {
                omnia_core::error!(
                    "modeld",
                    "{why}. Fetch it again: sudo omnia-modeld fetch decisions"
                );
                return EX_CONFIG;
            }
            let _ = verify::stamp(&plan.model, pin);
        }
        Some(_) => {}
        None => omnia_core::warn!(
            "modeld",
            "serving {} from [decisions] model_file, which is not checked against any pin",
            plan.model.display()
        ),
    }
    serve::run_decisions(&plan)
}

/// `check decisions`: the decision unit's ExecCondition, with check's codes.
fn check_decisions(settings: &Settings, quiet: bool) -> i32 {
    match decisions::resolve(settings, &Machine::this_one()) {
        Ok(plan) => {
            if !quiet {
                let size = std::fs::metadata(&plan.model).map(|m| m.len()).unwrap_or(0);
                let provenance = match plan.pinned {
                    Some(pin) if verify::stamped(&plan.model, pin) => {
                        format!("pinned to {}@{}, verified", pin.repo, &pin.revision[..12])
                    }
                    Some(pin) => format!(
                        "pinned to {}@{}, checked again when the server starts",
                        pin.repo,
                        &pin.revision[..12]
                    ),
                    None => "named in [decisions] model_file, not pinned".into(),
                };
                println!(
                    "    model       {} ({})",
                    plan.model.display(),
                    plan::human_size(size)
                );
                println!("                {provenance}");
                println!("    listens on  {}", plan.socket.display());
                println!("    command     {}", plan.command_line());
            }
            0
        }
        Err(refusal @ Refusal::NotFetched { .. }) => {
            if !quiet {
                println!("{refusal}");
            }
            1
        }
        Err(refusal) => {
            eprintln!("omnia-modeld: {refusal}");
            255
        }
    }
}
