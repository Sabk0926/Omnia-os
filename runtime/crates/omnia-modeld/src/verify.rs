//! Is this file the one that was pinned?
//!
//! Hashing 3.3 GB takes a few seconds on a workstation and most of a minute
//! on a board, which is too slow to do on every start. So `fetch` hashes once
//! and leaves a stamp beside the file recording the hash it checked and the
//! file's identity at the time: size, modification time, inode. A start
//! compares the identity, which costs one `stat`, and hashes again only when
//! the file has changed since. A file swapped or edited in place changes its
//! identity, so it is hashed before it is served.

use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use omnia_model::PinnedModel;
use sha2::{Digest as _, Sha256};

/// The stamp's path: next to the model, named after it.
pub fn stamp_path(model: &Path) -> PathBuf {
    let mut name = model.file_name().unwrap_or_default().to_os_string();
    name.push(".verified");
    model.with_file_name(name)
}

/// What the stamp records about the file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    inode: u64,
}

impl Identity {
    fn of(path: &Path) -> std::io::Result<Identity> {
        let meta = std::fs::metadata(path)?;
        Ok(Identity {
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            inode: meta.ino(),
        })
    }
}

/// Does the stamp say this exact file was checked against this pin?
pub fn stamped(model: &Path, pin: &PinnedModel) -> bool {
    let Ok(text) = std::fs::read_to_string(stamp_path(model)) else {
        return false;
    };
    let Ok(identity) = Identity::of(model) else {
        return false;
    };
    text == stamp_text(pin, &identity)
}

/// Record that the file matched its pin. Fails quietly where the directory is
/// not writable, as it is not for the sandboxed service: the next start just
/// hashes again.
pub fn stamp(model: &Path, pin: &PinnedModel) -> std::io::Result<()> {
    let identity = Identity::of(model)?;
    std::fs::write(stamp_path(model), stamp_text(pin, &identity))
}

fn stamp_text(pin: &PinnedModel, identity: &Identity) -> String {
    format!(
        "sha256 {}\nsize {}\nmtime {}.{:09}\ninode {}\n",
        pin.sha256, identity.size, identity.mtime, identity.mtime_nsec, identity.inode
    )
}

/// Hash the file and compare it with its pin. The error says what differed.
pub fn check(model: &Path, pin: &PinnedModel, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
    let size = std::fs::metadata(model)
        .map_err(|e| format!("{}: {e}", model.display()))?
        .len();
    if size != pin.size {
        return Err(format!(
            "{} is {size} bytes; the pinned {} is {} bytes",
            model.display(),
            pin.file,
            pin.size
        ));
    }
    let digest = sha256(model, progress).map_err(|e| format!("{}: {e}", model.display()))?;
    if digest != pin.sha256 {
        return Err(format!(
            "{} does not match its pin: its SHA-256 is {digest}, the pin is {}",
            model.display(),
            pin.sha256
        ));
    }
    Ok(())
}

/// Lowercase hex SHA-256, reporting bytes read as it goes.
pub fn sha256(path: &Path, progress: &mut dyn FnMut(u64)) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        done += n as u64;
        progress(done);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnia_model::Tier;

    fn pin_for(content: &[u8]) -> PinnedModel {
        let digest = {
            let mut hasher = Sha256::new();
            hasher.update(content);
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        PinnedModel {
            purpose: omnia_model::Purpose::Tier(Tier::Orchestrator),
            repo: "test/test",
            revision: "0000000000000000000000000000000000000000",
            file: "test.gguf",
            size: content.len() as u64,
            // Leaked once per test; a test process is short-lived.
            sha256: Box::leak(digest.into_boxed_str()),
            licence: "MIT",
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omnia-verify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_known_input_hashes_to_its_known_digest() {
        let dir = scratch("known");
        let file = dir.join("abc");
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(
            sha256(&file, &mut |_| {}).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_right_file_passes_and_a_changed_one_does_not() {
        let dir = scratch("check");
        let file = dir.join("test.gguf");
        std::fs::write(&file, b"weights").unwrap();
        let pin = pin_for(b"weights");
        assert_eq!(check(&file, &pin, &mut |_| {}), Ok(()));

        std::fs::write(&file, b"weightz").unwrap();
        let err = check(&file, &pin, &mut |_| {}).unwrap_err();
        assert!(err.contains("does not match its pin"), "{err}");

        std::fs::write(&file, b"short").unwrap();
        let err = check(&file, &pin, &mut |_| {}).unwrap_err();
        assert!(
            err.contains("bytes"),
            "a size mismatch is caught before hashing: {err}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stamp_holds_until_the_file_changes() {
        let dir = scratch("stamp");
        let file = dir.join("test.gguf");
        std::fs::write(&file, b"weights").unwrap();
        let pin = pin_for(b"weights");

        assert!(!stamped(&file, &pin), "no stamp yet");
        stamp(&file, &pin).unwrap();
        assert!(stamped(&file, &pin));

        // Replaced with a different file under the same name: a new inode.
        let replacement = dir.join("other");
        std::fs::write(&replacement, b"weightz").unwrap();
        std::fs::rename(&replacement, &file).unwrap();
        assert!(
            !stamped(&file, &pin),
            "a swapped file is not trusted on its name"
        );

        // A stamp for another pin does not vouch for this one.
        stamp(&file, &pin).unwrap();
        assert!(!stamped(&file, &pin_for(b"something else")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
