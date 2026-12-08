# Synk

Lean, encrypted, LAN-only companion between **Windows** and **Android** built on a shared Rust core.

## What It Does

- **Ultra-low-latency Remote Trackpad & Live Keyboard** — Unpacks Android's full touch digitizer history into 42-byte ChaCha20-Poly1305 UDP packets (`IP_TOS` low-delay QoS + `WIFI_MODE_FULL_LOW_LATENCY`), with reliable mTLS 1.3 delivery for clicks, live-streaming keystrokes, and Gboard voice dictation.
- **Bidirectional Clipboard (Text, OTPs & Images)** — Zero-poll Win32 `WM_CLIPBOARDUPDATE` with PNG + `CF_DIB` support and Windows Clipboard History exclusion for OTPs; 4 zero-hack Android channels (0-tap opt-in SMS/Email OTP extractor, 1-tap `#1`-ranked `Copy to PC` text-selection action via `aa.synk`, Android Share Sheet for images/files, and Quick Settings Tile / persistent notification grabber).
- **Verified File & Media Transfers** — 64 KB chunked streaming with incremental SHA-256 verification and strict NTFS path-traversal/ADS sanitization into `Downloads\Synk`.
- **LAN-First Security & Privacy** — Local UDP discovery (`41720`), TOFU Ed25519 certificate pinning with 6-digit SAS pairing (`41721`), ephemeral per-session ChaCha20-Poly1305 UDP keys (`41722`) with a 64-packet replay window, and process-scoped Android `BiometricPrompt` gating.

## Tree-Branch Workspace

```text
crates/
├── synk-core/      # Shared Rust engine: config, logging, crypto, protocol, sanitize, discovery, transport
├── synk-bench/     # Empirical 60–1000 Hz encrypted UDP + Win32 SendInput latency benchmark
├── synk-windows/   # Windows User-Session tray daemon + minimal destroy-on-close Tauri v2 UI (Outfit font)
├── synk-ffi/       # Thin Rust JNI bridge compiled to arm64-v8a libsynk_ffi.so
└── synk-android/   # Native Kotlin Android app (package: aa.synk, Material You 3.0 Kinetic S-Flow icon)
```

## Quickstart

### Windows Host
```powershell
cargo test --workspace
cargo run --release -p synk-bench
cargo run --release -p synk-windows
```

### Android Client (`aa.synk`)
```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1 -Install
```
Requires Android SDK + NDK (`27.1`) and project-isolated `.toolchain/` (`jdk21`, `cargo-ndk`, `gradle`).
