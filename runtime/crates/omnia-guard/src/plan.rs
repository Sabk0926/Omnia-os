//! What the guard protects, worked out from the machine it is on.
//!
//! The BPF programs (kernel/bpf/omnia_guard.bpf.c) only match: who is guarded,
//! which devices are the boot disk and which inodes are protected are all data,
//! and this is where that data comes from. Everything here is computed from
//! paths, so the tests run it against a directory tree built for them.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

// Rule numbers: enum omnia_guard_rule in kernel/bpf/omnia_bpf.h.
pub const RULE_UNDO_JOURNAL: u32 = 2;
pub const RULE_GUARD_SELF: u32 = 3;
pub const RULE_ROOT_UMOUNT: u32 = 4;
pub const RULE_ACCESS_PATH: u32 = 5;

// deny_write: OMNIA_WRITE_* in the same header.
pub const WRITE_ALLOWED: u32 = 0;
pub const WRITE_DENIED: u32 = 1;
pub const WRITE_APPEND_ONLY: u32 = 2;

/// The protected-inode map holds this many entries (omnia_guard.bpf.c).
pub const MAX_INODES: usize = 512;

const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;

/// `struct omnia_inode_key`: the inode as the kernel names it. `dev` is the
/// kernel's own dev_t encoding, which is not the one stat(2) returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct InodeKey {
    pub ino: u64,
    pub dev: u32,
}

impl InodeKey {
    pub fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&self.ino.to_ne_bytes());
        bytes[8..12].copy_from_slice(&self.dev.to_ne_bytes());
        bytes
    }
}

/// `struct omnia_inode_rule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeRule {
    pub rule: u32,
    pub write: u32,
    pub unlink: bool,
    /// A sealed directory: nothing in it is removed, nothing new appears.
    pub recurse: bool,
}

impl InodeRule {
    pub fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&self.rule.to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.write.to_ne_bytes());
        bytes[8..12].copy_from_slice(&u32::from(self.unlink).to_ne_bytes());
        bytes[12..16].copy_from_slice(&u32::from(self.recurse).to_ne_bytes());
        bytes
    }

    /// Two paths can be one inode (a hard link, or the same file reached
    /// twice). The stricter of each part wins; the first rule names it.
    fn merge(self, other: InodeRule) -> InodeRule {
        InodeRule {
            rule: self.rule,
            write: self.write.max(other.write),
            unlink: self.unlink || other.unlink,
            recurse: self.recurse || other.recurse,
        }
    }

    fn sealed(rule: u32) -> InodeRule {
        InodeRule {
            rule,
            write: WRITE_ALLOWED,
            unlink: true,
            recurse: true,
        }
    }

    fn unwritable(rule: u32) -> InodeRule {
        InodeRule {
            rule,
            write: WRITE_DENIED,
            unlink: true,
            recurse: false,
        }
    }

    fn undeletable(rule: u32) -> InodeRule {
        InodeRule {
            rule,
            write: WRITE_ALLOWED,
            unlink: true,
            recurse: false,
        }
    }
}

/// glibc's dev_t to the kernel's: major in the top 12 bits, minor below.
pub fn kernel_dev(dev: u64) -> u32 {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    ((major as u32) << 20) | (minor as u32 & 0xf_ffff)
}

/// The same split from a "major:minor" pair, as /proc and /sys print them.
pub fn kernel_dev_of(major: u32, minor: u32) -> u32 {
    (major << 20) | (minor & 0xf_ffff)
}

#[derive(Debug, Clone)]
pub struct Protected {
    pub path: PathBuf,
    pub key: InodeKey,
    pub rule: InodeRule,
}

/// Everything the maps will hold.
#[derive(Debug, Default)]
pub struct Plan {
    pub cgroup: Option<(PathBuf, u64)>,
    pub devices: Vec<(String, u32)>,
    pub inodes: Vec<Protected>,
    /// Paths that were not there to protect, and other things worth saying.
    pub notes: Vec<String>,
}

/// Where to look. `/` on a real machine; a scratch tree in the tests.
pub struct Root {
    pub fs: PathBuf,
}

impl Root {
    pub fn at(&self, path: &str) -> PathBuf {
        self.fs.join(path.trim_start_matches('/'))
    }

    fn shown(&self, path: &Path) -> PathBuf {
        match path.strip_prefix(&self.fs) {
            Ok(rest) => Path::new("/").join(rest),
            Err(_) => path.to_path_buf(),
        }
    }
}

/// The protected inodes, keyed so that one inode reached by two paths is one
/// entry.
#[derive(Default)]
struct Inodes {
    by_key: BTreeMap<InodeKey, Protected>,
    order: Vec<InodeKey>,
}

impl Inodes {
    fn add(&mut self, path: PathBuf, key: InodeKey, rule: InodeRule) {
        match self.by_key.get_mut(&key) {
            Some(existing) => existing.rule = existing.rule.merge(rule),
            None => {
                self.order.push(key);
                self.by_key.insert(key, Protected { path, key, rule });
            }
        }
    }

    fn into_vec(mut self) -> Vec<Protected> {
        self.order
            .iter()
            .filter_map(|key| self.by_key.remove(key))
            .collect()
    }
}

/// The keys the kernel may see for `path`. Usually one. On overlayfs -- the
/// live image's root -- stat(2) reports a file under its layer's device while
/// the kernel's inode carries the overlay's, so both are installed.
fn keys_of(path: &Path) -> io::Result<Vec<InodeKey>> {
    let meta = fs::metadata(path)?;
    let mut keys = vec![InodeKey {
        ino: meta.ino(),
        dev: kernel_dev(meta.dev()),
    }];
    if !meta.is_dir() && fs_magic(path) == Some(OVERLAYFS_SUPER_MAGIC) {
        if let Some(parent) = path.parent() {
            if fs_magic(parent) == Some(OVERLAYFS_SUPER_MAGIC) {
                // A directory on overlayfs reports the overlay's own device.
                let overlay = kernel_dev(fs::metadata(parent)?.dev());
                let key = InodeKey {
                    ino: meta.ino(),
                    dev: overlay,
                };
                if key != keys[0] {
                    keys.push(key);
                }
            }
        }
    }
    Ok(keys)
}

pub fn fs_magic(path: &Path) -> Option<i64> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `buf` is a statfs the
    // call fills in.
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    Some(buf.f_type as i64)
}

struct Builder<'a> {
    root: &'a Root,
    inodes: Inodes,
    notes: Vec<String>,
}

impl Builder<'_> {
    fn protect(&mut self, path: &Path, rule: InodeRule) -> bool {
        match keys_of(path) {
            Ok(keys) => {
                for key in keys {
                    self.inodes.add(self.root.shown(path), key, rule);
                }
                self.ancestors(path, rule.rule);
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                self.notes
                    .push(format!("{}: {e}", self.root.shown(path).display()));
                false
            }
        }
    }

    /// Renaming /etc/ssh away takes everything in it along without touching
    /// any of their inodes. So each directory above a protected path may not
    /// be removed or renamed either. Only that: what else is in /etc is not
    /// the guard's business.
    fn ancestors(&mut self, path: &Path, rule: u32) {
        let mut current = path.parent();
        while let Some(dir) = current {
            if dir == self.root.fs || !dir.starts_with(&self.root.fs) {
                break;
            }
            if let Ok(keys) = keys_of(dir) {
                for key in keys {
                    self.inodes
                        .add(self.root.shown(dir), key, InodeRule::undeletable(rule));
                }
            }
            current = dir.parent();
        }
    }

    /// A directory nothing may enter or leave, and every file now in it
    /// unwritable.
    fn seal(&mut self, dir: &Path, rule: u32) -> bool {
        if !self.seal_only(dir, rule) {
            return false;
        }
        for entry in sorted_entries(dir) {
            if entry.is_file() {
                self.protect(&entry, InodeRule::unwritable(rule));
            }
        }
        true
    }

    /// A directory nothing may enter or leave, its files left as they are.
    fn seal_only(&mut self, dir: &Path, rule: u32) -> bool {
        dir.is_dir() && self.protect(dir, InodeRule::sealed(rule))
    }

    fn file(&mut self, path: &Path, rule: u32) {
        if !self.protect(path, InodeRule::unwritable(rule)) {
            self.notes.push(format!(
                "{} is not there, so not protected",
                self.root.shown(path).display()
            ));
        }
    }
}

pub fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

/// The ledger the change history lives in, relative to the root.
pub const LEDGER: &str = "/var/lib/omnia/changes.jsonl";
/// Where the loader pins the guard.
pub const PIN: &str = "/sys/fs/bpf/omnia";
/// Where the guarded processes run.
pub const SLICE: &str = "/sys/fs/cgroup/omnia.slice";

/// Work out the inode rules. With `create`, makes the ledger if it is
/// missing: an unprotected ledger that appears later is exactly the gap this
/// closes. Without it (`--plan`), nothing on the machine changes.
pub fn inodes(root: &Root, create: bool) -> (Vec<Protected>, Vec<String>) {
    let mut b = Builder {
        root,
        inodes: Inodes::default(),
        notes: Vec::new(),
    };

    // 5. The ways back in. Not passwd or shadow: installing a package that
    // adds a system user writes both, and that is not a lockout.
    b.file(&root.at("/etc/sudoers"), RULE_ACCESS_PATH);
    b.seal(&root.at("/etc/sudoers.d"), RULE_ACCESS_PATH);
    for dir in ["/etc/ssh", "/etc/ssh/sshd_config.d", "/etc/pam.d"] {
        if !b.seal(&root.at(dir), RULE_ACCESS_PATH) {
            b.notes
                .push(format!("{dir} is not there, so not protected"));
        }
    }
    let mut homes = vec![root.at("/root")];
    homes.extend(
        sorted_entries(&root.at("/home"))
            .into_iter()
            .filter(|p| p.is_dir()),
    );
    for home in homes {
        let ssh = home.join(".ssh");
        // With no ~/.ssh, creating one is how a key gets in, so the home
        // directory itself is sealed: nothing new at its top level. What is
        // already there (.bashrc, ...) stays writable.
        if !b.seal(&ssh, RULE_ACCESS_PATH) {
            b.seal_only(&home, RULE_ACCESS_PATH);
        }
    }

    // 2. The ledger. It is hash-chained, but an empty ledger is a valid one,
    // so it may grow and never shrink.
    let ledger = root.at(LEDGER);
    if create {
        if let Err(e) = ensure_ledger(&ledger) {
            b.notes
                .push(format!("{}: {e}", root.shown(&ledger).display()));
        }
    }
    b.protect(
        &ledger,
        InodeRule {
            rule: RULE_UNDO_JOURNAL,
            write: WRITE_APPEND_ONLY,
            unlink: true,
            recurse: false,
        },
    );

    // 3. The guard's own pins. Removing a link's last pin detaches it.
    let bpffs = root.at("/sys/fs/bpf");
    b.seal(&bpffs, RULE_GUARD_SELF);
    let pin = root.at(PIN);
    b.seal(&pin, RULE_GUARD_SELF);
    for dir in sorted_entries(&pin).into_iter().filter(|p| p.is_dir()) {
        b.seal(&dir, RULE_GUARD_SELF);
    }

    // 4. The root filesystem's root: sb_umount matches the mount's root
    // inode. Last, so the rules above keep their names where they share it.
    b.protect(
        &root.at("/"),
        InodeRule {
            rule: RULE_ROOT_UMOUNT,
            write: WRITE_ALLOWED,
            unlink: false,
            recurse: false,
        },
    );

    (b.inodes.into_vec(), b.notes)
}

fn ensure_ledger(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o640)
        .open(path)
        .map(|_| ())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omnia-guard-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    fn rule_for<'a>(inodes: &'a [Protected], path: &str) -> &'a InodeRule {
        &inodes
            .iter()
            .find(|p| p.path == Path::new(path))
            .unwrap_or_else(|| panic!("{path} is not protected: {inodes:#?}"))
            .rule
    }

    #[test]
    fn kernel_and_glibc_dev_t_differ() {
        // 8:2 (sda2): glibc packs it as 0x802, the kernel as 8 << 20 | 2.
        assert_eq!(kernel_dev(0x0802), (8 << 20) | 2);
        // 259:1 (nvme0n1p1) needs the high bits.
        let glibc = (259u64 & 0xfff) << 8 | 1;
        assert_eq!(kernel_dev(glibc), (259 << 20) | 1);
        // A minor above 255 lands in glibc's upper minor field.
        let glibc = (300u64 & 0xff) | ((300u64 & !0xff) << 12);
        assert_eq!(kernel_dev(glibc), 300);
        assert_eq!(kernel_dev_of(259, 1), (259 << 20) | 1);
    }

    #[test]
    fn the_records_match_the_c_layout() {
        let key = InodeKey {
            ino: 0x0102,
            dev: 0x0304,
        };
        let bytes = key.to_bytes();
        assert_eq!(u64::from_ne_bytes(bytes[0..8].try_into().unwrap()), 0x0102);
        assert_eq!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 0x0304);
        assert_eq!(&bytes[12..], &[0, 0, 0, 0]);

        let rule = InodeRule {
            rule: RULE_UNDO_JOURNAL,
            write: WRITE_APPEND_ONLY,
            unlink: true,
            recurse: false,
        };
        let bytes = rule.to_bytes();
        let word = |i: usize| u32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!([word(0), word(1), word(2), word(3)], [2, 2, 1, 0]);
    }

    #[test]
    fn the_ways_back_in_are_protected() {
        let dir = scratch("access");
        touch(&dir.join("etc/sudoers"));
        touch(&dir.join("etc/sudoers.d/README"));
        touch(&dir.join("etc/ssh/sshd_config"));
        touch(&dir.join("etc/ssh/ssh_host_ed25519_key"));
        touch(&dir.join("etc/ssh/sshd_config.d/50-cloud.conf"));
        touch(&dir.join("etc/pam.d/common-auth"));
        touch(&dir.join("root/.ssh/authorized_keys"));
        touch(&dir.join("home/ada/.bashrc"));
        touch(&dir.join("home/bo/.ssh/authorized_keys"));

        let root = Root { fs: dir.clone() };
        let (inodes, _) = inodes(&root, true);

        for file in [
            "/etc/sudoers",
            "/etc/sudoers.d/README",
            "/etc/ssh/sshd_config",
            "/etc/ssh/ssh_host_ed25519_key",
            "/etc/ssh/sshd_config.d/50-cloud.conf",
            "/etc/pam.d/common-auth",
            "/root/.ssh/authorized_keys",
            "/home/bo/.ssh/authorized_keys",
        ] {
            let rule = rule_for(&inodes, file);
            assert_eq!(rule.rule, RULE_ACCESS_PATH, "{file}");
            assert_eq!(rule.write, WRITE_DENIED, "{file}");
            assert!(rule.unlink, "{file}");
        }
        for sealed in [
            "/etc/sudoers.d",
            "/etc/ssh",
            "/etc/ssh/sshd_config.d",
            "/etc/pam.d",
            "/root/.ssh",
            "/home/bo/.ssh",
            // No ~/.ssh: the home itself, so one cannot be made.
            "/home/ada",
        ] {
            let rule = rule_for(&inodes, sealed);
            assert!(rule.recurse && rule.unlink, "{sealed}: {rule:?}");
        }
        // Sealing a home does not make what is in it unwritable.
        assert!(!inodes.iter().any(|p| p.path.ends_with(".bashrc")));
        // A home with ~/.ssh is not sealed, only kept from being renamed.
        let bo = rule_for(&inodes, "/home/bo");
        assert!(!bo.recurse && bo.unlink, "{bo:?}");
        // /etc may not be renamed away, but what else is in it is free.
        let etc = rule_for(&inodes, "/etc");
        assert_eq!(
            (etc.write, etc.unlink, etc.recurse),
            (WRITE_ALLOWED, true, false)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_ledger_is_created_and_append_only() {
        let dir = scratch("ledger");
        let root = Root { fs: dir.clone() };
        let (inodes, notes) = inodes(&root, true);

        assert!(
            dir.join("var/lib/omnia/changes.jsonl").is_file(),
            "{notes:?}"
        );
        let rule = rule_for(&inodes, LEDGER);
        assert_eq!(rule.rule, RULE_UNDO_JOURNAL);
        assert_eq!(rule.write, WRITE_APPEND_ONLY);
        assert!(rule.unlink && !rule.recurse);
        let parent = rule_for(&inodes, "/var/lib/omnia");
        assert!(parent.unlink && !parent.recurse, "{parent:?}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_guard_pins_are_sealed() {
        let dir = scratch("pins");
        touch(&dir.join("sys/fs/bpf/omnia/guard/omnia_file_open"));
        touch(&dir.join("sys/fs/bpf/omnia/maps/protected_inodes"));
        let root = Root { fs: dir.clone() };
        let (inodes, _) = inodes(&root, true);
        for sealed in [
            "/sys/fs/bpf",
            "/sys/fs/bpf/omnia",
            "/sys/fs/bpf/omnia/guard",
            "/sys/fs/bpf/omnia/maps",
        ] {
            let rule = rule_for(&inodes, sealed);
            assert_eq!(rule.rule, RULE_GUARD_SELF, "{sealed}");
            assert!(rule.recurse && rule.unlink, "{sealed}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_inode_is_one_entry_with_the_stricter_rule() {
        let dir = scratch("links");
        touch(&dir.join("etc/sudoers"));
        fs::create_dir_all(dir.join("etc/sudoers.d")).unwrap();
        // A hard link to sudoers inside sudoers.d: one inode, two paths.
        fs::hard_link(dir.join("etc/sudoers"), dir.join("etc/sudoers.d/again")).unwrap();
        let root = Root { fs: dir.clone() };
        let (inodes, _) = inodes(&root, true);
        let sudoers = inodes
            .iter()
            .filter(|p| p.path == Path::new("/etc/sudoers") || p.path.ends_with("again"))
            .count();
        assert_eq!(sudoers, 1);
        let keys: std::collections::BTreeSet<_> = inodes.iter().map(|p| p.key).collect();
        assert_eq!(keys.len(), inodes.len());
        assert!(inodes.len() <= MAX_INODES);
        fs::remove_dir_all(&dir).unwrap();
    }
}
