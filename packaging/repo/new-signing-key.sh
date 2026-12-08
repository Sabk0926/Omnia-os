#!/bin/sh
# Make Omnia's archive signing key. Run it once, on your own machine.
#
#   packaging/repo/new-signing-key.sh [private-key-file]
#
# Writes:
#   packaging/omnia-archive-keyring/keys/omnia-archive-<id>.asc
#       the public key. Commit it: every image built after that trusts it.
#   <private-key-file> (default ./omnia-archive-signing-key.asc, mode 0600)
#       the private key. Put it in the repository's Actions secrets, then
#       keep it offline and delete this copy:
#           gh secret set OMNIA_REPO_SIGNING_KEY < omnia-archive-signing-key.asc
#
# The key is made in a throwaway GnuPG home, so nothing is added to yours.
# Ed25519, signing only, no passphrase (CI signs with it unattended), and no
# expiry: rotating it means shipping a new keyring first (keys/README.md).
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
KEYS=$HERE/../omnia-archive-keyring/keys
PRIVATE=${1:-./omnia-archive-signing-key.asc}

command -v gpg >/dev/null || { echo "needs gpg (apt install gnupg)" >&2; exit 1; }
[ -e "$PRIVATE" ] && { echo "$PRIVATE exists; not overwriting it" >&2; exit 1; }

home=$(mktemp -d)
trap 'gpgconf --homedir "$home" --kill all 2>/dev/null; rm -rf "$home"' EXIT
chmod 700 "$home"

GNUPGHOME=$home gpg --batch --passphrase '' \
	--quick-gen-key "Omnia OS archive signing key" ed25519 sign never
id=$(GNUPGHOME=$home gpg --batch --with-colons --list-keys | awk -F: '/^fpr:/ {print $10; exit}')
short=$(printf '%s' "$id" | tail -c 16)

mkdir -p "$KEYS"
GNUPGHOME=$home gpg --batch --armor --export "$id" > "$KEYS/omnia-archive-$short.asc"
umask 077
GNUPGHOME=$home gpg --batch --armor --export-secret-keys "$id" > "$PRIVATE"

cat <<MSG
Made Omnia's archive signing key $id.

Public key:  $KEYS/omnia-archive-$short.asc   (commit this)
Private key: $PRIVATE

Next:
  gh secret set OMNIA_REPO_SIGNING_KEY < $PRIVATE
then store $PRIVATE offline and delete this copy.
MSG
