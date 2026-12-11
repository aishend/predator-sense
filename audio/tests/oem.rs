//! Acer's configuration for this laptop, applied to the real engine. Needs Acer's files in
//! `~/.local/share/predator-audio/dts`; without them the tests say so and pass.

use predator_audio::{
    engine::{Engine, Library, Position},
    oem::{Config, Output, Sound},
};
use std::path::PathBuf;

fn dir() -> Option<PathBuf> {
    let d = std::env::var_os("PREDATOR_AUDIO_DTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share/predator-audio/dts"));
    if d.join("dtstech64.dll").exists() {
        Some(d)
    } else {
        eprintln!("skipped: no DTS files in {}", d.display());
        None
    }
}

#[test]
fn config_has_all_24_modes() {
    let Some(d) = dir() else { return };
    let cfg = Config::load(&d).unwrap();
    assert_eq!(cfg.modes.len(), 24);
    for s in Sound::ALL {
        for o in Output::ALL {
            cfg.mode(s, o).unwrap();
        }
    }
    let music = cfg.mode(Sound::Music, Output::Speakers).unwrap();
    let bass = music.for_engine(Position::Mfx).find(|s| s.name == "Eagle-TBHDX Bass Level").unwrap();
    assert_eq!(bass.value, "34");
}

/// Every mode for every output is accepted by both engines, and every numeric setting reads back as set.
#[test]
fn every_mode_applies_and_reads_back() {
    let Some(d) = dir() else { return };
    let cfg = Config::load(&d).unwrap();
    let lib = Library::load(&d).unwrap();
    for pos in [Position::Sfx, Position::Mfx] {
        let mut e = Engine::new(lib, pos).unwrap();
        e.init(2, 48_000).unwrap();
        for m in &cfg.modes {
            let skipped = m.apply(&mut e).unwrap_or_else(|err| panic!("{:?}/{:?} on {pos:?}: {err}", m.sound, m.output));
            assert!(skipped.iter().all(|s| s.name == "Eagle-PEREQ Hearing Test"), "{skipped:?}");
            for s in m.for_engine(pos) {
                let Some(c) = e.control(&s.name) else { continue };
                if let (true, Ok(v)) = (c.choices.is_empty(), s.value.parse::<i32>()) {
                    // The engine keeps each value as an i32 or an f32, depending on the parameter.
                    let got = e.get_int(&s.name);
                    assert!(
                        got == Some(v) || got == Some((v as f32).to_bits() as i32),
                        "{:?}/{:?} {pos:?} {} = {v}, engine has {got:?}",
                        m.sound,
                        m.output,
                        s.name
                    );
                } else if let (Some(i), Some(got)) = (c.choices.iter().position(|x| *x == s.value), e.get_int(&s.name)) {
                    // Some choice controls (e.g. Eagle-Product Name) are write-only; readable ones give the index.
                    assert_eq!(got, i as i32, "{:?}/{:?} {pos:?} {}", m.sound, m.output, s.name);
                }
            }
        }
    }
}

/// Music on the speakers changes the sound (bass, EQ, limiter); Off leaves a tone nearly as it was.
#[test]
fn music_mode_shapes_the_sound() {
    let Some(d) = dir() else { return };
    let cfg = Config::load(&d).unwrap();
    let lib = Library::load(&d).unwrap();
    let n = 48_000;
    // 60 Hz + 1 kHz, the kind of signal the speaker tuning reshapes.
    let x: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / 48_000.0;
            0.2 * (2.0 * std::f32::consts::PI * 60.0 * t).sin() + 0.2 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()
        })
        .collect();
    let run = |sound| {
        let mut e = Engine::new(lib, Position::Mfx).unwrap();
        e.init(2, 48_000).unwrap();
        cfg.mode(sound, Output::Speakers).unwrap().apply(&mut e).unwrap();
        let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
        e.process(&[&x, &x], &mut [&mut l, &mut r]).unwrap();
        l
    };
    let off = run(Sound::Off);
    let music = run(Sound::Music);
    let diff = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(p, q)| (p - q).powi(2)).sum::<f32>();
    let input_off = diff(&x[n / 2..], &off[n / 2..]);
    let music_off = diff(&music[n / 2..], &off[n / 2..]);
    eprintln!("off vs input {input_off:.4}, music vs off {music_off:.4}");
    assert!(music_off > 1.0, "Music mode left the sound unchanged");
}

/// The engine's delay, from an impulse; in Off mode the speakers' sound comes out unchanged after that delay.
#[test]
fn off_mode_is_transparent_after_its_delay() {
    let Some(d) = dir() else { return };
    let cfg = Config::load(&d).unwrap();
    let lib = Library::load(&d).unwrap();
    let n = 9600;
    let mut x = vec![0f32; n];
    for (i, v) in x.iter_mut().enumerate() {
        *v = 0.3 * ((i as f32) * 0.0731).sin() * ((i as f32) * 0.0013).cos();
    }
    for pos in [Position::Sfx, Position::Mfx] {
        let mut e = Engine::new(lib, pos).unwrap();
        e.init(2, 48_000).unwrap();
        cfg.mode(Sound::Off, Output::Speakers).unwrap().apply(&mut e).unwrap();
        let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
        e.process(&[&x, &x], &mut [&mut l, &mut r]).unwrap();
        // Best alignment within 2048 frames.
        let err = |lag: usize| x[..n - lag].iter().zip(&l[lag..]).map(|(a, b)| (a - b).powi(2)).sum::<f32>();
        let lag = (0..2048).min_by(|&a, &b| err(a).total_cmp(&err(b))).unwrap();
        let rel = err(lag) / x[..n - lag].iter().map(|a| a * a).sum::<f32>();
        eprintln!("{pos:?} Off: delay {lag} frames ({:.1} ms), residual {:.2e}", lag as f32 / 48.0, rel);
        assert!(rel < 0.05, "{pos:?} Off mode changes the sound: residual {rel}");
    }
}

/// An engine `engine_active` leaves out really changes nothing: its output is its input, delayed.
#[test]
fn inactive_engines_are_transparent() {
    let Some(d) = dir() else { return };
    let cfg = Config::load(&d).unwrap();
    let lib = Library::load(&d).unwrap();
    let n = 9600;
    let x: Vec<f32> = (0..n).map(|i| 0.3 * ((i as f32) * 0.0731).sin() * ((i as f32) * 0.0013).cos()).collect();
    let mut checked = 0;
    for m in &cfg.modes {
        for pos in [Position::Sfx, Position::Mfx] {
            if m.engine_active(pos) {
                continue;
            }
            let mut e = Engine::new(lib, pos).unwrap();
            e.init(2, 48_000).unwrap();
            m.apply(&mut e).unwrap();
            let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
            e.process(&[&x, &x], &mut [&mut l, &mut r]).unwrap();
            let lag = e.max_block();
            let err: f32 = x[..n - lag].iter().zip(&l[lag..]).map(|(a, b)| (a - b).powi(2)).sum();
            let rel = err / x[..n - lag].iter().map(|a| a * a).sum::<f32>();
            eprintln!("{:?}/{:?} {pos:?} inactive: residual {rel:.2e}", m.sound, m.output);
            assert!(rel < 1e-6, "{:?}/{:?} {pos:?} is not transparent: {rel}", m.sound, m.output);
            checked += 1;
        }
    }
    assert!(checked > 0);
}
