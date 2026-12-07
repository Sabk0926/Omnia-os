//! Drivers a coding agent writes: rung 5 of the ladder, end to end.
//!
//! A device with no driver anywhere in the kernel shows up in `list_devices`
//! over `omni mcp`, and so does every serial port: a port always has a
//! driver, but whatever is on the other end of its wire may not. An agent
//! reads what the device is with `inspect_device` -- a USB device's
//! descriptors, an SPI chip's modalias and address, a port's UART -- read
//! from sysfs without touching the device, writes a driver, and hands it to
//! `propose_driver`. The proposal is checked and recorded, and waits. When a
//! person approves it (`omni approve`), the driver is built into a package
//! with its sandbox (see `omnia_forge::userspace`), installed, and its test is
//! run against the device inside that sandbox. A driver whose test fails is
//! removed again: as with everything else here, nothing is kept that did not
//! prove itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use omnia_audit::{Change, Event};
use omnia_core::{Error, Result};
use omnia_forge::userspace::{Target, UserspaceDriver};
use omnia_kernel::serial::{self, SerialPort};
use omnia_kernel::spi::{self, SpiDevice};
use omnia_kernel::usb::{class_name, UsbDevice};
use omnia_kernel::{Device, Lookup, ModuleIndex};
use serde_json::{json, Value};

use crate::args::Install;
use crate::ask::{self, Installed};
use crate::changes::{fail, ledger, ledger_error};
use crate::context::Context;

/// The plan kind a driver proposal is recorded with.
pub const KIND: &str = "userspace-driver";

pub fn is_driver_plan(plan: &Value) -> bool {
    plan["kind"].as_str() == Some(KIND)
}

/// What the ladder says a device needs, without doing any of it.
pub fn what_it_needs(device: &Device, index: &ModuleIndex) -> String {
    let Some(alias) = &device.modalias else {
        return "the kernel publishes no modalias for it".into();
    };
    if index.is_empty() {
        return "cannot tell: this machine has no module index".into();
    }
    match index.lookup(alias) {
        Lookup::Loadable(modules) => {
            return format!(
                "rung 1: {} claims it and is not loaded. A person can run: sudo omni fix {}",
                modules.join(", "),
                device.name
            )
        }
        Lookup::Builtin(module) => {
            return format!("{module} is built in and did not bind; this is not a driver to write")
        }
        Lookup::None => {}
    }
    if let Some(candidate) = index.id_candidates(alias).first() {
        return format!(
            "rung 3: {}. A person can run: sudo omni fix {}",
            candidate.describe(),
            device.name
        );
    }
    match device.subsystem.as_deref() {
        Some("usb" | "spi") => "rung 5: no driver for it exists in this kernel. Write a \
             userspace driver and propose it with propose_driver"
            .into(),
        _ => "no driver exists, and userspace drivers are written for USB, SPI and serial \
              devices so far"
            .into(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A USB device as `inspect_device` shows it.
pub fn usb_json(usb: &UsbDevice) -> Value {
    let d = &usb.descriptors.device;
    json!({
        "vendor": format!("{:04x}", d.vendor),
        "product": format!("{:04x}", d.product),
        "manufacturer_string": usb.manufacturer,
        "product_string": usb.product,
        "usb_version": format!("{:x}.{:02x}", d.usb >> 8, d.usb & 0xff),
        "device_class": format!("{:02x} ({})", d.class, class_name(d.class)),
        "max_packet_size_ep0": d.max_packet0,
        "node": usb.node(),
        "configurations": usb.descriptors.configurations.iter().map(|c| json!({
            "value": c.value,
            "max_power_ma": c.max_power_ma,
            "interfaces": c.interfaces.iter().map(|i| json!({
                "number": i.number,
                "alternate": i.alternate,
                "class": format!("{:02x} ({})", i.class, class_name(i.class)),
                "subclass": format!("{:02x}", i.subclass),
                "protocol": format!("{:02x}", i.protocol),
                "endpoints": i.endpoints.iter().map(|e| json!({
                    "address": format!("0x{:02x}", e.address),
                    "direction": e.direction(),
                    "transfer": e.transfer(),
                    "max_packet": e.max_packet,
                    "interval": e.interval,
                })).collect::<Vec<_>>(),
                "class_descriptors": i.extra.iter().map(|x| hex(x)).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// The kernel's names for the UARTs the 8250 driver finds, by type number.
fn uart_name(kind: u32) -> String {
    match kind {
        1 => "8250".into(),
        2 => "16450".into(),
        3 => "16550".into(),
        4 => "16550A".into(),
        5 => "Cirrus".into(),
        6 => "ST16650".into(),
        7 => "ST16650V2".into(),
        8 => "TI16750".into(),
        other => format!("type {other}"),
    }
}

/// A serial port as `list_devices` and `inspect_device` show it.
pub fn serial_json(port: &SerialPort) -> Value {
    json!({
        "name": port.name,
        "node": port.node(),
        "driver": port.driver,
        "uart": port.uart_type.map(uart_name),
        "usb_adapter": port.usb.as_ref().map(|usb| json!({
            "vendor": format!("{:04x}", usb.vendor),
            "product": format!("{:04x}", usb.product),
            "product_string": usb.product_name,
        })),
        "console": port.console,
        "offer": match port_refusal(port) {
            Some(why) => format!("not offered: {why}"),
            None => format!(
                "propose_driver with device \"{}\" writes a driver for whatever is on this port",
                port.name
            ),
        },
    })
}

/// The processes that have this node open, as `pid N (name)`.
fn holders(node: &Path) -> Vec<String> {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut held = Vec::new();
    for entry in procs.flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == node))
        {
            let name = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            held.push(format!("pid {pid} ({})", name.trim()));
        }
    }
    held
}

/// Why a port may not be given a driver, if it may not.
fn port_refusal(port: &SerialPort) -> Option<String> {
    if !port.present() {
        return Some(format!("{} is a slot no UART answered at", port.name));
    }
    if port.console {
        return Some(format!("the kernel's console is on {}", port.name));
    }
    let held = holders(&port.node());
    (!held.is_empty()).then(|| format!("{} is open by {}", port.name, held.join(", ")))
}

/// `list_devices`: the devices with no driver, and what each needs, and the
/// serial ports.
pub fn list_devices(sys_root: &Path, index: &ModuleIndex) -> Value {
    let devices: Vec<Value> = omnia_kernel::enumerate(sys_root)
        .iter()
        .filter(|d| d.needs_a_driver())
        .map(|d| {
            json!({
                "name": d.name,
                "bus": d.subsystem,
                "id": d.id_pair(),
                "description": d.describe(),
                "needs": what_it_needs(d, index),
            })
        })
        .collect();
    let ports: Vec<Value> = serial::list(sys_root).iter().map(serial_json).collect();
    json!({ "unclaimed": devices, "serial_ports": ports })
}

/// `inspect_device`: one device or port in full.
pub fn inspect(
    sys_root: &Path,
    index: &ModuleIndex,
    name: &str,
) -> std::result::Result<Value, String> {
    if let Some(port) = serial::get(sys_root, name) {
        let mut out = serial_json(&port);
        out["how_a_driver_reaches_it"] = json!(format!(
            "A userspace driver gets {} (its path is in $OMNIA_DEVICE) and nothing else in \
             /dev, and the port's group is its alone while it is installed. Set the line up \
             with termios first (for example: stty -F \"$OMNIA_DEVICE\" raw -echo clocal \
             9600), then read and write. A driver is started as a session leader, so the \
             port becomes its controlling terminal unless it is opened with O_NOCTTY; a \
             process that reads it from another process group is then stopped by SIGTTIN \
             (from a shell, use timeout --foreground, not timeout). It runs as its own \
             unprivileged user with no network; it can write only $STATE_DIRECTORY. Its test runs the same way, against \
             the port, when a person approves it.",
            port.node().display()
        ));
        return Ok(out);
    }
    let devices = omnia_kernel::enumerate(sys_root);
    let device = devices
        .iter()
        .find(|d| d.name == name)
        .ok_or_else(|| format!("no device called {name:?}; list_devices names them"))?;
    let mut out = json!({
        "name": device.name,
        "bus": device.subsystem,
        "driver": device.driver,
        "modalias": device.properties.get("MODALIAS"),
        "description": device.describe(),
        "needs": if device.needs_a_driver() { what_it_needs(device, index) } else { "nothing: it has a driver, or needs none".into() },
        "uevent": device.properties,
    });
    if let Some(usb) = UsbDevice::of(device) {
        out["usb"] = usb_json(&usb);
        out["how_a_driver_reaches_it"] = json!(format!(
            "A userspace driver gets the device's usbfs node, {} (its path is in \
             $OMNIA_DEVICE), and nothing else in /dev. It talks to the device with read(), \
             write() and the USBDEVFS_* ioctls (claim the interface, then bulk, interrupt and \
             control transfers). It runs as its own unprivileged user with no network; it can \
             write only $STATE_DIRECTORY. Its test runs the same way, against the device, \
             when a person approves it.",
            usb.node().display()
        ));
    } else if let Some(chip) = SpiDevice::of(device) {
        let (bus, chip_select) = chip.address().unzip();
        out["spi"] = json!({
            "modalias": chip.modalias,
            "bus": bus,
            "chip_select": chip_select,
            "node": chip.node(),
        });
        out["how_a_driver_reaches_it"] = json!(format!(
            "When the driver is installed the chip is bound to spidev, and a userspace driver \
             gets {} (its path is in $OMNIA_DEVICE) and nothing else in /dev. It sets the mode, \
             word size and clock with the SPI_IOC_WR_* ioctls and transfers with \
             SPI_IOC_MESSAGE (full duplex) or read() and write() (half duplex). The chip's \
             datasheet says what to send. It runs as its own unprivileged user with no \
             network; it can write only $STATE_DIRECTORY. Its test runs the same way, against \
             the chip, when a person approves it.",
            chip.node().display()
        ));
    }
    Ok(out)
}

/// Read a `propose_driver` call into a driver, checked against this
/// machine: the device is there and has no driver (or is a free serial
/// port), and is of a kind a userspace driver can have. Also returns the
/// device's name and the nodes the driver would get.
pub fn proposal(
    sys_root: &Path,
    args: &Value,
) -> std::result::Result<(UserspaceDriver, String, Vec<PathBuf>), String> {
    let name = args["device"]
        .as_str()
        .ok_or("device is required: the name list_devices gave it")?;
    let (target, nodes) = match serial::get(sys_root, name) {
        Some(port) => {
            let ports = match &port.usb {
                Some(usb) if port.is_usb_adapter() => {
                    serial::find_usb(sys_root, usb.vendor, usb.product)
                }
                _ => vec![port.clone()],
            };
            for port in &ports {
                if let Some(why) = port_refusal(port) {
                    return Err(format!("{why}, so no driver can have it"));
                }
            }
            let target = match &port.usb {
                Some(usb) if port.is_usb_adapter() => Target::SerialUsb {
                    vendor: usb.vendor,
                    product: usb.product,
                },
                _ => Target::SerialPort {
                    port: name.to_string(),
                },
            };
            (target, ports.iter().map(SerialPort::node).collect())
        }
        None => {
            let device = omnia_kernel::enumerate(sys_root)
                .into_iter()
                .find(|d| d.name == name)
                .ok_or_else(|| format!("no device called {name:?}; list_devices names them"))?;
            if !device.needs_a_driver() {
                return Err(format!(
                    "{name} has a driver already, or needs none; there is nothing to write"
                ));
            }
            if let Some(usb) = UsbDevice::of(&device) {
                let (vendor, product) = usb.id();
                (Target::Usb { vendor, product }, vec![usb.node()])
            } else if let Some(chip) = SpiDevice::of(&device) {
                let node = chip.node();
                (
                    Target::Spi {
                        modalias: chip.modalias,
                    },
                    vec![node],
                )
            } else {
                return Err(format!(
                    "{name} is on {}; userspace drivers are written for USB, SPI and serial \
                     devices so far",
                    device.subsystem.as_deref().unwrap_or("an unknown bus")
                ));
            }
        }
    };
    let strings = |key: &str| -> std::result::Result<Vec<String>, String> {
        args[key]
            .as_array()
            .ok_or(format!(
                "{key} is required: a program and its arguments, as strings"
            ))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or(format!("{key}: every item must be a string"))
            })
            .collect()
    };
    let files: BTreeMap<String, String> = args["files"]
        .as_object()
        .ok_or("files is required: {\"path\": \"contents\"}, relative to the driver's directory")?
        .iter()
        .map(|(path, content)| {
            content
                .as_str()
                .map(|c| (path.clone(), c.to_string()))
                .ok_or(format!("files: {path} must be text"))
        })
        .collect::<std::result::Result<_, _>>()?;
    let driver = UserspaceDriver {
        target,
        summary: args["summary"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string(),
        version: args["version"].as_str().unwrap_or("0.1.0").to_string(),
        files,
        exec: strings("exec")?,
        test: strings("test")?,
    };
    driver.check()?;
    for argv in [&driver.exec, &driver.test] {
        let program = &argv[0];
        if program.starts_with('/') {
            let runnable = std::fs::metadata(program).is_ok_and(|m| {
                use std::os::unix::fs::PermissionsExt as _;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            });
            if !runnable {
                return Err(format!("{program} is not a program on this machine"));
            }
        }
    }
    Ok((driver, name.to_string(), nodes))
}

/// The plan as the ledger keeps it.
pub fn plan_json(driver: &UserspaceDriver, device: &str) -> Value {
    let mut plan = json!({
        "kind": KIND,
        "device": device,
        "summary": driver.summary,
        "version": driver.version,
        "files": driver.files,
        "exec": driver.exec,
        "test": driver.test,
    });
    let ids = |plan: &mut Value, bus: &str, vendor: &u16, product: &u16| {
        plan["bus"] = json!(bus);
        plan["vendor"] = json!(format!("{vendor:04x}"));
        plan["product"] = json!(format!("{product:04x}"));
    };
    match &driver.target {
        Target::Usb { vendor, product } => ids(&mut plan, "usb", vendor, product),
        Target::SerialUsb { vendor, product } => ids(&mut plan, "usb-serial", vendor, product),
        Target::Spi { modalias } => {
            plan["bus"] = json!("spi");
            plan["modalias"] = json!(modalias);
        }
        Target::SerialPort { port } => {
            plan["bus"] = json!("serial");
            plan["port"] = json!(port);
        }
    }
    plan
}

/// The device a recorded plan is for. Plans recorded before there was more
/// than USB carry no `bus`.
fn target_from_plan(plan: &Value) -> std::result::Result<Target, String> {
    let id = |key: &str| {
        plan[key]
            .as_str()
            .and_then(|v| u16::from_str_radix(v, 16).ok())
            .ok_or(format!("the plan's {key} is unreadable"))
    };
    let text = |key: &str| {
        plan[key]
            .as_str()
            .map(str::to_string)
            .ok_or(format!("the plan's {key} is missing"))
    };
    match plan["bus"].as_str().unwrap_or("usb") {
        "usb" => Ok(Target::Usb {
            vendor: id("vendor")?,
            product: id("product")?,
        }),
        "usb-serial" => Ok(Target::SerialUsb {
            vendor: id("vendor")?,
            product: id("product")?,
        }),
        "spi" => Ok(Target::Spi {
            modalias: text("modalias")?,
        }),
        "serial" => Ok(Target::SerialPort {
            port: text("port")?,
        }),
        other => Err(format!("the plan's bus {other:?} is not one Omnia drives")),
    }
}

pub fn from_plan(plan: &Value) -> std::result::Result<UserspaceDriver, String> {
    let strings = |key: &str| -> Vec<String> {
        plan[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let driver = UserspaceDriver {
        target: target_from_plan(plan)?,
        summary: plan["summary"].as_str().unwrap_or_default().to_string(),
        version: plan["version"].as_str().unwrap_or("0.1.0").to_string(),
        files: serde_json::from_value(plan["files"].clone()).map_err(|e| e.to_string())?,
        exec: strings("exec"),
        test: strings("test"),
    };
    driver.check()?;
    Ok(driver)
}

pub fn reach_text(driver: &UserspaceDriver) -> String {
    format!(
        "{} alone, through {}; no network, no privileges; writes only its state directory; \
         runs as {}",
        driver.target.describe(),
        driver.target.node_text(),
        driver.user()
    )
}

pub fn summary(plan: &Value) -> String {
    let words = |key: &str| {
        plan[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default()
    };
    format!(
        "userspace driver for {} ({} files): runs `{}`, proves itself with `{}`",
        target_from_plan(plan)
            .map(|t| t.describe())
            .unwrap_or_else(|_| "an unreadable device".into()),
        plan["files"].as_object().map_or(0, |f| f.len()),
        words("exec"),
        words("test"),
    )
}

/// The nodes a driver for this target gets on this machine, as sysfs shows
/// them now. An SPI chip's node is made only once its driver's rule has
/// bound it to spidev.
fn nodes(sys_root: &Path, target: &Target) -> Vec<PathBuf> {
    match target {
        Target::Usb { vendor, product } => omnia_kernel::usb::find(sys_root, *vendor, *product)
            .iter()
            .map(UsbDevice::node)
            .collect(),
        Target::Spi { modalias } => spi::find(sys_root, modalias)
            .iter()
            .map(SpiDevice::node)
            .collect(),
        Target::SerialPort { port } => serial::get(sys_root, port)
            .filter(SerialPort::present)
            .map(|p| p.node())
            .into_iter()
            .collect(),
        Target::SerialUsb { vendor, product } => serial::find_usb(sys_root, *vendor, *product)
            .iter()
            .map(SerialPort::node)
            .collect(),
    }
}

fn systemctl(args: &[&str]) -> std::result::Result<(), String> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn journal(unit: &str) -> String {
    Command::new("journalctl")
        .args(["--no-pager", "-o", "cat", "-n", "8", "-u", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `omni approve` for a driver: build, install, prove on the device, start.
pub fn apply(change: &Change, approver: &str, context: &Context, json: bool) -> Result<i32> {
    let id = change.id.as_str();
    let ledger = ledger();
    let driver = from_plan(&change.plan)
        .map_err(|e| Error::config(format!("change {id} no longer passes its checks: {e}")))?;
    let sys_root = Path::new(omnia_kernel::device::SYS_ROOT);

    // The device has to be here: a driver is proven on it or not kept.
    let nodes = nodes(sys_root, &driver.target);
    if nodes.is_empty() {
        return Err(Error::config_detail(
            format!(
                "{} is not here, so its driver cannot be tested",
                driver.target.describe()
            ),
            format!("connect it and approve again: sudo omni approve {id}"),
        ));
    }

    ledger
        .record(
            id,
            Event::Approved {
                approver: approver.to_string(),
                via: "terminal".into(),
            },
        )
        .map_err(ledger_error)?;

    let workdir = context.build_dir().join(format!("driver-{id}"));
    let _ = std::fs::remove_dir_all(&workdir);
    std::fs::create_dir_all(&workdir)
        .map_err(|e| Error::io(format!("cannot create {}", workdir.display()), e))?;
    let deb = match driver.package_spec().build(&workdir) {
        Ok(deb) => deb,
        Err(e) => {
            fail(&ledger, id, "package", &e.to_string());
            return Err(Error::config(e.to_string()));
        }
    };
    match ask::install(&deb, Install::Always) {
        Ok(Installed::Yes) => {}
        Ok(Installed::Skipped(reason)) => {
            fail(&ledger, id, "install", &reason);
            return Err(Error::config(reason));
        }
        Err(e) => {
            fail(&ledger, id, "install", &e.to_string());
            return Err(e);
        }
    }

    let remove = |stage: &str, why: String| {
        let _ = Command::new("dpkg")
            .args(["--purge", &driver.package()])
            .output();
        fail(&ledger, id, stage, &why);
        Err(Error::config_detail(
            format!("the driver's test did not pass, so it was removed again: {why}"),
            "nothing that did not pass is kept",
        ))
    };

    // The package's postinst asked udev to give the node to the driver's
    // group (for an SPI chip, first to bind it to spidev, which makes the
    // node) and to tell systemd about the device. All of that happens in
    // udev's own time; the test must not open the node before it has.
    let _ = Command::new("udevadm")
        .args(["settle", "--timeout=30"])
        .status();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !nodes.iter().all(|node| node.exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    if let Some(missing) = nodes.iter().find(|node| !node.exists()) {
        return remove(
            "prove",
            format!(
                "{} never appeared after it was installed",
                missing.display()
            ),
        );
    }

    // Proven on every device it drives, in its own sandbox, or removed.
    let mut proven = Vec::new();
    for node in &nodes {
        let instance = UserspaceDriver::instance(node);
        let test = driver
            .test_unit()
            .replace("@.service", &format!("@{instance}.service"));
        if let Err(e) = systemctl(&["start", &test]) {
            return remove(
                "prove",
                format!(
                    "its test failed on {}: {e}\n{}",
                    node.display(),
                    journal(&test)
                ),
            );
        }
        let service = driver
            .unit()
            .replace("@.service", &format!("@{instance}.service"));
        if let Err(e) = systemctl(&["start", &service]) {
            fail(&ledger, id, "start", &e);
            return Err(Error::config(format!("{service} would not start: {e}")));
        }
        proven.push(node.display().to_string());
    }

    ledger
        .record(
            id,
            Event::Applied {
                package: driver.package(),
                version: driver.version.clone(),
            },
        )
        .map_err(ledger_error)?;
    if json {
        println!(
            "{}",
            json!({
                "change": id, "state": "applied", "package": driver.package(),
                "proven_on": proven, "runs_as": driver.user(),
            })
        );
    } else {
        println!(
            "\napproved and applied: {} {}\nits test passed on {}, and it runs as {} with that \
             device and nothing else.",
            driver.package(),
            driver.version,
            proven.join(", "),
            driver.user()
        );
        println!("to undo it:  sudo omni undo {id}");
    }
    Ok(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A /sys with the emulated CCID reader on it, unclaimed.
    pub(crate) fn sys_with_a_reader(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("omnia-drivers-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let device = root.join("devices/pci0000:00/0000:00:04.0/usb1/1-1");
        let interface = device.join("1-1:1.0");
        std::fs::create_dir_all(&interface).unwrap();
        std::fs::write(device.join("descriptors"), omnia_kernel_fixture()).unwrap();
        std::fs::write(device.join("busnum"), "1\n").unwrap();
        std::fs::write(device.join("devnum"), "2\n").unwrap();
        std::fs::write(device.join("product"), "QEMU USB CCID\n").unwrap();
        std::fs::write(
            interface.join("modalias"),
            "usb:v08E6p4433d0100dc00dsc00dp00ic0Bisc00ip00in00\n",
        )
        .unwrap();
        std::fs::write(
            interface.join("uevent"),
            "DEVTYPE=usb_interface\nMODALIAS=usb:v08E6p4433d0100dc00dsc00dp00ic0Bisc00ip00in00\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("bus/usb")).unwrap();
        std::os::unix::fs::symlink(root.join("bus/usb"), interface.join("subsystem")).unwrap();
        std::fs::create_dir_all(root.join("bus/usb/devices")).unwrap();
        std::os::unix::fs::symlink(&device, root.join("bus/usb/devices/1-1")).unwrap();
        root
    }

    fn omnia_kernel_fixture() -> Vec<u8> {
        let mut bytes = vec![
            18, 1, 0x10, 0x01, 0, 0, 0, 64, 0xe6, 0x08, 0x33, 0x44, 0x00, 0x01, 1, 2, 3, 1, 9, 2,
            39, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 3, 0x0b, 0, 0, 0,
        ];
        bytes.extend([
            7, 5, 0x81, 3, 8, 0, 0xff, 7, 5, 0x02, 2, 64, 0, 0, 7, 5, 0x83, 2, 64, 0, 0,
        ]);
        bytes
    }

    fn index(lines: &str, tag: &str) -> ModuleIndex {
        let dir =
            std::env::temp_dir().join(format!("omnia-drivers-index-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("modules.alias"), lines).unwrap();
        ModuleIndex::load(&dir)
    }

    fn proposal_args() -> Value {
        json!({
            "device": "1-1:1.0",
            "summary": "Reports the reader's descriptor",
            "files": { "ccid.sh": "#!/bin/sh\nod -An -tx1 -N18 \"$OMNIA_DEVICE\"\n" },
            "exec": ["./ccid.sh"],
            "test": ["./ccid.sh"],
        })
    }

    #[test]
    fn an_unclaimed_reader_is_listed_as_a_rung_five_job() {
        let root = sys_with_a_reader("list");
        let index = index(
            "alias usb:v1234p5678d*dc*dsc*dp*ic*isc*ip*in* other\n",
            "list",
        );
        let listed = list_devices(&root, &index);
        let devices = listed["unclaimed"].as_array().unwrap();
        assert_eq!(devices.len(), 1, "{listed}");
        assert_eq!(devices[0]["name"], "1-1:1.0");
        assert!(devices[0]["needs"]
            .as_str()
            .unwrap()
            .contains("propose_driver"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn inspecting_it_shows_its_endpoints_and_its_node() {
        let root = sys_with_a_reader("inspect");
        let index = index("", "inspect");
        let shown = inspect(&root, &index, "1-1:1.0").unwrap();
        assert_eq!(shown["usb"]["vendor"], "08e6");
        assert_eq!(shown["usb"]["node"], "/dev/bus/usb/001/002");
        let endpoints = &shown["usb"]["configurations"][0]["interfaces"][0]["endpoints"];
        assert_eq!(endpoints[1]["transfer"], "bulk");
        assert_eq!(endpoints[1]["direction"], "out");
        assert!(shown["how_a_driver_reaches_it"]
            .as_str()
            .unwrap()
            .contains("$OMNIA_DEVICE"));
        assert!(inspect(&root, &index, "nope").is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_proposal_is_read_checked_and_kept_in_the_plan() {
        let root = sys_with_a_reader("propose");
        let (driver, device, nodes) = proposal(&root, &proposal_args()).unwrap();
        assert_eq!(driver.package(), "omnia-driver-usb-08e6-4433");
        assert_eq!(nodes, [Path::new("/dev/bus/usb/001/002")]);
        let plan = plan_json(&driver, &device);
        assert_eq!(plan["bus"], "usb");
        assert!(is_driver_plan(&plan));
        assert_eq!(from_plan(&plan).unwrap(), driver);
        assert!(summary(&plan).contains("USB 08e6:4433"));

        let mut bad = proposal_args();
        bad["exec"] = json!(["/no/such/program"]);
        assert!(proposal(&root, &bad).unwrap_err().contains("not a program"));
        let mut bad = proposal_args();
        bad["device"] = json!("9-9");
        assert!(proposal(&root, &bad).is_err());
        let mut bad = proposal_args();
        bad["files"] = json!({ "../x": "#!/bin/sh\n" });
        assert!(proposal(&root, &bad).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A /sys with an SPI chip no driver knows.
    fn sys_with_a_chip(tag: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("omnia-drivers-spi-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chip = root.join("devices/pci0000:00/0000:00:1e.2/spi_master/spi0/spi0.0");
        std::fs::create_dir_all(&chip).unwrap();
        std::fs::write(chip.join("modalias"), "spi:bme280\n").unwrap();
        std::fs::write(chip.join("uevent"), "MODALIAS=spi:bme280\n").unwrap();
        std::fs::create_dir_all(root.join("bus/spi/devices")).unwrap();
        std::os::unix::fs::symlink(root.join("bus/spi"), chip.join("subsystem")).unwrap();
        std::os::unix::fs::symlink(&chip, root.join("bus/spi/devices/spi0.0")).unwrap();
        root
    }

    /// A /sys with ttyS0 (the console), ttyS1 (free), a reserved slot
    /// nothing answered at, and an FTDI adapter's port.
    fn sys_with_ports(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::symlink;
        let root =
            std::env::temp_dir().join(format!("omnia-drivers-tty-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let class = root.join("class/tty");
        std::fs::create_dir_all(&class).unwrap();
        for (name, hw, kind) in [
            ("ttyS0", "devices/pnp0/00:04", "4"),
            ("ttyS1", "devices/pnp0/00:05", "4"),
            ("ttyS2", "devices/platform/serial8250", "0"),
        ] {
            let dir = root.join("devices/virtual/tty").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
            std::fs::create_dir_all(root.join(hw)).unwrap();
            symlink(root.join(hw), dir.join("device")).unwrap();
            symlink(&dir, class.join(name)).unwrap();
        }
        let console = root.join("devices/virtual/tty/console");
        std::fs::create_dir_all(&console).unwrap();
        std::fs::write(console.join("active"), "tty0 ttyS0\n").unwrap();
        symlink(&console, class.join("console")).unwrap();
        let adapter = root.join("devices/pci0000:00/0000:00:14.0/usb1/1-2");
        let port = adapter.join("1-2:1.0/ttyUSB0");
        std::fs::create_dir_all(port.join("tty/ttyUSB0")).unwrap();
        std::fs::write(adapter.join("idVendor"), "0403\n").unwrap();
        std::fs::write(adapter.join("idProduct"), "6001\n").unwrap();
        symlink(&port, port.join("tty/ttyUSB0/device")).unwrap();
        symlink(port.join("tty/ttyUSB0"), class.join("ttyUSB0")).unwrap();
        root
    }

    fn args_for(device: &str) -> Value {
        json!({
            "device": device,
            "summary": "Keeps what the device last said",
            "files": { "d.sh": "#!/bin/sh\nexec cat \"$OMNIA_DEVICE\"\n" },
            "exec": ["./d.sh"],
            "test": ["./d.sh"],
        })
    }

    #[test]
    fn an_spi_chip_with_no_driver_is_listed_inspected_and_proposed() {
        let root = sys_with_a_chip("chip");
        let index = index(
            "alias usb:v1234p5678d*dc*dsc*dp*ic*isc*ip*in* other\n",
            "chip",
        );
        let listed = list_devices(&root, &index);
        let devices = listed["unclaimed"].as_array().unwrap();
        assert_eq!(devices.len(), 1, "{listed}");
        assert_eq!(devices[0]["name"], "spi0.0");
        assert!(devices[0]["needs"]
            .as_str()
            .unwrap()
            .contains("propose_driver"));

        let shown = inspect(&root, &index, "spi0.0").unwrap();
        assert_eq!(shown["spi"]["modalias"], "spi:bme280");
        assert_eq!(shown["spi"]["bus"], 0);
        assert_eq!(shown["spi"]["node"], "/dev/spidev0.0");
        assert!(shown["how_a_driver_reaches_it"]
            .as_str()
            .unwrap()
            .contains("SPI_IOC_MESSAGE"));

        let (driver, device, nodes) = proposal(&root, &args_for("spi0.0")).unwrap();
        assert_eq!(
            driver.target,
            Target::Spi {
                modalias: "spi:bme280".into()
            }
        );
        assert_eq!(driver.package(), "omnia-driver-spi-bme280");
        assert_eq!(nodes, [Path::new("/dev/spidev0.0")]);
        let plan = plan_json(&driver, &device);
        assert_eq!(plan["bus"], "spi");
        assert_eq!(from_plan(&plan).unwrap(), driver);
        assert!(summary(&plan).contains("SPI device spi:bme280"));
        assert!(reach_text(&driver).contains("spidev node"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn serial_ports_are_offered_except_the_console() {
        let root = sys_with_ports("list");
        let listed = list_devices(&root, &index("", "ports"));
        let ports = listed["serial_ports"].as_array().unwrap();
        let names: Vec<&str> = ports.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["ttyS0", "ttyS1", "ttyUSB0"], "{listed}");
        assert!(ports[0]["offer"]
            .as_str()
            .unwrap()
            .starts_with("not offered: the kernel's console"));
        assert!(ports[1]["offer"]
            .as_str()
            .unwrap()
            .contains("propose_driver"));
        assert_eq!(ports[1]["uart"], "16550A");
        assert_eq!(ports[2]["usb_adapter"]["vendor"], "0403");

        let shown = inspect(&root, &index("", "ports2"), "ttyS1").unwrap();
        let how = shown["how_a_driver_reaches_it"].as_str().unwrap();
        assert!(how.contains("stty") && how.contains("O_NOCTTY"), "{how}");

        let err = proposal(&root, &args_for("ttyS0")).unwrap_err();
        assert!(err.contains("console"), "{err}");
        let err = proposal(&root, &args_for("ttyS2")).unwrap_err();
        assert!(err.contains("no UART answered"), "{err}");

        let (driver, device, nodes) = proposal(&root, &args_for("ttyS1")).unwrap();
        assert_eq!(
            driver.target,
            Target::SerialPort {
                port: "ttyS1".into()
            }
        );
        assert_eq!(nodes, [Path::new("/dev/ttyS1")]);
        let plan = plan_json(&driver, &device);
        assert_eq!(
            (plan["bus"].as_str(), plan["port"].as_str()),
            (Some("serial"), Some("ttyS1"))
        );
        assert_eq!(from_plan(&plan).unwrap(), driver);

        // An adapter's port is known by the adapter, whatever it is numbered.
        let (driver, device, nodes) = proposal(&root, &args_for("ttyUSB0")).unwrap();
        assert_eq!(
            driver.target,
            Target::SerialUsb {
                vendor: 0x0403,
                product: 0x6001
            }
        );
        assert_eq!(nodes, [Path::new("/dev/ttyUSB0")]);
        let plan = plan_json(&driver, &device);
        assert_eq!(plan["bus"], "usb-serial");
        assert_eq!(from_plan(&plan).unwrap(), driver);
        assert!(summary(&plan).contains("USB serial adapter 0403:6001"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_plan_from_before_there_was_more_than_usb_still_reads() {
        let mut plan = plan_json(
            &UserspaceDriver {
                target: Target::Usb {
                    vendor: 0x08e6,
                    product: 0x4433,
                },
                summary: "x".into(),
                version: "0.1.0".into(),
                files: BTreeMap::from([("d.sh".into(), "#!/bin/sh\n".into())]),
                exec: vec!["./d.sh".into()],
                test: vec!["./d.sh".into()],
            },
            "1-1:1.0",
        );
        plan.as_object_mut().unwrap().remove("bus");
        assert_eq!(
            from_plan(&plan).unwrap().target,
            Target::Usb {
                vendor: 0x08e6,
                product: 0x4433
            }
        );
        plan["bus"] = json!("i2c");
        assert!(from_plan(&plan).is_err());
    }

    #[test]
    fn a_node_someone_has_open_is_seen_to_be_held() {
        let path = std::env::temp_dir().join(format!("omnia-held-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        let held = holders(&path);
        assert!(held.is_empty(), "{held:?}");
        let file = std::fs::File::open(&path).unwrap();
        let held = holders(&path);
        assert!(
            held.iter()
                .any(|h| h.starts_with(&format!("pid {} ", std::process::id()))),
            "{held:?}"
        );
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }
}
