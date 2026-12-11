//! Without Acer's files the plugin must pass audio through untouched (own process: the engine is per process).

use predator_audio::ladspa::{self, Plugin};
use std::time::Duration;

#[test]
fn passes_audio_through_without_dts_files() {
    let empty = std::env::temp_dir().join(format!("predator-audio-empty-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    // SAFETY: set before any thread of this test process reads the environment.
    unsafe { std::env::set_var("PREDATOR_AUDIO_DTS", &empty) };
    let mut p = Plugin::new(48_000);
    let (mut mode, mut output, mut latency) = (1.0f32, 0.0f32, -1.0f32);
    let x: Vec<f32> = (0..48_000).map(|i| ((i * 7919) % 1000) as f32 / 1000.0 - 0.5).collect();
    let (mut l, mut r) = (x.clone(), x.clone());
    let (mut ol, mut or) = (vec![0f32; x.len()], vec![0f32; x.len()]);
    for k in 0..x.len() / 480 {
        let s = k * 480..(k + 1) * 480;
        unsafe {
            ladspa::connect(&mut p, ladspa::MODE, &mut mode);
            ladspa::connect(&mut p, ladspa::OUTPUT, &mut output);
            ladspa::connect(&mut p, ladspa::LATENCY, &mut latency);
            ladspa::connect(&mut p, ladspa::IN_L, l[s.clone()].as_mut_ptr());
            ladspa::connect(&mut p, ladspa::IN_R, r[s.clone()].as_mut_ptr());
            ladspa::connect(&mut p, ladspa::OUT_L, ol[s.clone()].as_mut_ptr());
            ladspa::connect(&mut p, ladspa::OUT_R, or[s.clone()].as_mut_ptr());
            p.run(480);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(ol, x);
    assert_eq!(or, x);
    assert_eq!(latency, 0.0);
    drop(p);
    let _ = std::fs::remove_dir(&empty);
}
