<div align="center">

```
████████ ███████ ██████  ███    ███ ██████       ██
   ██    ██      ██   ██ ████  ████ ██   ██      ██
   ██    █████   ██████  ██ ████ ██ ██   ██      ██
   ██    ██      ██   ██ ██  ██  ██ ██   ██ ██   ██
   ██    ███████ ██   ██ ██      ██ ██████   █████
```

### a DJ mixer that lives in your terminal

**one terminal = one deck** · up to 4 decks · master engine · ASCII / geek UI

![Rust](https://img.shields.io/badge/rust-2021-orange?style=flat-square&logo=rust)
![Platform](https://img.shields.io/badge/platform-macOS-lightgrey?style=flat-square&logo=apple)
![TUI](https://img.shields.io/badge/TUI-ratatui-8A2BE2?style=flat-square)
![Formats](https://img.shields.io/badge/mp3%20·%20flac%20·%20wav%20·%20m4a%20·%20ogg%20·%20aiff-local%20files-ff69b4?style=flat-square)

<img src="assets/termdj.gif" alt="termdj in action" width="100%">

</div>

---

## ✦ What it is

termdj is a full DJ setup made of terminal windows. The **engine** terminal owns the sound card and shows the
master section: VU meters, spectrum/oscilloscope, crossfader, tempo. Each **deck** opens in its own terminal,
with a big-digit display, a scrolling beat-gridded waveform, a mixer strip and a library browser.

<p align="center">
  <img src="assets/termdj.png" alt="termdj: engine on top, decks A and B below" width="100%">
  <br>
  <sub>engine + master on top, deck A and deck B below · theme NEON</sub>
</p>

## ✦ Features

|  |  |
|---|---|
| 🎚 **Mixing** | 3-band EQ with kills, LP/HP filter, constant-power crossfader with curves, soft clipper |
| 🥁 **Beat tools** | BPM + beat grid + key detection (Camelot), sync with continuous **phase lock**, tap tempo, master tempo |
| 🎛 **FX rack** | ping-pong echo (beat-synced), reverb, flanger, bitcrusher, gate, **slip roll** |
| 🔁 **Performance** | 4 hot cues per track, loops (halve/double), nudge, jog, **keylock** (WSOLA time-stretch) |
| 🎧 **Headphones** | PFL cue on a second device, on outputs 3/4 of a 4-channel interface, or split mode on one stereo out |
| ⏺ **Record** | records the mix to WAV with a tracklist; every set is logged automatically |
| 🎹 **MIDI** | every connected controller is opened, bindings in a JSON file, live MIDI monitor for mapping |
| 🎨 **Themes** | NEON · PHOSPHOR · AMBER · SYNTHWAVE, truecolor or 256-colour fallback |

## ✦ Requirements

| | |
|---|---|
| **OS** | macOS (developed and tested on macOS 15). Linux should work but is untested — install `libasound2-dev` (ALSA). **Windows is not supported** yet — if termdj gets popular, a Windows version is next. ⭐ Star the repo to vote! |
| **Rust** | recent stable toolchain via [rustup](https://rustup.rs) (built with 1.93) |
| **Terminal** | any modern terminal with truecolor and mouse support — iTerm2, WezTerm, Kitty, Alacritty, Ghostty. Apple Terminal works with a 256-colour palette |
| **Screen** | engine ≈ 200×45, each deck ≈ 130×30 characters — a large display or several windows side by side |
| **Audio** | any output device; for headphone cue — a second device (USB DAC) or a 4-channel interface |
| **RAM** | tracks are decoded fully into memory: ~100 MB per 5-minute track (32-bit float stereo) |
| **MIDI** | optional, any class-compliant controller |

## ✦ Quick start

```sh
cargo build --release

./target/release/termdj engine [--cue-device NAME]    # terminal 1: audio engine + master
./target/release/termdj deck a --dir ~/Music          # terminal 2   (b, c, d — more terminals)
./target/release/termdj devices                       # list audio outputs for --cue-device
./target/release/termdj analyze FILE...               # BPM / key / grid in the shell
```

> 💡 Start the engine first, then open a terminal for each deck. Press `?` on any deck for help.

## ✦ Deck keys

| key | action |
|---|---|
| `SPACE` / `c` | play-pause / cue (set when paused, return when playing) |
| `1`–`4` / `⇧1`–`⇧4` / `0` | hot cue set-or-jump / clear one / clear all (saved per track) |
| `←` `→`, mouse wheel | nudge (pitch bend) — jog when paused |
| `,` `.` / `<` `>` | seek ±4 / ±16 beats · **click the overview** to jump |
| `↑` `↓` | channel volume |
| `q` `a` / `w` `s` / `p` | pitch ±0.1% / ±1% / reset |
| `b` | sync + continuous **phase lock** (press again to release) |
| `m` / `M` | this track's tempo → master tempo + AUTO / AUTO on-off |
| `k` | **keylock** — tempo changes keep the key (WSOLA time-stretch) |
| `v` | **PFL** — this deck into the headphones |
| `e d` `r f` `t g` / `E R T` | EQ HI / MID / LOW / kills |
| `y` `h` / `n` | filter → HP / → LP / reset |
| `5`–`9` | FX: echo (ping-pong, beat-synced) · reverb · flanger · bitcrusher · gate |
| `u` `j` / `i` `I` | FX amount / FX length in beats (1/8 … 4) |
| `x` | **roll** (beat-repeat, slip: the track keeps running underneath) |
| `l` / `[` `]` | loop on/off / halve-double |
| `{` `}` / `(` `)` | halve-double BPM / shift the beat grid ∓5 ms (saved) |
| `ENTER` / `BACKSPACE` | **tap BPM**: 4+ taps on the beat while playing set the track's BPM and grid (saved) / back to the analysed BPM and grid |
| `z` | crossfader side A / THRU / B |
| `-` `=` | waveform zoom |
| `/` `o` `TAB` | library: type to search · `^S` sort name/BPM/key/manual (remembered) · `⇧↑` `⇧↓` or `^U` `^D` move the track in the manual order · `^F` only tracks that match tempo+key · `^A` analyse whole library |
| `?` | help · `Ctrl-C` quit |

## ✦ Engine keys

| key | action |
|---|---|
| `a` · `[ ]` `{ }` · `t` · `1`–`4` | AUTO tempo · tempo ±0.1/±1 · tap · take tempo from deck |
| `r` | **record** the mix → `~/Music/termdj/mix-<date>.wav` (+ tracklist `.txt`) |
| `←` `→` (`⇧` fast), mouse | crossfader · `z` `x` `c` cut A / centre / B · `v` curve |
| `↑` `↓` | master volume |
| `,` `.` / `-` `=` / `s` | headphone cue↔master mix / headphone volume / split mode |
| `o` / `T` | spectrum → oscilloscope → off / theme (NEON, PHOSPHOR, AMBER, SYNTHWAVE) |
| `Ctrl-C` | quit |

## ✦ Headphones (cue)

- `--cue-device NAME` — second audio device (USB DAC / headphones), name substring from `termdj devices`;
- a 4-channel interface: outputs 3/4 are the headphones automatically;
- `s` split mode with one stereo output: left = master, right = cue (Y-cable trick).

## ✦ Set tracklist & library cache

- every track that starts playing goes into `~/Music/termdj/sets/set-<date>.txt` (and the recording's `.txt`);
- analysis (BPM, beat grid, key in Camelot, waveform) is cached in `~/.termdj/cache`, so reloading is instant;
  hot cues, cue point, grid shift and BPM halving/doubling are saved per track.

## ✦ MIDI

Every connected controller is opened. Bindings: `~/.termdj/midi.json` (created on first start with a generic
layout and a list of all actions). The engine status line shows each incoming message (`ch1 CC 21 = 65`) — use it
to map your controller.

## ✦ How it works

```
 ┌──────────────┐   ┌──────────────┐   ┌──────────────┐
 │  deck a TUI  │   │  deck b TUI  │   │  deck c/d …  │
 └──────┬───────┘   └──────┬───────┘   └──────┬───────┘
        │  newline-delimited JSON over a Unix socket  │
        └──────────────────┬──────────────────────────┘
                   ┌───────▼────────┐
                   │     engine     │  decode · EQ · FX · sync · mixer · rec
                   └───────┬────────┘
                       cpal → CoreAudio
```

- The engine owns the audio device (cpal → CoreAudio) and the decks; deck terminals are thin TUI clients talking
  newline-delimited JSON over a Unix socket (`$TMPDIR/termdj.sock`, override with `TERMDJ_SOCK`).
- Tracks are decoded into memory (symphonia), played with fractional-rate interpolation, or through a WSOLA
  stretcher when keylock is on. 3-band EQ + LP/HP filter (biquads), FX rack, constant-power crossfader, soft clipper.
- Sync lock is a phase controller: the follower's speed is corrected continuously towards the leader's beat grid.
- Terminals without 24-bit colour (Apple Terminal) get a 256-colour palette automatically (`TERMDJ_COLOR=256|truecolor`).

## ✦ License

[MIT](LICENSE)

<div align="center"><sub>made for late nights and loud terminals ▌▌▌</sub></div>
