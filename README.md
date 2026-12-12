# Synk

Lean, encrypted, LAN-only companion between **Windows** and **Android** built on a shared Rust core.

## What It Does

- **Ultra-low-latency Remote Trackpad & Live Keyboard** — Unpacks Android's full touch digitizer history into 38-byte ChaCha20-Poly1305 UDP packets (`IP_TOS` low-delay QoS + `WIFI_MODE_FULL_LOW_LATENCY`), with reliable mTLS 1.3 delivery for clicks, live-streaming keystrokes, and Gboard voice dictation.
- **Bidirectional Clipboard (Text, OTPs & Images)** — Zero-poll Win32 `WM_CLIPBOARDUPDATE` with PNG + `CF_DIB` support and Windows Clipboard History exclusion for OTPs; 3 zero-hack Android channels (1-tap `Send to PC` text-selection action, Android Share Sheet for images/files, and Quick Settings Tile / persistent notification grabber).
- **Resumable, Verified File & Folder Transfers** — Both ways, from Explorer's Send to, a drop tile or the phone's Files tab: BLAKE3-hashed 4 MiB pieces that pause, resume and retry where they stopped, credit flow control that keeps keys and clicks ahead of file data, and strict NTFS path-traversal/ADS sanitization into `Downloads\Synk` (PC) and `Download/Synk` (phone).
- **LAN-First Security & Privacy** — Local UDP discovery (`41720`), TOFU Ed25519 certificate pinning with 6-digit SAS pairing (`41721`), ephemeral per-session ChaCha20-Poly1305 UDP keys (`41722`) with a 64-packet replay window, and process-scoped Android `BiometricPrompt` gating.

## Download

Each release on the GitHub Releases page carries the Windows app (`Synk-<version>-windows-x64.zip`), the Android app (`Synk-<version>-android-arm64.apk`) and the full changelog; the two apps are also attached as `Synk-windows-x64.zip` and `Synk-android.apk`, so `releases/latest/download/<name>` always fetches the newest. Install the same version on both sides: the release notes say when an update must be installed on the PC and the phone together. Every release's notes and changelog are also in [`docs/release-notes/`](docs/release-notes/) and [`docs/changelog/`](docs/changelog/).

## Tree-Branch Workspace

```text
crates/
├── synk-core/      # Shared Rust engine: config, logging, crypto, protocol, sanitize, discovery, transport, transfers
├── synk-bench/     # Empirical 60–1000 Hz encrypted UDP + Win32 SendInput latency benchmark
├── synk-windows/   # Windows User-Session tray daemon + minimal destroy-on-close Tauri v2 UI (Outfit font)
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

Building, testing, the pre-commit hook, the commit-message format and what CI checks are in [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Synk is free software under the GNU General Public License, version 3 only (`GPL-3.0-only`); see [LICENSE](LICENSE).

Bundled third-party assets keep their own licenses, shipped next to them:

- [Outfit](https://github.com/Outfitio/Outfit-Fonts) and [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) fonts, SIL Open Font License 1.1 (`crates/synk-windows/ui/fonts/`, `crates/synk-android/app/src/main/assets/licenses/`).
- [Lucide](https://lucide.dev) icons, ISC License (`crates/synk-windows/ui/icons/LICENSE.txt`, `crates/synk-android/app/src/main/assets/licenses/lucide-LICENSE.txt`).

Rust dependencies are checked against a GPL-3.0-compatible license list (`deny.toml`) in CI.
