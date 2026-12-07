//! Rung 5: a userspace driver, written by a coding agent, confined to one
//! device.
//!
//! When no kernel driver anywhere knows a device, and the device is on a bus
//! that can be driven from userspace, the driver can be an ordinary program.
//! On USB that program opens the device's usbfs node, `/dev/bus/usb/BBB/DDD`,
//! and talks to it with reads, writes and ioctls; no kernel code is written
//! and nothing runs in ring 0.
//!
//! Such a driver is written by a coding agent through `omni mcp`
//! (`propose_driver`), and a person approves it. What it is allowed to be is
//! decided here, not by the agent:
//!
//! * **One device.** udev hands the device's node to a group only this
//!   driver's unit has, and starts one instance of the unit per device, with
//!   that node as the instance name. The unit's `/dev` is private: the one
//!   node is bound into it and nothing else is there.
//! * **Nobody.** It runs as a systemd dynamic user, with no capabilities, no
//!   network, and the same empty view of /etc, /var and the homes an agent
//!   gets. It writes only its state directory. The model's socket is out of
//!   its sight: a driver has no business with the model.
//! * **Under the guard.** It runs in `omnia-drivers.slice`, below
//!   `omnia.slice`.
//! * **Proven on the device.** Its test runs in the same sandbox against the
//!   real device when a person approves it, and a driver whose test fails is
//!   removed again. Nothing that did not pass is kept.
//!
//! Four kinds of device can be given a driver this way ([`Target`]):
//!
//! * **USB**: the device's usbfs node, `/dev/bus/usb/BBB/DDD`.
//! * **SPI**: a chip the kernel has no driver for is bound to `spidev` by the
//!   package's udev rule, and the driver gets `/dev/spidevB.C`.
//! * **A serial port**, by name: the driver gets `/dev/ttyS1`, and speaks
//!   whatever protocol the thing on the other end of the wire speaks.
//! * **A USB serial adapter**, by its ids, because its ports are renumbered
//!   by the order they are plugged in: the driver gets each `/dev/ttyUSBn`.
//!
//! I2C is not here: an I2C bus's node is the whole bus, and a driver given it
//! could talk to every chip on it. A kernel module (rung 6) is not this.

use std::collections::BTreeMap;
use std::path::Path;

use omnia_agent::unit::SYSTEM_FILES;

use crate::package::PackageSpec;

pub const SLICE: &str = "omnia-drivers.slice";
const MAX_FILES: usize = 50;
const MAX_FILE: usize = 256 << 10;
const MAX_TOTAL: usize = 1 << 20;

/// The device a driver is for, as udev will recognise it on any machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A USB device, by its ids.
    Usb { vendor: u16, product: u16 },
    /// An SPI chip, by its modalias: `spi:bme280`, `acpi:BME0280:`.
    Spi { modalias: String },
    /// One serial port, by its kernel name: `ttyS1`.
    SerialPort { port: String },
    /// Every port of a USB serial adapter with these ids.
    SerialUsb { vendor: u16, product: u16 },
}

/// Longest a slug's variable part may be: the dynamic user is
/// `omnia-driver-<kind>-<part>`, and user names stop at 31 characters.
const MAX_NAME: usize = 14;

impl Target {
    /// Its part of every name the driver is known by.
    pub fn slug(&self) -> String {
        match self {
            Target::Usb { vendor, product } => format!("usb-{vendor:04x}-{product:04x}"),
            Target::Spi { modalias } => format!("spi-{}", spi_name(modalias)),
            Target::SerialPort { port } => format!("tty-{}", port.to_ascii_lowercase()),
            Target::SerialUsb { vendor, product } => {
                format!("tty-usb-{vendor:04x}-{product:04x}")
            }
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Target::Usb { vendor, product } => format!("USB {vendor:04x}:{product:04x}"),
            Target::Spi { modalias } => format!("SPI device {modalias}"),
            Target::SerialPort { port } => format!("serial port {port}"),
            Target::SerialUsb { vendor, product } => {
                format!("USB serial adapter {vendor:04x}:{product:04x}")
            }
        }
    }

    /// What the driver is given, in words.
    pub fn node_text(&self) -> &'static str {
        match self {
            Target::Usb { .. } => "its usbfs node",
            Target::Spi { .. } => "its spidev node",
            Target::SerialPort { .. } => "the port's node",
            Target::SerialUsb { .. } => "the adapter's port nodes",
        }
    }

    /// Everything that goes into a udev rule or a name is checked here, so
    /// nothing an agent wrote can widen a match or break out of a string.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Target::Usb { .. } | Target::SerialUsb { .. } => Ok(()),
            Target::Spi { modalias } => {
                let known = modalias.starts_with("spi:") || modalias.starts_with("acpi:");
                let plain = modalias
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ":_,.+-".contains(c));
                let name = spi_name(modalias);
                if !known || !plain || modalias.len() > 64 {
                    return Err(format!(
                        "SPI modalias {modalias:?}: spi:NAME or acpi:HID:, in letters, digits and :_,.+-"
                    ));
                }
                if name.is_empty() || name.len() > MAX_NAME {
                    return Err(format!(
                        "SPI modalias {modalias:?}: its name must be 1 to {MAX_NAME} characters"
                    ));
                }
                Ok(())
            }
            Target::SerialPort { port } => {
                let stem = port.trim_end_matches(|c: char| c.is_ascii_digit());
                let ok = port.len() <= MAX_NAME
                    && stem.len() > 3
                    && stem.len() < port.len()
                    && stem.starts_with("tty")
                    && stem[3..].chars().all(|c| c.is_ascii_alphabetic())
                    && !matches!(stem, "ttyUSB" | "ttyACM");
                if ok {
                    Ok(())
                } else {
                    Err(format!(
                        "serial port {port:?}: a UART's name such as ttyS1; a USB adapter's ports \
                         are known by the adapter"
                    ))
                }
            }
        }
    }

    /// The device classes its cgroup may open. Each is a whole class, but
    /// the only node of it in the unit's private /dev is the one bound in.
    fn device_allow(&self) -> Vec<String> {
        match self {
            Target::Usb { .. } => vec!["char-usb_device rw".into()],
            Target::Spi { .. } => vec!["char-spi rw".into()],
            Target::SerialPort { port } => vec![format!(
                "char-{} rw",
                port.trim_end_matches(|c: char| c.is_ascii_digit())
            )],
            Target::SerialUsb { .. } => vec!["char-ttyUSB rw".into(), "char-ttyACM rw".into()],
        }
    }

    /// The group a node has when no driver holds it.
    fn usual_group(&self) -> &'static str {
        match self {
            Target::Usb { .. } | Target::Spi { .. } => "root",
            Target::SerialPort { .. } | Target::SerialUsb { .. } => "dialout",
        }
    }

    /// Where its nodes are, for `find`.
    fn node_glob(&self) -> &'static str {
        match self {
            Target::Usb { .. } => "/dev/bus/usb",
            Target::Spi { .. } => "/dev -maxdepth 1 -name 'spidev*'",
            Target::SerialPort { .. } | Target::SerialUsb { .. } => "/dev -maxdepth 1 -name 'tty*'",
        }
    }

    /// Ask udev to run the rules again for the devices this target matches.
    fn trigger(&self) -> String {
        match self {
            Target::Usb { vendor, product } => format!(
                "udevadm trigger --action=add --subsystem-match=usb \
                 --attr-match=idVendor={vendor:04x} --attr-match=idProduct={product:04x} || true"
            ),
            Target::Spi { modalias } => format!(
                "udevadm trigger --action=add --subsystem-match=spi \
                 --attr-match=modalias='{modalias}' || true"
            ),
            Target::SerialPort { port } => format!(
                "udevadm trigger --action=add --subsystem-match=tty --sysname-match='{port}' || true"
            ),
            Target::SerialUsb { vendor, .. } => format!(
                "udevadm trigger --action=add --subsystem-match=tty \
                 --property-match=ID_VENDOR_ID={vendor:04x} || true"
            ),
        }
    }
}

/// The name part of an SPI modalias, for a slug: `spi:bme280` is `bme280`,
/// `acpi:BME0280:` is `bme0280`.
fn spi_name(modalias: &str) -> String {
    let rest = modalias
        .strip_prefix("spi:")
        .or_else(|| modalias.strip_prefix("acpi:"))
        .unwrap_or(modalias);
    rest.split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// What an agent proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserspaceDriver {
    pub target: Target,
    /// One line: what the driver does with the device.
    pub summary: String,
    pub version: String,
    /// Its files, by path relative to its directory. A file that starts with
    /// `#!` is installed executable.
    pub files: BTreeMap<String, String>,
    /// The driver: started once per device, restarted if it fails.
    pub exec: Vec<String>,
    /// Its test: run once against the device, in the same sandbox, when a
    /// person approves it. Exit 0 is a pass.
    pub test: Vec<String>,
}

impl UserspaceDriver {
    pub fn slug(&self) -> String {
        self.target.slug()
    }

    pub fn package(&self) -> String {
        format!("omnia-driver-{}", self.slug())
    }

    /// The unit template; one instance per device, named by its node.
    pub fn unit(&self) -> String {
        format!("omnia-driver-{}@.service", self.slug())
    }

    pub fn test_unit(&self) -> String {
        format!("omnia-driver-{}-test@.service", self.slug())
    }

    /// The dynamic user it runs as.
    pub fn user(&self) -> String {
        format!("omnia-driver-{}", self.slug())
    }

    /// The group udev gives the device node to. Static, so udev can name it
    /// before the driver has ever run.
    pub fn group(&self) -> String {
        format!("omnia-drv-{}", self.slug())
    }

    pub fn home(&self) -> String {
        format!("/usr/lib/omnia/drivers/{}", self.slug())
    }

    /// An instance name for a device node: `/dev/bus/usb/001/002` becomes
    /// `dev-bus-usb-001-002`, which systemd hands back as the path with `%f`.
    pub fn instance(node: &Path) -> String {
        node.to_string_lossy()
            .trim_start_matches('/')
            .replace('/', "-")
    }

    /// Everything that can be checked without the device.
    pub fn check(&self) -> Result<(), String> {
        self.target.check()?;
        let summary = self.summary.trim();
        if summary.is_empty() || summary.len() > 120 || summary.contains('\n') {
            return Err("summary: one line, 1 to 120 characters".into());
        }
        let version_ok = self
            .version
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
            && self.version.len() <= 32
            && self
                .version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+~".contains(c));
        if !version_ok {
            return Err(format!("version {:?}: start with a digit", self.version));
        }
        if self.files.is_empty() || self.files.len() > MAX_FILES {
            return Err(format!("files: 1 to {MAX_FILES} of them"));
        }
        let mut total = 0;
        for (path, content) in &self.files {
            let p = Path::new(path);
            let inside = !path.is_empty()
                && path.len() <= 200
                && p.is_relative()
                && p.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !inside {
                return Err(format!(
                    "files: {path:?} must be a plain relative path inside the driver's directory"
                ));
            }
            if content.len() > MAX_FILE || content.contains('\0') {
                return Err(format!(
                    "files: {path} must be text, at most {} KiB",
                    MAX_FILE >> 10
                ));
            }
            total += content.len();
        }
        if total > MAX_TOTAL {
            return Err(format!("files: at most {} KiB in all", MAX_TOTAL >> 10));
        }
        for (what, argv) in [("exec", &self.exec), ("test", &self.test)] {
            let Some(program) = argv.first() else {
                return Err(format!(
                    "{what} is empty: it names a program and its arguments"
                ));
            };
            if argv
                .iter()
                .any(|w| w.is_empty() || w.contains(['\n', '\0']))
            {
                return Err(format!("{what}: an argument is empty or has a newline"));
            }
            if !program.starts_with('/') {
                let name = program.trim_start_matches("./");
                match self.files.get(name) {
                    Some(content) if content.starts_with("#!") => {}
                    Some(_) => {
                        return Err(format!(
                            "{what}: {name} has no #! line, so it cannot be run"
                        ))
                    }
                    None => return Err(format!("{what}: {name} is not one of the driver's files")),
                }
            }
        }
        Ok(())
    }

    fn argv(&self, argv: &[String]) -> String {
        let mut words = argv.to_vec();
        if !words[0].starts_with('/') {
            words[0] = format!("{}/{}", self.home(), words[0].trim_start_matches("./"));
        }
        words
            .iter()
            .map(|w| {
                if w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/._-=+:,@".contains(c))
                {
                    w.clone()
                } else {
                    format!(
                        "\"{}\"",
                        w.replace('\\', "\\\\")
                            .replace('"', "\\\"")
                            .replace('%', "%%")
                            .replace('$', "$$")
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn render(&self, test: bool) -> String {
        let slug = self.slug();
        let mut lines = vec![
            "# Generated by Omnia from a driver a person approved. Do not edit.".to_string(),
            "[Unit]".into(),
            format!(
                "Description=Omnia userspace driver for {}{}: {} (%f)",
                self.target.describe().replace('%', "%%"),
                if test { ", its test" } else { "" },
                self.summary.trim().replace('%', "%%")
            ),
            "Documentation=man:omni(1)".into(),
            // Stops when the device goes away.
            "BindsTo=%i.device".into(),
            "After=%i.device".into(),
        ];
        if test {
            // udev starts the driver as soon as it is installed. Its test
            // must have the device to itself: a port answering the driver
            // would answer the test with the driver's reply.
            let driver = format!("omnia-driver-{slug}@%i.service");
            lines.push(format!("Conflicts={driver}"));
            lines.push(format!("After={driver}"));
        }
        lines.extend([String::new(), "[Service]".into()]);
        if test {
            lines.push("Type=oneshot".into());
            lines.push(format!("ExecStart={}", self.argv(&self.test)));
        } else {
            lines.push("Type=simple".into());
            lines.push("Restart=on-failure".into());
            lines.push("RestartSec=5".into());
            lines.push(format!("ExecStart={}", self.argv(&self.exec)));
        }
        lines.extend([
            format!("WorkingDirectory={}", self.home()),
            "Environment=OMNIA_DEVICE=%f".into(),
            String::new(),
            "# --- who ---".into(),
            "DynamicUser=yes".into(),
            format!("User={}", self.user()),
            format!("SupplementaryGroups={}", self.group()),
            format!("StateDirectory=omnia-driver/{slug}"),
            format!("Slice={SLICE}"),
            "MemoryMax=128M".into(),
            "CPUQuota=25%".into(),
            "TasksMax=16".into(),
            String::new(),
            "# --- its device, and no other ---".into(),
            "# A private /dev with the standard pseudo-devices, and this one node bound".into(),
            "# in. The cgroup allows its kind of node as a class; this is the only one".into(),
            "# that exists where it can look, and udev gave it to this driver's group.".into(),
            "PrivateDevices=yes".into(),
            "BindPaths=%f".into(),
        ]);
        lines.extend(
            self.target
                .device_allow()
                .into_iter()
                .map(|class| format!("DeviceAllow={class}")),
        );
        lines.extend([
            String::new(),
            "# --- filesystem: the system's programs, its own files, its state ---".into(),
            "ProtectSystem=strict".into(),
            "ProtectHome=tmpfs".into(),
            format!(
                "TemporaryFileSystem={} /usr/lib/omnia/drivers:ro",
                omnia_agent::unit::HIDDEN.join(" ")
            ),
            format!(
                "BindReadOnlyPaths={}",
                SYSTEM_FILES
                    .iter()
                    .map(|p| format!("-{p}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            format!("BindReadOnlyPaths={}", self.home()),
            "InaccessiblePaths=-/run/omnia-modeld".into(),
            "PrivateTmp=yes".into(),
            "ProtectProc=invisible".into(),
            "ProcSubset=pid".into(),
            "UMask=0077".into(),
            String::new(),
            "# --- no network, no privilege ---".into(),
            "PrivateNetwork=yes".into(),
            "RestrictAddressFamilies=AF_UNIX".into(),
            "IPAddressDeny=any".into(),
            "NoNewPrivileges=yes".into(),
            "CapabilityBoundingSet=".into(),
            "AmbientCapabilities=".into(),
            "RestrictSUIDSGID=yes".into(),
            "ProtectKernelTunables=yes".into(),
            "ProtectKernelModules=yes".into(),
            "ProtectKernelLogs=yes".into(),
            "ProtectControlGroups=yes".into(),
            "ProtectClock=yes".into(),
            "ProtectHostname=yes".into(),
            "RestrictNamespaces=yes".into(),
            "RestrictRealtime=yes".into(),
            "LockPersonality=yes".into(),
            "MemoryDenyWriteExecute=yes".into(),
            "SystemCallArchitectures=native".into(),
            // ioctl is in @system-service: it is how usbfs, spidev and a
            // port's termios are driven.
            "SystemCallFilter=@system-service".into(),
            "SystemCallFilter=~@privileged @resources @mount @debug @module".into(),
            "SystemCallErrorNumber=EPERM".into(),
        ]);
        lines.join("\n") + "\n"
    }

    pub fn render_service(&self) -> String {
        self.render(false)
    }

    pub fn render_test(&self) -> String {
        self.render(true)
    }

    /// Notice the device, give its node to this driver's group, and start
    /// one instance of the driver for it.
    pub fn udev_rule(&self) -> String {
        let tail = |instance: &str| {
            format!(
                "GROUP=\"{group}\", MODE=\"0660\", TAG+=\"systemd\", \
                 ENV{{SYSTEMD_WANTS}}+=\"omnia-driver-{slug}@{instance}.service\"",
                group = self.group(),
                slug = self.slug(),
            )
        };
        let head = format!(
            "# Generated by Omnia: {} is driven by {}.\n",
            self.target.describe(),
            self.package()
        );
        let rules = match &self.target {
            Target::Usb { vendor, product } => format!(
                "ACTION==\"add|change\", SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", \
                 ATTR{{idVendor}}==\"{vendor:04x}\", ATTR{{idProduct}}==\"{product:04x}\", {}\n",
                tail("dev-bus-usb-$env{BUSNUM}-$env{DEVNUM}")
            ),
            // The chip is handed to spidev, which then makes its node.
            Target::Spi { modalias } => format!(
                "ACTION==\"add\", SUBSYSTEM==\"spi\", ATTR{{modalias}}==\"{modalias}\", \
                 ATTR{{driver_override}}=\"spidev\", RUN{{builtin}}+=\"kmod load spidev\", \
                 RUN+=\"/bin/sh -c 'echo $kernel > /sys/bus/spi/drivers_probe'\"\n\
                 ACTION==\"add|change\", SUBSYSTEM==\"spidev\", ATTRS{{modalias}}==\"{modalias}\", {}\n",
                tail("dev-$kernel")
            ),
            Target::SerialPort { port } => format!(
                "ACTION==\"add|change\", SUBSYSTEM==\"tty\", KERNEL==\"{port}\", {}\n",
                tail("dev-$kernel")
            ),
            Target::SerialUsb { vendor, product } => format!(
                "ACTION==\"add|change\", SUBSYSTEM==\"tty\", ATTRS{{idVendor}}==\"{vendor:04x}\", \
                 ATTRS{{idProduct}}==\"{product:04x}\", {}\n",
                tail("dev-$kernel")
            ),
        };
        head + &rules
    }

    fn scripts(&self) -> Vec<(String, String)> {
        let slug = self.slug();
        let group = self.group();
        let trigger = self.target.trigger();
        // A chip bound to spidev for this driver is let go again, so that it
        // is a device with no driver once more.
        let release = match &self.target {
            Target::Spi { modalias } => format!(
                "for d in /sys/bus/spi/devices/*; do\n\
                 \t[ \"$(cat \"$d/modalias\" 2>/dev/null)\" = '{modalias}' ] || continue\n\
                 \techo > \"$d/driver_override\" 2>/dev/null || true\n\
                 \t[ \"$(basename \"$(readlink \"$d/driver\" 2>/dev/null)\")\" = spidev ] && \
                 echo \"${{d##*/}}\" > /sys/bus/spi/drivers/spidev/unbind 2>/dev/null || true\n\
                 done\n"
            ),
            _ => String::new(),
        };
        vec![
            (
                "postinst".into(),
                format!(
                    "#!/bin/sh\nset -e\n\
                     if [ \"$1\" = configure ]; then\n\
                     \tsystemd-sysusers 'omnia-driver-{slug}.conf' || true\n\
                     \tif [ -d /run/systemd/system ]; then\n\
                     \t\tsystemctl daemon-reload || true\n\
                     \t\tudevadm control --reload-rules || true\n\
                     \t\t{trigger}\n\
                     \tfi\n\
                     fi\n"
                ),
            ),
            (
                "prerm".into(),
                format!(
                    "#!/bin/sh\nset -e\n\
                     if [ -d /run/systemd/system ]; then\n\
                     \tsystemctl stop 'omnia-driver-{slug}@*.service' \
                     'omnia-driver-{slug}-test@*.service' >/dev/null 2>&1 || true\n\
                     fi\n"
                ),
            ),
            (
                "postrm".into(),
                format!(
                    "#!/bin/sh\nset -e\n\
                     # udev resets a node's mode but never a group no rule sets, so the\n\
                     # driver's device would stay its group's, and that group's number\n\
                     # could later be someone else's.\n\
                     find {nodes} -group '{group}' -exec chgrp {usual} {{}} + 2>/dev/null || true\n\
                     {release}\
                     if [ -d /run/systemd/system ]; then\n\
                     \tsystemctl daemon-reload || true\n\
                     \tudevadm control --reload-rules || true\n\
                     \t# The node goes back to the permissions it had before.\n\
                     \t{trigger}\n\
                     \tudevadm settle --timeout=30 || true\n\
                     fi\n\
                     if [ \"$1\" = purge ]; then\n\
                     \trm -rf '/var/lib/private/omnia-driver/{slug}' '/var/lib/omnia-driver/{slug}'\n\
                     \tgroupdel '{group}' >/dev/null 2>&1 || true\n\
                     fi\n",
                    nodes = self.target.node_glob(),
                    usual = self.target.usual_group(),
                ),
            ),
        ]
    }

    /// The package: its files, its units, the udev rule and the group.
    pub fn package_spec(&self) -> PackageSpec {
        let slug = self.slug();
        let mut files: Vec<(String, String)> = self
            .files
            .iter()
            .map(|(path, content)| (format!("{}/{path}", self.home()), content.clone()))
            .collect();
        let executable = self
            .files
            .iter()
            .filter(|(_, content)| content.starts_with("#!"))
            .map(|(path, _)| format!("{}/{path}", self.home()))
            .collect();
        files.push((
            format!("/usr/lib/systemd/system/{}", self.unit()),
            self.render_service(),
        ));
        files.push((
            format!("/usr/lib/systemd/system/{}", self.test_unit()),
            self.render_test(),
        ));
        files.push((
            format!("/usr/lib/udev/rules.d/70-omnia-driver-{slug}.rules"),
            self.udev_rule(),
        ));
        files.push((
            format!("/usr/lib/sysusers.d/omnia-driver-{slug}.conf"),
            format!(
                "# The group udev gives {}'s node to.\ng {} -\n",
                self.target.describe(),
                self.group()
            ),
        ));
        PackageSpec {
            name: self.package(),
            version: self.version.clone(),
            description: format!(
                "Omnia userspace driver for {}: {}",
                self.target.describe(),
                self.summary.trim()
            ),
            files,
            executable,
            copies: Vec::new(),
            extended: Some(
                "Written by a coding agent, approved by a person, and kept only because its \
                 test passed against the device."
                    .into(),
            ),
            directories: Vec::new(),
            scripts: self.scripts(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn driver() -> UserspaceDriver {
        UserspaceDriver {
            target: Target::Usb {
                vendor: 0x08e6,
                product: 0x4433,
            },
            summary: "Reads the reader's slot status".into(),
            version: "0.1.0".into(),
            files: BTreeMap::from([
                (
                    "ccid.sh".into(),
                    "#!/bin/sh\nexec od -An -tx1 -N18 \"$OMNIA_DEVICE\"\n".into(),
                ),
                ("README".into(), "notes\n".into()),
            ]),
            exec: vec!["./ccid.sh".into(), "--watch".into()],
            test: vec!["ccid.sh".into()],
        }
    }

    #[test]
    fn names_come_from_the_device() {
        let d = driver();
        assert_eq!(d.package(), "omnia-driver-usb-08e6-4433");
        assert_eq!(d.unit(), "omnia-driver-usb-08e6-4433@.service");
        assert_eq!(d.group(), "omnia-drv-usb-08e6-4433");
        assert!(d.user().len() <= 31 && d.group().len() <= 31);
        assert_eq!(
            UserspaceDriver::instance(Path::new("/dev/bus/usb/001/002")),
            "dev-bus-usb-001-002"
        );
    }

    #[test]
    fn it_runs_as_nobody_with_one_device_and_no_network() {
        let unit = driver().render_service();
        for line in [
            "ExecStart=/usr/lib/omnia/drivers/usb-08e6-4433/ccid.sh --watch",
            "DynamicUser=yes",
            "SupplementaryGroups=omnia-drv-usb-08e6-4433",
            "Slice=omnia-drivers.slice",
            "PrivateDevices=yes",
            "BindPaths=%f",
            "DeviceAllow=char-usb_device rw",
            "BindsTo=%i.device",
            "PrivateNetwork=yes",
            "CapabilityBoundingSet=",
            "InaccessiblePaths=-/run/omnia-modeld",
            "ProtectHome=tmpfs",
            "Restart=on-failure",
        ] {
            assert!(unit.lines().any(|l| l == line), "missing {line}:\n{unit}");
        }
        let test = driver().render_test();
        assert!(test.contains("Type=oneshot"));
        // The driver is stopped while its test has the device.
        assert!(test
            .lines()
            .any(|l| l == "Conflicts=omnia-driver-usb-08e6-4433@%i.service"));
        assert!(!unit.contains("Conflicts="));
        assert!(test.contains("ExecStart=/usr/lib/omnia/drivers/usb-08e6-4433/ccid.sh\n"));
        assert!(!test.contains("Restart="));
    }

    #[test]
    fn udev_gives_the_node_to_its_group_and_starts_one_instance() {
        let rule = driver().udev_rule();
        assert!(rule.contains("ATTR{idVendor}==\"08e6\", ATTR{idProduct}==\"4433\""));
        assert!(rule.contains("GROUP=\"omnia-drv-usb-08e6-4433\", MODE=\"0660\""));
        assert!(rule.contains(
            "SYSTEMD_WANTS}+=\"omnia-driver-usb-08e6-4433@dev-bus-usb-$env{BUSNUM}-$env{DEVNUM}.service\""
        ));
    }

    #[test]
    fn what_an_agent_may_not_propose() {
        let mut cases: Vec<UserspaceDriver> = Vec::new();
        let mut d = driver();
        d.files.insert("../escape".into(), "#!/bin/sh\n".into());
        cases.push(d);
        let mut d = driver();
        d.files.insert("/etc/passwd".into(), "x".into());
        cases.push(d);
        let mut d = driver();
        d.exec = vec!["missing.sh".into()];
        cases.push(d);
        let mut d = driver();
        d.test = vec!["README".into()];
        cases.push(d);
        let mut d = driver();
        d.exec = vec![];
        cases.push(d);
        let mut d = driver();
        d.summary = "two\nlines".into();
        cases.push(d);
        let mut d = driver();
        d.files.insert("big".into(), "x".repeat(MAX_FILE + 1));
        cases.push(d);
        let mut d = driver();
        d.files.insert("bin".into(), "a\0b".into());
        cases.push(d);
        let mut d = driver();
        d.version = "latest".into();
        cases.push(d);
        for case in cases {
            assert!(case.check().is_err(), "accepted: {case:?}");
        }
        assert!(driver().check().is_ok());
    }

    #[test]
    fn the_package_holds_its_files_units_rule_and_group() {
        let spec = driver().package_spec();
        let paths: Vec<&str> = spec.files.iter().map(|(p, _)| p.as_str()).collect();
        for want in [
            "/usr/lib/omnia/drivers/usb-08e6-4433/ccid.sh",
            "/usr/lib/systemd/system/omnia-driver-usb-08e6-4433@.service",
            "/usr/lib/systemd/system/omnia-driver-usb-08e6-4433-test@.service",
            "/usr/lib/udev/rules.d/70-omnia-driver-usb-08e6-4433.rules",
            "/usr/lib/sysusers.d/omnia-driver-usb-08e6-4433.conf",
        ] {
            assert!(paths.contains(&want), "{want} not in {paths:?}");
        }
        assert_eq!(
            spec.executable,
            ["/usr/lib/omnia/drivers/usb-08e6-4433/ccid.sh"]
        );
        let scripts: BTreeMap<_, _> = spec.scripts.into_iter().collect();
        assert!(scripts["prerm"].contains("systemctl stop 'omnia-driver-usb-08e6-4433@*.service'"));
        assert!(scripts["postinst"].contains("systemd-sysusers 'omnia-driver-usb-08e6-4433.conf'"));
        assert!(scripts["postrm"].contains("groupdel 'omnia-drv-usb-08e6-4433'"));
        // The node is given back before the group can go.
        let postrm = &scripts["postrm"];
        let chgrp = postrm
            .find("find /dev/bus/usb -group 'omnia-drv-usb-08e6-4433' -exec chgrp root {} +")
            .unwrap();
        assert!(chgrp < postrm.find("groupdel").unwrap());
    }

    fn with(target: Target) -> UserspaceDriver {
        UserspaceDriver { target, ..driver() }
    }

    fn spi() -> UserspaceDriver {
        with(Target::Spi {
            modalias: "spi:bme280".into(),
        })
    }

    fn port() -> UserspaceDriver {
        with(Target::SerialPort {
            port: "ttyS1".into(),
        })
    }

    fn adapter() -> UserspaceDriver {
        with(Target::SerialUsb {
            vendor: 0x0403,
            product: 0x6001,
        })
    }

    #[test]
    fn every_kind_is_named_within_what_systemd_and_dpkg_allow() {
        let acpi = with(Target::Spi {
            modalias: "acpi:BME0280:".into(),
        });
        for (d, slug) in [
            (spi(), "spi-bme280"),
            (acpi, "spi-bme0280"),
            (port(), "tty-ttys1"),
            (adapter(), "tty-usb-0403-6001"),
        ] {
            assert_eq!(d.slug(), slug);
            assert!(d.check().is_ok(), "{slug}: {:?}", d.check());
            assert!(d.user().len() <= 31, "{}", d.user());
            assert!(d.group().len() <= 31, "{}", d.group());
            assert!(d
                .package()
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        }
        // The longest names that are allowed still fit.
        let long = with(Target::Spi {
            modalias: "spi:abcdefghijklmn".into(),
        });
        assert!(long.check().is_ok() && long.user().len() <= 31);
        let long = with(Target::SerialPort {
            port: "ttyABCDEFGHI12".into(),
        });
        assert!(long.check().is_ok() && long.user().len() <= 31);
    }

    #[test]
    fn nothing_an_agent_names_can_widen_a_rule() {
        for target in [
            Target::Spi {
                modalias: "spi:*".into(),
            },
            Target::Spi {
                modalias: "spi:a\", GROUP=\"users".into(),
            },
            Target::Spi {
                modalias: "spi:abcdefghijklmno".into(),
            },
            Target::Spi {
                modalias: "of:foo".into(),
            },
            Target::Spi {
                modalias: "spi:".into(),
            },
            Target::SerialPort {
                port: "ttyS*".into(),
            },
            Target::SerialPort {
                port: "ttyS".into(),
            },
            Target::SerialPort {
                port: "tty1".into(),
            },
            Target::SerialPort {
                port: "sda1".into(),
            },
            Target::SerialPort {
                port: "ttyUSB0".into(),
            },
            Target::SerialPort {
                port: "ttyS1/../x".into(),
            },
            Target::SerialPort {
                port: "ttyÄ1".into(),
            },
        ] {
            assert!(with(target.clone()).check().is_err(), "accepted {target:?}");
        }
    }

    #[test]
    fn each_kind_gets_its_own_node_and_class_alone() {
        let unit = spi().render_service();
        assert!(
            unit.lines().any(|l| l == "DeviceAllow=char-spi rw"),
            "{unit}"
        );
        assert!(!unit.contains("usb_device"));
        assert!(unit.contains("Description=Omnia userspace driver for SPI device spi:bme280:"));
        let unit = port().render_service();
        assert!(
            unit.lines().any(|l| l == "DeviceAllow=char-ttyS rw"),
            "{unit}"
        );
        let unit = adapter().render_service();
        assert!(unit.lines().any(|l| l == "DeviceAllow=char-ttyUSB rw"));
        assert!(unit.lines().any(|l| l == "DeviceAllow=char-ttyACM rw"));
        for d in [spi(), port(), adapter()] {
            let unit = d.render_service();
            for line in [
                "PrivateDevices=yes",
                "BindPaths=%f",
                "PrivateNetwork=yes",
                "BindsTo=%i.device",
            ] {
                assert!(
                    unit.lines().any(|l| l == line),
                    "{}: missing {line}",
                    d.slug()
                );
            }
        }
    }

    #[test]
    fn a_chip_is_handed_to_spidev_and_its_node_to_the_driver() {
        let rule = spi().udev_rule();
        let lines: Vec<&str> = rule.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines.len(), 2, "{rule}");
        assert!(lines[0].contains("SUBSYSTEM==\"spi\", ATTR{modalias}==\"spi:bme280\""));
        assert!(lines[0].contains("ATTR{driver_override}=\"spidev\""));
        assert!(lines[0].contains("RUN{builtin}+=\"kmod load spidev\""));
        assert!(lines[1].contains("SUBSYSTEM==\"spidev\", ATTRS{modalias}==\"spi:bme280\""));
        assert!(lines[1].contains("GROUP=\"omnia-drv-spi-bme280\", MODE=\"0660\""));
        assert!(lines[1].contains("omnia-driver-spi-bme280@dev-$kernel.service"));

        let scripts: BTreeMap<_, _> = spi().package_spec().scripts.into_iter().collect();
        let postrm = &scripts["postrm"];
        assert!(
            postrm.contains("/sys/bus/spi/drivers/spidev/unbind"),
            "{postrm}"
        );
        assert!(postrm.contains("driver_override"));
        assert!(postrm.contains("-group 'omnia-drv-spi-bme280' -exec chgrp root"));
        assert!(scripts["postinst"].contains("--attr-match=modalias='spi:bme280'"));
    }

    #[test]
    fn a_port_is_given_back_to_dialout() {
        let rule = port().udev_rule();
        assert!(
            rule.contains("SUBSYSTEM==\"tty\", KERNEL==\"ttyS1\", GROUP=\"omnia-drv-tty-ttys1\"")
        );
        assert!(rule.contains("omnia-driver-tty-ttys1@dev-$kernel.service"));
        let rule = adapter().udev_rule();
        assert!(rule.contains("ATTRS{idVendor}==\"0403\", ATTRS{idProduct}==\"6001\""));
        for d in [port(), adapter()] {
            let scripts: BTreeMap<_, _> = d.package_spec().scripts.into_iter().collect();
            let postrm = &scripts["postrm"];
            assert!(
                postrm.contains(&format!("-group '{}' -exec chgrp dialout", d.group())),
                "{postrm}"
            );
            assert!(!postrm.contains("spidev"));
        }
    }

    /// udev's own parser, on every kind of rule.
    #[test]
    fn udev_accepts_the_rules() {
        let has_verify = std::process::Command::new("udevadm")
            .args(["verify", "--help"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_verify {
            return;
        }
        let dir = std::env::temp_dir().join(format!("omnia-driver-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The driver's group is made when its package is installed, so
        // udev not knowing it yet is expected. Anything else is not.
        let complaints = |path: &Path| -> Vec<String> {
            let out = std::process::Command::new("udevadm")
                .args(["verify", "--no-style"])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .chain(String::from_utf8_lossy(&out.stdout).lines())
                .filter(|l| l.contains(".rules"))
                .filter(|l| !l.contains("Unknown group 'omnia-drv-"))
                .filter(|l| !l.ends_with("udev rules check failed."))
                .map(str::to_string)
                .collect()
        };
        for d in [driver(), spi(), port(), adapter()] {
            let path = dir.join(format!("70-{}.rules", d.slug()));
            std::fs::write(&path, d.udev_rule()).unwrap();
            let found = complaints(&path);
            assert!(found.is_empty(), "{}:\n{}", d.slug(), found.join("\n"));
        }
        // And the check is a check: a broken rule is caught.
        let broken = dir.join("70-broken.rules");
        std::fs::write(
            &broken,
            "SUBSYSTEM==\"tty\", KERNEL=\"ttyS1\" GROUP=\"x\"\n",
        )
        .unwrap();
        assert!(!complaints(&broken).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// systemd's own parser, on an instance of the template.
    #[test]
    fn systemd_accepts_the_units() {
        if std::process::Command::new("systemd-analyze")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!("omnia-driver-units-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut units = Vec::new();
        for (mut d, instance) in [
            (driver(), "dev-bus-usb-001-002"),
            (spi(), "dev-spidev0.0"),
            (port(), "dev-ttyS1"),
            (adapter(), "dev-ttyUSB0"),
        ] {
            d.exec = vec!["/bin/true".into()];
            d.test = vec!["/bin/true".into()];
            let service = dir.join(d.unit().replace("@.", &format!("@{instance}.")));
            std::fs::write(&service, d.render_service()).unwrap();
            let test = dir.join(d.test_unit().replace("@.", &format!("@{instance}.")));
            std::fs::write(&test, d.render_test()).unwrap();
            units.push(service);
            units.push(test);
        }
        for unit in &units {
            let out = std::process::Command::new("systemd-analyze")
                .args(["verify", "--man=no"])
                .arg(unit)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let complaints: Vec<&str> = stderr
                .lines()
                .filter(|l| l.contains("omnia-driver-"))
                .filter(|l| !l.contains("omnia-drivers.slice") && !l.contains(".device"))
                .collect();
            assert!(complaints.is_empty(), "{stderr}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
