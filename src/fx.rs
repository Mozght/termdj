//! Per-deck DSP: keylock time-stretcher (WSOLA) and the FX rack.

use crate::decode::Track;
use std::f32::consts::PI;

// ───────────────────────────── keylock ─────────────────────────────

#[derive(Clone, Copy, Default)]
struct Grain {
    pos: f64,
    phase: usize,
    live: bool,
}

/// Time-stretch by overlapping Hann grains that read the source at native speed while the
/// grain start positions follow the (faster/slower) playhead. Each new grain start is moved
/// within ±12 ms to the spot that best continues the running grain (WSOLA), which removes
/// most of the phasiness of plain granular stretching.
pub struct Stretch {
    grains: [Grain; 2],
    since: usize,
    n: usize,
    win: Vec<f32>,
}

impl Stretch {
    pub fn new(out_sr: f32) -> Self {
        let n = ((out_sr * 0.07) as usize) & !1;
        let win = (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect();
        Stretch { grains: [Grain::default(); 2], since: usize::MAX / 2, n, win }
    }

    pub fn reset(&mut self) {
        self.grains = [Grain::default(); 2];
        self.since = usize::MAX / 2;
    }

    fn best_start(track: &Track, target: f64, natural: f64, ratio: f64) -> f64 {
        let sr = track.sr as f64;
        let w = (0.012 * sr) as i64;
        let l = (0.010 * sr * ratio.max(0.5)) as i64;
        let (t, nat) = (target as i64, natural as i64);
        let mut best = (f32::MIN, 0i64);
        let mut off = -w;
        while off <= w {
            let (mut dot, mut e) = (0f32, 1e-9f32);
            let mut k = 0;
            while k < l {
                let a = track.mono(t + off + k);
                dot += a * track.mono(nat + k);
                e += a * a;
                k += 3;
            }
            let score = dot / e.sqrt();
            if score > best.0 {
                best = (score, off);
            }
            off += 2;
        }
        target + best.1 as f64
    }

    /// `center` = playhead in source frames, `ratio` = source frames per output sample at pitch 1.
    #[inline]
    pub fn next(&mut self, track: &Track, center: f64, ratio: f64) -> (f32, f32) {
        let hop = self.n / 2;
        if self.since >= hop {
            self.since = 0;
            // the grain that has run half its length is the one to continue
            let running = self.grains.iter().filter(|g| g.live).max_by_key(|g| usize::MAX - g.phase).copied();
            let start = match running {
                Some(g) => Self::best_start(track, center, g.pos, ratio),
                None => center,
            };
            let slot = self.grains.iter().position(|g| !g.live || g.phase >= self.n).unwrap_or(0);
            self.grains[slot] = Grain { pos: start, phase: 0, live: true };
        }
        self.since += 1;
        let (mut l, mut r) = (0.0, 0.0);
        for g in self.grains.iter_mut().filter(|g| g.live) {
            let w = self.win[g.phase];
            let (a, b) = track.frame_at(g.pos);
            l += a * w;
            r += b * w;
            g.pos += ratio;
            g.phase += 1;
            if g.phase >= self.n {
                g.live = false;
            }
        }
        (l, r)
    }
}

// ───────────────────────────── FX rack ─────────────────────────────

pub struct FxCtx {
    /// seconds per beat in real time (pitch applied)
    pub beat_secs: f32,
    /// beat counter of the playhead (for tempo-synced gate)
    pub beat_pos: f64,
    pub sr: f32,
}

struct Delay {
    buf: Vec<f32>,
    w: usize,
}

impl Delay {
    fn new(len: usize) -> Self {
        Delay { buf: vec![0.0; len.max(1)], w: 0 }
    }
    #[inline]
    fn read(&self, d: f32) -> f32 {
        let len = self.buf.len();
        let d = d.clamp(1.0, (len - 2) as f32);
        let p = self.w as f32 + len as f32 - d;
        let i = p as usize;
        let f = p - i as f32;
        let a = self.buf[i % len];
        let b = self.buf[(i + 1) % len];
        a + (b - a) * f
    }
    #[inline]
    fn write(&mut self, x: f32) {
        self.buf[self.w] = x;
        self.w = (self.w + 1) % self.buf.len();
    }
}

struct Comb {
    d: Delay,
    len: f32,
    store: f32,
}

impl Comb {
    #[inline]
    fn process(&mut self, x: f32, fb: f32, damp: f32) -> f32 {
        let y = self.d.read(self.len);
        self.store = y * (1.0 - damp) + self.store * damp;
        self.d.write(x + self.store * fb);
        y
    }
}

struct Allpass {
    d: Delay,
    len: f32,
}

impl Allpass {
    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let b = self.d.read(self.len);
        let y = -x + b;
        self.d.write(x + b * 0.5);
        y
    }
}

struct Reverb {
    combs: [Vec<Comb>; 2],
    aps: [Vec<Allpass>; 2],
}

impl Reverb {
    fn new(sr: f32) -> Self {
        let k = sr / 44100.0;
        let mk = |spread: f32| -> (Vec<Comb>, Vec<Allpass>) {
            let combs = [1116.0, 1188.0, 1277.0, 1356.0, 1422.0, 1491.0]
                .iter()
                .map(|l| {
                    let len = (l + spread) * k;
                    Comb { d: Delay::new(len as usize + 4), len, store: 0.0 }
                })
                .collect();
            let aps = [556.0, 441.0, 341.0]
                .iter()
                .map(|l| {
                    let len = (l + spread) * k;
                    Allpass { d: Delay::new(len as usize + 4), len }
                })
                .collect();
            (combs, aps)
        };
        let (cl, al) = mk(0.0);
        let (cr, ar) = mk(23.0);
        Reverb { combs: [cl, cr], aps: [al, ar] }
    }
    #[inline]
    fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let input = (l + r) * 0.08;
        let mut out = [0.0; 2];
        for ch in 0..2 {
            let mut s = 0.0;
            for c in self.combs[ch].iter_mut() {
                s += c.process(input, 0.86, 0.25);
            }
            for a in self.aps[ch].iter_mut() {
                s = a.process(s);
            }
            out[ch] = s;
        }
        (out[0], out[1])
    }
}

pub struct FxRack {
    pub on: [bool; 5],
    pub amount: f32,
    pub beats: f64,
    echo: [Delay; 2],
    reverb: Reverb,
    flanger: [Delay; 2],
    lfo: f32,
    crush_hold: (f32, f32),
    crush_n: f32,
    gate_g: f32,
}

impl FxRack {
    pub fn new(sr: f32) -> Self {
        let max_echo = (sr * 4.2) as usize;
        FxRack {
            on: [false; 5],
            amount: 0.5,
            beats: 0.5,
            echo: [Delay::new(max_echo), Delay::new(max_echo)],
            reverb: Reverb::new(sr),
            flanger: [Delay::new((sr * 0.02) as usize), Delay::new((sr * 0.02) as usize)],
            lfo: 0.0,
            crush_hold: (0.0, 0.0),
            crush_n: 0.0,
            gate_g: 1.0,
        }
    }

    pub fn active(&self) -> bool {
        self.on.iter().any(|x| *x)
    }

    #[inline]
    pub fn process(&mut self, mut l: f32, mut r: f32, cx: &FxCtx) -> (f32, f32) {
        let amt = self.amount.clamp(0.0, 1.0);
        let period = (self.beats as f32 * cx.beat_secs).max(0.01);
        // 0 ECHO: tempo-synced feedback delay
        if self.on[0] {
            let d = (period * cx.sr).min(self.echo[0].buf.len() as f32 - 4.0);
            let (el, er) = (self.echo[0].read(d), self.echo[1].read(d));
            let fb = 0.35 + 0.3 * amt;
            self.echo[0].write(l + er * fb); // ping-pong
            self.echo[1].write(r + el * fb);
            l += el * amt;
            r += er * amt;
        }
        // 1 VERB
        if self.on[1] {
            let (vl, vr) = self.reverb.process(l, r);
            l = l * (1.0 - 0.4 * amt) + vl * amt * 1.6;
            r = r * (1.0 - 0.4 * amt) + vr * amt * 1.6;
        }
        // 2 FLANGER: LFO sweep over 4x fx period
        if self.on[2] {
            self.lfo += 1.0 / (period * 4.0 * cx.sr);
            if self.lfo >= 1.0 {
                self.lfo -= 1.0;
            }
            let m = 0.5 - 0.5 * (2.0 * PI * self.lfo).cos();
            let d = (0.0008 + 0.006 * m) * cx.sr;
            let (fl, fr) = (self.flanger[0].read(d), self.flanger[1].read(d));
            self.flanger[0].write(l + fl * 0.6 * amt);
            self.flanger[1].write(r + fr * 0.6 * amt);
            l = (l + fl * amt) * 0.75;
            r = (r + fr * amt) * 0.75;
        }
        // 3 CRUSH: bit depth + sample-rate reduction
        if self.on[3] {
            let bits = 16.0 - 13.0 * amt;
            let q = 2f32.powf(bits - 1.0);
            let hold = 1.0 + 30.0 * amt * amt;
            self.crush_n += 1.0;
            if self.crush_n >= hold {
                self.crush_n -= hold;
                self.crush_hold = ((l * q).round() / q, (r * q).round() / q);
            }
            l = self.crush_hold.0;
            r = self.crush_hold.1;
        }
        // 4 GATE: beat-synced chopper
        if self.on[4] {
            let ph = (cx.beat_pos / self.beats).rem_euclid(1.0);
            let target = if ph < 0.5 { 1.0 } else { 1.0 - amt };
            let k = 1.0 - (-1.0 / (0.002 * cx.sr)).exp();
            self.gate_g += (target - self.gate_g) * k;
            l *= self.gate_g;
            r *= self.gate_g;
        } else {
            self.gate_g = 1.0;
        }
        (l, r)
    }
}
