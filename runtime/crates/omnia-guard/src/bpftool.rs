//! The guard's maps and links, through bpftool.
//!
//! bpftool rather than raw bpf(2): the loader already depends on it, it is
//! the tool a person debugging the guard will reach for, and every write
//! below is a line they could type themselves.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

pub struct Bpftool {
    program: String,
}

impl Bpftool {
    /// `BPFTOOL` names another binary: Ubuntu's /usr/sbin/bpftool is a
    /// wrapper that looks for one matching the running kernel.
    pub fn from_env() -> Bpftool {
        Bpftool {
            program: std::env::var("BPFTOOL").unwrap_or_else(|_| "bpftool".into()),
        }
    }

    /// Run `lines` as one batch: one process, stopping at the first error.
    pub fn batch(&self, lines: &str) -> Result<(), String> {
        let mut child = Command::new(&self.program)
            .args(["batch", "file", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", self.program))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(lines.as_bytes())
                .map_err(|e| format!("writing to {}: {e}", self.program))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("waiting for {}: {e}", self.program))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{} batch failed: {}",
                self.program,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn json(&self, args: &[&str]) -> Result<serde_json::Value, String> {
        let out = Command::new(&self.program)
            .arg("-j")
            .args(args)
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.program))?;
        if !out.status.success() {
            return Err(format!(
                "{} {}: {}",
                self.program,
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("{} {}: not JSON: {e}", self.program, args.join(" ")))
    }

    /// How many entries a pinned map holds.
    pub fn entries(&self, map: &Path) -> Result<usize, String> {
        let path = map.to_string_lossy();
        match self.json(&["map", "dump", "pinned", &path])? {
            serde_json::Value::Array(entries) => Ok(entries.len()),
            other => Err(format!("{path}: unexpected dump {other}")),
        }
    }
}

/// What a pinned object is, asked of the kernel directly: the program a link
/// holds attached, or why it is not one. Not through bpftool, so a failure
/// comes back as the kernel's own errno rather than a tool's exit status.
pub fn linked_program(pin: &Path) -> Result<u32, String> {
    use std::os::unix::ffi::OsStrExt as _;
    const BPF_OBJ_GET: libc::c_long = 7;
    const BPF_OBJ_GET_INFO_BY_FD: libc::c_long = 15;
    let shown = pin.display();
    let path = std::ffi::CString::new(pin.as_os_str().as_bytes())
        .map_err(|_| format!("{shown}: a NUL in the path"))?;

    // union bpf_attr, the obj_get member: pathname, bpf_fd, file_flags.
    let mut attr = [0u8; 128];
    attr[0..8].copy_from_slice(&(path.as_ptr() as u64).to_ne_bytes());
    // SAFETY: attr is a zeroed bpf_attr of the size passed, pointing at a
    // NUL-terminated path that outlives the call.
    let fd = unsafe { libc::syscall(libc::SYS_bpf, BPF_OBJ_GET, attr.as_ptr(), attr.len()) };
    if fd < 0 {
        return Err(format!(
            "{shown}: bpf(OBJ_GET): {}",
            std::io::Error::last_os_error()
        ));
    }
    let fd = fd as libc::c_int;
    // SAFETY: the kernel just returned this descriptor, and only this owns it.
    let owned = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };

    let kind = std::fs::read_link(format!("/proc/self/fd/{fd}"))
        .map(|target| target.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !kind.contains("bpf-link") {
        return Err(format!(
            "{shown} is not a link ({kind}): its program is loaded, not attached"
        ));
    }

    // struct bpf_link_info begins type, id, prog_id.
    let mut info = [0u8; 256];
    let mut attr = [0u8; 128];
    attr[0..4].copy_from_slice(&(fd as u32).to_ne_bytes());
    attr[4..8].copy_from_slice(&(info.len() as u32).to_ne_bytes());
    attr[8..16].copy_from_slice(&(info.as_mut_ptr() as u64).to_ne_bytes());
    // SAFETY: the info buffer is as long as attr says, and lives past the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            BPF_OBJ_GET_INFO_BY_FD,
            attr.as_ptr(),
            attr.len(),
        )
    };
    let error = std::io::Error::last_os_error();
    drop(owned);
    if r < 0 {
        return Err(format!("{shown}: bpf(OBJ_GET_INFO_BY_FD): {error}"));
    }
    match u32::from_ne_bytes(info[8..12].try_into().unwrap_or_default()) {
        0 => Err(format!("{shown}: a link with no program")),
        id => Ok(id),
    }
}

/// One `map update` line for a batch.
pub fn update_line(map: &Path, key: &[u8], value: &[u8]) -> String {
    format!(
        "map update pinned {} key hex {} value hex {}\n",
        map.display(),
        hex(key),
        hex(value)
    )
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for (i, byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_line_is_what_a_person_would_type() {
        let line = update_line(
            Path::new("/sys/fs/bpf/omnia/maps/protected_devs"),
            &[2, 0, 0x80, 0],
            &[1],
        );
        assert_eq!(
            line,
            "map update pinned /sys/fs/bpf/omnia/maps/protected_devs key hex 02 00 80 00 value hex 01\n"
        );
    }
}

#[cfg(test)]
mod kernel_tests {
    use super::*;

    #[test]
    fn a_missing_pin_says_why() {
        let e = linked_program(Path::new("/nonexistent/omnia/pin")).unwrap_err();
        assert!(e.contains("OBJ_GET"), "{e}");
    }

    /// Needs a bpffs and a pinned program: OMNIA_TEST_PROG_PIN names one.
    #[test]
    fn a_pinned_program_is_not_a_link() {
        let Ok(pin) = std::env::var("OMNIA_TEST_PROG_PIN") else {
            return;
        };
        let e = linked_program(Path::new(&pin)).unwrap_err();
        assert!(e.contains("is not a link"), "{e}");
        assert!(e.contains("bpf-prog"), "{e}");
    }
}
