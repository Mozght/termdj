//! Engine terminal: master section, crossfader, VU meters, spectrum / scope, status.

use crate::engine::{Shared, SCOPE_LEN};
use crate::proto::*;
use crate::ui::*;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use ratatui::Frame;
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::cell::Cell;
use std::io;
use std::sync::Arc;
use std::time::Duration;

const BANNER: [&str; 5] = [
    "████████ ███████ ██████  ███    ███ ██████       ██",
    "   ██    ██      ██   ██ ████  ████ ██   ██      ██",
    "   ██    █████   ██████  ██ ████ ██ ██   ██      ██",
    "   ██    ██      ██   ██ ██  ██  ██ ██   ██ ██   ██",
    "   ██    ███████ ██   ██ ██      ██ ██████   █████ ",
];

struct Ui {
    device: String,
    frame: u64,
    /// 0 = spectrum, 1 = oscilloscope, 2 = off
    scope_mode: u8,
    fft: Arc<dyn Fft<f32>>,
    bars: Vec<f32>,
    xf_rect: Cell<Rect>,
    sr: f32,
}

pub fn run(shared: Shared, device: String) -> io::Result<()> {
    let mut term = ratatui::init();
    let _ = execute!(io::stdout(), EnableMouseCapture);
    let mut ui = Ui {
        device,
        frame: 0,
        scope_mode: 0,
        fft: FftPlanner::new().plan_fft_forward(SCOPE_LEN),
        bars: Vec::new(),
        xf_rect: Cell::new(Rect::default()),
        sr: 48000.0,
    };
    let res = (|| -> io::Result<()> {
        term.clear()?;
        loop {
            ui.frame += 1;
            let (mix, gains, scope, ports, status) = {
                let m = shared.lock().unwrap();
                let status = m
                    .status
                    .as_ref()
                    .filter(|(_, t)| t.elapsed() < Duration::from_secs(5))
                    .map(|(s, _)| s.clone());
                let gains: Vec<f32> = (0..MAX_DECKS).map(|i| m.deck_gain(i)).collect();
                (m.snapshot(), gains, m.scope(), m.midi_ports.clone(), status)
            };
            set_theme(mix.theme);
            ui.sr = mix.sample_rate.max(8000) as f32;
            term.draw(|f| {
                draw(f, &mut ui, &mix, &gains, &scope, &ports, status.as_deref());
                fix_colors(f.buffer_mut());
            })?;
            if !event::poll(Duration::from_millis(33))? {
                continue;
            }
            while event::poll(Duration::ZERO)? {
                match event::read()? {
                    Event::Key(k) if k.kind != KeyEventKind::Release => {
                        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
                            return Ok(());
                        }
                        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
                        let mut m = shared.lock().unwrap();
                        let step = if shift { 0.2 } else { 0.05 };
                        match k.code {
                            KeyCode::Left => m.crossfader = (m.crossfader - step).max(-1.0),
                            KeyCode::Right => m.crossfader = (m.crossfader + step).min(1.0),
                            KeyCode::Char('z') => m.crossfader = -1.0,
                            KeyCode::Char('x') => m.crossfader = 0.0,
                            KeyCode::Char('c') => m.crossfader = 1.0,
                            KeyCode::Up => m.master = (m.master + 0.05).min(1.0),
                            KeyCode::Down => m.master = (m.master - 0.05).max(0.0),
                            KeyCode::Char('v') => m.curve_sharp = !m.curve_sharp,
                            KeyCode::Char('a') => {
                                let on = !m.auto_tempo;
                                m.set_auto(on)
                            }
                            KeyCode::Char('[') => m.adjust_master_bpm(-0.1),
                            KeyCode::Char(']') => m.adjust_master_bpm(0.1),
                            KeyCode::Char('{') => m.adjust_master_bpm(-1.0),
                            KeyCode::Char('}') => m.adjust_master_bpm(1.0),
                            KeyCode::Char(c @ '1'..='4') => m.master_from_deck(c as usize - '1' as usize),
                            KeyCode::Char('t') => m.tap(),
                            KeyCode::Char('r') | KeyCode::Char('R') => m.toggle_record(),
                            KeyCode::Char(',') => m.cue_mix = (m.cue_mix - 0.1).max(0.0),
                            KeyCode::Char('.') => m.cue_mix = (m.cue_mix + 0.1).min(1.0),
                            KeyCode::Char('-') => m.cue_vol = (m.cue_vol - 0.05).max(0.0),
                            KeyCode::Char('=') | KeyCode::Char('+') => m.cue_vol = (m.cue_vol + 0.05).min(1.0),
                            KeyCode::Char('s') => m.split_cue = !m.split_cue,
                            KeyCode::Char('T') => m.cycle_theme(),
                            KeyCode::Char('o') => {
                                drop(m);
                                ui.scope_mode = (ui.scope_mode + 1) % 3;
                            }
                            KeyCode::Char('Q') => return Ok(()),
                            _ => {}
                        }
                    }
                    Event::Mouse(me) => {
                        let r = ui.xf_rect.get();
                        let inside = me.row >= r.y && me.row < r.y + r.height && me.column >= r.x && me.column < r.x + r.width;
                        if !inside || r.width < 2 {
                            continue;
                        }
                        let mut m = shared.lock().unwrap();
                        match me.kind {
                            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {
                                let t = (me.column - r.x) as f32 / (r.width - 1) as f32;
                                m.crossfader = (t * 2.0 - 1.0).clamp(-1.0, 1.0);
                            }
                            MouseEventKind::ScrollUp => m.crossfader = (m.crossfader + 0.05).min(1.0),
                            MouseEventKind::ScrollDown => m.crossfader = (m.crossfader - 0.05).max(-1.0),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
    })();
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    res
}

fn draw(f: &mut Frame, ui: &mut Ui, mix: &MixState, gains: &[f32], scope: &[f32], ports: &[String], status: Option<&str>) {
    let area = f.area();
    let tall = area.height >= 38;
    let show_scope = ui.scope_mode < 2 && area.height >= 30;
    let [banner, main, scope_area, xf, stat, foot] = Layout::vertical([
        Constraint::Length(if tall { 6 } else { 1 }),
        Constraint::Min(8),
        Constraint::Length(if show_scope { 9 } else { 0 }),
        Constraint::Length(5),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    if tall {
        let mut lines: Vec<Line> = BANNER
            .iter()
            .enumerate()
            .map(|(row, l)| {
                let n = l.chars().count().max(1);
                Line::from(
                    l.chars()
                        .enumerate()
                        .map(|(i, ch)| {
                            let t = ((i as f32 / n as f32) + (ui.frame as f32 * 0.01) + row as f32 * 0.03).fract();
                            let t = if t > 0.5 { 1.0 - t } else { t } * 2.0;
                            Span::styled(ch.to_string(), st(blend(accent(0), accent(1), t)))
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        lines.push(Line::from(Span::styled(
            format!("░▒▓ MASTER ENGINE ▓▒░  {}  ·  theme {}", ui.device, theme().name),
            st(muted()),
        )));
        f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), banner);
    } else {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" ▓▒░ ", st(accent(0))),
                Span::styled("T E R M D J", bold(text())),
                Span::styled(" ░▒▓ ", st(accent(1))),
                Span::styled(format!(" MASTER · {} · {}", ui.device, theme().name), st(muted())),
            ])),
            banner,
        );
    }

    // strips: side-A decks | master | side-B decks
    let active: Vec<usize> =
        (0..mix.decks.len()).filter(|&i| i < 2 || mix.decks[i].connected || mix.decks[i].loaded()).collect();
    let left: Vec<usize> = active.iter().copied().filter(|i| i % 2 == 0).collect();
    let right: Vec<usize> = active.iter().copied().filter(|i| i % 2 == 1).collect();
    let mut cons: Vec<Constraint> = left.iter().map(|_| Constraint::Fill(1)).collect();
    cons.push(Constraint::Length(28));
    cons.extend(right.iter().map(|_| Constraint::Fill(1)));
    let cols = Layout::horizontal(cons).split(main);
    for (k, &i) in left.iter().enumerate() {
        draw_strip(f, cols[k], &mix.decks[i], i, gains[i], ui.frame);
    }
    draw_master(f, cols[left.len()], mix);
    for (k, &i) in right.iter().enumerate() {
        draw_strip(f, cols[left.len() + 1 + k], &mix.decks[i], i, gains[i], ui.frame);
    }

    if show_scope {
        draw_scope(f, scope_area, ui, scope);
    }
    draw_xfader(f, xf, mix, gains, ui);

    // status line: REC · CUE · MIDI
    let mut sl = vec![];
    match mix.recording {
        Some(t) => {
            let blink = (ui.frame / 15) % 2 == 0;
            sl.push(Span::styled(
                format!(" {} REC {} ", if blink { "●" } else { " " }, fmt_hms(t)),
                Style::default().fg(Color::White).bg(red()),
            ));
        }
        None => sl.push(Span::styled(" ○ rec ", st(dim()))),
    }
    sl.push(Span::styled(
        format!("  {} · mix {} · vol {:.0}%", mix.cue_route, cue_mix_bar(mix.cue_mix), mix.cue_vol * 100.0),
        st(muted()),
    ));
    let midi = match (&mix.last_midi, ports.len()) {
        (Some(m), _) => format!("  MIDI {m}"),
        (None, 0) => "  MIDI —".into(),
        (None, n) => format!("  MIDI {n} port{}", if n > 1 { "s" } else { "" }),
    };
    sl.push(Span::styled(midi, st(muted())));
    if let Some(s) = status {
        sl.push(Span::styled(format!("  {s}"), bold(yellow())));
    }
    f.render_widget(Paragraph::new(Line::from(sl)), stat);

    f.render_widget(
        Paragraph::new(Span::styled(
            " a AUTO [ ]{ } tempo t tap 1-4 from deck · r REC · ←→ xfade z/x/c · ↑↓ vol · ,. cue mix -= cue vol s split · o scope T theme v curve · ^C",
            st(dim()),
        )),
        foot,
    );
}

fn blend(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
            Color::Rgb(m(r1, r2), m(g1, g2), m(b1, b2))
        }
        _ => a,
    }
}

fn cue_mix_bar(v: f32) -> String {
    let p = (v * 6.0).round() as usize;
    let mut s = String::from("CUE ");
    for i in 0..7 {
        s.push(if i == p { '◆' } else { '─' });
    }
    s.push_str(" MST");
    s
}

fn draw_strip(f: &mut Frame, area: Rect, d: &DeckState, i: usize, gain: f32, frame: u64) {
    let acc = accent(i);
    let name = deck_name(i);
    let link = if d.connected { Span::styled(" ● ", bold(green())) } else { Span::styled(" ○ ", st(red())) };
    let side = match d.xf_side {
        -1 => "XF:A",
        1 => "XF:B",
        _ => "THRU",
    };
    let block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(st(acc))
        .title(Line::from(vec![Span::styled(format!(" DECK {name} "), bold(acc)), link, Span::styled(format!("{side} "), st(muted()))]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 4 || inner.width < 14 {
        return;
    }
    let info_h = if inner.height >= 14 { 7 } else { inner.height.min(4) };
    let [info, meters] = Layout::vertical([Constraint::Length(info_h), Constraint::Min(0)]).areas(inner);

    let title = d
        .title
        .clone()
        .or_else(|| d.loading.as_ref().map(|l| format!("⟳ {l}")))
        .unwrap_or_else(|| {
            if d.connected {
                "— empty —".into()
            } else {
                format!("run: termdj deck {}", name.to_lowercase())
            }
        });
    let state = if d.playing {
        Span::styled(format!("{} PLAY", spinner(frame, true)), bold(green()))
    } else if d.loaded() {
        Span::styled("❚❚ PAUSE", bold(orange()))
    } else {
        Span::styled("·· IDLE", st(dim()))
    };
    let bpm = d.eff_bpm().map_or("---.--".into(), |b| format!("{b:6.2}"));
    let eq = |j: usize| if d.kill[j] { "K".to_string() } else { format!("{:+.0}", d.eq[j]) };
    let mut flags = vec![state, Span::raw(" ")];
    if d.sync_lock {
        flags.push(badge("SYNC", green()));
    }
    if d.keylock {
        flags.push(badge("KL", accent(i)));
    }
    if d.pfl {
        flags.push(badge("PFL", yellow()));
    }
    let fxs: Vec<&str> = (0..5).filter(|&k| d.fx[k]).map(|k| FX_NAMES[k]).collect();
    let mut lamps = vec![Span::raw("")];
    lamps.extend(beat_lamps(d.beat_pos(), acc));
    let mut lines = vec![
        Line::from(Span::styled(truncate(&title, inner.width as usize), bold(text()))),
        Line::from(flags),
        Line::from(vec![
            Span::styled("BPM ", st(muted())),
            Span::styled(bpm, bold(acc)),
            Span::styled(format!(" {:+.2}%", d.pitch * 100.0), st(yellow())),
            Span::styled(d.key.as_ref().map_or(String::new(), |k| format!("  {k}")), bold(text())),
        ]),
        Line::from(vec![
            Span::styled("T ", st(muted())),
            Span::styled(format!("{} / {}", fmt_time(d.position), fmt_time(d.duration)), st(text())),
        ]),
        Line::from(vec![
            Span::styled("EQ ", st(muted())),
            Span::styled(format!("L{} M{} H{}", eq(0), eq(1), eq(2)), st(text())),
            Span::styled(
                if d.filter.abs() > 0.01 {
                    format!(" {}{:.0}", if d.filter < 0.0 { "LP" } else { "HP" }, d.filter.abs() * 100.0)
                } else {
                    String::new()
                },
                st(yellow()),
            ),
        ]),
        Line::from(Span::styled(if fxs.is_empty() { "FX —".to_string() } else { format!("FX {}", fxs.join(" ")) }, st(if fxs.is_empty() { dim() } else { yellow() }))),
        Line::from(lamps),
    ];
    if info_h < 7 {
        lines.truncate(info_h as usize);
    }
    f.render_widget(Paragraph::new(lines), info);

    if meters.height >= 3 {
        let cols = Layout::horizontal([Constraint::Length(7), Constraint::Length(7), Constraint::Length(7), Constraint::Fill(1)])
            .split(meters);
        vmeter(f.buffer_mut(), cols[0], level_frac(d.level), "LVL", None);
        vmeter(f.buffer_mut(), cols[1], d.volume, "VOL", Some(acc));
        vmeter(f.buffer_mut(), cols[2], gain, "XF", Some(Color::Rgb(160, 160, 255)));
    }
}

fn draw_master(f: &mut Frame, area: Rect, mix: &MixState) {
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(st(text()))
        .title(Span::styled(" MASTER ", bold(text())))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 {
        return;
    }
    let big_tempo = inner.height >= 16;
    let [tempo, top, meters] = Layout::vertical([
        Constraint::Length(if big_tempo { 5 } else { 1 }),
        Constraint::Length(4.min(inner.height.saturating_sub(1))),
        Constraint::Min(0),
    ])
    .areas(inner);
    let tcol = if mix.auto_tempo { yellow() } else { muted() };
    let ttxt = if mix.master_bpm > 0.0 { format!("{:.2}", mix.master_bpm) } else { "---.--".into() };
    let ab = if mix.auto_tempo { badge("AUTO", yellow()) } else { Span::styled(" auto off ", st(dim())) };
    if big_tempo {
        let mut l = vec![Line::from(vec![Span::styled("TEMPO ", st(muted())), ab])];
        for r in big(&ttxt) {
            l.push(Line::from(Span::styled(r, bold(tcol))));
        }
        f.render_widget(Paragraph::new(l).alignment(Alignment::Center), tempo);
    } else {
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(format!("TEMPO {ttxt} "), bold(tcol)), ab]))
                .alignment(Alignment::Center),
            tempo,
        );
    }

    // compare the "follower" deck with its leader
    let me = if mix.decks.len() > 1 && mix.decks[1].loaded() { 1 } else { 0 };
    let ld = mix.leader(me);
    let diff = match (mix.decks[me].eff_bpm(), ld.and_then(|j| mix.decks[j].eff_bpm())) {
        (Some(x), Some(y)) => Some(x - y),
        _ => None,
    };
    let bpm_diff = match diff {
        Some(d) => {
            let c = if d.abs() < 0.05 { green() } else if d.abs() < 1.0 { yellow() } else { red() };
            Span::styled(format!("ΔBPM {d:+.2}"), bold(c))
        }
        _ => Span::styled("ΔBPM  --", st(dim())),
    };
    let ph = mix.phase_offset_ms(me);
    let phase = match ph {
        Some(p) => {
            let c = if p.abs() < 8.0 { green() } else if p.abs() < 30.0 { yellow() } else { red() };
            Span::styled(format!("PHASE {p:+.0}ms"), bold(c))
        }
        None => Span::styled("PHASE  --", st(dim())),
    };
    let locked = matches!(ph, Some(p) if p.abs() < 8.0) && matches!(diff, Some(d) if d.abs() < 0.005);
    let lines = vec![
        Line::from(bpm_diff),
        Line::from(phase),
        Line::from(if locked { Span::styled("◉ BEATMATCHED", bold(green())) } else { Span::styled("○ free", st(dim())) }),
        Line::from(vec![Span::styled("VOL ", st(muted())), Span::styled(format!("{:.0}%", mix.master * 100.0), bold(text()))]),
    ];
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), top);
    if meters.height >= 3 {
        let cols = Layout::horizontal([Constraint::Fill(1), Constraint::Length(7), Constraint::Length(7), Constraint::Fill(1)])
            .split(meters);
        vmeter(f.buffer_mut(), cols[1], level_frac(mix.master_level), "OUT", None);
        vmeter(f.buffer_mut(), cols[2], mix.master, "VOL", Some(text()));
    }
}

fn draw_scope(f: &mut Frame, area: Rect, ui: &mut Ui, scope: &[f32]) {
    let title = if ui.scope_mode == 0 { " SPECTRUM " } else { " SCOPE " };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st(dim()))
        .title(Span::styled(title, st(muted())));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 8 || inner.height < 2 || scope.len() < SCOPE_LEN {
        return;
    }
    let buf = f.buffer_mut();
    let w = inner.width as usize;
    let h = inner.height as usize;
    if ui.scope_mode == 0 {
        // log-spaced spectrum bars with decay
        let mut c: Vec<Complex<f32>> = scope
            .iter()
            .enumerate()
            .map(|(i, &x)| {
                let win = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / SCOPE_LEN as f32).cos();
                Complex::new(x * win, 0.0)
            })
            .collect();
        ui.fft.process(&mut c);
        if ui.bars.len() != w {
            ui.bars = vec![0.0; w];
        }
        let sr = ui.sr;
        let bin_hz = sr / SCOPE_LEN as f32;
        for x in 0..w {
            let f0 = 30.0 * (16000.0f32 / 30.0).powf(x as f32 / w as f32);
            let f1 = 30.0 * (16000.0f32 / 30.0).powf((x + 1) as f32 / w as f32);
            let (b0, b1) = ((f0 / bin_hz) as usize, ((f1 / bin_hz) as usize).max((f0 / bin_hz) as usize + 1));
            let mut m = 0f32;
            for b in b0..b1.min(SCOPE_LEN / 2) {
                m = m.max(c[b].norm());
            }
            let db = 20.0 * (m / (SCOPE_LEN as f32 / 4.0)).max(1e-6).log10();
            let v = ((db + 66.0) / 60.0).clamp(0.0, 1.0);
            ui.bars[x] = v.max(ui.bars[x] * 0.82);
        }
        const PART: [char; 8] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇'];
        for x in 0..w {
            let e = (ui.bars[x] * (h * 8) as f32) as usize;
            let col = blend(accent(0), accent(1), x as f32 / w as f32);
            for row in 0..h {
                let filled = e.saturating_sub(row * 8).min(8);
                let ch = if filled == 8 { '█' } else { PART[filled] };
                let y = inner.y + (h - 1 - row) as u16;
                if let Some(cell) = buf.cell_mut((inner.x + x as u16, y)) {
                    cell.set_char(ch).set_style(st(col));
                }
            }
        }
    } else {
        // braille oscilloscope: 2x4 dots per cell
        let (pw, ph) = (w * 2, h * 4);
        let mut dots = vec![false; pw * ph];
        let tail = &scope[SCOPE_LEN - SCOPE_LEN / 2..];
        let mut prev: Option<usize> = None;
        for x in 0..pw {
            let s = tail[x * tail.len() / pw];
            let y = (((1.0 - s.clamp(-1.0, 1.0)) * 0.5) * (ph - 1) as f32).round() as usize;
            let (a, b) = match prev {
                Some(p) => (p.min(y), p.max(y)),
                None => (y, y),
            };
            for yy in a..=b {
                dots[yy * pw + x] = true;
            }
            prev = Some(y);
        }
        const BIT: [[u32; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
        for cy in 0..h {
            for cx in 0..w {
                let mut code = 0u32;
                for dx in 0..2 {
                    for dy in 0..4 {
                        if dots[(cy * 4 + dy) * pw + cx * 2 + dx] {
                            code |= BIT[dx][dy];
                        }
                    }
                }
                let ch = char::from_u32(0x2800 + code).unwrap_or(' ');
                if let Some(cell) = buf.cell_mut((inner.x + cx as u16, inner.y + cy as u16)) {
                    cell.set_char(ch).set_style(st(blend(accent(0), accent(1), cx as f32 / w as f32)));
                }
            }
        }
    }
}

fn draw_xfader(f: &mut Frame, area: Rect, mix: &MixState, gains: &[f32], ui: &Ui) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st(dim()))
        .title(Span::styled(
            format!(" CROSSFADER · curve {} · click/drag ", if mix.curve_sharp { "SCRATCH" } else { "SMOOTH" }),
            st(muted()),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let w = inner.width.saturating_sub(8) as usize;
    if w < 10 || inner.height < 3 {
        return;
    }
    ui.xf_rect.set(Rect::new(inner.x + 3, inner.y, w as u16, inner.height));
    let pos = (((mix.crossfader + 1.0) / 2.0) * (w - 1) as f32).round() as usize;
    let mid = (w - 1) / 2;
    let mut track = vec![Span::styled(" A ", bold(accent(0)))];
    for i in 0..w {
        let (ch, s) = if i == pos {
            ('█', bold(Color::White))
        } else if i == mid {
            ('╋', st(muted()))
        } else if i < pos {
            ('━', st(accent(0)))
        } else {
            ('━', st(accent(1)))
        };
        track.push(Span::styled(ch.to_string(), s));
    }
    track.push(Span::styled(" B ", bold(accent(1))));
    let cap = |p: usize| -> Line<'static> {
        let mut v = vec![Span::raw("   ")];
        for i in 0..w {
            v.push(Span::styled(if i + 1 >= p && i <= p + 1 { "▓" } else { " " }, st(Color::White)));
        }
        Line::from(v)
    };
    let side_gain = |side: i8| -> f32 {
        mix.decks.iter().enumerate().find(|(_, d)| d.xf_side == side).map_or(0.0, |(i, _)| gains[i])
    };
    let g = Line::from(vec![
        Span::styled(format!("   A {:3.0}%", side_gain(-1) * 100.0), st(accent(0))),
        Span::styled(format!("{:>w$}", format!("B {:3.0}%", side_gain(1) * 100.0), w = w - 6), st(accent(1))),
    ]);
    f.render_widget(Paragraph::new(vec![cap(pos), Line::from(track), g]), inner);
}

/// Vertical bar meter with eighth-block resolution.
fn vmeter(buf: &mut Buffer, area: Rect, frac: f32, label: &str, color: Option<Color>) {
    if area.height < 3 || area.width < 3 {
        return;
    }
    const PART: [char; 8] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇'];
    let h = (area.height - 1) as usize;
    let bw = 4.min(area.width - 1);
    let x0 = area.x + (area.width - bw) / 2;
    let eighths = (frac.clamp(0.0, 1.0) * (h * 8) as f32).round() as usize;
    for row in 0..h {
        let y = area.y + (h - 1 - row) as u16;
        let filled = eighths.saturating_sub(row * 8).min(8);
        let pos = (row as f32 + 1.0) / h as f32;
        let c = color.unwrap_or_else(|| meter_color(pos));
        let (ch, style) = match filled {
            8 => ('█', st(c)),
            0 => ('·', st(dim())),
            n => (PART[n], st(c)),
        };
        for dx in 0..bw {
            if let Some(cell) = buf.cell_mut((x0 + dx, y)) {
                cell.set_char(ch).set_style(style);
            }
        }
    }
    let lx = area.x + (area.width.saturating_sub(label.len() as u16)) / 2;
    buf.set_string(lx, area.y + h as u16, label, Style::default().fg(muted()));
}
