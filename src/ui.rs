//! Shared rendering helpers: themes, half-block big font, meters, colour fallback.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Theme {
    pub name: &'static str,
    pub dim: Color,
    pub muted: Color,
    pub text: Color,
    pub orange: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub accents: [Color; 4],
    /// single-colour waveform (phosphor / amber look) instead of RGB bands
    pub mono_wave: Option<(u8, u8, u8)>,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

pub const THEMES: [Theme; 4] = [
    Theme {
        name: "NEON",
        dim: rgb(70, 70, 80),
        muted: rgb(130, 130, 140),
        text: rgb(210, 210, 215),
        orange: rgb(255, 150, 0),
        red: rgb(255, 60, 60),
        green: rgb(60, 255, 120),
        yellow: rgb(255, 220, 0),
        accents: [rgb(0, 230, 255), rgb(255, 70, 200), rgb(255, 170, 40), rgb(150, 110, 255)],
        mono_wave: None,
    },
    Theme {
        name: "PHOSPHOR",
        dim: rgb(20, 70, 30),
        muted: rgb(50, 150, 70),
        text: rgb(140, 255, 150),
        orange: rgb(200, 255, 120),
        red: rgb(255, 90, 90),
        green: rgb(90, 255, 110),
        yellow: rgb(210, 255, 140),
        accents: [rgb(80, 255, 120), rgb(170, 255, 170), rgb(60, 220, 90), rgb(130, 255, 200)],
        mono_wave: Some((70, 255, 110)),
    },
    Theme {
        name: "AMBER",
        dim: rgb(80, 50, 0),
        muted: rgb(170, 110, 20),
        text: rgb(255, 190, 70),
        orange: rgb(255, 140, 0),
        red: rgb(255, 70, 40),
        green: rgb(255, 210, 90),
        yellow: rgb(255, 230, 120),
        accents: [rgb(255, 176, 0), rgb(255, 210, 110), rgb(230, 140, 20), rgb(255, 160, 80)],
        mono_wave: Some((255, 176, 0)),
    },
    Theme {
        name: "SYNTHWAVE",
        dim: rgb(70, 40, 100),
        muted: rgb(150, 110, 190),
        text: rgb(240, 220, 255),
        orange: rgb(255, 120, 80),
        red: rgb(255, 50, 110),
        green: rgb(80, 255, 220),
        yellow: rgb(255, 230, 90),
        accents: [rgb(0, 240, 255), rgb(255, 40, 180), rgb(255, 200, 60), rgb(160, 90, 255)],
        mono_wave: None,
    },
];

static THEME: AtomicUsize = AtomicUsize::new(0);

pub fn set_theme(i: usize) {
    THEME.store(i % THEMES.len(), Ordering::Relaxed);
}
pub fn theme() -> &'static Theme {
    &THEMES[THEME.load(Ordering::Relaxed) % THEMES.len()]
}
pub fn dim() -> Color {
    theme().dim
}
pub fn muted() -> Color {
    theme().muted
}
pub fn text() -> Color {
    theme().text
}
pub fn orange() -> Color {
    theme().orange
}
pub fn red() -> Color {
    theme().red
}
pub fn green() -> Color {
    theme().green
}
pub fn yellow() -> Color {
    theme().yellow
}
pub fn accent(deck: usize) -> Color {
    theme().accents[deck % 4]
}

pub fn st(c: Color) -> Style {
    Style::default().fg(c)
}

pub fn bold(c: Color) -> Style {
    Style::default().fg(c).add_modifier(Modifier::BOLD)
}

pub fn badge(text: &str, bg: Color) -> Span<'static> {
    Span::styled(format!(" {text} "), Style::default().fg(Color::Black).bg(bg))
}

/// 3x5 bitmaps (rows top->bottom, bit 2 = left column).
fn glyph(c: char) -> (&'static [u8], usize) {
    match c {
        '0' => (&[7, 5, 5, 5, 7], 3),
        '1' => (&[2, 6, 2, 2, 7], 3),
        '2' => (&[7, 1, 7, 4, 7], 3),
        '3' => (&[7, 1, 7, 1, 7], 3),
        '4' => (&[5, 5, 7, 1, 1], 3),
        '5' => (&[7, 4, 7, 1, 7], 3),
        '6' => (&[7, 4, 7, 5, 7], 3),
        '7' => (&[7, 1, 1, 1, 1], 3),
        '8' => (&[7, 5, 7, 5, 7], 3),
        '9' => (&[7, 5, 7, 1, 7], 3),
        '-' => (&[0, 0, 7, 0, 0], 3),
        '+' => (&[0, 2, 7, 2, 0], 3),
        '%' => (&[5, 1, 2, 4, 5], 3),
        'A' => (&[7, 5, 7, 5, 5], 3),
        'B' => (&[6, 5, 6, 5, 6], 3),
        'C' => (&[7, 4, 4, 4, 7], 3),
        'D' => (&[6, 5, 5, 5, 6], 3),
        ':' => (&[0, 1, 0, 1, 0], 1),
        '.' => (&[0, 0, 0, 0, 1], 1),
        _ => (&[0, 0, 0, 0, 0], 3),
    }
}

/// Render text in a chunky 3-row half-block font.
pub fn big(text: &str) -> [String; 3] {
    let mut rows = [String::new(), String::new(), String::new()];
    for ch in text.chars() {
        let (g, w) = glyph(ch);
        for (r, row) in rows.iter_mut().enumerate() {
            let top = g[r * 2];
            let bot = if r * 2 + 1 < 5 { g[r * 2 + 1] } else { 0 };
            for col in 0..w {
                let bit = 1 << (w - 1 - col);
                row.push(match (top & bit != 0, bot & bit != 0) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    _ => ' ',
                });
            }
            row.push(' ');
        }
    }
    rows
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0);
    let m = (s / 60.0).floor() as u64;
    let r = s - m as f64 * 60.0;
    format!("{:02}:{:04.1}", m, r)
}

pub fn fmt_hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

pub fn level_frac(level: f32) -> f32 {
    if level <= 1e-5 {
        return 0.0;
    }
    let db = 20.0 * level.log10();
    ((db + 48.0) / 48.0).clamp(0.0, 1.0)
}

pub fn meter_color(frac: f32) -> Color {
    if frac > 0.92 {
        red()
    } else if frac > 0.75 {
        yellow()
    } else {
        green()
    }
}

/// Horizontal segmented VU meter.
pub fn hmeter(level: f32, width: usize) -> Vec<Span<'static>> {
    let f = level_frac(level);
    let lit = (f * width as f32).round() as usize;
    (0..width)
        .map(|i| {
            let pos = (i as f32 + 1.0) / width as f32;
            if i < lit {
                Span::styled("▮", st(meter_color(pos)))
            } else {
                Span::styled("▯", st(dim()))
            }
        })
        .collect()
}

/// Bipolar knob bar: value in [min,max] with a centre mark at `zero`.
pub fn knob(value: f32, min: f32, max: f32, zero: f32, width: usize, color: Color) -> Vec<Span<'static>> {
    let w = width.max(3);
    let pos = |v: f32| (((v - min) / (max - min)) * (w - 1) as f32).round() as usize;
    let (p, z) = (pos(value), pos(zero));
    let (lo, hi) = (p.min(z), p.max(z));
    (0..w)
        .map(|i| {
            if i == p {
                Span::styled("◆", bold(color))
            } else if i >= lo && i <= hi {
                Span::styled("━", st(color))
            } else if i == z {
                Span::styled("┼", st(muted()))
            } else {
                Span::styled("─", st(dim()))
            }
        })
        .collect()
}

pub fn spinner(frame: u64, playing: bool) -> char {
    const S: [char; 4] = ['◐', '◓', '◑', '◒'];
    if playing {
        S[(frame / 4 % 4) as usize]
    } else {
        '○'
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// Four beat lamps for the current bar.
pub fn beat_lamps(beat_pos: Option<f64>, color: Color) -> Vec<Span<'static>> {
    let cur = beat_pos.map(|b| b.floor().rem_euclid(4.0) as usize);
    (0..4)
        .map(|i| {
            if Some(i) == cur {
                Span::styled("■ ", bold(color))
            } else {
                Span::styled("□ ", st(dim()))
            }
        })
        .collect()
}

pub fn beats_str(b: f64) -> String {
    if b >= 1.0 {
        format!("{b:.0}")
    } else if (b - 0.75).abs() < 1e-6 {
        "3/4".into()
    } else {
        format!("1/{:.0}", 1.0 / b)
    }
}

/// Does the terminal understand 24-bit colour? Apple Terminal does not: it misreads
/// `38;2;r;g;b` as separate attributes (dim/blink/reverse/hidden) and the screen smears.
pub fn truecolor() -> bool {
    static TC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TC.get_or_init(|| {
        if let Ok(v) = std::env::var("TERMDJ_COLOR") {
            return v != "256";
        }
        let ct = std::env::var("COLORTERM").unwrap_or_default().to_lowercase();
        if ct.contains("truecolor") || ct.contains("24bit") {
            return true;
        }
        let tp = std::env::var("TERM_PROGRAM").unwrap_or_default();
        matches!(tp.as_str(), "iTerm.app" | "WezTerm" | "ghostty" | "vscode" | "Hyper" | "Tabby")
            || std::env::var("TERM").unwrap_or_default().contains("kitty")
    })
}

fn rgb_to_256(r: u8, g: u8, b: u8) -> u8 {
    const LV: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| (0..6).min_by_key(|&i| (LV[i] as i32 - v as i32).abs()).unwrap();
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let cube = (LV[ri], LV[gi], LV[bi]);
    let d = |c: (u8, u8, u8)| {
        let (dr, dg, db) = (c.0 as i32 - r as i32, c.1 as i32 - g as i32, c.2 as i32 - b as i32);
        dr * dr + dg * dg + db * db
    };
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let gi2 = (((avg as i32 - 8).max(0) / 10).min(23)) as u8;
    let gv = 8 + 10 * gi2;
    if d((gv, gv, gv)) < d(cube) {
        232 + gi2
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

/// Convert every RGB colour in the frame to the xterm-256 palette when needed.
pub fn fix_colors(buf: &mut ratatui::buffer::Buffer) {
    if truecolor() {
        return;
    }
    let conv = |c: Color| match c {
        Color::Rgb(r, g, b) => Color::Indexed(rgb_to_256(r, g, b)),
        o => o,
    };
    for cell in buf.content.iter_mut() {
        cell.fg = conv(cell.fg);
        cell.bg = conv(cell.bg);
    }
}
