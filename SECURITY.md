# Security

## Reporting a vulnerability

Please report it privately, not in a public issue. On the repository's
[Security tab](https://github.com/EphremTil17/synk/security), choose **Report a vulnerability**
([direct link](https://github.com/EphremTil17/synk/security/advisories/new)). Only the maintainer
sees the report.

Say what you found, the version of each app (PC and phone), and how to reproduce it. A proof of
concept helps but is not required.

## Which versions get fixes

Only the latest release. A fix ships as a new release of both apps; older versions are not
patched.

## What to expect

- Synk is maintained in spare time: expect a first answer within about a week.
- The report stays private while it is confirmed and fixed. You are kept up to date in the same
  private thread, and told if the report is not accepted and why.
- When the fixed release is out, the advisory is published, with credit to you unless you prefer
  otherwise.

## The admin helper

The optional helper (Settings > **Control administrator windows and UAC prompts**, off by default) is
the only part of Synk that runs with system rights. What it is meant to hold against, and what not:

- Another user of the PC, a sandboxed program and anything on the network cannot use it. It serves
  only the users it was turned on for, each in their own session.
- It accepts pointer and key events of a fixed size and nothing else: no path, command, name or
  setting. A way to make it do anything more is a vulnerability.
- It injects nothing while the PC is locked, apart from letting go of what it had pressed. A way
  around that is a vulnerability. (Input that is on its way at the very moment the PC locks can
  still arrive.)
- Its program and its settings can be changed only by administrators.
- A program that already runs under the same Windows account **can** use it while it is on, for
  example to approve a UAC prompt. That is a known limit, stated next to the switch, not a
  vulnerability.

Its source is in [crates/synk-helper](crates/synk-helper).

## Checking a download

Every release from 0.5.0 on lists the SHA-256 of each file in `SHA256SUMS`, and the apps carry a
GitHub build provenance attestation: proof that the file was built by this repository's release
workflow.

```sh
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify Synk-setup.exe --repo EphremTil17/synk --signer-workflow EphremTil17/synk/.github/workflows/release.yml
gh attestation verify Synk-android.apk --repo EphremTil17/synk --signer-workflow EphremTil17/synk/.github/workflows/release.yml
```

On Windows PowerShell, check a file's hash and compare it with its line in `SHA256SUMS`:

```powershell
Get-FileHash Synk-setup.exe -Algorithm SHA256
```

The first command checks the files in the current folder against the list; the attestation commands
need the [GitHub CLI](https://cli.github.com), signed in to any GitHub account (`gh auth login`),
and also accept the versioned file names and `--source-ref refs/tags/v<version>` to pin a specific
tag.

## Windows update signatures

Each Windows installer ships an Ed25519 signature (`Synk-<version>-setup.exe.sig`, also attached as
`Synk-setup.exe.sig`) over the version-bound UTF-8 LF statement
`synk-update-v1\n<version>\n<sha256>\n` ([docs/update-signing.md](docs/update-signing.md)).

The 32-byte Ed25519 public key is committed in
`crates/synk-windows/src/update/update-public-key.hex` (64 lowercase hex characters and one LF).
To verify a downloaded installer yourself with OpenSSL 3, read that file **at the release's tag**
(`v<version>`) so a later key rotation does not give you a newer key:

```sh
VERSION=0.5.0
PUBKEY_HEX=$(git show "v${VERSION}:crates/synk-windows/src/update/update-public-key.hex" | tr -d '\n')
SHA256=$(sha256sum "Synk-${VERSION}-setup.exe" | awk '{print tolower($1)}')
printf 'synk-update-v1\n%s\n%s\n' "$VERSION" "$SHA256" > update-message.txt
tr -d '\r\n' < "Synk-${VERSION}-setup.exe.sig" | openssl base64 -d -A > update.sig.raw
printf '302a300506032b6570032100%s' "$PUBKEY_HEX" | xxd -r -p > update-pub.der
openssl pkeyutl -verify -rawin -pubin -keyform DER -inkey update-pub.der \
  -in update-message.txt -sigfile update.sig.raw
```

The private key lives in the GitHub Actions secret `SYNK_UPDATE_KEY` inside the `release`
environment (configured on GitHub so only `v*` tag workflows may deploy to it), plus an offline
backup kept by the owner. In `.github/workflows/release.yml`, only the isolated `sign` job
(`environment: release`, `permissions: {}`) references `SYNK_UPDATE_KEY`, and it builds and runs no
repository code. Because installed copies trust only the key compiled into them, rotating the key
after loss or compromise requires users on earlier versions to install the next release manually
once.
