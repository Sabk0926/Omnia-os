//! Running llama-server, and telling systemd the truth about it.
//!
//! llama-server listens as soon as it starts and loads the model afterwards,
//! answering 503 on /health until it is done. On a board that load takes tens
//! of seconds. If systemd were told "started" when the process started,
//! `omni` would be ordered after a server that cannot answer yet. So this
//! stays the service's main process, polls /health, and sends READY only once
//! the model is in memory.
//!
//! It also keeps watching. A server that stops answering /health for a minute
//! and a half is hung, not busy: it is stopped and this exits non-zero, and
//! systemd's restart policy brings both back.
//!
//! llama-server listens on a unix socket in a directory only this service can
//! enter. Callers reach the model through the front door (`front.rs`), which
//! is bound before the server starts, so a port already taken is reported at
//! once rather than after a minute of loading.

use std::os::unix::fs::PermissionsExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use omnia_http::{Client, HttpError};

use crate::decisions::DecisionPlan;
use crate::front::{self, Shared};
use crate::plan::Plan;
use crate::usage::Usage;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    // Only an atomic store: anything more is not safe in a signal handler.
    STOP.store(true, Ordering::SeqCst);
}

const TICK: Duration = Duration::from_millis(250);
const HEALTH_EVERY: Duration = Duration::from_secs(30);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);
/// Three missed checks, thirty seconds apart: hung, not busy.
const HEALTH_MISSES: u32 = 3;
/// How long the server gets to exit after SIGTERM before SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(20);

/// Run the plan until told to stop. Returns the exit code for the process.
/// `request_timeout` is how long one request may take the model for.
pub fn run(plan: &Plan, request_timeout: Duration) -> i32 {
    install_signal_handlers();

    // The server's own directory: this service's and nobody else's.
    if let Some(dir) = plan.upstream.parent() {
        let made = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)));
        if let Err(e) = made {
            omnia_core::error!("modeld", "cannot prepare {}: {e}", dir.display());
            return 1;
        }
    }
    let _ = std::fs::remove_file(&plan.upstream);

    let shared = Arc::new(Shared::new(
        Client::unix(&plan.upstream, request_timeout),
        Usage::from_environment(),
    ));
    if let Err(e) = front::start(shared, &plan.host, plan.port, &plan.socket) {
        omnia_core::error!("modeld", "cannot listen: {e}");
        return 1;
    }

    let status = format!(
        "serving {} as {} on {}:{} and {}",
        plan.model.file_name().unwrap_or_default().to_string_lossy(),
        plan.tier,
        plan.host,
        plan.port,
        plan.socket.display()
    );
    supervise(
        &plan.argv(),
        &plan.command_line(),
        &Client::unix(&plan.upstream, HEALTH_TIMEOUT),
        &status,
        &|| Ok(()),
    )
}

/// Run the decision model's server until told to stop.
///
/// llama-server makes its socket under the unit's umask, so only this
/// service could connect. Once the model has loaded it is opened to every
/// local user, as the language model's door is: before that, a caller would
/// only have been told to wait.
pub fn run_decisions(plan: &DecisionPlan) -> i32 {
    install_signal_handlers();
    let _ = std::fs::remove_file(&plan.socket);
    let status = format!(
        "serving {} as decisions on {}",
        plan.model.file_name().unwrap_or_default().to_string_lossy(),
        plan.socket.display()
    );
    let socket = plan.socket.clone();
    supervise(
        &plan.argv(),
        &plan.command_line(),
        &Client::unix(&plan.socket, HEALTH_TIMEOUT),
        &status,
        &move || std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)),
    )
}

fn install_signal_handlers() {
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_stop as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_stop as *const () as libc::sighandler_t,
        );
    }
}

/// Start llama-server, tell systemd it is ready once `/health` answers (after
/// `on_ready` has run), and keep watching it until told to stop or it hangs.
fn supervise(
    argv: &[String],
    command_line: &str,
    client: &Client,
    status: &str,
    on_ready: &dyn Fn() -> std::io::Result<()>,
) -> i32 {
    omnia_core::info!("modeld", "starting {command_line}");
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            omnia_core::error!("modeld", "could not start {}: {e}", argv[0]);
            return 1;
        }
    };

    let started = Instant::now();
    let mut ready = false;
    let mut last_check = Instant::now();
    let mut misses = 0u32;

    loop {
        if STOP.load(Ordering::SeqCst) {
            omnia_core::notify::send("STOPPING=1");
            return stop(&mut child);
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                omnia_core::error!("modeld", "llama-server exited: {status}");
                return status.code().filter(|code| *code != 0).unwrap_or(1);
            }
            Ok(None) => {}
            Err(e) => {
                omnia_core::error!("modeld", "cannot wait for llama-server: {e}");
                return stop(&mut child);
            }
        }

        if !ready {
            if healthy(client) {
                if let Err(e) = on_ready() {
                    omnia_core::error!("modeld", "the model loaded, but: {e}");
                    stop(&mut child);
                    return 1;
                }
                ready = true;
                last_check = Instant::now();
                omnia_core::info!(
                    "modeld",
                    "{status}; loaded in {:.1}s",
                    started.elapsed().as_secs_f32()
                );
                omnia_core::notify::send(&format!("READY=1\nSTATUS={status}"));
            }
        } else if last_check.elapsed() >= HEALTH_EVERY {
            last_check = Instant::now();
            if healthy(client) {
                misses = 0;
            } else {
                misses += 1;
                omnia_core::warn!(
                    "modeld",
                    "llama-server did not answer /health ({misses} of {HEALTH_MISSES})"
                );
                if misses >= HEALTH_MISSES {
                    omnia_core::error!("modeld", "llama-server is hung; stopping it");
                    stop(&mut child);
                    return 1;
                }
            }
        }

        std::thread::sleep(TICK);
    }
}

/// 200 from /health. A 503 means still loading; anything else, not yet.
fn healthy(client: &Client) -> bool {
    match client.get("/health") {
        Ok(_) => true,
        Err(HttpError::Status { .. } | HttpError::Connect { .. }) => false,
        Err(_) => false,
    }
}

/// SIGTERM, a grace period, then SIGKILL.
fn stop(child: &mut Child) -> i32 {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        let _ = child.kill();
        return 0;
    };
    // SAFETY: the pid is our own child, which has not been reaped yet.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return 0;
        }
        std::thread::sleep(TICK);
    }
    omnia_core::warn!("modeld", "llama-server ignored SIGTERM; killing it");
    let _ = child.kill();
    let _ = child.wait();
    0
}
