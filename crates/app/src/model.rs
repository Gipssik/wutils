//! Builds the data the Slint UI renders: the sidebar pages and, for each page,
//! a flat list of setting cards. Adding a feature means adding rows here — the
//! `.slint` file doesn't change.

use slint::{ModelRc, SharedString, VecModel};
use wutils_core::display::Monitor;

use crate::audiodev::Device;
use crate::dsp::{self, ChainParams};
use crate::apo_setup;
use crate::settings::{DeviceRef, Settings};
use crate::{ItemKind, NavPage, SettingItem, features, hotkeys, mic};

/// Audio endpoints present right now (refreshed with the pages).
#[derive(Default)]
pub struct AudioDevices {
    pub outputs: Vec<Device>,
    pub inputs: Vec<Device>,
}

impl AudioDevices {
    pub fn load() -> Self {
        use crate::audiodev::{Flow, list};
        Self { outputs: list(Flow::Output), inputs: list(Flow::Input) }
    }

    /// Microphones the enhancer may use (not a virtual cable: that would loop).
    pub fn real_mics(&self) -> Vec<Device> {
        self.inputs.iter().filter(|d| !d.is_virtual_cable()).cloned().collect()
    }
}

/// UI-only state the pages reflect.
#[derive(Default)]
pub struct View {
    /// The device shortcut being recorded.
    pub recording: Option<usize>,
    /// The elevated APO installer is running.
    pub apo_busy: bool,
    /// Why the last install/removal failed.
    pub apo_error: Option<String>,
}

pub struct Page {
    pub title: &'static str,
    pub icon: &'static str,
    pub items: Vec<SettingItem>,
}

fn choices(labels: &[String]) -> ModelRc<SharedString> {
    let v: Vec<SharedString> = labels.iter().map(SharedString::from).collect();
    ModelRc::new(VecModel::from(v))
}

fn item(id: &str, kind: ItemKind, title: &str, desc: &str) -> SettingItem {
    SettingItem {
        id: id.into(),
        kind,
        title: title.into(),
        description: desc.into(),
        badge: SharedString::new(),
        page: SharedString::new(),
        enabled: true,
        checked: false,
        choices: choices(&[]),
        current: 0,
        action: SharedString::new(),
        value: 0.0,
        minimum: 0.0,
        maximum: 1.0,
        step: 1.0,
        unit: SharedString::new(),
    }
}

fn header(title: &str) -> SettingItem {
    item("", ItemKind::Header, title, "")
}

fn toggle(id: &str, title: &str, desc: &str, checked: bool) -> SettingItem {
    SettingItem { checked, ..item(id, ItemKind::Toggle, title, desc) }
}

/// Label for the "don't change this device" entry of a shortcut's pickers.
const DONT_CHANGE: &str = "Don\u{2019}t change";

/// Picker entries: an optional leading entry (meaning "none"), the devices,
/// and the saved device if it's unplugged (so the choice isn't lost). Returns
/// the entries and the index to show.
fn device_choices(devices: &[Device], saved: &DeviceRef, lead: Option<&str>, fallback: Option<&Device>) -> (Vec<String>, i32) {
    let offset = lead.is_some() as usize;
    let mut labels: Vec<String> = lead.into_iter().map(str::to_string).collect();
    labels.extend(devices.iter().map(|d| d.name.clone()));
    let current = if saved.is_set() {
        match devices.iter().position(|d| d.id == saved.id) {
            Some(i) => i + offset,
            None => {
                labels.push(format!("{} (not connected)", saved.name));
                labels.len() - 1
            }
        }
    } else if let Some(i) = fallback.and_then(|f| devices.iter().position(|d| d.id == f.id)) {
        i + offset
    } else {
        0
    };
    (labels, current as i32)
}

/// The device picked at `index` in a list built by `device_choices`.
pub fn device_at(devices: &[Device], saved: &DeviceRef, lead: bool, index: i32) -> DeviceRef {
    let index = index.max(0) as usize;
    if lead && index == 0 {
        return DeviceRef::default();
    }
    match devices.get(index - lead as usize) {
        Some(d) => d.into(),
        None => saved.clone(),
    }
}

fn device_choice(id: &str, title: &str, desc: &str, (labels, current): (Vec<String>, i32)) -> SettingItem {
    SettingItem { choices: choices(&labels), current, ..item(id, ItemKind::Choice, title, desc) }
}

/// The voice chain's sliders: (id, title, min, max, step, unit). `unit` "Hz"
/// is log-scaled; "dB+" shows a sign.
const SLIDERS: [(&str, &str, f32, f32, f32, &str); 17] = [
    ("mic.hp.freq", "Cutoff", 40.0, 300.0, 1.0, "Hz"),
    ("mic.exp.threshold", "Expander threshold", -80.0, -20.0, 1.0, "dB"),
    ("mic.exp.ratio", "Expander ratio", 1.0, 8.0, 0.5, ":1"),
    ("mic.ess.freq", "Hiss frequency", 3000.0, 10000.0, 1.0, "Hz"),
    ("mic.ess.threshold", "De-esser threshold", -60.0, 0.0, 1.0, "dB"),
    ("mic.ess.reduction", "Maximum reduction", 0.0, 12.0, 0.5, "dB"),
    ("mic.eq.low.freq", "Warmth frequency", 60.0, 300.0, 1.0, "Hz"),
    ("mic.eq.low.gain", "Warmth", -12.0, 12.0, 0.5, "dB+"),
    ("mic.eq.mud.freq", "Mud frequency", 200.0, 1000.0, 1.0, "Hz"),
    ("mic.eq.mud.gain", "Mud", -12.0, 12.0, 0.5, "dB+"),
    ("mic.eq.presence.freq", "Presence frequency", 2000.0, 6000.0, 1.0, "Hz"),
    ("mic.eq.presence.gain", "Presence", -12.0, 12.0, 0.5, "dB+"),
    ("mic.eq.air.freq", "Air frequency", 6000.0, 16000.0, 1.0, "Hz"),
    ("mic.eq.air.gain", "Air", -12.0, 12.0, 0.5, "dB+"),
    ("mic.comp.threshold", "Compressor threshold", -60.0, 0.0, 1.0, "dB"),
    ("mic.comp.ratio", "Compressor ratio", 1.0, 10.0, 0.5, ":1"),
    ("mic.comp.makeup", "Makeup gain", 0.0, 12.0, 0.5, "dB+"),
];
const LIMITER_SLIDER: (&str, &str, f32, f32, f32, &str) = ("mic.lim.ceiling", "Ceiling", -12.0, 0.0, 0.5, "dB");

/// The chain parameter a slider id controls.
pub fn chain_value<'a>(c: &'a mut ChainParams, id: &str) -> Option<&'a mut f32> {
    Some(match id {
        "mic.hp.freq" => &mut c.highpass.freq,
        "mic.exp.threshold" => &mut c.expander.threshold,
        "mic.exp.ratio" => &mut c.expander.ratio,
        "mic.ess.freq" => &mut c.deesser.freq,
        "mic.ess.threshold" => &mut c.deesser.threshold,
        "mic.ess.reduction" => &mut c.deesser.reduction,
        "mic.eq.low.freq" => &mut c.eq.low.freq,
        "mic.eq.low.gain" => &mut c.eq.low.gain,
        "mic.eq.mud.freq" => &mut c.eq.mud.freq,
        "mic.eq.mud.gain" => &mut c.eq.mud.gain,
        "mic.eq.presence.freq" => &mut c.eq.presence.freq,
        "mic.eq.presence.gain" => &mut c.eq.presence.gain,
        "mic.eq.air.freq" => &mut c.eq.air.freq,
        "mic.eq.air.gain" => &mut c.eq.air.gain,
        "mic.comp.threshold" => &mut c.compressor.threshold,
        "mic.comp.ratio" => &mut c.compressor.ratio,
        "mic.comp.makeup" => &mut c.compressor.makeup,
        "mic.lim.ceiling" => &mut c.limiter.ceiling,
        _ => return None,
    })
}

/// Snaps a slider value to its grid (sliders report continuous values).
pub fn snap(id: &str, v: f32) -> f32 {
    let Some(&(_, _, min, max, step, unit)) = SLIDERS.iter().chain([&LIMITER_SLIDER]).find(|s| s.0 == id) else {
        return v;
    };
    let v = if unit == "Hz" {
        if v < 1000.0 { v.round() } else { (v / 10.0).round() * 10.0 }
    } else {
        (v / step).round() * step
    };
    v.clamp(min, max)
}

/// The on/off switch of a chain stage.
pub fn chain_stage<'a>(c: &'a mut ChainParams, id: &str) -> Option<&'a mut bool> {
    Some(match id {
        "mic.hp.on" => &mut c.highpass.on,
        "mic.exp.on" => &mut c.expander.on,
        "mic.ess.on" => &mut c.deesser.on,
        "mic.eq.on" => &mut c.eq.on,
        "mic.comp.on" => &mut c.compressor.on,
        "mic.lim.on" => &mut c.limiter.on,
        _ => return None,
    })
}

fn slider_item(chain: &ChainParams, spec: (&str, &str, f32, f32, f32, &str), enabled: bool) -> SettingItem {
    let (id, title, min, max, step, unit) = spec;
    let mut c = chain.clone();
    let value = chain_value(&mut c, id).map_or(min, |v| *v);
    SettingItem {
        enabled,
        value,
        minimum: min,
        maximum: max,
        step,
        unit: unit.into(),
        ..item(id, ItemKind::Slider, title, "")
    }
}

/// Index of the saved monitor in `monitors`, defaulting to the first non-primary.
pub fn selected_monitor_index(settings: &Settings, monitors: &[Monitor]) -> usize {
    monitors
        .iter()
        .position(|m| m.device_path == settings.taskbar.monitor_device_path)
        .or_else(|| monitors.iter().position(|m| !m.primary))
        .unwrap_or(0)
}

fn sound_page(settings: &Settings, audio: &AudioDevices, view: &View) -> Page {
    let mut items = vec![
        header("Device shortcuts"),
        toggle(
            "sound.notify",
            "Show which devices were switched",
            "A short note in the top-left corner of the main display when a shortcut switches devices.",
            settings.sound.notify,
        ),
    ];
    for (i, sc) in settings.sound.shortcuts.iter().enumerate() {
        items.push(header(&format!("Shortcut {}", i + 1)));
        let recording = view.recording == Some(i);
        let mut keys = SettingItem {
            checked: recording,
            action: if sc.hotkey.key == 0 { "Set shortcut".into() } else { hotkeys::label(&sc.hotkey).into() },
            ..item(
                &format!("sound.{i}.keys"),
                ItemKind::Hotkey,
                "Keys",
                "Click, then press the shortcut (with Ctrl, Alt or Win, or an F-key). Esc cancels.",
            )
        };
        if hotkeys::is_taken(i) {
            keys.badge = "Used by another app".into();
        }
        items.push(keys);
        items.push(device_choice(
            &format!("sound.{i}.out"),
            "Output device",
            "Becomes the default and the communications speaker.",
            device_choices(&audio.outputs, &sc.output, Some(DONT_CHANGE), None),
        ));
        items.push(device_choice(
            &format!("sound.{i}.in"),
            "Input device",
            "Becomes the default and the communications microphone.",
            device_choices(&audio.inputs, &sc.input, Some(DONT_CHANGE), None),
        ));
    }
    items.push(SettingItem {
        action: "Add".into(),
        ..item(
            "sound.add",
            ItemKind::Button,
            "Add a shortcut",
            "Each shortcut switches to its own output and input device.",
        )
    });
    Page { title: "Sound", icon: "\u{E767}", items }
}

fn mic_page(settings: &Settings, audio: &AudioDevices, view: &View) -> Page {
    let m = &settings.mic;
    let source = features::mic_source(settings, &audio.inputs);
    let source_name = source.as_ref().map_or("your microphone".to_string(), |d| d.name.clone());
    let source_endpoint = source.as_ref().and_then(|d| apo_setup::endpoint_guid(&d.id)).map(str::to_string);
    let apo = apo_setup::status();
    let installed_here = apo.endpoint.is_some() && apo.endpoint == source_endpoint;
    let mut items = vec![header("Enhancement")];

    let mut enhance = toggle(
        "mic.enhance",
        "Enhance my microphone",
        "Runs your mic through a radio-style chain (high-pass, expander, de-esser, EQ, \
         compressor, limiter) inside Windows' audio engine, so every app that records from \
         it hears the enhanced voice. Off passes the mic through untouched.",
        m.enhance,
    );
    if !installed_here {
        enhance.badge = "Needs setup".into();
    }
    items.push(enhance);

    let mics = audio.real_mics();
    items.push(device_choice(
        "mic.source",
        "Microphone",
        "The mic the enhancer is installed on.",
        device_choices(&mics, &m.source, None, source.as_ref()),
    ));

    // Installing / moving / updating / removing the audio engine part.
    let admin = "Needs administrator approval; sound stops for a few seconds while Windows audio restarts.";
    let (id, title, desc, action) = if view.apo_busy {
        ("mic.install", "Working\u{2026}".to_string(), "Approve the administrator prompt if Windows shows one.".to_string(), "")
    } else if installed_here && apo.current {
        (
            "mic.uninstall",
            format!("Installed for {source_name}"),
            "Remove it to give Windows back the mic exactly as it was.".to_string(),
            "Remove",
        )
    } else if installed_here {
        (
            "mic.install",
            "Update the enhancer".to_string(),
            format!("Wutils was updated, but Windows audio still runs the old version. {admin}"),
            "Update",
        )
    } else if let Some(other) = &apo.endpoint {
        let other_name = audio
            .inputs
            .iter()
            .find(|d| apo_setup::endpoint_guid(&d.id).is_some_and(|e| e.eq_ignore_ascii_case(other)))
            .map_or("another microphone".to_string(), |d| d.name.clone());
        (
            "mic.install",
            "Move the enhancer to this mic".to_string(),
            format!("It's installed on {other_name}. {admin}"),
            "Move",
        )
    } else {
        (
            "mic.install",
            format!("Install the enhancer for {source_name}"),
            format!("Adds Wutils' sound processor to this mic in Windows' audio engine. {admin}"),
            "Install",
        )
    };
    let mut install = SettingItem {
        enabled: !view.apo_busy && source.is_some(),
        action: action.into(),
        ..item(id, ItemKind::Button, &title, &desc)
    };
    if let Some(error) = &view.apo_error {
        install.badge = error.as_str().into();
    }
    items.push(install);

    if installed_here && source_endpoint.as_deref().is_some_and(apo_setup::effects_disabled) {
        items.push(SettingItem {
            action: "Open".into(),
            badge: "Effects are off".into(),
            ..item(
                "mic.soundsettings",
                ItemKind::Button,
                "Audio enhancements are off for this mic",
                "Windows then skips every effect on it, this one included. Turn \u{201C}Audio \
                 enhancements\u{201D} back on in the mic's Sound settings.",
            )
        })
    }

    let status = match mic::status() {
        mic::Status::Running if mic::has_raw() => "In: your mic as it is. Out: what apps hear.".to_string(),
        mic::Status::Running => {
            "This mic doesn't offer its unprocessed sound, so both show what apps hear.".to_string()
        }
        mic::Status::NoSource => "Waiting for the microphone to be connected.".into(),
        mic::Status::Off if source.is_none() => "No microphone found.".into(),
        mic::Status::Off => "Starting\u{2026}".into(),
    };
    items.push(item("mic.level", ItemKind::Meter, "Level", &status));
    items.push(toggle(
        "mic.listen",
        "Listen to myself",
        "Plays your mic, as apps hear it, on your speakers so you can hear the changes. Use \
         headphones to avoid feedback. Turns off when Wutils restarts.",
        mic::monitor(),
    ));

    // --- The chain ---
    let c = &m.chain;
    let mut preset_labels: Vec<String> = dsp::PRESETS.iter().map(|(name, _)| name.to_string()).collect();
    preset_labels.push("Custom".into());
    items.push(header("Voice chain"));
    items.push(SettingItem {
        choices: choices(&preset_labels),
        current: dsp::preset_index(c).unwrap_or(dsp::PRESETS.len()) as i32,
        ..item("mic.preset", ItemKind::Choice, "Preset", "A starting point; changing anything below makes it Custom.")
    });

    let stage = |id: &str, title: &str, desc: &str, on: bool| toggle(id, title, desc, on);
    let sliders = |items: &mut Vec<SettingItem>, prefix: &str, on: bool| {
        for spec in SLIDERS.iter().filter(|s| s.0.starts_with(prefix)) {
            items.push(slider_item(c, *spec, on));
        }
    };
    items.push(stage(
        "mic.hp.on",
        "High-pass filter",
        "Cuts everything below the cutoff \u{2014} there's almost no voice down there, just rumble.",
        c.highpass.on,
    ));
    sliders(&mut items, "mic.hp.", c.highpass.on);
    items.push(stage(
        "mic.exp.on",
        "Downward expander",
        "When you go quiet it turns the sound down further, so fans, keyboard and breathing \
         between your words fade.",
        c.expander.on,
    ));
    sliders(&mut items, "mic.exp.", c.expander.on);
    items.push(stage(
        "mic.ess.on",
        "De-esser",
        "Turns down the sharp hiss of S sounds when it gets too loud.",
        c.deesser.on,
    ));
    sliders(&mut items, "mic.ess.", c.deesser.on);
    items.push(stage(
        "mic.eq.on",
        "EQ",
        "Shapes the tone. The presence boost around 3.5 kHz is what makes words clear.",
        c.eq.on,
    ));
    sliders(&mut items, "mic.eq.", c.eq.on);
    items.push(stage(
        "mic.comp.on",
        "Compressor",
        "Lowers your loudest words, then raises your whole voice: a steadier level that sits \
         in front of game and music audio.",
        c.compressor.on,
    ));
    sliders(&mut items, "mic.comp.", c.compressor.on);
    items.push(stage(
        "mic.lim.on",
        "Limiter",
        "A ceiling your voice never goes above, so laughing or shouting doesn't distort.",
        c.limiter.on,
    ));
    items.push(slider_item(c, LIMITER_SLIDER, c.limiter.on));

    Page { title: "Microphone", icon: "\u{E720}", items }
}

pub fn pages(settings: &Settings, monitors: &[Monitor], audio: &AudioDevices, view: &View) -> Vec<Page> {
    let multi_monitor = monitors.len() > 1;
    let monitor_labels: Vec<String> = monitors.iter().map(|m| m.label()).collect();

    // --- Taskbar ---
    let mut taskbar_move = toggle(
        "taskbar.move",
        "Move the taskbar to another display",
        "Shows the primary taskbar (tray, clock, Start, search) on the display you pick, \
         without changing which display is primary for everything else.",
        settings.taskbar.move_to_secondary,
    );
    if !multi_monitor {
        taskbar_move.enabled = false;
        taskbar_move.badge = "Needs a second display".into();
    }

    let mut monitor_choice = SettingItem {
        enabled: multi_monitor && settings.taskbar.move_to_secondary,
        choices: choices(&monitor_labels),
        current: selected_monitor_index(settings, monitors) as i32,
        ..item("taskbar.monitor", ItemKind::Choice, "Display for the taskbar", "")
    };
    if !multi_monitor {
        monitor_choice.current = 0;
    }

    let taskbar = Page {
        title: "Taskbar",
        icon: "\u{E7F4}",
        items: vec![header("Secondary display"), taskbar_move, monitor_choice],
    };

    // --- Context menu ---
    let context = Page {
        title: "Context menu",
        icon: "\u{E8FD}",
        items: vec![
            header("Windows 11 menu"),
            toggle(
                "ctx.classic",
                "Use the classic context menu",
                "Brings back the Windows 10 right-click menu in place of the compact \
                 Windows 11 one. Explorer restarts to apply this.",
                settings.context_menu.classic,
            ),
            header("Extra items"),
            toggle(
                "ctx.copypath",
                "Add \u{201C}Copy as path\u{201D}",
                "Adds Copy as path to files and folders so you don't have to hold Shift. \
                 Shown in the classic menu.",
                settings.context_menu.copy_as_path,
            ),
            toggle(
                "ctx.zip",
                "Add \u{201C}Compress to ZIP file\u{201D}",
                "Adds the Windows 11 ZIP command to the classic menu.",
                settings.context_menu.compress_zip,
            ),
        ],
    };

    // --- Displays / HDR ---
    let hdr_supported = monitors.iter().filter(|m| m.hdr.supported).count();
    let mut hdr_toggle = toggle(
        "hdr.menu",
        "Add an HDR toggle to the desktop menu",
        "Right-click the desktop to turn HDR on or off for that display. Displays that \
         don't support HDR show a disabled entry.",
        settings.hdr.menu_entry,
    );
    hdr_toggle.badge = match hdr_supported {
        0 => "No HDR displays detected".into(),
        n => format!("{n} of {} displays support HDR", monitors.len()).into(),
    };

    let displays = Page {
        title: "Displays & HDR",
        icon: "\u{E7F8}",
        items: vec![header("HDR"), hdr_toggle],
    };

    // --- Presence ---
    let interval_labels: Vec<String> = crate::keepactive::INTERVALS.iter().map(|&(_, l)| l.to_string()).collect();
    let presence = Page {
        title: "Presence",
        icon: "\u{E823}",
        items: vec![
            header("Away status"),
            toggle(
                "presence.keep",
                "Keep me active",
                "Stops Slack, Teams and similar apps from showing you as away by tapping the \
                 unused F14 key whenever you've been idle for a while. This also keeps the \
                 screen from locking or turning off.",
                settings.presence.keep_active,
            ),
            SettingItem {
                enabled: settings.presence.keep_active,
                choices: choices(&interval_labels),
                current: crate::keepactive::interval_index(settings.presence.interval_secs) as i32,
                ..item("presence.interval", ItemKind::Choice, "Press after being idle for", "")
            },
        ],
    };

    // --- Updates ---
    let updates = Page {
        title: "Updates",
        icon: "\u{E895}",
        items: vec![
            header("Automatic updates"),
            toggle(
                "updates.auto",
                "Check for updates automatically",
                "Checks GitHub Releases on startup and installs new versions after verifying \
                 their checksum.",
                settings.updates.auto_check,
            ),
            SettingItem { action: "Check now".into(), ..item("updates.check", ItemKind::Button, "Check for updates", "") },
        ],
    };

    // --- General ---
    let general = Page {
        title: "General",
        icon: "\u{E713}",
        items: vec![
            header("Startup"),
            toggle(
                "general.startup",
                "Start Wutils with Windows",
                "Runs Wutils at sign-in so your settings are reapplied automatically.",
                settings.general.start_with_windows,
            ),
            toggle(
                "general.minimized",
                "Start minimized to the tray",
                "Starts without opening this window.",
                settings.general.start_minimized,
            ),
        ],
    };

    vec![
        taskbar,
        context,
        displays,
        sound_page(settings, audio, view),
        mic_page(settings, audio, view),
        presence,
        updates,
        general,
    ]
}

/// Cards for one page.
pub fn page_items(pages: &[Page], index: usize) -> ModelRc<SettingItem> {
    let items = pages.get(index).map(|p| p.items.clone()).unwrap_or_default();
    ModelRc::new(VecModel::from(items))
}

/// Cards across all pages matching `query`, each tagged with its page title.
pub fn search_items(pages: &[Page], query: &str) -> ModelRc<SettingItem> {
    let q = query.to_lowercase();
    let mut out = Vec::new();
    for page in pages {
        for it in &page.items {
            if matches!(it.kind, ItemKind::Header) {
                continue;
            }
            let hit = it.title.to_lowercase().contains(&q) || it.description.to_lowercase().contains(&q);
            if hit {
                out.push(SettingItem { page: page.title.into(), ..it.clone() });
            }
        }
    }
    ModelRc::new(VecModel::from(out))
}

/// Sidebar entries.
pub fn nav(pages: &[Page]) -> ModelRc<NavPage> {
    let v: Vec<NavPage> = pages.iter().map(|p| NavPage { title: p.title.into(), icon: p.icon.into() }).collect();
    ModelRc::new(VecModel::from(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str) -> Device {
        Device { id: id.into(), name: name.into(), adapter: String::new() }
    }

    #[test]
    fn device_pickers() {
        let devices = [dev("a", "Speakers"), dev("b", "Headset")];
        let none = DeviceRef::default();
        let (labels, current) = device_choices(&devices, &none, Some(DONT_CHANGE), None);
        assert_eq!(labels.len(), 3);
        assert_eq!(current, 0);
        assert_eq!(device_at(&devices, &none, true, 0), none);
        assert_eq!(device_at(&devices, &none, true, 2).id, "b");

        // A saved device that's unplugged stays selectable and selected.
        let gone = DeviceRef { id: "z".into(), name: "USB Mic".into() };
        let (labels, current) = device_choices(&devices, &gone, Some(DONT_CHANGE), None);
        assert_eq!(labels.last().unwrap(), "USB Mic (not connected)");
        assert_eq!(current, 3);
        assert_eq!(device_at(&devices, &gone, true, 3), gone);

        // Without a lead entry, the fallback is preselected.
        let (_, current) = device_choices(&devices, &none, None, Some(&devices[1]));
        assert_eq!(current, 1);
        assert_eq!(device_at(&devices, &none, false, 1).id, "b");
    }

    #[test]
    fn every_slider_has_a_parameter() {
        let mut c = ChainParams::default();
        for spec in SLIDERS.iter().chain([&LIMITER_SLIDER]) {
            assert!(chain_value(&mut c, spec.0).is_some(), "{}", spec.0);
        }
        assert_eq!(snap("mic.eq.presence.freq", 3504.0), 3500.0);
        assert_eq!(snap("mic.hp.freq", 99.6), 100.0);
        assert_eq!(snap("mic.comp.ratio", 3.2), 3.0);
        assert_eq!(snap("mic.lim.ceiling", 0.7), 0.0);
    }
}
