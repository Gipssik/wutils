# CLAUDE.md — Wutils architecture & conventions

Guidance for working in this repo. Read this before changing the taskbar hook,
the shell extensions, or the registry layout.

## What this is

A tray-resident Windows 11 utilities app. Performance-first native stack:
**Rust + Slint** (Fluent style), no web runtime. Target: `x86_64-pc-windows-msvc`
only. Personal tool, not code-signed.

## Why this stack

Two of the features need code running **inside `explorer.exe`**:
context-menu entries are in-process COM DLLs, and the taskbar move is a hook
DLL (and the mic enhancer is an APO DLL inside `audiodg.exe`). That rules out .NET (unsupported for in-proc shell extensions) and Go
(runtime inside a host process). Rust gives native DLLs with memory safety, one
language for the app + DLLs + updater, and a good base for the planned file
browser. The `windows` crate covers Win32/COM/DisplayConfig/registry.

## Workspace layout

```
crates/
  core/      wutils-core   — shared Win32 helpers (no deps beyond `windows`)
  dsp/       wutils-dsp    — the mic enhancer's voice chain (pure Rust)
  shell/     wutils_shell.dll   — in-proc COM context-menu handlers
  taskbar/   wutils_taskbar.dll — hook DLL loaded into the shell
  apo/       wutils_apo.dll     — audio processing object loaded by audiodg.exe
  app/       wutils.exe    — Slint UI + tray + feature orchestration + updater
xtask/       `cargo xtask dist` release packaging
assets/      app icon
```

`default-members` excludes `xtask`, `core` and `dsp` from bare `cargo build`
noise; `cargo build` builds the exe + the three DLLs (`cargo test --workspace
--exclude xtask` runs every crate's tests). **The four output files must ship
in the same directory** — the app resolves the DLLs next to its own exe
(`features::exe_dir`); the APO installer copies `wutils_apo.dll` from there.

Build config of note (`.cargo/config.toml`): `+crt-static` so the DLLs load into
Explorer without needing a VC++ redistributable. Release profile uses fat LTO.

## Hard invariants

- **Never panic inside a DLL.** Both DLLs run in `explorer.exe`. Hook/COM entry
  points use `catch_unwind` or return error HRESULTs. No blocking work in
  `QueryContextMenu`.
- **CLSIDs are frozen.** `core::clsid` holds the COM class IDs written into the
  user's registry. Changing one orphans existing registrations. Add new GUIDs,
  don't edit old ones.
- **Per-user only.** All registry writes go to `HKCU` (`core::reg` only opens
  `HKEY_CURRENT_USER`). No elevation — with **one** explicit exception: the
  mic enhancer's APO, which the audio engine only loads from HKLM. That lives
  entirely in `app/src/apo_setup.rs`, runs in a separate elevated copy of the
  exe that the user starts from the Microphone page (UAC), and nowhere else.
  (The one other system object is the start-with-Windows logon task,
  registered for the current user's SID only — a standard user may do that.)
- **Idempotent apply.** `features::apply_*` run on startup *and* on every change;
  they must converge, not accumulate.

## Feature internals

### Taskbar (`crates/taskbar`, `app/src/{inject,symbols,features}.rs`)

**The move itself** is driven by hooking `TrayUI::_SetStuckMonitor` in
`Taskbar.dll` — the internal function that sticks the primary taskbar to a
monitor. That's the one that actually relocates the bar; the user32 hooks below
only make the flyouts / Start menu follow it. `_SetStuckMonitor` isn't exported,
so `app/src/symbols.rs` resolves its RVA from Microsoft's public symbols:

1. Read `Taskbar.dll`'s CodeView record (PDB name/GUID/age) from its PE.
2. Download the matching PDB from the MS symbol server (the box has no
   `symsrv.dll`, so DbgHelp can't fetch it; we download it with `ureq` and the
   `Microsoft-Symbol-Server/...` user-agent — note the server 302-redirects to
   Azure blob storage, so TLS must work: ureq uses **rustls**, see below).
3. Resolve `TrayUI::_SetStuckMonitor` with the system `dbghelp.dll` against that
   local PDB. The RVA is cached in `%LOCALAPPDATA%\Wutils\symbols\` per PDB id,
   so the ~7 MB download happens once per Taskbar.dll version (the PDB is
   written via a `.partial` rename and deleted once the RVA is cached).

`features::apply_taskbar` can block for seconds (that download, remote-thread
waits), so callers use `apply_taskbar_async`: one worker thread, queued
requests collapse to the newest settings.

The RVA goes to the DLL via shared memory; the DLL hooks `Taskbar.dll + rva`.
The `_SetStuckMonitor` detour forces the configured monitor when enabled, and —
crucially — the **real OS primary when disabled**: once moved, the taskbar keeps
asking for the secondary, so disable must actively pull it back, not pass the
taskbar's own (now secondary) choice through.

**Supporting user32 hooks** make other shell parts agree on "primary":
`MonitorFromPoint`/`MonitorFromRect` (called with `{0,0}`), `EnumDisplayDevicesW`
(`DISPLAY_DEVICE_PRIMARY_DEVICE`), and `MonitorFromWindow` in
`StartMenuExperienceHost`. They answer with the configured monitor **except**
for `shell32.dll` callers (desktop icons/wallpaper). All hooks use MinHook.

**Self-initializing injection.** The DLL installs its own hooks from a thread
spawned in `DllMain` (`install_once`), so injection (`inject.rs`) is just a
remote `LoadLibraryW` — no `CreateRemoteThread` onto an export. This matters:
calling an export by RVA computed from the on-disk DLL while a *stale/rebuilt*
copy is still mapped in Explorer would jump to a mismatched address and **crash
the shell** (that was the original "nothing happens" — Explorer crashed and
silently restarted). Config is published first through the `.shared` section
(`RWS`), visible to every process that maps the DLL; the app writes it by
loading the same DLL and calling `wutils_configure`.

**The section belongs to the DLL *file*.** The shell keeps whichever copy it
loaded first (another install folder, `target\debug`) until it restarts, and
injection skips a process that already has *any* `wutils_taskbar.dll` (two
copies would stack hooks). So `features::configure_taskbar` writes to our copy
**and** every copy found in the shell (`inject::loaded_copies`) — otherwise an
app run from a different folder silently configures a section nobody reads.

**Re-applying.** The taskbar only re-sticks in response to a display-change
nudge delivered *from inside its own process*. So: the DLL's install thread
sends it once after hooking, and a **watcher thread** in the DLL re-sends it
whenever the app bumps `generation` in shared memory (enable/disable/monitor
change). A cross-process nudge from the app alone does **not** work.

**Monitor hot-plug.** The tray window also handles `WM_DISPLAYCHANGE`
(debounced 2 s — a monitor waking up fires a burst) and re-applies the
taskbar + refreshes the UI's monitor list (`on_display_change`). Without it,
booting with one display and switching the second on later left the move
disabled (apply found no target, so nothing was injected) until a restart.

**Surviving Explorer restarts.** When Explorer restarts (including when the
*classic-menu* feature restarts it) the DLL and tray icon are gone. The tray's
hidden top-level window (not message-only — those don't get broadcasts) listens
for the `TaskbarCreated` broadcast and re-adds the icon + re-injects
(`tray.rs` → `on_shell_restart`, run directly on the tray thread, not via the
Slint loop, so it works when started minimized).

Targets: `explorer.exe`, `ShellHost.exe` (24H2), `StartMenuExperienceHost.exe`.

**Fragile:** depends on undocumented shell internals and a private symbol.
Technique credit: m417z's "Primary taskbar on secondary monitor" Windhawk mod. A
Windows update changes the `_SetStuckMonitor` RVA (re-resolved per version, so
fine) and could change which APIs the shell uses. The lock-screen-on-wrong-
monitor case isn't handled (`.shared` `locked` is always 0).

**Dev note:** a loaded DLL can't be overwritten, so rebuilding the taskbar DLL
requires freeing it first — restart `explorer.exe` and kill any `ShellHost.exe` /
`StartMenuExperienceHost.exe` still holding `wutils_taskbar.dll`.

### Context menu & HDR (`crates/shell`, `app/src/shellreg.rs`)
Each menu item is its own COM class (`IShellExtInit` + `IContextMenu`) so the app
can enable/disable them independently just by (un)registering under
`HKCU\Software\Classes`. The DLL reads no config. These are *classic* handlers —
they appear in the Windows 10 menu / "Show more options", not the new menu.

- **HDR** (`hdr.rs`): on `DesktopBackground`. Reads the clicked display from the
  cursor position, toggles via DisplayConfig. HDR read/write lives in
  `core::display`, which prefers the 24H2 `GET_ADVANCED_COLOR_INFO_2` /
  `SET_HDR_STATE` device-info calls (declared manually — not yet in the
  `windows` crate) and falls back to the older advanced-color calls.
- **Copy as path** (`copy_path.rs`) and **Compress to ZIP** (`zip.rs`): on
  `AllFilesystemObjects`. ZIP reuses Windows' own ZIP folder drop handler
  (`BHID_SFUIObject` → `IDropTarget`) so you get the native progress UI.

Classic-menu switch: `HKCU\...\CLSID\{86ca1aa0-...}\InprocServer32` with an empty
default shadows the Win11 menu handler. Requires an Explorer restart (the UI
prompts via a banner).

### Keep active (`app/src/keepactive.rs`)
Stops Slack/Teams from going "away": when the session has been idle
(`GetLastInputInfo`) for the chosen interval, `SendInput` taps **F14** (bound to
nothing). Pressing only when idle keeps it from combining with a held modifier
mid-typing. One worker thread, started on first enable, sleeps until the idle
time could reach the interval and parks while disabled. Resetting the idle timer
also keeps the screen from locking/sleeping — intended, and said in the UI.

While the feature is enabled, the tray menu shows a checked "Keep me active"
item that pauses/resumes it (`keepactive::set_paused`, read straight from the
tray thread — atomics only). The pause is runtime-only: it doesn't touch the
saved setting and ends on app restart or when the feature is re-enabled.

### Device shortcuts (`app/src/{hotkeys,audiodev,osd}.rs`)
A partial SoundSwitch: each shortcut (`settings.sound.shortcuts`) has a key
combination plus an output and/or input device ("Don't change" = unset). A
switch makes the device the default for **all three roles** (console,
multimedia, communications) through `IPolicyConfig` — undocumented, the same
interface the Sound control panel and SoundSwitch use. `audiodev::set_default`
calls `SetDefaultEndpoint` through its raw vtable slot (13), so the interface's
per-Windows-version declaration differences don't matter.

One thread (`hotkeys::run`, a message-only window) owns `RegisterHotKey`, the
switching (COM STA), and the notification. `hotkeys::apply` re-registers with a
`SendMessageTimeout` so the UI can then show "Used by another app" for a
combination `RegisterHotKey` refused. **Recording** a shortcut uses a
temporary `WH_KEYBOARD_LL` hook rather than reading Slint key events: it gets
real VK codes on any layout (Cyrillic included) and swallows the keys — key-ups
too, until everything is released — so `Win + …` doesn't open Start and an
existing shortcut doesn't fire. The hook lives in a **child process**
(`wutils.exe --record-shortcut`, handled first thing in `main`, prints
`<mods> <vk>` to a pipe): while a window of the app's own process is on screen,
Windows never calls a low-level hook installed in that process — the recording
field just sat waiting. Shortcuts need Ctrl/Alt/Win unless the key is an F-key
(Shift alone would eat capital letters).

The notification (`osd.rs`) is a layered, click-through, no-activate topmost
window in the primary display's top-left corner. GDI draws the text as coverage
masks (glyphs → red channel, text → blue, grayscale AA on black) and we compose
the premultiplied pixels ourselves, so the panel is translucent but the text is
opaque. It fades out after ~2 s.

### Mic enhancer (`crates/{dsp,apo}`, `app/src/{apo_setup,mic}.rs`)
A radio-style voice chain applied to the real mic, in this fixed order:
high-pass (4th-order Butterworth) → downward expander (with hold) → split-band
de-esser (Linkwitz–Riley crossover, so the bands sum back flat) → 4-band EQ
(warmth/mud/presence bells + air shelf) → soft-knee compressor + makeup →
look-ahead limiter. All in `wutils-dsp`, plain arithmetic on preallocated
state, unit-tested, sample rate per `Chain`; parameters are
`settings.mic.chain` and three presets.

**It runs inside Windows' audio engine** as an audio processing object:
`wutils_apo.dll` (`crates/apo`) is a COM class (`clsid::VOICE_APO`) that
`audiodg.exe` loads as the chosen mic's **stream effect (SFX)**, so every app
recording from that mic gets the processed voice — no virtual device. It
processes float PCM at any rate/channel count (one `Chain` per channel), in
place or not, and passes `BUFFER_SILENT` through. Same rules as the shell DLLs
plus real-time ones: every entry point is `catch_unwind`-guarded; `APOProcess`
never allocates, does I/O or waits (`try_lock` on its state, which only config
calls contend). Two things learned the hard way, both covered by
`cargo test -p wutils-apo` (which drives it through COM):
- **`audiodg` creates APOs aggregated** (non-null outer `IUnknown`).
  `#[implement]` can't be aggregated — a factory answering
  `CLASS_E_NOAGGREGATION` gets the DLL loaded and never used — so the APO
  object (`apo/src/object.rs`) is hand-built: one vtable pointer per
  interface, a non-delegating inner `IUnknown`, the rest delegating to outer.
- **Never refuse a format the engine could convert around us.** For a format
  that isn't float, or another channel count/rate than the opposite side
  (e.g. a mono client of a stereo mic), answer `S_FALSE` + the float format we
  can do (`media::float_like`). Refusing makes the engine build that client's
  path *without* the effect.

Parameters reach it through `%ProgramData%\Wutils\apo.cfg` (`wutils_core::apo`
paths; `wutils_dsp::wire`: magic, version, 25 fixed `u32` words — on/off +
every parameter). `features::apply_mic` writes it (tmp + rename, only when the
bytes change — sliders call it live while dragging); a watcher thread in the
APO polls it every 40 ms and publishes the words through a **seqlock of
atomics**, which `APOProcess` reads without locking. `DllCanUnloadNow` says no
once that thread runs. "Enhance" off = pass-through; the APO stays installed.
`apo.debug` in that folder turns on `apo.log` (from the audio engine):
instance creation, format negotiation, lock/unlock, and once a second how many
buffers were processed with their peak in/out levels (real-time atomics, only
counted while the marker exists).

**The admin exception.** The audio engine only loads effects registered under
HKLM and attached to an endpoint's `FxProperties` — the one thing in Wutils
that needs elevation, done by a separate elevated copy of the exe
(`apo_setup::run_elevated` → UAC → `wutils.exe --apo-install <device id>
<user SID>` / `--apo-uninstall`, handled first thing in `main`). Install:
stops `Audiosrv` (+ its running dependents, restarted after) so `audiodg` lets
go of old copies; copies the DLL to `Program Files\Wutils\wutils_apo.<hash>.dll`
(content-hashed, so a still-mapped old copy never shadows the new one);
registers the CLSID + `AudioEngine\AudioProcessingObjects`; sets the mic's
`PKEY_FX_StreamEffectClsid` (or prepends to `PKEY_CompositeFX_StreamEffectClsid`
if the endpoint uses that), `PKEY_FX_Association` and the SFX
default-processing mode; grants the user + LocalService modify on
`%ProgramData%\Wutils`. The values it replaces are backed up once under
`HKLM\SOFTWARE\Wutils\ApoBackup\{endpoint}` and restored when it moves to
another mic or is removed. Administrators may set values on an endpoint's
`FxProperties` but not create the key, so a mic without one can't take it. The
result comes back through `%ProgramData%\Wutils\setup-result.txt` + exit code.
`apo_setup::status` (no elevation) reads which endpoint lists our CLSID and
whether the registered DLL's hash matches the one next to the app — after an
app update the page offers "Update".

The source is **fixed** to the mic picked on the Microphone page: device
shortcuts only change the system defaults and never touch it.

**Meter / listen** (`mic.rs`): records the mic like any app — normally (after
effects: "Out", and what "Listen to myself" plays on the default speakers)
and, where `PKEY_AudioDevice_RawProcessingSupported`, in RAW mode (bypasses
SFX: "In"). An open capture stream lights Windows' mic-in-use indicator, so
the 50 ms meter timer runs it only while the Microphone page is on screen or
listening is on (`mic::apply(None)` otherwise).

Caveats: a driver/Windows update may rewrite `FxProperties` (the page then
offers Install again); "Audio enhancements: Off" for the mic
(`PKEY_AudioEndpoint_Disable_SysFx`) makes the engine skip all effects (the
page warns); apps recording in RAW mode bypass it.

### Updater (`app/src/update.rs`)
Off unless enabled. Reads `releases/latest`, compares semver to
`CARGO_PKG_VERSION`, downloads `wutils-x64.zip`, verifies its SHA-256 against the
`.sha256` asset, then spawns a detached PowerShell script that waits for the app
to exit, `Expand-Archive`s over the install dir and relaunches. Download and
Explorer restart run off the UI thread.

Explorer usually still has the DLLs mapped, and a mapped file can't be
overwritten — only renamed. The script renames them to `<dll>.<guid>.old`
first (restoring them if extraction fails); `update::remove_stale_dlls` deletes
those on startup / shell restart. If the old `wutils_taskbar.dll` is still
mapped, Explorer runs the old hook *and reads the old file's `.shared`
section*, so the app shows a "Restart Explorer to finish updating" banner.

### App shell (`app/src/main.rs`, `tray.rs`, `model.rs`)
Slint runs the event loop (`run_event_loop_until_quit`, so closing the window to
tray doesn't exit). Single instance per session: `tray::claim_single_instance`
holds the `Local\Wutils.SingleInstance` mutex; a second launch posts
`WM_SHOW_EXISTING` to the running instance's tray window and exits. The tray is a Win32 `Shell_NotifyIcon` on its own thread
with a hidden top-level window (icon = resource `IDI_APPICON` = 1 from
`wutils.rc`, loaded at `SM_CXSMICON`); it talks to the UI only via
`slint::invoke_from_event_loop`. Worker threads (update check) never hold the
`Rc<State>` — cross-thread state is `Arc<Mutex>`/`Arc<Atomic>` in `Signals`.

### Start with Windows (`app/src/startup.rs`)
A per-user **logon scheduled task** (`Wutils (<username>)`, trigger + principal
= the user's SID, no delay, `Priority` 4, no time limit), *not* the `Run` key:
Explorer runs `Run` entries serially, waiting on each, so a `Run` launch came
minutes after sign-in. If task registration fails, it falls back to the `Run`
key; apply always leaves exactly one of the two (and removes both when off).
Registration is COM on its own MTA worker thread.

The task passes `--autostart` (older builds registered `--minimized`; both are
honored): start in the tray, and if Wutils is already running exit *quietly*
instead of showing the window. It also runs at above-normal priority until a
taskbar apply finds the shell up (`startup::boost` / `end_boost`).

Starting at sign-in usually means starting **before the shell**. So: the tray
retries `NIM_ADD` every second and, when it finally succeeds, runs the same
`on_shell_restart` path as `TaskbarCreated` (in case that broadcast went out
before our window existed); `on_shell_restart` applies twice, 5 s apart, to
catch ShellHost / StartMenuExperienceHost starting after the taskbar. And the
DLL may be injected into Explorer before it loads `Taskbar.dll`: its watcher
thread (explorer.exe only) keeps retrying the `_SetStuckMonitor` hook until
`Taskbar.dll` and the RVA are both present, then nudges once.

## Extending the UI

The UI is **data-driven** — add features without touching `app.slint`:
1. Add fields to `settings.rs` (with a sensible `Default`).
2. Add rows in `model::pages` (`toggle` / choice / button / `header`). Give each
   a stable `id` like `area.name`.
3. Handle the `id` in `main::apply_toggle` / the choice/action callbacks, calling
   a `features::*` function.
4. Implement the effect in `features.rs` (idempotent).

Search and per-page rendering work automatically from the model. New *kinds* of
control (beyond toggle/choice/button/info/header/hotkey/slider/meter) are the
only reason to edit `app.slint` / the `ItemKind` enum. Sliders report `moved`
(live) and `released` (save); their `unit` picks the format, and `"Hz"` is
log-scaled.

Colors: the brand accent is orange (`Theme.brand` #F7630C, the icon's color;
`Theme.accent*` for controls). std-widgets' `Switch` / `Slider` / primary
`Button` follow the *system* accent and Slint can't override it, so toggles,
sliders and the banner button are our own `ToggleSwitch` / `AccentSlider` /
`AccentButton`. Use those, not std ones,
for anything accent-colored.

## Commands

```
cargo build            # exe + both DLLs (debug)
cargo clippy --all-targets
cargo xtask dist       # release build + dist\wutils-x64.zip (+ .sha256)
```

Release: push a `vX.Y.Z` tag → `.github/workflows/release.yml` packages and
publishes the assets the updater expects.

## Gotchas

- The two DLL crates set crate-level `allow` for FFI clippy lints
  (`not_unsafe_ptr_arg_deref` etc.) — their exported signatures are fixed by the
  OS/COM ABI and can't be `unsafe fn`.
- `wutils_shell.dll` exports `DllGetClassObject`/`DllCanUnloadNow` as PRIVATE via
  `exports.def` (keeps them out of the import library).
- Editing a loaded DLL requires restarting Explorer (taskbar) or re-registering
  (shell ext) — a stale DLL stays mapped otherwise.
- `ureq` must use the **rustls** feature, not native-tls: ureq 3 selects the
  rustls provider by default and *panics at runtime* on an HTTPS call if rustls
  isn't enabled. That panic (on the startup thread, during the symbol download)
  was a silent app exit. rustls also bundles its own roots — no OS TLS dep.
- Diagnostics: set the `WUTILS_LOG` env var before launching to trace taskbar
  injection to `%LOCALAPPDATA%\Wutils\wutils.log`. The app manages a `.debug`
  marker file so the injected DLL logs too (it can't see the app's environment).
  Off by default.
