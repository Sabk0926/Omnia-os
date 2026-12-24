#!/bin/sh
# Build Omnia's own packages.
#
#   packaging/build-debs.sh [OUT_DIR]      default: packaging/out
#
# Produces, for the build host's architecture:
#
#   omnia-cli          /usr/bin/omni
#   omnia-llama        llama.cpp's llama-server, built from a pinned release
#   omnia-llama-vulkan its Vulkan backend, for GPUs (not in the image)
#   omnia-modeld       the model server that runs it, and its systemd unit
#   omnia-daemon       omniad, which watches the kernel and the machine
#   omnia-kmod-dkms    the kernel module as DKMS source, rebuilt per kernel
#   omnia-bpf          the CO-RE BPF objects, the guard's loader and map populator
#   omnia-selftest     the boot self-test, gated on the kernel command line
#   omnia-installer    omnia-install, which puts the live image on a disk
#   omnia-branding     the login screen and welcome message (image only)
#   omnia-archive-keyring  the update repository's key and apt source, once a
#                      signing key is committed
#   omnia              metapackage: cli + modeld + daemon + kmod + bpf
#
# Not packaged, on purpose: any model. `omnia-modeld fetch` downloads the
# pinned one when someone asks (see DESIGN.md, decision 28).
#
# LLAMA_CACHE=<dir> keeps llama.cpp's source and build there between runs, so
# a rebuild only compiles what changed. CI points it at a cached directory.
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
command -v cmake >/dev/null || die "no cmake; apt install cmake"
# llama.cpp's Vulkan backend compiles its shaders with glslc and needs
# the SPIR-V headers' cmake package to configure.
command -v glslc >/dev/null || die "no glslc; apt install glslc libvulkan-dev spirv-headers"
[ -r /usr/include/vulkan/vulkan.h ] || die "no Vulkan headers; apt install libvulkan-dev"
[ -r /usr/share/cmake/SPIRV-Headers/SPIRV-HeadersConfig.cmake ] || die "no SPIR-V headers; apt install spirv-headers"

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

# The MIT licence's text, indented for a copyright file. MIT is not among
# Debian's common licences, so each use carries it in full.
mit_licence() {
	cat <<'EOF'
License: MIT
 Permission is hereby granted, free of charge, to any person obtaining a copy
 of this software and associated documentation files (the "Software"), to deal
 in the Software without restriction, including without limitation the rights
 to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 copies of the Software, and to permit persons to whom the Software is
 furnished to do so, subject to the following conditions:
 .
 The above copyright notice and this permission notice shall be included in
 all copies or substantial portions of the Software.
 .
 THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 SOFTWARE.
EOF
}

# What dpkg-shlibdeps says the binaries in a package root need. The root gets
# its DEBIAN directory first: that is how dpkg-shlibdeps recognises libraries
# shipped in the same package, and resolves a RUNPATH of $ORIGIN, instead of
# failing to find a package that provides them.
shlib_depends() {
	pkgroot=$1
	shift
	mkdir -p "$pkgroot/DEBIAN"
	(cd "$WORK/shlibs" && dpkg-shlibdeps -O "$@" 2>/dev/null |
		sed -n 's/^shlibs:Depends=//p')
}

# Write DEBIAN/control, install maintainer scripts with the version filled in,
# checksum the payload, and build.
finish() {
	package=$1
	root=$2
	control=$3
	mkdir -p "$root/DEBIAN"
	printf '%s\n' "$control" > "$root/DEBIAN/control"
	for script in preinst postinst prerm postrm; do
		if [ -f "$HERE/$package/$script" ]; then
			sed "s/@VERSION@/$VERSION/g" "$HERE/$package/$script" > "$root/DEBIAN/$script"
			chmod 0755 "$root/DEBIAN/$script"
		fi
	done
	if [ -f "$HERE/$package/triggers" ]; then
		install -m 0644 "$HERE/$package/triggers" "$root/DEBIAN/triggers"
	fi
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

log "compiling omni, omnia-modeld, omniad and omnia-guard-populate (release)"
(cd "$DISTRO/runtime" && cargo build --release --locked -p omni -p omnia-modeld -p omniad -p omnia-guard) >&2

root=$WORK/omnia-cli
install -D -m 0755 "$DISTRO/runtime/target/release/omni" "$root/usr/bin/omni"
# Every generated capability unit says Documentation=man:omni(1), so this page
# is not decoration: without it that link points at nothing.
mkdir -p "$root/usr/share/man/man1"
gzip -9n < "$HERE/omnia-cli/omni.1" > "$root/usr/share/man/man1/omni.1.gz"
# The shell hook behind `why`: one dim line after a failed command, and a
# record of what failed. Login shells get it from profile.d; the image also
# sources it from /etc/bash.bashrc, which terminals' non-login shells read.
# Where agents run (omni agent), and one to start from.
install -D -m 0644 "$HERE/omnia-cli/omnia-agents.slice" \
	"$root/usr/lib/systemd/system/omnia-agents.slice"
install -D -m 0644 "$HERE/omnia-cli/omnia-drivers.slice" \
	"$root/usr/lib/systemd/system/omnia-drivers.slice"
install -D -m 0644 "$DISTRO/examples/agents/hello/agent.toml" \
	"$root/usr/share/omnia/examples/agents/hello/agent.toml"
install -D -m 0755 "$DISTRO/examples/agents/hello/hello.sh" \
	"$root/usr/share/omnia/examples/agents/hello/hello.sh"
install -D -m 0644 "$HERE/omnia-cli/shell/omnia.bash" "$root/usr/share/omnia/shell/omnia.bash"
install -D -m 0644 "$HERE/omnia-cli/shell/omnia.zsh" "$root/usr/share/omnia/shell/omnia.zsh"
install -D -m 0644 "$HERE/omnia-cli/shell/profile.sh" "$root/etc/profile.d/omnia.sh"
copyright omnia-cli GPL-3.0+ "$root"

# Let dpkg-shlibdeps work out the library dependencies rather than guessing.
mkdir -p "$WORK/shlibs/debian"
printf 'Source: omnia\n\nPackage: omnia-cli\nArchitecture: any\n' > "$WORK/shlibs/debian/control"
depends=$(shlib_depends "$root" "$root/usr/bin/omni")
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

# --- omnia-llama -----------------------------------------------------------
#
# llama.cpp's server, from a pinned release, checked against its commit so a
# moved tag cannot change what ships. Built for every x86-64 CPU at once:
# GGML_CPU_ALL_VARIANTS compiles one CPU backend per instruction-set level and
# the server loads the best one the machine has, so the same package runs on a
# 2012 laptop and uses AVX-512 where it exists. Anything that would fetch from
# the network (TLS for model downloads, a prebuilt web UI) or start other
# programs (router mode) is left out.
#
# The Vulkan backend is built too, as one more library the server loads from
# its directory when it is there, and packaged apart (omnia-llama-vulkan): a
# machine without a GPU never carries it. It covers AMD and Intel through
# Mesa, and NVIDIA through NVIDIA's driver.

# b12881 is "vulkan: add fp8 and scaled matmul support" (#29791). Before it
# the Vulkan backend refused every matmul whose weights carry a scale tensor,
# and Gemma 4 26B-A4B's down-projection experts do (ffn_down_exps.scale): all
# 4 GB of them ran on the CPU beside an RTX 5090 (DESIGN.md, decision 53).
LLAMA_TAG=b12881
LLAMA_COMMIT=779b413a673d8c05b3be7c7108bf5d5e45841f9b
LLAMA_DIR=${LLAMA_CACHE:-$WORK/llama}
mkdir -p "$LLAMA_DIR"
if [ ! -d "$LLAMA_DIR/src/.git" ] ||
	[ "$(git -C "$LLAMA_DIR/src" rev-parse HEAD)" != "$LLAMA_COMMIT" ]; then
	rm -rf "$LLAMA_DIR/src" "$LLAMA_DIR/build"
	log "fetching llama.cpp $LLAMA_TAG"
	git clone --quiet --depth 1 --branch "$LLAMA_TAG" \
		https://github.com/ggml-org/llama.cpp "$LLAMA_DIR/src" >&2
fi
[ "$(git -C "$LLAMA_DIR/src" rev-parse HEAD)" = "$LLAMA_COMMIT" ] ||
	die "llama.cpp $LLAMA_TAG is not commit $LLAMA_COMMIT; the tag moved"

log "compiling llama-server (llama.cpp $LLAMA_TAG)"
# Ubuntu's hardening flags, the ones every package in the archive gets, plus
# BIND_NOW: this server parses requests from every local user. Without LTO or
# debug info, which multiply the build time of fifteen CPU variants and are
# stripped or unused anyway. In a subshell, so they stay out of the BPF build.
# Passed to CMake explicitly: it reads CFLAGS from the environment only on a
# first configure, so a cached build (LLAMA_CACHE) would keep stale flags.
(
eval "$(DEB_BUILD_MAINT_OPTIONS="hardening=+all optimize=-lto" \
	DEB_CFLAGS_MAINT_STRIP=-g DEB_CXXFLAGS_MAINT_STRIP=-g dpkg-buildflags --export=sh)"
cmake -S "$LLAMA_DIR/src" -B "$LLAMA_DIR/build" -G Ninja \
	-DCMAKE_BUILD_TYPE=Release \
	-DBUILD_SHARED_LIBS=ON \
	-DGGML_NATIVE=OFF \
	-DGGML_BACKEND_DL=ON \
	-DGGML_CPU_ALL_VARIANTS=ON \
	-DGGML_VULKAN=ON \
	-DLLAMA_OPENSSL=OFF \
	-DLLAMA_USE_PREBUILT_UI=OFF \
	-DLLAMA_BUILD_UI=OFF \
	-DLLAMA_SUBPROCESS=OFF \
	-DLLAMA_BUILD_APP=OFF \
	-DLLAMA_BUILD_TESTS=OFF \
	-DLLAMA_BUILD_EXAMPLES=OFF \
	-DLLAMA_BUILD_TOOLS=ON \
	-DLLAMA_BUILD_SERVER=ON \
	'-DCMAKE_INSTALL_RPATH=$ORIGIN' \
	-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON \
	-DCMAKE_C_FLAGS="$CFLAGS" \
	-DCMAKE_CXX_FLAGS="$CXXFLAGS" \
	-DCMAKE_EXE_LINKER_FLAGS="$LDFLAGS" \
	-DCMAKE_SHARED_LINKER_FLAGS="$LDFLAGS" \
	-DCMAKE_MODULE_LINKER_FLAGS="$LDFLAGS" >&2
cmake --build "$LLAMA_DIR/build" --target llama-server ggml-vulkan -j "$(nproc)" >&2
)

root=$WORK/omnia-llama
lib=$root/usr/lib/omnia/llama
install -d "$lib"
install -m 0755 "$LLAMA_DIR/build/bin/llama-server" "$lib/llama-server"
# The libraries with their version symlinks. The server finds them through
# its RUNPATH ($ORIGIN), and loads the CPU backends from its own directory.
# Not the Vulkan backend: that is omnia-llama-vulkan's.
for so in "$LLAMA_DIR"/build/bin/lib*.so*; do
	[ "$(basename "$so")" = libggml-vulkan.so ] || cp -P "$so" "$lib/"
done
find "$lib" -type f -name '*.so*' -exec chmod 0644 {} +
strip --strip-unneeded --remove-section=.comment \
	"$lib/llama-server" "$lib"/*.so.* "$lib"/libggml-cpu-*.so \
	"$lib"/libllama-server-impl.so
"$lib/llama-server" --version >/dev/null 2>&1 || die "the packaged llama-server does not run"

mkdir -p "$root/usr/share/doc/omnia-llama"
{
	cat <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: llama.cpp
Source: https://github.com/ggml-org/llama.cpp
Comment: Built from release $LLAMA_TAG, commit $LLAMA_COMMIT.

Files: *
Copyright: 2023-2026 The ggml authors
EOF
	mit_licence
} > "$root/usr/share/doc/omnia-llama/copyright"
changelog omnia-llama "$root/usr/share/doc/omnia-llama/changelog.gz"
depends=$(shlib_depends "$root" "$lib/llama-server" "$lib"/*.so.* "$lib"/libggml-cpu-*.so \
	"$lib"/libllama-server-impl.so)
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for llama-server"

finish omnia-llama "$root" "Package: omnia-llama
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: $depends
Section: misc
Priority: optional
Homepage: https://github.com/ggml-org/llama.cpp
Description: llama.cpp inference server, as Omnia runs it
 llama-server from llama.cpp $LLAMA_TAG, built for every x86-64 CPU level at
 once; it loads the fastest backend the machine supports. Private to Omnia:
 installed under /usr/lib/omnia/llama and run by omnia-modeld, on loopback.
 Built without TLS, model downloading or the web UI."

# --- omnia-llama-vulkan ----------------------------------------------------
#
# llama.cpp's Vulkan backend, for machines with a GPU. llama-server loads it
# from its own directory when it is installed, and ignores CPU-type Vulkan
# devices (Mesa's lavapipe) unless told otherwise, so installing it on a
# machine without a GPU changes nothing. Not in the image: first-boot setup
# installs it where it finds a GPU. Mesa's drivers are recommended, not
# required, because an NVIDIA machine uses NVIDIA's.

root=$WORK/omnia-llama-vulkan
vlib=$root/usr/lib/omnia/llama
install -d "$vlib"
install -m 0644 "$LLAMA_DIR/build/bin/libggml-vulkan.so" "$vlib/libggml-vulkan.so"
strip --strip-unneeded --remove-section=.comment "$vlib/libggml-vulkan.so"
mkdir -p "$root/usr/share/doc/omnia-llama-vulkan"
cp "$WORK/omnia-llama/usr/share/doc/omnia-llama/copyright" \
	"$root/usr/share/doc/omnia-llama-vulkan/copyright"
changelog omnia-llama-vulkan "$root/usr/share/doc/omnia-llama-vulkan/changelog.gz"
# It links against libggml-base from omnia-llama, which it depends on exactly,
# so that library is found there and needs no shlibs entry of its own.
depends=$(shlib_depends "$root" "-l$WORK/omnia-llama/usr/lib/omnia/llama" --ignore-missing-info \
	"$vlib/libggml-vulkan.so")
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for the Vulkan backend"
finish omnia-llama-vulkan "$root" "Package: omnia-llama-vulkan
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: omnia-llama (= $VERSION), $depends
Recommends: mesa-vulkan-drivers
Section: misc
Priority: optional
Homepage: https://github.com/ggml-org/llama.cpp
Description: llama.cpp's Vulkan backend, so Omnia's model can run on a GPU
 The Vulkan backend from llama.cpp $LLAMA_TAG, loaded by omnia-llama's
 llama-server when it is installed. It runs the model on AMD and Intel GPUs
 through Mesa's drivers and on NVIDIA GPUs through NVIDIA's. On a machine
 without a GPU it does nothing. First-boot setup installs it where it finds a
 GPU."

# --- omnia-modeld ----------------------------------------------------------

root=$WORK/omnia-modeld
install -D -m 0755 "$DISTRO/runtime/target/release/omnia-modeld" "$root/usr/sbin/omnia-modeld"
install -D -m 0644 "$HERE/omnia-modeld/omnia-modeld.service" \
	"$root/usr/lib/systemd/system/omnia-modeld.service"
install -D -m 0644 "$HERE/omnia-modeld/omnia-decisions.service" \
	"$root/usr/lib/systemd/system/omnia-decisions.service"
install -D -m 0644 "$HERE/omnia-modeld/omnia-firstboot.service" \
	"$root/usr/lib/systemd/system/omnia-firstboot.service"
mkdir -p "$root/usr/share/man/man8"
gzip -9n < "$HERE/omnia-modeld/omnia-modeld.8" > "$root/usr/share/man/man8/omnia-modeld.8.gz"
copyright omnia-modeld GPL-3.0+ "$root"

depends=$(shlib_depends "$root" "$root/usr/sbin/omnia-modeld")
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for omnia-modeld"

# libnss-systemd is how an agent is known. Agents run as systemd dynamic
# users, which exist only while they run and have names only through systemd's
# NSS module; without it the scheduler sees a bare uid in the dynamic range and
# refuses it rather than take it for a person. Ubuntu's desktop and server
# installs have it; a minimal one does not.
finish omnia-modeld "$root" "Package: omnia-modeld
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: $depends, omnia-llama (= $VERSION), curl, libnss-systemd
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia's shared model server
 Runs llama.cpp's server with the model pinned for this machine's tier, on
 loopback only, so omni can plan with it and explain failures with it. The
 model is not included: 'sudo omnia-modeld fetch' downloads Gemma 4 E2B
 (3.3 GB, Apache-2.0) from its pinned commit and checks its SHA-256. Until
 then the service is skipped at boot, not failed.
 .
 It also runs the decision model, Laya (0.4 GB, Apache-2.0), as a second
 service on a unix socket: a classifier that picks among given answers and
 says how sure it is. 'sudo omnia-modeld fetch decisions' downloads it."

# --- omnia-daemon ----------------------------------------------------------

root=$WORK/omnia-daemon
install -D -m 0755 "$DISTRO/runtime/target/release/omniad" "$root/usr/sbin/omniad"
install -D -m 0644 "$HERE/omnia-daemon/omniad.service" \
	"$root/usr/lib/systemd/system/omniad.service"
mkdir -p "$root/usr/share/man/man8"
gzip -9n < "$HERE/omnia-daemon/omniad.8" > "$root/usr/share/man/man8/omniad.8.gz"
copyright omnia-daemon GPL-3.0+ "$root"

depends=$(shlib_depends "$root" "$root/usr/sbin/omniad")
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for omniad"

finish omnia-daemon "$root" "Package: omnia-daemon
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: $depends, omnia-cli (= $VERSION)
Recommends: omnia-kmod-dkms (= $VERSION)
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia's daemon, which watches the kernel and the machine
 omniad reads the Omnia kernel module's event ring and watches for failed
 units, full disks, memory pressure and heat, recording what it sees for
 'omni events'. It claims the right to act on its own only while the BPF
 guard reports that its never-list is enforced, and otherwise observes and
 says why. With it, a service that fails is restarted, at most three times
 an hour, and a disk over 90% full has apt's package cache cleared and, past
 a set limit, its logs shrunk, all through 'omni act' and recorded in the
 change ledger. On a server it writes the fix down for 'omni approve'."

# --- omnia-kmod-dkms -------------------------------------------------------

root=$WORK/omnia-kmod-dkms
src=$root/usr/src/omnia-kmod-$VERSION
for file in omnia_kmod.c omnia_abi.h Makefile dkms.conf; do
	install -D -m 0644 "$DISTRO/kernel/omnia-kmod/$file" "$src/$file"
done
install -D -m 0644 "$HERE/omnia-kmod-dkms/omnia-kmod.service" \
	"$root/usr/lib/systemd/system/omnia-kmod.service"
install -D -m 0755 "$HERE/omnia-kmod-dkms/omnia-kmod-load" "$root/usr/lib/omnia/omnia-kmod-load"
install -D -m 0755 "$HERE/omnia-kmod-dkms/omnia-secure-boot" "$root/usr/lib/omnia/omnia-secure-boot"
mkdir -p "$root/usr/share/man/man8"
gzip -9n < "$HERE/omnia-kmod-dkms/omnia-secure-boot.8" > "$root/usr/share/man/man8/omnia-secure-boot.8.gz"
copyright omnia-kmod-dkms GPL-2.0 "$root"

finish omnia-kmod-dkms "$root" "Package: omnia-kmod-dkms
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: dkms, openssl, kmod
Recommends: linux-headers-generic | linux-headers, mokutil, shim-signed
Section: kernel
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia kernel module (DKMS source)
 The event path between the kernel and the Omnia daemon: a character device,
 a ring of fixed-size events, the executor claim, and a watchdog that raises
 an event when the claimed executor stops heartbeating. Built by DKMS for
 every installed kernel with headers, and rebuilt on every kernel upgrade.
 .
 .
 With Secure Boot on, the kernel loads it only once the key this machine
 signs it with is enrolled in shim, on a blue screen at one start:
 omnia-install arranges that, and 'sudo omni secure-boot setup' does it on
 a machine installed earlier. Until then Omnia runs without it."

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
install -D -m 0755 "$DISTRO/runtime/target/release/omnia-guard-populate" \
	"$root/usr/lib/omnia/omnia-guard-populate"
install -D -m 0644 "$HERE/omnia-bpf/omnia-guard.service" \
	"$root/usr/lib/systemd/system/omnia-guard.service"
install -D -m 0644 "$HERE/omnia-bpf/omnia.slice" "$root/usr/lib/systemd/system/omnia.slice"
mkdir -p "$root/usr/share/man/man8"
gzip -9n < "$HERE/omnia-bpf/omnia-guard-populate.8" > "$root/usr/share/man/man8/omnia-guard-populate.8.gz"
copyright omnia-bpf GPL-2.0 "$root"
# The BPF objects are GPL-2.0, as the kernel requires of anything calling its
# GPL-only helpers. The populator is built from the Rust workspace, which is
# GPL-3.0+.
cat >> "$root/usr/share/doc/omnia-bpf/copyright" <<'EOF'

Files: runtime/*
Copyright: 2026 Sabk0926
License: GPL-3.0+
 On Debian and Ubuntu systems, the full text of this licence is in
 /usr/share/common-licenses/GPL-3.
EOF

depends=$(shlib_depends "$root" "$root/usr/lib/omnia/omnia-guard-populate")
[ -n "$depends" ] || die "dpkg-shlibdeps found no dependencies for omnia-guard-populate"

# Architecture-specific even though BPF is its own instruction set: the objects
# are compiled with __TARGET_ARCH_<arch>, which fixes how they read registers
# out of pt_regs. An x86 object on arm64 would load and read the wrong values.
finish omnia-bpf "$root" "Package: omnia-bpf
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Depends: linux-tools-common, $depends
Recommends: linux-tools-generic, omnia-kmod-dkms (= $VERSION)
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia BPF telemetry probes and self-preservation floor
 CO-RE BPF objects: telemetry probes, and the BPF-LSM guard that stops the
 Omnia executor from damaging the system it is meant to maintain. The guard
 needs 'bpf' in the kernel's LSM list (lsm=...,bpf on the command line).
 .
 omnia-guard.service runs at boot, before omniad. It attaches the guard to
 omnia.slice, fills its maps from this machine (boot disk, sudoers, sshd,
 PAM, authorized_keys, the change ledger, the guard's own pins), and reports
 to the kernel module whether it is enforcing. omniad acts on its own only
 when it is. Without the BPF LSM it reports the guard absent, and the
 system observes without acting."

# --- omnia-selftest --------------------------------------------------------

root=$WORK/omnia-selftest
install -D -m 0755 "$HERE/omnia-selftest/omnia-selftest" "$root/usr/lib/omnia/omnia-selftest"
install -D -m 0644 "$HERE/omnia-selftest/omnia-selftest.service" \
	"$root/usr/lib/systemd/system/omnia-selftest.service"

# A 1.2 MB model, so the self-test can run the real server through its real
# unit without the 3.3 GB one. It writes children's stories, badly; what it
# proves is everything around the model. Pinned by commit and hash like the
# real ones.
STORIES_URL=https://huggingface.co/ggml-org/models-moved/resolve/499bc8821c6b12b4e53c5bffcb21ec206f212d81/tinyllamas/stories260K.gguf
STORIES_SHA256=270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d
stories=$root/usr/lib/omnia/selftest/stories260K.gguf
install -d "$(dirname "$stories")"
curl --fail --location --silent --show-error --retry 3 --output "$stories" "$STORIES_URL" ||
	die "could not download the self-test model"
echo "$STORIES_SHA256  $stories" | sha256sum --check --quiet - ||
	die "the self-test model does not match its pin"
chmod 0644 "$stories"

copyright omnia-selftest GPL-3.0+ "$root"
{
	cat <<'EOF'

Files: usr/lib/omnia/selftest/stories260K.gguf
Copyright: 2023 Andrej Karpathy
Comment: stories260K from llama2.c, converted to GGUF by the ggml authors.
EOF
	mit_licence
} >> "$root/usr/share/doc/omnia-selftest/copyright"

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

# --- omnia-installer ----------------------------------------------------------
#
# Puts the live image on a disk. Installed in the live image only: the
# installer removes itself from what it installs, and the omnia metapackage
# does not depend on it.

root=$WORK/omnia-installer
install -D -m 0755 "$HERE/omnia-installer/omnia-install" "$root/usr/sbin/omnia-install"
install -D -m 0644 "$HERE/omnia-installer/omnia-install.service" \
	"$root/usr/lib/systemd/system/omnia-install.service"
mkdir -p "$root/usr/share/man/man8"
gzip -9n < "$HERE/omnia-installer/omnia-install.8" > "$root/usr/share/man/man8/omnia-install.8.gz"
copyright omnia-installer GPL-3.0+ "$root"
finish omnia-installer "$root" "Package: omnia-installer
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: fdisk, dosfstools, e2fsprogs, squashfs-tools, grub2-common, grub-pc-bin, grub-efi-amd64-bin, passwd, systemd
Section: admin
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: install Omnia OS from its live session to a disk
 omnia-install partitions a disk, copies the image the live session booted
 from onto it, creates a user and installs GRUB for both BIOS and UEFI, so
 the machine boots Omnia from the disk. The live medium's 'Install Omnia OS'
 boot entry runs it."

# --- omnia-branding ------------------------------------------------------------
#
# What a person sees before and after logging in: Omnia's logo, version and a
# line on where to start, instead of Ubuntu's. In the image only, like the
# installer: the omnia metapackage does not depend on it, so installing
# Omnia's packages on an existing Ubuntu leaves its login screen alone.
#
# Nothing of Ubuntu's is overwritten or diverted (base-files' /etc/issue is a
# conffile, which dpkg cannot divert cleanly): the console's agetty is told
# where Omnia's screen is by a drop-in, and Ubuntu's welcome scripts are
# turned off by their execute bit, as Ubuntu documents (postinst).
# /etc/os-release stays Ubuntu's, because apt, DKMS and Ubuntu's own tools
# read it.

root=$WORK/omnia-branding
mkdir -p "$root/usr/lib/omnia-branding" "$root/etc/update-motd.d" \
	"$root/usr/lib/systemd/system/getty@.service.d" \
	"$root/usr/lib/systemd/system/serial-getty@.service.d"
# The version padded to the nine characters of @VERSION@, so the frame around
# it stays closed, and the escape codes for colour put in.
esc=$(printf '\033')
version=$(printf '%-9s' "$VERSION")
sed -e "s/@VERSION@/$version/" -e "s/@ESC@/$esc/g" "$HERE/omnia-branding/issue.in" \
	> "$root/usr/lib/omnia-branding/issue"
chmod 0644 "$root/usr/lib/omnia-branding/issue"
install -m 0644 "$HERE/omnia-branding/getty.conf" \
	"$root/usr/lib/systemd/system/getty@.service.d/omnia-branding.conf"
install -m 0644 "$HERE/omnia-branding/serial-getty.conf" \
	"$root/usr/lib/systemd/system/serial-getty@.service.d/omnia-branding.conf"
install -m 0755 "$HERE/omnia-branding/00-omnia" "$root/etc/update-motd.d/00-omnia"
copyright omnia-branding GPL-3.0+ "$root"
finish omnia-branding "$root" "Package: omnia-branding
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: omnia-cli (>= $VERSION)
Section: misc
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: Omnia OS login screen and welcome message
 Shows Omnia's logo, version, network address and a line on where to start
 on the text-console login screen instead of Ubuntu's, and replaces
 Ubuntu's welcome message after login with a panel that says whether
 Omnia's models are downloaded and running. Ubuntu's own files are left in
 place, and its welcome comes back when this package is removed."

# --- omnia-archive-keyring ---------------------------------------------------
#
# The keys every machine trusts for Omnia's repository, and the apt source
# that names it. Built only once a key exists (omnia-archive-keyring/keys/
# README.md): with none there is nothing to trust, and an image that pointed
# apt at the repository anyway would fail every refresh.

UPDATES_URI=${OMNIA_UPDATES_URI:-https://github.com/Sabk0926/Omnia-os/releases/latest/download/}
keyring_dep=
if ls "$HERE"/omnia-archive-keyring/keys/*.asc >/dev/null 2>&1; then
	command -v gpg >/dev/null || die "no gpg; apt install gnupg"
	root=$WORK/omnia-archive-keyring
	mkdir -p "$root/usr/share/keyrings" "$root/etc/apt/sources.list.d"
	# Each key dearmored on its own: concatenated binary keys are a keyring
	# apt reads, where one dearmor of several armored blocks keeps the first.
	for key in "$HERE"/omnia-archive-keyring/keys/*.asc; do
		gpg --batch --dearmor < "$key"
	done > "$root/usr/share/keyrings/omnia-archive-keyring.gpg"
	chmod 0644 "$root/usr/share/keyrings/omnia-archive-keyring.gpg"
	sed "s|@URI@|$UPDATES_URI|" "$HERE/omnia-archive-keyring/omnia.sources" \
		> "$root/etc/apt/sources.list.d/omnia.sources"
	# Debian's archive packages must not add apt sources. Naming Omnia's own
	# repository is this package's whole purpose, as it is for any
	# distribution's or vendor's repository package.
	install -d "$root/usr/share/lintian/overrides"
	echo "omnia-archive-keyring: package-installs-apt-sources [etc/apt/sources.list.d/omnia.sources]" \
		> "$root/usr/share/lintian/overrides/omnia-archive-keyring"
	copyright omnia-archive-keyring GPL-3.0+ "$root"
	finish omnia-archive-keyring "$root" "Package: omnia-archive-keyring
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Section: misc
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: keys and apt source for Omnia's package repository
 The keys every Omnia machine trusts for updates from Omnia's repository,
 and the apt source that names it. apt refuses any update from it that these
 keys did not sign. Updates are installed with: sudo omni update"
	keyring_dep=", omnia-archive-keyring"
else
	log "no archive signing key in omnia-archive-keyring/keys: building without Omnia's repository"
fi

# --- omnia (metapackage) ---------------------------------------------------

root=$WORK/omnia
mkdir -p "$root/usr/share/doc/omnia"
copyright omnia GPL-3.0+ "$root"

finish omnia "$root" "Package: omnia
Version: $VERSION
Architecture: all
Maintainer: $MAINTAINER
Depends: omnia-cli (>= $VERSION), omnia-modeld (>= $VERSION), omnia-daemon (= $VERSION), omnia-kmod-dkms (= $VERSION), omnia-bpf (>= $VERSION)$keyring_dep
Section: metapackages
Priority: optional
Homepage: https://github.com/Sabk0926/omnia-os
Description: userspace and kernel components of Omnia OS
 Installs the omni command, the model server, the daemon, the Omnia kernel
 module (built by DKMS) and the BPF objects."

# --- check -----------------------------------------------------------------

if command -v lintian >/dev/null; then
	log "lintian"
	lintian --tag-display-limit 0 --suppress-tags-from-file "$HERE/lintian-accepted" \
		"$OUT"/*.deb >&2 || die "lintian reported errors"
fi

ls -1 "$OUT"/*.deb
