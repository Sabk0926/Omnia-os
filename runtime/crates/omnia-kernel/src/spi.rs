//! SPI devices, for rung 5 of the driver ladder.
//!
//! A chip on an SPI bus is described by firmware (ACPI, or a device tree) and
//! appears under `/sys/bus/spi/devices` as `spiB.C`: bus B, chip select C.
//! When no kernel driver knows it, it can be bound to `spidev`, which gives
//! it a character device, `/dev/spidevB.C`, that a userspace driver drives
//! with read, write and the `SPI_IOC_*` ioctls.

use std::path::{Path, PathBuf};

use crate::device::{link_target_name, read_trimmed, Device};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiDevice {
    pub syspath: PathBuf,
    /// `spi0.0`.
    pub name: String,
    /// What the firmware calls it: `spi:bme280`, or `acpi:BME0280:` for a
    /// chip ACPI describes.
    pub modalias: String,
    /// The bound driver; `None` means unclaimed.
    pub driver: Option<String>,
}

impl SpiDevice {
    /// One device directory.
    pub fn read(dir: &Path) -> Option<SpiDevice> {
        Some(SpiDevice {
            name: dir.file_name()?.to_string_lossy().into_owned(),
            modalias: read_trimmed(&dir.join("modalias"))?,
            driver: link_target_name(&dir.join("driver")),
            syspath: dir.to_path_buf(),
        })
    }

    /// The SPI device behind an enumerated device, when it is on SPI.
    pub fn of(device: &Device) -> Option<SpiDevice> {
        if device.subsystem.as_deref() != Some("spi") {
            return None;
        }
        SpiDevice::read(&device.syspath)
    }

    /// Bus number and chip select, from the name.
    pub fn address(&self) -> Option<(u32, u32)> {
        let (bus, chip_select) = self.name.strip_prefix("spi")?.split_once('.')?;
        Some((bus.parse().ok()?, chip_select.parse().ok()?))
    }

    /// The node `spidev` gives it once bound.
    pub fn node(&self) -> PathBuf {
        PathBuf::from(format!(
            "/dev/spidev{}",
            self.name.strip_prefix("spi").unwrap_or(&self.name)
        ))
    }
}

/// Every SPI device under `/sys`.
pub fn list(sys_root: &Path) -> Vec<SpiDevice> {
    let Ok(entries) = std::fs::read_dir(sys_root.join("bus/spi/devices")) else {
        return Vec::new();
    };
    let mut found: Vec<SpiDevice> = entries
        .flatten()
        .filter_map(|entry| std::fs::canonicalize(entry.path()).ok())
        .filter_map(|path| SpiDevice::read(&path))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Every SPI device with this modalias.
pub fn find(sys_root: &Path, modalias: &str) -> Vec<SpiDevice> {
    list(sys_root)
        .into_iter()
        .filter(|device| device.modalias == modalias)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chip_on_a_bus_is_read_with_its_address_and_node() {
        let root = std::env::temp_dir().join(format!("omnia-spi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("devices/pci0000:00/0000:00:1e.2/spi_master/spi1/spi1.0");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("modalias"), "spi:bme280\n").unwrap();
        std::fs::create_dir_all(root.join("bus/spi/devices")).unwrap();
        std::os::unix::fs::symlink(&dir, root.join("bus/spi/devices/spi1.0")).unwrap();

        let found = find(&root, "spi:bme280");
        assert_eq!(found.len(), 1);
        let chip = &found[0];
        assert_eq!(chip.name, "spi1.0");
        assert_eq!(chip.driver, None);
        assert_eq!(chip.address(), Some((1, 0)));
        assert_eq!(chip.node(), Path::new("/dev/spidev1.0"));
        assert!(find(&root, "spi:other").is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
