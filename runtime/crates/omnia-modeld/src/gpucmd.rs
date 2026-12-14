//! `omnia-modeld gpu`: what the model server may use, and the admin's say.
//!
//! ```text
//! omnia-modeld gpu [status]      what there is, what was given, where it runs
//! omnia-modeld gpu on [FILE...]  give the server this machine's GPU (or only
//!                                the device files named) and restart it
//! omnia-modeld gpu off           take it back and restart the server
//! ```
//!
//! `on` and `off` change the server's sandbox, so they need root. `on` puts
//! back what was there before if the server does not come back up with the
//! GPU, so a driver that breaks the server cannot leave the machine without
//! its model.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use omnia_core::config::Settings;
use omnia_http::Client;

use crate::gpu::{self, View};

const UNIT: &str = "omnia-modeld.service";
/// sysexits' EX_NOPERM.
const EX_NOPERM: i32 = 77;

pub fn run(settings: &Settings, words: &[&str]) -> i32 {
    match words {
        [] | ["status"] => status(settings),
        ["on", files @ ..] => on(settings, files),
        ["off"] => off(settings),
        _ => {
            eprintln!("omnia-modeld: gpu takes status, on [FILE...] or off");
            2
        }
    }
}

fn status(settings: &Settings) -> i32 {
    let view = View::this_one();
    let server = PathBuf::from(&settings.modeld.server);
    let backend = gpu::backend(&server);
    println!(
        "    setting     {} ([modeld] gpu)",
        settings.modeld.gpu.trim()
    );
    if backend.is_file() {
        println!("    backend     Vulkan, {}", backend.display());
        let devices = vulkan_devices(&server);
        match devices.as_slice() {
            [] => println!("    vulkan      no GPU: is its Vulkan driver installed?"),
            [first, rest @ ..] => {
                println!("    vulkan      {first}");
                for device in rest {
                    println!("                {device}");
                }
            }
        }
    } else {
        println!("    backend     not installed: sudo apt install omnia-llama-vulkan");
    }
    let pci = crate::gpusetup::gpus(Path::new("/sys"));
    if pci.is_empty() {
        println!(
            "    gpus        none that setup would use (NVIDIA's, or AMD's with memory of its own)"
        );
    }
    for g in &pci {
        println!(
            "    gpus        {:?} at {}, driven by {}",
            g.vendor,
            g.slot,
            g.driver.as_deref().unwrap_or("nothing yet")
        );
    }
    let found = gpu::nodes(&view.dev);
    println!(
        "    devices     {}",
        if found.is_empty() {
            "no GPU device files (/dev/dri/renderD*, /dev/nvidia*)".to_string()
        } else {
            gpu::join(&found)
        }
    );
    match gpu::granted(&view.drop_in) {
        Some(given) => println!(
            "    given       {} ({})",
            gpu::join(&given),
            view.drop_in.display()
        ),
        None => println!("    given       nothing: sudo omnia-modeld gpu on"),
    }
    println!(
        "    running     {}",
        running(settings).unwrap_or_else(|| "the server is not running".into())
    );
    0
}

/// `llama-server --list-devices`, the lines that name one.
pub(crate) fn vulkan_devices(server: &Path) -> Vec<String> {
    let Ok(output) = Command::new(server)
        .arg("--list-devices")
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&output.stderr).lines())
        .map(str::trim)
        .filter(|line| line.starts_with("Vulkan") && line.contains(':'))
        .map(String::from)
        .collect()
}

/// The running server's own account of where the model is.
fn running(settings: &Settings) -> Option<String> {
    let client = Client::unix(settings.model.socket.trim(), Duration::from_secs(5));
    let response = client.get("/scheduler").ok()?;
    let value: serde_json::Value = serde_json::from_str(&response.body).ok()?;
    value["compute"]["sentence"].as_str().map(String::from)
}

fn root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) fn on(settings: &Settings, files: &[&str]) -> i32 {
    if !root() {
        eprintln!("omnia-modeld: gpu on changes the model server's sandbox; run it with sudo");
        return EX_NOPERM;
    }
    let view = View::this_one();
    let server = PathBuf::from(&settings.modeld.server);
    if !gpu::backend(&server).is_file() {
        eprintln!(
            "omnia-modeld: llama.cpp's Vulkan backend is not installed, so the server could \
             not use a GPU. Install it first: sudo apt install omnia-llama-vulkan"
        );
        return 1;
    }
    let found = gpu::nodes(&view.dev);
    let nodes: Vec<PathBuf> = if files.is_empty() {
        found.clone()
    } else {
        let mut chosen = Vec::new();
        for file in files {
            let path = PathBuf::from(file);
            if !found.contains(&path) {
                eprintln!(
                    "omnia-modeld: {file} is not a GPU device file here. These are: {}",
                    if found.is_empty() {
                        "none".to_string()
                    } else {
                        gpu::join(&found)
                    }
                );
                return 1;
            }
            chosen.push(path);
        }
        chosen
    };
    if nodes.is_empty() {
        eprintln!(
            "omnia-modeld: this machine has no GPU device files (/dev/dri/renderD*, \
             /dev/nvidia*). Is the GPU's driver loaded?"
        );
        return 1;
    }

    let drop_in = Path::new(gpu::DROP_IN);
    let before = std::fs::read_to_string(drop_in).ok();
    let text = gpu::drop_in(&nodes, &groups(&nodes));
    if let Err(e) = write(drop_in, &text) {
        eprintln!("omnia-modeld: cannot write {}: {e}", drop_in.display());
        return 1;
    }
    println!(
        "gave the model server {}, in {}",
        gpu::join(&nodes),
        drop_in.display()
    );
    if !systemctl(&["daemon-reload"]) {
        return undo(
            drop_in,
            before.as_deref(),
            "systemd did not take the new drop-in",
        );
    }
    if !systemctl(&["--quiet", "is-active", UNIT]) {
        println!("the server is not running; it uses the GPU from its next start");
        return 0;
    }
    println!("restarting the server, which loads the model again");
    if !systemctl(&["restart", UNIT]) {
        return undo(
            drop_in,
            before.as_deref(),
            "the server did not come back up with the GPU",
        );
    }
    println!(
        "the server runs {}",
        running(settings).unwrap_or_else(|| "again".into())
    );
    0
}

/// Put back what was there before `on`, and start the server as it was.
fn undo(drop_in: &Path, before: Option<&str>, why: &str) -> i32 {
    eprintln!("omnia-modeld: {why}; putting the sandbox back as it was");
    let restored = match before {
        Some(text) => write(drop_in, text),
        None => std::fs::remove_file(drop_in),
    };
    if let Err(e) = restored {
        eprintln!("omnia-modeld: cannot put {} back: {e}", drop_in.display());
    }
    systemctl(&["daemon-reload"]);
    systemctl(&["try-restart", UNIT]);
    eprintln!("omnia-modeld: what the server said: journalctl -u {UNIT} -n 50");
    1
}

fn off(_settings: &Settings) -> i32 {
    if !root() {
        eprintln!("omnia-modeld: gpu off changes the model server's sandbox; run it with sudo");
        return EX_NOPERM;
    }
    let drop_in = Path::new(gpu::DROP_IN);
    match std::fs::remove_file(drop_in) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("the model server has not been given a GPU");
            return 0;
        }
        Err(e) => {
            eprintln!("omnia-modeld: cannot remove {}: {e}", drop_in.display());
            return 1;
        }
    }
    let _ = std::fs::remove_dir(drop_in.parent().unwrap_or(drop_in));
    systemctl(&["daemon-reload"]);
    if systemctl(&["--quiet", "is-active", UNIT]) {
        println!("took the GPU back; restarting the server on the CPU");
        if !systemctl(&["restart", UNIT]) {
            eprintln!("omnia-modeld: the server did not come back: journalctl -u {UNIT} -n 50");
            return 1;
        }
    } else {
        println!("took the GPU back");
    }
    0
}

/// The groups that may open these files, other than root's: on Ubuntu,
/// "render" for /dev/dri/renderD*. NVIDIA's files are open to all.
fn groups(nodes: &[PathBuf]) -> Vec<String> {
    let mut groups = Vec::new();
    for node in nodes {
        let Ok(meta) = std::fs::metadata(node) else {
            continue;
        };
        if meta.mode() & 0o006 == 0o006 || meta.gid() == 0 {
            continue;
        }
        if let Some(name) = group_name(meta.gid()) {
            if !groups.contains(&name) {
                groups.push(name);
            }
        }
    }
    groups
}

fn group_name(gid: u32) -> Option<String> {
    // SAFETY: a struct of integers and pointers, for which zero is valid.
    let mut group: libc::group = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut result: *mut libc::group = std::ptr::null_mut();
    // SAFETY: every pointer is to memory this frame owns, sized as given.
    let rc = unsafe { libc::getgrgid_r(gid, &mut group, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: on success gr_name points at a NUL-terminated string in buf.
    let name = unsafe { std::ffi::CStr::from_ptr(group.gr_name) };
    Some(name.to_string_lossy().into_owned())
}

/// Write the file whole or not at all.
fn write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("conf.partial");
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, path)
}

fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}
