//! bent-core: a circuit-bent noise engine.
//!
//! One contact per step: the top 4 bits pick one of sixteen broken circuits
//! (eight on the front of the board, eight on the back), the low 5 bits pick
//! where on that circuit it is touched. Everything runs sample by
//! sample with fixed-size buffers and no allocation, so the same code can later
//! run on a microcontroller.

#![no_std]

use libm::{expf, floorf, powf, roundf, sinf, tanhf};

/// A place on the board: circuit << 5 | point.
pub type Contact = u16;
/// Circuits on the board: 0..8 on the front, 8..16 on the back.
pub const CIRCUITS: usize = 16;
/// Touch points per circuit.
pub const POINTS: usize = 32;
/// Every contact on the board.
pub const CONTACTS: usize = CIRCUITS * POINTS;

pub const NAMES: [&str; CIRCUITS] = [
    // front
    "BYTEBEAT",
    "CHIRP",
    "SAMPLE+HOLD",
    "RING",
    "STUCK BUFFER",
    "FM SCREAM",
    "DEAD BATTERY",
    "SHORT CIRCUIT",
    // back
    "VOWEL BUZZ",
    "BROKEN STRING",
    "CHAOS",
    "LFSR NOISE",
    "TOY ORGAN",
    "SIREN",
    "BENT KICK",
    "METAL",
];

/// Which circuit a contact is on.
#[inline]
pub fn circuit_of(c: Contact) -> usize {
    (c as usize >> 5) % CIRCUITS
}

pub const KNOB_NAMES: [&str; 6] = [
    "CLOCK",
    "PITCH WIRE",
    "BIT ROT",
    "SAMPLE STARVE",
    "FEEDBACK LOOP",
    "STUTTER",
];

pub const DEFAULT_KNOBS: [u8; 6] = [40, 50, 35, 20, 30, 15];

/// Longest loop, in steps.
pub const MAX_STEPS: usize = 64;
/// How many keys / notes can be held at once.
pub const MAX_HELD: usize = 16;

const VBUF: usize = 4096; // stuck buffer + comb line (13.75 Hz at 48 kHz fits)
const STUT: usize = 8192; // stutter slice
const DLINE: usize = 32768; // feedback delay line
const TAU: f32 = 6.283_185_5;
use core::f32::consts::PI;

/// Vowel formants (F1, F2) in Hz: a, e, i, o, u.
const VOWELS: [(f32, f32); 5] = [(800.0, 1200.0), (400.0, 2000.0), (280.0, 2300.0), (450.0, 800.0), (325.0, 700.0)];
/// Inharmonic square ratios, like an analog cymbal.
const METAL: [f32; 6] = [1.0, 1.4471, 1.6170, 1.9265, 2.5028, 2.6637];

/* ---------------------------------------------------------------- PRNG */

/// xorshift32: tiny, fast, deterministic.
#[derive(Clone, Copy)]
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Self {
        Rng(if seed == 0 { 0x9e37_79b9 } else { seed })
    }
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        let mut s = self.0;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.0 = s;
        s
    }
    /// 0.0 ..< 1.0
    #[inline]
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / 16_777_216.0
    }
    #[inline]
    fn bi(&mut self) -> f32 {
        self.next_f32() * 2.0 - 1.0
    }
}

/* ---------------------------------------------------------------- knobs */

/// What the six bend points mean, at a given sample rate.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub step_ms: f32,
    pub step_len: u32,
    pub pitch: f32,
    pub bits: u32,
    pub hold: u32,
    pub fb: f32,
    pub stut: f32,
}

pub fn params(k: &[f32; 6], sr: f32) -> Params {
    let step_ms = 45.0 * powf(9.0, (100.0 - k[0]) / 100.0); // 45..405 ms
    Params {
        step_ms,
        step_len: ((sr * step_ms / 1000.0) as u32).max(64),
        pitch: powf(2.0, (k[1] - 50.0) / 25.0), // 1/4x..4x
        bits: (roundf(16.0 - k[2] * 0.15) as i32).clamp(1, 16) as u32,
        hold: (roundf(powf(48.0, k[3] / 100.0)) as u32).max(1), // 1..48 samples
        fb: k[4] / 100.0 * 0.93,
        stut: k[5] / 100.0,
    }
}

/* ---------------------------------------------------------------- voices */

#[inline]
fn sq(x: f32) -> f32 {
    if x - floorf(x) < 0.5 {
        1.0
    } else {
        -1.0
    }
}

#[inline]
fn wrap(x: f32) -> f32 {
    x - floorf(x)
}

/// Triangle, -1..1.
#[inline]
fn tri(x: f32) -> f32 {
    4.0 * (wrap(x) - 0.5).abs() - 1.0
}

/// One Chamberlin state-variable band-pass step. `z` is (low, band).
#[inline]
fn svf_band(z: &mut [f32], x: f32, fc: f32, sr: f32, q: f32) -> f32 {
    let c = (2.0 * sinf(PI * fc / sr)).min(1.0);
    z[0] += c * z[1];
    let high = x - z[0] - q * z[1];
    z[1] += c * high;
    z[1]
}

/// One broken circuit being touched. Lives for one step.
pub struct Voice {
    active: bool,
    kind: u8,
    point: u8,
    sr: f32,
    i: u32,
    len: u32,
    gain: f32,
    f: f32,
    ph: f32,
    ph2: f32,
    val: f32,
    cnt: u32,
    mute: u32,
    bl: usize,
    reroll: u32,
    ratio: f32,
    dens: f32,
    phs: [f32; 6],
    z: [f32; 4],
    lfsr: u32,
    buf: [f32; VBUF],
    stut_slice: u32,
    stut: [f32; STUT],
}

impl Voice {
    pub const fn new() -> Self {
        Voice {
            active: false,
            kind: 0,
            point: 0,
            sr: 48_000.0,
            i: 0,
            len: 1,
            gain: 1.0,
            f: 55.0,
            ph: 0.0,
            ph2: 0.0,
            val: 0.0,
            cnt: 0,
            mute: 0,
            bl: 8,
            reroll: 1,
            ratio: 1.0,
            dens: 0.0,
            phs: [0.0; 6],
            z: [0.0; 4],
            lfsr: 1,
            buf: [0.0; VBUF],
            stut_slice: 0,
            stut: [0.0; STUT],
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Touch circuit `contact >> 5` at point `contact & 31` for `len` samples.
    pub fn trigger(&mut self, contact: Contact, len: u32, sr: f32, gain: f32, stutter: bool, r: &mut Rng) {
        self.active = true;
        self.kind = circuit_of(contact) as u8;
        self.point = (contact & 31) as u8;
        self.sr = sr;
        self.i = 0;
        self.len = len.max(64);
        self.gain = gain;
        let p = self.point as f32;
        self.f = 55.0 * powf(2.0, p / 6.0);
        self.ph = 0.0;
        self.ph2 = 0.0;
        self.val = 0.0;
        self.cnt = 0;
        self.mute = 0;
        self.phs = [0.0; 6];
        self.z = [0.0; 4];
        let pi = self.point as usize;
        match self.kind {
            3 => self.ratio = 1.0 + wrap(p * 0.618) * 2.7,
            4 => {
                self.bl = ((roundf(sr / self.f) as usize).max(8)).min(VBUF);
                self.reroll = (self.len + 3) / 4;
            }
            5 => self.ratio = 3.17 + p * 0.13,
            7 => {
                self.bl = ((roundf(sr / self.f) as usize).max(2)).min(VBUF);
                self.dens = 0.0004 + p * 0.0003;
                self.buf[..self.bl].fill(0.0);
            }
            8 => {
                // glide from one vowel to another over the step
                let (a, b) = (VOWELS[pi % 5], VOWELS[(pi / 5 + pi * 2 + 1) % 5]);
                self.phs[..4].copy_from_slice(&[a.0, a.1, b.0, b.1]);
            }
            9 => {
                // a plucked string whose bridge is loose: odd points flip it
                self.bl = (roundf(sr / self.f) as usize).clamp(2, VBUF);
                for v in self.buf[..self.bl].iter_mut() {
                    *v = r.bi();
                }
                self.dens = 0.999 - (pi & 7) as f32 * 0.0015;
                self.ratio = if pi & 8 != 0 { -1.0 } else { 1.0 };
            }
            10 => {
                self.val = 0.1 + r.next_f32() * 0.8;
                self.ratio = 3.6 + p / 31.0 * 0.39;
            }
            11 => self.lfsr = (r.next_u32() & 0x7fff) | 1,
            12 => {
                const CHORDS: [[f32; 3]; 4] = [[0.0, 4.0, 7.0], [0.0, 3.0, 7.0], [0.0, 5.0, 7.0], [0.0, 3.0, 6.0]];
                for (z, semi) in self.z.iter_mut().zip(CHORDS[pi % 4]) {
                    *z = powf(2.0, semi / 12.0);
                }
            }
            13 => {
                self.ratio = 0.7 + (pi & 7) as f32 * 0.9; // sweeps per second
                self.dens = 0.5 + (pi >> 3) as f32 * 0.5; // octaves
            }
            14 => {
                self.z[2] = 38.0 + p * 2.5; // base pitch
                self.ratio = 1.0 + (pi >> 3) as f32 * 1.5; // drive
                self.dens = 5.0 + (pi & 7) as f32 * 2.5; // decay
            }
            15 => self.dens = 3.0 + (pi & 7) as f32 * 2.0,
            _ => {}
        }
        self.stut_slice = if stutter {
            let div = 4 + (r.next_f32() * 12.0) as u32;
            (self.len / div).clamp(64, STUT as u32)
        } else {
            0
        };
    }

    /// Next sample. `pm` is the live pitch multiplier.
    pub fn next(&mut self, pm: f32, r: &mut Rng) -> f32 {
        if !self.active {
            return 0.0;
        }
        let i = self.i;
        let len = self.len;
        if i >= len {
            self.active = false;
            return 0.0;
        }

        // stutter: the first slice repeats until the step ends
        let s = self.stut_slice;
        let x = if s > 0 && i >= s {
            self.stut[(i % s) as usize]
        } else {
            let v = self.raw(pm, r);
            if s > 0 {
                self.stut[i as usize] = v;
            }
            v
        };

        // a hard click in, a short fade out: switched, not played
        let left = len - 1 - i;
        let fade = if left < 220 { left as f32 / 220.0 } else { 1.0 };
        self.i += 1;
        x * fade * self.gain
    }

    fn raw(&mut self, pm: f32, r: &mut Rng) -> f32 {
        let sr = self.sr;
        let i = self.i;
        let t01 = i as f32 / self.len as f32;
        let f = self.f * pm;
        let p = self.point as u32;
        match self.kind {
            0 => {
                // bytebeat
                let sh = 3 + (p & 7);
                let sh2 = 6 + (p >> 3);
                let t = ((i as f32 * 8000.0 * pm / sr) as u32).wrapping_add(p * 997);
                let x = (t.wrapping_mul((t >> sh) | (t >> sh2)) ^ (t >> 4)) & 255;
                x as f32 / 128.0 - 1.0
            }
            1 => {
                // chirp that falls through the floor and aliases
                let top = f * 24.0;
                self.ph = wrap(self.ph + top * expf(-t01 * (4.0 + p as f32 / 4.0)) / sr);
                if sinf(self.ph * TAU) > 0.2 {
                    1.0
                } else {
                    -1.0
                }
            }
            2 => {
                // sample and hold noise
                if self.cnt == 0 {
                    self.val = r.bi();
                    self.cnt = (roundf(sr / (f * 2.0)) as u32).max(1);
                }
                self.cnt -= 1;
                self.val * expf(-t01 * 3.0)
            }
            3 => {
                // ring mod of two squares at a bad ratio
                self.ph = wrap(self.ph + f / sr);
                self.ph2 = wrap(self.ph2 + f * self.ratio / sr);
                sq(self.ph) * sq(self.ph2) * (1.0 - t01)
            }
            4 => {
                // a tiny noise buffer stuck on repeat, re-rolled four times
                if i % self.reroll == 0 {
                    for v in self.buf[..self.bl].iter_mut() {
                        *v = r.bi();
                    }
                }
                self.buf[i as usize % self.bl]
            }
            5 => {
                // FM with too much index
                let idx = 8.0 + p as f32;
                self.ph2 = wrap(self.ph2 + f * self.ratio / sr);
                self.ph = wrap(self.ph + f / sr);
                sinf(TAU * self.ph + idx * expf(-t01 * 2.0) * sinf(TAU * self.ph2))
            }
            6 => {
                // dead battery: drooping square with dropouts
                self.ph += f * (1.0 - 0.75 * t01) / sr;
                if self.mute > 0 {
                    self.mute -= 1;
                } else if r.next_f32() < 0.0015 {
                    self.mute = (r.next_f32() * 900.0) as u32;
                }
                if self.mute > 0 {
                    0.0
                } else {
                    sq(self.ph) * (0.6 + 0.4 * sq(self.ph * 0.013))
                }
            }
            7 => {
                // short circuit: random sparks into a ringing comb
                let spark = if i == 0 {
                    if r.next_f32() < 0.5 { 1.8 } else { -1.8 } // always one spark on contact
                } else if r.next_f32() < self.dens {
                    r.bi() * 2.0
                } else {
                    0.0
                };
                let k = i as usize % self.bl;
                let y = spark + self.buf[k] * 0.97;
                self.buf[k] = y;
                tanhf(y)
            }
            8 => {
                // a buzzing saw through two resonant vowel formants
                self.ph = wrap(self.ph + f * 0.5 / sr);
                let src = self.ph * 2.0 - 1.0;
                let f1 = self.phs[0] + (self.phs[2] - self.phs[0]) * t01;
                let f2 = self.phs[1] + (self.phs[3] - self.phs[1]) * t01;
                let (z1, z2) = self.z.split_at_mut(2);
                let a = svf_band(z1, src, f1, sr, 0.2);
                let b = svf_band(z2, src, f2, sr, 0.2);
                tanhf((a + b * 0.7) * 0.6)
            }
            9 => {
                // Karplus-Strong string with a bad bridge
                let k = i as usize % self.bl;
                let n = (k + 1) % self.bl;
                let y = (self.buf[k] + self.buf[n]) * 0.5 * self.dens * self.ratio;
                self.buf[k] = y;
                tanhf(y * 2.0)
            }
            10 => {
                // the logistic map, sample-held at the pitch
                if self.cnt == 0 {
                    self.val = self.ratio * self.val * (1.0 - self.val);
                    if !(self.val > 0.0 && self.val < 1.0) {
                        self.val = 0.37;
                    }
                    self.cnt = (roundf(sr / (f * 2.0)) as u32).max(1);
                }
                self.cnt -= 1;
                (self.val * 2.0 - 1.0) * 0.9
            }
            11 => {
                // an old console's noise channel: odd points use the short loop
                if self.cnt == 0 {
                    let tap = if p & 1 == 1 { 6 } else { 1 };
                    let bit = (self.lfsr ^ (self.lfsr >> tap)) & 1;
                    self.lfsr = (self.lfsr >> 1) | (bit << 14);
                    self.cnt = (roundf(sr / (f * 4.0)) as u32).max(1);
                }
                self.cnt -= 1;
                let v = if self.lfsr & 1 == 1 { 0.8 } else { -0.8 };
                v * (1.0 - 0.6 * t01)
            }
            12 => {
                // three wobbly squares in a chord
                self.ph2 = wrap(self.ph2 + 5.5 / sr);
                let vib = 1.0 + 0.012 * sinf(TAU * self.ph2);
                let mut s = 0.0;
                for k in 0..3 {
                    self.phs[k] = wrap(self.phs[k] + f * 0.5 * self.z[k] * vib / sr);
                    s += sq(self.phs[k]);
                }
                s * 0.3
            }
            13 => {
                // a triangle swept up and down by a fast LFO
                self.ph2 = wrap(self.ph2 + self.ratio / sr);
                let ff = f * expf(self.dens * tri(self.ph2) * core::f32::consts::LN_2);
                self.ph = wrap(self.ph + ff / sr);
                tanhf(2.5 * tri(self.ph)) * 0.9
            }
            14 => {
                // a sine dropping fast in pitch, overdriven
                let ts = i as f32 / sr;
                let fr = self.z[2] * pm * (1.0 + 5.0 * expf(-ts * 35.0));
                self.ph = wrap(self.ph + fr / sr);
                let amp = expf(-ts * self.dens);
                tanhf(sinf(TAU * self.ph) * self.ratio * amp * 1.5)
            }
            _ => {
                // six squares at clashing ratios, high-passed, ringing out
                let ts = i as f32 / sr;
                let mut s = 0.0;
                for (ph, ratio) in self.phs.iter_mut().zip(METAL) {
                    *ph = wrap(*ph + f * 1.5 * ratio / sr);
                    s += sq(*ph);
                }
                s /= 6.0;
                let y = 0.9 * (self.z[1] + s - self.z[0]);
                self.z[0] = s;
                self.z[1] = y;
                tanhf(y * 3.0) * expf(-ts * self.dens)
            }
        }
    }
}

impl Default for Voice {
    fn default() -> Self {
        Self::new()
    }
}

/* ---------------------------------------------------------------- engine */

/// Everything the outside world can do to the engine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    /// A contact is touched (key down / note on). Velocity 0..1.
    Touch(Contact, f32),
    /// A contact is let go.
    Release(Contact),
    /// Set a bend point (0..5) to 0..100.
    Knob(u8, f32),
    /// Reset all bend points to their defaults.
    ResetKnobs,
    /// A burst of sparks straight into the output, 0..1.
    Spark(f32),
    /// Extra feedback on top of the knob, decays on its own (mouse speed).
    FeedbackBoost(f32),
    /// -1..1, +-1 octave.
    PitchBend(f32),
    /// Fill the loop with random contacts. The value is a seed.
    ShortIt(u32),
    /// Roll the dice: write a fresh groove (a repeating motif on two or three
    /// circuits), set the bend points to match, and play it. The value is a seed.
    Roll(u32),
    /// Start / stop the loop.
    SetPlaying(bool),
    TogglePlaying,
    /// Held contacts are written into the loop while it plays.
    SetRecording(bool),
    /// Burn out the current step (make it silent).
    BurnStep,
    /// Change the loop length by +-n steps.
    LoopLength(i8),
    /// Contacts stay touched after you let go.
    SetLatch(bool),
    /// Every step stutters while this is on.
    SetStutterHold(bool),
    /// Master volume 0..1.
    Volume(f32),
    /// Kill everything now.
    Panic,
    /// MIDI clock: 24 per quarter note.
    ClockTick,
    ClockStart,
    ClockStop,
}

#[derive(Clone, Copy)]
struct Held {
    byte: Contact,
    vel: f32,
    down: bool,
}

pub struct Engine {
    sr: f32,
    rng: Rng,
    knobs: [f32; 6],
    target: [f32; 6],
    p: Params,
    pitch_bend: f32,
    fb_boost: f32,
    volume: f32,

    pattern: [Option<Contact>; MAX_STEPS],
    len: usize,
    step: usize,
    shown_step: usize,
    playing: bool,
    recording: bool,
    latch: bool,
    stutter_hold: bool,

    held: [Held; MAX_HELD],
    nheld: usize,
    arp: usize,
    last_byte: Option<Contact>,
    bridged: bool,

    a: Voice,
    b: Voice,
    countdown: u32,
    spark: u32,
    spark_amt: f32,

    ext_clock: bool,
    ticks: u32,
    since_tick: u32,
    tick_len: u32,

    hold_cnt: u32,
    held_val: f32,
    dline: [f32; DLINE],
    dpos: usize,
    dc_x: f32,
    dc_y: f32,
    env: f32,
    sub: u32,
}

impl Engine {
    /// The engine is large (the buffers); keep it on the heap on desktop.
    pub fn new(sr: f32, seed: u32) -> Self {
        let mut k = [0.0; 6];
        for (d, s) in k.iter_mut().zip(DEFAULT_KNOBS) {
            *d = s as f32;
        }
        let mut e = Engine {
            sr,
            rng: Rng::new(seed),
            knobs: k,
            target: k,
            p: params(&k, sr),
            pitch_bend: 0.0,
            fb_boost: 0.0,
            volume: 0.8,
            pattern: [None; MAX_STEPS],
            len: 16,
            step: 0,
            shown_step: 0,
            playing: false,
            recording: false,
            latch: false,
            stutter_hold: false,
            held: [Held { byte: 0, vel: 0.0, down: false }; MAX_HELD],
            nheld: 0,
            arp: 0,
            last_byte: None,
            bridged: false,
            a: Voice::new(),
            b: Voice::new(),
            countdown: 0,
            spark: 0,
            spark_amt: 0.0,
            ext_clock: false,
            ticks: 0,
            since_tick: 0,
            tick_len: 0,
            hold_cnt: 0,
            held_val: 0.0,
            dline: [0.0; DLINE],
            dpos: 0,
            dc_x: 0.0,
            dc_y: 0.0,
            env: 0.0,
            sub: 0,
        };
        e.short_it(seed ^ 0x5bd1_e995);
        e
    }

    /* ---- read-only views for a UI ---- */
    pub fn pattern(&self) -> &[Option<Contact>] {
        &self.pattern[..self.len]
    }
    pub fn step(&self) -> usize {
        self.shown_step
    }
    pub fn loop_len(&self) -> usize {
        self.len
    }
    pub fn playing(&self) -> bool {
        self.playing
    }
    pub fn recording(&self) -> bool {
        self.recording
    }
    pub fn latch(&self) -> bool {
        self.latch
    }
    pub fn ext_clock(&self) -> bool {
        self.ext_clock
    }
    pub fn knobs(&self) -> [f32; 6] {
        self.target
    }
    pub fn last_byte(&self) -> Option<Contact> {
        self.last_byte
    }
    pub fn bridged(&self) -> bool {
        self.bridged
    }
    pub fn volume(&self) -> f32 {
        self.volume
    }
    pub fn params(&self) -> Params {
        self.p
    }

    /// Replace the loop and bend points outright (no glide), e.g. to bounce a
    /// copy of what is playing somewhere else.
    pub fn load(&mut self, pattern: &[Option<Contact>], knobs: [f32; 6]) {
        let n = pattern.len().clamp(1, MAX_STEPS);
        self.pattern[..n].copy_from_slice(&pattern[..n]);
        self.len = n;
        self.step = 0;
        for i in 0..6 {
            self.knobs[i] = knobs[i].clamp(0.0, 100.0);
            self.target[i] = self.knobs[i];
        }
        self.p = params(&self.knobs, self.sr);
    }

    /// Samples in one pass of the loop at the current clock.
    pub fn loop_samples(&self) -> usize {
        self.len * self.p.step_len as usize
    }

    fn short_it(&mut self, seed: u32) {
        let mut r = Rng::new(seed);
        for s in self.pattern.iter_mut() {
            *s = if r.next_f32() < 0.1 { None } else { Some((r.next_u32() % CONTACTS as u32) as Contact) };
        }
    }

    /// A random groove that still sounds like a groove: a short motif on two
    /// or three circuits and a handful of points, repeated, with rests and a
    /// few mutations so it doesn't loop too neatly.
    fn roll(&mut self, seed: u32) {
        let mut r = Rng::new(seed);
        let mut pick = |n: usize| r.next_u32() as usize % n;

        const LENS: [usize; 7] = [8, 12, 16, 16, 16, 24, 32];
        let len = LENS[pick(LENS.len())];
        let mut circuits = [0usize; 3];
        for c in circuits.iter_mut() {
            *c = pick(CIRCUITS);
        }
        let ncirc = 2 + pick(2);
        let mut points = [0usize; 4];
        for p in points.iter_mut() {
            *p = pick(POINTS);
        }
        let contact = |c: usize, p: usize| (circuits[c] << 5 | points[p]) as Contact;

        const MOTIFS: [usize; 5] = [2, 3, 4, 4, 8];
        let m = MOTIFS[pick(MOTIFS.len())];
        let mut motif = [None; 8];
        // a rest or two for air, but never so many that it falls apart
        let mut rests = if m >= 3 { (m / 4).max(1) } else { 0 };
        for (j, slot) in motif.iter_mut().enumerate().take(m) {
            *slot = if j == 0 {
                Some(contact(0, 0)) // the downbeat always lands
            } else if rests > 0 && pick(3) == 0 {
                rests -= 1;
                None
            } else {
                // the first circuit leads, the others answer
                let c = if pick(10) < 6 { 0 } else { 1 + pick(ncirc - 1) };
                Some(contact(c, pick(points.len())))
            };
        }
        for (i, s) in self.pattern.iter_mut().enumerate() {
            *s = if i % m != 0 && pick(8) == 0 {
                if pick(2) == 0 { None } else { Some(contact(pick(ncirc), pick(points.len()))) }
            } else {
                motif[i % m]
            };
        }

        // bend points somewhere playable, not at the extremes
        const RANGES: [(u32, u32); 6] = [(25, 75), (35, 65), (0, 60), (0, 45), (0, 55), (0, 35)];
        for (t, (lo, hi)) in self.target.iter_mut().zip(RANGES) {
            *t = (lo + pick((hi - lo + 1) as usize) as u32) as f32;
        }
        self.pitch_bend = 0.0;

        self.len = len;
        self.step = 0;
        self.countdown = 0;
        self.playing = true;
    }

    pub fn command(&mut self, c: Command) {
        match c {
            Command::Touch(byte, vel) => {
                let was_empty = self.nheld == 0;
                if let Some(h) = self.held[..self.nheld].iter_mut().find(|h| h.byte == byte) {
                    h.down = true;
                    h.vel = vel;
                } else if self.nheld < MAX_HELD {
                    self.held[self.nheld] = Held { byte, vel, down: true };
                    self.nheld += 1;
                }
                // first contact sounds right away instead of waiting for the next step
                if was_empty && !self.ext_clock {
                    self.countdown = 0;
                }
            }
            Command::Release(byte) => {
                if let Some(h) = self.held[..self.nheld].iter_mut().find(|h| h.byte == byte) {
                    h.down = false;
                }
                if !self.latch {
                    self.drop_released();
                }
            }
            Command::Knob(i, v) => {
                if let Some(t) = self.target.get_mut(i as usize) {
                    *t = v.clamp(0.0, 100.0);
                }
            }
            Command::ResetKnobs => {
                for (t, d) in self.target.iter_mut().zip(DEFAULT_KNOBS) {
                    *t = d as f32;
                }
                self.pitch_bend = 0.0;
            }
            Command::Spark(a) => {
                self.spark = (self.sr * 0.03) as u32;
                self.spark_amt = a.clamp(0.0, 1.0);
            }
            Command::FeedbackBoost(a) => self.fb_boost = (self.fb_boost + a).clamp(0.0, 0.6),
            Command::PitchBend(b) => self.pitch_bend = b.clamp(-1.0, 1.0),
            Command::ShortIt(seed) => self.short_it(seed),
            Command::Roll(seed) => self.roll(seed),
            Command::SetPlaying(p) => self.set_playing(p),
            Command::TogglePlaying => self.set_playing(!self.playing),
            Command::SetRecording(r) => self.recording = r,
            Command::BurnStep => {
                let s = self.shown_step.min(self.len - 1);
                self.pattern[s] = None;
            }
            Command::LoopLength(d) => {
                self.len = (self.len as i32 + d as i32).clamp(1, MAX_STEPS as i32) as usize;
                self.step %= self.len;
            }
            Command::SetLatch(l) => {
                self.latch = l;
                if !l {
                    self.drop_released();
                }
            }
            Command::SetStutterHold(s) => self.stutter_hold = s,
            Command::Volume(v) => self.volume = v.clamp(0.0, 1.0),
            Command::Panic => {
                self.playing = false;
                self.nheld = 0;
                self.a.active = false;
                self.b.active = false;
                self.dline.fill(0.0);
                self.fb_boost = 0.0;
                self.spark = 0;
            }
            Command::ClockStart => {
                self.ext_clock = true;
                self.ticks = 0;
                self.step = 0;
                self.playing = true;
                self.countdown = u32::MAX;
            }
            Command::ClockStop => self.playing = false,
            Command::ClockTick => {
                if self.since_tick < self.sr as u32 {
                    self.tick_len = self.since_tick;
                }
                self.since_tick = 0;
                self.ext_clock = true;
                if self.ticks % 6 == 0 {
                    self.advance(); // sixteenth notes
                }
                self.ticks = self.ticks.wrapping_add(1);
            }
        }
    }

    fn set_playing(&mut self, p: bool) {
        if p && !self.playing {
            self.step = 0;
            self.countdown = 0;
        }
        self.playing = p;
    }

    fn drop_released(&mut self) {
        let mut n = 0;
        for i in 0..self.nheld {
            if self.held[i].down {
                self.held[n] = self.held[i];
                n += 1;
            }
        }
        self.nheld = n;
    }

    fn cur_step_len(&self) -> u32 {
        if self.ext_clock && self.tick_len > 0 {
            (self.tick_len * 6).max(64)
        } else {
            self.p.step_len
        }
    }

    /// One step of the sequencer: what gets touched now.
    fn advance(&mut self) {
        let len = self.cur_step_len();
        let stutter = self.stutter_hold || self.rng.next_f32() < self.p.stut;
        let sr = self.sr;
        let mut hit: Option<Contact> = None;
        self.bridged = false;

        if self.nheld > 0 {
            let n = self.nheld;
            let h = self.held[self.arp % n];
            hit = Some(h.byte);
            self.a.trigger(h.byte, len, sr, 0.4 + 0.6 * h.vel, stutter, &mut self.rng);
            if n >= 2 {
                // two contacts touched at once bridge into each other
                let h2 = self.held[(self.arp + 1) % n];
                self.b.trigger(h2.byte, len, sr, 1.0, false, &mut self.rng);
                self.bridged = true;
            } else {
                self.b.active = false;
            }
            self.arp = self.arp.wrapping_add(1);
            if self.playing && self.recording {
                self.pattern[self.step] = Some(h.byte);
            }
        } else if self.playing {
            if let Some(b) = self.pattern[self.step] {
                hit = Some(b);
                self.a.trigger(b, len, sr, 1.0, stutter, &mut self.rng);
            }
            self.b.active = false;
        }

        if hit.is_some() {
            self.last_byte = hit;
        }
        if self.playing {
            self.shown_step = self.step;
            self.step = (self.step + 1) % self.len;
        }
    }

    /// Fill `out` with mono samples.
    pub fn process(&mut self, out: &mut [f32]) {
        for o in out.iter_mut() {
            *o = self.tick();
        }
    }

    #[inline]
    fn tick(&mut self) -> f32 {
        // bend points glide instead of zipper; params refresh every 32 samples
        if self.sub == 0 {
            for (k, t) in self.knobs.iter_mut().zip(self.target.iter()) {
                *k += (*t - *k) * 0.08;
            }
            self.p = params(&self.knobs, self.sr);
            self.fb_boost *= 0.995;
            self.sub = 32;
        }
        self.sub -= 1;

        // clock
        if self.ext_clock {
            self.since_tick = self.since_tick.saturating_add(1);
            if self.since_tick > self.sr as u32 / 2 {
                self.ext_clock = false; // the drum machine went away
                self.countdown = 0;
            }
        } else {
            if self.countdown == 0 {
                self.advance();
                self.countdown = self.p.step_len;
            }
            self.countdown -= 1;
        }

        let pm = self.p.pitch * powf(2.0, self.pitch_bend);
        let a = self.a.next(pm, &mut self.rng);
        let mut x = if self.b.active {
            let b = self.b.next(pm, &mut self.rng);
            a * 0.35 + a * b * 1.1
        } else {
            a
        };

        if self.spark > 0 {
            self.spark -= 1;
            if self.rng.next_f32() < 0.25 {
                x += self.rng.bi() * 1.5 * self.spark_amt;
            }
        }

        // starve the sample rate
        if self.hold_cnt == 0 {
            self.held_val = x;
            self.hold_cnt = self.p.hold;
        }
        self.hold_cnt -= 1;
        x = self.held_val;

        // rot the bits
        let levels = (1u32 << (self.p.bits - 1)) as f32;
        x = roundf(x * levels) / levels;

        // a feedback delay one and a half steps long
        let fb = (self.p.fb + self.fb_boost).min(0.97);
        let dl = ((self.cur_step_len() as usize * 3) / 2).clamp(1, DLINE - 1);
        let src = self.dline[(self.dpos + DLINE - dl) % DLINE];
        let y = if fb > 0.001 { tanhf(x + src * fb * 1.1) } else { x };
        self.dline[self.dpos] = y;
        self.dpos = (self.dpos + 1) % DLINE;

        // DC blocker, then a limiter so nobody's speakers (or ears) die
        let d = y - self.dc_x + 0.995 * self.dc_y;
        self.dc_x = y;
        self.dc_y = d;
        let v = d * self.volume;
        let m = if v < 0.0 { -v } else { v };
        self.env = if m > self.env { m } else { self.env * 0.9995 };
        let g = if self.env > 0.85 { 0.85 / self.env } else { 1.0 };
        (v * g).clamp(-0.95, 0.95)
    }
}
