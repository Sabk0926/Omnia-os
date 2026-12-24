//! The systemd readiness protocol, without libsystemd.
//!
//! The protocol is one datagram of `KEY=value` lines to the socket named in
//! `$NOTIFY_SOCKET`. A name starting with `@` is in the abstract namespace.
//! Outside systemd the variable is unset and this does nothing.
//!
//! Shared by both daemons: `omnia-modeld` says READY once the model has
//! loaded, `omniad` once it has looked at the kernel, and pets the watchdog.

use std::os::unix::net::UnixDatagram;
use std::sync::OnceLock;

static KEPT: OnceLock<Option<String>> = OnceLock::new();

/// Take `$NOTIFY_SOCKET` out of the environment, keeping it for [`send`]. A
/// daemon that runs commands calls this first, before it starts any thread:
/// a child that inherits the variable can speak for the daemon, and systemd
/// logs every message from a process that is not the main one.
pub fn keep_to_self() {
    let target = std::env::var_os("NOTIFY_SOCKET").map(|t| t.to_string_lossy().into_owned());
    std::env::remove_var("NOTIFY_SOCKET");
    let _ = KEPT.set(target);
}

pub fn send(message: &str) {
    let target = match KEPT.get() {
        Some(kept) => kept.clone(),
        None => std::env::var_os("NOTIFY_SOCKET").map(|t| t.to_string_lossy().into_owned()),
    };
    let Some(target) = target else {
        return;
    };
    if let Err(e) = send_to(&target, message) {
        crate::warn!("notify", "could not notify systemd: {e}");
    }
}

fn send_to(target: &str, message: &str) -> std::io::Result<usize> {
    let socket = UnixDatagram::unbound()?;
    match target.strip_prefix('@') {
        Some(name) => {
            use std::os::linux::net::SocketAddrExt as _;
            let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            socket.send_to_addr(message.as_bytes(), &address)
        }
        None => socket.send_to(message.as_bytes(), target),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_arrives_on_a_path_socket() {
        let path = std::env::temp_dir().join(format!("omnia-notify-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixDatagram::bind(&path).unwrap();
        send_to(&path.display().to_string(), "READY=1\nSTATUS=up").unwrap();
        let mut buffer = [0u8; 64];
        let n = listener.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"READY=1\nSTATUS=up");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_message_arrives_on_an_abstract_socket() {
        use std::os::linux::net::SocketAddrExt as _;
        let name = format!("omnia-notify-test-{}", std::process::id());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixDatagram::bind_addr(&address).unwrap();
        send_to(&format!("@{name}"), "READY=1").unwrap();
        let mut buffer = [0u8; 16];
        let n = listener.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..n], b"READY=1");
    }
}
