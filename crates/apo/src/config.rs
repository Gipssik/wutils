//! The APO's view of `apo.cfg`: a watcher thread re-reads it when it changes
//! and publishes the words through a seqlock, so the real-time thread can take
//! a consistent snapshot with plain atomic loads (no lock, no allocation).

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::time::{Duration, SystemTime};

use wutils_dsp::ChainParams;
use wutils_dsp::wire::{self, WORDS};

/// Even = stable, odd = being written. Starts at 0 with nothing loaded.
static SEQ: AtomicU32 = AtomicU32::new(0);
static LOADED: AtomicBool = AtomicBool::new(false);
static WORDS_: [AtomicU32; WORDS] = [const { AtomicU32::new(0) }; WORDS];
static STARTED: AtomicBool = AtomicBool::new(false);

const POLL: Duration = Duration::from_millis(40);

/// Real-time counters for the debug log: calls processed, calls passed through
/// untouched, silent calls, peak in / out (f32 bits). Kept only while
/// [`STATS_ON`]; the watcher logs and resets them about once a second.
pub static STATS: [AtomicU32; 5] = [const { AtomicU32::new(0) }; 5];
/// The debug log is on (the watcher re-checks `apo.debug` every second).
pub static STATS_ON: AtomicBool = AtomicBool::new(false);

pub fn watcher_started() -> bool {
    STARTED.load(Ordering::SeqCst)
}

/// Starts the polling thread once per process.
pub fn start_watcher() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    refresh_now();
    let spawned = std::thread::Builder::new().name("wutils-apo-config".into()).spawn(|| {
        let _ = std::panic::catch_unwind(watch);
    });
    if spawned.is_err() {
        STARTED.store(false, Ordering::SeqCst);
    }
}

fn watch() {
    let mut last = stamp();
    let mut ticks = 0u32;
    loop {
        std::thread::sleep(POLL);
        ticks += 1;
        if ticks.is_multiple_of(25) {
            let on = logging();
            STATS_ON.store(on, Ordering::Relaxed);
            if on {
                log_stats();
            }
        }
        let now = stamp();
        if now != last {
            last = now;
            refresh_now();
        }
    }
}

/// The file's modification time and length, to notice rewrites cheaply.
fn stamp() -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(wutils_core::apo::config_path()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Reads the file now and publishes it (if it's valid).
pub fn refresh_now() {
    let bytes = match std::fs::read(wutils_core::apo::config_path()) {
        Ok(bytes) => bytes,
        Err(e) => {
            log(&format!("can't read the config: {e}"));
            return;
        }
    };
    let Some(words) = wire::decode(&bytes) else {
        log("config file isn't valid");
        return;
    };
    publish(&words);
    log(&format!("config loaded (enhance {})", if words[0] != 0 { "on" } else { "off" }));
}

// Writers are serialized: the watcher thread, or `refresh_now` from a COM
// call, which may race the watcher — guard with a tiny spin flag.
static WRITING: AtomicBool = AtomicBool::new(false);

pub(crate) fn publish(words: &[u32; WORDS]) {
    if WRITING.swap(true, Ordering::Acquire) {
        return; // Another writer is publishing the same file right now.
    }
    let seq = SEQ.load(Ordering::Relaxed);
    SEQ.store(seq.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    for (slot, w) in WORDS_.iter().zip(words) {
        slot.store(*w, Ordering::Relaxed);
    }
    SEQ.store(seq.wrapping_add(2), Ordering::Release);
    LOADED.store(true, Ordering::Release);
    WRITING.store(false, Ordering::Release);
}

/// `(generation, enabled, params)` if a config has been loaded and isn't
/// being rewritten this instant. Real-time safe.
pub fn snapshot() -> Option<(u32, bool, ChainParams)> {
    if !LOADED.load(Ordering::Acquire) {
        return None;
    }
    let before = SEQ.load(Ordering::Acquire);
    if before % 2 == 1 {
        return None;
    }
    let mut words = [0u32; WORDS];
    for (w, slot) in words.iter_mut().zip(WORDS_.iter()) {
        *w = slot.load(Ordering::Relaxed);
    }
    fence(Ordering::Acquire);
    if SEQ.load(Ordering::Relaxed) != before {
        return None;
    }
    let (enabled, params) = wire::from_words(&words);
    Some((before, enabled, params))
}

/// Like [`snapshot`], but only when the generation differs from `seen`.
pub fn snapshot_if_changed(seen: u32) -> Option<(u32, bool, ChainParams)> {
    if SEQ.load(Ordering::Acquire) == seen {
        return None;
    }
    snapshot()
}

fn log_stats() {
    let st: Vec<u32> = STATS.iter().map(|a| a.swap(0, Ordering::Relaxed)).collect();
    if st[..3].iter().all(|&n| n == 0) {
        return;
    }
    let db = |bits: u32| 20.0 * f32::from_bits(bits).max(1e-7).log10();
    log(&format!(
        "last second: {} processed, {} passed through, {} silent, peak in {:.1} dB out {:.1} dB",
        st[0],
        st[1],
        st[2],
        db(st[3]),
        db(st[4])
    ));
}

/// Whether the debug log is on (`apo.debug` exists).
pub fn logging() -> bool {
    wutils_core::apo::debug_marker().exists()
}

/// Appends a line to `apo.log` while `apo.debug` exists. Not for the
/// real-time thread.
pub fn log(line: &str) {
    if !logging() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(wutils_core::apo::log_path()) {
        let _ = writeln!(f, "[pid {}] {line}", std::process::id());
    }
}
