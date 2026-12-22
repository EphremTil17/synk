# Decoding crash reports

The apps ship without symbols, so a crash shows addresses and shortened names instead of files and
lines. Every release from 0.5.0 on publishes the symbols of exactly the builds it ships:

| Release file | Holds | Decodes |
| --- | --- | --- |
| `Synk-<version>-symbols-windows.zip` | `synk_windows.pdb`, and from 0.6.0 on `synk_helper.pdb` | addresses in `synk-windows.exe` and `synk-helper.exe` |
| `Synk-<version>-symbols-android.zip` | `libsynk_ffi.so` with line tables, `mapping.txt` | native addresses in the phone's engine, shortened Kotlin names |

Symbols fit only the build they were made with: take them from the release whose version the
report names. The release builds also get the full SHA of the commit they are built from, in the
environment variable `SYNK_BUILD_COMMIT`; once the apps record it in their reports, it names the
source to read the result against (`git checkout <commit>`).

## What you need

- The [GitHub CLI](https://cli.github.com) (`gh`), or a browser, to download the release files.
- `llvm-symbolizer`, `llvm-addr2line` and `llvm-readelf` from the Android NDK, in
  `<sdk>/ndk/27.1.12297006/toolchains/llvm/prebuilt/<host>/bin`, where `<host>` is
  `windows-x86_64`, `linux-x86_64` or `darwin-x86_64`. The commands below call that folder
  `$NDK_BIN`.
- `retrace` from the Android SDK command-line tools, `<sdk>/cmdline-tools/latest/bin/retrace`
  (`retrace.bat` on Windows; it needs Java).

Fetch the files of the release, here 0.5.0, check them and unpack the symbol zips (in Git Bash on Windows):

```sh
gh release download v0.5.0 --repo EphremTil17/synk \
  --pattern 'Synk-0.5.0-symbols-*.zip' --pattern 'Synk-0.5.0-setup.exe' --pattern SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
unzip Synk-0.5.0-symbols-windows.zip -d windows
unzip Synk-0.5.0-symbols-android.zip -d android
```

Then place `synk-windows.exe` from that exact release into `windows/` alongside `synk_windows.pdb`: extract it from the `SHA256SUMS`-verified `Synk-0.5.0-setup.exe` with `innounp`, or copy `%LOCALAPPDATA%\Programs\Synk\synk-windows.exe` only after confirming Synk's **Settings > About** shows that exact version.

## Windows: an address in synk-windows.exe

`windows/` now holds `synk-windows.exe` and `synk_windows.pdb` side by side, which is how the tool
finds the PDB. The tool does not check that the PDB belongs to this exe, so take both from the same
release (`SHA256SUMS` covers `Synk-0.5.0-setup.exe` and `Synk-0.5.0-symbols-windows.zip`, not an
already-installed exe on disk).

A panic message already says where the panic itself is (`panicked at
crates\synk-core\src\protocol\chunk.rs:43:9`); the addresses of the backtrace give its callers.
What the tool takes is a frame's offset from where the exe was loaded, like `0x40f2a1` in
`synk-windows.exe+0x40f2a1`. If the report shows absolute addresses (`0x7ff6c8d7214a`), subtract
the address the exe was loaded at, which the report must then give too
(`0x7ff6c8d7214a - 0x7ff6c8d70000 = 0x214a`). Every frame but the innermost is a return address,
just past its call: subtract 1 from those, or the line can be the one after the call.

```sh
cd windows
"$NDK_BIN/llvm-symbolizer" --obj=synk-windows.exe --relative-address -p -i -f 0x400000
```

```text
synk_windows::main::inner::closure$0<...> at .\crates\synk-windows\src\main.rs:215:0
```

Several addresses can follow each other on the command line, and a function that was inlined
into its caller is listed above it, the caller marked `(inlined by)`. Synk's files start at
`.\crates`, a dependency's at `<crate>-<version>\`, and those of Rust's standard library at
`/rustc/<compiler commit>/library`.

## Android: a native frame in libsynk_ffi.so

A native crash (a tombstone, or `adb logcat`) lists frames like

```text
#00 pc 00000000000d22e4  /data/app/.../lib/arm64/libsynk_ffi.so (BuildId: 798098f8d6d15c7199a0899d175ffa2b34718d19)
```

The `BuildId` says which build of the library crashed. Check that the symbol file is that build,
then resolve the `pc` values:

```sh
"$NDK_BIN/llvm-readelf" --notes android/libsynk_ffi.so    # "Build ID:" must equal the BuildId above
"$NDK_BIN/llvm-addr2line" -e android/libsynk_ffi.so -f -C -i 0xd22e4
```

```text
Java_aa_synk_nativebridge_SynkNative_exportBugReport
./crates/synk-ffi/src/jni_bridge.rs:379
```

For a whole crash dump saved to a file, `ndk-stack` (in the NDK's top folder; `ndk-stack.cmd` on
Windows) resolves every frame:

```sh
ndk-stack -sym android -dump crash.txt
```

On Windows in Git Bash, run `cmd //c "<sdk>/ndk/27.1.12297006/ndk-stack.cmd" -sym android -dump crash.txt`.

## Android: Kotlin frames

R8 shortens class and method names in the release app, so a Kotlin stack trace reads
`at g.b.a(Unknown Source:10)`. `mapping.txt` turns it back. Save the stack trace to a file, then:

```sh
retrace android/mapping.txt stacktrace.txt
```

On Windows in Git Bash, run `cmd //c "<sdk>/cmdline-tools/latest/bin/retrace.bat" android/mapping.txt stacktrace.txt`.

```text
	at aa.synk.ui.views.SettingsView.shareBugReport(SettingsView.java:181)
	at aa.synk.ui.views.SettingsView.build$lambda$14(SettingsView.java:150)
```

One short frame can become several, because R8 inlines; the file reads `.java` where the trace
had no file name, and is the `.kt` file of that class. The first lines of `mapping.txt` hold its
id (`# pg_map_id:`), which the APK records too (in `classes.dex`).

## Builds you made yourself

A local release build leaves the same files where it made them, and they fit only that build:

- Windows: `target/release/synk_windows.pdb` and `synk_helper.pdb`, beside their exes.
- Android: `target/aarch64-linux-android/release/libsynk_ffi.so` (the APK holds a stripped copy
  of it) and `crates/synk-android/app/build/outputs/mapping/release/mapping.txt`.
