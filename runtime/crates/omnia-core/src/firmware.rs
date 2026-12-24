//! What the firmware says about how this machine booted.

use std::path::Path;

const EFIVARS: &str = "/sys/firmware/efi/efivars";
const SECURE_BOOT: &str = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// Whether Secure Boot is on: `None` on a machine that booted by BIOS, where
/// it does not apply.
pub fn secure_boot() -> Option<bool> {
    secure_boot_in(Path::new(EFIVARS))
}

pub fn secure_boot_in(efivars: &Path) -> Option<bool> {
    if !efivars.is_dir() {
        return None;
    }
    // Four bytes of attributes, then the one-byte value.
    let bytes = std::fs::read(efivars.join(SECURE_BOOT)).unwrap_or_default();
    Some(bytes.get(4) == Some(&1))
}

/// Why Omnia's module is not loaded, when Secure Boot is the likely reason.
pub fn module_refused_because() -> Option<&'static str> {
    (secure_boot() == Some(true) && !Path::new("/sys/module/omnia_kmod").exists()).then_some(
        "Secure Boot is on and this machine's key for Omnia's module is not enrolled, \
         so the kernel refused the module: sudo omni secure-boot setup",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secure_boot_variable_is_read_after_its_attributes() {
        let dir = std::env::temp_dir().join(format!("omnia-efivars-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(secure_boot_in(&dir), None, "no efivars: BIOS");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(secure_boot_in(&dir), Some(false), "no variable: off");
        std::fs::write(dir.join(SECURE_BOOT), [6, 0, 0, 0, 1]).unwrap();
        assert_eq!(secure_boot_in(&dir), Some(true));
        std::fs::write(dir.join(SECURE_BOOT), [6, 0, 0, 0, 0]).unwrap();
        assert_eq!(secure_boot_in(&dir), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
