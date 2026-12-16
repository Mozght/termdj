//! MIDI input: every connected controller is opened; bindings live in ~/.termdj/midi.json.
//! The engine screen shows the last incoming message so mapping a new controller is easy.

use crate::cache;
use crate::engine::Shared;
use crate::proto::{ClientMsg, DeckId};
use midir::{MidiInput, MidiInputConnection};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Binding {
    /// "cc" or "note"
    pub kind: String,
    /// MIDI channel 1-16
    pub ch: u8,
    pub num: u8,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct MapFile {
    #[serde(rename = "_help")]
    help: Vec<String>,
    bindings: Vec<Binding>,
}

fn b(kind: &str, ch: u8, num: u8, action: &str, deck: Option<&str>) -> Binding {
    Binding { kind: kind.into(), ch, num, action: action.into(), deck: deck.map(String::from) }
}

/// Generic default: deck A on channel 1, deck B on channel 2, mixer on channel 1.
fn default_map() -> MapFile {
    let mut v = Vec::new();
    for (ch, d) in [(1u8, "A"), (2u8, "B")] {
        let d = Some(d);
        v.push(b("note", ch, 11, "play", d));
        v.push(b("note", ch, 12, "cue", d));
        v.push(b("note", ch, 13, "sync", d));
        v.push(b("note", ch, 14, "pfl", d));
        v.push(b("note", ch, 15, "loop", d));
        v.push(b("note", ch, 16, "roll", d));
        v.push(b("note", ch, 17, "keylock", d));
        for i in 0..4 {
            v.push(b("note", ch, 36 + i, &format!("hotcue{}", i + 1), d));
        }
        for i in 0..5 {
            v.push(b("note", ch, 40 + i, &format!("fx{}", i + 1), d));
        }
        v.push(b("cc", ch, 7, "volume", d));
        v.push(b("cc", ch, 16, "eq_low", d));
        v.push(b("cc", ch, 17, "eq_mid", d));
        v.push(b("cc", ch, 18, "eq_high", d));
        v.push(b("cc", ch, 19, "filter", d));
        v.push(b("cc", ch, 20, "pitch", d));
        v.push(b("cc", ch, 21, "jog", d));
        v.push(b("cc", ch, 22, "fx_amount", d));
    }
    v.push(b("cc", 1, 8, "crossfader", None));
    v.push(b("cc", 1, 9, "master", None));
    v.push(b("note", 1, 50, "auto_tempo", None));
    v.push(b("note", 1, 51, "tap", None));
    v.push(b("note", 1, 52, "record", None));
    MapFile {
        help: vec![
            "Edit bindings to match your controller. The engine screen shows each incoming message (e.g. 'ch1 CC 21 = 65').".into(),
            "kind: cc | note.  ch: 1-16.  deck: A-D (for deck actions).".into(),
            "deck buttons: play cue sync pfl loop roll keylock master_tempo hotcue1-4 fx1-5".into(),
            "deck knobs (0-127): volume eq_low eq_mid eq_high filter pitch fx_amount   relative: jog".into(),
            "mixer: crossfader master cue_mix cue_vol (knobs)  auto_tempo tap record (buttons)".into(),
        ],
        bindings: v,
    }
}

fn load_bindings() -> Vec<Binding> {
    let path = cache::root().join("midi.json");
    if let Ok(s) = std::fs::read(&path) {
        if let Ok(m) = serde_json::from_slice::<MapFile>(&s) {
            return m.bindings;
        }
    }
    let m = default_map();
    let _ = std::fs::create_dir_all(cache::root());
    if let Ok(s) = serde_json::to_vec_pretty(&m) {
        let _ = std::fs::write(&path, s);
    }
    m.bindings
}

fn knob_eq(v: f32) -> f32 {
    if v < 64.0 {
        -24.0 * (1.0 - v / 64.0)
    } else {
        6.0 * (v - 64.0) / 63.0
    }
}

fn handle(shared: &Shared, binds: &[Binding], msg: &[u8]) {
    if msg.len() < 3 {
        return;
    }
    let status = msg[0] & 0xF0;
    let ch = (msg[0] & 0x0F) + 1;
    let (kind, num, val) = match status {
        0x90 => ("note", msg[1], msg[2]),
        0x80 => ("note", msg[1], 0),
        0xB0 => ("cc", msg[1], msg[2]),
        _ => return,
    };
    let Ok(mut m) = shared.lock() else { return };
    m.last_midi = Some(format!("ch{ch} {} {num} = {val}", if kind == "cc" { "CC" } else { "NOTE" }));
    let press = val > 0;
    let v = val as f32;
    for bd in binds.iter().filter(|bd| bd.kind == kind && bd.ch == ch && bd.num == num) {
        let deck = bd.deck.as_deref().and_then(DeckId::parse).map(|d| d.idx()).unwrap_or(0);
        let trig = |m: &mut crate::engine::Mixer, msg: ClientMsg| {
            if press {
                m.apply(deck, &msg)
            }
        };
        match bd.action.as_str() {
            "play" => trig(&mut m, ClientMsg::TogglePlay),
            "cue" => trig(&mut m, ClientMsg::Cue),
            "sync" => trig(&mut m, ClientMsg::Sync),
            "pfl" => trig(&mut m, ClientMsg::Pfl),
            "loop" => trig(&mut m, ClientMsg::LoopToggle),
            "roll" => trig(&mut m, ClientMsg::Roll),
            "keylock" => trig(&mut m, ClientMsg::Keylock),
            "master_tempo" => trig(&mut m, ClientMsg::MasterFromDeck),
            a if a.starts_with("hotcue") => {
                if let Some(n) = a[6..].parse::<usize>().ok().filter(|n| (1..=4).contains(n)) {
                    trig(&mut m, ClientMsg::HotCue { n: n - 1 })
                }
            }
            a if a.starts_with("fx") && a != "fx_amount" => {
                if let Some(n) = a[2..].parse::<usize>().ok().filter(|n| (1..=5).contains(n)) {
                    trig(&mut m, ClientMsg::Fx { n: n - 1 })
                }
            }
            "volume" => m.apply(deck, &ClientMsg::SetVolume { v: v / 127.0 }),
            "eq_low" => m.apply(deck, &ClientMsg::SetEq { band: 0, db: knob_eq(v) }),
            "eq_mid" => m.apply(deck, &ClientMsg::SetEq { band: 1, db: knob_eq(v) }),
            "eq_high" => m.apply(deck, &ClientMsg::SetEq { band: 2, db: knob_eq(v) }),
            "filter" => m.apply(deck, &ClientMsg::SetFilter { v: ((v - 64.0) / 63.0).clamp(-1.0, 1.0) }),
            "pitch" => m.apply(deck, &ClientMsg::SetPitch { v: ((v as f64 - 64.0) / 63.0) * 0.08 }),
            "fx_amount" => m.apply(deck, &ClientMsg::SetFxAmount { v: v / 127.0 }),
            "jog" => {
                let d = if val < 64 { val as f64 } else { val as f64 - 128.0 };
                if d != 0.0 {
                    m.apply(deck, &ClientMsg::Nudge { dir: d.signum() })
                }
            }
            "crossfader" => m.crossfader = v / 127.0 * 2.0 - 1.0,
            "master" => m.master = v / 127.0,
            "cue_mix" => m.cue_mix = v / 127.0,
            "cue_vol" => m.cue_vol = v / 127.0,
            "auto_tempo" if press => {
                let on = !m.auto_tempo;
                m.set_auto(on)
            }
            "tap" if press => m.tap(),
            "record" if press => m.toggle_record(),
            _ => {}
        }
    }
}

/// Open every MIDI input port. Keep the returned connections alive.
pub fn start(shared: Shared) -> Vec<MidiInputConnection<()>> {
    let binds = load_bindings();
    let mut conns = Vec::new();
    let Ok(probe) = MidiInput::new("termdj-probe") else { return conns };
    let count = probe.ports().len();
    let mut names = Vec::new();
    for idx in 0..count {
        // a fresh client per port: midir consumes the input on connect
        let Ok(input) = MidiInput::new("termdj") else { continue };
        let Some(port) = input.ports().get(idx).cloned() else { continue };
        let name = input.port_name(&port).unwrap_or_else(|_| "midi".into());
        let (s, b) = (shared.clone(), binds.clone());
        if let Ok(c) = input.connect(&port, "termdj-in", move |_, msg, _| handle(&s, &b, msg), ()) {
            names.push(name);
            conns.push(c);
        }
    }
    if let Ok(mut m) = shared.lock() {
        m.midi_ports = names;
    }
    conns
}
