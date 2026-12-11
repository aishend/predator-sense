//! The LADSPA plugin driven as PipeWire's filter-chain drives it, with the real engine. Needs Acer's files in
//! `~/.local/share/predator-audio/dts`; without them the tests say so and pass.

use predator_audio::{
    chain::Chain,
    dts_dir,
    engine::Library,
    headphones::{self, Route},
    ladspa::{self, Plugin},
    oem::{Config, Output, Sound},
};
use std::time::{Duration, Instant};

fn have_files() -> bool {
    let ok = dts_dir().join("dtstech64.dll").exists();
    if !ok {
        eprintln!("skipped: no DTS files in {}", dts_dir().display());
    }
    ok
}

/// Test signal: two tones and a little noise, different on each side.
fn signal(n: usize, rate: u32, seed: u32) -> (Vec<f32>, Vec<f32>) {
    let mut s = seed.wrapping_mul(2_654_435_761).max(1);
    let mut noise = move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        (s as f32 / u32::MAX as f32 - 0.5) * 0.02
    };
    let tau = 2.0 * std::f32::consts::PI;
    let l = (0..n).map(|i| {
        let t = i as f32 / rate as f32;
        0.2 * (tau * 80.0 * t).sin() + 0.15 * (tau * 1200.0 * t).sin() + noise()
    });
    let l: Vec<f32> = l.collect();
    let r = (0..n)
        .map(|i| {
            let t = i as f32 / rate as f32;
            0.2 * (tau * 110.0 * t).sin() + 0.1 * (tau * 3300.0 * t).sin() + noise()
        })
        .collect();
    (l, r)
}

/// A plugin with its own port buffers.
struct Host {
    p: Plugin,
    mode: Box<f32>,
    output: Box<f32>,
    latency: Box<f32>,
    headphone: Box<f32>,
}

impl Host {
    fn new(rate: u32, sound: Sound, output: Output) -> Host {
        let mut h = Host {
            p: Plugin::new(rate),
            mode: Box::new(Sound::ALL.iter().position(|s| *s == sound).unwrap() as f32),
            output: Box::new(Output::ALL.iter().position(|o| *o == output).unwrap() as f32),
            latency: Box::new(-1.0),
            headphone: Box::new(0.0),
        };
        unsafe {
            ladspa::connect(&mut h.p, ladspa::MODE, &mut *h.mode);
            ladspa::connect(&mut h.p, ladspa::OUTPUT, &mut *h.output);
            ladspa::connect(&mut h.p, ladspa::LATENCY, &mut *h.latency);
            ladspa::connect(&mut h.p, ladspa::HEADPHONE, &mut *h.headphone);
        }
        h
    }

    fn set(&mut self, sound: Sound, output: Output) {
        *self.mode = Sound::ALL.iter().position(|s| *s == sound).unwrap() as f32;
        *self.output = Output::ALL.iter().position(|o| *o == output).unwrap() as f32;
    }

    /// Run one block with separate input and output buffers.
    fn block(&mut self, l: &mut [f32], r: &mut [f32], ol: &mut [f32], or: &mut [f32]) {
        unsafe {
            ladspa::connect(&mut self.p, ladspa::IN_L, l.as_mut_ptr());
            ladspa::connect(&mut self.p, ladspa::IN_R, r.as_mut_ptr());
            ladspa::connect(&mut self.p, ladspa::OUT_L, ol.as_mut_ptr());
            ladspa::connect(&mut self.p, ladspa::OUT_R, or.as_mut_ptr());
            self.p.run(l.len());
        }
    }

    /// Run silence until the plugin reports a chain with `latency` frames of delay (the worker built it).
    fn wait_latency(&mut self, latency: usize) {
        let start = Instant::now();
        let (mut z, mut zo) = (vec![0f32; 256], vec![0f32; 256]);
        let (mut z2, mut zo2) = (z.clone(), zo.clone());
        while *self.latency as usize != latency {
            assert!(start.elapsed() < Duration::from_secs(10), "chain never became ready (latency {})", self.latency);
            self.block(&mut z, &mut z2, &mut zo, &mut zo2);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn offline(sound: Sound, output: Output, rate: u32, l: &[f32], r: &[f32]) -> (Vec<f32>, Vec<f32>, usize) {
    offline_with(sound, output, rate, None, l, r)
}

fn offline_with(sound: Sound, output: Output, rate: u32, hp: Option<&str>, l: &[f32], r: &[f32]) -> (Vec<f32>, Vec<f32>, usize) {
    let dir = dts_dir();
    let (lib, cfg) = (Library::load(&dir).unwrap(), Config::load(&dir).unwrap());
    let mut c = Chain::with_headphone(lib, &cfg, sound, output, rate, hp).unwrap();
    let (mut ol, mut or) = (vec![0f32; l.len()], vec![0f32; l.len()]);
    c.process(l, r, &mut ol, &mut or).unwrap();
    (ol, or, c.latency())
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
}

/// Once its chain is ready the plugin gives what the chain gives offline, whatever the block sizes. The engine
/// adapts to what it hears (Acer's limiter raises its gain in silence), so both first get 6 s of silence, after
/// which the adaptive state has settled: the extra silence the plugin saw while waiting no longer matters.
#[test]
fn matches_offline_chain_with_any_block_size() {
    if !have_files() {
        return;
    }
    for rate in [48_000, 44_100] {
        let (sound, output) = (Sound::Music, Output::Speakers);
        let settle = rate as usize * 6;
        let (sl, sr) = signal(rate as usize, rate, 7);
        let l: Vec<f32> = std::iter::repeat_n(0.0, settle).chain(sl).collect();
        let r: Vec<f32> = std::iter::repeat_n(0.0, settle).chain(sr).collect();
        let (want_l, want_r, latency) = offline(sound, output, rate, &l, &r);
        let mut h = Host::new(rate, sound, output);
        h.wait_latency(latency);
        let (mut got_l, mut got_r) = (vec![0f32; l.len()], vec![0f32; l.len()]);
        let sizes = [1usize, 7, 64, 128, 255, 256, 1000, 1024, 1025, 2048, 4096, 333];
        let (mut off, mut k) = (0, 0);
        while off < l.len() {
            let n = sizes[k % sizes.len()].min(l.len() - off);
            let (mut il, mut ir) = (l[off..off + n].to_vec(), r[off..off + n].to_vec());
            h.block(&mut il, &mut ir, &mut got_l[off..off + n], &mut got_r[off..off + n]);
            off += n;
            k += 1;
        }
        let d = max_diff(&got_l[settle..], &want_l[settle..]).max(max_diff(&got_r[settle..], &want_r[settle..]));
        eprintln!("{rate} Hz: max difference to offline {d:e}");
        assert!(d < 1e-4, "{rate} Hz: plugin differs from the offline chain by {d}");
    }
}

/// A DTS headphone profile (imported with `predator-audio headphones import`) changes the sound on
/// headphones, the plugin applies exactly what the chain does offline, and switching it back gives Acer's
/// tuning again. Off headphones the profile is ignored.
#[test]
fn headphone_profile_changes_the_sound() {
    if !have_files() {
        return;
    }
    let Ok(catalog) = headphones::catalog(&headphones::dir()) else {
        eprintln!("skipped: no imported headphone profiles");
        return;
    };
    let earbuds = headphones::search(&catalog, "Generic Earbuds")[0];
    let n = earbuds.profile(Route::Bluetooth).unwrap();
    for rate in [48_000, 44_100] {
        let settle = rate as usize * 6;
        let (sl, sr) = signal(rate as usize, rate, 11);
        let l: Vec<f32> = std::iter::repeat_n(0.0, settle).chain(sl).collect();
        let r: Vec<f32> = std::iter::repeat_n(0.0, settle).chain(sr).collect();
        let blob = headphones::blob_name(n, rate);
        let (acer_l, _, latency) = offline(Sound::Music, Output::Headphones, rate, &l, &r);
        let (want_l, want_r, _) = offline_with(Sound::Music, Output::Headphones, rate, Some(&blob), &l, &r);
        let rel = |a: &[f32], b: &[f32]| {
            let e: f32 = a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum();
            (e / b.iter().map(|x| x * x).sum::<f32>()).sqrt()
        };
        let change = rel(&want_l[settle..], &acer_l[settle..]);
        eprintln!("{rate} Hz: profile {n} ({}) differs from Acer's tuning by {:.1}%", earbuds.label(), change * 100.0);
        assert!(change > 0.05, "{rate} Hz: the profile made no audible difference ({change})");
        let (speakers, _, _) = offline_with(Sound::Music, Output::Speakers, rate, Some(&blob), &l, &r);
        let (speakers_acer, _, _) = offline(Sound::Music, Output::Speakers, rate, &l, &r);
        assert_eq!(max_diff(&speakers, &speakers_acer), 0.0, "ignored on the speakers");

        let mut h = Host::new(rate, Sound::Music, Output::Headphones);
        *h.headphone = n as f32;
        h.wait_latency(latency);
        let start = Instant::now();
        while h.p.active_profile() != Some(n) {
            assert!(start.elapsed() < Duration::from_secs(10), "profile {n} never became active");
            let (mut z, mut z2, mut o, mut o2) = (vec![0f32; 256], vec![0f32; 256], vec![0f32; 256], vec![0f32; 256]);
            h.block(&mut z, &mut z2, &mut o, &mut o2);
            std::thread::sleep(Duration::from_millis(2));
        }
        let (mut got_l, mut got_r) = (vec![0f32; l.len()], vec![0f32; l.len()]);
        for ((cl, cr), (ol, or)) in l.chunks(512).zip(r.chunks(512)).zip(got_l.chunks_mut(512).zip(got_r.chunks_mut(512))) {
            h.block(&mut cl.to_vec(), &mut cr.to_vec(), ol, or);
        }
        // On headphones the engine keeps adapting a little to what it heard before (also with Acer's tuning:
        // about -55 dB), so compare relative to the signal: far below what the profile changes.
        let err = rel(&got_l[settle..], &want_l[settle..]).max(rel(&got_r[settle..], &want_r[settle..]));
        eprintln!("{rate} Hz: plugin with profile {n} vs offline: relative difference {:.3}%", err * 100.0);
        assert!(err < 0.01 && err < change / 20.0, "{rate} Hz: plugin differs from the offline chain with the profile by {err}");
    }
}

/// Hosts may process in place: output buffer = input buffer.
#[test]
fn works_in_place() {
    if !have_files() {
        return;
    }
    let rate = 48_000;
    let (_, _, latency) = offline(Sound::Movie, Output::Speakers, rate, &[0.0; 16], &[0.0; 16]);
    let mut h = Host::new(rate, Sound::Movie, Output::Speakers);
    h.wait_latency(latency);
    let (l, r) = signal(24_000, rate, 3);
    let (mut a, mut b) = (l.clone(), r.clone());
    for (cl, cr) in a.chunks_mut(512).zip(b.chunks_mut(512)) {
        let (pl, pr) = (cl.as_mut_ptr(), cr.as_mut_ptr());
        unsafe {
            ladspa::connect(&mut h.p, ladspa::IN_L, pl);
            ladspa::connect(&mut h.p, ladspa::IN_R, pr);
            ladspa::connect(&mut h.p, ladspa::OUT_L, pl);
            ladspa::connect(&mut h.p, ladspa::OUT_R, pr);
            h.p.run(cl.len());
        }
    }
    assert!(a.iter().chain(&b).all(|x| x.is_finite()));
    let energy: f32 = a[latency..].iter().map(|x| x * x).sum();
    assert!(energy > 1.0, "no sound came out: {energy}");
    assert!(max_diff(&a, &l) > 1e-3, "in-place processing left the input unchanged");
}

/// Changing mode and output while playing: no gap, no click, and the new chain takes over.
#[test]
fn mode_changes_cross_fade_without_clicks() {
    if !have_files() {
        return;
    }
    let rate = 48_000;
    let mut h = Host::new(rate, Sound::Music, Output::Speakers);
    let (_, _, lat_music) = offline(Sound::Music, Output::Speakers, rate, &[0.0; 16], &[0.0; 16]);
    h.wait_latency(lat_music);
    // A steady low tone: any click shows as a jump far above the tone's own slope.
    let tau = 2.0 * std::f32::consts::PI;
    let mut phase = 0usize;
    let mut tone = |n: usize| {
        let v: Vec<f32> = (phase..phase + n).map(|i| 0.3 * (tau * 100.0 * i as f32 / rate as f32).sin()).collect();
        phase += n;
        v
    };
    let (mut out, mut outr) = (Vec::new(), Vec::new());
    let mut play = |h: &mut Host, n: usize| {
        let t = tone(n);
        let (mut l, mut r, mut ol, mut or) = (t.clone(), t, vec![0f32; n], vec![0f32; n]);
        h.block(&mut l, &mut r, &mut ol, &mut or);
        out.extend(ol);
        outr.extend(or);
    };
    let switches = [
        (Sound::Movie, Output::Speakers),
        (Sound::Music, Output::Headphones),
        (Sound::Off, Output::Headphones),
        (Sound::Game1, Output::External),
        (Sound::Voice, Output::External),
        (Sound::Music, Output::Speakers),
    ];
    let block = 512;
    for (s, o) in switches {
        h.set(s, o);
        let start = Instant::now();
        // Play in real-time-sized blocks until the new mode is playing, then a bit more.
        while h.p.active() != Some((s, o)) {
            assert!(start.elapsed() < Duration::from_secs(10), "{s:?} on {o:?} never took over");
            play(&mut h, block);
            std::thread::sleep(Duration::from_micros(500));
        }
        for _ in 0..20 {
            play(&mut h, block);
        }
    }
    // Two quick changes: only the last one matters, and the plugin gets there.
    h.set(Sound::Game2, Output::Speakers);
    play(&mut h, block);
    h.set(Sound::Game3, Output::Speakers);
    let start = Instant::now();
    while h.p.active() != Some((Sound::Game3, Output::Speakers)) {
        assert!(start.elapsed() < Duration::from_secs(10), "Game3 never took over");
        play(&mut h, block);
        std::thread::sleep(Duration::from_micros(500));
    }
    assert!(out.iter().chain(&outr).all(|x| x.is_finite()));
    let jump = out.windows(2).chain(outr.windows(2)).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
    // Largest step of the tone itself, scaled by the strongest gain any mode applies (generous).
    let slope = 0.3 * tau * 100.0 / rate as f32;
    eprintln!("{} blocks, largest step {jump:.4} (tone step {slope:.4})", out.len() / block);
    assert!(jump < slope * 12.0, "click: step {jump}");
    // No silent gap anywhere once the tone came through the first chain (its delay, plus up to ~20 ms of
    // filter group delay): every 10 ms has sound.
    let quiet = out[lat_music + 960..].chunks(480).filter(|c| c.iter().all(|x| x.abs() < 1e-4)).count();
    assert_eq!(quiet, 0, "{quiet} silent 10 ms stretches");
}
