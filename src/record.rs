//! Mix recorder (32-bit float WAV, written on a background thread) and set tracklist.

use crate::proto::home;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::thread;
use std::time::Instant;

pub fn out_dir() -> PathBuf {
    home().join("Music").join("termdj")
}

/// Local timestamp via `date` (keeps us free of a timezone dependency).
pub fn stamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()))
}

pub struct Recorder {
    tx: Option<Sender<Vec<f32>>>,
    pub buf: Vec<f32>,
    pub started: Instant,
    pub path: PathBuf,
}

fn header(w: &mut impl Write, sr: u32, data_bytes: u32) -> std::io::Result<()> {
    let ch = 2u16;
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_bytes).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // IEEE float
    w.write_all(&ch.to_le_bytes())?;
    w.write_all(&sr.to_le_bytes())?;
    w.write_all(&(sr * 8).to_le_bytes())?;
    w.write_all(&8u16.to_le_bytes())?;
    w.write_all(&32u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())
}

impl Recorder {
    pub fn start(sr: u32) -> std::io::Result<Recorder> {
        let dir = out_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("mix-{}.wav", stamp()));
        let mut f = BufWriter::new(File::create(&path)?);
        header(&mut f, sr, 0)?;
        let (tx, rx) = channel::<Vec<f32>>();
        thread::spawn(move || {
            let mut bytes: u64 = 0;
            for block in rx {
                for s in &block {
                    if f.write_all(&s.to_le_bytes()).is_err() {
                        return;
                    }
                }
                bytes += block.len() as u64 * 4;
            }
            let _ = f.flush();
            if let Ok(mut file) = f.into_inner() {
                let d = bytes.min(u32::MAX as u64 - 64) as u32;
                let _ = file.seek(SeekFrom::Start(0)).and_then(|_| header(&mut file, sr, d));
            }
        });
        Ok(Recorder { tx: Some(tx), buf: Vec::with_capacity(8192), started: Instant::now(), path })
    }

    /// called at the end of each audio block
    #[inline]
    pub fn flush_block(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let block = std::mem::replace(&mut self.buf, Vec::with_capacity(8192));
        if let Some(tx) = &self.tx {
            let _ = tx.send(block);
        }
    }

    pub fn elapsed(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.flush_block();
        self.tx.take();
    }
}

/// Appends "[hh:mm:ss] DECK A  Title  (124.0 BPM · 8A)" lines to the session set list and,
/// while recording, to a tracklist next to the WAV.
pub struct SetLog {
    started: Instant,
    path: Option<PathBuf>,
}

impl SetLog {
    pub fn new() -> Self {
        SetLog { started: Instant::now(), path: None }
    }

    pub fn log(&mut self, line_body: &str, rec: Option<(&PathBuf, f64)>) {
        let t = self.started.elapsed().as_secs();
        let path = self
            .path
            .get_or_insert_with(|| out_dir().join("sets").join(format!("set-{}.txt", stamp())))
            .clone();
        let line = format!("[{:02}:{:02}:{:02}] {line_body}\n", t / 3600, t / 60 % 60, t % 60);
        let rec_line = rec.map(|(p, secs)| {
            let s = secs as u64;
            (p.with_extension("txt"), format!("[{:02}:{:02}:{:02}] {line_body}\n", s / 3600, s / 60 % 60, s % 60))
        });
        thread::spawn(move || {
            let append = |p: &PathBuf, l: &str| {
                if let Some(d) = p.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                    let _ = f.write_all(l.as_bytes());
                }
            };
            append(&path, &line);
            if let Some((p, l)) = rec_line {
                append(&p, &l);
            }
        });
    }
}
