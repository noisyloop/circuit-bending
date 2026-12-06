//! Optional MIDI: any controller that shows up is used, nothing is required.
//! Ports are rescanned every two seconds, so you can plug things in while it runs.
//!
//! Every device gets its own [`Mapper`], so it can be understood on its own terms:
//!
//! - Notes: note number n touches point n * 2 (16 notes per circuit), velocity = drive.
//!   Channel 1 plays the front of the board, channel 2 the back.
//! - Pitch bend: the pitch wire, +-1 octave. Sustain pedal (CC 64): latch.
//! - CC 20..25 (and CC 1 = feedback) move the six bend points by default.
//! - Any other knob or fader you move is given the next bend point by itself
//!   (auto-mapping), and the screen says which. Buttons are left alone.
//! - Hold F1..F6 and move a knob to give it that bend point instead (learn).
//! - 14-bit faders (CC n with CC n+32 right after it) are read at full resolution.
//! - Clock / start / stop, and MMC transport (the play / stop buttons on
//!   keyboards): the loop follows.
//! - Pioneer DJ controllers (DDJ-*) get their own layout: see [`Pioneer`].

#![cfg_attr(not(feature = "midi"), allow(dead_code))]

use crate::audio::Shared;
use crate::export::Status;
use bent_core::{Command, Contact, KNOB_NAMES};
use rtrb::Producer;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub const NO_KNOB: u8 = 255;

/// Which bend point the next moved control binds to (F1..F6 held), or -1.
pub struct Learn {
    pub target: AtomicI32,
}

impl Learn {
    pub fn new() -> Self {
        Learn { target: AtomicI32::new(-1) }
    }
}

/// What a mapper can do: talk to the engine, or tell the player something.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    Cmd(Command),
    Say(String),
}

/// The order auto-mapped knobs take the bend points in: the most
/// interesting first, the clock last.
const AUTO_ORDER: [u8; 6] = [1, 2, 4, 3, 5, 0];

/// Controllers that are never auto-mapped: bank select, data entry, pedals,
/// RPN/NRPN and channel mode messages.
fn reserved(cc: u8) -> bool {
    matches!(cc, 0 | 6 | 32 | 38 | 64..=69 | 96..=101 | 120..=127)
}

/// Everything the program knows about one connected device.
pub struct Mapper {
    name: String,
    pioneer: Option<Pioneer>,
    /// (channel, cc) -> bend point, or NO_KNOB
    binds: Box<[[u8; 128]; 16]>,
    /// The CC has sent something other than 0 or 127: it's a knob, not a button.
    knobby: Box<[[bool; 128]; 16]>,
    /// Latest MSB of every CC 0..31, for 14-bit pairs.
    msb: [[u8; 32]; 16],
    /// This CC 0..31 has been seen with its LSB: read it at 14 bits.
    hires: [[bool; 32]; 16],
    last: Option<(u8, u8)>,
    auto_n: usize,
    seed: u32,
}

impl Mapper {
    pub fn new(name: &str) -> Self {
        let pioneer = name.to_ascii_uppercase().contains("DDJ").then(Pioneer::default);
        let mut binds = Box::new([[NO_KNOB; 128]; 16]);
        if pioneer.is_none() {
            // the classic defaults, on every channel
            for ch in binds.iter_mut() {
                for k in 0..6 {
                    ch[20 + k] = k as u8;
                }
                ch[1] = 4;
            }
        }
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() | 1)
            .unwrap_or(1);
        Mapper {
            name: name.to_string(),
            pioneer,
            binds,
            knobby: Box::new([[false; 128]; 16]),
            msb: [[0; 32]; 16],
            hires: [[false; 32]; 16],
            last: None,
            auto_n: 0,
            seed,
        }
    }

    pub fn is_pioneer(&self) -> bool {
        self.pioneer.is_some()
    }

    fn rand(&mut self) -> u32 {
        let mut s = self.seed;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.seed = s;
        s
    }

    /// Turn one MIDI message into commands.
    pub fn handle(&mut self, msg: &[u8], learn: &Learn, shared: &Shared, out: &mut impl FnMut(Out)) {
        let Some(&status) = msg.first() else { return };
        match status {
            0xF8 => return out(Out::Cmd(Command::ClockTick)),
            0xFA | 0xFB => return out(Out::Cmd(Command::ClockStart)),
            0xFC => return out(Out::Cmd(Command::ClockStop)),
            0xF0 => return mmc(msg, out),
            _ => {}
        }
        if msg.len() < 3 || status < 0x80 {
            return;
        }
        let (a, b) = (msg[1] & 0x7F, msg[2] & 0x7F);
        let ch = status & 0x0F;
        let last = self.last.replace((status, a));

        if self.pioneer.is_some() && self.pioneer_handle(status, a, b, learn, shared, out) {
            return;
        }

        match status & 0xF0 {
            0x90 | 0x80 => {
                // channel 2 reaches round the back of the board
                let side = if ch == 1 { 256 } else { 0 };
                let contact = side | (a as Contact) << 1;
                if status & 0xF0 == 0x90 && b > 0 {
                    out(Out::Cmd(Command::Touch(contact, b as f32 / 127.0)));
                } else {
                    out(Out::Cmd(Command::Release(contact)));
                }
            }
            0xB0 => self.control(status, a, b, last, learn, out),
            0xE0 => {
                let v = ((b as i32) << 7 | a as i32) - 8192;
                out(Out::Cmd(Command::PitchBend(v as f32 / 8192.0)));
            }
            _ => {}
        }
    }

    /// A control change, after 14-bit pairs are put together: the controller
    /// it belongs to and its value 0..1, or None while waiting for the LSB.
    fn resolve(&mut self, status: u8, cc: u8, v: u8, last: Option<(u8, u8)>) -> Option<(u8, f32)> {
        let ch = (status & 0x0F) as usize;
        if cc < 32 {
            self.msb[ch][cc as usize] = v;
            if self.hires[ch][cc as usize] {
                return None; // the LSB that follows carries it
            }
            return Some((cc, v as f32 / 127.0));
        }
        if (32..64).contains(&cc) {
            let m = cc - 32;
            // an LSB is one that comes straight after its MSB (or after the
            // pair has been seen once: senders may skip an unchanged MSB)
            if self.hires[ch][m as usize] || last == Some((status, m)) {
                self.hires[ch][m as usize] = true;
                let full = (self.msb[ch][m as usize] as u32) << 7 | v as u32;
                return Some((m, full as f32 / 16383.0));
            }
        }
        Some((cc, v as f32 / 127.0))
    }

    fn control(&mut self, status: u8, cc: u8, v: u8, last: Option<(u8, u8)>, learn: &Learn, out: &mut impl FnMut(Out)) {
        let ch = (status & 0x0F) as usize;
        if cc == 64 {
            return out(Out::Cmd(Command::SetLatch(v >= 64))); // sustain pedal
        }
        let Some((cc, x)) = self.resolve(status, cc, v, last) else { return };
        let i = cc as usize;
        if v != 0 && v != 127 {
            self.knobby[ch][i] = true;
        }

        let t = learn.target.load(Relaxed);
        if (0..6).contains(&t) && self.binds[ch][i] != t as u8 {
            self.binds[ch][i] = t as u8;
            out(Out::Say(format!("{}: CC {cc} -> {}", self.name, KNOB_NAMES[t as usize])));
        } else if self.binds[ch][i] == NO_KNOB && self.knobby[ch][i] && !reserved(cc) {
            let k = AUTO_ORDER[self.auto_n % 6];
            self.auto_n += 1;
            self.binds[ch][i] = k;
            out(Out::Say(format!("{}: CC {cc} -> {}", self.name, KNOB_NAMES[k as usize])));
        }
        let k = self.binds[ch][i];
        if k != NO_KNOB {
            out(Out::Cmd(Command::Knob(k, x * 100.0)));
        }
    }
}

/// MIDI Machine Control: the transport buttons on many keyboards.
fn mmc(msg: &[u8], out: &mut impl FnMut(Out)) {
    if let [0xF0, 0x7F, _, 0x06, c, ..] = msg {
        match c {
            0x01 | 0x09 => out(Out::Cmd(Command::SetPlaying(false))), // stop, pause
            0x02 | 0x03 => out(Out::Cmd(Command::SetPlaying(true))),  // play, deferred play
            _ => {}
        }
    }
}

/* ---------------------------------------------------------------- pioneer */

/// Pioneer DJ controllers. The numbers are those of the DDJ-400, which the
/// DDJ-REV1 and other recent two-deck DDJs reportedly share almost entirely.
/// Anything a model sends differently falls through to the generic handling:
/// unknown buttons touch points, unknown knobs and faders map themselves.
///
/// - Pads (8 per deck, 4 pad modes = 32 points): the left deck touches the
///   circuit you picked, the right deck the one behind it on the back of the
///   board. Both at once bridge them.
/// - Jog wheels: scratching the platter bends the pitch and throws sparks; it
///   springs back when you let go. The outer ring nudges the clock. Shift and
///   turn: loop longer / shorter.
/// - Play: play / stop. Cue: roll the dice (shift: short it). Sync: bend
///   points back to normal. Headphone cue button (hold): stutter.
/// - Browse knob: pick a circuit. Press it: flip the board. Load 1 / Load 2:
///   front / back of the board.
/// - Tempo faders: pitch wire (left), clock (right). Channel faders: bit rot,
///   sample starve. Crossfader: feedback. Left filter: stutter. Every other
///   knob maps itself.
/// - Beat FX on: a burst of sparks.
#[derive(Default)]
pub struct Pioneer {
    shift: [bool; 2],
    bend: f32,
    search: i32,
    /// what each pad (deck, note) touched, so it lets go of the same contact
    pads: Vec<((u8, u8), Contact)>,
}

/// 14-bit faders and knobs with a fixed place: (status, MSB cc, bend point).
const PIONEER_FADERS: [(u8, u8, u8); 6] = [
    (0xB0, 0x00, 1), // tempo, left: pitch wire
    (0xB1, 0x00, 0), // tempo, right: clock
    (0xB0, 0x13, 2), // channel fader 1: bit rot
    (0xB1, 0x13, 3), // channel fader 2: sample starve
    (0xB6, 0x1F, 4), // crossfader: feedback
    (0xB6, 0x17, 5), // filter 1: stutter
];

/// Pad mode (note >> 4) -> which 8 of the 32 points.
fn pad_bank(note: u8) -> u8 {
    match note >> 4 {
        0 => 0, // hot cue
        2 => 1, // beat jump
        3 => 2, // sampler
        6 => 3, // beat loop
        n => n & 3,
    }
}

impl Mapper {
    /// Returns true if the message was a Pioneer control and has been dealt with.
    fn pioneer_handle(&mut self, status: u8, a: u8, b: u8, learn: &Learn, shared: &Shared, out: &mut impl FnMut(Out)) -> bool {
        let down = status & 0xF0 == 0x90 && b > 0;
        let note = matches!(status & 0xF0, 0x80 | 0x90);
        let chan = status & 0x0F;
        let circuit = shared.circuit.load(Relaxed) & 15;
        let seed = self.rand();
        let p = self.pioneer.as_mut().expect("pioneer");
        let mut cmd = |c| out(Out::Cmd(c));

        if note {
            match chan {
                // the two decks
                0 | 1 => {
                    let deck = chan as usize;
                    let shift = p.shift[0] || p.shift[1];
                    match a {
                        0x3F => p.shift[deck] = down,
                        0x0B if down => cmd(Command::TogglePlaying),
                        0x0C if down => cmd(if shift { Command::ShortIt(seed) } else { Command::Roll(seed) }),
                        0x58 if down => cmd(Command::ResetKnobs),
                        0x54 => cmd(Command::SetStutterHold(down)),
                        0x36 | 0x67 if !down => {
                            // let go of the platter: the pitch springs back
                            p.bend = 0.0;
                            cmd(Command::PitchBend(0.0));
                        }
                        0x0B | 0x0C | 0x58 | 0x36 | 0x67 => {}
                        _ => return false,
                    }
                }
                // beat FX on
                4 if a == 0x47 => {
                    if down {
                        cmd(Command::Spark(1.0));
                    }
                }
                // browse press and load
                6 => match a {
                    0x41 if down => shared.circuit.store(circuit ^ 8, Relaxed),
                    0x46 if down => shared.circuit.store(circuit & 7, Relaxed),
                    0x47 if down => shared.circuit.store(circuit | 8, Relaxed),
                    0x41 | 0x46 | 0x47 => {}
                    _ => return false,
                },
                // the pads: 0x97 / 0x98 (shift) left, 0x99 / 0x9A right
                7..=10 => {
                    let deck = if chan <= 8 { 0u8 } else { 1 };
                    let key = (deck, a);
                    if down {
                        let c = if deck == 0 { circuit } else { circuit ^ 8 };
                        let contact = (c as Contact) << 5 | (pad_bank(a) * 8 + (a & 7)) as Contact;
                        p.pads.retain(|(k, _)| *k != key);
                        p.pads.push((key, contact));
                        cmd(Command::Touch(contact, b as f32 / 127.0));
                    } else if let Some(i) = p.pads.iter().position(|(k, _)| *k == key) {
                        let (_, contact) = p.pads.swap_remove(i);
                        cmd(Command::Release(contact));
                    }
                }
                _ => return false,
            }
            return true;
        }

        if status & 0xF0 != 0xB0 {
            return false;
        }
        // browse knob: two's complement steps
        if status == 0xB6 && a == 0x40 {
            let d = if b < 64 { b as i32 } else { b as i32 - 128 };
            let c = ((circuit & 7) as i32 + d).rem_euclid(8) as u8;
            shared.circuit.store((circuit & 8) | c, Relaxed);
            return true;
        }
        // jog wheels: 0x40 is still, above it turns forward
        if chan < 2 && matches!(a, 0x21 | 0x22 | 0x23 | 0x29) {
            let d = b as i32 - 64;
            match a {
                0x22 | 0x23 => {
                    p.bend = (p.bend + d as f32 * 0.015).clamp(-1.0, 1.0);
                    cmd(Command::PitchBend(p.bend));
                    if d.abs() > 3 {
                        cmd(Command::Spark((d.abs() as f32 * 0.05).min(1.0)));
                        cmd(Command::FeedbackBoost((d.abs() as f32 * 0.002).min(0.04)));
                    }
                }
                0x21 => {
                    let k = shared.knob(0) + d as f32 * 0.5;
                    cmd(Command::Knob(0, k.clamp(0.0, 100.0)));
                }
                _ => {
                    p.search += d;
                    while p.search >= 24 {
                        p.search -= 24;
                        cmd(Command::LoopLength(1));
                    }
                    while p.search <= -24 {
                        p.search += 24;
                        cmd(Command::LoopLength(-1));
                    }
                }
            }
            return true;
        }
        // faders with a fixed place (14-bit: the LSB carries the value),
        // unless the player has learned something else onto them
        let lsb = (32..64).contains(&a);
        let m = if lsb { a - 32 } else { a };
        let ch = chan as usize;
        let fixed = PIONEER_FADERS.iter().find(|(s, c, _)| *s == status && *c == m);
        if let Some(&(_, _, k)) = fixed {
            if learn.target.load(Relaxed) < 0 && self.binds[ch][m as usize] == NO_KNOB {
                if lsb {
                    self.hires[ch][m as usize] = true;
                    let full = (self.msb[ch][m as usize] as u32) << 7 | b as u32;
                    out(Out::Cmd(Command::Knob(k, full as f32 / 16383.0 * 100.0)));
                } else {
                    self.msb[ch][m as usize] = b;
                    if !self.hires[ch][m as usize] {
                        out(Out::Cmd(Command::Knob(k, b as f32 / 127.0 * 100.0)));
                    }
                }
                return true;
            }
        }
        false
    }
}

/* ---------------------------------------------------------------- ports */

/// The queue to the audio thread, shared by every MIDI device and gamepad.
pub type Tx = Arc<Mutex<Producer<Command>>>;

#[cfg(feature = "midi")]
pub fn spawn(tx: Tx, shared: Arc<Shared>, learn: Arc<Learn>, status: Arc<Status>) {
    use midir::{Ignore, MidiInput, MidiInputConnection};

    std::thread::Builder::new()
        .name("midi-scan".into())
        .spawn(move || {
            let mut conns: Vec<(String, MidiInputConnection<()>)> = Vec::new();
            let mut warned = false;
            loop {
                match MidiInput::new("circuit-bending scan") {
                    Ok(probe) => {
                        let ports = probe.ports();
                        let names: Vec<(String, _)> = ports
                            .into_iter()
                            .filter_map(|p| probe.port_name(&p).ok().map(|n| (n, p)))
                            .filter(|(n, _)| !n.contains("circuit-bending") && !n.contains("Midi Through"))
                            .collect();
                        // forget unplugged devices
                        conns.retain(|(n, _)| names.iter().any(|(m, _)| m == n));
                        for (name, port) in names {
                            if conns.iter().any(|(n, _)| *n == name) {
                                continue;
                            }
                            let Ok(mut input) = MidiInput::new("circuit-bending") else { continue };
                            // keep sysex for MMC transport; drop active sensing
                            input.ignore(Ignore::ActiveSense);
                            let tx = tx.clone();
                            let learn = learn.clone();
                            let shared_cb = shared.clone();
                            let status_cb = status.clone();
                            let mut mapper = Mapper::new(short_name(&name));
                            let kind = if mapper.is_pioneer() { " (DJ layout)" } else { "" };
                            match input.connect(
                                &port,
                                "circuit-bending-in",
                                move |_, msg, _| {
                                    if let Ok(mut tx) = tx.lock() {
                                        mapper.handle(msg, &learn, &shared_cb, &mut |o| match o {
                                            Out::Cmd(c) => {
                                                if c != Command::ClockTick {
                                                    shared_cb.activity.fetch_add(1, Relaxed);
                                                }
                                                let _ = tx.push(c);
                                            }
                                            Out::Say(s) => status_cb.note(s),
                                        });
                                    }
                                },
                                (),
                            ) {
                                Ok(c) => {
                                    eprintln!("midi: + {name}{kind}");
                                    status.note(format!("MIDI: {}{kind}", short_name(&name)));
                                    conns.push((name, c));
                                }
                                Err(e) => eprintln!("midi: {name}: {e}"),
                            }
                        }
                    }
                    Err(e) => {
                        if !warned {
                            eprintln!("midi: unavailable ({e}); keyboard and mouse only");
                            warned = true;
                        }
                    }
                }
                shared.midi_ports.store(conns.len() as u32, Relaxed);
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        })
        .expect("midi thread");
}

#[cfg(not(feature = "midi"))]
pub fn spawn(_tx: Tx, _shared: Arc<Shared>, _learn: Arc<Learn>, _status: Arc<Status>) {}

/// "MPK25:MPK25 MIDI 1 24:0" -> "MPK25"
#[cfg_attr(not(feature = "midi"), allow(dead_code))]
fn short_name(port: &str) -> &str {
    port.split(':').next().unwrap_or(port).trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(m: &mut Mapper, msgs: &[&[u8]], learn: &Learn, shared: &Shared) -> Vec<Out> {
        let mut v = Vec::new();
        for msg in msgs {
            m.handle(msg, learn, shared, &mut |o| v.push(o));
        }
        v
    }
    fn cmds(v: Vec<Out>) -> Vec<Command> {
        v.into_iter()
            .filter_map(|o| match o {
                Out::Cmd(c) => Some(c),
                Out::Say(_) => None,
            })
            .collect()
    }

    #[test]
    fn keyboard_notes_bend_clock_transport() {
        let (l, s) = (Learn::new(), Shared::new());
        let mut m = Mapper::new("MPK25");
        assert!(!m.is_pioneer());
        let r = |m: &mut Mapper, msg: &[u8]| cmds(run(m, &[msg], &l, &s));
        assert_eq!(r(&mut m, &[0x90, 60, 127]), vec![Command::Touch(120, 1.0)]);
        assert_eq!(r(&mut m, &[0x90, 60, 0]), vec![Command::Release(120)]);
        assert_eq!(r(&mut m, &[0x83, 60, 10]), vec![Command::Release(120)]);
        // channel 2 is the back of the board
        assert_eq!(r(&mut m, &[0x91, 60, 127]), vec![Command::Touch(256 + 120, 1.0)]);
        assert_eq!(r(&mut m, &[0x81, 127, 0]), vec![Command::Release(256 + 254)]);
        assert_eq!(r(&mut m, &[0xB0, 22, 127]), vec![Command::Knob(2, 100.0)]);
        assert_eq!(r(&mut m, &[0xE0, 0, 64]), vec![Command::PitchBend(0.0)]);
        assert_eq!(r(&mut m, &[0xF8]), vec![Command::ClockTick]);
        assert_eq!(r(&mut m, &[0xFA]), vec![Command::ClockStart]);
        assert_eq!(r(&mut m, &[0xB0, 64, 127]), vec![Command::SetLatch(true)]);
        assert_eq!(r(&mut m, &[0xB0, 64, 0]), vec![Command::SetLatch(false)]);
        assert_eq!(r(&mut m, &[0xF0, 0x7F, 0x7F, 0x06, 0x02, 0xF7]), vec![Command::SetPlaying(true)]);
        assert_eq!(r(&mut m, &[0xF0, 0x7F, 0x7F, 0x06, 0x01, 0xF7]), vec![Command::SetPlaying(false)]);
        // other sysex is ignored
        assert!(r(&mut m, &[0xF0, 0x47, 0x00, 0x72, 0xF7]).is_empty());
    }

    #[test]
    fn unknown_knobs_map_themselves_and_buttons_dont() {
        let (l, s) = (Learn::new(), Shared::new());
        let mut m = Mapper::new("MPK25");
        // a button sending CC 115: only 0 and 127, never mapped
        assert!(run(&mut m, &[&[0xB0, 115, 127], &[0xB0, 115, 0]], &l, &s).is_empty());
        // a knob on CC 74: mapped the moment it moves, and the player is told
        let out = run(&mut m, &[&[0xB0, 74, 63]], &l, &s);
        assert!(matches!(&out[0], Out::Say(t) if t.contains("CC 74") && t.contains("PITCH WIRE")), "{out:?}");
        assert_eq!(out[1], Out::Cmd(Command::Knob(1, 63.0 / 127.0 * 100.0)));
        // it stays put; the next knob takes the next bend point
        assert_eq!(cmds(run(&mut m, &[&[0xB0, 74, 127]], &l, &s)), vec![Command::Knob(1, 100.0)]);
        let out = run(&mut m, &[&[0xB0, 71, 10]], &l, &s);
        assert!(matches!(&out[0], Out::Say(t) if t.contains("BIT ROT")));
        // the same CC on another channel is another knob
        let out = run(&mut m, &[&[0xB3, 74, 10]], &l, &s);
        assert!(matches!(&out[0], Out::Say(t) if t.contains("FEEDBACK")));
    }

    #[test]
    fn learn_beats_auto_and_defaults() {
        let (l, s) = (Learn::new(), Shared::new());
        let mut m = Mapper::new("nanoKONTROL");
        l.target.store(5, Relaxed);
        assert_eq!(cmds(run(&mut m, &[&[0xB0, 21, 0]], &l, &s)), vec![Command::Knob(5, 0.0)]);
        l.target.store(-1, Relaxed);
        assert_eq!(cmds(run(&mut m, &[&[0xB0, 21, 127]], &l, &s)), vec![Command::Knob(5, 100.0)]);
    }

    #[test]
    fn fourteen_bit_faders_read_smoothly() {
        let (l, s) = (Learn::new(), Shared::new());
        let mut m = Mapper::new("Some Mixer");
        l.target.store(3, Relaxed);
        // MSB 0x40 then LSB 0x00: one fader, not two knobs
        let c = cmds(run(&mut m, &[&[0xB0, 0x08, 0x40], &[0xB0, 0x28, 0x00]], &l, &s));
        assert_eq!(c.last(), Some(&Command::Knob(3, (0x40 << 7) as f32 / 16383.0 * 100.0)));
        l.target.store(-1, Relaxed);
        // from now on only the LSB moves it, and an LSB on its own is fine too
        assert!(cmds(run(&mut m, &[&[0xB0, 0x08, 0x41]], &l, &s)).is_empty());
        let c = cmds(run(&mut m, &[&[0xB0, 0x28, 0x7F]], &l, &s));
        assert_eq!(c, vec![Command::Knob(3, ((0x41 << 7) | 0x7F) as f32 / 16383.0 * 100.0)]);
    }

    #[test]
    fn pioneer_pads_decks_and_transport() {
        let (l, s) = (Learn::new(), Shared::new());
        s.circuit.store(2, Relaxed);
        let mut m = Mapper::new("DDJ-REV1");
        assert!(m.is_pioneer());
        let r = |m: &mut Mapper, msg: &[u8]| cmds(run(m, &[msg], &l, &s));
        // left pad 3 in hot cue mode: circuit 2, point 2
        assert_eq!(r(&mut m, &[0x97, 0x02, 0x7F]), vec![Command::Touch(2 << 5 | 2, 1.0)]);
        // the right deck plays the back of the board; beat loop mode is points 24..31
        assert_eq!(r(&mut m, &[0x99, 0x61, 0x7F]), vec![Command::Touch(10 << 5 | 25, 1.0)]);
        // the circuit changes while held: the pad still lets go of what it touched
        s.circuit.store(5, Relaxed);
        assert_eq!(r(&mut m, &[0x97, 0x02, 0x00]), vec![Command::Release(2 << 5 | 2)]);
        assert_eq!(r(&mut m, &[0x89, 0x61, 0x00]), vec![Command::Release(10 << 5 | 25)]);
        // transport
        assert_eq!(r(&mut m, &[0x90, 0x0B, 0x7F]), vec![Command::TogglePlaying]);
        assert!(r(&mut m, &[0x90, 0x0B, 0x00]).is_empty());
        assert!(matches!(r(&mut m, &[0x91, 0x0C, 0x7F])[..], [Command::Roll(_)]));
        r(&mut m, &[0x90, 0x3F, 0x7F]); // shift
        assert!(matches!(r(&mut m, &[0x91, 0x0C, 0x7F])[..], [Command::ShortIt(_)]));
        r(&mut m, &[0x90, 0x3F, 0x00]);
        // a button this layout doesn't know still makes a sound
        assert_eq!(r(&mut m, &[0x90, 0x10, 0x7F]), vec![Command::Touch(0x10 << 1, 1.0)]);
    }

    #[test]
    fn pioneer_browse_jog_and_faders() {
        let (l, s) = (Learn::new(), Shared::new());
        s.circuit.store(7, Relaxed);
        let mut m = Mapper::new("DDJ-400");
        run(&mut m, &[&[0xB6, 0x40, 0x01]], &l, &s);
        assert_eq!(s.circuit.load(Relaxed), 0, "browse wraps round the side");
        run(&mut m, &[&[0xB6, 0x40, 0x7F]], &l, &s);
        assert_eq!(s.circuit.load(Relaxed), 7);
        run(&mut m, &[&[0x96, 0x41, 0x7F]], &l, &s);
        assert_eq!(s.circuit.load(Relaxed), 15, "browse press flips the board");
        run(&mut m, &[&[0x96, 0x46, 0x7F]], &l, &s);
        assert_eq!(s.circuit.load(Relaxed), 7, "load 1 is the front");

        // scratching bends the pitch and lets go when the platter does
        let c = cmds(run(&mut m, &[&[0x90, 0x36, 0x7F], &[0xB0, 0x22, 0x50]], &l, &s));
        assert!(matches!(c[0], Command::PitchBend(b) if b > 0.2), "{c:?}");
        assert!(c.iter().any(|c| matches!(c, Command::Spark(_))));
        assert_eq!(cmds(run(&mut m, &[&[0x90, 0x36, 0x00]], &l, &s)), vec![Command::PitchBend(0.0)]);
        // shift + jog: loop length
        let c = cmds(run(&mut m, &[&[0xB1, 0x29, 0x40 + 30]], &l, &s));
        assert_eq!(c, vec![Command::LoopLength(1)]);

        // crossfader at 14 bits: feedback
        let c = cmds(run(&mut m, &[&[0xB6, 0x1F, 0x7F], &[0xB6, 0x3F, 0x7F]], &l, &s));
        assert_eq!(c.last(), Some(&Command::Knob(4, 100.0)));
        // an EQ knob isn't in the layout: it maps itself, at 14 bits
        let out = run(&mut m, &[&[0xB0, 0x07, 0x20], &[0xB0, 0x27, 0x10]], &l, &s);
        assert!(out.iter().any(|o| matches!(o, Out::Say(t) if t.contains("CC 7"))), "{out:?}");
        // the CC 20..25 defaults are off for Pioneer, where those numbers mean other things
        assert!(cmds(run(&mut m, &[&[0xB0, 21, 127]], &l, &s)).is_empty());
    }

    #[test]
    fn short_names() {
        assert_eq!(short_name("MPK25:MPK25 MIDI 1 24:0"), "MPK25");
        assert_eq!(short_name("DDJ-REV1"), "DDJ-REV1");
    }
}
