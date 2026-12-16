//! DSP sanity tests: keylock keeps pitch, FX stay finite, key detection, WAV recorder.

use crate::decode::{detect_key, Track};
use crate::fx::{FxCtx, FxRack, Stretch};
use crate::proto::TrackInfo;

fn sine_track(freqs: &[f32], secs: f32, sr: u32) -> Track {
    let n = (secs * sr as f32) as usize;
    let mut data = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f32 / sr as f32;
        let s: f32 = freqs.iter().map(|f| (2.0 * std::f32::consts::PI * f * t).sin()).sum::<f32>() / freqs.len() as f32 * 0.5;
        data.push(s);
        data.push(s);
    }
    Track { sr, frames: n, data, info: TrackInfo::default(), cache_key: None }
}

/// dominant frequency via zero crossings
fn freq_of(x: &[f32], sr: f32) -> f32 {
    let z = x.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
    z as f32 / (x.len() as f32 / sr)
}

#[test]
fn keylock_keeps_pitch_and_follows_tempo() {
    let sr = 44100u32;
    let t = sine_track(&[440.0], 6.0, sr);
    let mut st = Stretch::new(sr as f32);
    let speed = 1.08f64;
    let (mut pos, mut out) = (0.0f64, Vec::new());
    for _ in 0..(sr as usize * 4) {
        let (l, _) = st.next(&t, pos, 1.0);
        out.push(l);
        pos += speed;
    }
    let f = freq_of(&out[sr as usize..], sr as f32);
    assert!((f - 440.0).abs() < 6.0, "keylock pitch drifted: {f} Hz");
    // playhead advanced at the stretched rate
    assert!((pos / (sr as f64 * 4.0) - speed).abs() < 1e-9);
    // and the level stays sane (no comb-filter collapse)
    let rms = (out[sr as usize..].iter().map(|x| x * x).sum::<f32>() / (out.len() - sr as usize) as f32).sqrt();
    assert!(rms > 0.25, "keylock output too quiet: rms {rms}");
}

#[test]
fn plain_varispeed_changes_pitch() {
    // reference: without keylock the pitch moves with the tempo
    let sr = 44100u32;
    let t = sine_track(&[440.0], 4.0, sr);
    let out: Vec<f32> = (0..sr as usize * 2).map(|i| t.frame_at(i as f64 * 1.08).0).collect();
    let f = freq_of(&out, sr as f32);
    assert!((f - 475.2).abs() < 6.0, "{f}");
}

#[test]
fn fx_rack_stays_finite_and_bounded() {
    let sr = 48000.0;
    let mut fx = FxRack::new(sr);
    fx.on = [true; 5];
    fx.amount = 1.0;
    fx.beats = 0.25;
    let mut peak = 0f32;
    for i in 0..(sr as usize * 4) {
        let x = if i % 24000 < 400 { 0.9 } else { 0.0 };
        let cx = FxCtx { beat_secs: 0.5, beat_pos: i as f64 / (sr as f64 * 0.5), sr };
        let (l, r) = fx.process(x, -x, &cx);
        assert!(l.is_finite() && r.is_finite());
        peak = peak.max(l.abs()).max(r.abs());
    }
    assert!(peak < 8.0, "fx feedback blew up: {peak}");
}

#[test]
fn key_detection_a_minor_and_c_major() {
    let sr = 22050u32;
    // A minor triad + bass: A C E
    let am = sine_track(&[110.0, 220.0, 261.63, 329.63, 440.0], 20.0, sr);
    let (code, name) = detect_key(&am.data, sr).unwrap();
    assert_eq!((code.as_str(), name.as_str()), ("8A", "Am"));
    // C major: C E G
    let c = sine_track(&[130.81, 261.63, 329.63, 392.0, 523.25], 20.0, sr);
    let (code, name) = detect_key(&c.data, sr).unwrap();
    assert_eq!((code.as_str(), name.as_str()), ("8B", "C"));
}

#[test]
fn camelot_rules() {
    use crate::proto::camelot_compatible as ok;
    assert!(ok("8A", "8A") && ok("8A", "9A") && ok("8A", "7A") && ok("8A", "8B"));
    assert!(ok("12A", "1A") && ok("1B", "12B"));
    assert!(!ok("8A", "10A") && !ok("8A", "9B"));
}

#[test]
fn recorder_writes_valid_wav() {
    let dir = std::env::temp_dir().join(format!("termdj-test-{}", std::process::id()));
    std::env::set_var("HOME", &dir);
    let mut r = crate::record::Recorder::start(48000).unwrap();
    let path = r.path.clone();
    for _ in 0..10 {
        r.buf.extend(std::iter::repeat(0.25f32).take(1024));
        r.flush_block();
    }
    drop(r);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let b = std::fs::read(&path).unwrap();
    assert_eq!(&b[0..4], b"RIFF");
    assert_eq!(u16::from_le_bytes([b[20], b[21]]), 3); // float
    let data_len = u32::from_le_bytes([b[40], b[41], b[42], b[43]]) as usize;
    assert_eq!(data_len, 10 * 1024 * 4);
    assert_eq!(b.len(), 44 + data_len);
    let _ = std::fs::remove_dir_all(dir);
}
