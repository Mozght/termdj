//! On-disk cache in ~/.termdj/cache:
//!   <key>.meta.json  bpm / key / grid / title  (small: read by the library browser)
//!   <key>.wave.json  waveform
//!   <key>.user.json  hot cues, cue, grid shift, bpm scale (saved by the engine)

use crate::proto::home;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Meta {
    pub v: u32,
    pub title: String,
    pub duration: f64,
    pub bpm: Option<f64>,
    pub first_beat: f64,
    pub key: Option<String>,
    pub key_name: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Wave {
    pub rate: f64,
    pub data: Vec<[u8; 4]>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct UserData {
    pub cue: Option<f64>,
    pub hotcues: [Option<f64>; 4],
    pub grid_shift: f64,
    pub bpm_scale: f64,
    pub loop_beats: f64,
    /// tempo tapped by the user, replaces the analysed one
    #[serde(default)]
    pub bpm_tap: Option<f64>,
}

impl Default for UserData {
    fn default() -> Self {
        UserData { cue: None, hotcues: [None; 4], grid_shift: 0.0, bpm_scale: 1.0, loop_beats: 4.0, bpm_tap: None }
    }
}

impl UserData {
    /// the track's tempo with the user's corrections (tap, halve/double) applied
    pub fn bpm(&self, analysed: Option<f64>) -> Option<f64> {
        self.bpm_tap.or(analysed).map(|b| b * self.bpm_scale)
    }
}

/// (bpm, key) for the library list; None if the file was never analysed
pub fn library_info(path: &Path) -> Option<(Option<f64>, Option<String>)> {
    let k = key_for(path)?;
    let m = load_meta(&k)?;
    Some((load_user(&k).unwrap_or_default().bpm(m.bpm), m.key))
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug, Default)]
pub enum Sort {
    #[default]
    Name,
    Bpm,
    Key,
    Manual,
}

/// How one library folder is shown: `~/.termdj/library.json`, shared by all decks
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LibView {
    pub sort: Sort,
    /// manual order, paths relative to the folder
    pub order: Vec<String>,
}

impl LibView {
    /// Put `item` right before (or after) `other`. `all` is every file in its current order:
    /// files the manual order doesn't know yet are appended first.
    pub fn move_next_to(&mut self, all: &[String], item: &str, other: &str, after: bool) {
        for p in all {
            if !self.order.contains(p) {
                self.order.push(p.clone());
            }
        }
        self.order.retain(|p| p != item);
        let at = self.order.iter().position(|p| p == other).map_or(self.order.len(), |i| i + after as usize);
        self.order.insert(at, item.to_string());
    }
}

type LibViews = std::collections::BTreeMap<String, LibView>;

fn read_views() -> LibViews {
    std::fs::read(root().join("library.json")).ok().and_then(|s| serde_json::from_slice(&s).ok()).unwrap_or_default()
}

fn folder_key(folder: &Path) -> String {
    std::fs::canonicalize(folder).unwrap_or_else(|_| folder.into()).to_string_lossy().to_string()
}

pub fn load_view(folder: &Path) -> LibView {
    read_views().remove(&folder_key(folder)).unwrap_or_default()
}

/// Save one folder's view, keeping the others
pub fn save_view(folder: &Path, view: &LibView) -> std::io::Result<()> {
    let mut all = read_views();
    all.insert(folder_key(folder), view.clone());
    std::fs::create_dir_all(root())?;
    let tmp = root().join(format!("library.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    std::fs::rename(tmp, root().join("library.json"))
}

pub fn root() -> PathBuf {
    home().join(".termdj")
}

fn dir() -> PathBuf {
    root().join("cache")
}

/// Identity of a file: path + size + mtime.
pub fn key_for(path: &Path) -> Option<String> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let mut h = DefaultHasher::new();
    path.to_string_lossy().hash(&mut h);
    md.len().hash(&mut h);
    mtime.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

fn read<T: for<'de> Deserialize<'de>>(key: &str, kind: &str) -> Option<T> {
    let s = std::fs::read(dir().join(format!("{key}.{kind}.json"))).ok()?;
    serde_json::from_slice(&s).ok()
}

fn write<T: Serialize>(key: &str, kind: &str, v: &T) {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    if let Ok(s) = serde_json::to_vec(v) {
        let tmp = d.join(format!("{key}.{kind}.tmp"));
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(tmp, d.join(format!("{key}.{kind}.json")));
        }
    }
}

pub fn load_meta(key: &str) -> Option<Meta> {
    read::<Meta>(key, "meta").filter(|m| m.v == VERSION)
}
pub fn save_meta(key: &str, m: &Meta) {
    write(key, "meta", m)
}
pub fn load_wave(key: &str) -> Option<Wave> {
    read(key, "wave")
}
pub fn save_wave(key: &str, w: &Wave) {
    write(key, "wave", w)
}
pub fn load_user(key: &str) -> Option<UserData> {
    read(key, "user")
}
pub fn save_user(key: &str, u: &UserData) {
    write(key, "user", u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_order_moves_tracks_and_adopts_new_files() {
        let all: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let mut v = LibView::default();
        v.move_next_to(&all, "c", "b", false);
        assert_eq!(v.order, ["a", "c", "b", "d"]);
        v.move_next_to(&all, "a", "c", true);
        assert_eq!(v.order, ["c", "a", "b", "d"]);
        // filtered list: "c" jumps over the hidden tracks to its visible neighbour; new "e" is appended
        let all: Vec<String> = ["c", "a", "b", "d", "e"].map(String::from).to_vec();
        v.move_next_to(&all, "c", "d", true);
        assert_eq!(v.order, ["a", "b", "d", "c", "e"]);
        let back: LibView = serde_json::from_slice(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn user_bpm_overrides_analysis_and_survives_saving() {
        let mut u = UserData::default();
        assert_eq!(u.bpm(Some(100.0)), Some(100.0));
        u.bpm_tap = Some(128.0);
        let u: UserData = serde_json::from_slice(&serde_json::to_vec(&u).unwrap()).unwrap();
        assert_eq!(u.bpm(Some(100.0)), Some(128.0));
        assert_eq!(u.bpm(None), Some(128.0));
        // files saved before tapping existed still load
        let old = r#"{"cue":null,"hotcues":[null,null,null,null],"grid_shift":0.0,"bpm_scale":2.0,"loop_beats":4.0}"#;
        let u: UserData = serde_json::from_str(old).unwrap();
        assert_eq!(u.bpm(Some(64.0)), Some(128.0));
    }
}
