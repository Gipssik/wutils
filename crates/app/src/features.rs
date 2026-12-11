//! Turns `Settings` into real system state: injecting the taskbar hook,
//! (un)registering context-menu extensions, the classic-menu switch, and the
//! run-at-login entry. Each function is idempotent so it can run on startup and
//! on every settings change.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::mpsc::{self, Sender};

use windows::Win32::Foundation::{FreeLibrary, RECT};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HSTRING, Result, s};
use wutils_core::clsid;
use wutils_core::display::{self, Monitor};

use crate::settings::Settings;
use crate::audiodev::{self, Device, Flow};
use crate::{hotkeys, inject, keepactive, shellreg, startup, symbols};

/// Directory the running executable lives in; DLLs sit next to it.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| PathBuf::from("."))
}

pub fn shell_dll() -> PathBuf {
    exe_dir().join("wutils_shell.dll")
}

pub fn taskbar_dll() -> PathBuf {
    exe_dir().join("wutils_taskbar.dll")
}

/// Writes the taskbar config into the DLL's shared section (visible to every
/// process that has that DLL file mapped, including Explorer).
///
/// The section belongs to the *file*, so this writes to our copy and to every
/// other copy the shell already has loaded (another folder, a dev build):
/// injection skips processes that have one, and they'd otherwise never see it.
fn configure_taskbar(enabled: bool, rva: u32, rect: RECT) {
    let ours = taskbar_dll();
    // Our copy stays loaded in the app: if no shell process maps it yet, this
    // process keeps its section (and the config) alive until injection.
    configure_copy(&ours, enabled, rva, rect, true);
    for copy in inject::loaded_copies() {
        if !copy.as_os_str().eq_ignore_ascii_case(ours.as_os_str()) {
            configure_copy(&copy, enabled, rva, rect, false);
        }
    }
}

fn configure_copy(dll: &Path, enabled: bool, rva: u32, rect: RECT, keep_loaded: bool) {
    type ConfigureFn = unsafe extern "system" fn(u32, u32, u32, *const RECT);
    unsafe {
        let Ok(module) = LoadLibraryW(&HSTRING::from(dll.as_os_str())) else {
            wutils_core::log::line(&format!("configure: LoadLibraryW({}) FAILED", dll.display()));
            return;
        };
        if let Some(proc) = GetProcAddress(module, s!("wutils_configure")) {
            let configure: ConfigureFn = std::mem::transmute(proc as *const c_void);
            configure(enabled as u32, 0, rva, &rect);
            wutils_core::log::line(&format!(
                "configure {}: enabled={enabled} rva={rva:#x} rect=({},{},{},{})",
                dll.display(),
                rect.left,
                rect.top,
                rect.right,
                rect.bottom
            ));
        } else {
            wutils_core::log::line(&format!("configure: no wutils_configure in {}", dll.display()));
        }
        // A foreign copy is mapped by the shell, which keeps its section alive;
        // don't pin the file (e.g. a dev build that needs rebuilding).
        if !keep_loaded {
            let _ = FreeLibrary(module);
        }
    }
}

/// Finds the configured monitor, preferring the stable device path and falling
/// back to the first non-primary display.
fn target_monitor(settings: &Settings, monitors: &[Monitor]) -> Option<Monitor> {
    if !settings.taskbar.monitor_device_path.is_empty()
        && let Some(m) = monitors.iter().find(|m| m.device_path == settings.taskbar.monitor_device_path) {
            return Some(m.clone());
        }
    monitors.iter().find(|m| !m.primary).or_else(|| monitors.first()).cloned()
}

/// Injects/updates or ejects the taskbar hook to match the setting.
pub fn apply_taskbar(settings: &Settings) -> Result<()> {
    let monitors = display::monitors();
    let target = target_monitor(settings, &monitors);
    let enabled = settings.taskbar.move_to_secondary && target.is_some();
    wutils_core::log::line(&format!(
        "apply_taskbar: move={} monitors={} target={:?} -> enabled={enabled}",
        settings.taskbar.move_to_secondary,
        monitors.len(),
        target.as_ref().map(|m| m.label()),
    ));

    if enabled {
        // Resolve the internal function that relocates the bar (cached after the
        // first run). Without it the bar won't move, so skip enabling.
        let rva = symbols::set_stuck_monitor_rva().unwrap_or(0);
        let rect = target.unwrap().rect;
        configure_taskbar(true, rva, rect);
        inject::inject_all(&taskbar_dll())?;
        // Nudge in case the DLL was already loaded (its install thread only runs
        // on first load); harmless otherwise.
        wutils_core::explorer::notify_display_changed();
    } else {
        // Leave the DLL loaded but dormant: with enabled=0 its hooks pass through,
        // so the bar returns to the real primary on the next display-change.
        configure_taskbar(false, 0, RECT::default());
        wutils_core::explorer::notify_display_changed();
    }
    Ok(())
}

/// Runs `apply_taskbar` on a single worker thread. The first enable downloads
/// symbols and injection waits on remote threads, so neither should block the
/// UI. Queued requests collapse to the newest settings, so the user's last
/// change always wins.
pub fn apply_taskbar_async(settings: Settings) {
    static WORKER: OnceLock<Sender<Settings>> = OnceLock::new();
    let tx = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Settings>();
        std::thread::spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                let _ = apply_taskbar(&latest);
                // At sign-in this first runs before the shell exists; the boost
                // lasts until a pass that found the taskbar up (the tray
                // re-applies when it appears).
                if wutils_core::explorer::taskbar_window().is_some() {
                    startup::end_boost();
                }
            }
        });
        tx
    });
    let _ = tx.send(settings);
}

/// Registers/unregisters the three context-menu extensions. The HDR item and
/// the extra classic-menu items are independent toggles.
pub fn apply_context_extensions(settings: &Settings) -> Result<()> {
    let dll = shell_dll();
    shellreg::set_handler(&clsid::HDR_MENU, settings.hdr.menu_entry, &dll)?;
    shellreg::set_handler(&clsid::COPY_PATH_MENU, settings.context_menu.copy_as_path, &dll)?;
    shellreg::set_handler(&clsid::ZIP_MENU, settings.context_menu.compress_zip, &dll)?;
    Ok(())
}

/// Applies the classic-menu switch. Returns whether Explorer must restart for
/// the change to show (it only matters when the value actually changed).
pub fn apply_classic_menu(settings: &Settings) -> Result<bool> {
    let changed = shellreg::is_classic_menu() != settings.context_menu.classic;
    shellreg::set_classic_menu(settings.context_menu.classic)?;
    Ok(changed)
}

/// Start with Windows (a logon task; see `startup`). Runs off-thread.
pub fn set_startup(enabled: bool) {
    startup::apply_async(enabled);
}

/// Keep-active F14 presser (see `keepactive`).
pub fn apply_keep_active(settings: &Settings) {
    keepactive::apply(settings.presence.keep_active, settings.presence.interval_secs);
}

/// Device shortcuts (see `hotkeys`).
pub fn apply_sound(settings: &Settings) {
    hotkeys::apply(&settings.sound.shortcuts, settings.sound.notify);
}

/// The microphone the enhancer is for: the saved one (kept while unplugged),
/// else the default mic.
pub fn mic_source(settings: &Settings, inputs: &[Device]) -> Option<Device> {
    let m = &settings.mic;
    if m.source.is_set() {
        return Some(inputs.iter().find(|d| d.id == m.source.id).cloned().unwrap_or_else(|| Device {
            id: m.source.id.clone(),
            name: m.source.name.clone(),
            adapter: String::new(),
        }));
    }
    default_real_mic(inputs)
}

/// The default mic unless it's a virtual cable, else the first real one.
pub fn default_real_mic(inputs: &[Device]) -> Option<Device> {
    audiodev::default_device(Flow::Input)
        .filter(|d| !d.is_virtual_cable())
        .or_else(|| inputs.iter().find(|d| !d.is_virtual_cable()).cloned())
}

/// Publishes the enhancer's on/off switch and chain to the APO
/// (`%ProgramData%\Wutils\apo.cfg`, polled by the audio engine). Called live
/// while a slider moves; only writes when the bytes change. Idempotent.
pub fn apply_mic(settings: &Settings) {
    static LAST: Mutex<Option<Vec<u8>>> = Mutex::new(None);
    let bytes = wutils_dsp::wire::encode(settings.mic.enhance, &settings.mic.chain);
    let mut last = LAST.lock().unwrap();
    if last.as_ref() == Some(&bytes) {
        return;
    }
    let path = wutils_core::apo::config_path();
    if last.is_none() && std::fs::read(&path).is_ok_and(|old| old == bytes) {
        *last = Some(bytes);
        return;
    }
    // Write-then-rename, so the APO never reads half a file.
    let _ = std::fs::create_dir_all(wutils_core::apo::data_dir());
    let tmp = path.with_extension("cfg.tmp");
    let written = std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &path)).is_ok()
        || std::fs::write(&path, &bytes).is_ok();
    if written {
        *last = Some(bytes);
    }
}

/// Applies everything that can be set without restarting Explorer, on startup.
/// (The classic-menu switch is applied separately so the UI can prompt.)
pub fn apply_all_quiet(settings: &Settings) {
    let _ = apply_context_extensions(settings);
    apply_keep_active(settings);
    apply_sound(settings);
    apply_mic(settings);
    apply_taskbar_async(settings.clone());
    set_startup(settings.general.start_with_windows);
}
