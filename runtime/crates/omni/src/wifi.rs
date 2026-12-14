//! `omni wifi`: Wi-Fi, through NetworkManager.
//!
//! ```text
//! omni wifi                    the connection, and the networks in range
//! sudo omni wifi connect NAME  join a network; asks for its password
//! sudo omni wifi forget NAME   leave it, and forget its password
//! ```
//!
//! The password never reaches a command line, where any user could read it in
//! /proc: it is read from the terminal without echo (or from standard input,
//! for a script), and written straight into a NetworkManager profile that only
//! root can read, `/etc/NetworkManager/system-connections/`. NetworkManager
//! then connects with it, on this boot and every boot after. If it cannot
//! connect, the profile is removed again and the reason given.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use omnia_core::{Error, Result};

/// Where NetworkManager keeps system-wide profiles.
const PROFILES: &str = "/etc/NetworkManager/system-connections";
/// The profiles `omni wifi connect` writes, so it replaces its own.
const PREFIX: &str = "omnia-wifi-";
/// How long NetworkManager may take to join and get an address.
const WAIT_SECONDS: &str = "45";

#[derive(Debug, PartialEq, Eq)]
pub enum WifiCommand {
    Status,
    Connect { ssid: String, hidden: bool },
    Forget { ssid: String },
}

pub fn parse(rest: &[String]) -> std::result::Result<WifiCommand, String> {
    let hidden = rest.iter().any(|w| w == "--hidden");
    let words: Vec<&str> = rest
        .iter()
        .map(String::as_str)
        .filter(|w| *w != "--hidden")
        .collect();
    match words.as_slice() {
        [] | ["status"] | ["list"] => Ok(WifiCommand::Status),
        ["connect" | "join", name @ ..] if !name.is_empty() => Ok(WifiCommand::Connect {
            ssid: name.join(" "),
            hidden,
        }),
        ["forget", name @ ..] if !name.is_empty() => Ok(WifiCommand::Forget {
            ssid: name.join(" "),
        }),
        ["connect" | "join"] => Err("connect to which network? omni wifi lists them".into()),
        ["forget"] => Err("forget which network? omni wifi lists them".into()),
        [other, ..] => Err(format!(
            "omni wifi takes connect NAME, forget NAME or nothing, not '{other}'"
        )),
    }
}

pub fn run(command: &WifiCommand, json: bool) -> Result<i32> {
    if !nmcli_present() {
        return Err(Error::config_detail(
            "NetworkManager is not installed, so Omnia cannot manage Wi-Fi here",
            "sudo apt install network-manager",
        ));
    }
    match command {
        WifiCommand::Status => status(json),
        WifiCommand::Connect { ssid, hidden } => connect(ssid, *hidden),
        WifiCommand::Forget { ssid } => forget(ssid),
    }
}

// --- reading NetworkManager ---------------------------------------------------

/// One network in range.
#[derive(Debug, Clone, PartialEq)]
pub struct Network {
    pub ssid: String,
    pub signal: u8,
    /// NetworkManager's words: "WPA2", "WPA2 WPA3", "WPA3", "" for open.
    pub security: String,
    pub in_use: bool,
}

/// A network device and what it is doing.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub connection: String,
}

/// Split one line of `nmcli -t` output: fields are separated by ':', and a
/// ':' or '\' inside a field is escaped with '\'.
pub fn terse_fields(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    fields.last_mut().unwrap().push(next);
                }
            }
            ':' => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

/// `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY device wifi list`, strongest
/// first, one line per name (the strongest of several access points).
pub fn parse_networks(text: &str) -> Vec<Network> {
    let mut networks: Vec<Network> = Vec::new();
    for line in text.lines() {
        let f = terse_fields(line);
        if f.len() < 4 || f[1].is_empty() {
            continue; // hidden networks have no name to show
        }
        let network = Network {
            in_use: f[0].trim() == "*",
            ssid: f[1].clone(),
            signal: f[2].trim().parse().unwrap_or(0),
            security: f[3].trim().replace("--", ""),
        };
        match networks.iter_mut().find(|n| n.ssid == network.ssid) {
            Some(seen) => {
                seen.in_use |= network.in_use;
                if network.signal > seen.signal {
                    seen.signal = network.signal;
                    seen.security = network.security;
                }
            }
            None => networks.push(network),
        }
    }
    networks.sort_by(|a, b| b.in_use.cmp(&a.in_use).then(b.signal.cmp(&a.signal)));
    networks
}

/// `nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device`
pub fn parse_devices(text: &str) -> Vec<Device> {
    text.lines()
        .map(terse_fields)
        .filter(|f| f.len() >= 4)
        .map(|f| Device {
            name: f[0].clone(),
            kind: f[1].clone(),
            state: f[2].clone(),
            connection: f[3].clone(),
        })
        .filter(|d| d.kind != "loopback")
        .collect()
}

fn nmcli_present() -> bool {
    Command::new("nmcli")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn nmcli(args: &[&str]) -> Result<(bool, String, String)> {
    let output = Command::new("nmcli")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io("running nmcli".to_string(), e))?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

pub fn devices() -> Vec<Device> {
    nmcli(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device"])
        .map(|(_, out, _)| parse_devices(&out))
        .unwrap_or_default()
}

fn networks() -> Vec<Network> {
    nmcli(&[
        "-t",
        "-f",
        "IN-USE,SSID,SIGNAL,SECURITY",
        "device",
        "wifi",
        "list",
        "--rescan",
        "auto",
    ])
    .map(|(_, out, _)| parse_networks(&out))
    .unwrap_or_default()
}

/// The Wi-Fi device to join a network with: a free one first, so a radio
/// already serving as a hotspot is not taken from it; else the first.
pub fn choose_device(devices: &[Device]) -> Option<&Device> {
    let wifi = || devices.iter().filter(|d| d.kind == "wifi");
    wifi()
        .find(|d| d.state == "disconnected")
        .or_else(|| wifi().find(|d| d.state != "unavailable" && d.state != "unmanaged"))
}

/// One line about the machine's network, for `omni start` and the doctor:
/// "Wi-Fi, connected to Home (wlp2s0)", "wired (enp3s0)", or how to connect.
pub fn summary(devices: &[Device]) -> String {
    let up: Vec<&Device> = devices
        .iter()
        .filter(|d| d.state == "connected" || d.state.starts_with("connected "))
        .collect();
    if let Some(d) = up.iter().find(|d| d.kind == "ethernet") {
        return format!("wired ({})", d.name);
    }
    if let Some(d) = up.iter().find(|d| d.kind == "wifi") {
        return format!("Wi-Fi, connected to {} ({})", d.connection, d.name);
    }
    if devices.iter().any(|d| d.kind == "wifi") {
        return "not connected. Join a Wi-Fi network: omni wifi, then sudo omni wifi connect NAME"
            .into();
    }
    if devices.is_empty() {
        return "no network devices".into();
    }
    "not connected: plug in a network cable".into()
}

fn status(json: bool) -> Result<i32> {
    let devices = devices();
    let wifi: Vec<&Device> = devices.iter().filter(|d| d.kind == "wifi").collect();
    let networks = if wifi.is_empty() {
        Vec::new()
    } else {
        networks()
    };
    if json {
        let value = serde_json::json!({
            "summary": summary(&devices),
            "devices": devices.iter().map(|d| serde_json::json!({
                "name": d.name, "type": d.kind, "state": d.state, "connection": d.connection,
            })).collect::<Vec<_>>(),
            "networks": networks.iter().map(|n| serde_json::json!({
                "ssid": n.ssid, "signal": n.signal, "security": n.security, "in_use": n.in_use,
            })).collect::<Vec<_>>(),
        });
        println!("{value}");
        return Ok(0);
    }
    println!("Network: {}", summary(&devices));
    if wifi.is_empty() {
        println!("This machine has no Wi-Fi device, or its driver is not loaded.");
        return Ok(0);
    }
    if networks.is_empty() {
        println!("No Wi-Fi networks in range.");
        return Ok(0);
    }
    println!("\nIn range:");
    for n in &networks {
        println!(
            "  {} {:<32} {:>3}%  {}",
            if n.in_use { "*" } else { " " },
            n.ssid,
            n.signal,
            if n.security.is_empty() {
                "open".to_string()
            } else {
                n.security.clone()
            }
        );
    }
    println!("\nJoin one: sudo omni wifi connect NAME");
    Ok(0)
}

// --- connecting -----------------------------------------------------------------

/// How a network is secured, as a profile says it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyMgmt {
    Open,
    /// WPA2, or WPA2 and WPA3 together.
    Psk,
    /// WPA3 alone.
    Sae,
}

/// From what a scan said. A hidden network, unseen, is taken to want a
/// password when one was given.
pub fn key_mgmt(security: Option<&str>, have_password: bool) -> KeyMgmt {
    match security {
        Some(s) if s.trim().is_empty() => KeyMgmt::Open,
        Some(s) if s.contains("WPA3") && !s.contains("WPA2") && !s.contains("WPA1") => KeyMgmt::Sae,
        Some(_) => KeyMgmt::Psk,
        None if have_password => KeyMgmt::Psk,
        None => KeyMgmt::Open,
    }
}

/// A WPA password: 8 to 63 printable ASCII characters, or 64 hex digits.
pub fn check_password(password: &str) -> std::result::Result<(), String> {
    let n = password.chars().count();
    if n == 64 && password.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(());
    }
    if !(8..=63).contains(&n) {
        return Err(format!(
            "a Wi-Fi password is 8 to 63 characters; that one is {n}"
        ));
    }
    if !password.chars().all(|c| (' '..='~').contains(&c)) {
        return Err("a Wi-Fi password is letters, digits, spaces and punctuation only".into());
    }
    Ok(())
}

/// A value as a keyfile holds it (GLib's key file escapes).
fn escape(value: &str) -> String {
    let mut out = String::new();
    for (i, c) in value.chars().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            ' ' if i == 0 => out.push_str("\\s"),
            c => out.push(c),
        }
    }
    out
}

/// The NetworkManager profile for a network. The name is written as its
/// bytes, which keyfiles take for any name whatever its characters.
pub fn profile(ssid: &str, uuid: &str, keys: KeyMgmt, password: &str, hidden: bool) -> String {
    let bytes: Vec<String> = ssid.bytes().map(|b| b.to_string()).collect();
    let mut text = format!(
        "# Written by `omni wifi connect`; `omni wifi forget` removes it.\n\
         [connection]\n\
         id={}\n\
         uuid={uuid}\n\
         type=wifi\n\
         autoconnect=true\n\
         \n\
         [wifi]\n\
         mode=infrastructure\n\
         ssid={};\n",
        escape(ssid),
        bytes.join(";"),
    );
    if hidden {
        text.push_str("hidden=true\n");
    }
    match keys {
        KeyMgmt::Open => {}
        KeyMgmt::Psk | KeyMgmt::Sae => text.push_str(&format!(
            "\n[wifi-security]\nkey-mgmt={}\npsk={}\n",
            if keys == KeyMgmt::Sae {
                "sae"
            } else {
                "wpa-psk"
            },
            escape(password)
        )),
    }
    text.push_str("\n[ipv4]\nmethod=auto\n\n[ipv6]\naddr-gen-mode=default\nmethod=auto\n");
    text
}

/// The file `omni wifi connect` keeps a network's profile in.
pub fn profile_path(dir: &Path, ssid: &str) -> PathBuf {
    let safe: String = ssid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Two names that differ only in what was replaced must not share a file.
    let tag: u32 = ssid.bytes().fold(2_166_136_261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16_777_619)
    });
    dir.join(format!("{PREFIX}{safe}-{tag:08x}.nmconnection"))
}

fn root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// The password, from the terminal without echo, or a line of standard input.
fn read_password(ssid: &str) -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        stdin
            .lock()
            .read_line(&mut line)
            .map_err(|e| Error::io("reading the password".to_string(), e))?;
        return Ok(line.trim_end_matches(['\n', '\r']).to_string());
    }
    eprint!("Password for {ssid}: ");
    let _ = std::io::stderr().flush();
    let fd = libc::STDIN_FILENO;
    // SAFETY: termios is plain data; tcgetattr fills it for a terminal fd.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd is the terminal checked above; saved is ours to fill.
    let have_tty = unsafe { libc::tcgetattr(fd, &mut saved) } == 0;
    if have_tty {
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        quiet.c_lflag |= libc::ECHONL;
        // SAFETY: as above; quiet is a copy of the terminal's own settings.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if have_tty {
        // SAFETY: restores the settings read above.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &saved) };
    }
    read.map_err(|e| Error::io("reading the password".to_string(), e))?;
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

fn new_uuid() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn connect(ssid: &str, hidden: bool) -> Result<i32> {
    if !root() {
        return Err(Error::config(
            "joining a Wi-Fi network changes the machine's settings; run it with sudo".to_string(),
        ));
    }
    let here = devices();
    let Some(device) = choose_device(&here).map(|d| d.name.clone()) else {
        return Err(Error::config(
            "this machine has no Wi-Fi device it can use, or its driver is not loaded".to_string(),
        ));
    };
    let seen = networks();
    let found = seen.iter().find(|n| n.ssid == ssid);
    if found.is_none() && !hidden {
        let names: Vec<&str> = seen.iter().take(8).map(|n| n.ssid.as_str()).collect();
        return Err(Error::config_detail(
            format!("no network called '{ssid}' is in range"),
            if names.is_empty() {
                "none are; for a hidden one: sudo omni wifi connect --hidden NAME".to_string()
            } else {
                format!(
                    "in range: {}. For a hidden one: sudo omni wifi connect --hidden NAME",
                    names.join(", ")
                )
            },
        ));
    }
    let open = found.is_some_and(|n| n.security.trim().is_empty());
    let password = if open {
        String::new()
    } else {
        read_password(ssid)?
    };
    let keys = key_mgmt(found.map(|n| n.security.as_str()), !password.is_empty());
    if keys != KeyMgmt::Open {
        check_password(&password).map_err(Error::config)?;
    }

    let dir = Path::new(PROFILES);
    let path = profile_path(dir, ssid);
    let before = std::fs::read(&path).ok();
    let uuid = new_uuid();
    write_secret(&path, &profile(ssid, &uuid, keys, &password, hidden))
        .map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
    let _ = nmcli(&["connection", "reload"]);
    println!("Connecting to {ssid}...");
    let (ok, out, err) = nmcli(&[
        "--wait",
        WAIT_SECONDS,
        "connection",
        "up",
        "uuid",
        &uuid,
        "ifname",
        &device,
    ])?;
    if ok {
        println!(
            "Connected to {ssid}. This machine joins it by itself from now on; \
             sudo omni wifi forget {ssid} undoes that."
        );
        return Ok(0);
    }
    // Leave nothing behind that did not work: the profile as it was.
    match before {
        Some(old) => {
            let _ = std::fs::write(&path, old);
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = nmcli(&["connection", "reload"]);
    let said = format!("{err}{out}");
    let reason = said
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("NetworkManager gave no reason")
        .trim()
        .to_string();
    let hint = if said.contains("Secrets were required") || said.contains("802-1X") {
        "Is the password right?"
    } else {
        "Is the network in range, and the password right?"
    };
    Err(Error::config_detail(
        format!("could not connect to {ssid}: {reason}"),
        hint.to_string(),
    ))
}

/// Write a file only root can read, whole or not at all.
fn write_secret(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("partial");
    let _ = std::fs::remove_file(&partial);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&partial, path)
}

fn forget(ssid: &str) -> Result<i32> {
    if !root() {
        return Err(Error::config(
            "forgetting a Wi-Fi network changes the machine's settings; run it with sudo"
                .to_string(),
        ));
    }
    let (_, list, _) = nmcli(&["-t", "-f", "UUID,TYPE", "connection", "show"])?;
    let mut forgotten = 0;
    for line in list.lines() {
        let f = terse_fields(line);
        if f.len() < 2 || f[1] != "802-11-wireless" {
            continue;
        }
        let (_, name, _) = nmcli(&[
            "-g",
            "802-11-wireless.ssid",
            "connection",
            "show",
            "uuid",
            &f[0],
        ])?;
        if name.trim_end_matches('\n') == ssid {
            let (ok, _, err) = nmcli(&["connection", "delete", "uuid", &f[0]])?;
            if !ok {
                return Err(Error::config(format!(
                    "NetworkManager would not forget {ssid}: {}",
                    err.trim()
                )));
            }
            forgotten += 1;
        }
    }
    let _ = std::fs::remove_file(profile_path(Path::new(PROFILES), ssid));
    if forgotten == 0 {
        println!("This machine did not know {ssid}.");
    } else {
        println!("Forgot {ssid}: this machine no longer joins it, and its password is gone.");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &[&str]) -> Vec<String> {
        s.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn the_grammar() {
        assert_eq!(parse(&[]).unwrap(), WifiCommand::Status);
        assert_eq!(
            parse(&words(&["connect", "Home", "Network"])).unwrap(),
            WifiCommand::Connect {
                ssid: "Home Network".into(),
                hidden: false
            }
        );
        assert_eq!(
            parse(&words(&["connect", "--hidden", "Attic"])).unwrap(),
            WifiCommand::Connect {
                ssid: "Attic".into(),
                hidden: true
            }
        );
        assert_eq!(
            parse(&words(&["forget", "Cafe"])).unwrap(),
            WifiCommand::Forget {
                ssid: "Cafe".into()
            }
        );
        assert!(parse(&words(&["connect"])).is_err());
        assert!(parse(&words(&["reboot"])).is_err());
    }

    #[test]
    fn terse_output_is_split_with_its_escapes() {
        assert_eq!(
            terse_fields(r"*:My\:Net:87:WPA2"),
            ["*", "My:Net", "87", "WPA2"]
        );
        assert_eq!(terse_fields(r" :a\\b:5:"), [" ", r"a\b", "5", ""]);
    }

    #[test]
    fn networks_are_named_once_strongest_first_and_hidden_ones_left_out() {
        let text =
            " :Cafe:40:WPA2\n*:Home:70:WPA2 WPA3\n :Cafe:62:WPA2\n ::80:WPA2\n :Library:55:--\n";
        let n = parse_networks(text);
        let names: Vec<&str> = n.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Cafe", "Library"]);
        assert!(n[0].in_use);
        assert_eq!(n[1].signal, 62);
        assert_eq!(n[2].security, "");
    }

    #[test]
    fn the_summary_says_how_to_get_online() {
        let d = |name: &str, kind: &str, state: &str, conn: &str| Device {
            name: name.into(),
            kind: kind.into(),
            state: state.into(),
            connection: conn.into(),
        };
        let text = "wlp2s0:wifi:connected:Home\nenp3s0:ethernet:unavailable:\nlo:loopback:connected (externally):lo\n";
        let devices = parse_devices(text);
        assert_eq!(devices.len(), 2, "not the loopback");
        assert_eq!(summary(&devices), "Wi-Fi, connected to Home (wlp2s0)");
        assert_eq!(
            summary(&[
                d("enp3s0", "ethernet", "connected", "Wired connection 1"),
                d("wlp2s0", "wifi", "connected", "Home")
            ]),
            "wired (enp3s0)"
        );
        assert!(summary(&[d("wlp2s0", "wifi", "disconnected", "")]).contains("omni wifi"));
        assert!(summary(&[d("enp3s0", "ethernet", "unavailable", "")]).contains("cable"));
    }

    #[test]
    fn a_free_radio_is_chosen_over_a_busy_one() {
        let d = |name: &str, state: &str| Device {
            name: name.into(),
            kind: "wifi".into(),
            state: state.into(),
            connection: String::new(),
        };
        let wired = Device {
            kind: "ethernet".into(),
            ..d("enp3s0", "connected")
        };
        let both = [
            wired.clone(),
            d("wlan1", "connected"),
            d("wlan0", "disconnected"),
        ];
        assert_eq!(choose_device(&both).unwrap().name, "wlan0");
        assert_eq!(
            choose_device(&[d("wlp2s0", "connected")]).unwrap().name,
            "wlp2s0"
        );
        assert!(choose_device(&[d("wlp2s0", "unavailable")]).is_none());
        assert!(choose_device(&[wired]).is_none());
    }

    #[test]
    fn security_comes_from_the_scan() {
        assert_eq!(key_mgmt(Some(""), false), KeyMgmt::Open);
        assert_eq!(key_mgmt(Some("WPA2"), true), KeyMgmt::Psk);
        assert_eq!(key_mgmt(Some("WPA2 WPA3"), true), KeyMgmt::Psk);
        assert_eq!(key_mgmt(Some("WPA3"), true), KeyMgmt::Sae);
        assert_eq!(key_mgmt(None, true), KeyMgmt::Psk);
        assert_eq!(key_mgmt(None, false), KeyMgmt::Open);
    }

    #[test]
    fn passwords_are_checked_before_anything_is_written() {
        assert!(check_password("correct horse").is_ok());
        assert!(check_password(&"a".repeat(64)).is_ok());
        assert!(check_password(&"g".repeat(64)).is_err(), "64 must be hex");
        assert!(check_password("short").unwrap_err().contains("8 to 63"));
        assert!(check_password("pässword1").is_err());
    }

    #[test]
    fn the_profile_holds_any_name_and_password_exactly() {
        let text = profile("Café; 5G", "u-1", KeyMgmt::Psk, r" back\slash", false);
        assert!(text.contains("id=Café; 5G\n"));
        let bytes: Vec<String> = "Café; 5G".bytes().map(|b| b.to_string()).collect();
        assert!(text.contains(&format!("ssid={};\n", bytes.join(";"))));
        assert!(text.contains("key-mgmt=wpa-psk\npsk=\\sback\\\\slash\n"));
        assert!(!text.contains("hidden"));
        let open = profile("Library", "u-2", KeyMgmt::Open, "", true);
        assert!(!open.contains("wifi-security"));
        assert!(open.contains("hidden=true\n"));
        assert!(profile("Home", "u-3", KeyMgmt::Sae, "password1", false).contains("key-mgmt=sae\n"));
    }

    #[test]
    fn each_name_has_its_own_file() {
        let dir = Path::new("/x");
        let a = profile_path(dir, "Home Net");
        let b = profile_path(dir, "Home_Net");
        assert_ne!(a, b);
        assert!(a
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("omnia-wifi-Home_Net-"));
        assert!(a.to_str().unwrap().ends_with(".nmconnection"));
    }
}
