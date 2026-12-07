// SPDX-License-Identifier: GPL-2.0
/*
 * Omnia self-preservation floor.
 *
 * Omnia runs fully autonomously: a root daemon acts on the system without
 * asking a human. The never-list therefore cannot live in that daemon. A rule
 * a process enforces on itself is one bad generation, one prompt injection or
 * one config edit away from not existing.
 *
 * These BPF LSM programs are attached and pinned at boot by omnia-guard.service
 * -- which runs BEFORE omniad and is not writable by it -- and enforce the
 * floor below the daemon. omniad refuses to claim the executor role if
 * OMNIA_IOC_GUARD does not report OMNIA_GUARD_ACTIVE, so the system cannot be
 * autonomous and unguarded at the same time.
 *
 * Scope is deliberately narrow. This is not a sandbox and does not try to be
 * one: it is the short list of actions from which there is no recovery on an
 * unattended machine.
 *
 *   1. Writing to the boot block device or its partition table
 *   2. Deleting the undo journal that makes every other action reversible
 *   3. Detaching or deleting the guard's own programs, links and maps
 *   4. Unmounting the root filesystem
 *   5. Touching the paths that keep a human able to get back in
 *      (sshd configuration and host keys, authorized_keys, sudoers, PAM)
 *
 * Who is guarded, what is protected and which devices are the boot disk are
 * all data, written into the maps below by omnia-guard-populate at boot. The
 * programs only match. A protected inode can be:
 *
 *   - unwritable, or append-only (the change ledger);
 *   - undeletable: no unlink, rmdir, rename away or rename over;
 *   - a sealed directory (`recurse`): nothing in it may be removed, and
 *     nothing new may appear in it -- no create, mkdir, mknod, symlink, hard
 *     link or rename into it. Protecting sudoers is worth nothing if a new
 *     file can be dropped into /etc/sudoers.d.
 *
 * and a protected inode's size, mode, owner and attribute flags are not
 * changed: truncate(2) never opens the file, and chmod 0666 on
 * authorized_keys locks a person out as surely as rewriting it.
 *
 * Everything else is the userspace budget/undo layer's problem.
 *
 * Requires CONFIG_BPF_LSM and "bpf" in CONFIG_LSM (Ubuntu ships both).
 */

#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>
#include <bpf/bpf_core_read.h>

#include "omnia_bpf.h"

char LICENSE[] SEC("license") = "GPL";

#ifndef EPERM
#define EPERM 1
#endif

/* Open flags. Redefined locally: vmlinux.h does not carry uapi fcntl bits. */
#define OMNIA_O_ACCMODE	00000003
#define OMNIA_O_WRONLY	00000001
#define OMNIA_O_RDWR	00000002
#define OMNIA_O_TRUNC	00001000
#define OMNIA_O_APPEND	00002000

/* Attribute-flag ioctls: FS_IOC_SETFLAGS (native and 32-bit width) and
 * FS_IOC_FSSETXATTR. The ledger is made append-only (chattr +a) at boot. */
#define OMNIA_FS_IOC_SETFLAGS		0x40086602
#define OMNIA_FS_IOC32_SETFLAGS		0x40046602
#define OMNIA_FS_IOC_FSSETXATTR		0x401c5820

#define S_IFMT_MASK	0170000
#define S_IFBLK_VAL	0060000

/* Cgroups subject to the floor: omnia.slice, where omniad and everything it
 * starts run. One entry covers the subtree, because the ancestors of the
 * current cgroup are checked too. Written last by omnia-guard-populate, after
 * every rule is in place, so the guard switches on whole. */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 16);
	__type(key, __u64);
	__type(value, __u8);
} guarded_cgroups SEC(".maps");

/* dev_t of block devices that must never be written by a guarded task. */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 32);
	__type(key, __u32);
	__type(value, __u8);
} protected_devs SEC(".maps");

/* (dev, ino) -> rule. Both the protected files themselves and the directories
 * whose children are protected. */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 512);
	__type(key, struct omnia_inode_key);
	__type(value, struct omnia_inode_rule);
} protected_inodes SEC(".maps");

/* Denials, drained by omnia.kernel.events and merged into the /dev/omnia
 * stream in userspace. They deliberately do not round-trip through the module's
 * OMNIA_IOC_EMIT, which rejects OMNIA_EV_GUARD_DENY: the one event type that
 * attests enforcement must not be forgeable by a userspace writer. */
struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 * 1024);
} guard_denials SEC(".maps");

/* Cumulative counters, read by omni doctor. Index = enum omnia_guard_rule. */
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, OMNIA_RULE_MAX);
	__type(key, __u32);
	__type(value, __u64);
} guard_counters SEC(".maps");

/* The host's mount namespace, by its inode number (/proc/1/ns/mnt). An
 * unmount in a unit's private namespace changes that unit's view and nothing
 * else -- systemd does exactly that to hide /sys/fs/bpf from a sandboxed
 * service -- so only the host's mounts are protected. Zero, before the
 * populator has run, means every namespace counts as the host's. */
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, __u32);
	__type(value, __u32);
} host_mnt_ns SEC(".maps");

static __always_inline int task_is_guarded(void)
{
	__u64 cgid = bpf_get_current_cgroup_id();

	if (bpf_map_lookup_elem(&guarded_cgroups, &cgid))
		return 1;

	/* Walk up: a helper the daemon forked lands in a child cgroup. Depth is
	 * bounded because the verifier requires it; six levels covers
	 * /sys/fs/cgroup/system.slice/omniad.service/<sub>. */
#pragma unroll
	for (int level = 1; level <= 6; level++) {
		__u64 ancestor = bpf_get_current_ancestor_cgroup_id(level);

		if (!ancestor)
			break;
		if (bpf_map_lookup_elem(&guarded_cgroups, &ancestor))
			return 1;
	}
	return 0;
}

static __always_inline void bump(__u32 rule)
{
	__u64 *count = bpf_map_lookup_elem(&guard_counters, &rule);

	if (count)
		__sync_fetch_and_add(count, 1);
}

static __always_inline int deny(__u32 rule, __u32 dev, __u64 ino,
				const char *target)
{
	struct omnia_guard_denial *d;

	bump(rule);

	d = bpf_ringbuf_reserve(&guard_denials, sizeof(*d), 0);
	if (d) {
		d->ts_ns = bpf_ktime_get_ns();
		d->cgroup_id = bpf_get_current_cgroup_id();
		d->pid = bpf_get_current_pid_tgid() >> 32;
		d->uid = bpf_get_current_uid_gid();
		d->rule = rule;
		d->dev = dev;
		d->ino = ino;
		bpf_get_current_comm(&d->comm, sizeof(d->comm));
		d->target[0] = '\0';
		if (target)
			bpf_probe_read_kernel_str(&d->target, sizeof(d->target), target);
		bpf_ringbuf_submit(d, 0);
	}

	return -EPERM;
}

/* ---- 1 & 5: opening the boot device, or a protected file, for write ------ */

SEC("lsm/file_open")
int BPF_PROG(omnia_file_open, struct file *file)
{
	struct inode *inode;
	struct super_block *sb;
	umode_t mode;
	__u32 dev;
	__u64 ino;
	unsigned int f_flags;
	struct omnia_inode_key key = {};
	struct omnia_inode_rule *rule;

	if (!task_is_guarded())
		return 0;

	inode = BPF_CORE_READ(file, f_inode);
	if (!inode)
		return 0;

	f_flags = BPF_CORE_READ(file, f_flags);
	if (!(f_flags & (OMNIA_O_WRONLY | OMNIA_O_RDWR | OMNIA_O_TRUNC)))
		return 0;	/* read-only opens are always fine */

	mode = BPF_CORE_READ(inode, i_mode);
	ino = BPF_CORE_READ(inode, i_ino);
	sb = BPF_CORE_READ(inode, i_sb);
	dev = BPF_CORE_READ(sb, s_dev);

	/* Rule 1: raw write to a protected block device. This is the one that
	 * turns a bad decision into a machine that does not boot. */
	if ((mode & S_IFMT_MASK) == S_IFBLK_VAL) {
		__u32 rdev = BPF_CORE_READ(inode, i_rdev);

		if (bpf_map_lookup_elem(&protected_devs, &rdev))
			return deny(OMNIA_RULE_BOOT_DEVICE, rdev, ino, NULL);
	}

	/* Rule 5, and the ledger: protected files. Some may not be written at
	 * all (sshd keys, sudoers, console); the ledger may only be appended to. */
	key.dev = dev;
	key.ino = ino;
	rule = bpf_map_lookup_elem(&protected_inodes, &key);
	if (rule && rule->deny_write == OMNIA_WRITE_DENIED)
		return deny(rule->rule, dev, ino, NULL);
	if (rule && rule->deny_write == OMNIA_WRITE_APPEND_ONLY &&
	    ((f_flags & OMNIA_O_TRUNC) || !(f_flags & OMNIA_O_APPEND)))
		return deny(rule->rule, dev, ino, NULL);

	return 0;
}

/* ---- 2: deleting the undo journal --------------------------------------- */

static __always_inline int check_unlink(struct inode *dir, struct dentry *dentry)
{
	struct omnia_inode_key key = {};
	struct omnia_inode_rule *rule;
	struct inode *victim;
	__u32 dev;

	if (!task_is_guarded())
		return 0;

	/* Parent directory marked `recurse`: everything under it is protected,
	 * which is how the whole undo journal is covered by one entry. */
	dev = BPF_CORE_READ(dir, i_sb, s_dev);
	key.dev = dev;
	key.ino = BPF_CORE_READ(dir, i_ino);
	rule = bpf_map_lookup_elem(&protected_inodes, &key);
	if (rule && rule->recurse && rule->deny_unlink)
		return deny(rule->rule, dev, key.ino, NULL);

	/* Or the victim itself is individually protected. */
	victim = BPF_CORE_READ(dentry, d_inode);
	if (!victim)
		return 0;
	key.dev = BPF_CORE_READ(victim, i_sb, s_dev);
	key.ino = BPF_CORE_READ(victim, i_ino);
	rule = bpf_map_lookup_elem(&protected_inodes, &key);
	if (rule && rule->deny_unlink)
		return deny(rule->rule, key.dev, key.ino, NULL);

	return 0;
}

SEC("lsm/inode_unlink")
int BPF_PROG(omnia_inode_unlink, struct inode *dir, struct dentry *dentry)
{
	return check_unlink(dir, dentry);
}

SEC("lsm/inode_rmdir")
int BPF_PROG(omnia_inode_rmdir, struct inode *dir, struct dentry *dentry)
{
	return check_unlink(dir, dentry);
}

SEC("lsm/inode_rename")
int BPF_PROG(omnia_inode_rename, struct inode *old_dir, struct dentry *old_dentry,
	     struct inode *new_dir, struct dentry *new_dentry)
{
	int ret;

	/* Renaming the journal away is deletion with extra steps. */
	ret = check_unlink(old_dir, old_dentry);
	if (ret)
		return ret;
	/* And renaming something over a protected file replaces it: writing a
	 * new sudoers elsewhere and moving it into place is a write to
	 * sudoers by another name. The target is checked as if unlinked. */
	return check_unlink(new_dir, new_dentry);
}

/* ---- sealed directories: nothing new appears in them -------------------- */

static __always_inline int check_create(struct inode *dir)
{
	struct omnia_inode_key key = {};
	struct omnia_inode_rule *rule;

	if (!task_is_guarded())
		return 0;

	key.dev = BPF_CORE_READ(dir, i_sb, s_dev);
	key.ino = BPF_CORE_READ(dir, i_ino);
	rule = bpf_map_lookup_elem(&protected_inodes, &key);
	if (rule && rule->recurse && rule->deny_unlink)
		return deny(rule->rule, key.dev, key.ino, NULL);
	return 0;
}

SEC("lsm/inode_create")
int BPF_PROG(omnia_inode_create, struct inode *dir, struct dentry *dentry,
	     umode_t mode)
{
	return check_create(dir);
}

SEC("lsm/inode_mkdir")
int BPF_PROG(omnia_inode_mkdir, struct inode *dir, struct dentry *dentry,
	     umode_t mode)
{
	return check_create(dir);
}

SEC("lsm/inode_mknod")
int BPF_PROG(omnia_inode_mknod, struct inode *dir, struct dentry *dentry,
	     umode_t mode, dev_t dev)
{
	return check_create(dir);
}

SEC("lsm/inode_symlink")
int BPF_PROG(omnia_inode_symlink, struct inode *dir, struct dentry *dentry,
	     const char *old_name)
{
	return check_create(dir);
}

SEC("lsm/inode_link")
int BPF_PROG(omnia_inode_link, struct dentry *old_dentry, struct inode *dir,
	     struct dentry *new_dentry)
{
	return check_create(dir);
}

/* ---- a protected inode's size, mode, owner and flags -------------------- */

static __always_inline int check_attr(struct inode *inode)
{
	struct omnia_inode_key key = {};
	struct omnia_inode_rule *rule;

	if (!task_is_guarded() || !inode)
		return 0;

	key.dev = BPF_CORE_READ(inode, i_sb, s_dev);
	key.ino = BPF_CORE_READ(inode, i_ino);
	rule = bpf_map_lookup_elem(&protected_inodes, &key);
	if (rule && (rule->deny_write || rule->deny_unlink))
		return deny(rule->rule, key.dev, key.ino, NULL);
	return 0;
}

static __always_inline struct inode *path_inode(const struct path *path)
{
	return BPF_CORE_READ(path, dentry, d_inode);
}

SEC("lsm/path_truncate")
int BPF_PROG(omnia_path_truncate, const struct path *path)
{
	return check_attr(path_inode(path));
}

SEC("lsm/file_truncate")
int BPF_PROG(omnia_file_truncate, struct file *file)
{
	return check_attr(BPF_CORE_READ(file, f_inode));
}

SEC("lsm/path_chmod")
int BPF_PROG(omnia_path_chmod, const struct path *path, umode_t mode)
{
	return check_attr(path_inode(path));
}

/* The owner arguments are structs, which BPF_PROG cannot take by value, and
 * the check does not need them: only the path is declared. */
SEC("lsm/path_chown")
int BPF_PROG(omnia_path_chown, const struct path *path)
{
	return check_attr(path_inode(path));
}

/* chattr -a on the ledger would undo the one property the kernel itself
 * enforces for it. Every other ioctl passes. */
SEC("lsm/file_ioctl")
int BPF_PROG(omnia_file_ioctl, struct file *file, unsigned int cmd,
	     unsigned long arg)
{
	if (cmd != OMNIA_FS_IOC_SETFLAGS && cmd != OMNIA_FS_IOC32_SETFLAGS &&
	    cmd != OMNIA_FS_IOC_FSSETXATTR)
		return 0;
	return check_attr(BPF_CORE_READ(file, f_inode));
}

/* ---- 3: the guard protecting itself ------------------------------------- */

SEC("lsm/bpf")
int BPF_PROG(omnia_bpf_cmd, int cmd, union bpf_attr *attr, unsigned int size)
{
	if (!task_is_guarded())
		return 0;

	/* A guarded task has no legitimate reason to detach programs, delete
	 * map elements or unpin links -- it consumes the guard's output, it
	 * does not administer it. The loader runs outside the guarded cgroup. */
	switch (cmd) {
	case BPF_PROG_DETACH:
	case BPF_LINK_DETACH:
	case BPF_MAP_DELETE_ELEM:
	case BPF_MAP_UPDATE_ELEM:
	case BPF_OBJ_PIN:
		return deny(OMNIA_RULE_GUARD_SELF, 0, 0, NULL);
	default:
		return 0;
	}
}

/* ---- 4: unmounting the root filesystem ---------------------------------- */

static __always_inline int in_host_namespace(struct vfsmount *mnt)
{
	__u32 zero = 0;
	__u32 *host = bpf_map_lookup_elem(&host_mnt_ns, &zero);
	struct mount *m;

	if (!host || !*host)
		return 1;
	/* container_of(mnt, struct mount, mnt), with the offset relocated
	 * for the running kernel. */
	m = (struct mount *)((unsigned long)mnt -
			     bpf_core_field_offset(struct mount, mnt));
	return BPF_CORE_READ(m, mnt_ns, ns.inum) == *host;
}

SEC("lsm/sb_umount")
int BPF_PROG(omnia_sb_umount, struct vfsmount *mnt, int flags)
{
	struct dentry *root, *sb_root;

	if (!task_is_guarded() || !in_host_namespace(mnt))
		return 0;

	root = BPF_CORE_READ(mnt, mnt_root);
	sb_root = BPF_CORE_READ(mnt, mnt_sb, s_root);
	if (root && root == sb_root) {
		__u32 dev = BPF_CORE_READ(mnt, mnt_sb, s_dev);
		struct omnia_inode_key key = {
			.dev = dev,
			.ino = BPF_CORE_READ(root, d_inode, i_ino),
		};

		if (bpf_map_lookup_elem(&protected_inodes, &key))
			return deny(OMNIA_RULE_ROOT_UMOUNT, dev, key.ino, NULL);
	}
	return 0;
}
