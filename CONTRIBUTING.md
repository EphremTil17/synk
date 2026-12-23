# Contributing to Synk

Thanks for helping. Synk is a lean, encrypted, LAN-only companion between a Windows PC and an
Android phone, so changes are judged on two things: does it stay fast and pleasant in daily use,
and is the code direct (no speculative layers). Small, focused pull requests are easiest to review.

By contributing you agree that your work is released under the project's license, GPL-3.0-only
(see `LICENSE`).

## The workspace

```text
crates/
├── synk-core/      shared Rust engine: protocol, crypto, sessions, transfers (Windows, Linux, Android)
├── synk-ffi/       the Android engine: synk-core behind a JNI bridge, built as libsynk_ffi.so
├── synk-windows/   the PC app: a Tauri v2 tray app with a plain ES-module UI (Windows only)
├── synk-helper/    the optional admin helper, a Windows service: windows-sys and std only (Windows only)
├── synk-bench/     input-latency benchmark for the Windows host path (Windows only)
└── synk-android/   the Android app: Kotlin, Views, Gradle
```

## What you need

- **Rust** through rustup. `rust-toolchain.toml` pins the compiler (with rustfmt, clippy and the
  `aarch64-linux-android` target), and rustup installs it on first use.
- **Windows 10 or 11** to build and test `synk-windows`, `synk-helper` and `synk-bench` (WebView2 is
  part of Windows). `synk-core` and `synk-ffi` also build and test on Linux.
- **For the Android app:** JDK 21, Gradle 8.11.1, the Android SDK (platform 35), NDK
  27.1.12297006 and `cargo install cargo-ndk --version 4.1.2`.
  `scripts/build-android.ps1` expects them in an untracked `.toolchain/` folder at the repo root
  (`jdk21/`, `gradle/gradle-8.11.1/`, `cargo-bin/`); with your own installs, run the same two
  steps it runs (`cargo ndk ... build -p synk-ffi --release`, then `gradle assembleDebug`).

## Build and run

```powershell
cargo run -p synk-windows                                # the PC app (it listens on your LAN)
pwsh scripts/build-android.ps1 -Debug                    # debug APK, installs beside a release one
pwsh scripts/build-android.ps1                           # release APK
```

Release APKs are signed with the release key when one is configured (see Releases below) and with
the debug key otherwise; the build says which.

## Tests

| What | Command |
| --- | --- |
| Everything on Windows | `cargo test --workspace` |
| Core and the Android engine on Linux | `cargo test -p synk-core -p synk-ffi` |
| Android unit tests (JVM) | `gradle testDebugUnitTest` in `crates/synk-android` |

Tests open sockets on `127.0.0.1` only and work in temporary folders. A few groups are
`#[ignore]`d and opt-in:

- **Timing tests** (`timing_` in their names, today the benchmark's 2 ms pacing check) assert
  bounds that only hold on an otherwise idle machine, so they are kept out of the default run and
  of CI. Run them before a release, or when you change input pacing:
  `cargo test --workspace -- --ignored timing_`. Tests in the default run must pass on a busy
  machine: count what happened instead of timing it, or compare against a measurement taken in
  the same run (as the key-latency tests do against an idle key).
- **Tests that touch the real system** (the clipboard, the HKCU Run key, the WLAN adapter,
  scheduled tasks) and **benchmarks** say so in their `#[ignore]` reason. Never run
  `cargo test -- --ignored` without a filter.

Every bug fix and new behaviour comes with a test that fails without it, wherever a Rust test or
a Kotlin JVM test under `app/src/test` is practical.

## The pre-commit hook

Turn it on once per clone:

```sh
git config core.hooksPath .githooks
```

It checks only what you stage, with the same rules CI uses:

- staged Rust files, `Cargo.toml`, `Cargo.lock` or `rust-toolchain.toml`: `cargo fmt --check`
  and `cargo clippy --workspace --all-targets -- -D warnings`;
- staged `.kt` or `.kts` files: ktlint on the staged content, about a second once warm.
  `scripts/ktlint.sh` downloads the pinned ktlint (1.8.0, SHA-256 checked) into `.toolchain/`
  on first use and needs Java 11 or later (`JAVA_HOME`, `.toolchain/jdk21` or `java` on the
  PATH). Fix style with `sh scripts/ktlint.sh --format` and stage the result.

Don't skip the hook with `--no-verify`; CI runs the same checks.

## Code style

- **Rust:** `rustfmt` defaults and the workspace lints in `Cargo.toml` (clippy pedantic and
  nursery as errors). `#[allow]` is refused: use `#[expect(lint, reason = "...")]`. No
  `unwrap`/`expect` outside tests and no print macros in the apps. Doc comments say what the
  code does.
- **Kotlin:** ktlint with the rules in `.editorconfig` (the `intellij_idea` style, long lines
  allowed).
- Every text file is UTF-8 with LF line endings (`.gitattributes`).

## Commit messages

History is read by people and by tools (the release changelog is built from it), so every commit
message follows one format: a Conventional Commit header, then bold groups of one-line bullets.

```text
fix: Show today's activity times in the locale's own format

**Windows UI**
- fix `dom.js`: today's times use the locale's short form ("5:10 PM", or "17:10"), and activity older than today shows its date instead of a time that reads as today's

**Android**
- fix `TransferFormat.kt`, `TransferFormatTest.kt`: finished rows show the same short time, tested in a 12-hour and a 24-hour locale
```

- Header: `<type>: <Sentence case description of what someone notices>`, under about 100
  characters. Types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `style`,
  `chore`. Add `!` (`feat!:`) when the change breaks compatibility so the changelog groups it
  under Breaking changes (the "Update both apps" notice in release notes is added automatically
  when `PROTOCOL_VERSION` in `crates/synk-core` changes from the previous tag).
- Body: a bold group per part of the project (`**Shared**`, `**Windows Daemon**`,
  `**Windows UI**`, `**Android**`, `**Android Engine**`, `**Infra**`, `**CI**`, `**Docs**`), each
  holding bullets `- <kind> `<file>`: <what changed for the user or caller, and why>`, where kind
  is breaking, feat, fix, perf, refactor, removed, docs, test or build. Tests ride in the bullet
  of the change they prove. No paragraphs.
- No AI-attribution trailers.

## What CI checks

`.github/workflows/ci.yml` runs on every push and pull request; a newer push cancels the older run.

| Job | Checks |
| --- | --- |
| Rust on Linux | `cargo fmt --check`; clippy `-D warnings` and tests for `synk-core` and `synk-ffi`; clippy for the phone's target (`aarch64-linux-android`); dependency advisories and licenses with `cargo deny check advisories licenses sources` (`deny.toml`) |
| Windows app | clippy `-D warnings` and `cargo test --workspace`; store build check, clippy and updater stub tests (`--features store`); Inno Setup compilation of `installer/synk.iss`, and an install and uninstall of a renamed copy (`scripts/test-installer.ps1`) |
| Update signing | Runs `release.yml`'s OpenSSL 3 `sign` and `verify` steps against a stand-in installer using the committed test key (`crates/synk-windows/tests/test-update-key.pem`) and proves a mismatched key is rejected |
| Android app | ktlint on all Kotlin; `gradle testDebugUnitTest`; `gradle lintDebug`, which fails on lint errors not listed in `app/lint-baseline.xml` |

New dependencies must be under a GPL-3.0-compatible license on the allow list in `deny.toml`.
The lint baseline holds the findings the app had when lint joined CI; after fixing some, run
`gradle updateLintBaseline` in `crates/synk-android` and commit the smaller file.

## Releases (maintainers)

1. On an up-to-date `main` with CI green, and after the timing tests pass locally, run
   `pwsh scripts/release.ps1 <version>` (for example `0.4.0`). It refuses a dirty tree, bumps
   every version (Cargo, Tauri, Android versionName and versionCode), writes
   `docs/changelog/v<version>.md` and `docs/release-notes/v<version>.md` from the commits since
   the last tag, waits while you edit the release notes, then commits `build: Release <version>`
   and makes the annotated tag `v<version>`.
2. `git push origin main v<version>`. The tag starts `.github/workflows/release.yml`, which builds
   the per-user Windows installer (Inno Setup), signs it with the Ed25519 update key, builds the
   release APK, and publishes a GitHub Release with the release notes as its text and the changelog
   attached. The apps go up as `Synk-<version>-setup.exe` (+ `.sig`) and
   `Synk-<version>-android-arm64.apk`, and again as `Synk-setup.exe` (+ `.sig`) and
   `Synk-android.apk`, so `releases/latest/download/<name>` links never change. Each release also
   carries the symbol files that decode its crash reports
   ([docs/decoding-crash-reports.md](docs/decoding-crash-reports.md)), and `SHA256SUMS` and a build
   provenance attestation to check a download with ([SECURITY.md](SECURITY.md)).

The release workflow signs the Windows installer in an isolated `sign` job (`environment: release`,
`permissions: {}`, OpenSSL 3 only, no repository code built or executed) and signs the Android APK
in the single Gradle signing step, stopping with an error when any secret is missing. Store
`SYNK_UPDATE_KEY` in the GitHub `release` environment (configured with a deployment protection rule
limiting deployments to `v*` tags) and the Android signing keys in repository secrets (Settings >
Secrets and variables > Actions):

| Secret | Location | Value |
| --- | --- | --- |
| `SYNK_UPDATE_KEY` | Environment `release` (`v*` tags only) | Ed25519 private key in PKCS#8 PEM format (`openssl genpkey -algorithm ed25519`) for Windows updater `.sig` files |
| `SYNK_KEYSTORE_BASE64` | Repository | the release keystore (`.jks` or PKCS#12), base64-encoded |
| `SYNK_KEYSTORE_PASSWORD` | Repository | the keystore password |
| `SYNK_KEY_ALIAS` | Repository | the key's alias in the keystore |
| `SYNK_KEY_PASSWORD` | Repository | the key's password |

Generate the Windows Ed25519 release key pair once on a trusted machine with OpenSSL 3:

```sh
openssl genpkey -algorithm ed25519 -out synk-update-key.pem
openssl pkey -in synk-update-key.pem -pubout -outform DER | od -An -tx1 | tr -d ' \n' | tail -c 64
```

Commit the 64-character lowercase hex public key (followed by one LF newline) in
`crates/synk-windows/src/update/update-public-key.hex` (`release.yml` refuses to publish if the
file is malformed or still holds the test key), and store the PEM private key in `SYNK_UPDATE_KEY`
inside the `release` environment. Keep an offline backup of the private key; GitHub secrets cannot
be read back, and you must never regenerate the key for routine releases. If the private key is lost
or leaks, commit the new public key in `update-public-key.hex` and update `SYNK_UPDATE_KEY` in the
`release` environment — installed copies trust only the key compiled into them, so existing users
will need to download and install the new release manually once. The signed message format
(`synk-update-v1`) is documented in [docs/update-signing.md](docs/update-signing.md). Store builds
(`--features store`) compile the updater module to a no-op stub with no network code.

To build the Windows installer locally (Inno Setup 6.6.1+):

```powershell
cargo build --release --locked -p synk-windows -p synk-helper
ISCC.exe /DMyAppVersion=<version> /DBuildDir=..\target\release /DOutputDir=..\dist installer\synk.iss
```

Uninstalling always removes the program, its shortcuts and Send to entry, its startup and
notification entries in the registry, downloaded updates, and what Windows recorded under Synk's own
name (tray icon, notifications, Start menu). An interactive uninstall shows one window that also
offers to remove Synk's data, its Windows Firewall rule (`synk-windows.exe --fix-firewall remove`)
and, when installed, the admin helper; Windows asks for administrator permission for the last two. A
silent uninstall keeps these three; the helper can be removed in Settings > Apps > Synk Helper.
Received files are never deleted.

`pwsh scripts/test-installer.ps1` installs and uninstalls a renamed copy ("SynkTest") built around
stub programs and checks what is left. It does not touch an installed Synk and never asks for
administrator permission, but its windows appear on the screen for a few seconds.

Local release builds use the same key when the same variables are set (`SYNK_KEYSTORE_FILE` may
point at the keystore instead of `SYNK_KEYSTORE_BASE64`), or from an untracked
`crates/synk-android/keystore.properties` with `storeFile`, `storePassword`, `keyAlias` and
`keyPassword`.

The Android application id, `aa.wirebird.synk`, is set once, as `synk.applicationId` in
`crates/synk-android/gradle.properties`; debug builds add `.debug`. The Kotlin code keeps the
`aa.synk` namespace.
