//! The real DTS engine of this laptop: creation, control table, settings and processing. Needs Acer's files
//! in `~/.local/share/predator-audio/dts` (`predatorctl audio setup`); without them the tests say so and pass.

use predator_audio::engine::{Engine, Library, Position};
use std::path::PathBuf;

fn lib() -> Option<Library> {
    let d = std::env::var_os("PREDATOR_AUDIO_DTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share/predator-audio/dts"));
    if !d.join("dtstech64.dll").exists() {
        eprintln!("skipped: no DTS engine in {}", d.display());
        return None;
    }
    Some(Library::load(&d).expect("load"))
}

#[test]
fn control_table_has_acer_controls() {
    let Some(lib) = lib() else { return };
    let e = Engine::new(lib, Position::Mfx).expect("create");
    let names: Vec<&str> = e.controls().iter().map(|c| c.name.as_str()).collect();
    eprintln!("{} controls", names.len());
    for n in ["Eagle-TBHDX Enable", "Eagle-TBHDX Bass Level", "Eagle-GPEQ Blob 48k", "Eagle-DSEC File", "Eagle-Product Name"] {
        assert!(names.contains(&n), "{n} missing; have {names:?}");
    }
    let product = e.control("Eagle-Product Name").unwrap();
    assert!(product.choices.iter().any(|c| c == "Eagle-DTS:X Ultra"), "{product:?}");
    assert_eq!(e.max_block(), 1024);
}

#[test]
fn settings_read_back() {
    let Some(lib) = lib() else { return };
    let mut e = Engine::new(lib, Position::Mfx).expect("create");
    e.init(2, 48_000).expect("init");
    e.set("Eagle-TBHDX Bass Level", "34").unwrap();
    assert_eq!(e.get_int("Eagle-TBHDX Bass Level"), Some(34));
    e.set("Eagle-TBHDX Enable", "1").unwrap();
    assert_eq!(e.get_int("Eagle-TBHDX Enable"), Some(1));
    e.set("Eagle-TBHDX Bass Level", "20").unwrap();
    assert_eq!(e.get_int("Eagle-TBHDX Bass Level"), Some(20));
    e.set("Eagle-Product Name", "Eagle-DTS:X Ultra").unwrap();
}

#[test]
fn processes_stereo_at_48k() {
    let Some(lib) = lib() else { return };
    let mut e = Engine::new(lib, Position::Mfx).expect("create");
    e.init(2, 48_000).expect("init");
    let n = 4800;
    let tone: Vec<f32> = (0..n).map(|i| 0.25 * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin()).collect();
    let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
    e.process(&[&tone, &tone], &mut [&mut l, &mut r]).expect("process");
    assert!(l.iter().chain(&r).all(|x| x.is_finite()));
    let energy: f32 = l.iter().map(|x| x * x).sum();
    assert!(energy > 1.0, "no output: energy {energy}");
}
