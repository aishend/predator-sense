//! The chain for every one of Acer's 24 modes, and the chain's errors.

use predator_audio::{
    chain::{self, Chain},
    dts_dir,
    engine::{Library, Position},
    oem::{self, Config, Output, Sound},
};

#[test]
fn every_mode_builds_with_the_engines_acer_enables() {
    let dir = dts_dir();
    if !dir.join("dtstech64.dll").exists() {
        eprintln!("skipped: no DTS files");
        return;
    }
    let (lib, cfg) = (Library::load(&dir).unwrap(), Config::load(&dir).unwrap());
    let tone: Vec<f32> = (0..9000).map(|i| 0.2 * (i as f32 * 0.03).sin()).collect();
    let mut seen_passthrough = false;
    for sound in Sound::ALL {
        for output in Output::ALL {
            let mode = cfg.mode(sound, output).unwrap();
            let mut c = Chain::new(lib, &cfg, sound, output, 48_000).unwrap();
            let want = (mode.engine_active(Position::Sfx), mode.engine_active(Position::Mfx));
            assert_eq!(c.engines(), want, "{sound:?} on {output:?}");
            assert_eq!(c.latency(), 1024 * (want.0 as usize + want.1 as usize));
            assert_eq!((c.sound, c.output, c.rate), (sound, output, 48_000));
            let (mut l, mut r) = (vec![0f32; tone.len()], vec![0f32; tone.len()]);
            c.process(&tone, &tone, &mut l, &mut r).unwrap();
            assert!(l.iter().chain(&r).all(|x| x.is_finite() && x.abs() < 4.0), "{sound:?} on {output:?}");
            if want == (false, false) {
                // Both engines bypassed: the chain is a plain copy, no delay.
                assert_eq!((&l, &r), (&tone, &tone));
                seen_passthrough = true;
            } else {
                let energy: f32 = l[c.latency() + 1000..].iter().map(|x| x * x).sum();
                assert!(energy > 1.0, "{sound:?} on {output:?} is silent");
            }
        }
    }
    // Acer bypasses both engines for Off on headphones; the passthrough path must have run.
    assert!(seen_passthrough);
}

#[test]
fn errors_say_what_is_wrong() {
    let cfg = Config::parse("<dts/>").unwrap();
    assert!(cfg.modes.is_empty());
    let e = chain::Error::from(cfg.mode(Sound::Music, Output::Speakers).unwrap_err());
    assert_eq!(e.to_string(), "Acer's DTS configuration has no Music mode for Speakers");
    assert!(matches!(Config::parse("<dts><"), Err(oem::Error::Xml(_))));
    let bad = r#"<dts><operating_mode><control name="APO4-Operating Mode">APO4-Music</control>
        <control name="APO4-Speaker Type">APO4-Internal Stereo</control><control name="XFX:Eagle-x">1</control>
        </operating_mode></dts>"#;
    let e = Config::parse(bad).err().unwrap();
    assert!(e.to_string().contains("unknown engine XFX"), "{e}");
    let missing = oem::Config::load(std::path::Path::new("/nonexistent")).err().unwrap();
    assert!(matches!(missing, oem::Error::Io(_)));
    assert!(!missing.to_string().is_empty());
}

/// The heaviest chain (both engines) must run many times faster than real time: PipeWire gives the filter a
/// small part of each period.
#[test]
fn runs_far_faster_than_real_time() {
    let dir = dts_dir();
    if !dir.join("dtstech64.dll").exists() {
        return;
    }
    let (lib, cfg) = (Library::load(&dir).unwrap(), Config::load(&dir).unwrap());
    let mut c = Chain::new(lib, &cfg, Sound::Movie, Output::Speakers, 48_000).unwrap();
    assert_eq!(c.engines(), (true, true));
    let secs = 10;
    let x: Vec<f32> = (0..48_000 * secs).map(|i| 0.2 * (i as f32 * 0.01).sin()).collect();
    let (mut l, mut r) = (vec![0f32; 1024], vec![0f32; 1024]);
    let start = std::time::Instant::now();
    for b in x.chunks(1024) {
        c.process(b, b, &mut l[..b.len()], &mut r[..b.len()]).unwrap();
    }
    let t = start.elapsed().as_secs_f64();
    let factor = secs as f64 / t;
    eprintln!("{secs} s of audio in {:.1} ms: {factor:.0}× real time", t * 1000.0);
    assert!(factor > 20.0, "only {factor:.1}× real time");
}
