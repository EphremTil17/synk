# Windows Update Signing Format

From Synk 0.5.0 onward, the built-in Windows updater launches a downloaded installer only when an
Ed25519 signature by the committed update public key verifies over a version-bound statement.

## Signed message (`synk-update-v1`)

The message signed by Ed25519 is UTF-8 with LF (`\n`) line endings and a trailing LF:

```text
synk-update-v1
<version>
<sha256>
```

Byte layout:

```text
synk-update-v1\n<version>\n<sha256>\n
```

- Line 1: literal prefix `synk-update-v1`. This format is permanent and never changes without a new prefix.
- Line 2: `<version>`, the release version without a leading `v` (strict numeric `major.minor.patch`,
  for example `0.5.1`). The updater takes `<version>` from the release it is offering, requires it to
  equal the version shown to the user, and requires it to be strictly newer than the running Synk.
- Line 3: `<sha256>`, the 64-character lowercase hexadecimal SHA-256 digest of the installer file bytes.

Any deviation — including CRLF (`\r\n`) line endings, uppercase hex, or a signature created for a
different version of the same bytes — fails verification.

## Signature asset (`.sig`)

Each release attaches `Synk-<version>-setup.exe.sig` (and `Synk-setup.exe.sig` for latest links).
It contains the 64-byte Ed25519 signature encoded as standard base64 with `=` padding on one line
(88 ASCII characters plus an optional trailing LF or CRLF).

## Verifying manually with OpenSSL 3

The authoritative 32-byte Ed25519 public key is committed in its own file at
`crates/synk-windows/src/update/update-public-key.hex` (64 lowercase hex characters and one LF).
Read it **at the release's tag** (`v<version>`) so a later key rotation does not give you a newer key:

```sh
VERSION=0.5.1
PUBKEY_HEX=$(git show "v${VERSION}:crates/synk-windows/src/update/update-public-key.hex" | tr -d '\n')
SHA256=$(sha256sum "Synk-${VERSION}-setup.exe" | awk '{print tolower($1)}')
printf 'synk-update-v1\n%s\n%s\n' "$VERSION" "$SHA256" > update-message.txt
tr -d '\r\n' < "Synk-${VERSION}-setup.exe.sig" | openssl base64 -d -A > update.sig.raw
printf '302a300506032b6570032100%s' "$PUBKEY_HEX" | xxd -r -p > update-pub.der
openssl pkeyutl -verify -rawin -pubin -keyform DER -inkey update-pub.der \
  -in update-message.txt -sigfile update.sig.raw
```

## Verification lock and threat model

The updater verifies the downloaded installer over an open `FILE_SHARE_READ` handle (preventing
writes and deletes) and holds that handle across `CreateProcessW` until the installer's loader
image is mapped. Inno Setup's loader then re-opens the installer file by path to unpack its
payload. Another process running as the same Windows user is out of scope here, because any
same-user process can already overwrite `synk-windows.exe` in the per-user install folder directly.

## Key lifecycle

- **Storage:** the Ed25519 private key (PKCS#8 PEM) lives in the GitHub Actions secret
  `SYNK_UPDATE_KEY` inside the `release` environment (configured with a deployment protection rule
  so only `v*` tag workflows may deploy to it), plus an offline backup kept by the owner. In
  `.github/workflows/release.yml`, only the isolated `sign` job (`environment: release`,
  `permissions: {}`) references `SYNK_UPDATE_KEY`, and that job builds and runs no repository code.
- **Rotation, loss, or leak:** installed copies trust only the public key compiled into them. Never
  regenerate the key for routine releases. If the private key is lost or compromised, commit the
  new 64-character lowercase hex public key in `crates/synk-windows/src/update/update-public-key.hex`
  and update `SYNK_UPDATE_KEY` in the `release` environment; users on earlier versions must then
  download and run the new installer manually once.
