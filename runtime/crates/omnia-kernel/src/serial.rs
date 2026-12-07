//! Serial ports, for rung 5 of the driver ladder.
//!
//! A serial port always has a kernel driver: the UART's (`serial8250`), or a
//! USB adapter's (`ftdi_sio`, `cdc_acm`). What may have none is whatever is
//! on the other end of the wire: a GPS, a sensor board, a modem speaking its
//! own protocol. Nothing in sysfs can say what that is, so a port is never
//! "unclaimed"; a person or an agent says a port needs a driver, and the
//! driver is a program that opens the port and speaks the protocol.

use std::path::{Path, PathBuf};

use crate::device::{link_target_name, read_trimmed};

/// The USB device a port belongs to, for a USB serial adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbAdapter {
    pub vendor: u16,
    pub product: u16,
    pub product_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialPort {
    /// `ttyS1`, `ttyUSB0`, `ttyACM0`.
    pub name: String,
    /// The hardware behind the port, resolved.
    pub syspath: PathBuf,
    /// The port's driver: `serial`, `serial8250`, `ftdi_sio`, `cdc_acm`.
    pub driver: Option<String>,
    /// For a port the 8250 family drives, the UART it found: 4 is a 16550A.
    /// 0 means nothing answered at that address, which is not a port.
    pub uart_type: Option<u32>,
    pub usb: Option<UsbAdapter>,
    /// The kernel's console is on it.
    pub console: bool,
}

impl SerialPort {
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!("/dev/{}", self.name))
    }

    /// The port is real hardware, not a slot the kernel reserved.
    pub fn present(&self) -> bool {
        self.uart_type != Some(0)
    }

    /// A USB adapter's ports are renumbered by the order they are plugged
    /// in, so they are known by the adapter's ids, not by name.
    pub fn is_usb_adapter(&self) -> bool {
        self.usb.is_some() && (self.name.starts_with("ttyUSB") || self.name.starts_with("ttyACM"))
    }
}

fn hex_id(dir: &Path, name: &str) -> Option<u16> {
    u16::from_str_radix(&read_trimmed(&dir.join(name))?, 16).ok()
}

fn usb_adapter(device: &Path, sys_root: &Path) -> Option<UsbAdapter> {
    let mut dir = device;
    while dir.starts_with(sys_root) && dir != sys_root {
        if let (Some(vendor), Some(product)) = (hex_id(dir, "idVendor"), hex_id(dir, "idProduct")) {
            return Some(UsbAdapter {
                vendor,
                product,
                product_name: read_trimmed(&dir.join("product")),
            });
        }
        dir = dir.parent()?;
    }
    None
}

/// One port, by name.
pub fn get(sys_root: &Path, name: &str) -> Option<SerialPort> {
    if name.contains('/') || name.starts_with('.') {
        return None;
    }
    let class = sys_root.join("class/tty").join(name);
    let device = std::fs::canonicalize(class.join("device")).ok()?;
    let sys_root = std::fs::canonicalize(sys_root).unwrap_or_else(|_| sys_root.to_path_buf());
    let console = read_trimmed(&sys_root.join("class/tty/console/active"))
        .is_some_and(|active| active.split_whitespace().any(|c| c == name));
    Some(SerialPort {
        name: name.to_string(),
        driver: link_target_name(&device.join("driver")),
        uart_type: read_trimmed(&class.join("type")).and_then(|t| t.parse().ok()),
        usb: usb_adapter(&device, &sys_root),
        console,
        syspath: device,
    })
}

/// Every serial port with hardware behind it. Virtual terminals and
/// pseudo-terminals have no device and are not listed; neither are the
/// slots the 8250 driver reserves where no UART answered.
pub fn list(sys_root: &Path) -> Vec<SerialPort> {
    let Ok(entries) = std::fs::read_dir(sys_root.join("class/tty")) else {
        return Vec::new();
    };
    let mut ports: Vec<SerialPort> = entries
        .flatten()
        .filter_map(|entry| get(sys_root, &entry.file_name().to_string_lossy()))
        .filter(SerialPort::present)
        .collect();
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    ports
}

/// Every port of a USB serial adapter with these ids.
pub fn find_usb(sys_root: &Path, vendor: u16, product: u16) -> Vec<SerialPort> {
    list(sys_root)
        .into_iter()
        .filter(|port| {
            port.is_usb_adapter()
                && port
                    .usb
                    .as_ref()
                    .is_some_and(|usb| (usb.vendor, usb.product) == (vendor, product))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A /sys with two UARTs answering (ttyS0 the console, ttyS1 free), a
    /// reserved slot nobody answered at (ttyS2), a virtual terminal, and an
    /// FTDI adapter's port.
    pub(crate) fn sys_with_ports(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omnia-serial-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let class = root.join("class/tty");
        std::fs::create_dir_all(&class).unwrap();
        let uart = |name: &str, device: &str, kind: &str| {
            let dir = root.join("devices/virtual/tty").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("type"), format!("{kind}\n")).unwrap();
            let hw = root.join(device);
            std::fs::create_dir_all(&hw).unwrap();
            symlink(&hw, dir.join("device")).unwrap();
            symlink(&dir, class.join(name)).unwrap();
        };
        uart("ttyS0", "devices/pnp0/00:04", "4");
        uart("ttyS1", "devices/pnp0/00:05", "4");
        uart("ttyS2", "devices/platform/serial8250", "0");
        let tty1 = root.join("devices/virtual/tty/tty1");
        std::fs::create_dir_all(&tty1).unwrap();
        symlink(&tty1, class.join("tty1")).unwrap();
        let console = root.join("devices/virtual/tty/console");
        std::fs::create_dir_all(&console).unwrap();
        std::fs::write(console.join("active"), "tty0 ttyS0\n").unwrap();
        symlink(&console, class.join("console")).unwrap();

        let adapter = root.join("devices/pci0000:00/0000:00:14.0/usb1/1-2");
        let port = adapter.join("1-2:1.0/ttyUSB0");
        std::fs::create_dir_all(&port).unwrap();
        std::fs::write(adapter.join("idVendor"), "0403\n").unwrap();
        std::fs::write(adapter.join("idProduct"), "6001\n").unwrap();
        std::fs::write(adapter.join("product"), "FT232R USB UART\n").unwrap();
        let driver = root.join("bus/usb-serial/drivers/ftdi_sio");
        std::fs::create_dir_all(&driver).unwrap();
        symlink(&driver, port.join("driver")).unwrap();
        let class_dir = port.join("tty/ttyUSB0");
        std::fs::create_dir_all(&class_dir).unwrap();
        symlink(&port, class_dir.join("device")).unwrap();
        symlink(&class_dir, class.join("ttyUSB0")).unwrap();
        root
    }

    #[test]
    fn ports_with_hardware_are_listed_and_the_console_is_marked() {
        let root = sys_with_ports("list");
        let ports = list(&root);
        let names: Vec<&str> = ports.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["ttyS0", "ttyS1", "ttyUSB0"]);
        assert!(ports[0].console && !ports[1].console);
        assert_eq!(ports[1].uart_type, Some(4));
        assert!(!ports[1].is_usb_adapter());
        assert_eq!(ports[1].node(), Path::new("/dev/ttyS1"));

        let usb = &ports[2];
        assert!(usb.is_usb_adapter());
        assert_eq!(usb.driver.as_deref(), Some("ftdi_sio"));
        let adapter = usb.usb.as_ref().unwrap();
        assert_eq!((adapter.vendor, adapter.product), (0x0403, 0x6001));
        assert_eq!(adapter.product_name.as_deref(), Some("FT232R USB UART"));
        assert_eq!(find_usb(&root, 0x0403, 0x6001).len(), 1);
        assert!(find_usb(&root, 0x0403, 0x6010).is_empty());

        assert!(get(&root, "ttyS2").is_some_and(|p| !p.present()));
        assert!(get(&root, "tty1").is_none());
        assert!(get(&root, "../ttyS1").is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
