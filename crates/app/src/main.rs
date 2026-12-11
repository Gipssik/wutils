//! Wutils — a fast Windows 11 utilities app. Tray-resident Slint settings UI
//! that drives the taskbar hook, the context-menu extensions, HDR and updates.

// GUI app: no console window.
#![windows_subsystem = "windows"]

slint::include_modules!();

mod apo_setup;
mod audiodev;
mod features;
mod hotkeys;
mod inject;
mod keepactive;
mod mic;
mod model;
mod osd;
mod settings;
mod shellreg;
mod startup;
mod symbols;
mod tray;
mod update;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, SharedString};
use wutils_dsp as dsp;
use wutils_core::display::{self, Monitor};

use settings::Settings;

/// UI-thread state. Only touched from Slint callbacks.
struct State {
    settings: Settings,
    monitors: Vec<Monitor>,
    audio: model::AudioDevices,
    view: model::View,
    pages: Vec<model::Page>,
    page: usize,
    query: String,
    /// A slider is being dragged: don't re-render (it would end the drag).
    dragging: bool,
}

impl State {
    fn rebuild_pages(&mut self) {
        self.monitors = display::monitors();
        self.audio = model::AudioDevices::load();
        self.pages = model::pages(&self.settings, &self.monitors, &self.audio, &self.view);
    }

    /// Persists the settings and refreshes the pages after a change.
    fn commit(&mut self) -> Settings {
        let _ = self.settings.save();
        self.rebuild_pages();
        self.settings.clone()
    }
}

/// Signals shared with worker threads (which can't hold the `Rc<State>`).
#[derive(Clone)]
struct Signals {
    update: Arc<Mutex<Option<update::Available>>>,
    /// Why Explorer needs a restart (shown in the banner), if it does.
    restart: Arc<Mutex<Option<&'static str>>>,
}

thread_local! {
    /// The UI state, for tray events that hop onto the UI thread (the tray
    /// thread can't hold the `Rc`). Set once in `main`.
    static UI_STATE: RefCell<Option<Rc<RefCell<State>>>> = const { RefCell::new(None) };
}

const RESTART_FOR_MENU: &str = "Restart Explorer to apply the context menu change.";
const RESTART_FOR_UPDATE: &str = "Restart Explorer to finish updating Wutils.";

fn main() -> Result<(), slint::PlatformError> {
    // The elevated copy that installs/removes the mic enhancer's APO.
    if let Some(code) = apo_setup::run_from_args() {
        std::process::exit(code);
    }
    // The short-lived copy that records a device shortcut (`hotkeys::record`).
    if std::env::args().nth(1).as_deref() == Some(hotkeys::RECORD_ARG) {
        std::process::exit(hotkeys::run_recorder());
    }
    // Launched at sign-in (`--minimized` is what older versions registered).
    let autostart = std::env::args().any(|a| a == startup::AUTOSTART_ARG || a == "--minimized");
    // A sign-in launch that finds Wutils already running just exits; a user
    // launch brings up the running instance's window.
    if !tray::claim_single_instance(!autostart) {
        return Ok(());
    }
    if autostart {
        // Get the shell work done ahead of the other sign-in apps; dropped back
        // to normal once the taskbar is handled (`startup::end_boost`).
        startup::boost();
    }

    // Diagnostic logging: `set WUTILS_LOG=1` before launching to trace the
    // taskbar injection into %LOCALAPPDATA%\Wutils\wutils.log.
    wutils_core::log::set_enabled(std::env::var_os("WUTILS_LOG").is_some());
    wutils_core::log::line("app start");

    // Drop DLLs a previous update moved aside. One the shell still has mapped
    // means Explorer runs the old taskbar hook until it restarts.
    let stale_hook = update::remove_stale_dlls();

    let settings = Settings::load();
    // Reapply everything the settings imply (idempotent) so a fresh login or a
    // manual registry edit converges to what's configured.
    features::apply_all_quiet(&settings);

    let ui = AppWindow::new()?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());

    let mut initial = State {
        settings,
        monitors: Vec::new(),
        audio: model::AudioDevices::default(),
        view: model::View::default(),
        pages: Vec::new(),
        page: 0,
        query: String::new(),
        dragging: false,
    };
    initial.rebuild_pages();
    let start_minimized = autostart || initial.settings.general.start_minimized;
    let state = Rc::new(RefCell::new(initial));
    UI_STATE.with(|s| *s.borrow_mut() = Some(state.clone()));

    let signals = Signals {
        update: Arc::new(Mutex::new(None)),
        restart: Arc::new(Mutex::new(stale_hook.then_some(RESTART_FOR_UPDATE))),
    };

    ui.set_pages(model::nav(&state.borrow().pages));
    render(&ui, &state);
    refresh_banner(&ui, &signals);

    wire_callbacks(&ui, &state, &signals);
    let _meter = start_meter_timer(&ui, &state);

    // Closing the window hides to tray instead of quitting.
    {
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    let tray_hwnd = start_tray(&ui);

    if state.borrow().settings.updates.auto_check {
        spawn_update_check(&ui, &signals);
    }

    if !start_minimized {
        ui.show()?;
    }

    // Keeps running while only the tray icon remains.
    slint::run_event_loop_until_quit()?;

    tray::close(tray_hwnd);
    Ok(())
}

/// Renders the current page (or search results) into the window.
fn render(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let s = state.borrow();
    let searching = !s.query.trim().is_empty();
    ui.set_searching(searching);
    if searching {
        ui.set_heading(format!("Results for \u{201C}{}\u{201D}", s.query.trim()).into());
        ui.set_items(model::search_items(&s.pages, &s.query));
    } else {
        ui.set_current_page(s.page as i32);
        ui.set_heading(s.pages.get(s.page).map(|p| p.title).unwrap_or("Wutils").into());
        ui.set_items(model::page_items(&s.pages, s.page));
    }
}

fn refresh_banner(ui: &AppWindow, signals: &Signals) {
    if let Some(reason) = *signals.restart.lock().unwrap() {
        ui.set_banner(Banner {
            visible: true,
            text: reason.into(),
            action: "Restart Explorer".into(),
            error: false,
        });
        return;
    }
    if let Some(update) = signals.update.lock().unwrap().as_ref() {
        ui.set_banner(Banner {
            visible: true,
            text: format!("Version {} is available.", update.version).into(),
            action: "Update now".into(),
            error: false,
        });
        return;
    }
    ui.set_banner(Banner { visible: false, ..Default::default() });
}

fn wire_callbacks(ui: &AppWindow, state: &Rc<RefCell<State>>, signals: &Signals) {
    // Sidebar navigation.
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_page_selected(move |index| {
            state.borrow_mut().page = index.max(0) as usize;
            state.borrow_mut().query.clear();
            // Devices may have come and gone since the last render.
            state.borrow_mut().rebuild_pages();
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Search box.
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_search_changed(move |text| {
            state.borrow_mut().query = text.to_string();
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Toggle switches.
    {
        let state = state.clone();
        let signals = signals.clone();
        let weak = ui.as_weak();
        ui.on_toggled(move |id, value| {
            apply_toggle(&id, value, &state, &signals);
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
                refresh_banner(&ui, &signals);
            }
        });
    }

    // Dropdowns.
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_choice_selected(move |id, index| {
            if id == "taskbar.monitor" {
                let mut s = state.borrow_mut();
                if let Some(m) = s.monitors.get(index.max(0) as usize) {
                    s.settings.taskbar.monitor_device_path = m.device_path.clone();
                }
                let _ = s.settings.save();
                // Rebuild so the re-render shows the new selection, not the old one.
                s.rebuild_pages();
                features::apply_taskbar_async(s.settings.clone());
            }
            if id.starts_with("sound.") || id.starts_with("mic.") {
                apply_audio_choice(&id, index, &state);
            }
            if id == "presence.interval" {
                let mut s = state.borrow_mut();
                if let Some(&(secs, _)) = keepactive::INTERVALS.get(index.max(0) as usize) {
                    s.settings.presence.interval_secs = secs;
                }
                let _ = s.settings.save();
                s.rebuild_pages();
                features::apply_keep_active(&s.settings);
            }
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Buttons.
    {
        let signals = signals.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_action(move |id| {
            if id == "updates.check"
                && let Some(ui) = weak.upgrade() {
                    spawn_update_check(&ui, &signals);
                }
            if id == "mic.install" || id == "mic.uninstall" {
                run_apo_setup(id == "mic.install", &state, &weak);
            }
            if id == "mic.soundsettings" {
                open_url("ms-settings:sound");
            }
            if id == "sound.add" {
                let snapshot = {
                    let mut s = state.borrow_mut();
                    s.settings.sound.shortcuts.push(settings::DeviceShortcut::default());
                    s.commit()
                };
                features::apply_sound(&snapshot);
                let index = snapshot.sound.shortcuts.len() - 1;
                start_recording(index, &state, &weak);
            }
            if let Some(index) = shortcut_index(&id, "keys") {
                start_recording(index, &state, &weak);
            }
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Remove buttons (device shortcuts).
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_remove(move |id| {
            let Some(index) = shortcut_index(&id, "keys") else { return };
            let snapshot = {
                let mut s = state.borrow_mut();
                if index >= s.settings.sound.shortcuts.len() {
                    return;
                }
                s.settings.sound.shortcuts.remove(index);
                s.view.recording = None;
                s.commit()
            };
            features::apply_sound(&snapshot);
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Sliders (mic chain): live while dragging, saved on release.
    {
        let state = state.clone();
        ui.on_slider_moved(move |id, value| {
            let mut s = state.borrow_mut();
            s.dragging = true;
            if let Some(v) = model::chain_value(&mut s.settings.mic.chain, &id) {
                *v = model::snap(&id, value);
            }
            features::apply_mic(&s.settings);
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_slider_released(move |id, value| {
            {
                let mut s = state.borrow_mut();
                s.dragging = false;
                if let Some(v) = model::chain_value(&mut s.settings.mic.chain, &id) {
                    *v = model::snap(&id, value);
                }
                let snapshot = s.commit();
                features::apply_mic(&snapshot);
            }
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }

    // Banner action (restart Explorer / install update).
    {
        let signals = signals.clone();
        let weak = ui.as_weak();
        ui.on_banner_action(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Both actions block for seconds, so they run off the UI thread.
            if signals.restart.lock().unwrap().take().is_some() {
                // The tray's TaskbarCreated handler re-applies once the new shell is up.
                std::thread::spawn(|| {
                    let _ = wutils_core::explorer::restart();
                });
                refresh_banner(&ui, &signals);
                return;
            }
            let update = signals.update.lock().unwrap().take();
            if let Some(update) = update {
                ui.set_banner(Banner {
                    visible: true,
                    text: format!("Downloading version {}\u{2026}", update.version).into(),
                    action: SharedString::new(),
                    error: false,
                });
                let weak = weak.clone();
                std::thread::spawn(move || {
                    let result = update::download_and_apply(&update);
                    let _ = slint::invoke_from_event_loop(move || match result {
                        Ok(()) => {
                            let _ = slint::quit_event_loop();
                        }
                        Err(msg) => {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_banner(Banner {
                                    visible: true,
                                    text: format!("Update failed: {msg}").into(),
                                    action: SharedString::new(),
                                    error: true,
                                });
                            }
                        }
                    });
                });
            }
        });
    }
}

/// Applies a single toggle: mutates settings, persists, and effects the change.
fn apply_toggle(id: &str, value: bool, state: &Rc<RefCell<State>>, signals: &Signals) {
    let snapshot = {
        let mut s = state.borrow_mut();
        match id {
            "taskbar.move" => s.settings.taskbar.move_to_secondary = value,
            "ctx.classic" => s.settings.context_menu.classic = value,
            "ctx.copypath" => s.settings.context_menu.copy_as_path = value,
            "ctx.zip" => s.settings.context_menu.compress_zip = value,
            "hdr.menu" => s.settings.hdr.menu_entry = value,
            "updates.auto" => s.settings.updates.auto_check = value,
            "general.startup" => s.settings.general.start_with_windows = value,
            "general.minimized" => s.settings.general.start_minimized = value,
            "presence.keep" => s.settings.presence.keep_active = value,
            "sound.notify" => s.settings.sound.notify = value,
            "mic.enhance" => {
                s.settings.mic.enhance = value;
                // Pin the mic it starts with, so a later change of the default
                // mic doesn't change which one it's for.
                if value && !s.settings.mic.source.is_set() {
                    let audio = model::AudioDevices::load();
                    if let Some(d) = features::default_real_mic(&audio.inputs) {
                        s.settings.mic.source = (&d).into();
                    }
                }
            }
            "mic.listen" => mic::set_monitor(value),
            other => {
                if let Some(on) = model::chain_stage(&mut s.settings.mic.chain, other) {
                    *on = value;
                }
            }
        }
        let _ = s.settings.save();
        s.rebuild_pages();
        s.settings.clone()
    };

    match id {
        "taskbar.move" => features::apply_taskbar_async(snapshot),
        "ctx.classic" => {
            if features::apply_classic_menu(&snapshot).unwrap_or(false) {
                *signals.restart.lock().unwrap() = Some(RESTART_FOR_MENU);
            }
            // The extra items live in the classic menu; re-register to be safe.
            let _ = features::apply_context_extensions(&snapshot);
        }
        "ctx.copypath" | "ctx.zip" | "hdr.menu" => {
            let _ = features::apply_context_extensions(&snapshot);
        }
        "general.startup" => {
            features::set_startup(snapshot.general.start_with_windows);
        }
        "presence.keep" => features::apply_keep_active(&snapshot),
        "sound.notify" => features::apply_sound(&snapshot),
        "mic.listen" => {}
        _ if id.starts_with("mic.") => features::apply_mic(&snapshot),
        _ => {}
    }
}

/// `sound.<index>.<field>` → index, when the field matches.
fn shortcut_index(id: &str, field: &str) -> Option<usize> {
    let rest = id.strip_prefix("sound.")?;
    let (index, f) = rest.split_once('.')?;
    (f == field).then(|| index.parse().ok()).flatten()
}

/// Dropdowns on the Sound and Microphone pages.
fn apply_audio_choice(id: &str, index: i32, state: &Rc<RefCell<State>>) {
    let mut s = state.borrow_mut();
    let s = &mut *s;
    let mut sound_changed = false;
    let mut mic_changed = false;
    if let Some(i) = shortcut_index(id, "out")
        && let Some(sc) = s.settings.sound.shortcuts.get_mut(i)
    {
        sc.output = model::device_at(&s.audio.outputs, &sc.output, true, index);
        sound_changed = true;
    }
    if let Some(i) = shortcut_index(id, "in")
        && let Some(sc) = s.settings.sound.shortcuts.get_mut(i)
    {
        sc.input = model::device_at(&s.audio.inputs, &sc.input, true, index);
        sound_changed = true;
    }
    match id {
        "mic.source" => {
            let mics = s.audio.real_mics();
            s.settings.mic.source = model::device_at(&mics, &s.settings.mic.source, false, index);
            mic_changed = true;
        }
        "mic.preset" => {
            if let Some((_, make)) = dsp::PRESETS.get(index.max(0) as usize) {
                s.settings.mic.chain = make();
                mic_changed = true;
            }
        }
        _ => {}
    }
    let snapshot = s.commit();
    if sound_changed {
        features::apply_sound(&snapshot);
    }
    if mic_changed {
        features::apply_mic(&snapshot);
    }
}

/// Records a new key combination for device shortcut `index`.
fn start_recording(index: usize, state: &Rc<RefCell<State>>, weak: &slint::Weak<AppWindow>) {
    {
        let mut s = state.borrow_mut();
        s.view.recording = Some(index);
        s.rebuild_pages();
    }
    let weak = weak.clone();
    hotkeys::record(Box::new(move |hotkey| {
        let _ = slint::invoke_from_event_loop(move || {
            let Some(state) = UI_STATE.with(|s| s.borrow().clone()) else { return };
            let snapshot = {
                let mut s = state.borrow_mut();
                s.view.recording = None;
                if let Some(hotkey) = hotkey {
                    // One combination, one shortcut: take it from any other.
                    for (i, sc) in s.settings.sound.shortcuts.iter_mut().enumerate() {
                        if i != index && sc.hotkey == hotkey {
                            sc.hotkey = settings::Hotkey::default();
                        }
                    }
                    if let Some(sc) = s.settings.sound.shortcuts.get_mut(index) {
                        sc.hotkey = hotkey;
                    }
                }
                s.settings.clone()
            };
            features::apply_sound(&snapshot);
            state.borrow_mut().commit();
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    }));
}

/// Installs (or moves/updates) the APO on the chosen mic, or removes it, via
/// the elevated copy of the app. The UAC prompt and the audio restart take a
/// while, so it runs off the UI thread.
fn run_apo_setup(install: bool, state: &Rc<RefCell<State>>, weak: &slint::Weak<AppWindow>) {
    let args = {
        let mut s = state.borrow_mut();
        if s.view.apo_busy {
            return;
        }
        let args = if install {
            let Some(source) = features::mic_source(&s.settings, &s.audio.inputs) else { return };
            // Pin it: the effect lives on this mic from now on.
            s.settings.mic.source = (&source).into();
            let sid = startup::current_user_sid().unwrap_or_default();
            format!("{} {} {sid}", apo_setup::INSTALL_ARG, source.id)
        } else {
            apo_setup::UNINSTALL_ARG.to_string()
        };
        s.view.apo_busy = true;
        s.view.apo_error = None;
        s.commit();
        args
    };
    if let Some(ui) = weak.upgrade() {
        render(&ui, state);
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let result = apo_setup::run_elevated(&args);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(state) = UI_STATE.with(|s| s.borrow().clone()) else { return };
            let snapshot = {
                let mut s = state.borrow_mut();
                s.view.apo_busy = false;
                match result {
                    // Installed: that's a yes to enhancing.
                    Ok(()) if install => s.settings.mic.enhance = true,
                    Ok(()) => {}
                    Err(message) => s.view.apo_error = Some(message),
                }
                s.commit()
            };
            features::apply_mic(&snapshot);
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    });
}

/// Feeds the mic level meter and re-renders when the enhancer's status changes.
fn start_meter_timer(ui: &AppWindow, state: &Rc<RefCell<State>>) -> slint::Timer {
    const FLOOR_DB: f32 = -60.0;
    /// Meter fall per tick (peak-meter ballistics).
    const DECAY_DB: f32 = 1.5;
    let timer = slint::Timer::default();
    let weak = ui.as_weak();
    let state = state.clone();
    let mut levels = (FLOOR_DB, FLOOR_DB);
    let mut status_seen = mic::status_generation();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(50), move || {
        let Some(ui) = weak.upgrade() else { return };
        let visible = ui.window().is_visible();

        // Record the mic only while the meter is on screen or listening is on:
        // an open stream lights Windows' "microphone in use" indicator.
        let source = {
            let s = state.borrow();
            let on_mic_page = s.query.is_empty() && s.pages.get(s.page).is_some_and(|p| p.title == "Microphone");
            let wanted = (visible && on_mic_page) || mic::monitor();
            wanted.then(|| features::mic_source(&s.settings, &s.audio.inputs).map(|d| d.id)).flatten()
        };
        mic::apply(source);
        if !visible {
            return;
        }
        let (peak_in, peak_out) = mic::take_peaks();
        let to_db = |x: f32| (20.0 * x.max(1e-6).log10()).max(FLOOR_DB);
        levels.0 = to_db(peak_in).max(levels.0 - DECAY_DB);
        levels.1 = to_db(peak_out).max(levels.1 - DECAY_DB);
        ui.set_meter_in(levels.0);
        ui.set_meter_out(levels.1);

        let generation = mic::status_generation();
        if generation != status_seen && !state.borrow().dragging {
            status_seen = generation;
            state.borrow_mut().rebuild_pages();
            render(&ui, &state);
        }
    });
    timer
}

fn open_url(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, w};
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL);
    }
}

fn start_tray(ui: &AppWindow) -> isize {
    let open_weak = ui.as_weak();
    let on_open = Box::new(move || {
        let open_weak = open_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = open_weak.upgrade() {
                let _ = ui.show();
                ui.window().set_minimized(false);
                bring_to_front(&ui);
            }
        });
    });
    let on_exit = Box::new(|| {
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });

    // Explorer restarted (e.g. after the classic-menu change): the injected DLL
    // and tray icon are gone, so re-apply the taskbar move. This is pure Win32
    // (no UI), so it's queued straight from the tray thread — not via the Slint
    // loop, which isn't pumping when the app started minimized with no window.
    // Settings on disk match the in-memory state (saved on every change).
    //
    // This is also how an app started at sign-in, before the shell, finds out it
    // is up. ShellHost / StartMenuExperienceHost can come up a little after the
    // taskbar, so a second pass a few seconds later injects those (idempotent:
    // already-injected processes are skipped).
    let on_shell_restart = Box::new(|| {
        update::remove_stale_dlls();
        features::apply_taskbar_async(settings::Settings::load());
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            features::apply_taskbar_async(settings::Settings::load());
        });
    });

    // A monitor was connected, disconnected or rearranged — e.g. the second
    // display switched on after booting with only one. The configured target
    // may have just appeared (enable and inject now), vanished (pull the bar
    // back to the real primary) or moved (republish its rect). Applied from
    // the tray thread like `on_shell_restart`; the UI's monitor list refreshes
    // whenever the Slint loop gets to it.
    let display_weak = ui.as_weak();
    let on_display_change = Box::new(move || {
        wutils_core::log::line("display change");
        features::apply_taskbar_async(settings::Settings::load());
        let weak = display_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(state) = UI_STATE.with(|s| s.borrow().clone()) else { return };
            state.borrow_mut().rebuild_pages();
            if let Some(ui) = weak.upgrade() {
                render(&ui, &state);
            }
        });
    });

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        tray::run(tray::Handlers { on_open, on_exit, on_shell_restart, on_display_change }, tx);
    });
    rx.recv().unwrap_or(0)
}

/// Raises an already-visible window above others (`show` alone doesn't when
/// the window is open but behind other windows).
fn bring_to_front(ui: &AppWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = ui.window().window_handle();
    if let Ok(handle) = handle.window_handle()
        && let RawWindowHandle::Win32(h) = handle.as_raw()
    {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(windows::Win32::Foundation::HWND(
                h.hwnd.get() as *mut _,
            ));
        }
    }
}

/// Checks for updates off the UI thread, then refreshes the banner on it.
fn spawn_update_check(ui: &AppWindow, signals: &Signals) {
    let weak = ui.as_weak();
    let signals = signals.clone();
    std::thread::spawn(move || {
        let found = update::check();
        let _ = slint::invoke_from_event_loop(move || {
            *signals.update.lock().unwrap() = found;
            if let Some(ui) = weak.upgrade() {
                refresh_banner(&ui, &signals);
            }
        });
    });
}
