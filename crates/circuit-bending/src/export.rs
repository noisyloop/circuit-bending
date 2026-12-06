//! Getting sound out: a live take (F9) and a bounce of the loop (F8).
//! All disk I/O happens here, on its own threads, never on the audio thread.

use crate::audio::{Shared, EMPTY};
use bent_core::{Command, Engine, MAX_STEPS};
use rtrb::Consumer;
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A take stops itself after an hour so a forgotten recording can't fill the disk.
pub const MAX_TAKE_SECS: u32 = 60 * 60;
/// A bounce is the loop repeated for at least this long.
pub const BOUNCE_SECS: f32 = 60.0;

/* ---------------------------------------------------------------- WAV */

/// 16-bit mono PCM WAV, written as it goes; the sizes are patched in at the end.
pub struct WavWriter {
    out: BufWriter<File>,
    frames: u32,
}

impl WavWriter {
    pub fn create(path: &Path, sr: u32) -> io::Result<Self> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
        out.write_all(&16u32.to_le_bytes())?;
        out.write_all(&1u16.to_le_bytes())?; // PCM
        out.write_all(&1u16.to_le_bytes())?; // mono
        out.write_all(&sr.to_le_bytes())?;
        out.write_all(&(sr * 2).to_le_bytes())?;
        out.write_all(&2u16.to_le_bytes())?;
        out.write_all(&16u16.to_le_bytes())?;
        out.write_all(b"data\0\0\0\0")?;
        Ok(WavWriter { out, frames: 0 })
    }

    pub fn push(&mut self, samples: &[f32]) -> io::Result<()> {
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            self.out.write_all(&v.to_le_bytes())?;
        }
        self.frames += samples.len() as u32;
        Ok(())
    }

    pub fn seconds(&self, sr: u32) -> u32 {
        self.frames / sr.max(1)
    }

    pub fn finish(mut self) -> io::Result<()> {
        let data = self.frames * 2;
        self.out.seek(SeekFrom::Start(4))?;
        self.out.write_all(&(36 + data).to_le_bytes())?;
        self.out.seek(SeekFrom::Start(40))?;
        self.out.write_all(&data.to_le_bytes())?;
        self.out.flush()
    }
}

/* ---------------------------------------------------------------- where files go */

/// $CIRCUIT_BENDING_DIR, else <XDG music dir>/circuit-bending, else ~/Music/circuit-bending.
pub fn out_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CIRCUIT_BENDING_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let music = std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let v = l.trim().strip_prefix("XDG_MUSIC_DIR=")?.trim_matches('"');
                let v = v.replace("$HOME", &home.to_string_lossy());
                Some(PathBuf::from(v))
            })
        })
        .filter(|p| *p != home)
        .unwrap_or_else(|| home.join("Music"));
    music.join("circuit-bending")
}

/// YYYYMMDD-HHMMSS (UTC), without pulling in a date crate.
fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem / 60 % 60, rem % 60)
}

fn new_file(kind: &str) -> io::Result<PathBuf> {
    let dir = out_dir();
    std::fs::create_dir_all(&dir)?;
    let base = format!("circuit-bending-{}-{kind}", stamp());
    let mut path = dir.join(format!("{base}.wav"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base}-{n}.wav"));
        n += 1;
    }
    Ok(path)
}

/// ~/... for display.
pub fn pretty(p: &Path) -> String {
    let s = p.to_string_lossy().into_owned();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && s.starts_with(&h) => format!("~{}", &s[h.len()..]),
        _ => s,
    }
}

/* ---------------------------------------------------------------- status for the UI */

pub struct Status {
    /// Seconds recorded in the current take.
    pub take_secs: AtomicU32,
    /// Bounce progress 0..=100, or 0 when idle.
    pub bounce_pct: AtomicU32,
    pub bouncing: AtomicBool,
    /// A take file is open.
    pub writing: AtomicBool,
    /// Last message and when it was set.
    pub toast: Mutex<Option<(String, Instant)>>,
}

impl Status {
    pub fn new() -> Self {
        Status {
            take_secs: AtomicU32::new(0),
            bounce_pct: AtomicU32::new(0),
            bouncing: AtomicBool::new(false),
            writing: AtomicBool::new(false),
            toast: Mutex::new(None),
        }
    }
    pub fn say(&self, msg: impl Into<String>) {
        let msg = msg.into();
        eprintln!("export: {msg}");
        self.note(msg);
    }
    /// Show a message on screen for a few seconds (MIDI, gamepads, exports).
    pub fn note(&self, msg: impl Into<String>) {
        if let Ok(mut t) = self.toast.lock() {
            *t = Some((msg.into(), Instant::now()));
        }
    }
}

/* ---------------------------------------------------------------- live take */

/// The take writer: opens a file when `shared.taking` goes on, closes it when it goes off.
pub fn spawn_take_writer(mut rx: Consumer<f32>, shared: Arc<Shared>, status: Arc<Status>) {
    std::thread::Builder::new()
        .name("take-writer".into())
        .spawn(move || {
            let mut open: Option<(WavWriter, PathBuf)> = None;
            let mut buf = Vec::with_capacity(16_384);
            loop {
                let on = shared.taking.load(Relaxed);
                let sr = shared.sample_rate.load(Relaxed).max(1);

                if on && open.is_none() {
                    // throw away anything left over from before the take started
                    while rx.pop().is_ok() {}
                    shared.take_dropped.store(0, Relaxed);
                    match new_file("take").and_then(|p| Ok((WavWriter::create(&p, sr)?, p))) {
                        Ok(w) => {
                            status.writing.store(true, Relaxed);
                            open = Some(w);
                        }
                        Err(e) => {
                            shared.taking.store(false, Relaxed);
                            status.say(format!("CAN'T RECORD: {e}"));
                        }
                    }
                }

                buf.clear();
                while let Ok(s) = rx.pop() {
                    buf.push(s);
                }

                if let Some((w, path)) = open.as_mut() {
                    if let Err(e) = w.push(&buf) {
                        shared.taking.store(false, Relaxed);
                        status.say(format!("RECORDING STOPPED: {e}"));
                    }
                    let secs = w.seconds(sr);
                    status.take_secs.store(secs, Relaxed);
                    if secs >= MAX_TAKE_SECS {
                        shared.taking.store(false, Relaxed);
                    }
                    if !shared.taking.load(Relaxed) {
                        let path = path.clone();
                        let (w, _) = open.take().unwrap();
                        let dropped = shared.take_dropped.load(Relaxed);
                        match w.finish() {
                            Ok(()) if dropped > 0 => status.say(format!(
                                "SAVED {} ({} SAMPLES LOST, DISK TOO SLOW)",
                                pretty(&path),
                                dropped
                            )),
                            Ok(()) => status.say(format!("SAVED {}", pretty(&path))),
                            Err(e) => status.say(format!("SAVE FAILED: {e}")),
                        }
                        status.take_secs.store(0, Relaxed);
                        status.writing.store(false, Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
        .expect("take writer thread");
}

/* ---------------------------------------------------------------- bounce */

/// Render the loop as it is right now, offline, for about a minute: whole
/// passes, each with the bend points drifting a little, like a long take.
pub fn bounce(shared: &Shared, status: Arc<Status>, seed: u32) {
    if status.bouncing.swap(true, Relaxed) {
        return; // one at a time
    }
    let sr = shared.sample_rate.load(Relaxed).max(8_000);
    let len = (((shared.state.load(Relaxed) >> 8) & 0xff) as usize).clamp(1, MAX_STEPS);
    let mut pattern = [None; MAX_STEPS];
    for (i, p) in pattern.iter_mut().enumerate().take(len) {
        let v = shared.pattern[i].load(Relaxed);
        *p = if v == EMPTY { None } else { Some(v) };
    }
    let knobs: [f32; 6] = std::array::from_fn(|i| shared.knob(i));

    std::thread::Builder::new()
        .name("bounce".into())
        .spawn(move || {
            let result = (|| -> io::Result<PathBuf> {
                let path = new_file("loop")?;
                let mut w = WavWriter::create(&path, sr)?;
                let mut e = Box::new(Engine::new(sr as f32, seed));
                e.load(&pattern[..len], knobs);
                e.command(Command::Volume(1.0));
                e.command(Command::SetPlaying(true));
                let pass = e.loop_samples().max(1);
                let passes = ((BOUNCE_SECS * sr as f32) as usize).div_ceil(pass).max(1);
                let mut r = bent_core::Rng::new(seed ^ 0x2545_f491);
                let mut kn = knobs;
                let mut buf = vec![0.0f32; pass];
                for p in 0..passes {
                    if p > 0 {
                        // the clock (knob 0) stays put so every pass is the same length
                        for i in 1..6 {
                            let drift = (r.next_f32() - 0.5) * 16.0 + (knobs[i] - kn[i]) * 0.15;
                            kn[i] = (kn[i] + drift).clamp(0.0, 100.0);
                            e.command(Command::Knob(i as u8, kn[i]));
                        }
                    }
                    e.process(&mut buf);
                    w.push(&buf)?;
                    status.bounce_pct.store(((p + 1) * 100 / passes) as u32, Relaxed);
                }
                w.finish()?;
                Ok(path)
            })();
            match result {
                Ok(p) => status.say(format!("BOUNCED {}", pretty(&p))),
                Err(e) => status.say(format!("BOUNCE FAILED: {e}")),
            }
            status.bounce_pct.store(0, Relaxed);
            status.bouncing.store(false, Relaxed);
        })
        .expect("bounce thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trip() {
        let dir = std::env::temp_dir().join(format!("cb-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.wav");
        let mut w = WavWriter::create(&p, 48_000).unwrap();
        w.push(&[0.0, 0.5, -0.5, 2.0]).unwrap();
        w.finish().unwrap();
        let b = std::fs::read(&p).unwrap();
        assert_eq!(b.len(), 44 + 8);
        assert_eq!(&b[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 36 + 8);
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), 8);
        assert_eq!(i16::from_le_bytes([b[46], b[47]]), 16384);
        assert_eq!(i16::from_le_bytes([b[50], b[51]]), 32767, "clipped, not wrapped");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stamp_looks_like_a_date() {
        let s = stamp();
        assert_eq!(s.len(), 15);
        assert!(s.starts_with("20"));
        assert_eq!(&s[8..9], "-");
    }

    #[test]
    fn bounce_writes_a_minute() {
        let dir = std::env::temp_dir().join(format!("cb-bounce-{}", std::process::id()));
        std::env::set_var("CIRCUIT_BENDING_DIR", &dir);
        let shared = Shared::new();
        shared.sample_rate.store(8_000, Relaxed);
        shared.state.store(8 << 8, Relaxed);
        for i in 0..8 {
            shared.pattern[i].store(i as u16 * 31, Relaxed);
            shared.knobs[i % 6].store(50f32.to_bits(), Relaxed);
        }
        let status = Arc::new(Status::new());
        bounce(&shared, status.clone(), 1);
        let t = Instant::now();
        while status.bouncing.load(Relaxed) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let len = files[0].metadata().unwrap().len();
        assert!(len >= 44 + 8_000 * 2 * 60, "at least a minute: {len}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
