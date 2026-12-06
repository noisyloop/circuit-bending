//! Everything on screen, drawn by hand into a 0x00RRGGBB pixel buffer.

use crate::audio::{Shared, EMPTY, FLAG_BRIDGED, FLAG_EXT_CLOCK, FLAG_LATCH, FLAG_PLAYING, FLAG_RECORDING};
use crate::font;
use bent_core::{circuit_of, CIRCUITS, KNOB_NAMES, NAMES};
use std::sync::atomic::Ordering::Relaxed;

pub const BG: u32 = 0x05_08_06;
const DIM: u32 = 0x1a_2a_1e;
const MID: u32 = 0x3c_6a_48;
const TEXT: u32 = 0xa8_e8_b4;
const HOT: u32 = 0xff_4a_2a;
const TRACE: u32 = 0x5c_ff_7a;

/// One colour per circuit: front of the board, then the back.
pub const CIRCUIT: [u32; CIRCUITS] = [
    0x5c_ff_7a, 0xff_d2_3a, 0x4a_c8_ff, 0xff_5a_c8, 0xc0_c0_c0, 0xff_6a_2a, 0x8a_7a_ff, 0xff_ff_ff,
    0xff_a0_7a, 0xd8_ff_5a, 0x3a_ff_d8, 0xff_3a_6a, 0xff_e8_a8, 0x5a_8a_ff, 0xe0_4a_ff, 0x9a_d8_e8,
];

pub struct Canvas<'a> {
    pub px: &'a mut [u32],
    pub w: usize,
    pub h: usize,
}

impl Canvas<'_> {
    /// Brighter wins: lets traces glow over each other.
    #[inline]
    fn glow(&mut self, x: i32, y: i32, c: u32) {
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            let p = &mut self.px[y as usize * self.w + x as usize];
            *p = max_rgb(*p, c);
        }
    }
    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        for yy in y.max(0)..(y + h).min(self.h as i32) {
            for xx in x.max(0)..(x + w).min(self.w as i32) {
                self.px[yy as usize * self.w + xx as usize] = c;
            }
        }
    }
    fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        self.rect(x, y, w, 1, c);
        self.rect(x, y + h - 1, w, 1, c);
        self.rect(x, y, 1, h, c);
        self.rect(x + w - 1, y, 1, h, c);
    }
    /// Returns the x after the text.
    pub fn text(&mut self, x: i32, y: i32, s: &str, scale: i32, c: u32) -> i32 {
        let mut cx = x;
        for ch in s.chars() {
            let g = font::glyph(ch);
            for (row, bits) in g.iter().enumerate() {
                for col in 0..font::W {
                    if bits & (0x10 >> col) != 0 {
                        self.rect(cx + col as i32 * scale, y + row as i32 * scale, scale, scale, c);
                    }
                }
            }
            cx += (font::W as i32 + 1) * scale;
        }
        cx
    }
    /// Multiply a region towards black: the phosphor slowly lets go.
    fn fade(&mut self, y0: usize, y1: usize, keep: u32) {
        for p in &mut self.px[y0 * self.w..y1.min(self.h) * self.w] {
            let v = *p;
            let r = ((v >> 16) & 0xff) * keep >> 8;
            let g = ((v >> 8) & 0xff) * keep >> 8;
            let b = (v & 0xff) * keep >> 8;
            *p = max_rgb(r << 16 | g << 8 | b, BG);
        }
    }
}

fn max_rgb(a: u32, b: u32) -> u32 {
    ((a & 0xff0000).max(b & 0xff0000)) | ((a & 0xff00).max(b & 0xff00)) | ((a & 0xff).max(b & 0xff))
}

fn scale_c(c: u32, k: u32) -> u32 {
    let r = ((c >> 16) & 0xff) * k >> 8;
    let g = ((c >> 8) & 0xff) * k >> 8;
    let b = (c & 0xff) * k >> 8;
    r << 16 | g << 8 | b
}

pub struct View<'a> {
    pub shared: &'a Shared,
    pub scope: &'a [f32],
    pub circuit: u8,
    pub knob_sel: Option<u8>,
    pub kiosk: bool,
    pub attract: bool,
    pub help: bool,
    /// Some(seconds) while a take is recording.
    pub take_secs: Option<u32>,
    /// Some(percent) while bouncing.
    pub bounce_pct: Option<u32>,
    pub toast: Option<String>,
}

pub fn draw(cv: &mut Canvas, v: &View) {
    let (w, h) = (cv.w as i32, cv.h as i32);
    let s = (h / 360).max(1); // pixel scale for text
    let line = 9 * s;
    let top = line + 6 * s;
    let bottom_h = line * 6 + 10 * s;
    let scope_y0 = top;
    let scope_y1 = (h - bottom_h).max(top + 20);

    let st = v.shared.state.load(Relaxed);
    let step = (st & 0xff) as usize;
    let len = ((st >> 8) & 0xff) as usize;
    let flags = st >> 16;
    let last = v.shared.last.load(Relaxed);

    // ---- the scope: fade what was there, then draw the newest trace over it
    cv.fade(scope_y0 as usize, scope_y1 as usize, 190);
    let mid = (scope_y0 + scope_y1) / 2;
    let amp = (scope_y1 - scope_y0) as f32 * 0.45;
    for gx in (0..w).step_by((w / 10).max(1) as usize) {
        for y in (scope_y0..scope_y1).step_by(4) {
            cv.glow(gx, y, DIM);
        }
    }
    for x in (0..w).step_by(4) {
        cv.glow(x, mid, DIM);
    }
    let sc = v.scope;
    if sc.len() > 2 {
        let span = sc.len() / 2;
        // trigger on a rising zero crossing so the wave stands still
        let search = &sc[..sc.len() - span];
        let mut trig = search.len().saturating_sub(1);
        for i in (1..search.len()).rev() {
            if search[i - 1] <= 0.0 && search[i] > 0.0 {
                trig = i;
                break;
            }
        }
        let win = &sc[trig..trig + span];
        let mut prev = mid;
        let colour = match last {
            EMPTY => TRACE,
            b => max_rgb(CIRCUIT[circuit_of(b)], 0x30_30_30),
        };
        for x in 0..w {
            let i = (x as usize * win.len()) / w as usize;
            let y = (mid as f32 - win[i] * amp) as i32;
            let (a, b) = if y < prev { (y, prev) } else { (prev, y) };
            for yy in a..=b {
                cv.glow(x, yy, colour);
                cv.glow(x, yy - 1, scale_c(colour, 110));
                cv.glow(x, yy + 1, scale_c(colour, 110));
            }
            prev = y;
        }
    }

    // ---- top bar
    cv.rect(0, 0, w, top, BG);
    let mut x = cv.text(4 * s, 3 * s, "CIRCUIT-BENDING", s, TEXT) + 8 * s;
    let mut tag = |cv: &mut Canvas, on: bool, label: &str, c: u32| {
        if on {
            x = cv.text(x, 3 * s, label, s, c) + 6 * s;
        }
    };
    tag(cv, true, if flags & FLAG_PLAYING != 0 { "> PLAY" } else { "[] STOP" }, TEXT);
    tag(cv, flags & FLAG_RECORDING != 0, "* REC", HOT);
    tag(cv, flags & FLAG_LATCH != 0, "LATCH", 0xff_d2_3a);
    tag(cv, flags & FLAG_EXT_CLOCK != 0, "EXT CLOCK", 0x4a_c8_ff);
    tag(cv, v.circuit >= 8, "BACK OF THE BOARD", 0xe0_4a_ff);
    let ports = v.shared.midi_ports.load(Relaxed);
    tag(cv, ports > 0, &format!("MIDI {ports}"), 0x4a_c8_ff);
    let pads = v.shared.pads.load(Relaxed);
    tag(cv, pads > 0, &format!("GAMEPAD {pads}"), 0x4a_c8_ff);
    tag(cv, !v.shared.audio_ok.load(Relaxed), "NO AUDIO DEVICE", HOT);
    tag(cv, v.attract, "TOUCH ANYTHING", 0xff_d2_3a);
    if let Some(t) = v.take_secs {
        tag(cv, true, &format!("* TAKE {}:{:02}", t / 60, t % 60), HOT);
    }
    if let Some(p) = v.bounce_pct {
        tag(cv, true, &format!("BOUNCING {p}%"), 0xff_d2_3a);
    }
    let hint = if v.kiosk { "STUCK? \\ ROLLS THE DICE" } else { "STUCK? \\ ROLLS THE DICE   F10 HELP" };
    cv.text(w - (hint.len() as i32 * 6 + 4) * s, 3 * s, hint, s, MID);

    // ---- what is being touched, big, over the scope
    if last != EMPTY {
        let b = last;
        let big = s * 3;
        // the scope area keeps its old pixels (phosphor), so wipe the label band
        cv.rect(0, scope_y0, w, 6 * s + big * 7 + 4 * s + line * 2, BG);
        let name = NAMES[circuit_of(b)];
        let c = CIRCUIT[circuit_of(b)];
        let nx = cv.text(8 * s, scope_y0 + 6 * s, name, big, c);
        cv.text(nx + 6 * s, scope_y0 + 6 * s + big * 2, &format!("#{:02} {:03X}", b & 31, b), s * 2, MID);
        if flags & FLAG_BRIDGED != 0 {
            cv.text(8 * s, scope_y0 + 6 * s + big * 9, "BRIDGED", s * 2, HOT);
        }
    }

    // ---- bottom panel
    let y0 = scope_y1;
    cv.rect(0, y0, w, h - y0, BG);
    cv.rect(0, y0, w, 1, MID);

    // circuits: 1..8 picks which one the letter keys touch, on whichever side
    // of the board is up (9 flips it)
    let cw = w / 8;
    let side = (v.circuit as usize / 8) * 8;
    for i in 0..8 {
        let cx = i * cw;
        let n = side + i as usize;
        let sel = n == v.circuit as usize;
        let c = CIRCUIT[n];
        if sel {
            cv.rect(cx + 2 * s, y0 + 3 * s, cw - 4 * s, line + 2 * s, scale_c(c, 60));
        }
        let label = format!("{} {}", i + 1, NAMES[n]);
        let max_chars = ((cw - 6 * s) / (6 * s)).max(1) as usize;
        let label: String = label.chars().take(max_chars).collect();
        cv.text(cx + 4 * s, y0 + 5 * s, &label, s, if sel { c } else { scale_c(c, 150) });
    }

    // the loop
    let gy = y0 + line + 8 * s;
    let gh = line * 2;
    if len > 0 {
        let cell = (w - 8 * s) / len as i32;
        for i in 0..len {
            let cx = 4 * s + i as i32 * cell;
            let p = v.shared.pattern[i].load(Relaxed);
            let here = i == step && flags & FLAG_PLAYING != 0;
            if p == EMPTY {
                cv.frame(cx + 1, gy, cell - 2, gh, DIM);
            } else {
                let c = CIRCUIT[circuit_of(p)];
                let fill = ((p & 31) as i32 * (gh - 2)) / 31 + 2;
                cv.rect(cx + 1, gy + gh - fill, cell - 2, fill, scale_c(c, if here { 255 } else { 120 }));
            }
            if here {
                cv.frame(cx, gy - 2, cell, gh + 4, TEXT);
            }
        }
    }

    // the six bend points
    let ky = gy + gh + 5 * s;
    let kw = w / 6;
    for i in 0..6 {
        let k = v.shared.knob(i);
        let kx = i as i32 * kw;
        let sel = v.knob_sel == Some(i as u8);
        let c = if sel { HOT } else { TEXT };
        let name = format!("F{} {}", i + 1, KNOB_NAMES[i]);
        let max_chars = ((kw - 6 * s) / (6 * s)).max(1) as usize;
        cv.text(kx + 4 * s, ky, &name.chars().take(max_chars).collect::<String>(), s, c);
        let bw = kw - 8 * s;
        cv.frame(kx + 4 * s, ky + line, bw, line, DIM);
        cv.rect(kx + 4 * s + 1, ky + line + 1, ((bw - 2) as f32 * k / 100.0) as i32, line - 2, if sel { HOT } else { MID });
    }

    if let Some(msg) = &v.toast {
        // keep the end of a long path, that's the part that matters
        let fit = ((w - 16 * s) / (6 * s)).max(4) as usize;
        let n = msg.chars().count();
        let msg = &if n > fit {
            format!("...{}", msg.chars().skip(n - (fit - 3)).collect::<String>())
        } else {
            msg.clone()
        };
        let tw = (msg.len() as i32 * 6 + 8) * s;
        let ty = scope_y1 - line - 6 * s;
        cv.rect(4 * s, ty, tw, line + 2 * s, 0x02_04_03);
        cv.frame(4 * s, ty, tw, line + 2 * s, MID);
        cv.text(8 * s, ty + 2 * s, msg, s, 0xff_d2_3a);
    }

    if v.help {
        help(cv, s);
    }
}

const HELP: &[&str] = &[
    "KEYBOARD",
    "1-8          PICK A CIRCUIT",
    "9            FLIP THE BOARD: 8 MORE CIRCUITS",
    "Q..P A..; Z../ - =   TOUCH 32 POINTS ON IT",
    "TWO OR MORE  BRIDGE THEM (RING MOD)",
    "SHIFT        LATCH: CONTACTS STAY TOUCHED",
    "TAB          STUTTER EVERY STEP",
    "ENTER        PLAY / STOP THE LOOP",
    "SPACE        SHORT IT: RANDOM LOOP",
    "\\            STUCK? ROLL THE DICE: NEW GROOVE",
    "`            RECORD TOUCHES INTO THE LOOP",
    "BACKSPACE    BURN OUT THIS STEP",
    "PGUP/PGDN    LOOP LONGER / SHORTER",
    "0            BEND POINTS BACK TO NORMAL",
    "UP/DOWN      VOLUME     ESC  PANIC",
    "F1-F6 + WHEEL   TURN THAT BEND POINT",
    "F1-F6 + MIDI KNOB  LEARN IT",
    "",
    "MOUSE",
    "LEFT DRAG    SPARK. X PITCH, Y BIT ROT",
    "SHAKE IT     MORE FEEDBACK",
    "RIGHT DRAG   STUTTER. X SAMPLE STARVE",
    "MIDDLE       SHORT IT     WHEEL  CLOCK",
    "",
    "EXPORT",
    "F9           RECORD A TAKE (AGAIN TO SAVE)",
    "F8           BOUNCE THE LOOP (1 MINUTE)",
    "",
    "F11 FULLSCREEN   CTRL+Q QUIT   F10 CLOSE",
];

fn help(cv: &mut Canvas, s: i32) {
    let lh = 10 * s;
    let bw = 46 * 6 * s + 16 * s;
    let bh = HELP.len() as i32 * lh + 16 * s;
    let x = (cv.w as i32 - bw) / 2;
    let y = (cv.h as i32 - bh) / 2;
    cv.rect(x, y, bw, bh, 0x02_04_03);
    cv.frame(x, y, bw, bh, MID);
    for (i, l) in HELP.iter().enumerate() {
        let c = if l.chars().all(|c| c.is_ascii_uppercase()) { 0xff_d2_3a } else { TEXT };
        cv.text(x + 8 * s, y + 8 * s + i as i32 * lh, l, s, c);
    }
}
