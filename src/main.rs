mod deck_ui;
mod cache;
mod decode;
mod dsp;
mod engine;
mod fx;
mod midi;
mod mixer_ui;
mod proto;
mod record;
mod ui;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

const USAGE: &str = "\
termdj — terminal DJ mixer

USAGE
  termdj engine [--cue-device NAME]       audio engine + master/crossfader (start first)
  termdj deck <a|b|c|d> [--dir DIR] [FILE] one deck per terminal
  termdj devices                          list audio outputs (for --cue-device)
  termdj analyze FILE...                  print detected BPM / key / first beat

Library defaults to ~/Music (override with --dir or TERMDJ_DIR).";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res: Result<(), Box<dyn std::error::Error>> = match args.first().map(String::as_str) {
        Some("engine") => engine::run(&args[1..]),
        Some("devices") => engine::list_devices(),
        Some("deck") => run_deck(&args[1..]),
        Some("analyze") => {
            for f in &args[1..] {
                match decode::load(std::path::Path::new(f)) {
                    Ok(t) => println!(
                        "{:>8} bpm  {:>3} {:<4} first beat {:.3}s  {:.1}s  {}",
                        t.info.bpm.map_or("?".into(), |b| format!("{b:.2}")),
                        t.info.key.clone().unwrap_or_default(),
                        t.info.key_name.clone().unwrap_or_default(),
                        t.info.first_beat,
                        t.info.duration,
                        t.info.title
                    ),
                    Err(e) => println!("{f}: {e}"),
                }
            }
            Ok(())
        }
        _ => {
            println!("{USAGE}");
            Ok(())
        }
    };
    if let Err(e) = res {
        eprintln!("termdj: {e}");
        std::process::exit(1);
    }
}

fn run_deck(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let deck = args
        .first()
        .and_then(|s| proto::DeckId::parse(s))
        .ok_or("which deck? use: termdj deck a | termdj deck b")?;
    let mut dir: Option<PathBuf> = std::env::var_os("TERMDJ_DIR").map(PathBuf::from);
    let mut file = None;
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        if a == "--dir" {
            dir = it.next().map(PathBuf::from);
        } else {
            file = Some(PathBuf::from(a));
        }
    }
    let root = dir.unwrap_or_else(|| {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Music")).unwrap_or_else(|| PathBuf::from("."))
    });
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    deck_ui::run(deck, root, file)
}
