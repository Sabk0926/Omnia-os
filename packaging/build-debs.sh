#!/bin/sh
# Build Omnia's own packages.
#
#   packaging/build-debs.sh [OUT_DIR]      default: packaging/out
#
# Produces, for the build host's architecture:
#
#   omnia-cli          /usr/bin/omni
#   omnia-kmod-dkms    the kernel module as DKMS source, rebuilt per kernel
#   omnia-bpf          the CO-RE BPF objects and the guard loader (guard disabled)
#   omnia-selftest     the boot self-test, gated on the kernel command line
#   omnia              metapackage: cli + kmod + bpf
#
# Not packaged, on purpose: omniad and omnia-modeld. Both are stubs that print
# "not implemented" and exit, and a daemon package whose service fails on every
# boot is worse than no package. They join this list when they do something.
# The same goes for a model: nothing serves one yet.
#
# Maintainer defaults to the repository owner's GitHub noreply address, which
# is already public in the git history. Override with DEBFULLNAME / DEBEMAIL.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
DISTRO=$(cd "$HERE/.." && pwd)
OUT=${1:-$HERE/out}
VERSION=$(cat "$DISTRO/VERSION")
ARCH=$(dpkg --print-architecture)
MAINTAINER="${DEBFULLNAME:-Sabk0926} <${DEBEMAIL:-136419096+Sabk0926@users.noreply.github.com}>"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

log() { echo "build-debs: $*" >&2; }
die() { log "$*"; exit 1; }

# --- preconditions ---------------------------------------------------------

# dkms.conf carries its own version, and DKMS installs the module under
# /usr/src/<name>-<version>. If the two drift, postinst asks DKMS for a version
# that is not on disk and the module silently never builds.
kmod_version=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' "$DISTRO/kernel/omnia-kmod/dkms.conf")
[ "$kmod_version" = "$VERSION" ] ||
	die "dkms.conf says $kmod_version but VERSION says $VERSION; make them agree"

# bpftool: /usr/sbin/bpftool is a wrapper that looks for a build matching the
# *running* kernel, which fails in a container or on a custom kernel. Use a
# real binary directly. See kernel/BUILDING.md.
if [ -z "${BPFTOOL:-}" ]; then
	for candidate in /usr/lib/linux-tools/*/bpftool; do
		[ -x "$candidate" ] && BPFTOOL=$candidate
	done
fi
[ -n "${BPFTOOL:-}" ] || die "no bpftool found; apt install linux-tools-generic"
command -v clang >/dev/null || die "no clang; apt install clang"
# The BPF programs include libbpf's helper headers. Only the headers: nothing
# links against libbpf, and the image ships none (see DESIGN.md).
[ -r /usr/include/bpf/bpf_helpers.h ] || die "no BPF helper headers; apt install libbpf-dev"
command -v cargo >/dev/null || die "no cargo"

mkdir -p "$OUT"
rm -f "$OUT"/*.deb

# --- helpers ---------------------------------------------------------------

# A native package's changelog, which lintian requires and dpkg does not.
changelog() {
	package=$1
	dest=$2
	mkdir -p "$(dirname "$dest")"
	{
		echo "$package ($VERSION) noble; urgency=medium"
		echo
		echo "  * Built from https://github.com/Sabk0926/omnia-os."
		echo
		echo " -- $MAINTAINER  $(date -R)"
	} | gzip -9n > "$dest"
}

copyright() {
	package=$1
	licence=$2
	dir=$3/usr/share/doc/$package
	mkdir -p "$dir"
	case "$licence" in
	GPL-2.0) common=/usr/share/common-licenses/GPL-2 ;;
	GPL-3.0+) common=/usr/share/common-licenses/GPL-3 ;;
	esac
	cat > "$dir/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: omnia
Source: https://github.com/Sabk0926/omnia-os

Files: *
Copyright: 2026 Sabk0926
License: $licence
 On Debian and Ubuntu systems, the full text of this licence is in
 $common.
EOF
	changelog "$package" "$dir/changelog.gz"
}

# Write DEBIAN/control, install maintainer scripts with the version filled in,
# checksum the payload, and build.
finish() {
	package=$1
	root=$2
	control=$3
	mkdir -p "$root/DEBIAN"
	printf '%s\n' "$control" > "$root/DEBIAN/control"
	for script in postinst prerm postrm; do
		if [ -f "$HERE/$package/$script" ]; then
			sed "s/@VERSION@/$VERSION/g" "$HERE/$package/$script" > "$root/DEBIAN/$script"
			chmod 0755 "$root/DEBIAN/$script"
		fi
	done
	(cd "$root" && find . -path ./DEBIAN -prune -o -type f -printf '%P\0' |
		sort -z | xargs -0r md5sum > DEBIAN/md5sums)
	[ -s "$root/DEBIAN/md5sums" ] || rm -f "$root/DEBIAN/md5sums"
	# Anything under /etc is the admin's to edit, so dpkg must keep their
	# edits on upgrade rather than overwrite them.
	if [ -d "$root/etc" ]; then
		(cd "$root" && find etc -type f -printf '/%p\n' | sort) > "$root/DEBIAN/conffiles"
	fi
	find "$root" -type d -exec chmod 0755 {} +
	dpkg-deb --root-owner-group -Zxz --build "$root" "$OUT" >/dev/null
	log "built $package"
}

# --- omnia-cli -------------------------------------------------------------

log "compiling omni (release)"
(cd "$DISTRO/runtime" && cargo build --release --locked -p omni) >&2

root=$WORK/omnia-cli
install -D -m 0755 "$DISTRO/runtime/target/release/omni" "$root/usr/bin/omni"
# Every generated capability unit says Documentation=man:omni(1), so this page
# is not decoration: without it that link points at nothing.
mkdir -p "$root/usr/share/man/man1"
gzip -9n < "$HERE/omnia-cli/omni.1" > "$root/usr/share/man/man1/omni.1.gz"
# The shell hook behind `why`: one dim line after a failed command, and a
# record of what failed. Login shells get it from profile.d; the image also
# sources it from /etc/bash.bashrc, which terminals' non-login shells read.
install -D -m 0644 "$HERE/omnia-cli/shell/omnia.bash" "$root/usr/share/omnia/shell/omnia.bash"
install -D -m 0644 "$HERE/omnia-cli/shell/omnia.zsh" "$root/usr/share/omnia/shell/omnia.zsh"
install -D -m 0644 "$HERE/omnia-cli/shell/profile.sh" "$root/etc/profile.d/omnia.sh"
copyright omnia-cli GPL-3.0+ "$root"

# Let dpkg-shlibdeps work out the library dependencies rather than guessing.
mkdir -p "$WORK/shlibs/debian"
printf 'Source: omnia\n\nPackage: omnia-cli\nArchitecture: any\n' > "$WORK/shlibs/debian/control"
depends=$(cd "$WORK/shlibs" && dpkg-shlibdeps -O "$root/usr/bin/omni" 2>/dev/null |
	sed -n 's/^shlibs:Depends=//p')
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for omni"

finish omnia-cli "$root" "Package: omnia-cli
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: $depends
Recommends: omnia-kmod-dkms, omnia-bpf
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: ask the machine for a capability it does not have yet
 omni turns a request such as \"back up my photos every night\" into a tested,
 sandboxed, uninstallable package. It plans from a vetted library of parts,
 derives the permissions from those parts rather than letting a model declare
 them, proves the result restores correctly, and only then packages it."

# --- omnia-kmod-dkms -------------------------------------------------------

root=$WORK/omnia-kmod-dkms
src=$root/usr/src/omnia-kmod-$VERSION
for file in omnia_kmod.c omnia_abi.h Makefile dkms.conf; do
	install -D -m 0644 "$DISTRO/kernel/omnia-kmod/$file" "$src/$file"
done
install -D -m 0644 "$DISTRO/kernel/omnia-kmod/omnia.modules-load" \
	"$root/usr/lib/modules-load.d/omnia.conf"
copyright omnia-kmod-dkms GPL-2.0 "$root"

finish omnia-kmod-dkms "$root" "Package: omnia-kmod-dkms
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: dkms
Recommends: linux-headers-generic | linux-headers
Section: kernel
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia kernel module (DKMS source)
 The event path between the kernel and the Omnia daemon: a character device,
 a ring of fixed-size events, the executor claim, and a watchdog that raises
 an event when the claimed executor stops heartbeating. Built by DKMS for
 every installed kernel with headers, and rebuilt on every kernel upgrade.
 .
 On a machine with Secure Boot enabled, the module loads only after DKMS's
 signing key has been enrolled with mokutil."

# --- omnia-bpf -------------------------------------------------------------

log "compiling BPF objects with $BPFTOOL"
cp -r "$DISTRO/kernel/bpf" "$WORK/bpf-build"
make -s -C "$WORK/bpf-build" BPFTOOL="$BPFTOOL" all >&2

root=$WORK/omnia-bpf
for object in omnia_guard.bpf.o omnia_probes.bpf.o; do
	# Checked here as well as in the Makefile: an earlier Makefile truncated
	# every object to zero bytes and hid the error, and the empty files were
	# packaged and shipped without complaint until a booted image refused them.
	magic=$(head -c 4 "$WORK/bpf-build/$object" | od -An -c | tr -d ' ')
	[ "$magic" = '177ELF' ] || die "$object is not an ELF object"
	install -D -m 0644 "$WORK/bpf-build/$object" "$root/usr/lib/omnia/bpf/$object"
done
# eBPF objects are ELF files for the BPF machine, so lintian reads them as
# binaries built for the wrong architecture. They are bytecode the kernel
# verifies and loads, not code the CPU executes. Overridden for exactly these
# two paths rather than suppressed globally, so a real misbuilt binary elsewhere
# in this package still fails the build.
install -d "$root/usr/share/lintian/overrides"
printf 'omnia-bpf: binary-from-other-architecture [usr/lib/omnia/bpf/%s]\n' \
	omnia_guard.bpf.o omnia_probes.bpf.o > "$root/usr/share/lintian/overrides/omnia-bpf"
install -D -m 0755 "$DISTRO/kernel/bpf/omnia-guard-load.sh" "$root/usr/lib/omnia/omnia-guard-load"
install -D -m 0644 "$HERE/omnia-bpf/omnia-guard.service" \
	"$root/usr/lib/systemd/system/omnia-guard.service"
copyright omnia-bpf GPL-2.0 "$root"

# Architecture-specific even though BPF is its own instruction set: the objects
# are compiled with __TARGET_ARCH_<arch>, which fixes how they read registers
# out of pt_regs. An x86 object on arm64 would load and read the wrong values.
finish omnia-bpf "$root" "Package: omnia-bpf
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: linux-tools-common
Recommends: linux-tools-generic
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia BPF telemetry probes and self-preservation floor
 CO-RE BPF objects: telemetry probes, and the BPF-LSM guard that stops the
 Omnia executor from damaging the system it is meant to maintain. The guard
 needs 'bpf' in the kernel's LSM list (lsm=...,bpf on the command line).
 .
 omnia-guard.service ships disabled. It guards the executor daemon, which is
 not packaged yet, and it refuses to attach until its map populator exists,
 because a guard with empty maps would enforce nothing."

# --- omnia-selftest --------------------------------------------------------

root=$WORK/omnia-selftest
install -D -m 0755 "$HERE/omnia-selftest/omnia-selftest" "$root/usr/lib/omnia/omnia-selftest"
install -D -m 0644 "$HERE/omnia-selftest/omnia-selftest.service" \
	"$root/usr/lib/systemd/system/omnia-selftest.service"
copyright omnia-selftest GPL-3.0+ "$root"

finish omnia-selftest "$root" "Package: omnia-selftest
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: omnia (= $VERSION), systemd
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia boot self-test
 Proves an installed Omnia system on the machine it is installed on: the
 module loads, the BPF programs pass the verifier and attach, and a generated
 capability is built, installed, run by systemd, deduplicated and removed
 cleanly. Runs only when 'omnia.selftest' is on the kernel command line."

# --- omnia (metapackage) ---------------------------------------------------

root=$WORK/omnia
mkdir -p "$root/usr/share/doc/omnia"
copyright omnia GPL-3.0+ "$root"

finish omnia "$root" "Package: omnia
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: omnia-cli (>= $VERSION), omnia-kmod-dkms (= $VERSION), omnia-bpf (>= $VERSION)
Section: metapackages
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: userspace and kernel components of Omnia OS
 Installs the omni command, the Omnia kernel module (built by DKMS) and the
 BPF objects."

# --- check -----------------------------------------------------------------

if command -v lintian >/dev/null; then
	log "lintian"
	lintian --tag-display-limit 0 --suppress-tags-from-file "$HERE/lintian-accepted" \
		"$OUT"/*.deb >&2 || die "lintian reported errors"
fi

ls -1 "$OUT"/*.deb
