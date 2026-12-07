//! Drivers a coding agent writes: rung 5 of the ladder, end to end.
//!
//! A device with no driver anywhere in the kernel shows up in `list_devices`
//! over `omni mcp`. An agent reads what the device is with `inspect_device`
//! -- its USB descriptors, interfaces and endpoints, read from sysfs without
//! touching the device -- writes a driver, and hands it to `propose_driver`.
//! The proposal is checked and recorded, and waits. When a person approves
//! it (`omni approve`), the driver is built into a package with its sandbox
//! (see `omnia_forge::userspace`), installed, and its test is run against the
//! device inside that sandbox. A driver whose test fails is removed again:
//! as with everything else here, nothing is kept that did not prove itself.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use omnia_audit::{Change, Event};
use omnia_core::{Error, Result};
use omnia_forge::userspace::UserspaceDriver;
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
    if device.subsystem.as_deref() == Some("usb") {
        "rung 5: no driver for it exists in this kernel. Write a userspace driver and \
         propose it with propose_driver"
            .into()
    } else {
        "no driver exists, and userspace drivers are written for USB devices so far".into()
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

/// `list_devices`: the devices with no driver, and what each needs.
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
    json!({ "unclaimed": devices })
}

/// `inspect_device`: one device in full.
pub fn inspect(
    sys_root: &Path,
    index: &ModuleIndex,
    name: &str,
) -> std::result::Result<Value, String> {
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
    }
    Ok(out)
}

/// Read a `propose_driver` call into a driver, checked against this
/// machine: the device is there, has no driver, and is on USB.
pub fn proposal(
    sys_root: &Path,
    args: &Value,
) -> std::result::Result<(UserspaceDriver, Device, UsbDevice), String> {
    let name = args["device"]
        .as_str()
        .ok_or("device is required: the name list_devices gave it")?;
    let devices = omnia_kernel::enumerate(sys_root);
    let device = devices
        .into_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| format!("no device called {name:?}; list_devices names them"))?;
    if !device.needs_a_driver() {
        return Err(format!(
            "{name} has a driver already, or needs none; there is nothing to write"
        ));
    }
    let usb = UsbDevice::of(&device).ok_or_else(|| {
        format!("{name} is not a USB device; userspace drivers are for USB so far")
    })?;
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
    let (vendor, product) = usb.id();
    let driver = UserspaceDriver {
        vendor,
        product,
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
    Ok((driver, device, usb))
}

/// The plan as the ledger keeps it.
pub fn plan_json(driver: &UserspaceDriver, device: &Device) -> Value {
    json!({
        "kind": KIND,
        "device": device.name,
        "vendor": format!("{:04x}", driver.vendor),
        "product": format!("{:04x}", driver.product),
        "summary": driver.summary,
        "version": driver.version,
        "files": driver.files,
        "exec": driver.exec,
        "test": driver.test,
    })
}

pub fn from_plan(plan: &Value) -> std::result::Result<UserspaceDriver, String> {
    let id = |key: &str| {
        plan[key]
            .as_str()
            .and_then(|v| u16::from_str_radix(v, 16).ok())
            .ok_or(format!("the plan's {key} is unreadable"))
    };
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
        vendor: id("vendor")?,
        product: id("product")?,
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
        "USB {:04x}:{:04x} alone, through its usbfs node; no network, no privileges; writes \
         only its state directory; runs as {}",
        driver.vendor,
        driver.product,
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
        "userspace driver for USB {}:{} ({} files): runs `{}`, proves itself with `{}`",
        plan["vendor"].as_str().unwrap_or("?"),
        plan["product"].as_str().unwrap_or("?"),
        plan["files"].as_object().map_or(0, |f| f.len()),
        words("exec"),
        words("test"),
    )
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

    // The device has to be here: a driver is proven on it or not kept.
    let devices = omnia_kernel::usb::find(
        Path::new(omnia_kernel::device::SYS_ROOT),
        driver.vendor,
        driver.product,
    );
    if devices.is_empty() {
        return Err(Error::config_detail(
            format!(
                "USB {:04x}:{:04x} is not plugged in, so its driver cannot be tested",
                driver.vendor, driver.product
            ),
            format!("plug it in and approve again: sudo omni approve {id}"),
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

    // The package's postinst asked udev to give the node to the driver's
    // group and to tell systemd about the device. Both happen in udev's own
    // time; the test must not open the node before they have.
    let _ = Command::new("udevadm")
        .args(["settle", "--timeout=30"])
        .status();

    // Proven on every device it drives, in its own sandbox, or removed.
    let mut proven = Vec::new();
    for device in &devices {
        let instance = UserspaceDriver::instance(&device.node());
        let test = driver
            .test_unit()
            .replace("@.service", &format!("@{instance}.service"));
        if let Err(e) = systemctl(&["start", &test]) {
            let why = format!(
                "its test failed on {}: {e}\n{}",
                device.node().display(),
                journal(&test)
            );
            let _ = Command::new("dpkg")
                .args(["--purge", &driver.package()])
                .output();
            fail(&ledger, id, "prove", &why);
            return Err(Error::config_detail(
                format!("the driver's test did not pass, so it was removed again: {why}"),
                "nothing that did not pass is kept",
            ));
        }
        let service = driver
            .unit()
            .replace("@.service", &format!("@{instance}.service"));
        if let Err(e) = systemctl(&["start", &service]) {
            fail(&ledger, id, "start", &e);
            return Err(Error::config(format!("{service} would not start: {e}")));
        }
        proven.push(device.node().display().to_string());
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
        let (driver, device, usb) = proposal(&root, &proposal_args()).unwrap();
        assert_eq!(driver.package(), "omnia-driver-usb-08e6-4433");
        assert_eq!(usb.node(), Path::new("/dev/bus/usb/001/002"));
        let plan = plan_json(&driver, &device);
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
}
