//! Audio engine: owns the output device(s), up to four decks and the mixer.
//! Deck terminals connect over a Unix socket and send commands.

use crate::cache::{self, UserData};
use crate::decode::{self, Track};
use crate::dsp::Biquad;
use crate::fx::{FxCtx, FxRack, Stretch};
use crate::proto::*;
use crate::record::{Recorder, SetLog};
use crate::{midi, mixer_ui};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use std::collections::VecDeque;
use std::error::Error;
use std::f32::consts::{FRAC_PI_2, SQRT_2};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const NUDGE_BEND: f64 = 0.04;
const NUDGE_SECS: f32 = 0.12;
const EQ_MIN: f32 = -24.0;
const EQ_MAX: f32 = 6.0;
const KILL_DB: f32 = -48.0;
pub const SCOPE_LEN: usize = 4096;

pub type Shared = Arc<Mutex<Mixer>>;
type Ring = Arc<Mutex<VecDeque<f32>>>;

pub struct DeckRt {
    pub track: Option<Arc<Track>>,
    pub gen: u64,
    pub loading: Option<String>,
    pub error: Option<String>,
    /// position in source frames
    pub pos: f64,
    pub playing: bool,
    pub pitch: f64,
    bend: f64,
    bend_left: u32,
    /// continuous phase-lock correction (fraction of speed)
    corr: f64,
    pub volume: f32,
    pub eq: [f32; 3],
    pub kill: [bool; 3],
    pub filter: f32,
    /// cue / hotcues / loop in source frames
    pub cue: f64,
    pub hotcues: [Option<f64>; 4],
    pub loop_range: Option<(f64, f64)>,
    pub loop_beats: f64,
    pub bpm_scale: f64,
    pub bpm_tap: Option<f64>,
    /// track seconds played so far; unlike `pos` it ignores loops and rolls
    travel: f64,
    /// `travel` at each tap
    taps: Vec<f64>,
    last_tap: Option<Instant>,
    pub grid_shift: f64,
    pub keylock: bool,
    stretch: Stretch,
    stretching: bool,
    pub pfl: bool,
    pub fx: FxRack,
    /// (start, end, shadow position) in source frames
    pub roll: Option<(f64, f64, f64)>,
    pub sync_lock: bool,
    pub xf_side: i8,
    flt: [[Biquad; 2]; 4],
    dirty: bool,
    pub level: f32,
    block_peak: f32,
    pub connected: bool,
    logged: bool,
}

impl DeckRt {
    fn new(idx: usize, out_sr: f32) -> Self {
        DeckRt {
            track: None,
            gen: 0,
            loading: None,
            error: None,
            pos: 0.0,
            playing: false,
            pitch: 0.0,
            bend: 0.0,
            bend_left: 0,
            corr: 0.0,
            volume: 0.8,
            eq: [0.0; 3],
            kill: [false; 3],
            filter: 0.0,
            cue: 0.0,
            hotcues: [None; 4],
            loop_range: None,
            loop_beats: 4.0,
            bpm_scale: 1.0,
            bpm_tap: None,
            travel: 0.0,
            taps: Vec::new(),
            last_tap: None,
            grid_shift: 0.0,
            keylock: false,
            stretch: Stretch::new(out_sr),
            stretching: false,
            pfl: false,
            fx: FxRack::new(out_sr),
            roll: None,
            sync_lock: false,
            xf_side: if idx % 2 == 0 { -1 } else { 1 },
            flt: [[Biquad::default(); 2]; 4],
            dirty: true,
            level: 0.0,
            block_peak: 0.0,
            connected: false,
            logged: false,
        }
    }

    fn sr(&self) -> f64 {
        self.track.as_ref().map_or(44100.0, |t| t.sr as f64)
    }

    pub fn bpm(&self) -> Option<f64> {
        self.bpm_tap.or(self.track.as_ref()?.info.bpm).map(|b| b * self.bpm_scale)
    }

    pub fn eff_bpm(&self) -> Option<f64> {
        self.bpm().map(|b| b * (1.0 + self.pitch))
    }

    fn beat_frames(&self) -> Option<f64> {
        self.bpm().map(|b| 60.0 / b * self.sr())
    }

    fn first_beat_secs(&self) -> f64 {
        self.track.as_ref().map_or(0.0, |t| t.info.first_beat) + self.grid_shift
    }

    fn first_beat_frames(&self) -> f64 {
        self.first_beat_secs() * self.sr()
    }

    fn beat_phase(&self) -> Option<f64> {
        Some((self.pos - self.first_beat_frames()) / self.beat_frames()?)
    }

    fn max_pos(&self) -> f64 {
        self.track.as_ref().map_or(0.0, |t| (t.frames.saturating_sub(2)) as f64)
    }

    fn set_track(&mut self, t: Arc<Track>, user: UserData) -> Option<Arc<Track>> {
        let sr = t.sr as f64;
        let cue = user.cue.unwrap_or(t.info.first_beat + user.grid_shift).max(0.0) * sr;
        let old = self.track.replace(t);
        self.gen += 1;
        self.loading = None;
        self.error = None;
        self.pos = cue;
        self.cue = cue;
        self.playing = false;
        self.hotcues = user.hotcues.map(|h| h.map(|s| s * sr));
        self.loop_range = None;
        self.roll = None;
        self.bpm_scale = user.bpm_scale;
        self.bpm_tap = user.bpm_tap;
        self.taps.clear();
        self.grid_shift = user.grid_shift;
        self.loop_beats = user.loop_beats;
        self.bend_left = 0;
        self.stretch.reset();
        self.logged = false;
        old
    }

    fn user_data(&self) -> UserData {
        let sr = self.sr();
        UserData {
            cue: Some(self.cue / sr),
            hotcues: self.hotcues.map(|h| h.map(|f| f / sr)),
            grid_shift: self.grid_shift,
            bpm_scale: self.bpm_scale,
            loop_beats: self.loop_beats,
            bpm_tap: self.bpm_tap,
        }
    }

    /// write hot cues / grid edits to the cache (off the audio lock)
    fn persist(&self) {
        let Some(key) = self.track.as_ref().and_then(|t| t.cache_key.clone()) else { return };
        let u = self.user_data();
        thread::spawn(move || cache::save_user(&key, &u));
    }

    fn update_filters(&mut self, sr: f32) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let db = |i: usize| if self.kill[i] { KILL_DB } else { self.eq[i] };
        let (lo, mid, hi) = (db(0), db(1), db(2));
        for ch in 0..2 {
            self.flt[0][ch].low_shelf(sr, 250.0, lo);
            self.flt[1][ch].peaking(sr, 1000.0, 0.7, mid);
            self.flt[2][ch].high_shelf(sr, 3500.0, hi);
            let f = self.filter;
            if f < -0.02 {
                let fc = 20000.0 * (80.0f32 / 20000.0).powf(-f);
                self.flt[3][ch].lowpass(sr, fc, 1.1);
            } else if f > 0.02 {
                let fc = 20.0 * (9000.0f32 / 20.0).powf(f);
                self.flt[3][ch].highpass(sr, fc, 1.1);
            } else {
                self.flt[3][ch].bypass();
            }
        }
    }

    /// returns (pre-fader L, R, post-fader L, R)
    #[inline]
    fn render(&mut self, out_sr: f32) -> (f32, f32, f32, f32) {
        if !self.playing {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let Some(track) = self.track.as_ref() else {
            return (0.0, 0.0, 0.0, 0.0);
        };
        let ratio = track.sr as f64 / out_sr as f64;
        let bend = if self.bend_left > 0 {
            self.bend_left -= 1;
            self.bend
        } else {
            0.0
        };
        let speed = 1.0 + self.pitch + bend + self.corr;
        let (mut l, mut r) = if self.keylock && (speed - 1.0).abs() > 0.0005 {
            self.stretching = true;
            self.stretch.next(track, self.pos, ratio)
        } else {
            if self.stretching {
                self.stretching = false;
                self.stretch.reset();
            }
            track.frame_at(self.pos)
        };
        let adv = ratio * speed;
        self.pos += adv;
        self.travel += adv / track.sr as f64;
        if let Some((s, e, shadow)) = self.roll.as_mut() {
            *shadow += adv;
            if self.pos >= *e {
                self.pos -= *e - *s;
            }
        } else if let Some((s, e)) = self.loop_range {
            if self.pos >= e {
                self.pos -= e - s;
            }
        }
        let maxp = (track.frames.saturating_sub(2)) as f64;
        if self.pos >= maxp {
            self.pos = maxp;
            self.playing = false;
        }
        for st in 0..3 {
            l = self.flt[st][0].process(l);
            r = self.flt[st][1].process(r);
        }
        if self.filter.abs() > 0.02 {
            l = self.flt[3][0].process(l);
            r = self.flt[3][1].process(r);
        }
        if self.fx.active() {
            let sr = track.sr as f64;
            let (beat_secs, beat_pos) = match self.bpm_tap.or(track.info.bpm).map(|b| b * self.bpm_scale) {
                Some(b) => {
                    let fb = track.info.first_beat + self.grid_shift;
                    ((60.0 / (b * (1.0 + self.pitch))) as f32, (self.pos / sr - fb) / (60.0 / b))
                }
                None => (0.5, self.pos / sr / 0.5),
            };
            let (a, b) = self.fx.process(l, r, &FxCtx { beat_secs, beat_pos, sr: out_sr });
            l = a;
            r = b;
        }
        let v = self.volume * self.volume;
        let (ol, or) = (l * v, r * v);
        self.block_peak = self.block_peak.max(ol.abs()).max(or.abs());
        (l, r, ol, or)
    }

    fn snapshot(&self) -> DeckState {
        let sr = self.sr();
        let t = self.track.as_ref();
        DeckState {
            title: t.map(|t| t.info.title.clone()),
            key: t.and_then(|t| t.info.key.clone()),
            key_name: t.and_then(|t| t.info.key_name.clone()),
            loading: self.loading.clone(),
            error: self.error.clone(),
            gen: self.gen,
            position: self.pos / sr,
            duration: t.map_or(0.0, |t| t.info.duration),
            playing: self.playing,
            pitch: self.pitch,
            bpm: self.bpm(),
            first_beat: self.first_beat_secs(),
            volume: self.volume,
            eq: self.eq,
            kill: self.kill,
            filter: self.filter,
            cue: self.cue / sr,
            hotcues: self.hotcues.map(|h| h.map(|f| f / sr)),
            loop_range: self.loop_range.map(|(s, e)| (s / sr, e / sr)),
            loop_beats: self.loop_beats,
            level: self.level,
            connected: self.connected,
            keylock: self.keylock,
            pfl: self.pfl,
            fx: self.fx.on,
            fx_amount: self.fx.amount,
            fx_beats: self.fx.beats,
            roll: self.roll.map(|(s, e, _)| (s / sr, e / sr)),
            sync_lock: self.sync_lock,
            xf_side: self.xf_side,
        }
    }

    fn drop_loop_if_outside(&mut self) {
        if let Some((s, e)) = self.loop_range {
            if self.pos < s || self.pos > e {
                self.loop_range = None;
            }
        }
    }

    fn jump(&mut self, to: f64) {
        self.pos = to.clamp(0.0, self.max_pos());
        self.taps.clear();
        self.roll = None;
        self.drop_loop_if_outside();
    }

    /// Measured in track time, so pitch, sync and keylock don't skew the result.
    fn tap_bpm(&mut self, now: Instant) {
        if !self.playing {
            return;
        }
        if let Some(gap) = self.last_tap.map(|t| now.duration_since(t)) {
            if gap < Duration::from_millis(200) && !self.taps.is_empty() {
                return; // key auto-repeat
            }
            if gap > Duration::from_secs(2) {
                self.taps.clear();
            }
        }
        self.last_tap = Some(now);
        self.taps.push(self.travel);
        if self.taps.len() > 32 {
            self.taps.remove(0);
        }
        if self.taps.len() < 4 {
            return;
        }
        let Some((beat, last)) = fit_taps(&self.taps) else { return };
        let bpm = 60.0 / beat;
        if !(40.0..=250.0).contains(&bpm) {
            return;
        }
        let analysed = self.track.as_ref().and_then(|t| t.info.bpm);
        let same = analysed.and_then(|a| [1.0, 0.5, 2.0].into_iter().find(|k| (bpm / (a * k) - 1.0).abs() < 0.0025));
        if let Some(k) = same {
            // equal within finger precision (maybe at half/double time): keep the finer analysed value
            if self.bpm_tap.take().is_some() {
                self.grid_shift = 0.0;
            }
            self.bpm_scale = k;
        } else {
            let bpm = (bpm * 10.0).round() / 10.0;
            self.bpm_tap = Some(bpm);
            self.bpm_scale = 1.0;
            // put the grid under the taps
            let on_beat = self.pos / self.sr() + last - self.travel;
            let fb = self.track.as_ref().map_or(0.0, |t| t.info.first_beat);
            self.grid_shift = on_beat.rem_euclid(60.0 / bpm) - fb;
        }
        self.persist();
    }

    fn apply(&mut self, msg: &ClientMsg, out_sr: f32) {
        let sr = self.sr();
        let has_track = self.track.is_some();
        match msg {
            ClientMsg::TogglePlay if has_track => {
                if !self.playing && self.pos >= self.max_pos() - 1.0 {
                    self.pos = 0.0;
                }
                self.playing = !self.playing;
            }
            ClientMsg::Cue if has_track => {
                if self.playing {
                    let c = self.cue;
                    self.jump(c);
                    self.playing = false;
                } else {
                    self.cue = self.pos;
                    self.persist();
                }
            }
            ClientMsg::HotCue { n } if has_track && *n < 4 => match self.hotcues[*n] {
                None => {
                    self.hotcues[*n] = Some(self.pos);
                    self.persist();
                }
                Some(p) => self.jump(p),
            },
            ClientMsg::ClearHotCue { n } if has_track && *n < 4 => {
                self.hotcues[*n] = None;
                self.persist();
            }
            ClientMsg::ClearHotCues => {
                self.hotcues = [None; 4];
                self.persist();
            }
            ClientMsg::Nudge { dir } if has_track => {
                if self.playing {
                    self.bend = dir.signum() * NUDGE_BEND;
                    self.bend_left = (out_sr * NUDGE_SECS) as u32;
                } else {
                    self.pos = (self.pos + dir * 0.01 * sr).clamp(0.0, self.max_pos());
                }
            }
            ClientMsg::SeekBeats { beats } if has_track => {
                let bl = self.beat_frames().unwrap_or(0.5 * sr);
                let to = self.pos + beats * bl;
                self.jump(to);
            }
            ClientMsg::SeekTo { secs } if has_track => self.jump(secs * sr),
            ClientMsg::Volume { delta } => self.volume = (self.volume + delta).clamp(0.0, 1.0),
            ClientMsg::SetVolume { v } => self.volume = v.clamp(0.0, 1.0),
            ClientMsg::Pitch { delta } => self.pitch = (self.pitch + delta).clamp(-0.5, 0.5),
            ClientMsg::SetPitch { v } => self.pitch = v.clamp(-0.5, 0.5),
            ClientMsg::PitchReset => self.pitch = 0.0,
            ClientMsg::Eq { band, delta } if *band < 3 => {
                self.eq[*band] = (self.eq[*band] + delta).clamp(EQ_MIN, EQ_MAX);
                self.dirty = true;
            }
            ClientMsg::SetEq { band, db } if *band < 3 => {
                self.eq[*band] = db.clamp(EQ_MIN, EQ_MAX);
                self.dirty = true;
            }
            ClientMsg::Kill { band } if *band < 3 => {
                self.kill[*band] = !self.kill[*band];
                self.dirty = true;
            }
            ClientMsg::Filter { delta } => {
                self.filter = (self.filter + delta).clamp(-1.0, 1.0);
                if self.filter.abs() < 0.02 {
                    self.filter = 0.0;
                }
                self.dirty = true;
            }
            ClientMsg::SetFilter { v } => {
                self.filter = if v.abs() < 0.03 { 0.0 } else { v.clamp(-1.0, 1.0) };
                self.dirty = true;
            }
            ClientMsg::FilterReset => {
                self.filter = 0.0;
                self.dirty = true;
            }
            ClientMsg::LoopToggle if has_track => {
                if self.loop_range.is_some() {
                    self.loop_range = None;
                } else {
                    let bl = self.beat_frames().unwrap_or(0.5 * sr);
                    let fb = self.first_beat_frames();
                    let k = ((self.pos - fb) / bl).floor();
                    let start = (fb + k * bl).max(0.0);
                    let end = (start + self.loop_beats * bl).min(self.max_pos());
                    self.loop_range = Some((start, end));
                }
            }
            ClientMsg::LoopScale { factor } => {
                self.loop_beats = (self.loop_beats * factor).clamp(0.125, 64.0);
                let bl = self.beat_frames().unwrap_or(0.5 * sr);
                if let Some((s, _)) = self.loop_range {
                    let e = (s + self.loop_beats * bl).min(self.max_pos());
                    if self.pos >= e {
                        self.pos = s + (self.pos - s) % (e - s);
                    }
                    self.loop_range = Some((s, e));
                }
                self.persist();
            }
            ClientMsg::BpmScale { factor } => {
                self.bpm_scale = (self.bpm_scale * factor).clamp(0.25, 4.0);
                self.taps.clear();
                self.persist();
            }
            ClientMsg::TapBpm if has_track => self.tap_bpm(Instant::now()),
            ClientMsg::ResetBpm if has_track => {
                self.bpm_tap = None;
                self.bpm_scale = 1.0;
                self.grid_shift = 0.0;
                self.taps.clear();
                self.persist();
            }
            ClientMsg::GridShift { secs } if has_track => {
                self.grid_shift += secs;
                if let Some(bl) = self.bpm().map(|b| 60.0 / b) {
                    // keep the anchor within one beat so the grid never "runs out"
                    let fb = self.track.as_ref().map_or(0.0, |t| t.info.first_beat);
                    let total = fb + self.grid_shift;
                    self.grid_shift = total.rem_euclid(bl) - fb;
                }
                self.persist();
            }
            ClientMsg::Keylock => self.keylock = !self.keylock,
            ClientMsg::Pfl => self.pfl = !self.pfl,
            ClientMsg::Fx { n } if *n < 5 => self.fx.on[*n] = !self.fx.on[*n],
            ClientMsg::FxAmount { delta } => self.fx.amount = (self.fx.amount + delta).clamp(0.0, 1.0),
            ClientMsg::SetFxAmount { v } => self.fx.amount = v.clamp(0.0, 1.0),
            ClientMsg::FxBeats { dir } => {
                let i = FX_BEATS.iter().position(|b| (*b - self.fx.beats).abs() < 1e-6).unwrap_or(2) as i32;
                self.fx.beats = FX_BEATS[(i + dir).clamp(0, FX_BEATS.len() as i32 - 1) as usize];
            }
            ClientMsg::Roll if has_track => match self.roll.take() {
                Some((_, _, shadow)) => self.pos = shadow.min(self.max_pos()),
                None => {
                    let bl = self.beat_frames().unwrap_or(0.5 * sr);
                    let len = self.fx.beats * bl;
                    let fb = self.first_beat_frames();
                    let k = ((self.pos - fb) / len).floor();
                    let s = (fb + k * len).max(0.0);
                    self.roll = Some((s, s + len, self.pos));
                }
            },
            ClientMsg::XfAssign => {
                self.xf_side = match self.xf_side {
                    -1 => 0,
                    0 => 1,
                    _ => -1,
                }
            }
            _ => {}
        }
    }
}

/// Least-squares line through evenly spaced taps: (beat length, smoothed time of the last tap)
fn fit_taps(taps: &[f64]) -> Option<(f64, f64)> {
    let n = taps.len() as f64;
    let mx = (n - 1.0) / 2.0;
    let my = taps.iter().sum::<f64>() / n;
    let (mut num, mut den) = (0.0, 0.0);
    for (i, t) in taps.iter().enumerate() {
        let dx = i as f64 - mx;
        num += dx * (t - my);
        den += dx * dx;
    }
    let beat = num / den;
    (beat > 0.0).then_some((beat, my + beat * mx))
}

pub struct Mixer {
    pub decks: Vec<DeckRt>,
    /// -1 = full A side, +1 = full B side
    pub crossfader: f32,
    pub master: f32,
    pub master_level: f32,
    pub curve_sharp: bool,
    pub out_sr: f32,
    block_peak: f32,
    pub auto_tempo: bool,
    pub master_bpm: f64,
    taps: Vec<Instant>,
    /// 0 = only PFL decks in the headphones, 1 = only master
    pub cue_mix: f32,
    pub cue_vol: f32,
    pub split_cue: bool,
    pub out_channels: usize,
    pub cue_device: Option<String>,
    cue_ring: Option<Ring>,
    cue_buf: Vec<f32>,
    pub rec: Option<Recorder>,
    setlog: SetLog,
    pub theme: usize,
    pub last_midi: Option<String>,
    pub midi_ports: Vec<String>,
    scope: Vec<f32>,
    scope_w: usize,
    pub status: Option<(String, Instant)>,
}

impl Mixer {
    fn new(out_sr: f32, out_channels: usize) -> Self {
        Mixer {
            decks: (0..MAX_DECKS).map(|i| DeckRt::new(i, out_sr)).collect(),
            crossfader: 0.0,
            master: 0.85,
            master_level: 0.0,
            curve_sharp: false,
            out_sr,
            block_peak: 0.0,
            auto_tempo: false,
            master_bpm: 0.0,
            taps: Vec::new(),
            cue_mix: 0.0,
            cue_vol: 0.8,
            split_cue: false,
            out_channels,
            cue_device: None,
            cue_ring: None,
            cue_buf: Vec::with_capacity(8192),
            rec: None,
            setlog: SetLog::new(),
            theme: 0,
            last_midi: None,
            midi_ports: Vec::new(),
            scope: vec![0.0; SCOPE_LEN],
            scope_w: 0,
            status: None,
        }
    }

    pub fn flash(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), Instant::now()));
    }

    pub fn xfade_gains(&self) -> (f32, f32) {
        let t = (self.crossfader + 1.0) / 2.0;
        if self.curve_sharp {
            (((1.0 - t) / 0.06).min(1.0), (t / 0.06).min(1.0))
        } else {
            ((SQRT_2 * (t * FRAC_PI_2).cos()).min(1.0), (SQRT_2 * (t * FRAC_PI_2).sin()).min(1.0))
        }
    }

    pub fn deck_gain(&self, i: usize) -> f32 {
        let (a, b) = self.xfade_gains();
        match self.decks[i].xf_side {
            -1 => a,
            1 => b,
            _ => 1.0,
        }
    }

    /// which deck deck `i` follows (same rule as proto::leader_of)
    fn leader(&self, i: usize) -> Option<usize> {
        let d = &self.decks;
        let cand = |j: &usize| *j != i && d[*j].bpm().is_some();
        (0..d.len())
            .filter(cand)
            .find(|&j| d[j].playing && !d[j].sync_lock)
            .or_else(|| (0..d.len()).filter(cand).find(|&j| d[j].playing))
            .or_else(|| (0..d.len()).find(cand))
    }

    fn begin_block(&mut self) {
        let sr = self.out_sr;
        if self.auto_tempo && self.master_bpm > 0.0 {
            for d in &mut self.decks {
                if let Some(b) = d.bpm() {
                    d.pitch = (self.master_bpm / b - 1.0).clamp(-0.5, 0.5);
                }
            }
        }
        for i in 0..self.decks.len() {
            if !self.decks[i].sync_lock || !self.decks[i].playing {
                self.decks[i].corr = 0.0;
                continue;
            }
            let Some(j) = self.leader(i) else { continue };
            if !self.auto_tempo {
                if let (Some(t), Some(b)) = (self.decks[j].eff_bpm(), self.decks[i].bpm()) {
                    self.decks[i].pitch = (t / b - 1.0).clamp(-0.5, 0.5);
                }
            }
            let (Some(pj), Some(pi), Some(bl)) =
                (self.decks[j].beat_phase(), self.decks[i].beat_phase(), self.decks[i].beat_frames())
            else {
                continue;
            };
            if !self.decks[j].playing {
                self.decks[i].corr = 0.0;
                continue;
            }
            let mut d = pj.fract() - pi.fract();
            d -= d.round();
            let ratio = self.decks[i].sr() / sr as f64;
            if d.abs() > 0.25 {
                let maxp = self.decks[i].max_pos();
                self.decks[i].pos = (self.decks[i].pos + d * bl).clamp(0.0, maxp);
                self.decks[i].corr = 0.0;
            } else {
                self.decks[i].corr = (d * bl / (ratio * 0.25 * sr as f64)).clamp(-0.03, 0.03);
            }
        }
        for d in &mut self.decks {
            d.update_filters(sr);
        }
    }

    /// returns (master L, R, headphones L, R)
    #[inline]
    fn next_frame(&mut self, gains: &[f32; MAX_DECKS]) -> (f32, f32, f32, f32) {
        let sr = self.out_sr;
        let (mut ml, mut mr, mut cl, mut cr) = (0.0, 0.0, 0.0, 0.0);
        for (i, d) in self.decks.iter_mut().enumerate() {
            let (pl, pr, l, r) = d.render(sr);
            ml += l * gains[i];
            mr += r * gains[i];
            if d.pfl {
                cl += pl;
                cr += pr;
            }
        }
        let m = self.master * self.master;
        let l = soft_clip(ml * m);
        let r = soft_clip(mr * m);
        self.block_peak = self.block_peak.max(l.abs()).max(r.abs());
        self.scope[self.scope_w] = 0.5 * (l + r);
        self.scope_w = (self.scope_w + 1) % SCOPE_LEN;
        if let Some(rec) = self.rec.as_mut() {
            rec.buf.push(l);
            rec.buf.push(r);
        }
        let cv = self.cue_vol * self.cue_vol;
        let hl = soft_clip((cl * (1.0 - self.cue_mix) + l * self.cue_mix) * cv);
        let hr = soft_clip((cr * (1.0 - self.cue_mix) + r * self.cue_mix) * cv);
        if self.cue_ring.is_some() {
            self.cue_buf.push(hl);
            self.cue_buf.push(hr);
        }
        (l, r, hl, hr)
    }

    fn end_block(&mut self) {
        for d in &mut self.decks {
            d.level = d.block_peak.max(d.level * 0.96);
            d.block_peak = 0.0;
        }
        self.master_level = self.block_peak.max(self.master_level * 0.96);
        self.block_peak = 0.0;
        if let Some(rec) = self.rec.as_mut() {
            rec.flush_block();
        }
        if let Some(ring) = &self.cue_ring {
            if let Ok(mut q) = ring.try_lock() {
                q.extend(self.cue_buf.drain(..));
                let max = (self.out_sr * 0.25) as usize * 2;
                while q.len() > max {
                    q.pop_front();
                }
            }
            self.cue_buf.clear();
        }
    }

    pub fn scope(&self) -> Vec<f32> {
        let mut v = Vec::with_capacity(SCOPE_LEN);
        v.extend_from_slice(&self.scope[self.scope_w..]);
        v.extend_from_slice(&self.scope[..self.scope_w]);
        v
    }

    pub fn cue_route(&self) -> String {
        if let Some(d) = &self.cue_device {
            format!("CUE → {d}")
        } else if self.out_channels >= 4 {
            "CUE → out 3/4".into()
        } else if self.split_cue {
            "CUE SPLIT: L=master R=cue".into()
        } else {
            "CUE off · s=split · --cue-device".into()
        }
    }

    pub fn snapshot(&self) -> MixState {
        MixState {
            decks: self.decks.iter().map(|d| d.snapshot()).collect(),
            crossfader: self.crossfader,
            master: self.master,
            master_level: self.master_level,
            curve_sharp: self.curve_sharp,
            sample_rate: self.out_sr as u32,
            auto_tempo: self.auto_tempo,
            master_bpm: self.master_bpm,
            cue_mix: self.cue_mix,
            cue_vol: self.cue_vol,
            cue_route: self.cue_route(),
            recording: self.rec.as_ref().map(|r| r.elapsed()),
            rec_path: self.rec.as_ref().map(|r| r.path.display().to_string()),
            theme: self.theme,
            last_midi: self.last_midi.clone(),
        }
    }

    fn reference_bpm(&self) -> Option<f64> {
        self.decks
            .iter()
            .filter(|d| d.playing)
            .find_map(|d| d.eff_bpm())
            .or_else(|| self.decks.iter().find_map(|d| d.eff_bpm()))
    }

    pub fn set_auto(&mut self, on: bool) {
        if on && self.master_bpm <= 0.0 {
            self.master_bpm = self.reference_bpm().unwrap_or(125.0);
        }
        self.auto_tempo = on;
    }

    pub fn adjust_master_bpm(&mut self, delta: f64) {
        if self.master_bpm <= 0.0 {
            self.master_bpm = self.reference_bpm().unwrap_or(125.0);
        }
        self.master_bpm = (((self.master_bpm + delta) * 1000.0).round() / 1000.0).clamp(40.0, 250.0);
    }

    /// original (unpitched) tempo of deck `i` becomes master; auto-tempo on
    pub fn master_from_deck(&mut self, i: usize) {
        if let Some(b) = self.decks.get(i).and_then(|d| d.bpm()) {
            self.master_bpm = b;
            self.auto_tempo = true;
        }
    }

    pub fn tap(&mut self) {
        let now = Instant::now();
        if self.taps.last().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(2)) {
            self.taps.clear();
        }
        self.taps.push(now);
        if self.taps.len() > 8 {
            self.taps.remove(0);
        }
        if self.taps.len() >= 3 {
            let span = now.duration_since(self.taps[0]).as_secs_f64();
            self.master_bpm = (60.0 * (self.taps.len() - 1) as f64 / span * 10.0).round() / 10.0;
        }
    }

    pub fn toggle_record(&mut self) {
        match self.rec.take() {
            Some(r) => {
                let p = r.path.display().to_string();
                drop(r);
                self.flash(format!("■ saved {p}"));
            }
            None => match Recorder::start(self.out_sr as u32) {
                Ok(r) => self.rec = Some(r),
                Err(e) => self.flash(format!("record failed: {e}")),
            },
        }
    }

    pub fn cycle_theme(&mut self) {
        self.theme = (self.theme + 1) % crate::ui::THEMES.len();
    }

    fn align_phase(&mut self, i: usize) {
        let Some(o) = self.leader(i) else { return };
        if let (Some(po), Some(pm), Some(bl)) =
            (self.decks[o].beat_phase(), self.decks[i].beat_phase(), self.decks[i].beat_frames())
        {
            let mut d = po.fract() - pm.fract();
            d -= d.round();
            let max = self.decks[i].max_pos();
            self.decks[i].pos = (self.decks[i].pos + d * bl).clamp(0.0, max);
        }
    }

    /// one-shot sync, then keep phase-locked until pressed again
    fn sync(&mut self, i: usize) {
        if self.decks[i].sync_lock {
            self.decks[i].sync_lock = false;
            self.decks[i].corr = 0.0;
            return;
        }
        let Some(o) = self.leader(i) else { return };
        let (Some(ob), Some(mb)) = (self.decks[o].eff_bpm(), self.decks[i].bpm()) else {
            return;
        };
        if !self.auto_tempo {
            self.decks[i].pitch = (ob / mb - 1.0).clamp(-0.5, 0.5);
        }
        self.align_phase(i);
        self.decks[i].sync_lock = true;
    }

    fn log_play(&mut self, i: usize) {
        let d = &self.decks[i];
        let Some(t) = d.track.as_ref() else { return };
        let body = format!(
            "DECK {}  {}  ({} BPM · {})",
            deck_name(i),
            t.info.title,
            d.eff_bpm().map_or("?".into(), |b| format!("{b:.1}")),
            t.info.key.clone().unwrap_or_else(|| "?".into())
        );
        let rec = self.rec.as_ref().map(|r| (r.path.clone(), r.elapsed()));
        self.setlog.log(&body, rec.as_ref().map(|(p, s)| (p, *s)));
        self.decks[i].logged = true;
    }

    pub fn apply(&mut self, deck: usize, msg: &ClientMsg) {
        if deck >= self.decks.len() {
            return;
        }
        let sr = self.out_sr;
        match msg {
            ClientMsg::Sync => self.sync(deck),
            ClientMsg::MasterFromDeck => self.master_from_deck(deck),
            ClientMsg::AutoTempo => {
                let on = !self.auto_tempo;
                self.set_auto(on)
            }
            // with auto-tempo on, the deck's pitch keys drive the master tempo
            ClientMsg::Pitch { delta } if self.auto_tempo => {
                let d = delta * self.master_bpm;
                self.adjust_master_bpm(d)
            }
            ClientMsg::PitchReset if self.auto_tempo => self.master_from_deck(deck),
            ClientMsg::TogglePlay => {
                let was = self.decks[deck].playing;
                self.decks[deck].apply(msg, sr);
                let now = self.decks[deck].playing;
                // quantized start: in auto-tempo / sync-lock a deck starts in phase with the playing one
                let other_playing = (0..self.decks.len()).any(|j| j != deck && self.decks[j].playing);
                if (self.auto_tempo || self.decks[deck].sync_lock) && !was && now && other_playing {
                    self.align_phase(deck);
                }
                if !was && now && !self.decks[deck].logged {
                    self.log_play(deck);
                }
            }
            m => self.decks[deck].apply(m, sr),
        }
    }
}

#[inline]
fn soft_clip(x: f32) -> f32 {
    if x.abs() < 0.8 {
        x
    } else {
        x.signum() * (0.8 + 0.2 * ((x.abs() - 0.8) / 0.2).tanh())
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    shared: Shared,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = config.channels as usize;
    device.build_output_stream(
        config,
        move |out: &mut [T], _| {
            let Ok(mut m) = shared.lock() else { return };
            m.begin_block();
            let mut gains = [0f32; MAX_DECKS];
            for (i, g) in gains.iter_mut().enumerate() {
                *g = m.deck_gain(i);
            }
            let split = m.split_cue && ch < 4 && m.cue_device.is_none();
            for frame in out.chunks_mut(ch) {
                let (l, r, hl, hr) = m.next_frame(&gains);
                for s in frame.iter_mut() {
                    *s = T::from_sample(0.0);
                }
                if ch == 1 {
                    frame[0] = T::from_sample(0.5 * (l + r));
                } else if split {
                    frame[0] = T::from_sample(0.5 * (l + r));
                    frame[1] = T::from_sample(0.5 * (hl + hr));
                } else {
                    frame[0] = T::from_sample(l);
                    frame[1] = T::from_sample(r);
                    if ch >= 4 {
                        frame[2] = T::from_sample(hl);
                        frame[3] = T::from_sample(hr);
                    }
                }
            }
            m.end_block();
        },
        |e| eprintln!("audio stream error: {e}"),
        None,
    )
}

/// Headphone stream on a second device, fed from the main callback through a ring buffer.
fn build_cue_stream(device: &cpal::Device, ring: Ring) -> Result<cpal::Stream, Box<dyn Error>> {
    let cfg = device.default_output_config()?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        return Err("cue device must support f32 output".into());
    }
    let config: cpal::StreamConfig = cfg.into();
    let ch = config.channels as usize;
    let stream = device.build_output_stream(
        &config,
        move |out: &mut [f32], _| {
            let mut q = ring.lock().unwrap();
            for frame in out.chunks_mut(ch) {
                let l = q.pop_front().unwrap_or(0.0);
                let r = q.pop_front().unwrap_or(0.0);
                frame[0] = l;
                if ch > 1 {
                    frame[1] = r;
                }
                for s in frame.iter_mut().skip(2) {
                    *s = 0.0;
                }
            }
        },
        |e| eprintln!("cue stream error: {e}"),
        None,
    )?;
    Ok(stream)
}

pub fn list_devices() -> Result<(), Box<dyn Error>> {
    let host = cpal::default_host();
    let def = host.default_output_device().and_then(|d| d.name().ok()).unwrap_or_default();
    for d in host.output_devices()? {
        let name = d.name().unwrap_or_default();
        let ch = d.default_output_config().map(|c| c.channels()).unwrap_or(0);
        println!("{} {name}  ({ch} ch)", if name == def { "*" } else { " " });
    }
    Ok(())
}

fn send(w: &mut UnixStream, msg: &ServerMsg) -> std::io::Result<()> {
    let mut s = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    s.push('\n');
    w.write_all(s.as_bytes())
}

fn spawn_load(shared: Shared, deck: usize, path: String) {
    thread::spawn(move || {
        let p = PathBuf::from(&path);
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or(&path).to_string();
        if let Ok(mut m) = shared.lock() {
            m.decks[deck].loading = Some(name);
            m.decks[deck].error = None;
        }
        let result = decode::load(&p);
        let user = result
            .as_ref()
            .ok()
            .and_then(|t| t.cache_key.as_ref())
            .and_then(|k| cache::load_user(k))
            .unwrap_or_default();
        // drop the previous track outside the lock: freeing 100MB must not stall audio
        let old = {
            let Ok(mut m) = shared.lock() else { return };
            match result {
                Ok(t) => m.decks[deck].set_track(Arc::new(t), user),
                Err(e) => {
                    m.decks[deck].loading = None;
                    m.decks[deck].error = Some(e);
                    None
                }
            }
        };
        drop(old);
    });
}

fn handle_client(stream: UnixStream, shared: Shared) {
    let Ok(read_half) = stream.try_clone() else { return };
    let mut lines = BufReader::new(read_half).lines();
    let deck = match lines.next() {
        Some(Ok(l)) => match serde_json::from_str::<ClientMsg>(&l) {
            Ok(ClientMsg::Hello { role: Role::Deck(d) }) => d.idx(),
            _ => return,
        },
        _ => return,
    };
    if let Ok(mut m) = shared.lock() {
        m.decks[deck].connected = true;
    }

    // writer: state @ 30 Hz, track info when it changes
    let Ok(mut w) = stream.try_clone() else { return };
    let wshared = shared.clone();
    thread::spawn(move || {
        let mut sent_gen = u64::MAX;
        loop {
            let (state, track) = {
                let Ok(m) = wshared.lock() else { return };
                let d = &m.decks[deck];
                let track = if d.gen != sent_gen {
                    sent_gen = d.gen;
                    Some(d.track.as_ref().map(|t| t.info.clone()))
                } else {
                    None
                };
                (m.snapshot(), track)
            };
            if let Some(info) = track {
                if send(&mut w, &ServerMsg::Track { info }).is_err() {
                    return;
                }
            }
            if send(&mut w, &ServerMsg::State { mix: state }).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(33));
        }
    });

    for line in lines {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<ClientMsg>(&line) else { continue };
        match msg {
            ClientMsg::Load { path } => spawn_load(shared.clone(), deck, path),
            ClientMsg::Hello { .. } => {}
            m => {
                if let Ok(mut mx) = shared.lock() {
                    mx.apply(deck, &m);
                }
            }
        }
    }
    if let Ok(mut m) = shared.lock() {
        m.decks[deck].connected = false;
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let mut cue_name: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--cue-device" {
            cue_name = it.next().cloned();
        }
    }

    let sock = socket_path();
    if UnixStream::connect(&sock).is_ok() {
        return Err(format!("engine already running ({})", sock.display()).into());
    }
    let _ = std::fs::remove_file(&sock);

    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no audio output device")?;
    let dev_name = device.name().unwrap_or_else(|_| "output".into());
    let supported = device.default_output_config()?;
    let fmt = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let shared: Shared =
        Arc::new(Mutex::new(Mixer::new(config.sample_rate.0 as f32, config.channels as usize)));

    // optional headphone device
    let mut cue_stream = None;
    if let Some(want) = &cue_name {
        let wl = want.to_lowercase();
        let dev = host
            .output_devices()?
            .find(|d| d.name().map(|n| n.to_lowercase().contains(&wl)).unwrap_or(false))
            .ok_or_else(|| format!("cue device '{want}' not found — see `termdj devices`"))?;
        let ring: Ring = Arc::new(Mutex::new(VecDeque::new()));
        let s = build_cue_stream(&dev, ring.clone())?;
        s.play()?;
        cue_stream = Some(s);
        let mut m = shared.lock().unwrap();
        m.cue_ring = Some(ring);
        m.cue_device = Some(dev.name().unwrap_or_else(|_| want.clone()));
    }

    let stream = match fmt {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &config, shared.clone())?,
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &config, shared.clone())?,
        cpal::SampleFormat::I32 => build_stream::<i32>(&device, &config, shared.clone())?,
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &config, shared.clone())?,
        f => return Err(format!("unsupported sample format {f:?}").into()),
    };
    stream.play()?;

    let _midi = midi::start(shared.clone());

    let listener = UnixListener::bind(&sock)?;
    let lshared = shared.clone();
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let s = lshared.clone();
            thread::spawn(move || handle_client(conn, s));
        }
    });

    let res = mixer_ui::run(
        shared.clone(),
        format!("{dev_name} · {} Hz · {} ch", config.sample_rate.0, config.channels),
    );
    // finish a running recording cleanly
    if let Ok(mut m) = shared.lock() {
        m.rec.take();
    }
    thread::sleep(Duration::from_millis(200));
    drop(stream);
    drop(cue_stream);
    let _ = std::fs::remove_file(&sock);
    res.map_err(|e| e.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::TrackInfo;

    fn deck(bpm: Option<f64>) -> DeckRt {
        let info = TrackInfo { bpm, first_beat: 0.1, ..Default::default() };
        let mut d = DeckRt::new(0, 44100.0);
        let t = Track { sr: 1000, frames: 60_000, data: vec![0.0; 120_000], info, cache_key: None };
        d.set_track(Arc::new(t), UserData::default());
        d.playing = true;
        d
    }

    /// tap `n` beats of a `bpm` track (track time) with +-10 ms of finger jitter
    fn tap(d: &mut DeckRt, bpm: f64, n: usize) {
        let start = Instant::now();
        for i in 0..n {
            let t = 1.0 + i as f64 * 60.0 / bpm + if i % 2 == 0 { 0.01 } else { -0.01 };
            d.travel = t;
            d.pos = t * d.sr();
            d.tap_bpm(start + Duration::from_secs_f64(t));
        }
    }

    #[test]
    fn tap_sets_bpm_and_grid() {
        for analysed in [None, Some(100.0)] {
            let mut d = deck(analysed);
            tap(&mut d, 128.0, 3);
            assert_eq!(d.bpm(), analysed, "three taps are not enough");
            let mut d = deck(analysed);
            tap(&mut d, 128.0, 16);
            let bpm = d.bpm().unwrap();
            assert!((bpm - 128.0).abs() < 0.3, "bpm {bpm}");
            // the last true beat was 15 beats after 1.0 s
            let off = (1.0 + 15.0 * 60.0 / 128.0 - d.first_beat_secs()) / (60.0 / bpm);
            assert!((off - off.round()).abs() < 0.03, "grid off by {off} beats");
            d.apply(&ClientMsg::ResetBpm, 44100.0);
            assert_eq!(d.bpm(), analysed);
            assert_eq!(d.grid_shift, 0.0);
        }
    }

    #[test]
    fn tap_keeps_precise_analysis_and_fixes_half_time() {
        let mut d = deck(Some(64.03));
        tap(&mut d, 128.0, 16);
        assert_eq!(d.bpm(), Some(128.06));
        assert_eq!(d.grid_shift, 0.0);
    }

    #[test]
    fn tap_overrides_slightly_wrong_analysis() {
        let mut d = deck(Some(127.0));
        tap(&mut d, 128.0, 16);
        assert!((d.bpm().unwrap() - 128.0).abs() < 0.3);
        assert!(d.bpm_tap.is_some());
    }

    #[test]
    fn tap_ignores_key_repeat_and_paused_deck() {
        let mut d = deck(None);
        let now = Instant::now();
        for i in 0..10 {
            d.travel = i as f64 * 0.03;
            d.tap_bpm(now + Duration::from_millis(i * 30));
        }
        assert!(d.taps.len() <= 2 && d.bpm().is_none());
        d.taps.clear();
        d.playing = false;
        tap(&mut d, 128.0, 8);
        assert!(d.bpm().is_none());
    }

    #[test]
    fn clear_one_hot_cue() {
        let mut d = deck(None);
        d.hotcues = [Some(1.0), Some(2.0), None, Some(4.0)];
        d.apply(&ClientMsg::ClearHotCue { n: 1 }, 44100.0);
        assert_eq!(d.hotcues, [Some(1.0), None, None, Some(4.0)]);
    }
}
