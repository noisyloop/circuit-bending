//! Render a few seconds of the engine to a WAV, no sound card needed.
//! cargo run --release -p bent-core --example render -- out.wav 20

use bent_core::{Command, Engine};
use std::io::Write;

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "bent.wav".into());
    let secs: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10.0);
    let sr = 48_000u32;
    let n = (secs * sr as f32) as usize;

    let mut e = Box::new(Engine::new(sr as f32, 0xC0FFEE));
    e.command(Command::SetPlaying(true));
    let mut out = vec![0.0f32; n];
    let block = 256;
    for (i, chunk) in out.chunks_mut(block).enumerate() {
        // sweep the bend points around so one render hears most of the board
        let t = (i * block) as f32 / sr as f32;
        e.command(Command::Knob(1, 50.0 + 40.0 * (t * 0.31).sin()));
        e.command(Command::Knob(2, 50.0 + 45.0 * (t * 0.17).sin()));
        e.command(Command::Knob(4, 40.0 + 40.0 * (t * 0.23).sin()));
        e.process(chunk);
    }

    let mut f = std::fs::File::create(&path)?;
    let data = (n * 2) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&sr.to_le_bytes())?;
    f.write_all(&(sr * 2).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    let mut bytes = Vec::with_capacity(n * 2);
    for s in out {
        bytes.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
    }
    f.write_all(&bytes)?;
    println!("wrote {path} ({secs} s)");
    Ok(())
}
