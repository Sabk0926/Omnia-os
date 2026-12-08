#!/bin/sh
# Make a signed flat apt repository from a directory of .debs.
#
#   packaging/repo/make-repo.sh <debs-dir> <out-dir>
#
# Signs with the secret key in $GNUPGHOME (or the one named by
# $SIGNING_KEY_ID). If $KEYRING is set, the result is verified against it
# with gpgv and refused unless one of its keys signed it: the release job
# sets it to the keys every Omnia machine trusts, so a secret that does not
# match them cannot publish a repository no machine would accept.
#
# The repository is flat (apt's "Suites: ./"): Packages, Release, InRelease
# and Release.gpg next to the .debs, which is what lets it live as the files
# of one GitHub release.
set -eu

DEBS=${1:?usage: make-repo.sh <debs-dir> <out-dir>}
OUT=${2:?usage: make-repo.sh <debs-dir> <out-dir>}
log() { echo "make-repo: $*" >&2; }
die() { log "$*"; exit 1; }

for tool in apt-ftparchive gpg gzip; do
	command -v "$tool" >/dev/null || die "missing $tool"
done
ls "$DEBS"/*.deb >/dev/null 2>&1 || die "no .debs in $DEBS"

mkdir -p "$OUT"
cp "$DEBS"/*.deb "$OUT"/
cd "$OUT"
apt-ftparchive packages . > Packages
gzip -9nkf Packages
apt-ftparchive \
	-o APT::FTPArchive::Release::Origin=Omnia \
	-o APT::FTPArchive::Release::Label=Omnia \
	-o APT::FTPArchive::Release::Suite=stable \
	-o APT::FTPArchive::Release::Codename=omnia \
	-o APT::FTPArchive::Release::Architectures="amd64 all" \
	-o APT::FTPArchive::Release::Description="Omnia OS" \
	release . > Release

set -- --batch --yes
[ -n "${SIGNING_KEY_ID:-}" ] && set -- "$@" --local-user "$SIGNING_KEY_ID"
gpg "$@" --clearsign --output InRelease Release
gpg "$@" --armor --detach-sign --output Release.gpg Release

if [ -n "${KEYRING:-}" ]; then
	gpgv --keyring "$KEYRING" InRelease >/dev/null 2>&1 ||
		die "InRelease is not signed by any key in $KEYRING; refusing to publish it"
	gpgv --keyring "$KEYRING" Release.gpg Release >/dev/null 2>&1 ||
		die "Release.gpg is not signed by any key in $KEYRING; refusing to publish it"
	log "signed, and verified against $KEYRING"
fi
log "$(grep -c '^Package:' Packages) packages in $OUT"
