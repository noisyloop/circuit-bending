//! circuit-bending: a live circuit-bent noise instrument.
//! Keyboard and mouse are the circuit board; MIDI is welcome but never required.
//! It is a simulation: nothing here touches real hardware.

mod audio;
mod export;
mod font;
mod midi;
mod pad;
mod ui;

use bent_core::{Command, Contact};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

const SCOPE_LEN: usize = 4096;
const FRAME: Duration = Duration::from_millis(16);
const ATTRACT_AFTER: Duration = Duration::from_secs(180);
const KIOSK_MAX_VOLUME: f32 = 0.7;

/// The letter keys are the 32 touch points of the chosen circuit (physical
/// positions, so it works on any keyboard layout).
const POINTS: [KeyCode; 32] = {
    use KeyCode::*;
    [
        KeyQ, KeyW, KeyE, KeyR, KeyT, KeyY, KeyU, KeyI, KeyO, KeyP,
        KeyA, KeyS, KeyD, KeyF, KeyG, KeyH, KeyJ, KeyK, KeyL, Semicolon,
        KeyZ, KeyX, KeyC, KeyV, KeyB, KeyN, KeyM, Comma, Period, Slash,
        Minus, Equal,
    ]
};
const CIRCUIT_KEYS: [KeyCode; 8] = {
    use KeyCode::*;
    [Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8]
};
const KNOB_KEYS: [KeyCode; 6] = {
    use KeyCode::*;
    [F1, F2, F3, F4, F5, F6]
};

struct Opts {
    kiosk: bool,
    fullscreen: bool,
}

struct Gfx {
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
}

struct App {
    opts: Opts,
    gfx: Option<Gfx>,
    fb: Vec<u32>,
    size: (usize, usize),

    tx: rtrb::Producer<Command>,
    scope_rx: rtrb::Consumer<f32>,
    scope: Vec<f32>,
    shared: Arc<audio::Shared>,
    learn: Arc<midi::Learn>,
    export: Arc<export::Status>,
    _audio: audio::Output,

    keys: HashMap<KeyCode, Contact>,
    mods: ModifiersState,
    knob_sel: Option<u8>,
    recording: bool,
    volume: f32,
    help: bool,

    mouse: (f64, f64),
    mouse_t: Instant,
    left: bool,
    right: bool,

    last_input: Instant,
    /// `Shared::activity` as last seen: MIDI and gamepads count as touching it.
    activity: u32,
    attract: bool,
    attract_next: Instant,
    next_frame: Instant,
    seed: u32,
}

impl App {
    fn send(&mut self, c: Command) {
        let _ = self.tx.push(c);
    }

    /// The picked circuit: 0..8 on the front of the board, 8..16 on the back.
    /// It lives in `Shared` because MIDI controllers and gamepads change it too.
    fn circuit(&self) -> u8 {
        self.shared.circuit.load(Relaxed) & 15
    }
    fn set_circuit(&self, c: u8) {
        self.shared.circuit.store(c & 15, Relaxed);
    }

    fn rand(&mut self) -> u32 {
        // xorshift for UI-side randomness (seeds, attract-mode drift)
        let mut s = self.seed;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.seed = s;
        s
    }

    /// Someone touched it. Wake up from attract mode if needed.
    fn touched(&mut self) {
        self.last_input = Instant::now();
        if self.attract {
            self.attract = false;
            self.send(Command::Panic);
            self.send(Command::ResetKnobs);
        }
    }

    fn release_everything(&mut self) {
        let held: Vec<Contact> = self.keys.drain().map(|(_, b)| b).collect();
        for b in held {
            self.send(Command::Release(b));
        }
        self.send(Command::SetLatch(false));
        self.send(Command::SetStutterHold(false));
        self.knob_sel = None;
        self.learn.target.store(-1, Relaxed);
        self.left = false;
        self.right = false;
    }

    fn key(&mut self, el: &ActiveEventLoop, code: KeyCode, down: bool) {
        use KeyCode::*;
        if down {
            self.touched();
        }

        // quitting: Ctrl+Q normally, Ctrl+Alt+Shift+Q in kiosk mode
        if down && code == KeyQ && self.mods.control_key() {
            let chord = self.mods.alt_key() && self.mods.shift_key();
            if !self.opts.kiosk || chord {
                el.exit();
            }
            return;
        }

        if let Some(p) = POINTS.iter().position(|k| *k == code) {
            if down {
                let byte = (self.circuit() as Contact) << 5 | p as Contact;
                self.keys.insert(code, byte);
                self.send(Command::Touch(byte, 0.9));
            } else if let Some(byte) = self.keys.remove(&code) {
                self.send(Command::Release(byte));
            }
            return;
        }
        if let Some(c) = CIRCUIT_KEYS.iter().position(|k| *k == code) {
            if down {
                // stay on whichever side of the board is up
                self.set_circuit((self.circuit() & 8) | c as u8);
            }
            return;
        }
        if let Some(k) = KNOB_KEYS.iter().position(|kk| *kk == code) {
            if down {
                self.knob_sel = Some(k as u8);
                self.learn.target.store(k as i32, Relaxed);
            } else if self.knob_sel == Some(k as u8) {
                self.knob_sel = None;
                self.learn.target.store(-1, Relaxed);
            }
            return;
        }

        match (code, down) {
            (ShiftLeft | ShiftRight, d) => self.send(Command::SetLatch(d)),
            (Tab, d) => self.send(Command::SetStutterHold(d)),
            (Space, true) => {
                let s = self.rand();
                self.send(Command::ShortIt(s));
            }
            (Digit9 | Numpad9, true) => self.set_circuit(self.circuit() ^ 8), // flip the board over
            (Backslash | IntlBackslash, true) => {
                // stuck? a fresh groove, already playing
                let s = self.rand();
                self.send(Command::Roll(s));
            }
            (Enter | NumpadEnter, true) => self.send(Command::TogglePlaying),
            (Backspace | Delete, true) => self.send(Command::BurnStep),
            (Backquote, true) => {
                self.recording = !self.recording;
                self.send(Command::SetRecording(self.recording));
            }
            (PageUp, true) => self.send(Command::LoopLength(1)),
            (PageDown, true) => self.send(Command::LoopLength(-1)),
            (Digit0, true) => self.send(Command::ResetKnobs),
            (ArrowUp, true) => self.nudge_volume(0.05),
            (ArrowDown, true) => self.nudge_volume(-0.05),
            (Escape, true) => {
                self.release_everything();
                self.recording = false;
                self.send(Command::SetRecording(false));
                self.send(Command::Panic);
            }
            (F9, true) if !self.opts.kiosk => {
                let on = !self.shared.taking.load(Relaxed);
                self.shared.taking.store(on, Relaxed);
            }
            (F8, true) if !self.opts.kiosk => {
                let s = self.rand();
                export::bounce(&self.shared, self.export.clone(), s);
            }
            (F10, true) => self.help = !self.help,
            (F11, true) if !self.opts.kiosk => {
                if let Some(g) = &self.gfx {
                    let fs = g.window.fullscreen().is_some();
                    g.window.set_fullscreen(if fs { None } else { Some(Fullscreen::Borderless(None)) });
                }
            }
            _ => {}
        }
    }

    fn nudge_volume(&mut self, d: f32) {
        let max = if self.opts.kiosk { KIOSK_MAX_VOLUME } else { 1.0 };
        self.volume = (self.volume + d).clamp(0.0, max);
        self.send(Command::Volume(self.volume));
    }

    fn mouse_moved(&mut self, x: f64, y: f64) {
        let (w, h) = (self.size.0.max(1) as f64, self.size.1.max(1) as f64);
        let dt = self.mouse_t.elapsed().as_secs_f64().max(0.001);
        let dist = ((x - self.mouse.0).powi(2) + (y - self.mouse.1).powi(2)).sqrt();
        self.mouse = (x, y);
        self.mouse_t = Instant::now();
        let nx = (x / w).clamp(0.0, 1.0) as f32 * 100.0;
        let ny = (y / h).clamp(0.0, 1.0) as f32 * 100.0;
        if self.left {
            self.send(Command::Knob(1, nx));
            self.send(Command::Knob(2, ny));
            // shaking the board pushes it into feedback
            let speed = (dist / w / dt) as f32;
            self.send(Command::FeedbackBoost((speed * 0.01).min(0.04)));
        }
        if self.right {
            self.send(Command::Knob(3, nx));
        }
        if self.left || self.right || dist > 40.0 {
            self.touched();
        }
    }

    fn button(&mut self, b: MouseButton, down: bool) {
        if down {
            self.touched();
        }
        match b {
            MouseButton::Left => {
                self.left = down;
                if down {
                    self.send(Command::Spark(0.8));
                    let (x, y) = self.mouse;
                    self.mouse_moved(x, y);
                }
            }
            MouseButton::Right => {
                self.right = down;
                self.send(Command::SetStutterHold(down));
                if down {
                    let (x, y) = self.mouse;
                    self.mouse_moved(x, y);
                }
            }
            MouseButton::Middle if down => {
                let s = self.rand();
                self.send(Command::ShortIt(s));
            }
            _ => {}
        }
    }

    fn wheel(&mut self, lines: f32) {
        self.touched();
        let k = self.knob_sel.unwrap_or(0);
        let v = self.shared.knob(k as usize) + lines * 4.0;
        self.send(Command::Knob(k, v.clamp(0.0, 100.0)));
    }

    /// Left alone in kiosk mode, it plays itself until somebody walks up.
    fn tick_attract(&mut self) {
        if !self.opts.kiosk {
            return;
        }
        let a = self.shared.activity.load(Relaxed);
        if a != self.activity {
            self.activity = a;
            self.touched();
        }
        let now = Instant::now();
        if !self.attract && now - self.last_input > ATTRACT_AFTER {
            self.release_everything();
            self.attract = true;
            self.attract_next = now;
            let s = self.rand();
            self.send(Command::Panic);
            self.send(Command::Roll(s));
        }
        if self.attract && now >= self.attract_next {
            self.attract_next = now + Duration::from_secs(6);
            for k in 1..6u8 {
                let v = (self.rand() % 70 + 10) as f32;
                self.send(Command::Knob(k, v));
            }
            match self.rand() % 8 {
                0 => {
                    let s = self.rand();
                    self.send(Command::ShortIt(s));
                }
                1 | 2 => {
                    let s = self.rand();
                    self.send(Command::Roll(s));
                }
                _ => {}
            }
        }
    }

    fn redraw(&mut self) {
        while let Ok(s) = self.scope_rx.pop() {
            self.scope.push(s);
        }
        if self.scope.len() > SCOPE_LEN {
            let cut = self.scope.len() - SCOPE_LEN;
            self.scope.drain(..cut);
        }
        let Some(g) = self.gfx.as_mut() else { return };
        let (w, h) = self.size;
        if w == 0 || h == 0 {
            return;
        }
        if self.fb.len() != w * h {
            self.fb = vec![ui::BG; w * h];
        }
        let view = ui::View {
            shared: &self.shared,
            scope: &self.scope,
            circuit: self.shared.circuit.load(Relaxed) & 15,
            knob_sel: self.knob_sel,
            kiosk: self.opts.kiosk,
            attract: self.attract,
            help: self.help,
            take_secs: self.shared.taking.load(Relaxed).then(|| self.export.take_secs.load(Relaxed)),
            bounce_pct: self.export.bouncing.load(Relaxed).then(|| self.export.bounce_pct.load(Relaxed)),
            toast: self
                .export
                .toast
                .lock()
                .ok()
                .and_then(|t| t.clone())
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(6))
                .map(|(m, _)| m),
        };
        ui::draw(&mut ui::Canvas { px: &mut self.fb, w, h }, &view);
        if let Ok(mut buf) = g.surface.buffer_mut() {
            if buf.len() == self.fb.len() {
                buf.copy_from_slice(&self.fb);
                let _ = buf.present();
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title("circuit-bending")
            .with_inner_size(winit::dpi::LogicalSize::new(1100.0, 680.0));
        if self.opts.kiosk || self.opts.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        let window = Rc::new(el.create_window(attrs).expect("open window"));
        let ctx = softbuffer::Context::new(window.clone()).expect("softbuffer context");
        let surface = softbuffer::Surface::new(&ctx, window.clone()).expect("softbuffer surface");
        let sz = window.inner_size();
        self.gfx = Some(Gfx { window, surface });
        self.resize(sz.width, sz.height);
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested if !self.opts.kiosk => el.exit(),
            WindowEvent::Resized(sz) => self.resize(sz.width, sz.height),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Focused(false) => self.release_everything(),
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                if event.repeat {
                    return;
                }
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.key(el, code, event.state == ElementState::Pressed);
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.mouse_moved(position.x, position.y),
            WindowEvent::MouseInput { state, button, .. } => {
                self.button(button, state == ElementState::Pressed)
            }
            WindowEvent::MouseWheel { delta, .. } => self.wheel(match delta {
                MouseScrollDelta::LineDelta(_, y) => y,
                MouseScrollDelta::PixelDelta(p) => (p.y / 30.0) as f32,
            }),
            _ => {}
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        // close a take properly instead of leaving a broken file behind
        self.shared.taking.store(false, Relaxed);
        let t = Instant::now();
        while self.export.writing.load(Relaxed) && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.tick_attract();
        let now = Instant::now();
        if now >= self.next_frame {
            self.next_frame = now + FRAME;
            if let Some(g) = &self.gfx {
                g.window.request_redraw();
            }
        }
        el.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
    }
}

impl App {
    fn resize(&mut self, w: u32, h: u32) {
        self.size = (w as usize, h as usize);
        if let (Some(g), Some(nw), Some(nh)) = (self.gfx.as_mut(), NonZeroU32::new(w), NonZeroU32::new(h)) {
            let _ = g.surface.resize(nw, nh);
        }
    }
}

fn main() {
    let mut opts = Opts { kiosk: false, fullscreen: false };
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--kiosk" => opts.kiosk = true,
            "--fullscreen" | "-f" => opts.fullscreen = true,
            "--version" | "-V" => return println!("circuit-bending {}", env!("CARGO_PKG_VERSION")),
            _ => {
                println!(
                    "circuit-bending: a live circuit-bent noise instrument\n\n\
                     usage: circuit-bending [--fullscreen] [--kiosk]\n\n\
                     --fullscreen  start fullscreen (F11 toggles)\n\
                     --kiosk       fullscreen, can't be closed by accident (Ctrl+Alt+Shift+Q quits),\n\
                     \x20             volume capped, no exporting, plays itself when nobody has touched it\n\
                     \x20             for 3 minutes\n\n\
                     Stuck? Press \\ to roll the dice for a fresh groove. 9 flips the board\n\
                     over to eight more circuits.\n\n\
                     F9 records a take, F8 bounces the loop. Files go to ~/Music/circuit-bending\n\
                     (or $CIRCUIT_BENDING_DIR).\n\n\
                     Press F10 in the app for the controls. MIDI controllers are picked up automatically."
                );
                return;
            }
        }
    }

    let shared = Arc::new(audio::Shared::new());
    let learn = Arc::new(midi::Learn::new());
    let (ui_tx, ui_rx) = rtrb::RingBuffer::new(1024);
    let (midi_tx, midi_rx) = rtrb::RingBuffer::new(1024);
    let (scope_tx, scope_rx) = rtrb::RingBuffer::new(SCOPE_LEN * 4);
    // a few seconds of slack between the audio thread and the disk
    let (take_tx, take_rx) = rtrb::RingBuffer::new(192_000 * 4);
    let export_status = Arc::new(export::Status::new());
    export::spawn_take_writer(take_rx, shared.clone(), export_status.clone());

    let taps = audio::Taps { scope: scope_tx, take: take_tx };
    let output = audio::start(ui_rx, midi_rx, taps, shared.clone());
    // MIDI devices and gamepads share one queue to the audio thread
    let ext_tx = Arc::new(std::sync::Mutex::new(midi_tx));
    midi::spawn(ext_tx.clone(), shared.clone(), learn.clone(), export_status.clone());
    pad::spawn(ext_tx, shared.clone(), export_status.clone());

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() | 1)
        .unwrap_or(1);
    let now = Instant::now();
    let mut app = App {
        volume: if opts.kiosk { KIOSK_MAX_VOLUME } else { 0.8 },
        opts,
        gfx: None,
        fb: Vec::new(),
        size: (0, 0),
        tx: ui_tx,
        scope_rx,
        scope: Vec::with_capacity(SCOPE_LEN * 2),
        shared,
        learn,
        export: export_status,
        _audio: output,
        keys: HashMap::new(),
        mods: ModifiersState::empty(),
        knob_sel: None,
        recording: false,
        help: false,
        mouse: (0.0, 0.0),
        mouse_t: now,
        left: false,
        right: false,
        last_input: now,
        activity: 0,
        attract: false,
        attract_next: now,
        next_frame: now,
        seed,
    };
    let v = app.volume;
    app.send(Command::Volume(v));

    let el = EventLoop::new().expect("no display: circuit-bending needs Wayland or X11");
    el.run_app(&mut app).expect("event loop");
}
