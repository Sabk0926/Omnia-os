#!/bin/sh
# Attach and pin the self-preservation floor, fill its maps, and tell the
# kernel module what was established. Runs from omnia-guard.service, before
# omniad, outside the guarded cgroup -- the loader must not be subject to the
# rules it installs, or it could not install them.
#
# Once per boot. The module seals the first report, so a second run could
# not correct it anyway; and tearing a running guard down to load it again
# would leave the executor unguarded in between while the module still said
# Active. Loading a new guard object takes a reboot.
#
# Outcomes, each one reported to the module so omniad reads it:
#   - no BPF LSM in this kernel: Absent, exit 0. A supported way to run --
#     a stock Ubuntu kernel command line -- and the system observes only.
#   - anything else short of every hook attached and every map filled:
#     Degraded, exit 1. Something is broken and the unit says so.
#   - all of it: Active, exit 0. omniad may claim the executor role.
set -eu

BPFFS=/sys/fs/bpf
PIN=$BPFFS/omnia
OBJ=/usr/lib/omnia/bpf/omnia_guard.bpf.o
PROBES=/usr/lib/omnia/bpf/omnia_probes.bpf.o
POPULATE=/usr/lib/omnia/omnia-guard-populate

log() { echo "omnia-guard: $*" >&2; }

if [ -e "$PIN/guard" ]; then
	log "the guard is already loaded this boot; reboot to load it again"
	exit 0
fi

# Everything that can be checked is checked before anything is attached. An
# attached guard with empty maps guards nothing, and a guard with no
# populator could never be anything else.
if [ ! -x "$POPULATE" ]; then
	log "$POPULATE is missing: the guard would load with empty maps and enforce nothing"
	exit 1
fi

if ! grep -qw bpf /sys/kernel/security/lsm 2>/dev/null; then
	log "BPF LSM is not enabled in this kernel; the system will observe and not act"
	log "to enable autonomy, add lsm=...,bpf to the kernel command line (see INSTALL.md)"
	"$POPULATE" --report absent
	exit 0
fi

degraded() {
	log "$*"
	"$POPULATE" --report degraded || true
	exit 1
}

for obj in "$OBJ" "$PROBES"; do
	[ -r "$obj" ] || degraded "missing $obj"
done

if ! mountpoint -q "$BPFFS"; then
	mount -t bpf bpf "$BPFFS" || degraded "no bpffs at $BPFFS"
fi

rm -rf "$PIN"
mkdir -p "$PIN"
chmod 0700 "$PIN"

log "loading guard programs"
bpftool prog loadall "$OBJ" "$PIN/guard" pinmaps "$PIN/maps" autoattach ||
	degraded "the guard programs did not load"

# Telemetry is not part of the floor: losing it costs visibility, not safety.
log "loading telemetry probes"
bpftool prog loadall "$PROBES" "$PIN/probes" autoattach ||
	log "the telemetry probes did not load; continuing without them"

# Fills the maps -- rules first, the guarded cgroup last -- counts the hooks,
# and reports Active or Degraded itself.
exec "$POPULATE"
