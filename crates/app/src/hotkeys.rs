//! Device shortcuts: global hotkeys that switch the default output and/or
//! input device (a partial SoundSwitch).
//!
//! One thread owns the hotkeys: a message-only window that receives
//! `WM_HOTKEY`, the switching itself (COM, STA) and the on-screen notification
//! (`osd`). Other threads talk to it with window messages; `apply` waits for
//! the (fast) re-registration so the UI can show which shortcuts failed.
//! Recording a new shortcut runs in a short-lived child process (see `record`).
//!
//! Recording uses a `WH_KEYBOARD_LL` hook rather than the Slint window's key
//! events: it sees real virtual-key codes whatever the keyboard layout, and it
//! swallows the keys, so recording `Win + …` doesn't open Start and an
//! existing shortcut doesn't fire.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, HOT_KEY_MODIFIERS, MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::audiodev;
use crate::osd;
use crate::settings::{DeviceRef, DeviceShortcut, Hotkey};

const WM_APPLY: u32 = WM_APP + 1;
/// Recording gives up after this long without a valid shortcut.
const RECORD_TIMEOUT_MS: u32 = 15_000;

/// Segoe Fluent Icons glyphs for the notification.
const ICON_SPEAKER: char = '\u{E767}';
const ICON_MIC: char = '\u{E720}';

struct Shared {
    shortcuts: Vec<DeviceShortcut>,
    notify: bool,
    /// Per shortcut: whether `RegisterHotKey` succeeded (unset shortcuts count as ok).
    registered: Vec<bool>,
}

static SHARED: Mutex<Shared> =
    Mutex::new(Shared { shortcuts: Vec::new(), notify: true, registered: Vec::new() });
/// Whether the thread exists (it's only started once there's a shortcut).
static STARTED: AtomicBool = AtomicBool::new(false);
/// The recorder process in progress, if any.
static RECORDER: Mutex<Option<std::process::Child>> = Mutex::new(None);
/// Bumped by every `record`; a recording whose number is no longer current
/// was superseded and doesn't report.
static RECORDING_GEN: AtomicU64 = AtomicU64::new(0);

/// Command-line argument of the recorder process (see `record`).
pub const RECORD_ARG: &str = "--record-shortcut";

fn window() -> HWND {
    static HWND_CELL: OnceLock<isize> = OnceLock::new();
    let raw = *HWND_CELL.get_or_init(|| {
        STARTED.store(true, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || run(tx));
        rx.recv().unwrap_or(0)
    });
    HWND(raw as *mut _)
}

/// Registers `shortcuts` (replacing the previous set). Idempotent.
pub fn apply(shortcuts: &[DeviceShortcut], notify: bool) {
    {
        let mut shared = SHARED.lock().unwrap();
        if shared.shortcuts == shortcuts && shared.notify == notify && STARTED.load(Ordering::Relaxed) {
            return;
        }
        shared.shortcuts = shortcuts.to_vec();
        shared.notify = notify;
    }
    if shortcuts.is_empty() && !STARTED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let _ = SendMessageTimeoutW(window(), WM_APPLY, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 2000, None);
    }
}

/// Whether shortcut `index` is set but couldn't be registered (another app owns it).
pub fn is_taken(index: usize) -> bool {
    SHARED.lock().unwrap().registered.get(index).is_some_and(|ok| !ok)
}

/// Records the next shortcut pressed anywhere. `done` gets `None` if it was
/// cancelled (Esc) or timed out; it runs on a worker thread. A newer call
/// supersedes a recording in progress, whose `done` is then dropped uncalled.
///
/// The hook runs in a separate copy of the exe (`RECORD_ARG`): while a window
/// of this process is on screen, Windows doesn't call a low-level keyboard
/// hook installed in it — and the window is on screen whenever someone
/// records a shortcut.
pub fn record(done: Box<dyn FnOnce(Option<Hotkey>) + Send>) {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let generation = RECORDING_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let mut slot = RECORDER.lock().unwrap();
    if let Some(mut previous) = slot.take() {
        let _ = previous.kill();
        let _ = previous.wait();
    }
    let child = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .arg(RECORD_ARG)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    });
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            drop(slot);
            wutils_core::log::line(&format!("record: can't start the recorder: {e}"));
            done(None);
            return;
        }
    };
    let stdout = child.stdout.take();
    *slot = Some(child);
    drop(slot);

    std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(mut stdout) = stdout {
            let _ = stdout.read_to_string(&mut out);
        }
        if RECORDING_GEN.load(Ordering::Acquire) != generation {
            return; // superseded (and killed) by a newer recording
        }
        if let Some(mut child) = RECORDER.lock().unwrap().take() {
            let _ = child.wait();
        }
        done(parse_recorded(&out));
    });
}

/// The recorder process's output: `<modifiers> <vk>`, or nothing.
fn parse_recorded(out: &str) -> Option<Hotkey> {
    let mut words = out.split_whitespace().map(str::parse::<u32>);
    match (words.next(), words.next()) {
        (Some(Ok(modifiers)), Some(Ok(key))) if key != 0 => Some(Hotkey { modifiers, key }),
        _ => None,
    }
}

/// Main of the recorder process: records one shortcut and prints it for
/// `record` (prints nothing if cancelled or timed out).
pub fn run_recorder() -> i32 {
    if let Some(hotkey) = record_here() {
        println!("{} {}", hotkey.modifiers, hotkey.key);
    }
    0
}

// --- Labels ---

/// e.g. `Ctrl + Alt + F10`.
pub fn label(hotkey: &Hotkey) -> String {
    if hotkey.key == 0 {
        return String::new();
    }
    let mods = HOT_KEY_MODIFIERS(hotkey.modifiers);
    let mut parts: Vec<String> = Vec::new();
    for (flag, name) in [(MOD_CONTROL, "Ctrl"), (MOD_ALT, "Alt"), (MOD_SHIFT, "Shift"), (MOD_WIN, "Win")] {
        if mods.contains(flag) {
            parts.push(name.into());
        }
    }
    parts.push(key_name(hotkey.key));
    parts.join(" + ")
}

fn key_name(vk: u32) -> String {
    let fixed = match vk {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0D => "Enter",
        0x13 => "Pause",
        0x14 => "Caps Lock",
        0x1B => "Esc",
        0x20 => "Space",
        0x21 => "Page Up",
        0x22 => "Page Down",
        0x23 => "End",
        0x24 => "Home",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x2C => "Print Screen",
        0x2D => "Insert",
        0x2E => "Delete",
        0x6A => "Num *",
        0x6B => "Num +",
        0x6D => "Num -",
        0x6E => "Num .",
        0x6F => "Num /",
        0x90 => "Num Lock",
        0x91 => "Scroll Lock",
        0xAD => "Mute",
        0xAE => "Volume Down",
        0xAF => "Volume Up",
        0xB0 => "Next Track",
        0xB1 => "Previous Track",
        0xB2 => "Stop",
        0xB3 => "Play/Pause",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.into();
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => unsafe {
            // Punctuation and the like: whatever the current layout prints.
            let ch = MapVirtualKeyW(vk, MAPVK_VK_TO_CHAR) & 0x7FFF;
            if let Some(c) = char::from_u32(ch).filter(|c| !c.is_control() && *c != '\0') {
                return c.to_uppercase().to_string();
            }
            let scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
            let mut buf = [0u16; 64];
            let n = GetKeyNameTextW((scan << 16) as i32, &mut buf);
            if n > 0 {
                return String::from_utf16_lossy(&buf[..n as usize]);
            }
            format!("Key {vk:#04X}")
        },
    }
}

// --- The thread ---

fn run(hwnd_tx: std::sync::mpsc::Sender<isize>) {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("WutilsHotkeys");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            Default::default(),
            class,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default();
        let _ = hwnd_tx.send(hwnd.0 as isize);
        if hwnd.is_invalid() {
            return;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

thread_local! {
    /// How many hotkey ids (1..=n) are currently registered.
    static REGISTERED_IDS: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APPLY => {
            register_all(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY => {
            let index = wparam.0.wrapping_sub(1);
            let shortcut = SHARED.lock().unwrap().shortcuts.get(index).cloned();
            if let Some(shortcut) = shortcut {
                switch(&shortcut);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn register_all(hwnd: HWND) {
    unsafe {
        for id in 1..=REGISTERED_IDS.get() {
            let _ = UnregisterHotKey(Some(hwnd), id);
        }
    }
    let mut shared = SHARED.lock().unwrap();
    let registered: Vec<bool> = shared
        .shortcuts
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if s.hotkey.key == 0 {
                return true;
            }
            let mods = HOT_KEY_MODIFIERS(s.hotkey.modifiers) | MOD_NOREPEAT;
            unsafe { RegisterHotKey(Some(hwnd), i as i32 + 1, mods, s.hotkey.key).is_ok() }
        })
        .collect();
    REGISTERED_IDS.set(registered.len() as i32);
    shared.registered = registered;
}

/// Applies one shortcut and shows what it did. The mic enhancer isn't touched:
/// it always records its own fixed microphone.
fn switch(shortcut: &DeviceShortcut) {
    let mut lines = Vec::new();
    if shortcut.output.is_set() {
        let ok = audiodev::set_default(&shortcut.output.id).is_ok();
        lines.push(osd::Line { icon: ICON_SPEAKER, text: line_text(&shortcut.output, ok) });
    }
    if shortcut.input.is_set() {
        let ok = audiodev::set_default(&shortcut.input.id).is_ok();
        lines.push(osd::Line { icon: ICON_MIC, text: line_text(&shortcut.input, ok) });
    }
    wutils_core::log::line(&format!("shortcut {}: switched", label(&shortcut.hotkey)));
    if SHARED.lock().unwrap().notify && !lines.is_empty() {
        osd::show(lines);
    }
}

fn line_text(device: &DeviceRef, ok: bool) -> String {
    let current = audiodev::by_id(&device.id);
    let name = current.as_ref().map_or(device.name.as_str(), |d| d.name.as_str());
    if ok { name.to_string() } else { format!("{name} \u{2014} not connected") }
}

// --- Recording ---

struct Recording {
    /// Keys whose key-down we swallowed and that are still down.
    held: HashSet<u32>,
    /// Set once a valid shortcut (`Some`) or Esc (`None`) was pressed; then we
    /// wait for every held key to come up, swallowing those key-ups too.
    captured: Option<Option<Hotkey>>,
    finished: bool,
}

/// Records one shortcut: installs the hook and pumps this thread's messages
/// (a low-level hook is called through them) until a shortcut is captured,
/// Esc, or the timeout.
fn record_here() -> Option<Hotkey> {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(hinst.into()), 0) {
            Err(_) => None,
            Ok(hook) => {
                RECORDING.with(|r| {
                    *r.borrow_mut() = Some(Recording { held: HashSet::new(), captured: None, finished: false });
                });
                let timer = SetTimer(None, 0, RECORD_TIMEOUT_MS, None);
                let mut msg = MSG::default();
                // Ends on WM_QUIT, posted by the hook when done, or the timer.
                loop {
                    let got = GetMessageW(&mut msg, None, 0, 0);
                    if !got.as_bool() || got.0 == -1 || (msg.message == WM_TIMER && msg.wParam.0 == timer) {
                        break;
                    }
                    DispatchMessageW(&msg);
                }
                let _ = KillTimer(None, timer);
                let _ = UnhookWindowsHookEx(hook);
                RECORDING.with(|r| r.borrow_mut().take()).and_then(|rec| rec.captured.flatten())
            }
        }
    }
}

fn modifier_flag(vk: u32) -> Option<HOT_KEY_MODIFIERS> {
    match vk {
        0x10 | 0xA0 | 0xA1 => Some(MOD_SHIFT),
        0x11 | 0xA2 | 0xA3 => Some(MOD_CONTROL),
        0x12 | 0xA4 | 0xA5 => Some(MOD_ALT),
        0x5B | 0x5C => Some(MOD_WIN),
        _ => None,
    }
}

/// Shortcuts must use Ctrl, Alt or Win (Shift alone would eat capital
/// letters), except the F-keys, which may also stand alone or with Shift.
fn is_valid(mods: HOT_KEY_MODIFIERS, vk: u32) -> bool {
    let is_f_key = (0x70..=0x87).contains(&vk);
    is_f_key || mods.contains(MOD_CONTROL) || mods.contains(MOD_ALT) || mods.contains(MOD_WIN)
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let pass = || unsafe { CallNextHookEx(None, code, wparam, lparam) };
    if code < 0 {
        return pass();
    }
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let vk = info.vkCode;
    let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);

    let swallow = RECORDING.with(|r| {
        let mut r = r.borrow_mut();
        let Some(rec) = r.as_mut() else { return false };
        if rec.finished {
            return false;
        }
        if down {
            rec.held.insert(vk);
            if rec.captured.is_none() && modifier_flag(vk).is_none() {
                let mods = rec
                    .held
                    .iter()
                    .filter_map(|&k| modifier_flag(k))
                    .fold(HOT_KEY_MODIFIERS(0), |acc, f| acc | f);
                if vk == 0x1B && mods.0 == 0 {
                    rec.captured = Some(None); // Esc: cancel
                } else if is_valid(mods, vk) {
                    rec.captured = Some(Some(Hotkey { modifiers: mods.0, key: vk }));
                }
            }
            true
        } else if rec.held.remove(&vk) {
            // Our key-down was swallowed, so swallow the key-up too.
            if rec.captured.is_some() && rec.held.is_empty() {
                rec.finished = true;
            }
            true
        } else {
            false
        }
    });

    let done = RECORDING.with(|r| r.borrow().as_ref().is_some_and(|rec| rec.finished));
    if done {
        // Unhook outside the hook callback: end this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }
    if swallow { LRESULT(1) } else { pass() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        let hk = Hotkey { modifiers: (MOD_CONTROL | MOD_ALT).0, key: 0x79 };
        assert_eq!(label(&hk), "Ctrl + Alt + F10");
        let hk = Hotkey { modifiers: (MOD_WIN | MOD_SHIFT).0, key: u32::from(b'M') };
        assert_eq!(label(&hk), "Shift + Win + M");
        assert_eq!(label(&Hotkey::default()), "");
    }

    #[test]
    fn validity() {
        assert!(is_valid(MOD_CONTROL | MOD_ALT, 0x79));
        assert!(is_valid(HOT_KEY_MODIFIERS(0), 0x7C)); // F13 alone
        assert!(is_valid(MOD_SHIFT, 0x70)); // Shift + F1
        assert!(!is_valid(MOD_SHIFT, u32::from(b'A'))); // would eat capitals
        assert!(!is_valid(HOT_KEY_MODIFIERS(0), u32::from(b'A')));
    }

    #[test]
    fn recorder_output() {
        assert_eq!(parse_recorded("3 121\r\n"), Some(Hotkey { modifiers: 3, key: 121 }));
        assert_eq!(parse_recorded(""), None);
        assert_eq!(parse_recorded("0 0"), None);
    }
}

