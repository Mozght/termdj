//! Wire protocol between the engine and the deck terminals.
//! Newline-delimited JSON over a Unix socket.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_DECKS: usize = 4;
pub const FX_NAMES: [&str; 5] = ["ECHO", "VERB", "FLNG", "CRSH", "GATE"];
pub const FX_BEATS: [f64; 7] = [0.125, 0.25, 0.5, 0.75, 1.0, 2.0, 4.0];

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeckId {
    A,
    B,
    C,
    D,
}

impl DeckId {
    pub fn idx(self) -> usize {
        self as usize
    }
    pub fn name(self) -> &'static str {
        ["A", "B", "C", "D"][self as usize]
    }
    pub fn from_idx(i: usize) -> DeckId {
        [DeckId::A, DeckId::B, DeckId::C, DeckId::D][i.min(3)]
    }
    pub fn parse(s: &str) -> Option<DeckId> {
        match s.to_ascii_lowercase().as_str() {
            "a" | "1" => Some(DeckId::A),
            "b" | "2" => Some(DeckId::B),
            "c" | "3" => Some(DeckId::C),
            "d" | "4" => Some(DeckId::D),
            _ => None,
        }
    }
}

pub fn deck_name(i: usize) -> &'static str {
    DeckId::from_idx(i).name()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Role {
    Deck(DeckId),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "cmd")]
pub enum ClientMsg {
    Hello { role: Role },
    Load { path: String },
    TogglePlay,
    Cue,
    HotCue { n: usize },
    ClearHotCue { n: usize },
    ClearHotCues,
    Nudge { dir: f64 },
    SeekBeats { beats: f64 },
    SeekTo { secs: f64 },
    Volume { delta: f32 },
    Pitch { delta: f64 },
    PitchReset,
    /// one-shot sync + toggles continuous phase lock
    Sync,
    Eq { band: usize, delta: f32 },
    Kill { band: usize },
    Filter { delta: f32 },
    FilterReset,
    LoopToggle,
    LoopScale { factor: f64 },
    BpmScale { factor: f64 },
    /// tap the beat of the playing track to set its BPM and grid
    TapBpm,
    /// back to the analysed BPM and grid
    ResetBpm,
    /// make this deck's original tempo the master tempo and enable auto-tempo
    MasterFromDeck,
    AutoTempo,
    Keylock,
    Pfl,
    Fx { n: usize },
    FxAmount { delta: f32 },
    FxBeats { dir: i32 },
    Roll,
    GridShift { secs: f64 },
    XfAssign,
    // absolute setters (MIDI)
    SetVolume { v: f32 },
    SetEq { band: usize, db: f32 },
    SetFilter { v: f32 },
    SetPitch { v: f64 },
    SetFxAmount { v: f32 },
}

/// Static per-track data, sent once per load.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TrackInfo {
    pub title: String,
    pub duration: f64,
    /// waveform points per second
    pub wave_rate: f64,
    /// [amplitude, r(low), g(mid), b(high)]
    pub wave: Vec<[u8; 4]>,
    pub bpm: Option<f64>,
    pub first_beat: f64,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub key_name: Option<String>,
}

/// Live deck state, all times in track seconds.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DeckState {
    pub title: Option<String>,
    pub key: Option<String>,
    pub key_name: Option<String>,
    pub loading: Option<String>,
    pub error: Option<String>,
    pub gen: u64,
    pub position: f64,
    pub duration: f64,
    pub playing: bool,
    /// pitch offset as fraction (0.01 = +1%)
    pub pitch: f64,
    /// track bpm (analysed bpm * user scale), without pitch
    pub bpm: Option<f64>,
    /// beat grid anchor incl. user grid shift
    pub first_beat: f64,
    pub volume: f32,
    /// dB, index 0 = LOW, 1 = MID, 2 = HIGH
    pub eq: [f32; 3],
    pub kill: [bool; 3],
    /// -1 = full low-pass, 0 = off, +1 = full high-pass
    pub filter: f32,
    pub cue: f64,
    pub hotcues: [Option<f64>; 4],
    pub loop_range: Option<(f64, f64)>,
    pub loop_beats: f64,
    pub level: f32,
    pub connected: bool,
    pub keylock: bool,
    pub pfl: bool,
    pub fx: [bool; 5],
    pub fx_amount: f32,
    pub fx_beats: f64,
    pub roll: Option<(f64, f64)>,
    pub sync_lock: bool,
    /// -1 = crossfader side A, 0 = thru, 1 = side B
    pub xf_side: i8,
}

impl DeckState {
    pub fn loaded(&self) -> bool {
        self.title.is_some()
    }
    pub fn eff_bpm(&self) -> Option<f64> {
        self.bpm.map(|b| b * (1.0 + self.pitch))
    }
    /// fractional beat counter at current position
    pub fn beat_pos(&self) -> Option<f64> {
        self.bpm.map(|b| (self.position - self.first_beat) / (60.0 / b))
    }
}

/// The deck that deck `i` should follow: a playing deck first, then any loaded one.
pub fn leader_of(i: usize, decks: &[DeckState]) -> Option<usize> {
    let cand = |j: &usize| *j != i && decks[*j].bpm.is_some() && decks[*j].loaded();
    (0..decks.len())
        .filter(cand)
        .find(|&j| decks[j].playing && !decks[j].sync_lock)
        .or_else(|| (0..decks.len()).filter(cand).find(|&j| decks[j].playing))
        .or_else(|| (0..decks.len()).find(cand))
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MixState {
    pub decks: Vec<DeckState>,
    pub crossfader: f32,
    pub master: f32,
    pub master_level: f32,
    pub curve_sharp: bool,
    pub sample_rate: u32,
    pub auto_tempo: bool,
    pub master_bpm: f64,
    pub cue_mix: f32,
    pub cue_vol: f32,
    pub cue_route: String,
    pub recording: Option<f64>,
    pub rec_path: Option<String>,
    pub theme: usize,
    pub last_midi: Option<String>,
}

impl MixState {
    pub fn leader(&self, i: usize) -> Option<usize> {
        leader_of(i, &self.decks)
    }
    /// Phase offset of deck `i` against its leader, in milliseconds of real time.
    /// Positive = deck i is ahead.
    pub fn phase_offset_ms(&self, i: usize) -> Option<f64> {
        let me = self.decks.get(i)?;
        let other = &self.decks[self.leader(i)?];
        if !me.loaded() {
            return None;
        }
        let (pm, po) = (me.beat_pos()?, other.beat_pos()?);
        let mut d = pm.fract() - po.fract();
        d -= d.round();
        let beat_real = 60.0 / me.eff_bpm()?;
        Some(d * beat_real * 1000.0)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t")]
pub enum ServerMsg {
    Track { info: Option<TrackInfo> },
    State { mix: MixState },
}

pub fn socket_path() -> PathBuf {
    std::env::var_os("TERMDJ_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("termdj.sock"))
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// Camelot neighbours: same number, ±1 same letter, relative major/minor.
pub fn camelot_compatible(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Option<(i32, char)> {
        let (n, l) = s.split_at(s.len().checked_sub(1)?);
        Some((n.parse().ok()?, l.chars().next()?))
    };
    let (Some((na, la)), Some((nb, lb))) = (parse(a), parse(b)) else { return false };
    let d = (na - nb).rem_euclid(12);
    (la == lb && (d == 0 || d == 1 || d == 11)) || (na == nb)
}
