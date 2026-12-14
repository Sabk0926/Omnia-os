//! `omnia-modeld setup`: first-boot setup, or the same later by hand.
//!
//! omnia-install asks whether to download Omnia's models on the installed
//! system's first boot, and leaves `/var/lib/omnia/firstboot/wanted` if the
//! answer is yes. `omnia-firstboot.service` runs this then, in the
//! background, once the network is up:
//!
//! 1. Laya, the decision engine (0.4 GB), on every machine.
//! 2. The GPU, where there is one that can compute (`gpusetup.rs`): its
//!    driver, llama.cpp's Vulkan backend, and the server's access to it. With
//!    NVIDIA's driver this stops at "restart the machine", and goes on from
//!    here on the next boot.
//! 3. Gemma, the language model. With a GPU, sized to the GPU
//!    (`gpusetup::tier_for`): the 26B from 16 GB, the 12B from 8. Without
//!    one, to the machine's memory: E2B (the orchestrator tier, 3.3 GB) from
//!    7 GiB, E4B (the desktop tier, 5.2 GB) from 15 GiB, and none below 7,
//!    where it would not fit beside the rest. 7 and 15 rather than 8 and 16
//!    because a machine sold as 8 GB reports about 7.7 GiB once the firmware
//!    and the kernel have taken their share. The larger tiers are never chosen
//!    by memory alone: on a CPU they are too slow to wait for.
//!
//! What it is doing is one line in `firstboot/state`, which `omni start` and
//! the welcome panel show. A download that fails exits 75 (EX_TEMPFAIL), and
//! the unit tries again ten minutes later; `firstboot/done` ends it.

use std::path::Path;

use omnia_core::config::Settings;
use omnia_model::Tier;

use crate::fetch::{self, Wanted};
use crate::gpusetup::{self, Outcome};
use crate::plan::{human_size, total_memory};
use crate::verify;

const GIB: u64 = 1 << 30;

/// sysexits' EX_TEMPFAIL: try again later. The unit restarts on it.
pub const TRY_AGAIN: i32 = 75;

/// Which Gemma a machine with this much memory gets. `None`: none.
pub fn tier_for(memory: Option<u64>) -> Option<Tier> {
    match memory {
        Some(m) if m >= 15 * GIB => Some(Tier::Desktop),
        Some(m) if m >= 7 * GIB => Some(Tier::Orchestrator),
        Some(_) => None,
        // Unreadable: the orchestrator, and fetch's own memory check decides.
        None => Some(Tier::Orchestrator),
    }
}

/// The configuration drop-in that moves a machine off the default tier.
pub const TIER_DROP_IN: &str = "40-firstboot-tier.toml";

pub fn run(settings: &Settings) -> i32 {
    let dir = omnia_core::paths::firstboot_dir();
    let models = omnia_core::paths::models_dir();
    let headroom = settings.modeld.memory_headroom_mb.saturating_mul(1 << 20);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("omnia-modeld: cannot create {}: {e}", dir.display());
        return 1;
    }
    // Run by hand, this is someone asking, as the installer's yes is.
    let _ = std::fs::write(dir.join("wanted"), "models\n");

    let laya = Wanted::decisions();
    say(&dir, "downloading Laya, the decision engine (0.4 GB)");
    if !fetched(&laya, &models, headroom, false) {
        say(
            &dir,
            "Laya did not download yet; trying again in 10 minutes",
        );
        return TRY_AGAIN;
    }

    let memory = total_memory();
    let tier = match gpusetup::run(settings, &|what| say(&dir, what)) {
        Outcome::NoGpu => tier_for(memory),
        Outcome::Ready(tier) => tier,
        Outcome::RestartFirst => {
            say(
                &dir,
                "NVIDIA's driver is installed: restart the machine to use the GPU, and \
                 setup finishes after the restart",
            );
            println!("Restart the machine; first-boot setup goes on after the restart.");
            // Not done: the unit runs again on the next boot, and does the rest.
            return 0;
        }
        Outcome::TryLater(why) => {
            say(&dir, &format!("{why}; trying again in 10 minutes"));
            return TRY_AGAIN;
        }
    };
    match tier {
        None => {
            println!(
                "This machine has {} of memory; Gemma needs a machine with 8 GB. Laya is here, \
                 and Omnia answers from what the machine shows.",
                memory
                    .map(human_size)
                    .unwrap_or_else(|| "too little".into())
            );
        }
        Some(tier) => {
            if tier != Tier::Orchestrator && settings.model.tier != tier.as_str() {
                if let Err(e) = choose_tier(&omnia_core::paths::config_drop_in_dir(), tier) {
                    eprintln!("omnia-modeld: could not choose the {tier} tier: {e}");
                    return 1;
                }
                println!(
                    "This machine runs the {tier} tier, {}.",
                    omnia_model::pinned(tier).map_or("", |p| p.file)
                );
            }
            let Some(gemma) = Wanted::tier(tier) else {
                return 1;
            };
            say(
                &dir,
                &format!(
                    "downloading Gemma, the language model ({})",
                    gemma.pin.size_gb()
                ),
            );
            if !fetched(&gemma, &models, headroom, crate::plan::on_gpu(settings)) {
                say(
                    &dir,
                    "Gemma did not download yet; trying again in 10 minutes",
                );
                return TRY_AGAIN;
            }
        }
    }

    say(&dir, "done");
    let _ = std::fs::write(dir.join("done"), "");
    println!("First-boot setup is done. omni start shows what is ready.");
    0
}

/// Download one model. Here at the end, verified, is what counts: a service
/// that did not restart is reported by fetch and `omni start`, and is not a
/// reason to download again.
fn fetched(wanted: &Wanted, models: &Path, headroom: u64, on_gpu: bool) -> bool {
    let code = fetch::run(wanted, models, headroom, on_gpu);
    code == 0 || verify::stamped(&models.join(wanted.pin.file), wanted.pin)
}

fn choose_tier(drop_ins: &Path, tier: Tier) -> std::io::Result<()> {
    std::fs::create_dir_all(drop_ins)?;
    std::fs::write(
        drop_ins.join(TIER_DROP_IN),
        format!(
            "# Written by omnia-modeld setup on the first boot: this machine has the memory,\n\
             # or the GPU, for the {tier} tier. Remove this file to go back to the\n\
             # orchestrator.\n\
             [model]\ntier = \"{tier}\"\n"
        ),
    )
}

/// What setup is doing: in the journal, and in `firstboot/state` for
/// `omni start`.
fn say(dir: &Path, what: &str) {
    println!("first-boot setup: {what}");
    let _ = std::fs::write(dir.join("state"), format!("{what}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemma_is_sized_to_the_machine() {
        // An "8 GB" machine reports about 7.7 GiB.
        assert_eq!(tier_for(Some(7_700 * (1 << 20))), Some(Tier::Orchestrator));
        assert_eq!(
            tier_for(Some(6 * GIB)),
            None,
            "too small for Gemma beside the rest"
        );
        assert_eq!(
            tier_for(Some(15_600 * (1 << 20))),
            Some(Tier::Desktop),
            "a 16 GB machine"
        );
        assert_eq!(tier_for(Some(31 * GIB)), Some(Tier::Desktop));
        assert_eq!(tier_for(None), Some(Tier::Orchestrator));
    }

    #[test]
    fn the_desktop_tier_is_a_drop_in_the_configuration_reads() {
        let dir = std::env::temp_dir().join(format!("omnia-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        choose_tier(&dir, Tier::Desktop).unwrap();
        let text = std::fs::read_to_string(dir.join(TIER_DROP_IN)).unwrap();
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(value["model"]["tier"].as_str(), Some("desktop"));
        choose_tier(&dir, Tier::XLarge).unwrap();
        let text = std::fs::read_to_string(dir.join(TIER_DROP_IN)).unwrap();
        let value: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(value["model"]["tier"].as_str(), Some("xlarge"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
