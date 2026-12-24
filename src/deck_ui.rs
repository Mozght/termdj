//! Deck terminal: talks to the engine, draws the deck, maps keyboard and mouse.

use crate::cache::{self, LibView, Sort};
use crate::decode::{self, AUDIO_EXTS};
use crate::proto::*;
use crate::ui::*;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use std::cell::Cell;
use std::collections::HashMap;
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
struct View {
    mix: Option<MixState>,
    track: Option<TrackInfo>,
    connected: bool,
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    bpm: Option<f64>,
    key: Option<String>,
}

#[derive(Default)]
struct Library {
    files: Vec<Entry>,
    scanning: bool,
    /// (done, total) while batch-analysing
    analyzing: Option<(usize, usize)>,
}

struct Browser {
    query: String,
    sel: usize,
    matching: bool,
}

struct App {
    deck: DeckId,
    tx: UnixStream,
    view: Arc<Mutex<View>>,
    lib: Arc<Mutex<Library>>,
    root: PathBuf,
    browser: Option<Browser>,
    /// saved sort mode + manual order
    lib_view: LibView,
    zoom: f64,
    help: bool,
    frame: u64,
    flash: Option<(String, Instant)>,
    wave_rect: Cell<Rect>,
    over_rect: Cell<Rect>,
}

/// harmonic + tempo match against a reference (bpm within ±6 %, also half/double time)
fn matches(e: &Entry, ref_bpm: Option<f64>, ref_key: Option<&str>) -> bool {
    let bpm_ok = match (e.bpm, ref_bpm) {
        (Some(b), Some(r)) => [0.5, 1.0, 2.0].iter().any(|k| ((b * k) / r - 1.0).abs() <= 0.06),
        (None, Some(_)) => false,
        _ => true,
    };
    let key_ok = match (&e.key, ref_key) {
        (Some(k), Some(r)) => camelot_compatible(k, r),
        _ => true,
    };
    bpm_ok && key_ok
}

fn camelot_sort_key(k: &Option<String>) -> (u32, u32) {
    match k {
        Some(s) if s.len() >= 2 => {
            let (n, l) = s.split_at(s.len() - 1);
            (n.parse().unwrap_or(99), if l == "A" { 0 } else { 1 })
        }
        _ => (99, 9),
    }
}

impl App {
    fn send(&mut self, msg: ClientMsg) {
        if let Ok(mut s) = serde_json::to_string(&msg) {
            s.push('\n');
            let _ = self.tx.write_all(s.as_bytes());
        }
    }

    fn flash(&mut self, s: &str) {
        self.flash = Some((s.to_string(), Instant::now()));
    }

    /// reference for the "match" filter: master tempo (AUTO) or the deck we would mix into
    fn reference(&self) -> (Option<f64>, Option<String>) {
        let v = self.view.lock().unwrap();
        let Some(m) = v.mix.as_ref() else { return (None, None) };
        let ld = m.leader(self.deck.idx()).map(|j| &m.decks[j]);
        let bpm = if m.auto_tempo && m.master_bpm > 0.0 { Some(m.master_bpm) } else { ld.and_then(|d| d.eff_bpm()) };
        (bpm, ld.and_then(|d| d.key.clone()))
    }

    fn filtered(&self, b: &Browser) -> Vec<Entry> {
        let (rb, rk) = if b.matching { self.reference() } else { (None, None) };
        let lib = self.lib.lock().unwrap();
        let terms: Vec<String> = b.query.to_lowercase().split_whitespace().map(String::from).collect();
        let mut v: Vec<Entry> = lib
            .files
            .iter()
            .filter(|e| {
                let s = e.path.to_string_lossy().to_lowercase();
                terms.iter().all(|t| s.contains(t.as_str()))
            })
            .filter(|e| !b.matching || matches(e, rb, rk.as_deref()))
            .cloned()
            .collect();
        self.sort_entries(&mut v);
        v
    }

    fn rel(&self, e: &Entry) -> String {
        e.path.strip_prefix(&self.root).unwrap_or(&e.path).to_string_lossy().to_string()
    }

    fn sort_entries(&self, v: &mut [Entry]) {
        match self.lib_view.sort {
            Sort::Name => {}
            Sort::Bpm => v.sort_by(|a, b| a.bpm.unwrap_or(999.0).total_cmp(&b.bpm.unwrap_or(999.0))),
            Sort::Key => v.sort_by_key(|e| camelot_sort_key(&e.key)),
            Sort::Manual => {
                let rank: HashMap<&str, usize> =
                    self.lib_view.order.iter().enumerate().map(|(i, p)| (p.as_str(), i)).collect();
                // stable: files not placed yet stay at the end, by name
                v.sort_by_cached_key(|e| rank.get(self.rel(e).as_str()).copied().unwrap_or(usize::MAX));
            }
        }
    }

    fn save_view(&mut self) {
        if let Err(e) = cache::save_view(&self.root, &self.lib_view) {
            self.flash(&format!("library order not saved: {e}"));
        }
    }

    /// Move the selected track one visible row up/down; switches to the manual order.
    fn move_track(&mut self, b: &mut Browser, down: bool) {
        // another deck may have changed the order since the library was opened
        self.lib_view.order = cache::load_view(&self.root).order;
        let Some(item) = self.filtered(b).get(b.sel).map(|e| self.rel(e)) else { return };
        // the first manual order starts from what is on screen now
        let mut all = self.lib.lock().unwrap().files.clone();
        self.sort_entries(&mut all);
        let all: Vec<String> = all.iter().map(|e| self.rel(e)).collect();
        if self.lib_view.order.is_empty() {
            self.lib_view.order = all.clone();
        }
        self.lib_view.sort = Sort::Manual;
        let shown: Vec<String> = self.filtered(b).iter().map(|e| self.rel(e)).collect();
        let Some(i) = shown.iter().position(|p| *p == item) else { return };
        b.sel = i;
        let j = if down { i + 1 } else { i.wrapping_sub(1) };
        if let Some(other) = shown.get(j) {
            self.lib_view.move_next_to(&all, &item, other, down);
            b.sel = j;
        }
        self.save_view();
    }

    fn analyze_all(&mut self) {
        let todo: Vec<(usize, PathBuf)> = {
            let l = self.lib.lock().unwrap();
            if l.analyzing.is_some() {
                return;
            }
            l.files.iter().enumerate().filter(|(_, e)| e.bpm.is_none()).map(|(i, e)| (i, e.path.clone())).collect()
        };
        if todo.is_empty() {
            self.flash("library already analysed");
            return;
        }
        let total = todo.len();
        self.lib.lock().unwrap().analyzing = Some((0, total));
        let todo = Arc::new(todo);
        let next = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        let workers = thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
        for _ in 0..workers {
            let (todo, next, done, lib) = (todo.clone(), next.clone(), done.clone(), self.lib.clone());
            thread::spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some((idx, path)) = todo.get(i) else { break };
                let meta = decode::analyze_meta(path).ok();
                let user_bpm = cache::library_info(path).and_then(|(bpm, _)| bpm);
                let d = done.fetch_add(1, Ordering::SeqCst) + 1;
                let mut l = lib.lock().unwrap();
                if let (Some(m), Some(e)) = (meta, l.files.get_mut(*idx)) {
                    if e.path == *path {
                        e.bpm = user_bpm.or(m.bpm);
                        e.key = m.key;
                    }
                }
                l.analyzing = if d >= todo.len() { None } else { Some((d, todo.len())) };
            });
        }
    }

    fn on_mouse(&mut self, me: MouseEvent) {
        if self.browser.is_some() || self.help {
            return;
        }
        let inside = |r: Rect| me.column >= r.x && me.column < r.x + r.width && me.row >= r.y && me.row < r.y + r.height;
        let (wr, or) = (self.wave_rect.get(), self.over_rect.get());
        match me.kind {
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) if inside(or) => {
                let dur = self.view.lock().unwrap().mix.as_ref().map_or(0.0, |m| m.decks[self.deck.idx()].duration);
                if dur > 0.0 && or.width > 1 {
                    let frac = (me.column - or.x) as f64 / (or.width - 1) as f64;
                    self.send(ClientMsg::SeekTo { secs: frac * dur });
                }
            }
            MouseEventKind::ScrollUp if inside(wr) => self.send(ClientMsg::Nudge { dir: 1.0 }),
            MouseEventKind::ScrollDown if inside(wr) => self.send(ClientMsg::Nudge { dir: -1.0 }),
            _ => {}
        }
    }

    /// returns true to quit
    fn on_key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('q')) {
            return true;
        }
        if let Some(mut b) = self.browser.take() {
            if ctrl {
                match k.code {
                    KeyCode::Char('s') => {
                        let sort = match self.lib_view.sort {
                            Sort::Name => Sort::Bpm,
                            Sort::Bpm => Sort::Key,
                            Sort::Key => Sort::Manual,
                            Sort::Manual => Sort::Name,
                        };
                        self.lib_view = LibView { sort, ..cache::load_view(&self.root) };
                        self.save_view();
                        b.sel = 0;
                    }
                    KeyCode::Char('f') => {
                        b.matching = !b.matching;
                        b.sel = 0;
                    }
                    KeyCode::Char('a') => self.analyze_all(),
                    KeyCode::Char('u') => self.move_track(&mut b, false),
                    KeyCode::Char('d') => self.move_track(&mut b, true),
                    _ => {}
                }
                self.browser = Some(b);
                return false;
            }
            let n = self.filtered(&b).len();
            match k.code {
                KeyCode::Esc => return false,
                KeyCode::Up if k.modifiers.contains(KeyModifiers::SHIFT) => self.move_track(&mut b, false),
                KeyCode::Down if k.modifiers.contains(KeyModifiers::SHIFT) => self.move_track(&mut b, true),
                KeyCode::Up => b.sel = b.sel.saturating_sub(1),
                KeyCode::Down => b.sel = (b.sel + 1).min(n.saturating_sub(1)),
                KeyCode::PageUp => b.sel = b.sel.saturating_sub(10),
                KeyCode::PageDown => b.sel = (b.sel + 10).min(n.saturating_sub(1)),
                KeyCode::Enter => {
                    if let Some(e) = self.filtered(&b).get(b.sel) {
                        let path = e.path.to_string_lossy().to_string();
                        self.send(ClientMsg::Load { path });
                        return false;
                    }
                }
                KeyCode::Backspace => {
                    b.query.pop();
                    b.sel = 0;
                }
                KeyCode::Char(c) => {
                    b.query.push(c);
                    b.sel = 0;
                }
                _ => {}
            }
            self.browser = Some(b);
            return false;
        }
        if self.help {
            self.help = false;
            return false;
        }
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let msg = match k.code {
            KeyCode::Char(' ') => Some(ClientMsg::TogglePlay),
            KeyCode::Char('c') => Some(ClientMsg::Cue),
            // Shift+1-4: terminals send the shifted symbol (US layout), some send the digit + SHIFT
            KeyCode::Char('!') => Some(ClientMsg::ClearHotCue { n: 0 }),
            KeyCode::Char('@') => Some(ClientMsg::ClearHotCue { n: 1 }),
            KeyCode::Char('#') => Some(ClientMsg::ClearHotCue { n: 2 }),
            KeyCode::Char('$') => Some(ClientMsg::ClearHotCue { n: 3 }),
            KeyCode::Char(c @ '1'..='4') if shift => Some(ClientMsg::ClearHotCue { n: c as usize - '1' as usize }),
            KeyCode::Char(c @ '1'..='4') => Some(ClientMsg::HotCue { n: c as usize - '1' as usize }),
            KeyCode::Char('0') => Some(ClientMsg::ClearHotCues),
            KeyCode::Char(c @ '5'..='9') => Some(ClientMsg::Fx { n: c as usize - '5' as usize }),
            KeyCode::Left if shift => Some(ClientMsg::SeekBeats { beats: -4.0 }),
            KeyCode::Right if shift => Some(ClientMsg::SeekBeats { beats: 4.0 }),
            KeyCode::Left => Some(ClientMsg::Nudge { dir: -1.0 }),
            KeyCode::Right => Some(ClientMsg::Nudge { dir: 1.0 }),
            KeyCode::Char(',') => Some(ClientMsg::SeekBeats { beats: -4.0 }),
            KeyCode::Char('.') => Some(ClientMsg::SeekBeats { beats: 4.0 }),
            KeyCode::Char('<') => Some(ClientMsg::SeekBeats { beats: -16.0 }),
            KeyCode::Char('>') => Some(ClientMsg::SeekBeats { beats: 16.0 }),
            KeyCode::Up => Some(ClientMsg::Volume { delta: 0.05 }),
            KeyCode::Down => Some(ClientMsg::Volume { delta: -0.05 }),
            KeyCode::Char('q') => Some(ClientMsg::Pitch { delta: 0.001 }),
            KeyCode::Char('a') => Some(ClientMsg::Pitch { delta: -0.001 }),
            KeyCode::Char('w') => Some(ClientMsg::Pitch { delta: 0.01 }),
            KeyCode::Char('s') => Some(ClientMsg::Pitch { delta: -0.01 }),
            KeyCode::Char('p') => Some(ClientMsg::PitchReset),
            KeyCode::Char('b') => {
                let locked = self.view.lock().unwrap().mix.as_ref().is_some_and(|m| m.decks[self.deck.idx()].sync_lock);
                self.flash(if locked { "SYNC OFF" } else { "SYNC ◉ LOCK" });
                Some(ClientMsg::Sync)
            }
            KeyCode::Char('m') => {
                self.flash("MASTER ◉");
                Some(ClientMsg::MasterFromDeck)
            }
            KeyCode::Char('M') => Some(ClientMsg::AutoTempo),
            KeyCode::Char('k') => Some(ClientMsg::Keylock),
            KeyCode::Char('v') => Some(ClientMsg::Pfl),
            KeyCode::Char('x') => Some(ClientMsg::Roll),
            KeyCode::Char('z') => Some(ClientMsg::XfAssign),
            KeyCode::Char('u') => Some(ClientMsg::FxAmount { delta: 0.05 }),
            KeyCode::Char('j') => Some(ClientMsg::FxAmount { delta: -0.05 }),
            KeyCode::Char('i') => Some(ClientMsg::FxBeats { dir: 1 }),
            KeyCode::Char('I') => Some(ClientMsg::FxBeats { dir: -1 }),
            KeyCode::Char('(') => Some(ClientMsg::GridShift { secs: -0.005 }),
            KeyCode::Char(')') => Some(ClientMsg::GridShift { secs: 0.005 }),
            KeyCode::Char('e') => Some(ClientMsg::Eq { band: 2, delta: 1.5 }),
            KeyCode::Char('d') => Some(ClientMsg::Eq { band: 2, delta: -1.5 }),
            KeyCode::Char('r') => Some(ClientMsg::Eq { band: 1, delta: 1.5 }),
            KeyCode::Char('f') => Some(ClientMsg::Eq { band: 1, delta: -1.5 }),
            KeyCode::Char('t') => Some(ClientMsg::Eq { band: 0, delta: 1.5 }),
            KeyCode::Char('g') => Some(ClientMsg::Eq { band: 0, delta: -1.5 }),
            KeyCode::Char('E') => Some(ClientMsg::Kill { band: 2 }),
            KeyCode::Char('R') => Some(ClientMsg::Kill { band: 1 }),
            KeyCode::Char('T') => Some(ClientMsg::Kill { band: 0 }),
            KeyCode::Char('y') => Some(ClientMsg::Filter { delta: 0.05 }),
            KeyCode::Char('h') => Some(ClientMsg::Filter { delta: -0.05 }),
            KeyCode::Char('n') => Some(ClientMsg::FilterReset),
            KeyCode::Char('l') => Some(ClientMsg::LoopToggle),
            KeyCode::Char('[') => Some(ClientMsg::LoopScale { factor: 0.5 }),
            KeyCode::Char(']') => Some(ClientMsg::LoopScale { factor: 2.0 }),
            KeyCode::Char('{') => Some(ClientMsg::BpmScale { factor: 0.5 }),
            KeyCode::Char('}') => Some(ClientMsg::BpmScale { factor: 2.0 }),
            KeyCode::Enter => {
                let playing = self.view.lock().unwrap().mix.as_ref().is_some_and(|m| m.decks[self.deck.idx()].playing);
                self.flash(if playing { "TAP ●" } else { "TAP: play first" });
                Some(ClientMsg::TapBpm)
            }
            KeyCode::Backspace => {
                self.flash("BPM RESET");
                Some(ClientMsg::ResetBpm)
            }
            KeyCode::Char('/') | KeyCode::Char('o') | KeyCode::Tab => {
                refresh_library(self.lib.clone());
                self.lib_view = cache::load_view(&self.root);
                self.browser = Some(Browser { query: String::new(), sel: 0, matching: false });
                None
            }
            KeyCode::Char('-') => {
                self.zoom = (self.zoom * 1.25).min(60.0);
                None
            }
            KeyCode::Char('=') | KeyCode::Char('+') => {
                self.zoom = (self.zoom / 1.25).max(1.5);
                None
            }
            KeyCode::Char('?') => {
                self.help = true;
                None
            }
            _ => None,
        };
        if let Some(m) = msg {
            self.send(m);
        }
        false
    }
}

/// Pick up BPM edits (tap, halve/double) made on any deck since the library was read
fn refresh_library(lib: Arc<Mutex<Library>>) {
    thread::spawn(move || {
        let paths: Vec<PathBuf> = lib.lock().unwrap().files.iter().map(|e| e.path.clone()).collect();
        let fresh: Vec<_> = paths.iter().map(|p| cache::library_info(p)).collect();
        let mut l = lib.lock().unwrap();
        for ((e, p), info) in l.files.iter_mut().zip(&paths).zip(fresh) {
            if let (true, Some((bpm, key))) = (e.path == *p, info) {
                e.bpm = bpm;
                e.key = key;
            }
        }
    });
}

fn scan_library(root: PathBuf, lib: Arc<Mutex<Library>>) {
    thread::spawn(move || {
        lib.lock().unwrap().scanning = true;
        let mut paths: Vec<PathBuf> = walkdir::WalkDir::new(&root)
            .follow_links(true)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .filter(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| AUDIO_EXTS.contains(&x.to_ascii_lowercase().as_str()))
            })
            .map(|e| e.into_path())
            .collect();
        paths.sort();
        let files = paths
            .into_iter()
            .map(|p| {
                let (bpm, key) = cache::library_info(&p).unwrap_or_default();
                Entry { bpm, key, path: p }
            })
            .collect();
        let mut l = lib.lock().unwrap();
        l.files = files;
        l.scanning = false;
    });
}

pub fn run(deck: DeckId, root: PathBuf, initial: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let sock = socket_path();
    let stream = UnixStream::connect(&sock)
        .map_err(|_| "engine is not running — start `termdj engine` in another terminal first")?;
    let view = Arc::new(Mutex::new(View { connected: true, ..Default::default() }));

    let rview = view.clone();
    let rstream = stream.try_clone()?;
    thread::spawn(move || {
        for line in BufReader::new(rstream).lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<ServerMsg>(&line) else { continue };
            let mut v = rview.lock().unwrap();
            match msg {
                ServerMsg::Track { info } => v.track = info,
                ServerMsg::State { mix } => v.mix = Some(mix),
            }
        }
        rview.lock().unwrap().connected = false;
    });

    let lib = Arc::new(Mutex::new(Library::default()));
    scan_library(root.clone(), lib.clone());

    let mut app = App {
        deck,
        tx: stream,
        view,
        lib,
        root,
        browser: None,
        lib_view: LibView::default(),
        zoom: 8.0,
        help: false,
        frame: 0,
        flash: None,
        wave_rect: Cell::new(Rect::default()),
        over_rect: Cell::new(Rect::default()),
    };
    app.send(ClientMsg::Hello { role: Role::Deck(deck) });
    if let Some(p) = initial {
        let abs = std::fs::canonicalize(&p).unwrap_or(p);
        app.send(ClientMsg::Load { path: abs.to_string_lossy().to_string() });
    }

    let mut term = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let res = (|| -> Result<(), Box<dyn Error>> {
        term.clear()?;
        loop {
            app.frame += 1;
            if let Some(t) = app.view.lock().unwrap().mix.as_ref().map(|m| m.theme) {
                set_theme(t);
            }
            term.draw(|f| {
                draw(f, &app);
                fix_colors(f.buffer_mut());
            })?;
            if event::poll(Duration::from_millis(16))? {
                while event::poll(Duration::ZERO)? {
                    match event::read()? {
                        Event::Key(k) if k.kind != KeyEventKind::Release => {
                            if app.on_key(k) {
                                return Ok(());
                            }
                        }
                        Event::Mouse(me) => app.on_mouse(me),
                        _ => {}
                    }
                }
            }
        }
    })();
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    res
}

// ───────────────────────────── drawing ─────────────────────────────

fn draw(f: &mut Frame, app: &App) {
    let v = app.view.lock().unwrap();
    let di = app.deck.idx();
    let acc = accent(di);
    let area = f.area();
    let empty = DeckState::default();
    let ds = v.mix.as_ref().and_then(|m| m.decks.get(di)).unwrap_or(&empty);

    let [head, info, wave, over, ctrl, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Min(5),
        Constraint::Length(2),
        Constraint::Length(7),
        Constraint::Length(1),
    ])
    .areas(area);

    // header
    let link = if v.connected {
        Span::styled(" ● LINK ", bold(green()))
    } else {
        Span::styled(" ○ ENGINE LOST ", bold(red()))
    };
    let ld = v.mix.as_ref().and_then(|m| m.leader(di).map(|j| (j, &m.decks[j])));
    let other_txt = match ld {
        Some((j, o)) => format!(
            "→ {} {} {} {} ",
            deck_name(j),
            if o.playing { "▶" } else { "❚❚" },
            o.eff_bpm().map_or("---.--".into(), |b| format!("{b:.2}")),
            o.key.clone().unwrap_or_default()
        ),
        _ => String::new(),
    };
    let mut hl = vec![
        Span::styled(" ▓▒░ ", st(acc)),
        Span::styled("T E R M D J", bold(text())),
        Span::styled(" ░▒▓ ", st(acc)),
        Span::styled(format!(" DECK {} ", app.deck.name()), Style::default().fg(Color::Black).bg(acc)),
    ];
    if let Some(t) = v.mix.as_ref().and_then(|m| m.recording) {
        hl.push(Span::styled(format!("  ● REC {}", fmt_hms(t)), bold(red())));
    }
    f.render_widget(Paragraph::new(Line::from(hl)), head);
    f.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(other_txt, st(muted())), link])).alignment(Alignment::Right),
        head,
    );

    draw_info(f, info, app, ds, v.mix.as_ref(), acc);

    // waveform
    let zoom_title = format!(" WAVE ±{:.1}s ", app.zoom / 2.0);
    let mut wtitle = vec![Span::styled(zoom_title, st(muted()))];
    if ds.keylock {
        wtitle.push(badge("KEYLOCK", acc));
    }
    if ds.sync_lock {
        wtitle.push(badge("SYNC LOCK", green()));
    }
    if ds.roll.is_some() {
        wtitle.push(badge("ROLL", Color::Rgb(255, 80, 255)));
    }
    let wblock = Block::bordered().border_type(BorderType::Rounded).border_style(st(dim())).title(Line::from(wtitle));
    let winner = wblock.inner(wave);
    f.render_widget(wblock, wave);
    app.wave_rect.set(winner);
    match &v.track {
        Some(t) => draw_wave(f.buffer_mut(), winner, t, ds, app.zoom, acc),
        None => {
            let msg = if let Some(l) = &ds.loading {
                format!("⟳ loading + analysing {l} …")
            } else {
                "NO TRACK  ·  press  /  to open the library".into()
            };
            let y = winner.y + winner.height / 2;
            f.render_widget(
                Paragraph::new(Span::styled(msg, st(muted()))).alignment(Alignment::Center),
                Rect::new(winner.x, y, winner.width, 1),
            );
        }
    }

    // overview (borderless)
    let oinner = Rect::new(over.x + 1, over.y, over.width.saturating_sub(2), over.height);
    app.over_rect.set(oinner);
    if let Some(t) = &v.track {
        draw_overview(f.buffer_mut(), oinner, t, ds, acc);
    }

    draw_controls(f, ctrl, ds, v.mix.as_ref(), di, acc, app.frame);

    let keys = " ? help  SPC play  c cue  1-4 hot  5-9 fx  ←→ nudge  ,. seek  ↑↓ vol  b sync  ⏎ tap  k keylock  v pfl  x roll  l loop  / load";
    f.render_widget(Paragraph::new(Span::styled(keys, st(dim()))), foot);

    drop(v);
    if app.help {
        draw_help(f, area, acc);
    }
    if let Some(b) = &app.browser {
        draw_browser(f, area, app, b, acc);
    }
}

fn draw_info(f: &mut Frame, area: Rect, app: &App, ds: &DeckState, mix: Option<&MixState>, acc: Color) {
    let key = match (&ds.key, &ds.key_name) {
        (Some(k), Some(n)) => format!(" · {k} {n}"),
        _ => String::new(),
    };
    let title = match (&ds.title, &ds.loading, &ds.error) {
        (_, Some(l), _) => format!(" ⟳ {l} "),
        (_, _, Some(e)) => format!(" ✖ {e} "),
        (Some(t), _, _) => format!(" {t}{key} "),
        _ => " — empty — ".into(),
    };
    let block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(st(acc))
        .title(Span::styled(truncate(&title, area.width.saturating_sub(4) as usize), bold(text())));
    let inner = block.inner(area);
    f.render_widget(block, area);

    // wide: [status][TIME][REMAIN][BPM][PITCH]  ·  narrow (<96 cols): [TIME][REMAIN][BPM]
    let wide = inner.width >= 96;
    let cols = if wide {
        Layout::horizontal([
            Constraint::Length(12),
            Constraint::Length(27),
            Constraint::Length(16),
            Constraint::Length(21),
            Constraint::Min(18),
        ])
        .split(inner)
    } else {
        Layout::horizontal([Constraint::Length(26), Constraint::Length(17), Constraint::Min(18)]).split(inner)
    };
    let (c_time, c_rem, c_bpm) = if wide { (1, 2, 3) } else { (0, 1, 2) };

    let state = if ds.loading.is_some() {
        Span::styled("⟳ LOAD", bold(yellow()))
    } else if ds.playing {
        Span::styled("▶ PLAY", bold(green()))
    } else {
        Span::styled("❚❚ CUE", bold(orange()))
    };
    let spin = spinner(app.frame, ds.playing);
    if wide {
        let bl = big(app.deck.name());
        let mut lines = vec![Line::from(state.clone())];
        for (i, r) in bl.iter().enumerate() {
            let extra = if i == 1 { format!("  {spin}") } else { String::new() };
            lines.push(Line::from(vec![Span::styled(r.clone(), bold(acc)), Span::styled(extra, st(acc))]));
        }
        f.render_widget(Paragraph::new(lines), cols[0]);
    }

    let cell = |label: &str, value: &str, color: Color| -> Vec<Line<'static>> {
        let b = big(value);
        let mut l = vec![Line::from(Span::styled(label.to_string(), st(muted())))];
        for r in b {
            l.push(Line::from(Span::styled(r, bold(color))));
        }
        l
    };

    let near_end = ds.duration > 0.0 && ds.duration - ds.position < 30.0 && ds.loaded();
    let tcol = if near_end && (app.frame / 15) % 2 == 0 { red() } else { text() };
    let mut tl = cell("TIME", &fmt_time(ds.position), tcol);
    if !wide {
        tl[0] = Line::from(vec![state, Span::styled(format!(" {spin}  TIME"), st(muted()))]);
    }
    f.render_widget(Paragraph::new(tl), cols[c_time]);

    let phase = mix.and_then(|m| m.phase_offset_ms(app.deck.idx()));
    let (ptxt, pcol) = match phase {
        Some(p) if p.abs() < 8.0 => (format!("Δ {p:+.0}ms ✓"), green()),
        Some(p) => (format!("Δ {p:+.0}ms"), if p.abs() < 30.0 { yellow() } else { red() }),
        None => ("Δ  --".into(), dim()),
    };
    let rem = vec![
        Line::from(Span::styled("REMAIN", st(muted()))),
        Line::from(Span::styled(format!("-{}", fmt_time(ds.duration - ds.position)), bold(text()))),
        Line::from(Span::styled(format!(" /{}", fmt_time(ds.duration)), st(muted()))),
        Line::from(Span::styled(ptxt, bold(pcol))),
    ];
    f.render_widget(Paragraph::new(rem), cols[c_rem]);

    let bpm_txt = ds.eff_bpm().map_or("---.-".into(), |b| format!("{b:.1}"));
    let mut bl_lines = cell("BPM", &bpm_txt, acc);

    let p = ds.pitch * 100.0;
    let ptxt = format!("{}{:.1}%", if p >= 0.0 { "+" } else { "-" }, p.abs());
    let pcol = if p.abs() < 0.05 { muted() } else { yellow() };
    let auto = mix.is_some_and(|m| m.auto_tempo);
    let auto_badge = if auto { badge("AUTO", yellow()) } else { Span::raw("") };
    let flash = match &app.flash {
        Some((m, t)) if t.elapsed() < Duration::from_millis(900) => format!("  {m}"),
        _ => String::new(),
    };
    if wide {
        f.render_widget(Paragraph::new(bl_lines), cols[c_bpm]);
        let mut pl = cell("PITCH", &ptxt, pcol);
        pl[0] = Line::from(vec![Span::styled("PITCH ", st(muted())), auto_badge, Span::styled(flash, bold(green()))]);
        f.render_widget(Paragraph::new(pl), cols[4]);
    } else {
        bl_lines[0] = Line::from(vec![
            Span::styled("BPM  ", st(muted())),
            Span::styled(format!("pitch {ptxt} "), bold(pcol)),
            auto_badge,
            Span::styled(flash, bold(green())),
        ]);
        f.render_widget(Paragraph::new(bl_lines), cols[c_bpm]);
    }
}

fn wave_color(c: [u8; 4], k: f32) -> Color {
    match theme().mono_wave {
        Some((r, g, b)) => {
            let a = (c[0] as f32 / 255.0).powf(0.5).max(0.35) * k;
            Color::Rgb((r as f32 * a) as u8, (g as f32 * a) as u8, (b as f32 * a) as u8)
        }
        None => Color::Rgb((c[1] as f32 * k) as u8, (c[2] as f32 * k) as u8, (c[3] as f32 * k) as u8),
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, ch: char, style: Style) {
    if let Some(c) = buf.cell_mut((x, y)) {
        c.set_char(ch).set_style(style);
    }
}

fn draw_wave(buf: &mut Buffer, area: Rect, t: &TrackInfo, ds: &DeckState, zoom: f64, acc: Color) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let w = area.width as i64;
    let wh = (area.height - 1) as i64; // first row = beat ticks
    let center = wh; // in half-row pixels (0..2*wh)
    let dt = zoom / w as f64;
    let cx = w / 2;
    let beat = ds.bpm.map(|b| 60.0 / b);
    let loop_bg = Color::Rgb(55, 45, 0);
    let roll_bg = Color::Rgb(70, 0, 70);

    for c in 0..w {
        let x = area.x + c as u16;
        let t0 = ds.position + (c - cx) as f64 * dt;
        let t1 = t0 + dt;
        let in_roll = ds.roll.is_some_and(|(s, e)| t0 < e && t1 > s);
        let in_loop = ds.loop_range.is_some_and(|(s, e)| t0 < e && t1 > s);
        let bg = if in_roll {
            roll_bg
        } else if in_loop {
            loop_bg
        } else {
            Color::Reset
        };

        let i0 = (t0 * t.wave_rate).floor() as i64;
        let i1 = ((t1 * t.wave_rate).ceil() as i64).max(i0 + 1);
        let mut best = [0u8; 4];
        for i in i0..i1 {
            if i >= 0 && (i as usize) < t.wave.len() {
                let v = t.wave[i as usize];
                if v[0] >= best[0] {
                    best = v;
                }
            }
        }
        let a = (best[0] as f64 / 255.0).powf(0.7);
        let len = (a * center as f64).round() as i64;
        let past = c < cx;
        let color = wave_color(best, if past { 0.4 } else { 1.0 });
        for row in 0..wh {
            let p0 = row * 2;
            let in0 = p0 >= center - len && p0 < center + len;
            let in1 = p0 + 1 >= center - len && p0 + 1 < center + len;
            let ch = match (in0, in1) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                _ => ' ',
            };
            put(buf, x, area.y + 1 + row as u16, ch, Style::default().fg(color).bg(bg));
        }

        let mut tick = (' ', Style::default().bg(bg));
        if let Some(bl) = beat {
            let k = ((t0 - ds.first_beat) / bl).ceil();
            let tb = ds.first_beat + k * bl;
            if tb < t1 && tb >= 0.0 && tb <= ds.duration {
                let down = (k as i64).rem_euclid(4) == 0;
                tick = if down { ('▼', bold(acc).bg(bg)) } else { ('╷', st(muted()).bg(bg)) };
            }
        }
        if (t0..t1).contains(&ds.cue) {
            tick = ('C', bold(orange()).bg(bg));
        }
        for (i, h) in ds.hotcues.iter().enumerate() {
            if h.is_some_and(|h| (t0..t1).contains(&h)) {
                tick = ((b'1' + i as u8) as char, Style::default().fg(Color::Black).bg(green()));
            }
        }
        put(buf, x, area.y, tick.0, tick.1);
    }
    let px = area.x + cx as u16;
    for y in area.y..area.y + area.height {
        put(buf, px, y, if y == area.y { '▼' } else { '┃' }, bold(Color::White));
    }
}

fn draw_overview(buf: &mut Buffer, area: Rect, t: &TrackInfo, ds: &DeckState, acc: Color) {
    if area.width < 4 || area.height < 2 || t.wave.is_empty() {
        return;
    }
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let w = area.width as usize;
    let n = t.wave.len();
    let dur = ds.duration.max(0.001);
    let col_of = |secs: f64| ((secs / dur) * w as f64).floor().clamp(0.0, (w - 1) as f64) as usize;
    let ph = col_of(ds.position);
    for c in 0..w {
        let a = c * n / w;
        let b = ((c + 1) * n / w).max(a + 1).min(n);
        let amp = t.wave[a..b].iter().map(|v| v[0]).max().unwrap_or(0) as f64 / 255.0;
        let lvl = ((amp.powf(0.7)) * 7.0).round() as usize;
        let color = if c < ph { acc } else { Color::Rgb(90, 90, 100) };
        put(buf, area.x + c as u16, area.y, BARS[lvl.min(7)], st(color));
        put(buf, area.x + c as u16, area.y + 1, '─', st(dim()));
    }
    if let Some((s, e)) = ds.loop_range {
        for c in col_of(s)..=col_of(e) {
            put(buf, area.x + c as u16, area.y + 1, '═', bold(yellow()));
        }
    }
    put(buf, area.x + col_of(ds.cue) as u16, area.y + 1, 'C', bold(orange()));
    for (i, h) in ds.hotcues.iter().enumerate() {
        if let Some(h) = h {
            put(buf, area.x + col_of(*h) as u16, area.y + 1, (b'1' + i as u8) as char, bold(green()));
        }
    }
    put(buf, area.x + ph as u16, area.y + 1, '▲', bold(Color::White));
    if let Some(c) = buf.cell_mut((area.x + ph as u16, area.y)) {
        c.set_bg(Color::White);
    }
}

fn draw_controls(f: &mut Frame, area: Rect, ds: &DeckState, mix: Option<&MixState>, di: usize, acc: Color, frame: u64) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st(dim()))
        .title(Span::styled(" MIXER STRIP ", st(muted())));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [left, right] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(inner);
    let kw = (left.width as usize).saturating_sub(20).clamp(6, 40);

    let eq_line = |name: &str, i: usize| -> Line<'static> {
        let mut v = vec![Span::styled(format!(" {name:<4}"), st(muted()))];
        if ds.kill[i] {
            let blink = (frame / 10) % 2 == 0;
            v.push(Span::styled(format!("{:─^w$}", " KILL ", w = kw), if blink { bold(red()) } else { st(red()) }));
        } else {
            v.extend(knob(ds.eq[i], -24.0, 6.0, 0.0, kw, acc));
        }
        v.push(Span::styled(format!(" {:+5.1}dB", ds.eq[i]), st(text())));
        Line::from(v)
    };
    let mut cues = vec![Span::styled(" CUES ", st(muted()))];
    for (i, h) in ds.hotcues.iter().enumerate() {
        match h {
            Some(t) => cues.push(Span::styled(
                format!("{} {} ", i + 1, fmt_time(*t)),
                Style::default().fg(Color::Black).bg(green()),
            )),
            None => cues.push(Span::styled(format!("{} ──:── ", i + 1), st(dim()))),
        }
        cues.push(Span::raw(" "));
    }
    let mut fxl = vec![Span::styled(" FX   ", st(muted()))];
    for (k, name) in FX_NAMES.iter().enumerate() {
        if ds.fx[k] {
            fxl.push(badge(&format!("{}{}", k + 5, name), yellow()));
        } else {
            fxl.push(Span::styled(format!(" {}{} ", k + 5, name), st(dim())));
        }
    }
    f.render_widget(
        Paragraph::new(vec![eq_line("HI", 2), eq_line("MID", 1), eq_line("LOW", 0), Line::from(cues), Line::from(fxl)]),
        left,
    );

    let vw = (right.width as usize).saturating_sub(20).clamp(6, 40);
    let vol_fill = (ds.volume * vw as f32).round() as usize;
    let vol = Line::from(vec![
        Span::styled(" VOL  ", st(muted())),
        Span::styled("█".repeat(vol_fill), st(acc)),
        Span::styled("░".repeat(vw - vol_fill), st(dim())),
        Span::styled(format!(" {:3.0}%", ds.volume * 100.0), st(text())),
    ]);
    let mut lvl = vec![Span::styled(" LVL  ", st(muted()))];
    lvl.extend(hmeter(ds.level, vw));
    let mut flt = vec![Span::styled(" FLT  ", st(muted())), Span::styled("LP ", st(muted()))];
    flt.extend(knob(ds.filter, -1.0, 1.0, 0.0, vw.saturating_sub(6), yellow()));
    flt.push(Span::styled(" HP", st(muted())));
    let loop_txt = match ds.loop_range {
        Some(_) => badge(&format!("⟳ LOOP {}", beats_str(ds.loop_beats)), yellow()),
        None => Span::styled(format!(" ⟳ loop {} ", beats_str(ds.loop_beats)), st(dim())),
    };
    let mut last = vec![loop_txt, Span::raw(" ")];
    last.extend(beat_lamps(ds.beat_pos(), acc));
    if let Some((j, o)) = mix.and_then(|m| m.leader(di).map(|j| (j, &m.decks[j]))) {
        last.extend(beat_lamps(o.beat_pos(), accent(j)));
    }
    let side = match ds.xf_side {
        -1 => "XF:A",
        1 => "XF:B",
        _ => "THRU",
    };
    let fl = |on: bool, s: &str, c: Color| if on { badge(s, c) } else { Span::styled(format!(" {s} "), st(dim())) };
    let flags = Line::from(vec![
        Span::styled(format!(" amt {:3.0}% ", ds.fx_amount * 100.0), st(text())),
        Span::styled(format!("{}♩ ", beats_str(ds.fx_beats)), st(text())),
        fl(ds.keylock, "KL", acc),
        fl(ds.pfl, "PFL", yellow()),
        fl(ds.roll.is_some(), "ROLL", Color::Rgb(255, 80, 255)),
        fl(ds.sync_lock, "SYNC", green()),
        Span::styled(format!(" {side}"), st(muted())),
    ]);
    f.render_widget(Paragraph::new(vec![vol, Line::from(lvl), Line::from(flt), Line::from(last), flags]), right);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h)
}

fn draw_browser(f: &mut Frame, area: Rect, app: &App, b: &Browser, acc: Color) {
    let r = centered(area, area.width.saturating_sub(4).min(120), area.height.saturating_sub(2));
    f.render_widget(Clear, r);
    let list = app.filtered(b);
    let (scanning, total, analyzing) = {
        let l = app.lib.lock().unwrap();
        (l.scanning, l.files.len(), l.analyzing)
    };
    let status = match analyzing {
        Some((d, n)) => format!(" · analysing {d}/{n}"),
        None if scanning => " · scanning…".into(),
        None => String::new(),
    };
    let sort = match app.lib_view.sort {
        Sort::Name => "name",
        Sort::Bpm => "bpm",
        Sort::Key => "key",
        Sort::Manual => "manual",
    };
    let title = format!(" LIBRARY · {}/{}{} ", list.len(), total, status);
    let (rb, rk) = app.reference();
    let mut bottom = vec![Span::styled(" ↑↓ ENTER load · ESC · ^S sort:", st(muted())), Span::styled(sort, bold(text()))];
    bottom.push(Span::styled(" · ⇧↑↓/^U^D move · ^F match", st(muted())));
    if b.matching {
        bottom.push(badge(
            &format!("{} {}", rb.map_or("—".into(), |x| format!("{x:.1}")), rk.clone().unwrap_or_else(|| "—".into())),
            green(),
        ));
    }
    bottom.push(Span::styled(" · ^A analyse all ", st(muted())));
    let block = Block::bordered()
        .border_type(BorderType::Double)
        .border_style(st(acc))
        .title(Span::styled(title, bold(text())))
        .title_bottom(Line::from(bottom));
    let inner = block.inner(r);
    f.render_widget(block, r);
    if inner.height < 3 {
        return;
    }
    let cursor = if (app.frame / 20) % 2 == 0 { "█" } else { " " };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" > ", bold(acc)),
            Span::styled(b.query.clone(), bold(text())),
            Span::styled(cursor, st(acc)),
            Span::styled(format!("   {}", app.root.display()), st(dim())),
        ])),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let rows = (inner.height - 2) as usize;
    let start = b.sel.saturating_sub(rows.saturating_sub(1));
    let mut lines = Vec::new();
    let w = inner.width as usize;
    for (i, e) in list.iter().enumerate().skip(start).take(rows) {
        let rel = e.path.strip_prefix(&app.root).unwrap_or(&e.path).to_string_lossy().to_string();
        let bpm = e.bpm.map_or("  ---  ".into(), |x| format!("{x:6.1} "));
        let key = format!("{:>3} ", e.key.clone().unwrap_or_else(|| "·".into()));
        let name = truncate(&rel, w.saturating_sub(16));
        let ok_key = match (&e.key, &rk) {
            (Some(k), Some(r)) => camelot_compatible(k, r),
            _ => false,
        };
        if i == b.sel {
            lines.push(Line::from(Span::styled(
                format!(" ▶{bpm}{key}{name:<w$}", w = w.saturating_sub(13)),
                Style::default().fg(Color::Black).bg(acc),
            )));
        } else {
            lines.push(Line::from(vec![
                Span::styled(format!("  {bpm}"), st(accent(1))),
                Span::styled(key, if ok_key { bold(green()) } else { st(muted()) }),
                Span::styled(name, st(text())),
            ]));
        }
    }
    if list.is_empty() {
        let msg = if total == 0 && !scanning {
            format!("   no audio files in {} — run with --dir <folder>", app.root.display())
        } else if b.matching {
            "   nothing matches tempo/key (^F to turn the filter off, ^A to analyse the library)".into()
        } else {
            "   nothing matches".into()
        };
        lines.push(Line::from(Span::styled(msg, st(muted()))));
    }
    f.render_widget(Paragraph::new(lines), Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 2));
}

fn draw_help(f: &mut Frame, area: Rect, acc: Color) {
    let rows: &[(&str, &str)] = &[
        ("SPACE / c", "play-pause / cue (set when paused, return when playing)"),
        ("1-4  ⇧1-4  0", "hot cue set-or-jump · clear one · clear all"),
        ("← →  wheel", "nudge (pitch bend) · jog when paused"),
        (", .  < >", "seek ±4 / ±16 beats  ·  click overview = seek"),
        ("↑ ↓", "channel volume"),
        ("q a / w s / p", "pitch ±0.1% / ±1% / reset"),
        ("b", "sync + phase LOCK (press again to release)"),
        ("m / M", "this track's tempo → MASTER (auto) / auto on-off"),
        ("k", "keylock: tempo changes without changing the key"),
        ("v", "PFL: send this deck to the headphones"),
        ("e d / r f / t g", "EQ HI / MID / LOW   ·   E R T  kill"),
        ("y h / n", "filter → HP / → LP / reset"),
        ("5 6 7 8 9", "FX: echo · reverb · flanger · crush · gate"),
        ("u j / i I", "FX amount ± / FX length (beats)"),
        ("x", "roll (beat repeat, slip) on/off"),
        ("l  [ ]", "loop on/off · halve / double length"),
        ("{ } / ( )", "halve / double BPM · shift beat grid ∓5 ms"),
        ("ENTER / BKSP", "tap BPM (4+ taps while playing) / back to analysed"),
        ("z", "crossfader side A / THRU / B"),
        ("- =", "waveform zoom"),
        ("/ o TAB", "library (^S sort, ⇧↑↓ or ^U ^D move, ^F match, ^A all)"),
        ("Ctrl-C", "quit this deck"),
    ];
    let r = centered(area, 74, rows.len() as u16 + 2);
    f.render_widget(Clear, r);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| Line::from(vec![Span::styled(format!(" {k:>16}  "), bold(acc)), Span::styled(*d, st(text()))]))
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Double)
                .border_style(st(acc))
                .title(Span::styled(" KEYS ", bold(text())))
                .title_bottom(Span::styled(" any key to close ", st(muted()))),
        ),
        r,
    );
}
