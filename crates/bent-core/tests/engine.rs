use bent_core::{Command, Engine, Voice, Rng};

fn finite_and_bounded(buf: &[f32]) {
    for &s in buf {
        assert!(s.is_finite(), "non-finite sample");
        assert!(s.abs() <= 0.95 + 1e-6, "sample out of range: {s}");
    }
}

#[test]
fn every_byte_is_a_sound() {
    let mut r = Rng::new(1);
    let mut v = Box::new(Voice::new());
    for byte in 0..=255u8 {
        v.trigger(byte, 4800, 48_000.0, 1.0, byte % 3 == 0, &mut r);
        let mut energy = 0.0;
        while v.is_active() {
            let s = v.next(1.0, &mut r);
            assert!(s.is_finite() && s.abs() <= 2.5, "byte {byte}: {s}");
            energy += s * s;
        }
        assert!(energy > 0.0, "byte {byte} is silent");
    }
}

#[test]
fn extreme_knobs_stay_sane() {
    let mut e = Box::new(Engine::new(48_000.0, 7));
    e.command(Command::SetPlaying(true));
    let mut buf = vec![0.0; 48_000];
    for corner in [0.0f32, 100.0] {
        for k in 0..6 {
            e.command(Command::Knob(k, corner));
        }
        e.command(Command::FeedbackBoost(1.0));
        e.command(Command::Spark(1.0));
        e.command(Command::PitchBend(if corner > 0.0 { 1.0 } else { -1.0 }));
        e.process(&mut buf);
        finite_and_bounded(&buf);
    }
}

#[test]
fn touching_sounds_immediately_and_bridges() {
    let mut e = Box::new(Engine::new(48_000.0, 3));
    let mut buf = vec![0.0; 512];
    e.process(&mut buf);
    assert!(buf.iter().all(|&s| s.abs() < 1e-3), "silent while stopped and untouched");

    e.command(Command::Touch(0b101_00011, 1.0));
    e.process(&mut buf);
    assert!(buf.iter().any(|&s| s.abs() > 0.01), "touch is heard in the first block");
    assert_eq!(e.last_byte(), Some(0b101_00011));

    e.command(Command::Touch(0b011_00100, 1.0));
    let mut long = vec![0.0; 48_000];
    e.process(&mut long);
    assert!(e.bridged());

    e.command(Command::Release(0b101_00011));
    e.command(Command::Release(0b011_00100));
    e.process(&mut long);
    assert!(!e.bridged());
}

#[test]
fn latch_keeps_contacts_and_record_writes_the_loop() {
    let mut e = Box::new(Engine::new(48_000.0, 9));
    e.command(Command::SetLatch(true));
    e.command(Command::SetPlaying(true));
    e.command(Command::SetRecording(true));
    e.command(Command::Touch(42, 1.0));
    e.command(Command::Release(42));
    let mut buf = vec![0.0; 48_000 * 4];
    e.process(&mut buf);
    assert!(e.pattern().iter().all(|s| *s == Some(42)), "latched contact recorded over the loop");
    e.command(Command::SetLatch(false));
    e.command(Command::SetRecording(false));
    e.command(Command::BurnStep);
    assert!(e.pattern().iter().any(|s| s.is_none()));
}

#[test]
fn midi_clock_drives_steps() {
    let mut e = Box::new(Engine::new(48_000.0, 5));
    e.command(Command::ClockStart);
    let mut buf = vec![0.0; 1000]; // 120 bpm: a tick every 1000 samples
    for _ in 0..(6 * 8) {
        e.command(Command::ClockTick);
        e.process(&mut buf);
    }
    assert!(e.ext_clock());
    assert_eq!(e.step(), 7, "8 sixteenths played");
    let mut quiet = vec![0.0; 48_000];
    e.process(&mut quiet);
    assert!(!e.ext_clock(), "clock times out when the drum machine stops");
}
