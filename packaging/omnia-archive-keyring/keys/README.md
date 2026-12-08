# Omnia's archive signing keys

Every Omnia machine trusts the public keys in this directory, and only
these, for updates from Omnia's repository: `build-debs.sh` turns them into
`/usr/share/keyrings/omnia-archive-keyring.gpg` in the `omnia-archive-keyring`
package, and the release job refuses to publish a repository that none of
them signed.

There is no key here until the repository's owner makes one. Until then
images are built without Omnia's repository, and `omni update` applies only
Ubuntu's updates. To make the key:

    packaging/repo/new-signing-key.sh

It writes the public key here, to commit, and the private key to a file that
goes into the repository's `OMNIA_REPO_SIGNING_KEY` Actions secret and then
somewhere offline. It never leaves your machine otherwise.

To rotate, add the new public key, release once with both trusted and the new
key signing, then remove the old one.
