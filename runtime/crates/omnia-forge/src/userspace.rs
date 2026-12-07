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
//! USB only for now. I2C, SPI and serial devices can be driven the same way
//! and will follow; a kernel module (rung 6) is not this.

use std::collections::BTreeMap;
use std::path::Path;

use omnia_agent::unit::SYSTEM_FILES;

use crate::package::PackageSpec;

pub const SLICE: &str = "omnia-drivers.slice";
const MAX_FILES: usize = 50;
const MAX_FILE: usize = 256 << 10;
const MAX_TOTAL: usize = 1 << 20;

/// What an agent proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserspaceDriver {
    pub vendor: u16,
    pub product: u16,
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
        format!("usb-{:04x}-{:04x}", self.vendor, self.product)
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
                "Description=Omnia userspace driver for USB {:04x}:{:04x}{}: {} (%f)",
                self.vendor,
                self.product,
                if test { ", its test" } else { "" },
                self.summary.trim()
            ),
            "Documentation=man:omni(1)".into(),
            // Stops when the device goes away.
            "BindsTo=%i.device".into(),
            "After=%i.device".into(),
            String::new(),
            "[Service]".into(),
        ];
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
            "# in. The cgroup allows USB device nodes as a class; this is the only one".into(),
            "# that exists where it can look, and udev gave it to this driver's group.".into(),
            "PrivateDevices=yes".into(),
            "BindPaths=%f".into(),
            "DeviceAllow=char-usb_device rw".into(),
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
            // ioctl is in @system-service: it is how usbfs is driven.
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
        format!(
            "# Generated by Omnia: USB {v:04x}:{p:04x} is driven by {package}.\n\
             ACTION==\"add|change\", SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", \
             ATTR{{idVendor}}==\"{v:04x}\", ATTR{{idProduct}}==\"{p:04x}\", \
             GROUP=\"{group}\", MODE=\"0660\", TAG+=\"systemd\", \
             ENV{{SYSTEMD_WANTS}}+=\"omnia-driver-{slug}@dev-bus-usb-$env{{BUSNUM}}-$env{{DEVNUM}}.service\"\n",
            v = self.vendor,
            p = self.product,
            package = self.package(),
            group = self.group(),
            slug = self.slug(),
        )
    }

    fn scripts(&self) -> Vec<(String, String)> {
        let slug = self.slug();
        let trigger = format!(
            "udevadm trigger --action=add --subsystem-match=usb \
             --attr-match=idVendor={:04x} --attr-match=idProduct={:04x} || true",
            self.vendor, self.product
        );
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
                     find /dev/bus/usb -group '{group}' -exec chgrp root {{}} + 2>/dev/null || true\n\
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
                    group = self.group()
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
                "# The group udev gives USB {:04x}:{:04x}'s node to.\ng {} -\n",
                self.vendor,
                self.product,
                self.group()
            ),
        ));
        PackageSpec {
            name: self.package(),
            version: self.version.clone(),
            description: format!(
                "Omnia userspace driver for USB {:04x}:{:04x}: {}",
                self.vendor,
                self.product,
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
            vendor: 0x08e6,
            product: 0x4433,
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
        let mut d = driver();
        d.exec = vec!["/bin/true".into()];
        d.test = vec!["/bin/true".into()];
        let service = dir.join("omnia-driver-usb-08e6-4433@dev-bus-usb-001-002.service");
        std::fs::write(&service, d.render_service()).unwrap();
        let test = dir.join("omnia-driver-usb-08e6-4433-test@dev-bus-usb-001-002.service");
        std::fs::write(&test, d.render_test()).unwrap();
        for unit in [&service, &test] {
            let out = std::process::Command::new("systemd-analyze")
                .args(["verify", "--man=no"])
                .arg(unit)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let complaints: Vec<&str> = stderr
                .lines()
                .filter(|l| l.contains("omnia-driver-usb-08e6-4433"))
                .filter(|l| !l.contains("omnia-drivers.slice") && !l.contains(".device"))
                .collect();
            assert!(complaints.is_empty(), "{stderr}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
