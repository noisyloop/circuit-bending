# circuit-bending

A live circuit-bent noise instrument for Linux, written in Rust.

The back is off the toy. Sixteen broken circuits sit on the board, eight on
each side. On the front: **BYTEBEAT**, **CHIRP**, **SAMPLE+HOLD**, **RING**,
**STUCK BUFFER**, **FM SCREAM**, **DEAD BATTERY** and **SHORT CIRCUIT**. Flip it
over for **VOWEL BUZZ**, **BROKEN STRING**, **CHAOS**, **LFSR NOISE**,
**TOY ORGAN**, **SIREN**, **BENT KICK** and **METAL**. Each circuit has 32
places you can touch it.
Your keyboard is the board and your mouse is your hand. A MIDI controller is
welcome but never needed.

It is a simulation: everything is generated in software. It never touches real
hardware, needs no root, and the output always runs through a DC blocker and a
limiter.

## Download

**[circuit-bending-x86_64-linux](https://github.com/noisyloop/circuit-bending/releases/latest/download/circuit-bending-x86_64-linux)**
is the whole program in one file. There's nothing to install. Download it, then:

```sh
chmod +x circuit-bending-x86_64-linux
./circuit-bending-x86_64-linux
```

Or right-click it, tick *Allow executing as program* under Properties, and
double-click it.

It runs on 64-bit Linux (x86_64) with glibc 2.35 or newer: Ubuntu 22.04+,
Debian 12+, Fedora 36+, Arch, CachyOS, Mint 21+ and the like. It uses ALSA and
libxkbcommon-x11, which desktop systems already have. If a minimal system can't
open a window, install `libxkbcommon-x11`.

## Play

| Keyboard | |
|---|---|
| `1`–`8` | pick a circuit |
| `9` | flip the board over: 8 more circuits on the back |
| `Q`…`P`, `A`…`;`, `Z`…`/`, `-`, `=` | touch one of its 32 points (hold) |
| two or more held | bridge them: the circuits ring-modulate each other |
| `Shift` (hold) | latch: contacts stay touched after you let go |
| `Tab` (hold) | every step stutters |
| `Enter` | play / stop the loop |
| `Space` | SHORT IT: fill the loop with random contacts |
| `\` | **stuck? roll the dice:** a fresh groove that starts playing |
| `` ` `` | record: held contacts are written into the loop |
| `Backspace` | burn out the current step |
| `PgUp` / `PgDn` | loop longer / shorter (1–64 steps) |
| `0` | bend points back to normal |
| `↑` / `↓` | volume |
| `Esc` | panic: silence everything |
| `F1`–`F6` + wheel | turn that bend point |
| `F9` | record a take; press again to save it |
| `F8` | bounce the loop to a 1-minute WAV |
| `F10` / `F11` / `Ctrl+Q` | help / fullscreen / quit |

| Mouse | |
|---|---|
| left drag | sparks; X = pitch wire, Y = bit rot |
| shaking while dragging | pushes it into feedback |
| right drag | stutter; X = sample starve |
| middle click | SHORT IT |
| wheel | clock |

Keys are read by position, so the layout works on any keyboard.

### Stuck? Roll the dice

`\` writes a new loop and plays it right away. Unlike SHORT IT, which is pure
noise, a roll sounds like a groove: a short motif on two or three circuits and
a handful of touch points, repeated with a few rests and small mutations, and
the bend points are set somewhere playable to match. Keep pressing until
something grabs you, then play over it, record into it (`` ` ``), or burn out
the steps you don't like (`Backspace`).

### The back of the board

| | |
|---|---|
| VOWEL BUZZ | a buzzing saw through two vowel formants that glide over the step |
| BROKEN STRING | a plucked string with a loose bridge; some points drop it an octave |
| CHAOS | the logistic map, sample-held at the pitch: from a wobble to pure chaos |
| LFSR NOISE | an old console's noise channel; odd points use the short, tonal loop |
| TOY ORGAN | three wobbly squares in a chord: major, minor, sus or diminished |
| SIREN | a triangle swept up and down by a fast LFO |
| BENT KICK | a sine dropping fast in pitch, overdriven: drums for your loops |
| METAL | six squares at clashing ratios, like a cymbal or a struck pipe |

### Export

- **F9 (take):** records exactly what you hear, knob moves and all, as a 16-bit
  mono WAV. Press F9 again to save. It stops itself after an hour, and
  quitting mid-take still saves a valid file.
- **F8 (bounce):** renders the current loop offline in the background, about a
  minute of whole passes, with the bend points drifting a little each pass. You
  can keep playing while it renders.

Files go to `<XDG music dir>/circuit-bending/` (usually `~/Music/circuit-bending/`),
or to `$CIRCUIT_BENDING_DIR` if set. The audio thread never touches the disk:
a separate writer thread does, so recording can't cause clicks.

### Bend points

CLOCK (step length), PITCH WIRE, BIT ROT, SAMPLE STARVE, FEEDBACK LOOP, STUTTER.

### MIDI (optional)

Controllers are picked up automatically, including ones plugged in while it runs.

- **Notes:** note *n* touches point *n*×2 (16 notes per circuit). Channel 1 plays the
  front of the board, channel 2 the back. Velocity sets drive.
- **Pitch bend:** the pitch wire, ±1 octave.
- **CC 20–25:** the six bend points. **CC 1:** feedback.
- **Learn:** hold `F1`–`F6` and move any knob on the controller.
- **Clock / Start / Stop:** the loop follows your drum machine in sixteenths.

## Build

```sh
# Arch / CachyOS
sudo pacman -S --needed rust alsa-lib libxkbcommon-x11
cargo run --release
```

Or install it as a package (it then shows up in pacman-based package managers too):

```sh
cd pkg && makepkg -si
```

On CachyOS you can tune it for your CPU by adding `RUSTFLAGS="-C target-cpu=x86-64-v3"`
(or `native`) to `makepkg.conf`.

Sound goes out through PipeWire (via its ALSA plugin, `pipewire-alsa`, which
CachyOS ships by default). With no sound card it still runs, silently, which is
handy for testing the UI.

### Prebuilt

Every push to `main` is built on an Arch Linux container by GitHub Actions
(the **build** workflow). Its artifacts hold a tarball with the binary and a
`.pkg.tar.zst`:

```sh
sudo pacman -U circuit-bending-*.pkg.tar.zst
```

The **Standalone binary** job builds the single-file download on Ubuntu 22.04,
so it works with older glibc versions.

Merging into `main` releases automatically: if the `version` in `Cargo.toml`
hasn't been released yet, all three files are published on the Releases page
as `v<version>`, and that's where the download link above points. To cut a new
release, bump the version and merge. Pushing a `v*` tag also releases.

## Leave it running for anyone

```sh
circuit-bending --kiosk
```

Kiosk mode:

- runs fullscreen and can't be closed by accident (`Ctrl+Alt+Shift+Q` quits)
- caps the volume
- turns off exporting, so strangers can't fill the disk
- after 3 minutes untouched, rolls the dice and plays itself until someone walks up, then hands control back with the bend points reset

To boot straight into it with [cage](https://github.com/cage-kiosk/cage):

```sh
sudo pacman -S cage
sudo systemctl enable --now circuit-bending-kiosk@<user>.service
```

## Layout

```
crates/bent-core        no_std sound engine: 16 circuits, bend chain, sequencer, dice.
                        No allocation, no OS, so it can move to a microcontroller later.
crates/circuit-bending  the Linux app: audio (cpal), MIDI (midir), window (winit + softbuffer)
pkg/                    PKGBUILD, .desktop entry, kiosk service
```

Render a test file without a sound card:

```sh
cargo run --release -p bent-core --example render -- out.wav 20
```

Build without MIDI: `cargo build --release --no-default-features`.
