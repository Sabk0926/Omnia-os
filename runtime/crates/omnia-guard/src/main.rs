//! omnia-guard-populate: fill the guard's maps, check its hooks, and tell the
//! kernel module what was established.
//!
//! Run once per boot by omnia-guard-load, after the programs are attached
//! and before omniad starts. The order inside matters:
//!
//!   1. every protection rule is written: boot devices, protected inodes;
//!   2. the maps are read back and counted;
//!   3. only then is omnia.slice added to the guarded set -- until that one
//!      entry exists the programs match nobody, so the guard switches on
//!      whole rather than rule by rule;
//!   4. the attached hooks are counted, and the module is told Active only if
//!      every one is there and every map holds what was written.
//!
//! The report is sealed in the module: the first one of the boot stands, and
//! so does the first executor claim, so the process the guard constrains can
//! never be the one that says it is there.

mod bpftool;
mod devices;
mod plan;

use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};

use omnia_abi::{GuardState, GuardStatus};
use omnia_kernel::OmniaDevice;

use bpftool::{update_line, Bpftool};
use plan::{Plan, Root, MAX_INODES, PIN, SLICE};

const DEVICE: &str = "/dev/omnia";
const CGROUP2_SUPER_MAGIC: i64 = 0x6367_7270;
const MAX_DEVICES: usize = 32;

/// Every program in omnia_guard.bpf.c, by the name bpftool pins its link
/// under. Active means all of them.
const PROGRAMS: [&str; 16] = [
    "omnia_file_open",
    "omnia_inode_unlink",
    "omnia_inode_rmdir",
    "omnia_inode_rename",
    "omnia_inode_create",
    "omnia_inode_mkdir",
    "omnia_inode_mknod",
    "omnia_inode_symlink",
    "omnia_inode_link",
    "omnia_path_truncate",
    "omnia_file_truncate",
    "omnia_path_chmod",
    "omnia_path_chown",
    "omnia_file_ioctl",
    "omnia_bpf_cmd",
    "omnia_sb_umount",
];

const USAGE: &str = "\
usage: omnia-guard-populate             fill the guard's maps and report it
       omnia-guard-populate --plan      show what would be protected; change nothing
       omnia-guard-populate --hooks     count the guard's attached hooks
       omnia-guard-populate --report absent|degraded
                                        report a guard that could not be loaded";

fn say(message: &str) {
    eprintln!("omnia-guard: {message}");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => populate(),
        ["--plan"] => show_plan(),
        ["--hooks"] => show_hooks(),
        ["--report", "absent"] => report_only(GuardState::Absent),
        ["--report", "degraded"] => report_only(GuardState::Degraded),
        ["--help"] | ["-h"] => {
            println!("{USAGE}");
            0
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    };
    std::process::exit(code);
}

fn root() -> Root {
    Root {
        fs: PathBuf::from("/"),
    }
}

/// The guarded cgroup. The cgroup v2 id of a cgroup is its directory's
/// inode number, which is what bpf_get_current_cgroup_id() returns.
fn slice(create: bool) -> Result<(PathBuf, u64), String> {
    use std::os::unix::fs::MetadataExt as _;
    let slice = Path::new(SLICE);
    // systemd makes a slice's cgroup when the slice starts. If it has not
    // yet, making it here is what it would do: systemd adopts a cgroup
    // directory that is already there.
    if create
        && !slice.exists()
        && plan::fs_magic(Path::new("/sys/fs/cgroup")) == Some(CGROUP2_SUPER_MAGIC)
    {
        let _ = std::fs::create_dir(slice);
    }
    let meta = std::fs::metadata(slice)
        .map_err(|e| format!("{SLICE}: {e}; omnia.slice must be started before the guard loads"))?;
    if plan::fs_magic(slice) != Some(CGROUP2_SUPER_MAGIC) {
        return Err(format!(
            "{SLICE} is not on cgroup2; the guard matches cgroup v2 ids only"
        ));
    }
    Ok((slice.to_path_buf(), meta.ino()))
}

/// Everything but the cgroup, which `--plan` can show without.
fn build(create: bool) -> Result<Plan, String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| format!("/proc/self/mountinfo: {e}"))?;
    let devices = devices::boot_devices(&mountinfo, Path::new("/sys"));
    let (inodes, mut notes) = plan::inodes(&root(), create);
    if devices.is_empty() {
        notes.push("no boot block device found: rule 1 protects nothing".into());
    }
    if devices.len() > MAX_DEVICES {
        return Err(format!(
            "{} boot devices, more than the map's {MAX_DEVICES}",
            devices.len()
        ));
    }
    if inodes.len() > MAX_INODES {
        return Err(format!(
            "{} protected inodes, more than the map's {MAX_INODES}",
            inodes.len()
        ));
    }
    Ok(Plan {
        cgroup: None,
        devices,
        inodes,
        notes,
    })
}

fn show_plan() -> i32 {
    match build(false) {
        Ok(mut plan) => {
            match slice(false) {
                Ok(cgroup) => plan.cgroup = Some(cgroup),
                Err(e) => plan.notes.push(e),
            }
            let json = serde_json::json!({
                "guarded_cgroup": plan.cgroup.as_ref().map(|(path, id)| serde_json::json!({
                    "path": path, "id": id,
                })),
                "boot_devices": plan.devices.iter().map(|(label, dev)| serde_json::json!({
                    "device": label, "kernel_dev": dev,
                })).collect::<Vec<_>>(),
                "protected_inodes": plan.inodes.iter().map(|p| serde_json::json!({
                    "path": p.path,
                    "rule": rule_name(p.rule.rule),
                    "write": match p.rule.write {
                        plan::WRITE_DENIED => "denied",
                        plan::WRITE_APPEND_ONLY => "append-only",
                        _ => "allowed",
                    },
                    "undeletable": p.rule.unlink,
                    "sealed": p.rule.recurse,
                    "dev": p.key.dev,
                    "ino": p.key.ino,
                })).collect::<Vec<_>>(),
                "notes": plan.notes,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&json).unwrap_or_default()
            );
            0
        }
        Err(e) => {
            say(&e);
            1
        }
    }
}

fn show_hooks() -> i32 {
    let hooks = count_hooks(&Path::new(PIN).join("guard"));
    println!("{hooks} of {} hooks attached", PROGRAMS.len());
    i32::from(hooks as usize != PROGRAMS.len())
}

fn rule_name(rule: u32) -> &'static str {
    match rule {
        plan::RULE_UNDO_JOURNAL => "undo-journal",
        plan::RULE_GUARD_SELF => "guard-self",
        plan::RULE_ROOT_UMOUNT => "root-umount",
        plan::RULE_ACCESS_PATH => "access-path",
        _ => "other",
    }
}

/// Tell the module. Without it there is nobody to tell, and nothing can
/// claim the executor role either, so that is a warning and not a failure.
fn report(state: GuardState, hooks: u32) -> bool {
    let device = match OmniaDevice::open(Path::new(DEVICE)) {
        Ok(device) => device,
        Err(e) => {
            say(&format!(
                "cannot report the guard ({DEVICE}: {e}); nothing will act on its own"
            ));
            return true;
        }
    };
    let code = match state {
        GuardState::Active => 1,
        GuardState::Degraded => 2,
        _ => 0,
    };
    let status = GuardStatus {
        state: code,
        hooks_attached: hooks,
        ..GuardStatus::default()
    };
    match device.set_guard(&status) {
        Ok(()) => {
            say(&format!("reported {state} with {hooks} hooks"));
            true
        }
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
            let current = device.guard().map(|g| g.state().to_string());
            say(&format!(
                "the module already holds this boot's report ({}); it stands",
                current.unwrap_or_else(|e| e.to_string())
            ));
            false
        }
        Err(e) => {
            say(&format!("reporting to {DEVICE}: {e}"));
            false
        }
    }
}

fn report_only(state: GuardState) -> i32 {
    if report(state, 0) {
        0
    } else {
        1
    }
}

/// chattr +a: the kernel itself then refuses truncation, overwrites, a
/// cleared O_APPEND and removal, for everyone. The guard keeps the executor
/// from undoing it.
fn make_append_only(path: &Path) -> Result<(), String> {
    const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
    const FS_IOC_SETFLAGS: libc::c_ulong = 0x4008_6602;
    const FS_APPEND_FL: libc::c_int = 0x20;
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut flags: libc::c_int = 0;
    // SAFETY: both ioctls take a pointer to an int the call reads or fills.
    unsafe {
        #[allow(clippy::useless_conversion)]
        if libc::ioctl(
            file.as_raw_fd(),
            FS_IOC_GETFLAGS.try_into().unwrap(),
            &mut flags,
        ) != 0
        {
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        if flags & FS_APPEND_FL != 0 {
            return Ok(());
        }
        flags |= FS_APPEND_FL;
        #[allow(clippy::useless_conversion)]
        if libc::ioctl(
            file.as_raw_fd(),
            FS_IOC_SETFLAGS.try_into().unwrap(),
            &flags,
        ) != 0
        {
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn populate() -> i32 {
    let bpftool = Bpftool::from_env();
    let maps = Path::new(PIN).join("maps");
    let links = Path::new(PIN).join("guard");

    let plan = match slice(true).and_then(|cgroup| {
        let mut plan = build(true)?;
        plan.cgroup = Some(cgroup);
        Ok(plan)
    }) {
        Ok(plan) => plan,
        Err(e) => {
            say(&e);
            report(GuardState::Degraded, count_hooks(&links));
            return 1;
        }
    };
    for note in &plan.notes {
        say(note);
    }
    if let Err(e) = make_append_only(&Path::new("/").join(plan::LEDGER.trim_start_matches('/'))) {
        say(&format!(
            "the ledger cannot be made append-only ({e}); the guard still refuses \
             the executor anything but appends"
        ));
    }

    // 1. The rules.
    let devs = maps.join("protected_devs");
    let inodes = maps.join("protected_inodes");
    let mut batch = String::new();
    // The host's mount namespace: unmounts elsewhere are a unit's own view.
    match host_mount_namespace() {
        Ok(inum) => batch.push_str(&update_line(
            &maps.join("host_mnt_ns"),
            &0u32.to_ne_bytes(),
            &inum.to_ne_bytes(),
        )),
        Err(e) => say(&format!(
            "{e}; unmounts are refused in every namespace, the strict default"
        )),
    }
    for (_, dev) in &plan.devices {
        batch.push_str(&update_line(&devs, &dev.to_ne_bytes(), &[1]));
    }
    for protected in &plan.inodes {
        batch.push_str(&update_line(
            &inodes,
            &protected.key.to_bytes(),
            &protected.rule.to_bytes(),
        ));
    }
    let written = bpftool.batch(&batch);

    // 2. Read back.
    let counted = written.and_then(|()| {
        let found = (bpftool.entries(&devs)?, bpftool.entries(&inodes)?);
        let wanted = (plan.devices.len(), plan.inodes.len());
        if found == wanted {
            Ok(())
        } else {
            Err(format!(
                "the maps hold {} devices and {} inodes, not {} and {}",
                found.0, found.1, wanted.0, wanted.1
            ))
        }
    });

    // 3. Switch it on.
    let cgroups = maps.join("guarded_cgroups");
    let switched = counted.and_then(|()| {
        let (_, id) = plan.cgroup.as_ref().ok_or("no guarded cgroup")?;
        bpftool.batch(&update_line(&cgroups, &id.to_ne_bytes(), &[1]))?;
        match bpftool.entries(&cgroups)? {
            1 => Ok(()),
            n => Err(format!("guarded_cgroups holds {n} entries, not 1")),
        }
    });

    // 4. Count the hooks, and say.
    let hooks = count_hooks(&links);
    let state = match &switched {
        Ok(()) if hooks as usize == PROGRAMS.len() => GuardState::Active,
        Ok(()) => {
            say(&format!(
                "{hooks} of {} hooks are attached; the guard is degraded",
                PROGRAMS.len()
            ));
            GuardState::Degraded
        }
        Err(e) => {
            say(e);
            GuardState::Degraded
        }
    };
    if state == GuardState::Active {
        say(&format!(
            "guarding {} ({} boot devices, {} protected inodes, {hooks} hooks)",
            SLICE,
            plan.devices.len(),
            plan.inodes.len()
        ));
    }
    let reported = report(state, hooks);
    if state == GuardState::Active && reported {
        0
    } else {
        1
    }
}

/// PID 1's mount namespace, by the inode number the kernel gives it.
fn host_mount_namespace() -> Result<u32, String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata("/proc/1/ns/mnt").map_err(|e| format!("/proc/1/ns/mnt: {e}"))?;
    u32::try_from(meta.ino())
        .map_err(|_| format!("/proc/1/ns/mnt: inode {} is not 32-bit", meta.ino()))
}

/// How many of the guard's programs are attached, and why each missing one
/// is missing.
fn count_hooks(links: &Path) -> u32 {
    let mut attached = 0;
    for name in PROGRAMS {
        match bpftool::linked_program(&links.join(name)) {
            Ok(_) => attached += 1,
            Err(e) => say(&e),
        }
    }
    attached
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list here and the programs in the object must agree, or Active
    /// is unreachable (or reached with a hook missing).
    #[test]
    fn every_program_in_the_source_is_counted() {
        let source = include_str!("../../../../kernel/bpf/omnia_guard.bpf.c");
        let mut names: Vec<&str> = source
            .lines()
            .filter_map(|line| line.strip_prefix("int BPF_PROG("))
            .filter_map(|rest| rest.split(',').next())
            .map(|name| name.trim_end_matches(')'))
            .collect();
        names.sort_unstable();
        let mut listed = PROGRAMS.to_vec();
        listed.sort_unstable();
        assert_eq!(names, listed);
    }
}
