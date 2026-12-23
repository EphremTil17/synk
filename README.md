# Synk

Lean, encrypted, LAN-only companion between **Windows** and **Android** built on a shared Rust core.

## What It Does

- **Ultra-low-latency Remote Trackpad & Live Keyboard** — Unpacks Android's full touch digitizer history into 38-byte ChaCha20-Poly1305 UDP packets (`IP_TOS` low-delay QoS + `WIFI_MODE_FULL_LOW_LATENCY`), with reliable mTLS 1.3 delivery for clicks, live-streaming keystrokes, and Gboard voice dictation.
- **Bidirectional Clipboard (Text, OTPs & Images)** — Zero-poll Win32 `WM_CLIPBOARDUPDATE` with PNG + `CF_DIB` support and Windows Clipboard History exclusion for OTPs; 3 zero-hack Android channels (1-tap `Send to PC` text-selection action, Android Share Sheet for images/files, and Quick Settings Tile / persistent notification grabber).
- **Resumable, Verified File & Folder Transfers** — Both ways, from Explorer's Send to, a drop tile or the phone's Files tab: BLAKE3-hashed 4 MiB pieces that pause, resume and retry where they stopped, credit flow control that keeps keys and clicks ahead of file data, and strict NTFS path-traversal/ADS sanitization into `Downloads\Synk` (PC) and `Download/Synk` (phone).
- **LAN-First Security & Privacy** — Local UDP discovery (`41720`), TOFU Ed25519 certificate pinning with 6-digit SAS pairing (`41721`), ephemeral per-session ChaCha20-Poly1305 UDP keys (`41722`) with a 64-packet replay window, and process-scoped Android `BiometricPrompt` gating. All device communication stays on your LAN.

## Administrator Windows and UAC Prompts

Windows does not let an ordinary program control administrator windows or UAC prompts, so by default Synk's pointer and keys stop there. **Settings > Control administrator windows and UAC prompts** changes that. It is off unless you turn it on.

- **What it installs:** one small Windows service, Synk Helper, in `%ProgramFiles%\Synk Helper`, with its own entry in Windows' Settings > Apps. It starts when a phone connects and stops shortly after the phone is gone, and it receives finished pointer and key events from Synk, nothing else.
- **What it does not do:** it never works on the lock screen or before you sign in, and it opens no network connection.
- **What to know first:** while it is on, another program running under your Windows account could use it too, for example to approve a UAC prompt. Leave it off if you don't need it.
- **Administrator approval:** once to turn it on, once to turn it off (which removes the service for every user of the PC), and once for an update of the helper itself. Synk's own updates never ask.
- **Not supported:** accounts without administrator rights, and Windows' Administrator Protection.

How it works and how it is kept small is in [crates/synk-helper](crates/synk-helper/README.md).

## Garbled Text in Notepad

If text from the phone comes out garbled in a program, such as Windows 11's Notepad, turn on **Settings > Advanced > Type slower**. Turning off Notepad's own spellcheck and autocorrect also helps.

## Internet Access

Synk uses your local network only for everything between your PC and phone, and sends zero telemetry, crash uploads, or analytics. While Synk runs on the PC, it announces the PC's name and a random Synk device id on the local network (UDP port `41720`) so your phone can find it, and never sends them beyond the local network.

On Windows desktop builds, opening the main window checks GitHub Releases for a newer version with one HTTPS request (`api.github.com`, with downloads pinned to GitHub's release hosts and sent only a generic `Synk/<version>` `User-Agent` — no machine, user, or device identifiers). After a successful check it checks again **at most once every 24 hours** (sooner only when an update failed and its details were lost); after a failed check (no network, a captive portal, or a release it cannot read) the next window open retries, at most once every 15 minutes while Synk keeps running (a restart allows the next open to retry at once). It never runs on a background timer or while Synk is closed to the tray, can be turned off in **Settings** (`Check for updates when Synk opens`), and verifies every installer's Ed25519 signature before launching it. Store builds contain no updater.

## Download

Each release on the GitHub Releases page carries the per-user Windows installer (`Synk-<version>-setup.exe`) and its Ed25519 signature (`Synk-<version>-setup.exe.sig`), the Android app (`Synk-<version>-android-arm64.apk`), and the full changelog; the two apps are also attached as `Synk-setup.exe` (`Synk-setup.exe.sig`) and `Synk-android.apk`, so `releases/latest/download/<name>` always fetches the newest. Install the same version on both sides: the release notes say when an update must be installed on the PC and the phone together. Every release's notes and changelog are also in [`docs/release-notes/`](docs/release-notes/) and [`docs/changelog/`](docs/changelog/). Uninstalling Synk on the PC removes everything it put there, offers to remove its settings, firewall rule and admin helper too, and never deletes the files you received. How to check a download, and how to report a vulnerability, is in [SECURITY.md](SECURITY.md).

## Tree-Branch Workspace

```text
crates/
├── synk-core/      # Shared Rust engine: config, logging, crypto, protocol, sanitize, discovery, transport, transfers
├── synk-bench/     # Empirical 60–1000 Hz encrypted UDP + Win32 SendInput latency benchmark
├── synk-windows/   # Windows User-Session tray daemon + minimal destroy-on-close Tauri v2 UI (Outfit font)
├── synk-helper/    # Optional Windows service that passes input on to administrator windows and UAC prompts
├── synk-ffi/       # Thin Rust JNI bridge compiled to arm64-v8a libsynk_ffi.so
└── synk-android/   # Native Kotlin Android app (code namespace aa.synk; application id in gradle.properties)
```

## Quickstart

### Windows Host
```powershell
cargo test --workspace
cargo run --release -p synk-bench
cargo run --release -p synk-windows
```

### Android Client
```powershell
pwsh scripts/build-android.ps1 -Install
```
Requires Android SDK + NDK (`27.1`) and project-isolated `.toolchain/` (`jdk21`, `cargo-ndk`, `gradle`). Release APKs are signed with the release key when one is configured, otherwise with the debug key.

Building, testing, the pre-commit hook, the commit-message format and what CI checks are in [CONTRIBUTING.md](CONTRIBUTING.md). Turning a crash report into file and line is in [docs/decoding-crash-reports.md](docs/decoding-crash-reports.md).

## License

Synk is free software under the GNU General Public License, version 3 only (`GPL-3.0-only`); see [LICENSE](LICENSE).

Bundled third-party assets keep their own licenses, shipped next to them:

- [Outfit](https://github.com/Outfitio/Outfit-Fonts) and [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) fonts, SIL Open Font License 1.1 (`crates/synk-windows/ui/fonts/`, `crates/synk-android/app/src/main/assets/licenses/`).
- [Lucide](https://lucide.dev) icons, ISC License (`crates/synk-windows/ui/icons/LICENSE.txt`, `crates/synk-android/app/src/main/assets/licenses/lucide-LICENSE.txt`).

Rust dependencies are checked against a GPL-3.0-compatible license list (`deny.toml`) in CI.
