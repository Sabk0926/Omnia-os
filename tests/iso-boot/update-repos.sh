#!/bin/sh
# The update repositories the self-test takes updates from.
#
#   tests/iso-boot/update-repos.sh <debs-dir> <out-dir>
#
# Each is a signed flat repository holding every Omnia package of this build
# again, repacked under a later version with the packages' pins on each
# other moved with it, the way a real release moves them all together:
#
#   good/          <version>+update1, signed by the test key
#   broken/        <version>+update2, signed by the test key, with omniad's
#                  unit made to fail: omni update must take it back
#   forged/        <version>+update3, signed by a key nothing trusts: apt
#                  must refuse it and omni update must change nothing
#   gpu/           this build's omnia-llama-vulkan as it is, with Ubuntu's
#                  libvulkan1, signed by the test key: the self-test installs
#                  the Vulkan backend from it, offline
#   test-key.gpg   the test key, which the self-test trusts for these alone
#
# omnia-archive-keyring is left out: it names Omnia's real repository, and a
# test that updated it would point apt at GitHub.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
DISTRO=$(cd "$HERE/../.." && pwd)
VERSION=$(cat "$DISTRO/VERSION")
DEBS=${1:?usage: update-repos.sh <debs-dir> <out-dir>}
OUT=${2:?usage: update-repos.sh <debs-dir> <out-dir>}

log() { echo "update-repos: $*" >&2; }

work=$(mktemp -d)
trap 'for h in "$work"/gnupg-*; do gpgconf --homedir "$h" --kill all 2>/dev/null || true; done; rm -rf "$work"' EXIT

key() {
	home=$work/gnupg-$1
	mkdir -p "$home"
	chmod 700 "$home"
	GNUPGHOME=$home gpg --batch --quiet --passphrase '' \
		--quick-gen-key "Omnia self-test $1 <selftest@omnia.invalid>" ed25519 sign never
}
key trusted
key forged
mkdir -p "$OUT"
GNUPGHOME=$work/gnupg-trusted gpg --batch --export > "$OUT/test-key.gpg"

pinned=$(printf '%s' "$VERSION" | sed 's/[.]/\\./g')

# repack <new version> <out dir> [broken]
repack() {
	new=$1
	dest=$2
	mkdir -p "$dest"
	for deb in "$DEBS"/*_"$VERSION"_*.deb; do
		case "$(basename "$deb")" in omnia-archive-keyring_*) continue ;; esac
		root=$work/root
		rm -rf "$root"
		dpkg-deb -R "$deb" "$root"
		sed -i -e "s/^Version: .*/Version: $new/" \
			-e "s/(\(=\|>=\) $pinned)/(\1 $new)/g" "$root/DEBIAN/control"
		unit=$root/usr/lib/systemd/system/omniad.service
		if [ "${3:-}" = broken ] && [ -f "$unit" ]; then
			sed -i 's|^ExecStart=.*|ExecStart=/bin/false|' "$unit"
			(cd "$root" && find . -path ./DEBIAN -prune -o -type f -printf '%P\0' |
				sort -z | xargs -0r md5sum > DEBIAN/md5sums)
		fi
		dpkg-deb --root-owner-group -Zxz --build "$root" "$dest/" >/dev/null
	done
	rm -rf "$work/root"
}

for name in good broken forged; do
	case $name in
	good) repack "$VERSION+update1" "$work/debs-$name" ;;
	broken) repack "$VERSION+update2" "$work/debs-$name" broken ;;
	forged) repack "$VERSION+update3" "$work/debs-$name" ;;
	esac
	signer=trusted
	[ "$name" = forged ] && signer=forged
	GNUPGHOME=$work/gnupg-$signer sh "$DISTRO/packaging/repo/make-repo.sh" \
		"$work/debs-$name" "$OUT/$name"
done
vulkan=$(ls "$DEBS"/omnia-llama-vulkan_"$VERSION"_*.deb 2>/dev/null | head -1)
[ -n "$vulkan" ] || { log "no omnia-llama-vulkan_$VERSION in $DEBS"; exit 1; }
mkdir -p "$work/debs-gpu"
cp "$vulkan" "$work/debs-gpu/"
# The runner is the image's release (noble), so its libvulkan1 is the one the
# image's apt would take.
(cd "$work/debs-gpu" && apt-get download libvulkan1 >/dev/null 2>&1) ||
	{ log "cannot download libvulkan1"; exit 1; }
GNUPGHOME=$work/gnupg-trusted sh "$DISTRO/packaging/repo/make-repo.sh" "$work/debs-gpu" "$OUT/gpu"
log "good, broken, forged and gpu repositories in $OUT"
