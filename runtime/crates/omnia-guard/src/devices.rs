//! Which block devices the machine boots from.
//!
//! Rule 1 refuses a guarded process a writable open of these. The disk is
//! the unit that matters: an executor that may not write /dev/sda2 but may
//! write /dev/sda can still erase the partition table. So each mount's device
//! is widened to its whole disk and every partition on it, and a device-mapper
//! or md device to the devices beneath it.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use crate::plan::{kernel_dev, kernel_dev_of};

/// The mounts whose devices are the boot disk: the installed system's, and
/// the live image's medium.
pub const BOOT_MOUNTS: [&str; 5] = ["/", "/boot", "/boot/efi", "/cdrom", "/run/live/medium"];

/// One mountinfo line, the parts used here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub major: u32,
    pub minor: u32,
    pub mount_point: String,
    pub fs_type: String,
    pub source: String,
}

/// `/proc/self/mountinfo`. Space, tab, newline and backslash in a path are
/// written as octal escapes.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let dash = fields.iter().position(|f| *f == "-")?;
            let (major, minor) = fields.get(2)?.split_once(':')?;
            Some(Mount {
                major: major.parse().ok()?,
                minor: minor.parse().ok()?,
                mount_point: unescape(fields.get(4)?),
                fs_type: fields.get(dash + 1)?.to_string(),
                source: unescape(fields.get(dash + 2)?),
            })
        })
        .collect()
}

fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes.get(i + 1..i + 4).and_then(|digits| {
            std::str::from_utf8(digits)
                .ok()
                .and_then(|text| u8::from_str_radix(text, 8).ok())
        });
        match (bytes[i], octal) {
            (b'\\', Some(value)) => {
                out.push(value);
                i += 4;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The device behind a mount. A block filesystem names it in MAJ:MIN; btrfs
/// and some others report an anonymous device there, and the source path is
/// the way to the real one.
fn device_of(mount: &Mount) -> Option<(u32, u32)> {
    if mount.major != 0 {
        return Some((mount.major, mount.minor));
    }
    if !mount.source.starts_with("/dev/") {
        return None;
    }
    let meta = fs::metadata(&mount.source).ok()?;
    if !meta.file_type().is_block_device() {
        return None;
    }
    let dev = kernel_dev(meta.rdev());
    Some((dev >> 20, dev & 0xf_ffff))
}

fn read_dev(dir: &Path) -> Option<(u32, u32)> {
    let text = fs::read_to_string(dir.join("dev")).ok()?;
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The device, its disk, the disk's partitions, and the same for every
/// device beneath it. `sys` is /sys.
fn widen(sys: &Path, dev: (u32, u32), out: &mut BTreeSet<(u32, u32)>, depth: u32) {
    if depth > 8 {
        return;
    }
    out.insert(dev);
    let link = sys.join(format!("dev/block/{}:{}", dev.0, dev.1));
    let Ok(node) = fs::canonicalize(&link) else {
        return;
    };
    let disk: PathBuf = if node.join("partition").exists() {
        match node.parent() {
            Some(parent) => parent.to_path_buf(),
            None => return,
        }
    } else {
        node.clone()
    };
    if let Some(whole) = read_dev(&disk) {
        out.insert(whole);
    }
    for child in crate::plan::sorted_entries(&disk) {
        if child.join("partition").exists() {
            if let Some(part) = read_dev(&child) {
                out.insert(part);
            }
        }
    }
    let mut below = BTreeSet::new();
    for dir in [&node, &disk] {
        for slave in crate::plan::sorted_entries(&dir.join("slaves")) {
            if let Some(dev) = fs::canonicalize(&slave).ok().and_then(|p| read_dev(&p)) {
                below.insert(dev);
            }
        }
    }
    for dev in below {
        if !out.contains(&dev) {
            widen(sys, dev, out, depth + 1);
        }
    }
}

/// Every boot device, in the kernel's dev_t encoding, with a label for the
/// plan. Unmounted mount points are skipped: not every machine has /boot/efi.
pub fn boot_devices(mountinfo: &str, sys: &Path) -> Vec<(String, u32)> {
    let mounts = parse_mountinfo(mountinfo);
    let mut devices = BTreeSet::new();
    for wanted in BOOT_MOUNTS {
        // The last mount on a point is the one in effect.
        if let Some(mount) = mounts.iter().rev().find(|m| m.mount_point == wanted) {
            if let Some(dev) = device_of(mount) {
                widen(sys, dev, &mut devices, 0);
            }
        }
    }
    devices
        .into_iter()
        .map(|(major, minor)| (format!("{major}:{minor}"), kernel_dev_of(major, minor)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const MOUNTINFO: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
23 22 8:1 / /boot/efi rw,relatime shared:2 - vfat /dev/sda1 rw
24 22 0:21 / /sys rw shared:3 - sysfs sysfs rw
25 22 0:30 / /mnt/with\\040space rw - tmpfs tmpfs rw
";

    #[test]
    fn mountinfo_is_parsed_with_its_escapes() {
        let mounts = parse_mountinfo(MOUNTINFO);
        assert_eq!(mounts.len(), 4);
        assert_eq!(mounts[0].mount_point, "/");
        assert_eq!((mounts[0].major, mounts[0].minor), (8, 2));
        assert_eq!(mounts[0].fs_type, "ext4");
        assert_eq!(mounts[0].source, "/dev/sda2");
        assert_eq!(mounts[3].mount_point, "/mnt/with space");
    }

    /// A /sys with sda (two partitions) under a dm device, and sr0.
    fn fake_sys(dir: &Path) {
        let devices = dir.join("devices/pci/block");
        let write = |path: &Path, text: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(&devices.join("sda/dev"), "8:0\n");
        write(&devices.join("sda/sda1/dev"), "8:1\n");
        write(&devices.join("sda/sda1/partition"), "1\n");
        write(&devices.join("sda/sda2/dev"), "8:2\n");
        write(&devices.join("sda/sda2/partition"), "2\n");
        write(&devices.join("dm-0/dev"), "252:0\n");
        fs::create_dir_all(devices.join("dm-0/slaves")).unwrap();
        symlink(devices.join("sda/sda2"), devices.join("dm-0/slaves/sda2")).unwrap();
        write(&devices.join("sr0/dev"), "11:0\n");
        write(&devices.join("sdb/dev"), "8:16\n");
        let by_dev = dir.join("dev/block");
        fs::create_dir_all(&by_dev).unwrap();
        for (name, path) in [
            ("8:0", "sda"),
            ("8:1", "sda/sda1"),
            ("8:2", "sda/sda2"),
            ("252:0", "dm-0"),
            ("11:0", "sr0"),
            ("8:16", "sdb"),
        ] {
            symlink(devices.join(path), by_dev.join(name)).unwrap();
        }
    }

    fn labels(devices: &[(String, u32)]) -> Vec<&str> {
        devices.iter().map(|(label, _)| label.as_str()).collect()
    }

    #[test]
    fn a_partition_widens_to_its_whole_disk() {
        let dir = crate::plan::tests::scratch("sys-part");
        fake_sys(&dir);
        let devices = boot_devices("22 1 8:2 / / rw - ext4 /dev/sda2 rw\n", &dir);
        assert_eq!(labels(&devices), ["8:0", "8:1", "8:2"]);
        assert_eq!(devices[0].1, 8 << 20);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn device_mapper_widens_to_what_is_beneath() {
        let dir = crate::plan::tests::scratch("sys-dm");
        fake_sys(&dir);
        let devices = boot_devices("22 1 252:0 / / rw - ext4 /dev/mapper/root rw\n", &dir);
        assert_eq!(labels(&devices), ["8:0", "8:1", "8:2", "252:0"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_live_medium_counts_and_other_disks_do_not() {
        let dir = crate::plan::tests::scratch("sys-live");
        fake_sys(&dir);
        let mountinfo = "\
1 0 0:31 / / rw - overlay overlay rw
2 1 11:0 / /cdrom ro - iso9660 /dev/sr0 ro
3 1 8:16 / /mnt rw - ext4 /dev/sdb rw
";
        assert_eq!(labels(&boot_devices(mountinfo, &dir)), ["11:0"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
