#!/bin/sh
# Attach and pin the self-preservation floor. Runs from omnia-guard.service,
# before omniad, outside the guarded cgroup -- the loader must not be subject to
# the rules it installs, or it could not install them.
#
# Exits non-zero if the floor cannot be established. omniad then refuses to
# claim the executor role, and the system runs observe-only. That is the
# intended failure mode: no floor, no autonomy.
set -eu

BPFFS=/sys/fs/bpf
PIN=$BPFFS/omnia
OBJ=/usr/lib/omnia/bpf/omnia_guard.bpf.o
PROBES=/usr/lib/omnia/bpf/omnia_probes.bpf.o
POPULATE=/usr/lib/omnia/omnia-guard-populate

log() { echo "omnia-guard: $*" >&2; }

# Everything that can be checked is checked before anything is attached. The
# guard's rules live in maps, and an attached guard with empty maps guards
# nothing: task_is_guarded() is false for every task. Attaching first and
# failing on the populate step afterwards would leave exactly that behind --
# programs pinned and running, protecting nobody, with the service marked
# failed as though nothing had been loaded.
if [ ! -x "$POPULATE" ]; then
	log "$POPULATE is missing: the guard would load with empty maps and enforce nothing"
	exit 1
fi
for obj in "$OBJ" "$PROBES"; do
	[ -r "$obj" ] || { log "missing $obj"; exit 1; }
done

if ! mountpoint -q "$BPFFS"; then
	mount -t bpf bpf "$BPFFS" || { log "no bpffs at $BPFFS"; exit 1; }
fi

if ! grep -qw bpf /sys/kernel/security/lsm 2>/dev/null; then
	log "BPF LSM is not enabled in this kernel (CONFIG_LSM must include 'bpf')"
	log "boot with lsm=...,bpf on the kernel command line to enable autonomy"
	exit 1
fi

rm -rf "$PIN"
mkdir -p "$PIN"

log "loading guard programs"
bpftool prog loadall "$OBJ" "$PIN/guard" autoattach

log "loading telemetry probes"
bpftool prog loadall "$PROBES" "$PIN/probes" autoattach

# Populate the maps: which cgroup is guarded, which device is the boot disk,
# which inodes are protected. It has to resolve the systemd cgroup path, the
# boot device behind /, and stat a path list. Not written yet, which is why
# omnia-guard.service ships disabled; see the check at the top.
"$POPULATE"

chmod 0700 "$PIN"
log "floor active"
