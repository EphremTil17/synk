# Synk's admin helper

Windows does not let ordinary programs control administrator windows or UAC prompts. Synk runs
with your own rights, so the phone's pointer and keys stop there. The helper is a small, separate
program that carries them on. It is installed only when you turn on **Control administrator windows
and UAC prompts** in Synk's Settings, and this folder is all of its code.

## What it does

```
phone --> Synk (your rights) --input events--> injector (system rights, your session) --> Windows
               \--starts--> service "Synk Helper" (system rights) --starts--/
```

- The **service** starts when a phone connects to Synk and stops itself 10 seconds after the last
  connection ends. It checks who connected and starts one injector for that user. It never reads
  what a client sends.
- The **injector** takes mouse moves, wheel steps, button and key presses, and typed characters. It
  hands them to Windows and answers how many Windows accepted. It knows nothing else: no file names,
  no commands, no settings.
- With the helper missing, stopped or refusing, Synk works as it does without it.

## What it refuses

- **The lock screen and the sign-in screen, always.** No setting changes that. On the secure desktop
  it acts only while Windows' own UAC program (`System32\consent.exe`) is in front and the PC is
  unlocked.
- Anyone but the users it was turned on for, each in their own Windows session only.
- Other computers, other users, and sandboxed programs such as browser tabs.
- Anything that is not exactly one of the few input events in [`src/wire.rs`](src/wire.rs). One wrong
  byte ends the connection.

When a connection ends, for whatever reason, it lets go of every button and key it still holds.

## What you should know before turning it on

- **Any program that runs under your Windows account can use it too**, for example to approve a UAC
  prompt. Synk cannot be told apart from a program with the same rights. Leave the helper off if you
  do not need it, or if you rely on UAC to stop programs you do not trust.
- The code that reads the events runs with system rights, so a mistake in it would be serious. That
  is why it is small, depends on nothing but the Windows bindings, and reads nothing an ordinary
  user can write.
- It is not signed. The administrator prompt says "Unknown publisher".
- Standard-user accounts and Windows' Administrator Protection are not supported or tested yet.

## What it installs

| What | Where |
|---|---|
| The program | `%ProgramFiles%\Synk Helper\synk-helper.exe`, writable by administrators only |
| The service | `SynkHelper`, started on demand; its users may start it and nothing else |
| The record that it is on | `HKLM\SOFTWARE\Synk Helper` |
| An entry in Settings > Apps | "Synk Helper", to remove it without Synk |
| An Event Log source | "Synk Helper" in the Application log |

Turning the switch off, or removing "Synk Helper" in Settings > Apps, removes all of it for every
user of the PC. If the program is still running at that moment, Windows deletes its file at the next
restart.

The Event Log says when input was passed on to a UAC prompt, when a program was refused, and when
something failed. It never holds what you typed.

## For developers

- `src/lib.rs` has the names and the parts that `synk-windows` shares. `src/injector.rs`,
  `src/service.rs` and `src/setup.rs` hold the decisions, each behind a small trait. The Windows
  calls are in the `windows.rs` next to each. The tests use fakes, pipes of their own and scratch
  folders: they install nothing and send no input.
- `scripts/test-helper-install.ps1` installs, uses and removes the real helper and checks everything
  it leaves on the PC. CI runs it; run it yourself only on a PC you can throw away, such as Windows
  Sandbox.
- **Raise `REVISION`** (`src/lib.rs`) in every release that changes what the helper does. Synk then
  offers "Update helper" to people who have an older one. Without it they keep the old helper.
- An older Synk only adds its user to a newer helper: the program, the service's settings and the
  entries stay those of the newer one.
- **Raise `PROTOCOL`** only when an older Synk or helper could not talk to the new one. Until both
  are updated the helper is not used.
- The exe takes `--install <SID>`, `--uninstall`, `--service` and `--inject <handle> <handle>`, and
  exits with 87 for anything else. Do not run them by hand on a PC you care about.
- `build.rs` links the VC runtime into the exe and lets it load DLLs from System32 only.
  `scripts/check-helper-exe.ps1` checks the result, in CI and for each release.
- Adding a dependency fails CI.
