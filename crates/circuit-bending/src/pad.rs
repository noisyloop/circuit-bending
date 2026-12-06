//! Optional gamepads: PS4 / PS5, Xbox, Switch Pro and most USB or Bluetooth
//! pads are picked up when they are plugged in, nothing to set up.
//!
//! - Face buttons (Cross, Circle, Square, Triangle / A, B, X, Y): touch four
//!   points on the picked circuit. Hold two to bridge them.
//! - D-pad up / down: pick a circuit. Left / right: move the face buttons to
//!   the next four points (8 banks x 4 = all 32).
//! - L1: flip the board. R1 (hold): latch.
//! - Left stick: pitch wire (X) and bit rot (Y). Right stick: sample starve (X)
//!   and feedback loop (Y). Sticks push the bend points along and leave them
//!   where they are when you let go.
//! - L2: stutter. R2: sparks, harder the further you pull it.
//! - Options / Start: play / stop. Share / Select: roll the dice.
//!   PS / Guide: panic. L3: short it. R3: bend points back to normal.

#![cfg_attr(not(feature = "gamepad"), allow(dead_code))]

use crate::audio::Shared;
use crate::midi::Out;
use bent_core::{Command, Contact, NAMES};
use std::sync::atomic::Ordering::Relaxed;

/// The buttons this cares about, independent of the gamepad library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    South,
    East,
    West,
    North,
    Up,
    Down,
    Left,
    Right,
    L1,
    R1,
    Start,
    Select,
    Mode,
    L3,
    R3,
}

const DEAD: f32 = 0.15;
/// Bend point units per second at full tilt.
const RATE: f32 = 70.0;
/// Which bend point each stick axis pushes: LX, LY, RX, RY.
const STICK_KNOBS: [u8; 4] = [1, 2, 3, 4];

/// Gamepad state: everything but the library calls, so it can be tested.
pub struct PadMapper {
    bank: u8,
    held: Vec<(Btn, Contact)>,
    stutter: bool,
    spark_wait: f32,
    knob: [Option<f32>; 4],
    seed: u32,
}

impl PadMapper {
    pub fn new(seed: u32) -> Self {
        PadMapper { bank: 0, held: Vec::new(), stutter: false, spark_wait: 0.0, knob: [None; 4], seed: seed | 1 }
    }

    fn rand(&mut self) -> u32 {
        let mut s = self.seed;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.seed = s;
        s
    }

    pub fn press(&mut self, b: Btn, shared: &Shared, out: &mut impl FnMut(Out)) {
        let circuit = shared.circuit.load(Relaxed) & 15;
        let face = [Btn::South, Btn::East, Btn::West, Btn::North].iter().position(|f| *f == b);
        if let Some(i) = face {
            let contact = (circuit as Contact) << 5 | (self.bank * 4 + i as u8) as Contact;
            self.held.retain(|(h, _)| *h != b);
            self.held.push((b, contact));
            return out(Out::Cmd(Command::Touch(contact, 0.9)));
        }
        let mut pick = |c: u8| {
            shared.circuit.store(c, Relaxed);
            out(Out::Say(format!("GAMEPAD: {}", NAMES[c as usize])));
        };
        match b {
            Btn::Up => pick((circuit & 8) | ((circuit + 1) & 7)),
            Btn::Down => pick((circuit & 8) | ((circuit + 7) & 7)),
            Btn::L1 => pick(circuit ^ 8),
            Btn::Left | Btn::Right => {
                self.bank = if b == Btn::Right { (self.bank + 1) & 7 } else { (self.bank + 7) & 7 };
                let first = self.bank * 4 + 1;
                out(Out::Say(format!("GAMEPAD: POINTS {}-{}", first, first + 3)));
            }
            Btn::R1 => out(Out::Cmd(Command::SetLatch(true))),
            Btn::Start => out(Out::Cmd(Command::TogglePlaying)),
            Btn::Select => {
                let s = self.rand();
                out(Out::Cmd(Command::Roll(s)));
            }
            Btn::Mode => out(Out::Cmd(Command::Panic)),
            Btn::L3 => {
                let s = self.rand();
                out(Out::Cmd(Command::ShortIt(s)));
            }
            Btn::R3 => out(Out::Cmd(Command::ResetKnobs)),
            _ => {}
        }
    }

    pub fn release(&mut self, b: Btn, out: &mut impl FnMut(Out)) {
        if let Some(i) = self.held.iter().position(|(h, _)| *h == b) {
            let (_, contact) = self.held.swap_remove(i);
            out(Out::Cmd(Command::Release(contact)));
        } else if b == Btn::R1 {
            out(Out::Cmd(Command::SetLatch(false)));
        }
    }

    /// Called every few milliseconds with the sticks (LX, LY, RX, RY, -1..1)
    /// and the analog triggers (L2, R2, 0..1).
    pub fn tick(&mut self, dt: f32, sticks: [f32; 4], l2: f32, r2: f32, shared: &Shared, out: &mut impl FnMut(Out)) {
        for (i, &x) in sticks.iter().enumerate() {
            let k = STICK_KNOBS[i];
            if x.abs() > DEAD {
                // start from wherever the bend point is now, then push it
                let cur = self.knob[i].unwrap_or_else(|| shared.knob(k as usize));
                let tilt = (x.abs() - DEAD) / (1.0 - DEAD) * x.signum();
                let v = (cur + tilt * RATE * dt).clamp(0.0, 100.0);
                self.knob[i] = Some(v);
                out(Out::Cmd(Command::Knob(k, v)));
            } else {
                self.knob[i] = None;
            }
        }

        // L2: stutter, with a little hysteresis so it doesn't chatter
        if !self.stutter && l2 > 0.5 || self.stutter && l2 < 0.4 {
            self.stutter = !self.stutter;
            out(Out::Cmd(Command::SetStutterHold(self.stutter)));
        }

        // R2: sparks, more often and harder the further it is pulled
        self.spark_wait -= dt;
        if r2 > 0.1 && self.spark_wait <= 0.0 {
            self.spark_wait = 0.05;
            out(Out::Cmd(Command::Spark(r2)));
            out(Out::Cmd(Command::FeedbackBoost(r2 * 0.02)));
        }
    }
}

#[cfg(feature = "gamepad")]
pub fn spawn(tx: crate::midi::Tx, shared: std::sync::Arc<Shared>, status: std::sync::Arc<crate::export::Status>) {
    use gilrs::{Axis, Button, EventType, Gilrs};
    use std::time::{Duration, Instant};

    fn btn(b: Button) -> Option<Btn> {
        Some(match b {
            Button::South => Btn::South,
            Button::East => Btn::East,
            Button::West => Btn::West,
            Button::North => Btn::North,
            Button::DPadUp => Btn::Up,
            Button::DPadDown => Btn::Down,
            Button::DPadLeft => Btn::Left,
            Button::DPadRight => Btn::Right,
            Button::LeftTrigger => Btn::L1,
            Button::RightTrigger => Btn::R1,
            Button::Start => Btn::Start,
            Button::Select => Btn::Select,
            Button::Mode => Btn::Mode,
            Button::LeftThumb => Btn::L3,
            Button::RightThumb => Btn::R3,
            _ => return None,
        })
    }

    std::thread::Builder::new()
        .name("gamepad".into())
        .spawn(move || {
            let mut gilrs = match Gilrs::new() {
                Ok(g) => g,
                Err(e) => return eprintln!("gamepad: unavailable ({e})"),
            };
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(1);
            let mut m = PadMapper::new(seed);
            let mut send = |o: Out| match o {
                Out::Cmd(c) => {
                    shared.activity.fetch_add(1, Relaxed);
                    if let Ok(mut tx) = tx.lock() {
                        let _ = tx.push(c);
                    }
                }
                Out::Say(s) => status.note(s),
            };
            for (_, g) in gilrs.gamepads() {
                eprintln!("gamepad: + {}", g.name());
            }
            let mut t = Instant::now();
            loop {
                while let Some(ev) = gilrs.next_event() {
                    match ev.event {
                        EventType::ButtonPressed(b, _) => {
                            if let Some(b) = btn(b) {
                                m.press(b, &shared, &mut send);
                            }
                        }
                        EventType::ButtonReleased(b, _) => {
                            if let Some(b) = btn(b) {
                                m.release(b, &mut send);
                            }
                        }
                        EventType::Connected => {
                            let name = gilrs.gamepad(ev.id).name().to_string();
                            eprintln!("gamepad: + {name}");
                            send(Out::Say(format!("GAMEPAD: {name}")));
                        }
                        EventType::Disconnected => eprintln!("gamepad: - {}", gilrs.gamepad(ev.id).name()),
                        _ => {}
                    }
                }
                // the strongest push on each axis wins when several pads are in
                let (mut sticks, mut l2, mut r2) = ([0.0f32; 4], 0.0f32, 0.0f32);
                let mut n = 0;
                for (_, g) in gilrs.gamepads() {
                    n += 1;
                    let axes = [Axis::LeftStickX, Axis::LeftStickY, Axis::RightStickX, Axis::RightStickY];
                    for (s, a) in sticks.iter_mut().zip(axes) {
                        let v = g.value(a);
                        if v.abs() > s.abs() {
                            *s = v;
                        }
                    }
                    let trig = |b| g.button_data(b).map_or(0.0, |d| d.value());
                    l2 = l2.max(trig(Button::LeftTrigger2));
                    r2 = r2.max(trig(Button::RightTrigger2));
                }
                shared.pads.store(n, Relaxed);
                let dt = t.elapsed().as_secs_f32().min(0.1);
                t = Instant::now();
                m.tick(dt, sticks, l2, r2, &shared, &mut send);
                std::thread::sleep(Duration::from_millis(8));
            }
        })
        .expect("gamepad thread");
}

#[cfg(not(feature = "gamepad"))]
pub fn spawn(_tx: crate::midi::Tx, _shared: std::sync::Arc<Shared>, _status: std::sync::Arc<crate::export::Status>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(f: impl FnOnce(&mut dyn FnMut(Out))) -> Vec<Out> {
        let mut v = Vec::new();
        f(&mut |o| v.push(o));
        v
    }

    #[test]
    fn face_buttons_touch_and_let_go_of_the_same_point() {
        let s = Shared::new();
        s.circuit.store(9, Relaxed);
        let mut m = PadMapper::new(1);
        let out = collect(|o| m.press(Btn::East, &s, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::Touch(9 << 5 | 1, 0.9))]);
        // move bank and circuit while it's held
        collect(|o| m.press(Btn::Right, &s, &mut |x| o(x)));
        collect(|o| m.press(Btn::Up, &s, &mut |x| o(x)));
        assert_eq!(s.circuit.load(Relaxed), 10, "d-pad stays on the back of the board");
        let out = collect(|o| m.release(Btn::East, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::Release(9 << 5 | 1))]);
        // the next press uses the new bank and circuit
        let out = collect(|o| m.press(Btn::North, &s, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::Touch(10 << 5 | 7, 0.9))]);
    }

    #[test]
    fn dpad_wraps_and_l1_flips() {
        let s = Shared::new();
        let mut m = PadMapper::new(1);
        collect(|o| m.press(Btn::Down, &s, &mut |x| o(x)));
        assert_eq!(s.circuit.load(Relaxed), 7);
        collect(|o| m.press(Btn::L1, &s, &mut |x| o(x)));
        assert_eq!(s.circuit.load(Relaxed), 15);
        collect(|o| m.press(Btn::Left, &s, &mut |x| o(x)));
        let out = collect(|o| m.press(Btn::South, &s, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::Touch(15 << 5 | 28, 0.9))], "bank 7 is points 28..31");
    }

    #[test]
    fn sticks_push_bend_points_and_leave_them() {
        let s = Shared::new();
        s.knobs[1].store(50f32.to_bits(), Relaxed);
        let mut m = PadMapper::new(1);
        let mut last = 0.0;
        for _ in 0..10 {
            let out = collect(|o| m.tick(0.01, [1.0, 0.05, 0.0, 0.0], 0.0, 0.0, &s, &mut |x| o(x)));
            assert_eq!(out.len(), 1, "only the tilted axis moves: {out:?}");
            if let Out::Cmd(Command::Knob(1, v)) = out[0] {
                assert!(v > last);
                last = v;
            } else {
                panic!("{out:?}");
            }
        }
        assert!((last - 57.0).abs() < 0.01, "0.1 s at full tilt: {last}");
        let out = collect(|o| m.tick(0.01, [0.0; 4], 0.0, 0.0, &s, &mut |x| o(x)));
        assert!(out.is_empty(), "let go: nothing moves");
    }

    #[test]
    fn triggers_stutter_and_spark() {
        let s = Shared::new();
        let mut m = PadMapper::new(1);
        let out = collect(|o| m.tick(0.01, [0.0; 4], 0.8, 0.0, &s, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::SetStutterHold(true))]);
        assert!(collect(|o| m.tick(0.01, [0.0; 4], 0.45, 0.0, &s, &mut |x| o(x))).is_empty());
        let out = collect(|o| m.tick(0.01, [0.0; 4], 0.1, 0.0, &s, &mut |x| o(x)));
        assert_eq!(out, vec![Out::Cmd(Command::SetStutterHold(false))]);
        let out = collect(|o| m.tick(0.01, [0.0; 4], 0.0, 1.0, &s, &mut |x| o(x)));
        assert!(out.contains(&Out::Cmd(Command::Spark(1.0))));
        assert!(collect(|o| m.tick(0.01, [0.0; 4], 0.0, 1.0, &s, &mut |x| o(x))).is_empty(), "not every tick");
    }

    #[test]
    fn menu_buttons() {
        let s = Shared::new();
        let mut m = PadMapper::new(1);
        let one = |m: &mut PadMapper, b| collect(|o| m.press(b, &s, &mut |x| o(x)));
        assert_eq!(one(&mut m, Btn::Start), vec![Out::Cmd(Command::TogglePlaying)]);
        assert!(matches!(one(&mut m, Btn::Select)[..], [Out::Cmd(Command::Roll(_))]));
        assert_eq!(one(&mut m, Btn::Mode), vec![Out::Cmd(Command::Panic)]);
        assert_eq!(one(&mut m, Btn::R1), vec![Out::Cmd(Command::SetLatch(true))]);
        assert_eq!(collect(|o| m.release(Btn::R1, &mut |x| o(x))), vec![Out::Cmd(Command::SetLatch(false))]);
    }
}
