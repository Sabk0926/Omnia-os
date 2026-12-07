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

    /// Whether `pin` is a BPF link: an attached program, not a loaded one.
    pub fn is_link(&self, pin: &Path) -> bool {
        let path = pin.to_string_lossy();
        self.json(&["link", "show", "pinned", &path])
            .map(|link| link.get("prog_id").is_some())
            .unwrap_or(false)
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
