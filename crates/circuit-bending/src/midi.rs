//! Optional MIDI: any controller that shows up is used, nothing is required.
//! Ports are rescanned every two seconds, so you can plug things in while it runs.
//!
//! Notes: note number n touches contact n * 2 (16 notes per circuit), velocity = drive.
//! Channel 1 plays the front of the board, channel 2 the back.
//! Pitch bend: the pitch wire, +-1 octave.
//! CC 20..25 (and CC 1 = feedback) move the six bend points by default.
//! Hold F1..F6 and move any knob on the controller to learn it.
//! Clock / start / stop: the loop follows a drum machine.

use crate::audio::Shared;
use bent_core::Command;
use rtrb::Producer;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering::Relaxed};
use std::sync::Arc;

pub const NO_KNOB: u8 = 255;

pub struct Learn {
    /// Which bend point the next CC binds to, or -1.
    pub target: AtomicI32,
    pub cc: [AtomicU8; 128],
}

impl Learn {
    pub fn new() -> Self {
        let l = Learn {
            target: AtomicI32::new(-1),
            cc: std::array::from_fn(|_| AtomicU8::new(NO_KNOB)),
        };
        for k in 0..6 {
            l.cc[20 + k].store(k as u8, Relaxed);
        }
        l.cc[1].store(4, Relaxed);
        l
    }
}

/// Turn one MIDI message into engine commands.
#[cfg_attr(not(feature = "midi"), allow(dead_code))]
pub fn parse(msg: &[u8], learn: &Learn, mut send: impl FnMut(Command)) {
    let Some(&status) = msg.first() else { return };
    match status {
        0xF8 => return send(Command::ClockTick),
        0xFA | 0xFB => return send(Command::ClockStart),
        0xFC => return send(Command::ClockStop),
        _ => {}
    }
    if msg.len() < 3 {
        return;
    }
    let (a, b) = (msg[1] & 0x7F, msg[2] & 0x7F);
    // channel 2 reaches round the back of the board
    let side = if status & 0x0F == 1 { 256 } else { 0 };
    let contact = side | (a as u16) << 1;
    match status & 0xF0 {
        0x90 if b > 0 => send(Command::Touch(contact, b as f32 / 127.0)),
        0x80 | 0x90 => send(Command::Release(contact)),
        0xB0 => {
            let t = learn.target.load(Relaxed);
            if (0..6).contains(&t) {
                learn.cc[a as usize].store(t as u8, Relaxed);
            }
            let k = learn.cc[a as usize].load(Relaxed);
            if k != NO_KNOB {
                send(Command::Knob(k, b as f32 * 100.0 / 127.0));
            }
        }
        0xE0 => {
            let v = ((b as i32) << 7 | a as i32) - 8192;
            send(Command::PitchBend(v as f32 / 8192.0));
        }
        _ => {}
    }
}

#[cfg(feature = "midi")]
pub fn spawn(tx: Producer<Command>, shared: Arc<Shared>, learn: Arc<Learn>) {
    use midir::{Ignore, MidiInput, MidiInputConnection};

    use std::sync::Mutex;
    let tx = Arc::new(Mutex::new(tx));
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
                            input.ignore(Ignore::SysexAndActiveSense);
                            let tx = tx.clone();
                            let learn = learn.clone();
                            match input.connect(
                                &port,
                                "circuit-bending-in",
                                move |_, msg, _| {
                                    if let Ok(mut tx) = tx.lock() {
                                        parse(msg, &learn, |c| {
                                            let _ = tx.push(c);
                                        });
                                    }
                                },
                                (),
                            ) {
                                Ok(c) => {
                                    eprintln!("midi: + {name}");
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
pub fn spawn(_tx: Producer<Command>, _shared: Arc<Shared>, _learn: Arc<Learn>) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(msg: &[u8], learn: &Learn) -> Vec<Command> {
        let mut v = Vec::new();
        parse(msg, learn, |c| v.push(c));
        v
    }

    #[test]
    fn notes_cc_bend_clock() {
        let l = Learn::new();
        assert_eq!(run(&[0x90, 60, 127], &l), vec![Command::Touch(120, 1.0)]);
        assert_eq!(run(&[0x90, 60, 0], &l), vec![Command::Release(120)]);
        assert_eq!(run(&[0x83, 60, 10], &l), vec![Command::Release(120)]);
        // channel 2 is the back of the board
        assert_eq!(run(&[0x91, 60, 127], &l), vec![Command::Touch(256 + 120, 1.0)]);
        assert_eq!(run(&[0x81, 127, 0], &l), vec![Command::Release(256 + 254)]);
        assert_eq!(run(&[0xB0, 22, 127], &l), vec![Command::Knob(2, 100.0)]);
        assert!(run(&[0xB0, 50, 64], &l).is_empty());
        assert_eq!(run(&[0xE0, 0, 64], &l), vec![Command::PitchBend(0.0)]);
        assert_eq!(run(&[0xF8], &l), vec![Command::ClockTick]);
        assert_eq!(run(&[0xFA], &l), vec![Command::ClockStart]);
    }

    #[test]
    fn learn_binds_a_cc() {
        let l = Learn::new();
        l.target.store(5, Relaxed);
        assert_eq!(run(&[0xB0, 50, 0], &l), vec![Command::Knob(5, 0.0)]);
        l.target.store(-1, Relaxed);
        assert_eq!(run(&[0xB0, 50, 127], &l), vec![Command::Knob(5, 100.0)]);
    }
}
