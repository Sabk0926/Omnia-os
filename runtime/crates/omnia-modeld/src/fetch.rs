//! Downloading a pinned model, and refusing anything that is not it.
//!
//! Weights are not in the image. Gemma 4 E2B alone is 3.3 GB, three times
//! the rest of the ISO, over GitHub's 2 GB limit for a release file, and on a
//! live session it would sit in memory whether or not anyone used it. So the
//! model arrives when someone asks for it: `sudo omnia-modeld fetch`.
//!
//! The download goes to `<file>.part`, resumes if interrupted, and becomes the
//! real file only after its size and SHA-256 match the pin. A short `.part`
//! is never deleted: it is what was downloaded so far, and it is resumed, up
//! to [`ATTEMPTS`] times in one run and again in the next. Only a file of the
//! full size whose SHA-256 does not match (or one larger than the pin) is
//! deleted, not kept "in case".

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use omnia_model::{PinnedModel, Tier};

use crate::plan::human_size;
use crate::verify;

/// What is being fetched, and the service that serves it.
pub struct Wanted {
    pub pin: &'static PinnedModel,
    /// For messages: "the orchestrator model", "the decision model".
    pub what: String,
    pub service: &'static str,
    /// Said once the service is serving it.
    pub serving: &'static str,
}

impl Wanted {
    pub fn tier(tier: Tier) -> Option<Wanted> {
        Some(Wanted {
            pin: omnia_model::pinned(tier)?,
            what: format!("the {tier} model"),
            service: "omnia-modeld.service",
            serving: "omnia-modeld is serving it on this machine. `omni why` now asks it first.",
        })
    }

    pub fn decisions() -> Wanted {
        Wanted {
            pin: &omnia_model::DECISIONS,
            what: "the decision model".into(),
            service: "omnia-decisions.service",
            serving: "omnia-decisions is serving it on this machine. Score it against the \
                      router with: omni eval router --decider decisions",
        }
    }
}

/// Download, check and install a pinned model. Returns the process exit code.
/// `on_gpu`: the language model will run on a GPU, so memory need not hold
/// the weights (see `plan::needs_memory`).
pub fn run(wanted: &Wanted, models_dir: &Path, headroom: u64, on_gpu: bool) -> i32 {
    let pin = wanted.pin;
    let what = &wanted.what;
    let target = models_dir.join(pin.file);
    let part = models_dir.join(format!("{}.part", pin.file));

    if target.is_file() {
        if verify::stamped(&target, pin) {
            println!("{} is already here and verified.", pin.file);
            return restart_service(wanted);
        }
        println!(
            "{} is already here; checking it against its pin...",
            pin.file
        );
        match verify::check(&target, pin, &mut progress("verifying", pin.size)) {
            Ok(()) => {
                finish_progress();
                let _ = verify::stamp(&target, pin);
                println!("It matches.");
                return restart_service(wanted);
            }
            Err(why) => {
                finish_progress();
                println!("{why}\nDownloading it again.");
                let _ = std::fs::remove_file(&target);
            }
        }
    }

    if let Some(memory) = crate::plan::total_memory() {
        let needed = crate::plan::needs_memory(pin.size, headroom, on_gpu);
        if memory < needed {
            eprintln!(
                "omnia-modeld: this machine has {} of memory; {what} needs {} \
                 including headroom. Not downloading something it could not run.",
                human_size(memory),
                human_size(needed)
            );
            return 1;
        }
    }

    if let Err(e) = std::fs::create_dir_all(models_dir) {
        eprintln!("omnia-modeld: cannot create {}: {e}", models_dir.display());
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            eprintln!("Fetching writes to a system directory: run it with sudo.");
        }
        return 1;
    }

    let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if let Some(free) = free_space(models_dir) {
        let needed = pin.size.saturating_sub(have) + (64 << 20);
        if free < needed {
            eprintln!(
                "omnia-modeld: {} has {} free; the download needs {}",
                models_dir.display(),
                human_size(free),
                human_size(needed)
            );
            return 1;
        }
    }

    if live_session() {
        println!(
            "This is a live session: the model is stored in memory, and is gone when the \
             machine restarts."
        );
    }
    println!(
        "Fetching {what}: {} ({}, {})\n  from {} at commit {}",
        pin.file,
        pin.size_gb(),
        pin.licence,
        pin.repo,
        &pin.revision[..12]
    );
    if have > 0 {
        println!("  resuming at {}", human_size(have));
    }

    if let Err(why) = download(pin, &part) {
        eprintln!("omnia-modeld: {why}");
        eprintln!("Run the same command again to resume.");
        return 1;
    }

    println!("Checking it against its pin...");
    if let Err(why) = verify::check(&part, pin, &mut progress("verifying", pin.size)) {
        finish_progress();
        let _ = std::fs::remove_file(&part);
        eprintln!("omnia-modeld: {why}\nThe download was deleted.");
        return 1;
    }
    finish_progress();

    if let Err(e) = std::fs::rename(&part, &target) {
        eprintln!("omnia-modeld: cannot move it into place: {e}");
        return 1;
    }
    // Readable by the sandboxed service's dynamic user.
    let _ = set_mode(&target, 0o644);
    if let Err(e) = verify::stamp(&target, pin) {
        omnia_core::warn!("modeld", "could not record the verification: {e}");
    }
    println!("{} is verified and in place.", pin.file);
    restart_service(wanted)
}

/// How many times one run resumes a download that stopped.
pub const ATTEMPTS: u32 = 8;

fn download(pin: &PinnedModel, part: &Path) -> Result<(), String> {
    download_with(pin, part, ATTEMPTS, &mut |p| curl(pin, p), &|d| {
        std::thread::sleep(d)
    })
}

/// Download until `part` is the pin's size, resuming from what is there each
/// time. A transfer can stop early without an error: a server that closes a
/// long connection cleanly, or answers a resumed range with 416, which curl
/// takes for "already complete". So what counts is the file's size, not how
/// curl exited. Between attempts it waits a little longer each time.
pub fn download_with(
    pin: &PinnedModel,
    part: &Path,
    attempts: u32,
    fetch: &mut dyn FnMut(&Path) -> Result<(), String>,
    wait: &dyn Fn(Duration),
) -> Result<(), String> {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut why = String::new();
    for attempt in 1..=attempts {
        let have = size(part);
        if have == pin.size {
            return Ok(());
        }
        if have > pin.size {
            // Not this file, whatever it is: start again.
            let _ = std::fs::remove_file(part);
        }
        if attempt > 1 {
            eprintln!(
                "omnia-modeld: {why}; resuming at {} (attempt {attempt} of {attempts})",
                human_size(size(part))
            );
            wait(Duration::from_secs(5 * u64::from(attempt - 1).min(6)));
        }
        why = match fetch(part) {
            Ok(()) if size(part) == pin.size => return Ok(()),
            Ok(()) => format!(
                "the server stopped sending at {} of {}",
                human_size(size(part)),
                human_size(pin.size)
            ),
            Err(e) => e,
        };
    }
    Err(format!(
        "{why}; {} of {} is kept, and the next try resumes from there",
        human_size(size(part)),
        human_size(pin.size)
    ))
}

/// One transfer, resuming from the end of `part`. curl's own retries are left
/// off: a retry in the middle of a transfer is what `download_with` does, from
/// the file's real size. A connection that stalls under 1 KB/s for a minute is
/// given up, so it can be resumed rather than waited on.
fn curl(pin: &PinnedModel, part: &Path) -> Result<(), String> {
    let status = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--connect-timeout",
            "30",
            "--speed-limit",
            "1024",
            "--speed-time",
            "60",
            "--continue-at",
            "-",
            "--progress-bar",
            "--output",
        ])
        .arg(part)
        .arg(pin.url())
        .status()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the download stopped ({status})"))
    }
}

/// Start the server on the model just fetched, where systemd runs things.
fn restart_service(wanted: &Wanted) -> i32 {
    if !Path::new("/run/systemd/system").is_dir() {
        println!("Start the server with: systemctl start {}", wanted.service);
        return 0;
    }
    let restarted = Command::new("systemctl")
        .args(["restart", wanted.service])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if restarted {
        println!("{}", wanted.serving);
        0
    } else {
        eprintln!(
            "The model is in place, but the service did not start. See: journalctl -u {}",
            wanted.service
        );
        1
    }
}

fn live_session() -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .map(|cmdline| cmdline.split_whitespace().any(|w| w == "boot=casper"))
        .unwrap_or(false)
}

// statvfs's block counts are u64 on 64-bit targets and u32 on some 32-bit
// ones; the conversion is a no-op only where clippy happens to be looking.
#[allow(clippy::useless_conversion)]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: a zeroed statvfs is a valid out-parameter, and the path is a
    // NUL-terminated string that outlives the call.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        Some(u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
    }
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// A one-line percentage on a terminal; nothing otherwise.
fn progress(label: &'static str, total: u64) -> impl FnMut(u64) {
    let terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let mut shown = u64::MAX;
    move |done| {
        if !terminal || total == 0 {
            return;
        }
        let percent = done.saturating_mul(100) / total;
        if percent != shown {
            shown = percent;
            print!("\r  {label} {percent:>3}%");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }
}

fn finish_progress() {
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Write;

    fn pin(size: u64) -> &'static PinnedModel {
        Box::leak(Box::new(PinnedModel {
            size,
            ..omnia_model::DECISIONS
        }))
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("omnia-fetch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("model.gguf.part")
    }

    fn append(part: &Path, n: usize) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part)
            .unwrap();
        f.write_all(&vec![7u8; n]).unwrap();
    }

    #[test]
    fn a_transfer_that_stops_early_without_an_error_is_resumed_not_finished() {
        let part = scratch("short-ok");
        let calls = Cell::new(0);
        // Every transfer "succeeds" after 40 bytes, as curl does on a clean
        // close or a 416: three of them make the 100.
        let mut fetch = |p: &Path| {
            calls.set(calls.get() + 1);
            append(
                p,
                40.min(100 - std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) as usize),
            );
            Ok(())
        };
        download_with(pin(100), &part, 8, &mut fetch, &|_| {}).unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 100);
    }

    #[test]
    fn a_short_download_that_runs_out_of_attempts_is_kept() {
        let part = scratch("kept");
        append(&part, 10);
        let mut fetch = |p: &Path| {
            append(p, 5);
            Err("the download stopped (exit status: 18)".to_string())
        };
        let err = download_with(pin(100), &part, 3, &mut fetch, &|_| {}).unwrap_err();
        assert!(err.contains("is kept"), "{err}");
        assert_eq!(
            std::fs::metadata(&part).unwrap().len(),
            25,
            "nothing was thrown away"
        );
    }

    #[test]
    fn a_complete_part_is_not_downloaded_again() {
        let part = scratch("complete");
        append(&part, 100);
        let mut fetch = |_: &Path| -> Result<(), String> { panic!("no transfer was needed") };
        download_with(pin(100), &part, 3, &mut fetch, &|_| {}).unwrap();
    }

    #[test]
    fn a_part_larger_than_the_pin_is_started_again() {
        let part = scratch("larger");
        append(&part, 150);
        let mut fetch = |p: &Path| {
            append(p, 100);
            Ok(())
        };
        download_with(pin(100), &part, 3, &mut fetch, &|_| {}).unwrap();
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 100);
    }

    #[test]
    fn it_waits_longer_between_attempts() {
        let part = scratch("waits");
        let waits = std::cell::RefCell::new(Vec::new());
        let mut fetch = |_: &Path| Err("down".to_string());
        let _ = download_with(pin(100), &part, 4, &mut fetch, &|d| {
            waits.borrow_mut().push(d.as_secs())
        });
        assert_eq!(*waits.borrow(), [5, 10, 15]);
    }
}
