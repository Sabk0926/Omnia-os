//! A USB device as a driver author needs to see it.
//!
//! The kernel publishes every descriptor the device sent, verbatim, in the
//! device directory's `descriptors` file: the device descriptor, then each
//! configuration with its interfaces, endpoints and any class-specific
//! descriptors between them. Reading that file is how `lsusb -v` works, and it
//! needs no access to the device itself, so an agent can be shown exactly what
//! a device offers before it writes a line of code for it.

use std::path::{Path, PathBuf};

use crate::device::Device;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// USB release, binary-coded decimal: 0x0200 is USB 2.0.
    pub usb: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub max_packet0: u8,
    pub vendor: u16,
    pub product: u16,
    pub release: u16,
    pub configurations: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub attributes: u8,
    pub max_packet: u16,
    pub interval: u8,
}

impl Endpoint {
    pub fn direction(&self) -> &'static str {
        if self.address & 0x80 != 0 {
            "in"
        } else {
            "out"
        }
    }

    pub fn transfer(&self) -> &'static str {
        match self.attributes & 0x03 {
            0 => "control",
            1 => "isochronous",
            2 => "bulk",
            _ => "interrupt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
    /// Class-specific descriptors that follow the interface descriptor, raw:
    /// a CCID reader's 0x21 descriptor, a HID's report descriptor pointer.
    pub extra: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub attributes: u8,
    /// In milliamps, as the device asks for it.
    pub max_power_ma: u16,
    pub interfaces: Vec<Interface>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptors {
    pub device: DeviceDescriptor,
    pub configurations: Vec<Configuration>,
}

const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

/// Parse the `descriptors` file. Every length is checked before it is used:
/// the bytes came from a device, and a device can send anything.
pub fn parse(bytes: &[u8]) -> Result<Descriptors, String> {
    if bytes.len() < 18 || bytes[0] < 18 || bytes[1] != DEVICE {
        return Err("no device descriptor at the start".into());
    }
    let device = DeviceDescriptor {
        usb: le16(bytes, 2),
        class: bytes[4],
        subclass: bytes[5],
        protocol: bytes[6],
        max_packet0: bytes[7],
        vendor: le16(bytes, 8),
        product: le16(bytes, 10),
        release: le16(bytes, 12),
        configurations: bytes[17],
    };

    let mut configurations: Vec<Configuration> = Vec::new();
    let mut at = usize::from(bytes[0]);
    while at + 2 <= bytes.len() {
        let length = usize::from(bytes[at]);
        let kind = bytes[at + 1];
        if length < 2 || at + length > bytes.len() {
            return Err(format!("a descriptor at byte {at} runs past the end"));
        }
        let d = &bytes[at..at + length];
        match kind {
            CONFIGURATION if length >= 9 => configurations.push(Configuration {
                value: d[5],
                attributes: d[7],
                max_power_ma: u16::from(d[8]) * 2,
                interfaces: Vec::new(),
            }),
            INTERFACE if length >= 9 => {
                let Some(config) = configurations.last_mut() else {
                    return Err("an interface before any configuration".into());
                };
                config.interfaces.push(Interface {
                    number: d[2],
                    alternate: d[3],
                    class: d[5],
                    subclass: d[6],
                    protocol: d[7],
                    endpoints: Vec::new(),
                    extra: Vec::new(),
                });
            }
            ENDPOINT if length >= 7 => {
                let Some(interface) = configurations
                    .last_mut()
                    .and_then(|c| c.interfaces.last_mut())
                else {
                    return Err("an endpoint outside any interface".into());
                };
                interface.endpoints.push(Endpoint {
                    address: d[2],
                    attributes: d[3],
                    max_packet: le16(d, 4) & 0x07ff,
                    interval: d[6],
                });
            }
            _ => {
                if let Some(interface) = configurations
                    .last_mut()
                    .and_then(|c| c.interfaces.last_mut())
                {
                    interface.extra.push(d.to_vec());
                }
            }
        }
        at += length;
    }
    Ok(Descriptors {
        device,
        configurations,
    })
}

/// What a USB class number means, for a person reading it.
pub fn class_name(class: u8) -> &'static str {
    match class {
        0x00 => "defined per interface",
        0x01 => "audio",
        0x02 => "communications",
        0x03 => "human interface (HID)",
        0x05 => "physical",
        0x06 => "still image",
        0x07 => "printer",
        0x08 => "mass storage",
        0x09 => "hub",
        0x0a => "communications data",
        0x0b => "smart card (CCID)",
        0x0d => "content security",
        0x0e => "video",
        0x0f => "personal healthcare",
        0x10 => "audio/video",
        0x11 => "billboard",
        0xdc => "diagnostic",
        0xe0 => "wireless controller",
        0xef => "miscellaneous",
        0xfe => "application specific",
        0xff => "vendor specific",
        _ => "unknown",
    }
}

/// A USB device: the node a userspace driver opens, and what it says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    /// The device directory, e.g. `/sys/devices/.../usb1/1-1`.
    pub syspath: PathBuf,
    /// Its name there, `1-1`.
    pub name: String,
    pub bus: u32,
    pub address: u32,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub descriptors: Descriptors,
}

impl UsbDevice {
    /// Read a USB device directory, or the device an interface belongs to.
    pub fn read(syspath: &Path) -> Option<UsbDevice> {
        let dir = if syspath.join("descriptors").is_file() {
            syspath.to_path_buf()
        } else {
            syspath.parent()?.to_path_buf()
        };
        let text = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let descriptors = parse(&std::fs::read(dir.join("descriptors")).ok()?).ok()?;
        Some(UsbDevice {
            name: dir.file_name()?.to_string_lossy().into_owned(),
            bus: text("busnum")?.parse().ok()?,
            address: text("devnum")?.parse().ok()?,
            manufacturer: text("manufacturer"),
            product: text("product"),
            descriptors,
            syspath: dir,
        })
    }

    /// The USB device behind an enumerated device, when it is on USB.
    pub fn of(device: &Device) -> Option<UsbDevice> {
        if device.subsystem.as_deref() != Some("usb") {
            return None;
        }
        UsbDevice::read(&device.syspath)
    }

    /// The usbfs node a userspace driver opens.
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!("/dev/bus/usb/{:03}/{:03}", self.bus, self.address))
    }

    pub fn id(&self) -> (u16, u16) {
        (
            self.descriptors.device.vendor,
            self.descriptors.device.product,
        )
    }
}

/// Every USB device under `/sys` with this vendor and product.
pub fn find(sys_root: &Path, vendor: u16, product: u16) -> Vec<UsbDevice> {
    let Ok(entries) = std::fs::read_dir(sys_root.join("bus/usb/devices")) else {
        return Vec::new();
    };
    let mut found: Vec<UsbDevice> = entries
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().contains(':'))
        .filter_map(|entry| std::fs::canonicalize(entry.path()).ok())
        .filter_map(|path| UsbDevice::read(&path))
        .filter(|device| device.id() == (vendor, product))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QEMU's emulated CCID reader, as the kernel publishes it: device,
    /// configuration, interface, the CCID class descriptor, three endpoints.
    pub(crate) fn ccid_reader() -> Vec<u8> {
        let mut bytes = vec![
            // device: USB 1.1, class per interface, vendor 08e6, product 4433
            18, 1, 0x10, 0x01, 0, 0, 0, 64, 0xe6, 0x08, 0x33, 0x44, 0x00, 0x01, 1, 2, 3, 1,
            // configuration 1, total length 93, one interface, bus powered, 100 mA
            9, 2, 93, 0, 1, 1, 0, 0x80, 50,
            // interface 0, three endpoints, class 0b (smart card)
            9, 4, 0, 0, 3, 0x0b, 0, 0, 0,
        ];
        // The CCID class descriptor: 54 bytes of type 0x21.
        let mut class = vec![54, 0x21];
        class.extend(std::iter::repeat(0).take(52));
        bytes.extend(class);
        bytes.extend([
            7, 5, 0x81, 3, 8, 0, 0xff, // interrupt in
            7, 5, 0x02, 2, 64, 0, 0, // bulk out
            7, 5, 0x83, 2, 64, 0, 0, // bulk in
        ]);
        bytes
    }

    #[test]
    fn a_ccid_reader_reads_as_one() {
        let d = parse(&ccid_reader()).unwrap();
        assert_eq!((d.device.vendor, d.device.product), (0x08e6, 0x4433));
        assert_eq!(d.device.usb, 0x0110);
        assert_eq!(d.configurations.len(), 1);
        let config = &d.configurations[0];
        assert_eq!(config.max_power_ma, 100);
        let interface = &config.interfaces[0];
        assert_eq!(interface.class, 0x0b);
        assert_eq!(class_name(interface.class), "smart card (CCID)");
        assert_eq!(interface.extra.len(), 1);
        assert_eq!(interface.extra[0][1], 0x21);
        let shapes: Vec<(u8, &str, &str, u16)> = interface
            .endpoints
            .iter()
            .map(|e| (e.address, e.direction(), e.transfer(), e.max_packet))
            .collect();
        assert_eq!(
            shapes,
            [
                (0x81, "in", "interrupt", 8),
                (0x02, "out", "bulk", 64),
                (0x83, "in", "bulk", 64)
            ]
        );
    }

    #[test]
    fn what_a_device_sends_cannot_take_the_parser_out_of_bounds() {
        let good = ccid_reader();
        for cut in 0..good.len() {
            let _ = parse(&good[..cut]);
        }
        let mut lying = good.clone();
        lying[27] = 200; // an interface claiming to be 200 bytes long
        assert!(parse(&lying).is_err());
        let mut zero = good;
        zero[18] = 0; // a zero length would loop for ever
        assert!(parse(&zero).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn a_device_is_found_by_its_ids_with_its_node() {
        let root = std::env::temp_dir().join(format!("omnia-usb-{}", std::process::id()));
        let device = root.join("devices/pci0000:00/usb1/1-1");
        std::fs::create_dir_all(device.join("1-1:1.0")).unwrap();
        std::fs::write(device.join("descriptors"), ccid_reader()).unwrap();
        std::fs::write(device.join("busnum"), "1\n").unwrap();
        std::fs::write(device.join("devnum"), "2\n").unwrap();
        std::fs::write(device.join("product"), "QEMU USB CCID\n").unwrap();
        std::fs::create_dir_all(root.join("bus/usb/devices")).unwrap();
        std::os::unix::fs::symlink(&device, root.join("bus/usb/devices/1-1")).unwrap();
        std::os::unix::fs::symlink(device.join("1-1:1.0"), root.join("bus/usb/devices/1-1:1.0"))
            .unwrap();

        let found = find(&root, 0x08e6, 0x4433);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].node(), Path::new("/dev/bus/usb/001/002"));
        assert_eq!(found[0].product.as_deref(), Some("QEMU USB CCID"));
        // From the interface, the device it belongs to.
        let via = UsbDevice::read(&device.join("1-1:1.0")).unwrap();
        assert_eq!(via.name, "1-1");
        assert!(find(&root, 0x1234, 0x5678).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
