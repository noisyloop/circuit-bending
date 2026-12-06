//! The audio thread. It owns the engine; everyone else talks to it through
//! lock-free queues and reads its state back through atomics.

use bent_core::{Command, Engine, MAX_STEPS};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use rtrb::{Consumer, Producer};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub const FLAG_PLAYING: u32 = 1;
pub const FLAG_RECORDING: u32 = 2;
pub const FLAG_LATCH: u32 = 4;
pub const FLAG_EXT_CLOCK: u32 = 8;
pub const FLAG_BRIDGED: u32 = 16;
pub const EMPTY: u16 = u16::MAX;

/// What the UI can see of the engine.
pub struct Shared {
    /// step | len << 8 | flags << 16
    pub state: AtomicU32,
    /// last touched contact, or EMPTY
    pub last: AtomicU16,
    pub pattern: [AtomicU16; MAX_STEPS],
    pub knobs: [AtomicU32; 6],
    pub volume: AtomicU32,
    pub sample_rate: AtomicU32,
    pub midi_ports: AtomicU32,
    /// Gamepads plugged in.
    pub pads: AtomicU32,
    /// Bumped whenever a MIDI controller or gamepad is played (wakes the kiosk).
    pub activity: AtomicU32,
    /// The circuit the letter keys, DJ pads and gamepad touch: 0..8 front,
    /// 8..16 back. Anyone may change it.
    pub circuit: AtomicU8,
    pub audio_ok: AtomicBool,
    /// While true the audio thread copies every sample to the take recorder.
    pub taking: AtomicBool,
    /// Samples the recorder could not keep up with (should stay 0).
    pub take_dropped: AtomicU32,
}

impl Shared {
    pub fn new() -> Self {
        Shared {
            state: AtomicU32::new(0),
            last: AtomicU16::new(EMPTY),
            pattern: std::array::from_fn(|_| AtomicU16::new(EMPTY)),
            knobs: std::array::from_fn(|_| AtomicU32::new(0)),
            volume: AtomicU32::new(0),
            sample_rate: AtomicU32::new(0),
            midi_ports: AtomicU32::new(0),
            pads: AtomicU32::new(0),
            activity: AtomicU32::new(0),
            circuit: AtomicU8::new(0),
            audio_ok: AtomicBool::new(false),
            taking: AtomicBool::new(false),
            take_dropped: AtomicU32::new(0),
        }
    }
    pub fn knob(&self, i: usize) -> f32 {
        f32::from_bits(self.knobs[i].load(Relaxed))
    }
}

/// Where the audio thread sends copies of what it plays.
pub struct Taps {
    pub scope: Producer<f32>,
    pub take: Producer<f32>,
}

/// Everything that lives on the audio thread.
pub struct Runner {
    engine: Box<Engine>,
    ui: Consumer<Command>,
    midi: Consumer<Command>,
    taps: Taps,
    shared: Arc<Shared>,
    scratch: Vec<f32>,
}

impl Runner {
    pub fn new(
        sr: u32,
        ui: Consumer<Command>,
        midi: Consumer<Command>,
        taps: Taps,
        shared: Arc<Shared>,
    ) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(1);
        shared.sample_rate.store(sr, Relaxed);
        let r = Runner {
            engine: Box::new(Engine::new(sr as f32, seed)),
            ui,
            midi,
            taps,
            shared,
            scratch: vec![0.0; 1024],
        };
        r.publish();
        r
    }

    fn drain(&mut self) {
        while let Ok(c) = self.ui.pop() {
            self.engine.command(c);
        }
        while let Ok(c) = self.midi.pop() {
            self.engine.command(c);
        }
    }

    /// Render `frames` mono samples into the scratch buffer (at most its length).
    fn render(&mut self, frames: usize) -> usize {
        let n = frames.min(self.scratch.len());
        self.engine.process(&mut self.scratch[..n]);
        for &s in &self.scratch[..n] {
            if self.taps.scope.push(s).is_err() {
                break; // UI is behind; the scope can miss a few
            }
        }
        if self.shared.taking.load(Relaxed) {
            // the writer thread does the disk I/O; we only copy
            let free = self.taps.take.slots();
            let keep = n.min(free);
            if let Ok(chunk) = self.taps.take.write_chunk_uninit(keep) {
                chunk.fill_from_iter(self.scratch[..keep].iter().copied());
            }
            if keep < n {
                self.shared.take_dropped.fetch_add((n - keep) as u32, Relaxed);
            }
        }
        n
    }

    fn publish(&self) {
        let e = &self.engine;
        let s = &self.shared;
        let mut flags = 0;
        if e.playing() {
            flags |= FLAG_PLAYING;
        }
        if e.recording() {
            flags |= FLAG_RECORDING;
        }
        if e.latch() {
            flags |= FLAG_LATCH;
        }
        if e.ext_clock() {
            flags |= FLAG_EXT_CLOCK;
        }
        if e.bridged() {
            flags |= FLAG_BRIDGED;
        }
        s.state.store(
            e.step() as u32 | (e.loop_len() as u32) << 8 | flags << 16,
            Relaxed,
        );
        s.last.store(e.last_byte().map_or(EMPTY, |b| b as u16), Relaxed);
        let pat = e.pattern();
        for (i, slot) in s.pattern.iter().enumerate() {
            let v = pat.get(i).copied().flatten().map_or(EMPTY, |b| b as u16);
            slot.store(v, Relaxed);
        }
        for (i, k) in e.knobs().iter().enumerate() {
            s.knobs[i].store(k.to_bits(), Relaxed);
        }
        s.volume.store(e.volume().to_bits(), Relaxed);
    }

    /// Fill an interleaved device buffer, same signal on every channel.
    pub fn fill<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T], channels: usize) {
        self.drain();
        let mut frames = data.len() / channels;
        let mut at = 0;
        while frames > 0 {
            let n = self.render(frames);
            for i in 0..n {
                let v = T::from_sample(self.scratch[i]);
                for c in 0..channels {
                    data[(at + i) * channels + c] = v;
                }
            }
            at += n;
            frames -= n;
        }
        self.publish();
    }
}

/// Keeps the audio running. Dropping it stops the sound.
pub enum Output {
    Device(#[allow(dead_code)] cpal::Stream),
    Silent(#[allow(dead_code)] std::thread::JoinHandle<()>),
}

/// Open the default output (PipeWire/Pulse/ALSA via cpal). If there is no
/// sound card the engine still runs in real time, silently, so the UI works.
pub fn start(
    ui: Consumer<Command>,
    midi: Consumer<Command>,
    taps: Taps,
    shared: Arc<Shared>,
) -> Output {
    let host = cpal::default_host();
    let attempt = (|| {
        let device = host.default_output_device().ok_or("no output device")?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        Ok::<_, String>((device, format, config))
    })();
    let (device, format, config) = match attempt {
        Ok(v) => v,
        Err(e) => {
            eprintln!("audio: {e}; running silently");
            return silent(Runner::new(48_000, ui, midi, taps, shared));
        }
    };

    let channels = config.channels as usize;
    // The mutex is only ever touched by the audio callback (never contended);
    // it exists so the engine can be taken back if the device refuses to open.
    let runner = Arc::new(Mutex::new(Runner::new(config.sample_rate.0, ui, midi, taps, shared.clone())));
    let err = |e: cpal::StreamError| eprintln!("audio: {e}");
    macro_rules! build {
        ($t:ty) => {{
            let r = runner.clone();
            device.build_output_stream(
                &config,
                move |data: &mut [$t], _| match r.try_lock() {
                    Ok(mut r) => r.fill(data, channels),
                    Err(_) => data.fill(<$t>::EQUILIBRIUM),
                },
                err,
                None,
            )
        }};
    }
    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::U16 => build!(u16),
        cpal::SampleFormat::I32 => build!(i32),
        other => Err(cpal::BuildStreamError::StreamConfigNotSupported).map_err(|e| {
            eprintln!("audio: sample format {other:?} not supported");
            e
        }),
    };
    let stream = stream.map_err(|e| e.to_string()).and_then(|s| s.play().map(|_| s).map_err(|e| e.to_string()));
    match stream {
        Ok(s) => {
            shared.audio_ok.store(true, Relaxed);
            eprintln!("audio: {} Hz, {} ch, {:?}", config.sample_rate.0, channels, format);
            Output::Device(s)
        }
        Err(e) => {
            eprintln!("audio: {e}; running silently");
            // the failed stream's closure is gone, so we hold the only reference
            match Arc::try_unwrap(runner) {
                Ok(m) => silent(m.into_inner().unwrap_or_else(|p| p.into_inner())),
                Err(_) => Output::Silent(std::thread::spawn(|| {})),
            }
        }
    }
}

fn silent(mut runner: Runner) -> Output {
    let sr = runner.shared.sample_rate.load(Relaxed) as u64;
    Output::Silent(std::thread::spawn(move || {
        let block = 480;
        let mut sink = vec![0.0f32; block];
        let start = std::time::Instant::now();
        let mut done: u64 = 0;
        loop {
            runner.fill(&mut sink, 1);
            done += block as u64;
            let due = std::time::Duration::from_micros(done * 1_000_000 / sr);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }))
}
