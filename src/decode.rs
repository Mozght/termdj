//! File decoding (symphonia) + analysis: colored waveform, BPM and beat grid.

use crate::cache::{self, Meta, Wave};
use crate::proto::TrackInfo;
use rustfft::{num_complex::Complex, FftPlanner};
use std::f64::consts::PI;
use std::fs::File;
use std::path::Path;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;

pub const AUDIO_EXTS: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "aif", "aiff", "mp4"];

pub struct Track {
    pub sr: u32,
    pub frames: usize,
    /// interleaved stereo f32
    pub data: Vec<f32>,
    pub info: TrackInfo,
    pub cache_key: Option<String>,
}

impl Track {
    #[inline]
    pub fn frame_at(&self, pos: f64) -> (f32, f32) {
        if pos < 0.0 {
            return (0.0, 0.0);
        }
        let i = pos as usize;
        if i + 1 >= self.frames {
            return (0.0, 0.0);
        }
        let f = (pos - i as f64) as f32;
        let d = &self.data[i * 2..i * 2 + 4];
        (d[0] + (d[2] - d[0]) * f, d[1] + (d[3] - d[1]) * f)
    }

    /// mono sample at integer frame (0 outside the track)
    #[inline]
    pub fn mono(&self, i: i64) -> f32 {
        if i < 0 || i as usize >= self.frames {
            return 0.0;
        }
        let i = i as usize * 2;
        0.5 * (self.data[i] + self.data[i + 1])
    }
}

/// Decode + (cached) analysis, returning only the small metadata. Used by the library scan.
pub fn analyze_meta(path: &Path) -> Result<Meta, String> {
    if let Some(m) = cache::key_for(path).and_then(|k| cache::load_meta(&k)) {
        return Ok(m);
    }
    let t = load(path)?;
    Ok(Meta {
        v: cache::VERSION,
        title: t.info.title,
        duration: t.info.duration,
        bpm: t.info.bpm,
        first_beat: t.info.first_beat,
        key: t.info.key,
        key_name: t.info.key_name,
    })
}

fn scan_tags(rev: &MetadataRevision, artist: &mut Option<String>, title: &mut Option<String>) {
    for tag in rev.tags() {
        match tag.std_key {
            Some(StandardTagKey::Artist) => *artist = Some(tag.value.to_string()),
            Some(StandardTagKey::TrackTitle) => *title = Some(tag.value.to_string()),
            _ => {}
        }
    }
}

pub fn load(path: &Path) -> Result<Track, String> {
    let file = File::open(path).map_err(|e| format!("open: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("unsupported format: {e}"))?;

    let (mut artist, mut title) = (None, None);
    if let Some(md) = probed.metadata.get() {
        if let Some(rev) = md.current() {
            scan_tags(rev, &mut artist, &mut title);
        }
    }
    let mut format = probed.format;
    if let Some(rev) = format.metadata().current() {
        scan_tags(rev, &mut artist, &mut title);
    }

    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("no audio track")?;
    let track_id = track.id;
    let mut sr = track.codec_params.sample_rate.unwrap_or(44100);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("codec: {e}"))?;

    let mut data: Vec<f32> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(_)) | Err(SymError::ResetRequired) => break,
            Err(e) => return Err(format!("read: {e}")),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                let spec = *buf.spec();
                sr = spec.rate;
                let ch = spec.channels.count().max(1);
                let mut sb = SampleBuffer::<f32>::new(buf.capacity() as u64, spec);
                sb.copy_interleaved_ref(buf);
                let s = sb.samples();
                if ch == 1 {
                    for &x in s {
                        data.push(x);
                        data.push(x);
                    }
                } else {
                    for fr in s.chunks_exact(ch) {
                        data.push(fr[0]);
                        data.push(fr[1]);
                    }
                }
            }
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(format!("decode: {e}")),
        }
    }
    let frames = data.len() / 2;
    if frames < sr as usize {
        return Err("track too short / empty".into());
    }

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_string();
    let name = match (artist, title) {
        (Some(a), Some(t)) => format!("{a} - {t}"),
        (None, Some(t)) => t,
        _ => stem,
    };

    let duration = frames as f64 / sr as f64;
    let cache_key = cache::key_for(path);
    let cached = cache_key
        .as_ref()
        .and_then(|k| Some((cache::load_meta(k)?, cache::load_wave(k)?)));
    let (meta, wave) = match cached {
        Some(c) => c,
        None => {
            let wave_rate = 50.0;
            let wave = Wave { rate: wave_rate, data: waveform(&data, sr, wave_rate) };
            let (bpm, first_beat) = detect_bpm(&data, sr);
            let (key, key_name) = match detect_key(&data, sr) {
                Some((k, n)) => (Some(k), Some(n)),
                None => (None, None),
            };
            let meta = Meta { v: cache::VERSION, title: name, duration, bpm, first_beat, key, key_name };
            if let Some(k) = &cache_key {
                cache::save_meta(k, &meta);
                cache::save_wave(k, &wave);
            }
            (meta, wave)
        }
    };

    Ok(Track {
        sr,
        frames,
        info: TrackInfo {
            title: meta.title,
            duration,
            wave_rate: wave.rate,
            wave: wave.data,
            bpm: meta.bpm,
            first_beat: meta.first_beat,
            key: meta.key,
            key_name: meta.key_name,
        },
        data,
        cache_key,
    })
}

/// Rekordbox-style "RGB" waveform: amplitude + low/mid/high energy as colour.
fn waveform(data: &[f32], sr: u32, rate: f64) -> Vec<[u8; 4]> {
    let frames = data.len() / 2;
    let win = ((sr as f64 / rate) as usize).max(1);
    let al = (-2.0 * PI * 200.0 / sr as f64).exp() as f32;
    let ah = (-2.0 * PI * 2500.0 / sr as f64).exp() as f32;
    let (mut lp1, mut lp2) = (0f32, 0f32);
    let (mut pk, mut el, mut em, mut eh) = (0f32, 0f32, 0f32, 0f32);
    let mut n = 0;
    let mut out = Vec::with_capacity(frames / win + 1);
    for i in 0..frames {
        let x = 0.5 * (data[2 * i] + data[2 * i + 1]);
        lp1 += (1.0 - al) * (x - lp1);
        lp2 += (1.0 - ah) * (x - lp2);
        let (lo, mid, hi) = (lp1, lp2 - lp1, x - lp2);
        pk = pk.max(x.abs());
        el += lo * lo;
        em += mid * mid;
        eh += hi * hi;
        n += 1;
        if n == win || i == frames - 1 {
            let (r, g, b) = (el.sqrt(), em.sqrt() * 1.6, eh.sqrt() * 3.0);
            let m = r.max(g).max(b);
            let amp = (pk.min(1.0) * 255.0) as u8;
            if m > 0.0 {
                out.push([amp, (r / m * 255.0) as u8, (g / m * 255.0) as u8, (b / m * 255.0) as u8]);
            } else {
                out.push([amp, 0, 0, 0]);
            }
            pk = 0.0;
            el = 0.0;
            em = 0.0;
            eh = 0.0;
            n = 0;
        }
    }
    out
}

/// Onset-envelope autocorrelation + comb fit. Returns (bpm, first beat in seconds).
pub fn detect_bpm(data: &[f32], sr: u32) -> (Option<f64>, f64) {
    let srf = sr as f64;
    let hop = (srf / 200.0).round() as usize;
    let rate = srf / hop as f64;
    let frames = (data.len() / 2).min(sr as usize * 240);
    let a = (-2.0 * PI * 150.0 / srf).exp() as f32;
    let mut lp = 0f32;

    let mut env = Vec::with_capacity(frames / hop + 1);
    let (mut ef, mut elo) = (0f32, 0f32);
    for i in 0..frames {
        let x = 0.5 * (data[2 * i] + data[2 * i + 1]);
        lp += (1.0 - a) * (x - lp);
        ef += x * x;
        elo += lp * lp;
        if (i + 1) % hop == 0 {
            let h = hop as f32;
            env.push((1e-5 + elo / h).ln() + 0.5 * (1e-5 + ef / h).ln());
            ef = 0.0;
            elo = 0.0;
        }
    }
    if env.len() < (rate * 8.0) as usize {
        return (None, 0.0);
    }
    // half-wave rectified difference
    let mut onset: Vec<f64> = vec![0.0; env.len()];
    for n in 1..env.len() {
        onset[n] = (env[n] - env[n - 1]).max(0.0) as f64;
    }
    // subtract local mean
    let w = 16usize;
    let mut cleaned = vec![0.0; onset.len()];
    for n in 0..onset.len() {
        let lo = n.saturating_sub(w / 2);
        let hi = (n + w / 2).min(onset.len());
        let mean = onset[lo..hi].iter().sum::<f64>() / (hi - lo) as f64;
        cleaned[n] = (onset[n] - mean).max(0.0);
    }
    let o = cleaned;
    let n = o.len();

    // autocorrelation with log-gaussian tempo prior around 125 bpm
    let lag_min = (rate * 60.0 / 200.0).floor() as usize;
    let lag_max = ((rate * 60.0 / 60.0).ceil() as usize).min(n / 2);
    let mut best = (0.0f64, 0usize);
    for lag in lag_min..=lag_max {
        let mut s = 0.0;
        for i in 0..n - lag {
            s += o[i] * o[i + lag];
        }
        s /= (n - lag) as f64;
        let bpm = 60.0 * rate / lag as f64;
        let wgt = (-0.5 * ((bpm / 125.0).log2() / 0.6).powi(2)).exp();
        let sc = s * wgt;
        if sc > best.0 {
            best = (sc, lag);
        }
    }
    if best.1 == 0 {
        return (None, 0.0);
    }
    let bpm0 = 60.0 * rate / best.1 as f64;

    // comb fit: refine tempo and find phase
    let mut fit = (f64::MIN, bpm0, 0.0f64);
    let steps = 120;
    for s in 0..=steps {
        let bpm = bpm0 * (0.985 + 0.03 * s as f64 / steps as f64);
        let p = rate * 60.0 / bpm;
        let mut phi = 0.0;
        while phi < p {
            let mut sum = 0.0;
            let mut k = 0.0;
            loop {
                let idx = (phi + k * p).round() as usize;
                if idx + 1 >= n {
                    break;
                }
                sum += o[idx] + 0.5 * (o[idx.saturating_sub(1)] + o[idx + 1]);
                k += 1.0;
            }
            if sum > fit.0 {
                fit = (sum, bpm, phi);
            }
            phi += 1.0;
        }
    }
    let mut bpm = fit.1;
    if (bpm - bpm.round()).abs() < 0.08 {
        bpm = bpm.round();
    }
    let first_beat = fit.2 * hop as f64 / srf;
    (Some(bpm), first_beat)
}

const NOTE: [&str; 12] = ["C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];

/// Chromagram + Krumhansl-Schmuckler key profiles. Returns (Camelot code, key name).
pub fn detect_key(data: &[f32], sr: u32) -> Option<(String, String)> {
    const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
    const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
    let dec = 4usize;
    let srd = sr as f64 / dec as f64;
    let frames = (data.len() / 2).min(sr as usize * 180);
    // decimate (box filter is enough below ~2 kHz)
    let mono: Vec<f32> = (0..frames / dec)
        .map(|j| {
            let mut s = 0.0;
            for k in 0..dec {
                let i = (j * dec + k) * 2;
                s += data[i] + data[i + 1];
            }
            s / (2.0 * dec as f32)
        })
        .collect();
    let n = 4096usize;
    if mono.len() < n * 4 {
        return None;
    }
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n);
    let win: Vec<f32> = (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos()).collect();
    let bin_pc: Vec<Option<usize>> = (0..n / 2)
        .map(|b| {
            let f = b as f64 * srd / n as f64;
            if !(60.0..=2100.0).contains(&f) {
                return None;
            }
            let midi = 69.0 + 12.0 * (f / 440.0).log2();
            Some((midi.round() as i64).rem_euclid(12) as usize)
        })
        .collect();
    let mut chroma = [0f64; 12];
    let mut buf = vec![Complex::new(0f32, 0f32); n];
    let mut start = 0;
    while start + n <= mono.len() {
        for i in 0..n {
            buf[i] = Complex::new(mono[start + i] * win[i], 0.0);
        }
        fft.process(&mut buf);
        for (b, pc) in bin_pc.iter().enumerate() {
            if let Some(pc) = pc {
                chroma[*pc] += buf[b].norm().sqrt() as f64;
            }
        }
        start += n / 2;
    }
    let corr = |prof: &[f64; 12], tonic: usize| {
        let mx = chroma.iter().sum::<f64>() / 12.0;
        let mp = prof.iter().sum::<f64>() / 12.0;
        let (mut num, mut dx, mut dp) = (0.0, 0.0, 0.0);
        for i in 0..12 {
            let x = chroma[(i + tonic) % 12] - mx;
            let p = prof[i] - mp;
            num += x * p;
            dx += x * x;
            dp += p * p;
        }
        num / (dx * dp).sqrt().max(1e-12)
    };
    let mut best = (f64::MIN, 0usize, false);
    for t in 0..12 {
        for (minor, prof) in [(false, &MAJOR), (true, &MINOR)] {
            let c = corr(prof, t);
            if c > best.0 {
                best = (c, t, minor);
            }
        }
    }
    let (_, pc, minor) = best;
    let num = if minor { ((7 * pc) % 12 + 12 - 3 + 7) % 12 + 1 } else { ((7 * pc) % 12 + 7) % 12 + 1 };
    let code = format!("{num}{}", if minor { 'A' } else { 'B' });
    let name = format!("{}{}", NOTE[pc], if minor { "m" } else { "" });
    Some((code, name))
}
