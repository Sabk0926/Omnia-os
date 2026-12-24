#!/bin/sh
# Boot the live ISO in QEMU and prove it works.
#
#   tests/iso-boot/run.sh [ISO]     default: images/iso/out/omnia-<version>-amd64.iso
#
# Three boots:
#
#   bios     SeaBIOS -> the ISO's GRUB -> kernel. Passes when the kernel prints
#            its command line with boot=casper on the serial port.
#   uefi     OVMF -> the ISO's GRUB -> kernel. Same check.
#   uefi-secureboot
#            OVMF enforcing Secure Boot with Microsoft's keys enrolled, as a
#            PC ships: shim -> Canonical's signed GRUB -> the signed kernel,
#            from the ISO written on a USB stick. Passes when the kernel says
#            Secure Boot is on and starts with the ISO's command line.
#   selftest The ISO's own kernel, initrd and squashfs, booted directly so the
#            command line can carry omnia.selftest=poweroff. Runs the
#            omnia-selftest checks inside the booted system, then powers off.
#            Passes on "OMNIA-SELFTEST: RESULT PASS". The ISO is written on
#            a USB drive, as Rufus or dd would, and the session is copied
#            into memory (toram), as the Install entries do; one of the
#            checks then runs omnia-install onto that same drive.
#   installed      That disk on its own, no ISO, booted by SeaBIOS through the
#                  GRUB omnia-install put on it; runs the same self-test on
#                  the installed system.
#   installed-uefi The same disk under OVMF, through the UEFI GRUB. Passes
#                  when the installed kernel starts.
#   installed-uefi-secureboot
#                  The same disk with Secure Boot enforced, through the shim
#                  and signed GRUB omnia-install put on it, and the key its
#                  module is signed with in shim's list, as the blue screen
#                  would put it there: the whole self-test again, with the
#                  kernel locked down.
#
# The self-test boot takes its kernel command line from the ISO's own grub.cfg
# rather than restating it here, so what gets tested is what ships. It changes
# one thing: the serial console is moved last, which makes it /dev/console, so
# the self-test's output lands in the log instead of on a screen nobody has.
# And it adds toram from the Install entries, so that installing onto the
# drive the session started from is what gets tested.
#
# Without KVM this runs under TCG, which is slow: allow ten minutes or more.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
DISTRO=$(cd "$HERE/../.." && pwd)
VERSION=$(cat "$DISTRO/VERSION")
ISO=${1:-$DISTRO/images/iso/out/omnia-$VERSION-amd64.iso}
LOGS=${LOGS:-$HERE/logs}
FIRMWARE_TIMEOUT=${FIRMWARE_TIMEOUT:-600}
SELFTEST_TIMEOUT=${SELFTEST_TIMEOUT:-3600}
OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
# The firmware a PC ships with: Secure Boot enforced, Microsoft's keys in its
# database. It needs SMM and a secure flash, which q35 gives it.
OVMF_SB_CODE=${OVMF_SB_CODE:-/usr/share/OVMF/OVMF_CODE_4M.secboot.fd}
OVMF_SB_VARS=${OVMF_SB_VARS:-/usr/share/OVMF/OVMF_VARS_4M.ms.fd}
SECURE_BOOTED='Secure boot enabled'

log() { echo "iso-boot: $*" >&2; }
die() { log "$*"; exit 1; }

[ -f "$ISO" ] || die "no ISO at $ISO; run images/iso/build-iso.sh first"
command -v qemu-system-x86_64 >/dev/null || die "missing qemu-system-x86_64"
command -v xorriso >/dev/null || die "missing xorriso"
command -v qemu-img >/dev/null || die "missing qemu-img (apt install qemu-utils)"

if [ -w /dev/kvm ]; then
	ACCEL="-accel kvm -cpu host"
else
	ACCEL="-accel tcg,thread=multi -cpu max"
	log "no KVM: running under TCG, which is slow"
fi

mkdir -p "$LOGS"
WORK=$(mktemp -d)
QEMU_PID=""
cleanup() {
	[ -n "$QEMU_PID" ] && kill "$QEMU_PID" 2>/dev/null || true
	rm -rf "$WORK"
}
trap cleanup EXIT

# Run QEMU in the background and wait until the serial log matches PATTERN,
# QEMU exits, or TIMEOUT seconds pass. Returns 0 only on a match.
boot_until() {
	name=$1
	pattern=$2
	timeout=$3
	shift 3
	serial=$LOGS/$name.log
	: > "$serial"
	# shellcheck disable=SC2086
	qemu-system-x86_64 $ACCEL -smp 4 -m "${MEMORY:-4096}" -display none -no-reboot \
		-serial "file:$serial" "$@" > "$LOGS/$name.qemu.log" 2>&1 &
	QEMU_PID=$!
	elapsed=0
	while [ "$elapsed" -lt "$timeout" ]; do
		if grep -q "$pattern" "$serial" 2>/dev/null; then
			return 0
		fi
		if ! kill -0 "$QEMU_PID" 2>/dev/null; then
			QEMU_PID=""
			grep -q "$pattern" "$serial" 2>/dev/null
			return
		fi
		sleep 5
		elapsed=$((elapsed + 5))
	done
	log "$name: no match for '$pattern' after ${timeout}s"
	return 1
}

stop_qemu() {
	if [ -n "$QEMU_PID" ]; then
		kill "$QEMU_PID" 2>/dev/null || true
		wait "$QEMU_PID" 2>/dev/null || true
		QEMU_PID=""
	fi
}

FAILED=0
result() {
	if [ "$2" -eq 0 ]; then
		log "PASS $1"
	else
		log "FAIL $1 (serial log: $LOGS/$1.log)"
		FAILED=$((FAILED + 1))
	fi
}

KERNEL_STARTED='Command line:.*boot=casper'

# --- BIOS ------------------------------------------------------------------
log "bios: booting through GRUB"
rc=0
boot_until bios "$KERNEL_STARTED" "$FIRMWARE_TIMEOUT" -cdrom "$ISO" -boot d || rc=$?
stop_qemu
result bios "$rc"

# --- UEFI ------------------------------------------------------------------
if [ -f "$OVMF_CODE" ] && [ -f "$OVMF_VARS" ]; then
	log "uefi: booting through GRUB"
	cp "$OVMF_VARS" "$WORK/vars.fd"
	rc=0
	boot_until uefi "$KERNEL_STARTED" "$FIRMWARE_TIMEOUT" \
		-machine q35 \
		-drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE" \
		-drive "if=pflash,format=raw,file=$WORK/vars.fd" \
		-cdrom "$ISO" || rc=$?
	stop_qemu
	result uefi "$rc"
else
	log "uefi: skipped, no OVMF at $OVMF_CODE (apt install ovmf)"
	FAILED=$((FAILED + 1))
fi

# --- UEFI with Secure Boot -------------------------------------------------
#
# The flags a firmware enforcing Secure Boot needs; $1 is its variables.
secure_boot() {
	echo "-machine q35,smm=on -global driver=cfi.pflash01,property=secure,value=on" \
		"-drive if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_SB_CODE" \
		"-drive if=pflash,format=raw,unit=1,file=$1"
}

# A boot whose serial log must say Secure Boot is on, and show PATTERN.
secure_boot_passed() {
	grep -q "$SECURE_BOOTED" "$LOGS/$1.log" && grep -q "$2" "$LOGS/$1.log"
}

if [ -f "$OVMF_SB_CODE" ] && [ -f "$OVMF_SB_VARS" ]; then
	log "uefi-secureboot: booting the ISO on a USB stick with Secure Boot enforced"
	cp "$OVMF_SB_VARS" "$WORK/vars-sb.fd"
	rc=0
	# shellcheck disable=SC2046
	boot_until uefi-secureboot "$KERNEL_STARTED" "$FIRMWARE_TIMEOUT" \
		$(secure_boot "$WORK/vars-sb.fd") \
		-drive "if=none,id=stick,format=raw,readonly=on,file=$ISO" \
		-device qemu-xhci,id=xhci -device "usb-storage,bus=xhci.0,drive=stick,bootindex=0" || rc=$?
	stop_qemu
	[ "$rc" -eq 0 ] && ! secure_boot_passed uefi-secureboot "$KERNEL_STARTED" && rc=1
	result uefi-secureboot "$rc"
else
	log "uefi-secureboot: skipped, no Secure Boot OVMF at $OVMF_SB_CODE (apt install ovmf)"
	FAILED=$((FAILED + 1))
fi

# --- the self-test ---------------------------------------------------------
xorriso -osirrox on -indev "$ISO" \
	-extract /casper/vmlinuz "$WORK/vmlinuz" \
	-extract /casper/initrd "$WORK/initrd" \
	-extract /boot/grub/grub.cfg "$WORK/grub.cfg" >/dev/null 2>&1 ||
	die "cannot extract the kernel and grub.cfg from $ISO"

cmdline=$(sed -n '/run the self-test/,/}/s/^[[:space:]]*linux \/casper\/vmlinuz //p' "$WORK/grub.cfg")
[ -n "$cmdline" ] || die "no self-test entry in the ISO's grub.cfg"
cmdline=$(printf '%s' "$cmdline" |
	sed 's/ console=ttyS0,115200 console=tty0/ console=tty0 console=ttyS0,115200/;
	     s/omnia\.selftest\( \|$\)/omnia.selftest=poweroff\1/;
	     s/ ---/ toram ---/')
grep -q 'toram omnia\.install' "$WORK/grub.cfg" || die "the ISO's Install entries do not copy it into memory (toram)"
case $cmdline in *" toram "*) ;; *) die "no toram on the self-test's command line: $cmdline" ;; esac
log "selftest: kernel command line: $cmdline"

# A USB smart-card reader, which no kernel driver drives: card readers are
# driven from userspace. It is the device the self-test has a coding agent
# write a driver for (rung 5), so it must have no driver to begin with.
#
# And two more serial ports, ttyS1 and ttyS2, wired to each other like a
# null-modem cable, over UDP on the host's loopback. The self-test plays a
# device on ttyS2 and has the agent write a driver for it on ttyS1.
WIRE_A=${WIRE_A:-47911}
WIRE_B=${WIRE_B:-47912}
#
# And signed update repositories for omni update to take from (update-repos.sh),
# on a read-only FAT disk QEMU makes from a directory.
UPDATE_DEBS=${UPDATE_DEBS:-$DISTRO/packaging/out}
sh "$HERE/update-repos.sh" "$UPDATE_DEBS" "$WORK/updates" ||
	die "could not make the update repositories from $UPDATE_DEBS"
#
# And on the same disk, tinylaya: a tiny untrained Laya that llama.cpp's own
# tests use, for the decision-model checks. It decides nothing usefully; it
# proves the unit, its socket and the router's eval end to end. Pinned to a
# commit and a SHA-256 like any model, and kept in MODEL_CACHE between runs.
TINYLAYA_URL=https://huggingface.co/ggml-org/tinylaya-for-testing-gguf/resolve/db8373bdf1621f95b7db9eb0444539e1facbec96/tinylaya-for-testing-Q8_0.gguf
TINYLAYA_SHA256=a8b2b8f7fe6b7e10a884c55bf72362b0a8701e40dc3f332831d58246e5fa0b70
MODEL_CACHE=${MODEL_CACHE:-$DISTRO/.model-cache}
tinylaya=$MODEL_CACHE/tinylaya-for-testing-Q8_0.gguf
matches() { echo "$TINYLAYA_SHA256  $1" | sha256sum -c --status 2>/dev/null; }
if ! matches "$tinylaya"; then
	mkdir -p "$MODEL_CACHE"
	log "fetching tinylaya for the decision-model checks"
	curl -sSfL --retry 3 -o "$tinylaya.part" "$TINYLAYA_URL" ||
		die "could not download tinylaya from $TINYLAYA_URL"
	matches "$tinylaya.part" || { rm -f "$tinylaya.part"; die "tinylaya does not match its pin"; }
	mv "$tinylaya.part" "$tinylaya"
fi
cp "$tinylaya" "$WORK/updates/tinylaya.gguf"
#
# And the ISO written on a 20 GB USB drive, as Rufus's DD mode or dd would
# write it: the medium the session boots from, and the drive omnia-install
# puts Omnia on, found in the guest by its serial. No CD: once copied into
# memory, the session reads nothing from the drive.
DISK=$WORK/installed.qcow2
qemu-img convert -q -f raw -O qcow2 "$ISO" "$DISK"
qemu-img resize -q "$DISK" 20G
rc=0
# 6 GB: the session holds a copy of the ISO in memory beside the model.
MEMORY=6144
boot_until selftest 'OMNIA-SELFTEST: RESULT' "$SELFTEST_TIMEOUT" \
	-device qemu-xhci,id=xhci -device usb-ccid,bus=xhci.0 \
	-drive "if=none,id=stick,format=qcow2,file=$DISK" \
	-device "usb-storage,bus=xhci.0,drive=stick,serial=omnia-target" \
	-serial "udp:127.0.0.1:$WIRE_B@127.0.0.1:$WIRE_A" \
	-serial "udp:127.0.0.1:$WIRE_A@127.0.0.1:$WIRE_B" \
	-drive "if=virtio,format=raw,readonly=on,file=fat:$WORK/updates" \
	-kernel "$WORK/vmlinuz" -initrd "$WORK/initrd" -append "$cmdline" || rc=$?
# Give it a moment to power off on its own, then make sure it is gone.
sleep 5
stop_qemu
MEMORY=

grep 'OMNIA-SELFTEST' "$LOGS/selftest.log" | grep -v MOK-CERT | sed 's/^.*OMNIA-SELFTEST: /  /' >&2 || true
if [ "$rc" -eq 0 ] && grep -q 'OMNIA-SELFTEST: RESULT PASS' "$LOGS/selftest.log"; then
	result selftest 0
else
	result selftest 1
fi

# --- the installed system --------------------------------------------------
#
# The disk the self-test installed to, booted on its own. Its kernel command
# line, written by omnia-install, carries omnia.selftest=poweroff and the
# serial console, so it runs the self-test too, with the same devices.
if grep -q 'OMNIA-SELFTEST: PASS installer_puts_omnia_on_a_disk' "$LOGS/selftest.log"; then
	# The self-test's installer check printed the certificate of the key the
	# installed module is signed with. Put it in shim's list in the firmware's variables, as the
	# blue screen at the first start would, and run the whole installed
	# self-test with Secure Boot enforced: the module must load under lockdown.
	# First, and on a snapshot, so that the BIOS boot after it is a first boot
	# of the disk too.
	log "installed-uefi-secureboot: the installed disk with Secure Boot enforced and its key enrolled"
	cert=$(sed -n 's/.*OMNIA-SELFTEST: MOK-CERT \([A-Za-z0-9+/=]*\).*/\1/p' "$LOGS/selftest.log" | tail -1)
	rc=0
	if [ -z "$cert" ]; then
		log "installed-uefi-secureboot: the self-test printed no key certificate for the installed disk"
		rc=1
	elif ! command -v virt-fw-vars >/dev/null; then
		log "installed-uefi-secureboot: no virt-fw-vars (apt install python3-virt-firmware)"
		rc=1
	else
		printf '%s' "$cert" | base64 -d > "$WORK/mok.der"
		openssl x509 -inform DER -in "$WORK/mok.der" -outform PEM -out "$WORK/mok.pem"
		# 605dab50-...: shim's own GUID, the owner it gives keys enrolled with it.
		virt-fw-vars --input "$OVMF_SB_VARS" --output "$WORK/vars-installed-sb.fd" \
			--add-mok 605dab50-e046-4300-abb6-3dd810dd8b23 "$WORK/mok.pem" >/dev/null || rc=1
	fi
	if [ "$rc" -eq 0 ]; then
		# shellcheck disable=SC2046
		boot_until installed-uefi-secureboot 'OMNIA-SELFTEST: RESULT' "$SELFTEST_TIMEOUT" \
			$(secure_boot "$WORK/vars-installed-sb.fd") \
			-drive "if=none,id=disk,format=qcow2,file=$DISK,snapshot=on" \
			-device "virtio-blk-pci,drive=disk,bootindex=0" \
			-device qemu-xhci,id=xhci -device usb-ccid,bus=xhci.0 \
			-serial "udp:127.0.0.1:$WIRE_B@127.0.0.1:$WIRE_A" \
			-serial "udp:127.0.0.1:$WIRE_A@127.0.0.1:$WIRE_B" \
			-drive "if=virtio,format=raw,readonly=on,file=fat:$WORK/updates" || rc=$?
		sleep 5
		stop_qemu
		grep 'OMNIA-SELFTEST' "$LOGS/installed-uefi-secureboot.log" | grep -v MOK-CERT |
			sed 's/^.*OMNIA-SELFTEST: /  /' >&2 || true
		grep -q 'OMNIA-SELFTEST: RESULT PASS' "$LOGS/installed-uefi-secureboot.log" || rc=1
		secure_boot_passed installed-uefi-secureboot 'PASS secure_boot_holds -- Secure Boot on' || rc=1
	fi
	result installed-uefi-secureboot "$rc"

	log "installed: booting the installed disk through its own GRUB (BIOS)"
	rc=0
	boot_until installed 'OMNIA-SELFTEST: RESULT' "$SELFTEST_TIMEOUT" \
		-drive "if=none,id=disk,format=qcow2,file=$DISK" \
		-device "virtio-blk-pci,drive=disk,bootindex=0" \
		-device qemu-xhci,id=xhci -device usb-ccid,bus=xhci.0 \
		-serial "udp:127.0.0.1:$WIRE_B@127.0.0.1:$WIRE_A" \
		-serial "udp:127.0.0.1:$WIRE_A@127.0.0.1:$WIRE_B" \
		-drive "if=virtio,format=raw,readonly=on,file=fat:$WORK/updates" || rc=$?
	sleep 5
	stop_qemu
	grep 'OMNIA-SELFTEST' "$LOGS/installed.log" | grep -v MOK-CERT | sed 's/^.*OMNIA-SELFTEST: /  /' >&2 || true
	if [ "$rc" -eq 0 ] && grep -q 'OMNIA-SELFTEST: RESULT PASS' "$LOGS/installed.log"; then
		result installed 0
	else
		result installed 1
	fi

	log "installed-uefi: booting the installed disk through its own GRUB (UEFI)"
	cp "$OVMF_VARS" "$WORK/vars-installed.fd"
	rc=0
	boot_until installed-uefi 'Command line: BOOT_IMAGE=/boot/vmlinuz' "$FIRMWARE_TIMEOUT" \
		-machine q35 \
		-drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE" \
		-drive "if=pflash,format=raw,file=$WORK/vars-installed.fd" \
		-drive "if=none,id=disk,format=qcow2,file=$DISK,snapshot=on" \
		-device "virtio-blk-pci,drive=disk,bootindex=0" || rc=$?
	stop_qemu
	result installed-uefi "$rc"

else
	log "installed: skipped, because the self-test did not install to the disk"
	result installed 1
fi

[ "$FAILED" -eq 0 ] || die "$FAILED boot(s) failed"
log "all boots passed"
