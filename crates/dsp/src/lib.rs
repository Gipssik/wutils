//! The mic enhancer's voice chain, in the order radio stations use:
//! high-pass → downward expander → de-esser → EQ → compressor → limiter.
//!
//! Shared by the app (settings, UI, tests) and `wutils_apo.dll`, which runs it
//! inside the Windows audio engine (`audiodg.exe`) on the microphone itself.
//! That's a real-time thread: after [`Chain::new`] (which allocates the
//! limiter's buffers) nothing here allocates, locks, does I/O or panics.
//! Parameters can change while audio runs ([`Chain::set_params`] keeps the
//! filter state, so there's no click). One `Chain` processes one channel.

use serde::{Deserialize, Serialize};

// --- Parameters (persisted in settings.toml) ---

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ChainParams {
    pub highpass: HighPassParams,
    pub expander: ExpanderParams,
    pub deesser: DeEsserParams,
    pub eq: EqParams,
    pub compressor: CompressorParams,
    pub limiter: LimiterParams,
}

/// Cuts rumble (desk thumps, traffic, fans) below `freq`. 24 dB/octave.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct HighPassParams {
    pub on: bool,
    pub freq: f32,
}

/// Turns the signal down further once it falls below `threshold` (dBFS): the
/// gaps between words, keyboard, fan and breathing get quieter.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ExpanderParams {
    pub on: bool,
    pub threshold: f32,
    /// 1:N below the threshold.
    pub ratio: f32,
}

/// Turns down only the hiss band (from `freq` up) when it gets louder than
/// `threshold`, by at most `reduction` dB.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct DeEsserParams {
    pub on: bool,
    pub freq: f32,
    pub threshold: f32,
    pub reduction: f32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub freq: f32,
    pub gain: f32,
}

/// Four fixed-shape bands: a low bell for warmth, a bell to clear out mud, the
/// presence bell (the ~3.5 kHz "clarity" boost) and a high shelf for air.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct EqParams {
    pub on: bool,
    pub low: Band,
    pub mud: Band,
    pub presence: Band,
    pub air: Band,
}

/// Evens out the level: above `threshold` the signal rises 1/`ratio` as fast,
/// then `makeup` dB raises everything back up.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CompressorParams {
    pub on: bool,
    pub threshold: f32,
    pub ratio: f32,
    pub makeup: f32,
}

/// A hard ceiling (dBFS) the output never goes above.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LimiterParams {
    pub on: bool,
    pub ceiling: f32,
}

pub type PresetFn = fn() -> ChainParams;

/// Built-in starting points. The first one is the default.
pub const PRESETS: [(&str, PresetFn); 3] =
    [("Radio voice", preset_radio), ("Natural", preset_natural), ("Noisy room", preset_noisy)];

/// The chain from the reference video: HPF 100 Hz, expander −50 dB, de-esser,
/// +2.5 dB at 3.5 kHz, compressor −24 dB 3:1 +2 dB, limiter −1 dB.
pub fn preset_radio() -> ChainParams {
    ChainParams {
        highpass: HighPassParams { on: true, freq: 100.0 },
        expander: ExpanderParams { on: true, threshold: -50.0, ratio: 3.0 },
        deesser: DeEsserParams { on: true, freq: 6000.0, threshold: -30.0, reduction: 6.0 },
        eq: EqParams {
            on: true,
            low: Band { freq: 150.0, gain: 2.0 },
            mud: Band { freq: 400.0, gain: -2.0 },
            presence: Band { freq: 3500.0, gain: 2.5 },
            air: Band { freq: 10000.0, gain: 2.0 },
        },
        compressor: CompressorParams { on: true, threshold: -24.0, ratio: 3.0, makeup: 2.0 },
        limiter: LimiterParams { on: true, ceiling: -1.0 },
    }
}

fn preset_natural() -> ChainParams {
    let mut p = preset_radio();
    p.highpass.freq = 80.0;
    p.expander = ExpanderParams { on: true, threshold: -55.0, ratio: 2.0 };
    p.deesser = DeEsserParams { on: true, freq: 6500.0, threshold: -25.0, reduction: 4.0 };
    p.eq.low.gain = 0.0;
    p.eq.mud.gain = -1.0;
    p.eq.presence.gain = 1.5;
    p.eq.air.gain = 1.0;
    p.compressor = CompressorParams { on: true, threshold: -20.0, ratio: 2.0, makeup: 1.0 };
    p
}

fn preset_noisy() -> ChainParams {
    let mut p = preset_radio();
    p.highpass.freq = 120.0;
    p.expander = ExpanderParams { on: true, threshold: -42.0, ratio: 4.0 };
    p
}

/// Index into [`PRESETS`] of the preset `params` equal, if any.
pub fn preset_index(params: &ChainParams) -> Option<usize> {
    PRESETS.iter().position(|(_, make)| make() == *params)
}

impl Default for ChainParams {
    fn default() -> Self {
        preset_radio()
    }
}

// Field-level defaults so a settings file with a partial table still loads.
impl Default for HighPassParams {
    fn default() -> Self {
        preset_radio().highpass
    }
}
impl Default for ExpanderParams {
    fn default() -> Self {
        preset_radio().expander
    }
}
impl Default for DeEsserParams {
    fn default() -> Self {
        preset_radio().deesser
    }
}
impl Default for EqParams {
    fn default() -> Self {
        preset_radio().eq
    }
}
impl Default for CompressorParams {
    fn default() -> Self {
        preset_radio().compressor
    }
}
impl Default for LimiterParams {
    fn default() -> Self {
        preset_radio().limiter
    }
}

// --- Helpers ---

fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn lin_to_db(x: f32) -> f32 {
    20.0 * x.max(1e-9).log10()
}

/// One-pole smoothing coefficient for a time constant of `ms`.
fn coef(ms: f32, sr: f32) -> f32 {
    (-1.0 / (ms * 0.001 * sr)).exp()
}

/// Moves `state` toward `target`, with separate coefficients for rising and falling.
fn follow(state: f32, target: f32, rise: f32, fall: f32) -> f32 {
    let c = if target > state { rise } else { fall };
    target + (state - target) * c
}

// --- Biquad (RBJ cookbook, transposed direct form II) ---

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// Sets new coefficients, keeping the state (no click on parameter changes).
    fn set(&mut self, [b0, b1, b2, a0, a1, a2]: [f32; 6]) {
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = a1 / a0;
        self.a2 = a2 / a0;
    }

    fn clamp_freq(f: f32, sr: f32) -> f32 {
        f.clamp(10.0, sr * 0.45)
    }

    fn highpass(f: f32, q: f32, sr: f32) -> [f32; 6] {
        let w = 2.0 * std::f32::consts::PI * Self::clamp_freq(f, sr) / sr;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha]
    }

    fn lowpass(f: f32, q: f32, sr: f32) -> [f32; 6] {
        let w = 2.0 * std::f32::consts::PI * Self::clamp_freq(f, sr) / sr;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha]
    }

    fn peaking(f: f32, q: f32, gain_db: f32, sr: f32) -> [f32; 6] {
        let a = 10f32.powf(gain_db / 40.0);
        let w = 2.0 * std::f32::consts::PI * Self::clamp_freq(f, sr) / sr;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a]
    }

    /// High shelf with slope 1.
    fn high_shelf(f: f32, gain_db: f32, sr: f32) -> [f32; 6] {
        let a = 10f32.powf(gain_db / 40.0);
        let w = 2.0 * std::f32::consts::PI * Self::clamp_freq(f, sr) / sr;
        let (sin, cos) = w.sin_cos();
        let k = 2.0 * a.sqrt() * (sin / 2.0 * std::f32::consts::SQRT_2);
        [
            a * ((a + 1.0) + (a - 1.0) * cos + k),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - k),
            (a + 1.0) - (a - 1.0) * cos + k,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - k,
        ]
    }
}

// --- Stages ---

/// 4th-order Butterworth high-pass: two biquads with the Butterworth Qs.
#[derive(Default)]
struct HighPass {
    stages: [Biquad; 2],
}

impl HighPass {
    fn set(&mut self, p: &HighPassParams, sr: f32) {
        self.stages[0].set(Biquad::highpass(p.freq, 0.541_196_1, sr));
        self.stages[1].set(Biquad::highpass(p.freq, 1.306_563, sr));
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.stages[0].process(x);
        self.stages[1].process(y)
    }
}

struct Expander {
    threshold: f32,
    ratio: f32,
    env: f32,
    gain_db: f32,
    hold: u32,
}

impl Expander {
    /// The most it ever turns the signal down.
    const RANGE_DB: f32 = 40.0;
    /// Stays open this long after the level drops, so word endings aren't chopped.
    const HOLD_MS: f32 = 80.0;

    fn new() -> Self {
        Self { threshold: -50.0, ratio: 3.0, env: 0.0, gain_db: 0.0, hold: 0 }
    }

    fn set(&mut self, p: &ExpanderParams) {
        self.threshold = p.threshold;
        self.ratio = p.ratio.max(1.0);
    }

    fn process(&mut self, x: f32, k: &Coefs) -> f32 {
        self.env = follow(self.env, x.abs(), k.env_attack, k.env_release);
        let level = lin_to_db(self.env);
        let target = if level >= self.threshold {
            self.hold = k.hold_samples;
            0.0
        } else if self.hold > 0 {
            self.hold -= 1;
            0.0
        } else {
            ((level - self.threshold) * (self.ratio - 1.0)).max(-Self::RANGE_DB)
        };
        // Opens fast (rising gain), closes gently.
        self.gain_db = follow(self.gain_db, target, k.gate_open, k.gate_close);
        x * db_to_lin(self.gain_db)
    }
}

/// Split-band de-esser on a 4th-order Linkwitz–Riley crossover: the low and
/// high bands sum back to a flat (all-pass) signal, and only the high band is
/// turned down, so the body of the voice is untouched.
struct DeEsser {
    low: [Biquad; 2],
    high: [Biquad; 2],
    threshold: f32,
    reduction: f32,
    env: f32,
    gain_db: f32,
}

impl DeEsser {
    /// Above the threshold the hiss band is compressed at this ratio.
    const RATIO: f32 = 4.0;

    fn new() -> Self {
        Self {
            low: [Biquad::default(); 2],
            high: [Biquad::default(); 2],
            threshold: -30.0,
            reduction: 6.0,
            env: 0.0,
            gain_db: 0.0,
        }
    }

    fn set(&mut self, p: &DeEsserParams, sr: f32) {
        let q = std::f32::consts::FRAC_1_SQRT_2;
        for b in &mut self.low {
            b.set(Biquad::lowpass(p.freq, q, sr));
        }
        for b in &mut self.high {
            b.set(Biquad::highpass(p.freq, q, sr));
        }
        self.threshold = p.threshold;
        self.reduction = p.reduction.max(0.0);
    }

    fn process(&mut self, x: f32, k: &Coefs) -> f32 {
        let low = self.low.iter_mut().fold(x, |y, b| b.process(y));
        let high = self.high.iter_mut().fold(x, |y, b| b.process(y));
        self.env = follow(self.env, high.abs(), k.ess_attack, k.ess_release);
        let over = lin_to_db(self.env) - self.threshold;
        let target = if over > 0.0 { -(over * (1.0 - 1.0 / Self::RATIO)).min(self.reduction) } else { 0.0 };
        // `follow` rises with the first coefficient: release when the gain comes back up.
        self.gain_db = follow(self.gain_db, target, k.ess_release, k.ess_attack);
        low + high * db_to_lin(self.gain_db)
    }
}

#[derive(Default)]
struct Eq {
    bands: [Biquad; 4],
}

impl Eq {
    fn set(&mut self, p: &EqParams, sr: f32) {
        self.bands[0].set(Biquad::peaking(p.low.freq, 0.9, p.low.gain, sr));
        self.bands[1].set(Biquad::peaking(p.mud.freq, 1.2, p.mud.gain, sr));
        self.bands[2].set(Biquad::peaking(p.presence.freq, 1.0, p.presence.gain, sr));
        self.bands[3].set(Biquad::high_shelf(p.air.freq, p.air.gain, sr));
    }

    fn process(&mut self, x: f32) -> f32 {
        self.bands.iter_mut().fold(x, |y, b| b.process(y))
    }
}

struct Compressor {
    threshold: f32,
    ratio: f32,
    makeup: f32,
    gr_db: f32,
}

impl Compressor {
    const KNEE_DB: f32 = 6.0;

    fn new() -> Self {
        Self { threshold: -24.0, ratio: 3.0, makeup: 0.0, gr_db: 0.0 }
    }

    fn set(&mut self, p: &CompressorParams) {
        self.threshold = p.threshold;
        self.ratio = p.ratio.max(1.0);
        self.makeup = p.makeup;
    }

    /// Static curve with a soft knee: the gain change (≤ 0 dB) for input level `x` dB.
    fn curve(&self, x: f32) -> f32 {
        let (t, r, w) = (self.threshold, self.ratio, Self::KNEE_DB);
        let d = x - t;
        let y = if 2.0 * d < -w {
            x
        } else if 2.0 * d.abs() <= w {
            x + (1.0 / r - 1.0) * (d + w / 2.0).powi(2) / (2.0 * w)
        } else {
            t + d / r
        };
        y - x
    }

    fn process(&mut self, x: f32, k: &Coefs) -> f32 {
        let target = self.curve(lin_to_db(x.abs()));
        // Gain reduction is negative: falling = attack, rising = release.
        self.gr_db = follow(self.gr_db, target, k.comp_release, k.comp_attack);
        x * db_to_lin(self.gr_db + self.makeup)
    }
}

/// Look-ahead peak limiter. The gain each sample needs is held at its minimum
/// over the look-ahead window, released slowly, then averaged over the same
/// window; the audio is delayed to match, so the gain is already down when the
/// peak arrives (no overshoot, no hard clipping).
struct Limiter {
    ceiling: f32,
    delay: Vec<f32>,
    pos: usize,
    /// Monotonic queue of (sample index, required gain) for the sliding minimum.
    minq: std::collections::VecDeque<(u64, f32)>,
    avg: Vec<f32>,
    avg_sum: f64,
    n: u64,
    gain: f32,
}

/// Frames the chain delays its output by while the limiter is on.
pub const LIMITER_LATENCY_FRAMES: u32 = Limiter::LOOKAHEAD as u32 - 1;

impl Limiter {
    /// About 1.3 ms at 48 kHz.
    const LOOKAHEAD: usize = 64;

    fn new() -> Self {
        Self {
            ceiling: db_to_lin(-1.0),
            delay: vec![0.0; Self::LOOKAHEAD],
            pos: 0,
            minq: std::collections::VecDeque::with_capacity(Self::LOOKAHEAD + 1),
            avg: vec![1.0; Self::LOOKAHEAD],
            avg_sum: Self::LOOKAHEAD as f64,
            n: 0,
            gain: 1.0,
        }
    }

    fn set(&mut self, p: &LimiterParams) {
        self.ceiling = db_to_lin(p.ceiling.min(0.0));
    }

    fn process(&mut self, x: f32, k: &Coefs) -> f32 {
        let l = Self::LOOKAHEAD;
        let need = if x.abs() > self.ceiling { self.ceiling / x.abs() } else { 1.0 };

        // Sliding minimum of `need` over the last L samples.
        while self.minq.back().is_some_and(|&(_, g)| g >= need) {
            self.minq.pop_back();
        }
        self.minq.push_back((self.n, need));
        while self.minq.front().is_some_and(|&(i, _)| i + (l as u64) <= self.n) {
            self.minq.pop_front();
        }
        let held = self.minq.front().map_or(1.0, |&(_, g)| g);

        // Instant attack, slow release.
        self.gain = if held < self.gain { held } else { held + (self.gain - held) * k.lim_release };

        // Moving average over L of the gain.
        let slot = (self.n % l as u64) as usize;
        self.avg_sum += f64::from(self.gain) - f64::from(self.avg[slot]);
        self.avg[slot] = self.gain;
        let smooth = (self.avg_sum / l as f64) as f32;
        self.n += 1;

        // Output the sample from L − 1 samples ago.
        self.delay[self.pos] = x;
        self.pos = (self.pos + 1) % l;
        let delayed = self.delay[self.pos];
        (delayed * smooth).clamp(-self.ceiling, self.ceiling)
    }
}

/// Time constants, computed once.
struct Coefs {
    env_attack: f32,
    env_release: f32,
    gate_open: f32,
    gate_close: f32,
    hold_samples: u32,
    ess_attack: f32,
    ess_release: f32,
    comp_attack: f32,
    comp_release: f32,
    lim_release: f32,
}

impl Coefs {
    fn new(sr: f32) -> Self {
        Self {
            env_attack: coef(1.0, sr),
            env_release: coef(50.0, sr),
            gate_open: coef(2.0, sr),
            gate_close: coef(120.0, sr),
            hold_samples: (Expander::HOLD_MS * 0.001 * sr) as u32,
            ess_attack: coef(0.5, sr),
            ess_release: coef(40.0, sr),
            comp_attack: coef(5.0, sr),
            comp_release: coef(120.0, sr),
            lim_release: coef(60.0, sr),
        }
    }
}

/// The full chain. Disabled stages are skipped.
pub struct Chain {
    params: ChainParams,
    sr: f32,
    k: Coefs,
    highpass: HighPass,
    expander: Expander,
    deesser: DeEsser,
    eq: Eq,
    compressor: Compressor,
    limiter: Limiter,
}

impl Chain {
    /// A chain for one channel at `sample_rate` Hz. Allocates (call it off the
    /// real-time thread).
    pub fn new(params: &ChainParams, sample_rate: f32) -> Self {
        let sr = if sample_rate.is_finite() && sample_rate >= 8000.0 { sample_rate } else { 48_000.0 };
        let mut chain = Self {
            params: params.clone(),
            sr,
            k: Coefs::new(sr),
            highpass: HighPass::default(),
            expander: Expander::new(),
            deesser: DeEsser::new(),
            eq: Eq::default(),
            compressor: Compressor::new(),
            limiter: Limiter::new(),
        };
        chain.set_params(params);
        chain
    }

    pub fn set_params(&mut self, p: &ChainParams) {
        self.params = p.clone();
        let sr = self.sr;
        self.highpass.set(&p.highpass, sr);
        self.expander.set(&p.expander);
        self.deesser.set(&p.deesser, sr);
        self.eq.set(&p.eq, sr);
        self.compressor.set(&p.compressor);
        self.limiter.set(&p.limiter);
    }

    /// Processes one sample.
    #[inline]
    pub fn process_sample(&mut self, mut x: f32) -> f32 {
        let p = &self.params;
        let k = &self.k;
        if p.highpass.on {
            x = self.highpass.process(x);
        }
        if p.expander.on {
            x = self.expander.process(x, k);
        }
        if p.deesser.on {
            x = self.deesser.process(x, k);
        }
        if p.eq.on {
            x = self.eq.process(x);
        }
        if p.compressor.on {
            x = self.compressor.process(x, k);
        }
        if p.limiter.on {
            x = self.limiter.process(x, k);
        }
        // Never hand the engine NaN/inf, whatever the parameters.
        if x.is_finite() { x } else { 0.0 }
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            *s = self.process_sample(*s);
        }
    }
}

/// The APO's config file (`%ProgramData%\Wutils\apo.cfg`): a fixed binary
/// layout the DLL can read without parsing or allocating. Little-endian `u32`s:
/// magic, version, then [`WORDS`] words — the on/off switch and every
/// parameter (`f32` bits, bools as 0/1).
pub mod wire {
    use super::*;

    pub const MAGIC: u32 = u32::from_le_bytes(*b"WAPO");
    pub const VERSION: u32 = 1;
    pub const WORDS: usize = 25;
    pub const BYTES: usize = 8 + WORDS * 4;

    pub fn to_words(enabled: bool, p: &ChainParams) -> [u32; WORDS] {
        let b = |v: bool| v as u32;
        let f = f32::to_bits;
        [
            b(enabled),
            b(p.highpass.on),
            f(p.highpass.freq),
            b(p.expander.on),
            f(p.expander.threshold),
            f(p.expander.ratio),
            b(p.deesser.on),
            f(p.deesser.freq),
            f(p.deesser.threshold),
            f(p.deesser.reduction),
            b(p.eq.on),
            f(p.eq.low.freq),
            f(p.eq.low.gain),
            f(p.eq.mud.freq),
            f(p.eq.mud.gain),
            f(p.eq.presence.freq),
            f(p.eq.presence.gain),
            f(p.eq.air.freq),
            f(p.eq.air.gain),
            b(p.compressor.on),
            f(p.compressor.threshold),
            f(p.compressor.ratio),
            f(p.compressor.makeup),
            b(p.limiter.on),
            f(p.limiter.ceiling),
        ]
    }

    /// Inverse of [`to_words`]. Non-finite numbers fall back to the defaults.
    pub fn from_words(w: &[u32; WORDS]) -> (bool, ChainParams) {
        let d = ChainParams::default();
        let b = |i: usize| w[i] != 0;
        let f = |i: usize, default: f32| {
            let v = f32::from_bits(w[i]);
            if v.is_finite() { v } else { default }
        };
        let params = ChainParams {
            highpass: HighPassParams { on: b(1), freq: f(2, d.highpass.freq) },
            expander: ExpanderParams { on: b(3), threshold: f(4, d.expander.threshold), ratio: f(5, d.expander.ratio) },
            deesser: DeEsserParams {
                on: b(6),
                freq: f(7, d.deesser.freq),
                threshold: f(8, d.deesser.threshold),
                reduction: f(9, d.deesser.reduction),
            },
            eq: EqParams {
                on: b(10),
                low: Band { freq: f(11, d.eq.low.freq), gain: f(12, d.eq.low.gain) },
                mud: Band { freq: f(13, d.eq.mud.freq), gain: f(14, d.eq.mud.gain) },
                presence: Band { freq: f(15, d.eq.presence.freq), gain: f(16, d.eq.presence.gain) },
                air: Band { freq: f(17, d.eq.air.freq), gain: f(18, d.eq.air.gain) },
            },
            compressor: CompressorParams {
                on: b(19),
                threshold: f(20, d.compressor.threshold),
                ratio: f(21, d.compressor.ratio),
                makeup: f(22, d.compressor.makeup),
            },
            limiter: LimiterParams { on: b(23), ceiling: f(24, d.limiter.ceiling) },
        };
        (b(0), params)
    }

    pub fn encode(enabled: bool, p: &ChainParams) -> Vec<u8> {
        let mut out = Vec::with_capacity(BYTES);
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&VERSION.to_le_bytes());
        for w in to_words(enabled, p) {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// The words of a config file, if it's one of ours.
    pub fn decode(bytes: &[u8]) -> Option<[u32; WORDS]> {
        if bytes.len() < BYTES {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes([bytes[i * 4], bytes[i * 4 + 1], bytes[i * 4 + 2], bytes[i * 4 + 3]]);
        if word(0) != MAGIC || word(1) != VERSION {
            return None;
        }
        let mut out = [0u32; WORDS];
        for (i, w) in out.iter_mut().enumerate() {
            *w = word(i + 2);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: f32 = 48_000.0;

    fn sine(freq: f32, amp: f32, secs: f32) -> Vec<f32> {
        let n = (secs * SAMPLE_RATE) as usize;
        (0..n).map(|i| amp * (2.0 * std::f32::consts::PI * freq * i as f32 / SAMPLE_RATE).sin()).collect()
    }

    /// Peak of the second half (after filters settle).
    fn tail_peak(buf: &[f32]) -> f32 {
        buf[buf.len() / 2..].iter().fold(0.0f32, |m, &x| m.max(x.abs()))
    }

    fn only(mut f: impl FnMut(&mut ChainParams)) -> ChainParams {
        let mut p = preset_radio();
        p.highpass.on = false;
        p.expander.on = false;
        p.deesser.on = false;
        p.eq.on = false;
        p.compressor.on = false;
        p.limiter.on = false;
        f(&mut p);
        p
    }

    #[test]
    fn highpass_cuts_rumble_keeps_voice() {
        let p = only(|p| p.highpass.on = true);
        let mut low = sine(30.0, 0.5, 1.0);
        let mut mid = sine(1000.0, 0.5, 1.0);
        Chain::new(&p, SAMPLE_RATE).process(&mut low);
        Chain::new(&p, SAMPLE_RATE).process(&mut mid);
        assert!(lin_to_db(tail_peak(&low) / 0.5) < -30.0);
        assert!((lin_to_db(tail_peak(&mid) / 0.5)).abs() < 0.5);
    }

    #[test]
    fn expander_quiets_noise_not_voice() {
        let p = only(|p| p.expander.on = true);
        let mut noise = sine(500.0, db_to_lin(-65.0), 1.0);
        let mut voice = sine(500.0, db_to_lin(-20.0), 1.0);
        Chain::new(&p, SAMPLE_RATE).process(&mut noise);
        Chain::new(&p, SAMPLE_RATE).process(&mut voice);
        assert!(lin_to_db(tail_peak(&noise)) < -85.0);
        assert!((lin_to_db(tail_peak(&voice)) + 20.0).abs() < 0.5);
    }

    #[test]
    fn deesser_tames_hiss_only() {
        let p = only(|p| p.deesser.on = true);
        let mut hiss = sine(8000.0, db_to_lin(-6.0), 1.0);
        let mut body = sine(300.0, db_to_lin(-6.0), 1.0);
        Chain::new(&p, SAMPLE_RATE).process(&mut hiss);
        Chain::new(&p, SAMPLE_RATE).process(&mut body);
        let hiss_change = lin_to_db(tail_peak(&hiss)) + 6.0;
        assert!(hiss_change < -4.0 && hiss_change > -6.5, "hiss change {hiss_change}");
        assert!((lin_to_db(tail_peak(&body)) + 6.0).abs() < 0.5);
    }

    #[test]
    fn eq_presence_boost() {
        let p = only(|p| p.eq = EqParams {
            on: true,
            low: Band { freq: 150.0, gain: 0.0 },
            mud: Band { freq: 400.0, gain: 0.0 },
            presence: Band { freq: 3500.0, gain: 2.5 },
            air: Band { freq: 10000.0, gain: 0.0 },
        });
        let mut x = sine(3500.0, 0.1, 1.0);
        Chain::new(&p, SAMPLE_RATE).process(&mut x);
        assert!((lin_to_db(tail_peak(&x) / 0.1) - 2.5).abs() < 0.2);
    }

    #[test]
    fn compressor_narrows_dynamics() {
        let p = only(|p| {
            p.compressor.on = true;
            p.compressor.makeup = 0.0;
        });
        let mut loud = sine(500.0, db_to_lin(-6.0), 1.0);
        let mut quiet = sine(500.0, db_to_lin(-40.0), 1.0);
        Chain::new(&p, SAMPLE_RATE).process(&mut loud);
        Chain::new(&p, SAMPLE_RATE).process(&mut quiet);
        // −6 dB is 18 dB over −24 at 3:1 → about −12 below the input.
        let loud_out = lin_to_db(tail_peak(&loud));
        assert!(loud_out < -14.0 && loud_out > -22.0, "loud {loud_out}");
        assert!((lin_to_db(tail_peak(&quiet)) + 40.0).abs() < 0.5);
    }

    #[test]
    fn limiter_holds_the_ceiling() {
        let p = only(|p| p.limiter.on = true);
        let mut x = sine(200.0, 2.0, 0.5);
        x[1000] = 8.0; // a sudden spike
        Chain::new(&p, SAMPLE_RATE).process(&mut x);
        let ceiling = db_to_lin(-1.0);
        assert!(x.iter().all(|s| s.abs() <= ceiling + 1e-6));
    }

    #[test]
    fn full_chain_is_finite_and_bounded() {
        let mut x: Vec<f32> = sine(220.0, 0.9, 1.0).iter().zip(sine(7000.0, 0.3, 1.0)).map(|(a, b)| a + b).collect();
        Chain::new(&preset_radio(), SAMPLE_RATE).process(&mut x);
        assert!(x.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn wire_round_trip() {
        let mut p = preset_radio();
        p.eq.air.gain = -3.5;
        p.deesser.on = false;
        let bytes = wire::encode(true, &p);
        assert_eq!(bytes.len(), wire::BYTES);
        let (enabled, back) = wire::from_words(&wire::decode(&bytes).unwrap());
        assert!(enabled);
        assert_eq!(back, p);
        assert!(wire::decode(&bytes[..10]).is_none());
    }

    #[test]
    fn other_sample_rates() {
        for sr in [44_100.0, 96_000.0] {
            let mut x: Vec<f32> = (0..sr as usize).map(|i| (i as f32 * 0.05).sin()).collect();
            Chain::new(&preset_radio(), sr).process(&mut x);
            assert!(x.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        }
    }

    #[test]
    fn presets_are_recognized() {
        assert_eq!(preset_index(&ChainParams::default()), Some(0));
        let mut p = ChainParams::default();
        p.limiter.ceiling = -3.0;
        assert_eq!(preset_index(&p), None);
    }
}
