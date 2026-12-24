#!/bin/sh
# Build the amd64 live ISO.
#
#   images/iso/build-iso.sh [DEBS_DIR] [OUT_ISO]
#
#   DEBS_DIR  Omnia's packages (default: packaging/out; run build-debs.sh first)
#   OUT_ISO   default: images/iso/out/omnia-<version>-amd64.iso
#
# The recipe, and why each piece is the one it is:
#
#   rootfs       mmdebstrap of Ubuntu 24.04 (noble) from the Ubuntu archive. A
#                stock Ubuntu userland and a stock Ubuntu kernel, per decision 1:
#                Omnia adds to Ubuntu, it does not fork it.
#   live boot    casper, the same live-boot system Ubuntu's own ISOs use. The
#                rootfs is a squashfs with a RAM overlay on top.
#   kernel args  lsm=<Ubuntu's default list>,bpf. The BPF-LSM floor is compiled
#                into Ubuntu's kernel (CONFIG_BPF_LSM=y) but not switched on;
#                `lsm=` replaces the whole list, so it repeats Ubuntu's exactly
#                and appends bpf.
#   bootloader   one hybrid image that boots on BIOS and UEFI, from optical
#                media or written raw to a USB stick. UEFI goes through
#                Ubuntu's shim, signed by Microsoft, and Canonical's signed
#                GRUB, so it boots with Secure Boot on; BIOS through GRUB's
#                El Torito image, as grub-mkrescue would make it.
#
# What this image is not, yet:
#
#   * A desktop. It boots to a console. Super+Space and the rest arrive with
#     the interaction work in slice 4.
#   * Carrying a model. `omnia-modeld fetch` downloads the pinned one after
#     boot (DESIGN.md, decision 28); 3.3 GB in the image would triple it and
#     sit in RAM unused on a live session. `omni` works with --planner=stub.
#   * An installer. It is a live image. Installing to disk is a separate job.
#
# Needs root, network access to the Ubuntu archive, and: mmdebstrap,
# squashfs-tools, mtools, dosfstools, xorriso. The boot loaders themselves come
# from the image's own packages, so what boots the medium is what the
# installed system updates.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
DISTRO=$(cd "$HERE/../.." && pwd)
VERSION=$(cat "$DISTRO/VERSION")
DEBS=${1:-$DISTRO/packaging/out}
OUT=${2:-$HERE/out/omnia-$VERSION-amd64.iso}
MIRROR=${MIRROR:-http://archive.ubuntu.com/ubuntu}
SUITE=noble

# Ubuntu 24.04's CONFIG_LSM, verbatim, with bpf appended.
LSM=landlock,lockdown,yama,integrity,apparmor,bpf

log() { echo "build-iso: $*" >&2; }
die() { log "$*"; exit 1; }

[ "$(id -u)" -eq 0 ] || die "needs root (mmdebstrap and the chroot hooks run as root)"
for tool in mmdebstrap mksquashfs xorriso mcopy mmd mkfs.vfat; do
	command -v "$tool" >/dev/null || die "missing $tool"
done

for package in omnia omnia-cli omnia-kmod-dkms omnia-bpf omnia-selftest omnia-installer omnia-llama-vulkan; do
	ls "$DEBS"/${package}_"$VERSION"_*.deb >/dev/null 2>&1 ||
		die "no $package $VERSION in $DEBS; run packaging/build-debs.sh first"
done

WORK=${WORK:-$(mktemp -d)}
trap 'rm -rf "$WORK"' EXIT
ROOTFS=$WORK/rootfs
ISO=$WORK/iso
mkdir -p "$ISO/casper" "$ISO/boot/grub" "$ISO/.disk" "$(dirname "$OUT")"

# --- the root filesystem ---------------------------------------------------

# Everything the image needs beyond minbase, and why:
#   linux-image/headers-generic-hwe-24.04
#                                Ubuntu's newer (HWE) kernel and the headers DKMS
#                                builds against: new laptops' Wi-Fi and GPUs
#                                need more than 24.04's original 6.8
#   linux-tools-generic-hwe-24.04
#                                bpftool for this exact kernel
#   casper                       live boot
#   dkms                         builds omnia_kmod for the image's kernel
#   network-manager, wpasupplicant, wireless-regdb, dnsmasq-base, nftables
#                                networking, wired and Wi-Fi: NetworkManager
#                                manages every interface (`omni wifi`,
#                                `nmcli`, `nmtui`); wpa_supplicant joins Wi-Fi
#                                networks; the regulatory database says which
#                                channels this country allows; dnsmasq-base
#                                and nftables let it share a connection as a
#                                hotspot (addresses, and the NAT behind them)
#   systemd-resolved, iproute2   names and addresses
#   systemd-timesyncd            sets the clock from the network. Without it the
#                                clock is whatever the hardware says, and a PC
#                                that also runs Windows keeps it in local time:
#                                apt then refuses Ubuntu's archive as "not valid
#                                yet", and first boot cannot install drivers
#   efibootmgr                   the installer's "Omnia OS" entry in the
#                                firmware's boot menu (UEFI machines)
#   zstd                         what initramfs-tools compresses the boot image
#                                with; without it, it falls back to gzip, which
#                                is several times slower: minutes, on a USB drive
#   sudo                         the live user administers the machine
#   apt                          not in mmdebstrap's minbase on Ubuntu, where it
#                                is Priority: important rather than required --
#                                and the hook below installs Omnia with it
#   grub2-common, grub-pc-bin,   the installed system's bootloader, for BIOS and
#   grub-efi-amd64,              UEFI at once (grub-pc and grub-efi-amd64
#   grub-efi-amd64-signed,       conflict, so BIOS is grub-pc-bin's files);
#   shim-signed, mokutil         grub2-common re-runs update-grub when a kernel
#                                is installed. For UEFI, Microsoft's signed
#                                shim and Canonical's signed GRUB, which boot
#                                with Secure Boot on and are reinstalled to the
#                                EFI partition when they are updated, so a
#                                revoked one is not left there; mokutil enrolls
#                                the key DKMS signs Omnia's module with. They
#                                also boot this medium. Listed here rather than
#                                left to omnia-installer's Depends, which the
#                                installer removes, so they stay installed
#   fdisk, dosfstools, e2fsprogs, what omnia-install partitions, formats and
#   squashfs-tools               copies with
PACKAGES="apt systemd-sysv udev kmod sudo less nano iproute2 iputils-ping
ca-certificates systemd-resolved systemd-timesyncd
network-manager wpasupplicant wireless-regdb dnsmasq-base nftables zstd efibootmgr
linux-image-generic-hwe-24.04 linux-headers-generic-hwe-24.04 linux-tools-generic-hwe-24.04
casper initramfs-tools dkms
grub2-common grub-pc-bin grub-efi-amd64-bin grub-efi-amd64 grub-efi-amd64-signed
shim-signed mokutil
fdisk dosfstools e2fsprogs squashfs-tools"

# APT_CACHE, if set, keeps downloaded packages between builds. Opt-in: the
# default build fetches everything from the archive, so what it produces does
# not depend on what happened to be lying around.
set --
if [ -n "${APT_CACHE:-}" ]; then
	mkdir -p "$APT_CACHE"
	# shellcheck disable=SC2016
	set -- --skip=download/empty \
		--setup-hook='mkdir -p "$1/var/cache/apt/archives"' \
		--setup-hook="sync-in $APT_CACHE /var/cache/apt/archives" \
		--customize-hook="sync-out /var/cache/apt/archives $APT_CACHE"
fi

# omnia-llama-vulkan is not installed: it is kept beside the rest in
# /var/cache/omnia/packages, and first-boot setup installs it from there on a
# machine with a GPU, so it is always this build's.
#
# Omnia's own .debs are installed from /tmp/omnia-debs and then kept in
# /var/cache/omnia/packages: omni update refuses to replace a package it has
# no copy of, because it could not take the update back (DESIGN.md, 39).
log "bootstrapping $SUITE into $ROOTFS"
# shellcheck disable=SC2086
mmdebstrap "$@" \
	--variant=minbase \
	--include="$(echo $PACKAGES | tr ' ' ',')" \
	--aptopt='APT::Install-Recommends "false"' \
	--customize-hook='mkdir -p "$1/tmp/omnia-debs"' \
	--customize-hook="copy-in $(ls "$DEBS"/*_"$VERSION"_*.deb | grep -v '/omnia-llama-vulkan_' | tr '\n' ' ') /tmp/omnia-debs" \
	--customize-hook='chroot "$1" sh -c "apt-get install -y --no-install-recommends /tmp/omnia-debs/*.deb"' \
	--customize-hook='mkdir -p "$1/var/cache/omnia/packages"' \
	--customize-hook='mv "$1"/tmp/omnia-debs/*.deb "$1/var/cache/omnia/packages/"' \
	--customize-hook="copy-in $(ls "$DEBS"/omnia-llama-vulkan_"$VERSION"_*.deb) /var/cache/omnia/packages" \
	--customize-hook='rm -rf "$1/tmp/omnia-debs"' \
	"$SUITE" "$ROOTFS" \
	"deb $MIRROR $SUITE main restricted universe" \
	"deb $MIRROR $SUITE-updates main restricted universe" \
	"deb $MIRROR $SUITE-security main restricted universe"

# --- configure it ----------------------------------------------------------

log "configuring the image"
echo omnia > "$ROOTFS/etc/hostname"
printf '127.0.0.1\tlocalhost\n127.0.1.1\tomnia\n' > "$ROOTFS/etc/hosts"

# casper creates the live user at boot. Its password is empty, as on Ubuntu's
# own live images: this is a machine you are sitting in front of.
cat > "$ROOTFS/etc/casper.conf" <<'EOF'
export USERNAME="omnia"
export USERFULLNAME="Omnia live user"
export HOST="omnia"
export BUILD_SYSTEM="Ubuntu"
export FLAVOUR="Omnia"
EOF

# The live session's login hint, under Omnia's login screen (omnia-branding
# shows /etc/issue.d after its own screen). omnia-install removes it from the
# system it installs, where people log in as the user they created.
mkdir -p "$ROOTFS/etc/issue.d"
cat > "$ROOTFS/etc/issue.d/90-omnia-live.issue" <<'EOF'
  Live session: log in as omnia, with no password. Nothing is kept after a
  restart; to keep Omnia, choose "Install Omnia OS" from the boot menu, or
  run: sudo omnia-install

EOF

# Terminals start non-login shells, which read /etc/bash.bashrc and never
# profile.d. Ubuntu's bashrc has no drop-in directory, and a package may not
# edit another package's conffile, so the image does it: this is the one place
# the distribution, rather than a package, decides what every shell loads.
cat >> "$ROOTFS/etc/bash.bashrc" <<'EOF'

# Omnia: after a failed command, offer `why` to explain it.
[ -r /usr/share/omnia/shell/omnia.bash ] && . /usr/share/omnia/shell/omnia.bash
EOF

# NetworkManager manages every interface, wired and Wi-Fi: a cable gets an
# address by DHCP as soon as it is plugged in, and Wi-Fi networks are joined
# with `omni wifi`. Ubuntu's own way to say so is netplan's renderer.
mkdir -p "$ROOTFS/etc/netplan"
cat > "$ROOTFS/etc/netplan/01-network-manager-all.yaml" <<'EOF'
# Let NetworkManager manage all devices on this system.
network:
  version: 2
  renderer: NetworkManager
EOF
chmod 600 "$ROOTFS/etc/netplan/01-network-manager-all.yaml"
chroot "$ROOTFS" systemctl disable systemd-networkd.service >/dev/null 2>&1 || true
chroot "$ROOTFS" systemctl enable NetworkManager.service systemd-resolved.service >/dev/null 2>&1

# nouveau stays out. Omnia draws no desktop, so it gains nothing from it, and on
# the newest NVIDIA GPUs (RTX 50) it can hang the screen at boot; the firmware's
# framebuffer is enough for a console, and first-boot setup installs NVIDIA's
# own driver, which keeps it out too. The kernel's command line says the same
# for the live session and the installed system's first boot, whose initrd was
# made before this file.
cat > "$ROOTFS/etc/modprobe.d/omnia-no-nouveau.conf" <<'EOF'
# Omnia: a text console needs no nouveau, and it can hang new NVIDIA GPUs.
blacklist nouveau
options nouveau modeset=0
EOF

# The module must have been built for the image's kernel, not the build host's.
KVER=$(ls "$ROOTFS/lib/modules" | sort -V | tail -1)
[ -f "$ROOTFS/lib/modules/$KVER/updates/dkms/omnia_kmod.ko" ] ||
	[ -f "$ROOTFS/lib/modules/$KVER/updates/dkms/omnia_kmod.ko.zst" ] ||
	die "DKMS did not build omnia_kmod for $KVER; see the mmdebstrap output above"
log "kernel $KVER, omnia_kmod built for it"

# DKMS made a key to sign the module with while it built it. It must not ship:
# one private key on every machine would let anyone holding this image sign
# modules every machine that enrolled it trusts. omnia-install makes each
# machine its own and signs the module again (omnia-secure-boot(8)).
rm -f "$ROOTFS"/var/lib/shim-signed/mok/MOK.* "$ROOTFS"/var/lib/dkms/mok.key "$ROOTFS"/var/lib/dkms/mok.pub
for key in "$ROOTFS"/var/lib/shim-signed/mok/MOK.priv "$ROOTFS"/var/lib/dkms/mok.key; do
	[ ! -e "$key" ] || die "a signing key is still in the image: $key"
done

# Each booted machine gets its own machine-id, rather than every copy of this
# image sharing one.
: > "$ROOTFS/etc/machine-id"
rm -f "$ROOTFS/var/lib/dbus/machine-id"
chroot "$ROOTFS" apt-get clean
rm -rf "$ROOTFS/var/lib/apt/lists/"* "$ROOTFS/tmp/"* "$ROOTFS/var/tmp/"*

# --- the live medium -------------------------------------------------------

cp "$ROOTFS/boot/vmlinuz-$KVER" "$ISO/casper/vmlinuz"
cp "$ROOTFS/boot/initrd.img-$KVER" "$ISO/casper/initrd"

log "compressing the root filesystem"
mksquashfs "$ROOTFS" "$ISO/casper/filesystem.squashfs" -comp xz -noappend -quiet
du -sx --block-size=1 "$ROOTFS" | cut -f1 > "$ISO/casper/filesystem.size"
chroot "$ROOTFS" dpkg-query -W --showformat='${Package} ${Version}\n' \
	> "$ISO/casper/filesystem.manifest"

echo "Omnia OS $VERSION \"live\" - amd64 ($(date -u +%Y%m%d))" > "$ISO/.disk/info"

# The Install entries copy the medium into memory first (casper's toram), so
# that nothing reads the drive it booted from and Omnia can be installed onto
# that drive itself: one USB stick, no second disk. Without the memory for it
# casper says so and boots from the drive as usual, and the installer then
# leaves that drive out.
#
# Serial as well as screen, so a headless board or a VM can be driven and
# logged. tty0 comes last, which makes the screen /dev/console on a normal
# machine; the kernel still writes its messages to both.
cat > "$ISO/boot/grub/grub.cfg" <<EOF
serial --unit=0 --speed=115200
terminal_input console serial
terminal_output console serial
set timeout=5
set default=0

menuentry "Omnia OS $VERSION (live)" {
	linux /casper/vmlinuz boot=casper lsm=$LSM modprobe.blacklist=nouveau console=ttyS0,115200 console=tty0 ---
	initrd /casper/initrd
}

menuentry "Install Omnia OS $VERSION" {
	linux /casper/vmlinuz boot=casper lsm=$LSM modprobe.blacklist=nouveau console=ttyS0,115200 console=tty0 toram omnia.install ---
	initrd /casper/initrd
}

menuentry "Omnia OS $VERSION (live, safe graphics)" {
	linux /casper/vmlinuz boot=casper lsm=$LSM modprobe.blacklist=nouveau nomodeset console=ttyS0,115200 console=tty0 ---
	initrd /casper/initrd
}

menuentry "Install Omnia OS $VERSION (safe graphics)" {
	linux /casper/vmlinuz boot=casper lsm=$LSM modprobe.blacklist=nouveau nomodeset console=ttyS0,115200 console=tty0 toram omnia.install ---
	initrd /casper/initrd
}

menuentry "Omnia OS $VERSION (live) - run the self-test" {
	linux /casper/vmlinuz boot=casper lsm=$LSM modprobe.blacklist=nouveau console=ttyS0,115200 console=tty0 omnia.selftest ---
	initrd /casper/initrd
}
EOF

# --- the boot loaders ------------------------------------------------------
#
# UEFI: the same three files Ubuntu's own medium boots from. shim, signed by
# Microsoft, is what the firmware starts; it checks GRUB, signed by Canonical
# (the build meant for removable media, which finds this medium by
# /.disk/info and reads /boot/grub/grub.cfg); GRUB has shim check the kernel,
# which Canonical signs too. mmx64.efi is shim's key manager, for enrolling
# the key Omnia's module is signed with. They go in a FAT image the firmware
# finds through El Torito on a disc and through the partition table on a USB
# stick, and in the tree as well, as on Ubuntu's medium.
SHIM=$ROOTFS/usr/lib/shim/shimx64.efi.signed.latest
MOKMANAGER=$ROOTFS/usr/lib/shim/mmx64.efi
GRUB_EFI=$ROOTFS/usr/lib/grub/x86_64-efi-signed/gcdx64.efi.signed
for file in "$SHIM" "$MOKMANAGER" "$GRUB_EFI"; do
	[ -s "$file" ] || die "the image has no $file; shim-signed and grub-efi-amd64-signed did not install"
done
mkdir -p "$ISO/EFI/boot"
cp "$SHIM" "$ISO/EFI/boot/bootx64.efi"
cp "$GRUB_EFI" "$ISO/EFI/boot/grubx64.efi"
cp "$MOKMANAGER" "$ISO/EFI/boot/mmx64.efi"

EFI_IMG=$WORK/efi.img
truncate -s 16M "$EFI_IMG"
mkfs.vfat -n OMNIA_EFI "$EFI_IMG" >/dev/null
mmd -i "$EFI_IMG" ::/EFI ::/EFI/boot
mcopy -i "$EFI_IMG" "$ISO/EFI/boot/bootx64.efi" "$ISO/EFI/boot/grubx64.efi" \
	"$ISO/EFI/boot/mmx64.efi" ::/EFI/boot/

# BIOS: GRUB's El Torito image, the CD boot sector followed by a core image
# that can read ISO 9660 and finds /boot/grub, and its modules beside it.
# boot_hybrid.img goes in the medium's first sector, so a BIOS starting it
# from a USB stick finds the same core image. This is what grub-mkrescue
# makes; it is written out here because grub-mkrescue's UEFI half is an
# unsigned GRUB.
BIOS_GRUB=$ROOTFS/usr/lib/grub/i386-pc
mkdir -p "$ISO/boot/grub/i386-pc"
cp "$BIOS_GRUB"/*.mod "$BIOS_GRUB"/*.lst "$ISO/boot/grub/i386-pc/"
chroot "$ROOTFS" grub-mkimage -O i386-pc -d /usr/lib/grub/i386-pc -p /boot/grub \
	-o /tmp/omnia-core.img biosdisk iso9660 part_msdos part_gpt ||
	die "grub-mkimage could not make GRUB's BIOS core image"
cat "$BIOS_GRUB/cdboot.img" "$ROOTFS/tmp/omnia-core.img" > "$ISO/boot/grub/i386-pc/eltorito.img"
rm -f "$ROOTFS/tmp/omnia-core.img"

# The list casper-md5check checks the medium against at every live boot, so a
# stick that was written badly says so. Without it the check has nothing to
# compare and reports a failure that means nothing.
# Not eltorito.img: xorriso writes the boot information table into it as it
# writes the medium, so its sum on the medium is not the one here.
(cd "$ISO" && find . -type f ! -name md5sum.txt ! -path ./boot/grub/i386-pc/eltorito.img -print0 | sort -z |
	xargs -0 md5sum > md5sum.txt)

# The layout Ubuntu's own medium has: an MBR that boots BIOS from a stick, a
# GPT with the EFI image as its second partition, and El Torito entries for
# both, so the one file boots as a disc or written raw to a USB stick.
log "writing $OUT"
mkdir -p "$(dirname "$OUT")"
xorriso -as mkisofs -r -J -joliet-long -l -iso-level 3 \
	-V "OMNIA_$(echo "$VERSION" | tr . _)" \
	--grub2-mbr "$BIOS_GRUB/boot_hybrid.img" \
	--protective-msdos-label -partition_cyl_align off -partition_offset 16 \
	--mbr-force-bootable \
	-append_partition 2 28732ac11ff8d211ba4b00a0c93ec93b "$EFI_IMG" \
	-appended_part_as_gpt \
	-iso_mbr_part_type a2a0d0ebe5b9334487c068b6b72699c7 \
	-c /boot.catalog \
	-b /boot/grub/i386-pc/eltorito.img -no-emul-boot -boot-load-size 4 \
	-boot-info-table --grub2-boot-info \
	-eltorito-alt-boot -e '--interval:appended_partition_2:all::' -no-emul-boot \
	-o "$OUT" "$ISO" 2>&1 |
	grep -v '^xorriso\|^Drive\|^Media\|^Added\|^$\|^libisofs: NOTE' >&2 || true
[ -s "$OUT" ] || die "xorriso produced nothing"

sha256sum "$OUT" | sed "s|  .*/|  |" > "$OUT.sha256"
log "done: $OUT ($(du -h "$OUT" | cut -f1))"
cat "$OUT.sha256"
