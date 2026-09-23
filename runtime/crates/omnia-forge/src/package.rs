//! Step 5: build a real `.deb`.
//!
//! Generated capabilities are packages rather than loose files because that is
//! what makes them undoable, explainable and copyable: `apt remove` undoes,
//! `dpkg -l` explains, and copying the file moves the capability to another
//! machine. Building a bespoke installer would mean reimplementing all three,
//! worse.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct PackageSpec {
    pub name: String,
    pub version: String,
    pub description: String,
    /// Files to install, as (path inside the package, contents).
    pub files: Vec<(String, String)>,
    /// Files that must be executable.
    pub executable: Vec<String>,
    /// Empty directories the package owns, created on install.
    ///
    /// A unit's `ReadWritePaths=` must exist when the unit starts, or systemd
    /// refuses to set up its mount namespace and the run fails with status
    /// 226/NAMESPACE -- before the command is even attempted. The package is
    /// the right owner: `apt remove` then takes the directory away with it
    /// when it is empty, and leaves it (with the user's backups) when it isn't.
    pub directories: Vec<String>,
    /// Maintainer scripts, as (name, contents): `postinst`, `prerm`, `postrm`.
    pub scripts: Vec<(String, String)>,
}

#[derive(Debug)]
pub enum PackageError {
    Io(std::io::Error),
    Build(String),
    /// dpkg-deb is not installed. Named specifically because the fix is one
    /// apt install and a generic "command failed" would hide that.
    NoDpkgDeb,
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageError::Io(e) => write!(f, "{e}"),
            PackageError::Build(what) => write!(f, "dpkg-deb failed: {what}"),
            PackageError::NoDpkgDeb => {
                write!(f, "dpkg-deb is not installed (apt install dpkg-dev)")
            }
        }
    }
}

impl From<std::io::Error> for PackageError {
    fn from(e: std::io::Error) -> Self {
        PackageError::Io(e)
    }
}

impl PackageSpec {
    /// Lay out the package tree and build it. Returns the path to the `.deb`.
    pub fn build(&self, workdir: &Path) -> Result<PathBuf, PackageError> {
        let root = workdir.join(&self.name);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("DEBIAN"))?;

        for (path, contents) in &self.files {
            let target = root.join(path.trim_start_matches('/'));
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, contents)?;
            if self.executable.contains(path) {
                set_executable(&target)?;
            }
        }

        for directory in &self.directories {
            fs::create_dir_all(root.join(directory.trim_start_matches('/')))?;
        }

        fs::write(root.join("DEBIAN/control"), self.control())?;

        for (name, contents) in &self.scripts {
            let target = root.join("DEBIAN").join(name);
            fs::write(&target, contents)?;
            // dpkg refuses a package whose maintainer scripts are not
            // executable, so this is not optional.
            set_executable(&target)?;
        }

        let output = Command::new("dpkg-deb")
            .args(["--root-owner-group", "--build"])
            .arg(&root)
            .arg(workdir)
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    PackageError::NoDpkgDeb
                } else {
                    PackageError::Io(e)
                }
            })?;

        if !output.status.success() {
            return Err(PackageError::Build(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }

        let deb = workdir.join(format!("{}_{}_all.deb", self.name, self.version));
        if deb.exists() {
            return Ok(deb);
        }
        // dpkg-deb names the file from the control fields; find it rather than
        // assuming, so an architecture change does not break this silently.
        fs::read_dir(workdir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "deb"))
            .ok_or_else(|| PackageError::Build("no .deb was produced".into()))
    }

    fn control(&self) -> String {
        // Architecture: all because a capability is configuration and scripts,
        // not compiled code. That also means it copies to an arm64 board from
        // an amd64 desktop unchanged.
        format!(
            "Package: {}\n\
             Version: {}\n\
             Section: admin\n\
             Priority: optional\n\
             Architecture: all\n\
             Maintainer: Omnia OS <omnia@localhost>\n\
             Description: {}\n\
             \x20Generated by Omnia and kept only because its test passed.\n",
            self.name, self.version, self.description
        )
    }
}

/// Maintainer scripts for a capability that runs on a timer.
///
/// Without these, installing the package puts a timer on disk that nothing
/// ever starts, and "back up my photos every night" backs up nothing, ever.
///
/// Removal is a full purge of the enablement state rather than the usual
/// Debian mask-on-remove. Masking exists to remember an admin's choice across
/// a remove and reinstall of a package with conffiles; a capability has none,
/// and a leftover mask symlink in /etc is exactly the residue `apt remove` is
/// promised not to leave.
///
/// `/run/systemd/system` is the standard test for "is systemd running here".
/// Inside an image build's chroot it isn't, and enabling (which only writes
/// symlinks) must still happen there while starting must not.
pub fn timer_scripts(unit: &str) -> Vec<(String, String)> {
    let timer = format!("{unit}.timer");
    let service = format!("{unit}.service");
    vec![
        (
            "postinst".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ \"$1\" = \"configure\" ]; then\n\
                 \tdeb-systemd-helper enable {timer} >/dev/null\n\
                 \tif [ -d /run/systemd/system ]; then\n\
                 \t\tsystemctl daemon-reload\n\
                 \t\tdeb-systemd-invoke start {timer} >/dev/null\n\
                 \tfi\n\
                 fi\n"
            ),
        ),
        (
            "prerm".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ -d /run/systemd/system ]; then\n\
                 \tdeb-systemd-invoke stop {timer} {service} >/dev/null || true\n\
                 fi\n"
            ),
        ),
        (
            "postrm".into(),
            format!(
                "#!/bin/sh\nset -e\n\
                 if [ \"$1\" = \"remove\" ] || [ \"$1\" = \"purge\" ]; then\n\
                 \tdeb-systemd-helper purge {timer} >/dev/null || true\n\
                 \tif [ -d /run/systemd/system ]; then\n\
                 \t\tsystemctl daemon-reload || true\n\
                 \tfi\n\
                 fi\n"
            ),
        ),
    ]
}

fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_is_actually_built_and_readable_by_dpkg() {
        let workdir = std::env::temp_dir().join(format!("omnia-pkg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&workdir);
        fs::create_dir_all(&workdir).unwrap();

        let spec = PackageSpec {
            name: "omnia-cap-backup-pictures".into(),
            version: "1.0.0".into(),
            description: "Back up ~/Pictures nightly".into(),
            files: vec![
                (
                    "/lib/systemd/system/omnia-cap-backup-pictures.service".into(),
                    "[Unit]\nDescription=test\n".into(),
                ),
                (
                    "/usr/share/omnia/capabilities/backup-pictures/test.sh".into(),
                    "#!/bin/sh\n".into(),
                ),
            ],
            executable: vec!["/usr/share/omnia/capabilities/backup-pictures/test.sh".into()],
            directories: vec!["/var/backups/pictures".into()],
            scripts: timer_scripts("omnia-cap-backup-pictures"),
        };

        let deb = match spec.build(&workdir) {
            Ok(deb) => deb,
            Err(PackageError::NoDpkgDeb) => {
                let _ = fs::remove_dir_all(&workdir);
                return; // nothing to assert on a machine without dpkg-deb
            }
            Err(e) => panic!("build failed: {e}"),
        };
        assert!(deb.exists(), "the .deb must exist at {}", deb.display());

        // Read it back with dpkg itself rather than trusting our own writer.
        let listing = Command::new("dpkg-deb")
            .arg("--contents")
            .arg(&deb)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout);
        assert!(
            listing.contains("omnia-cap-backup-pictures.service"),
            "{listing}"
        );
        // The destination ships as a directory, so the unit's ReadWritePaths
        // exists on the very first run.
        assert!(listing.contains("./var/backups/pictures/"), "{listing}");

        // The timer is enabled by the package, not left on disk inert.
        let control = workdir.join("control");
        let _ = fs::remove_dir_all(&control);
        let status = Command::new("dpkg-deb")
            .arg("--control")
            .arg(&deb)
            .arg(&control)
            .status()
            .unwrap();
        assert!(status.success());
        let postinst = fs::read_to_string(control.join("postinst")).unwrap();
        assert!(
            postinst.contains("deb-systemd-helper enable omnia-cap-backup-pictures.timer"),
            "{postinst}"
        );
        let postrm = fs::read_to_string(control.join("postrm")).unwrap();
        assert!(postrm.contains("deb-systemd-helper purge"), "{postrm}");

        let info = Command::new("dpkg-deb")
            .arg("--field")
            .arg(&deb)
            .arg("Package")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&info.stdout).trim(),
            "omnia-cap-backup-pictures"
        );

        let _ = fs::remove_dir_all(&workdir);
    }
}
