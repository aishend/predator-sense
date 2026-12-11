//! End to end on the running PipeWire and WirePlumber: the service's configuration in a real `pipewire`
//! process, audio played by a real client, recorded after the filter, compared with the offline chain.
//!
//! Everything happens on a private null sink of its own; WirePlumber is told (smart-filter target) to put the
//! filter only in front of that sink, so the user's default output and its streams are left alone. Skips when
//! there is no PipeWire session or no DTS files.

use predator_audio::{
    chain::Chain,
    dts_dir, headphones,
    engine::Library,
    host::{self, Options},
    oem::{Config, Output, Sound},
    route::Graph,
    service,
};
use serde_json::Value;
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const RATE: u32 = 48_000;

fn usable() -> bool {
    if !dts_dir().join("dtstech64.dll").exists() {
        eprintln!("skipped: no DTS files");
        return false;
    }
    let ok = Command::new("pw-cli").args(["info", "0"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipped: no PipeWire session");
    }
    ok
}

/// The plugin, freshly built by cargo with this test's profile (`cargo test` builds only the rlib).
fn plugin() -> PathBuf {
    let release = !cfg!(debug_assertions);
    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(["build", "--quiet", "--lib", "-p", "predator-audio", "--message-format=json"]);
    if release {
        cmd.arg("--release");
    }
    let out = cmd.stderr(Stdio::inherit()).output().unwrap();
    assert!(out.status.success(), "building the plugin failed");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact")
        .flat_map(|m| m["filenames"].as_array().cloned().unwrap_or_default())
        .filter_map(|f| f.as_str().map(PathBuf::from))
        .find(|f| f.file_name().is_some_and(|n| n == "libpredator_audio.so"))
        .expect("cargo reported no libpredator_audio.so")
}

fn dump() -> Graph {
    let out = Command::new("pw-dump").arg("--no-colors").output().unwrap();
    let mut g = Graph::default();
    g.update(&serde_json::from_slice(&out.stdout).unwrap());
    g
}

fn raw_dump() -> Vec<Value> {
    let out = Command::new("pw-dump").arg("--no-colors").output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(x) = f() {
            return x;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Removed on drop, pass or fail.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let d = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Killed on drop, so a failing assertion never leaves a filter in the user's session.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Test signal: 3 s of silence (the engine adapts to what it hears: both it and the offline chain settle in
/// it, however much silence the filter saw before), then 3 s of tones and noise. The noise makes the
/// alignment of recording and reference unambiguous.
fn signal() -> (Vec<f32>, Vec<f32>) {
    let tau = 2.0 * std::f32::consts::PI;
    let pre = 3 * RATE as usize;
    let n = pre + 3 * RATE as usize;
    let mut seed = 0x1234_5678u32;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed as f32 / u32::MAX as f32 - 0.5) * 0.1
    };
    let mut l = vec![0f32; n];
    let mut r = vec![0f32; n];
    for i in pre..n {
        let t = (i - pre) as f32 / RATE as f32;
        l[i] = 0.15 * (tau * 220.0 * t).sin() + 0.05 * (tau * 1500.0 * t).sin() + noise();
        r[i] = 0.15 * (tau * 330.0 * t).sin() + 0.05 * (tau * 2500.0 * t).sin() + noise();
    }
    (l, r)
}

fn interleave(l: &[f32], r: &[f32]) -> Vec<u8> {
    l.iter().zip(r).flat_map(|(a, b)| a.to_le_bytes().into_iter().chain(b.to_le_bytes())).collect()
}

fn deinterleave(bytes: &[u8]) -> (Vec<f32>, Vec<f32>) {
    let s: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    (s.iter().step_by(2).copied().collect(), s.iter().skip(1).step_by(2).copied().collect())
}

fn first_sound(x: &[f32]) -> usize {
    x.iter().position(|v| v.abs() > 1e-3).expect("no sound")
}

/// Normalized correlation of `a` and `b` over their common length.
fn correlation(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for i in 0..n {
        let (x, y) = (a[i] as f64, b[i] as f64);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    ab / (aa * bb).sqrt().max(1e-30)
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Volumes of the node called `name` (channel volumes and mute), from its Props.
fn volume(name: &str) -> Option<(Vec<f64>, bool)> {
    raw_dump().into_iter().find_map(|o| {
        if o["info"]["props"]["node.name"] != name {
            return None;
        }
        let p = o["info"]["params"]["Props"].as_array()?.first()?.clone();
        let v = p["channelVolumes"].as_array()?.iter().filter_map(Value::as_f64).collect();
        Some((v, p["mute"].as_bool().unwrap_or(false)))
    })
}

/// Value of the filter control `dts:<name>`, from the filter node's Props.
fn control(node: &str, name: &str) -> Option<f64> {
    raw_dump().into_iter().find_map(|o| {
        if o["info"]["props"]["node.name"] != node {
            return None;
        }
        o["info"]["params"]["Props"].as_array()?.iter().find_map(|p| {
            let params = p["params"].as_array()?;
            params.chunks(2).find(|kv| kv[0] == format!("dts:{name}")).and_then(|kv| kv[1].as_f64())
        })
    })
}

/// A null sink on the PipeWire server, owned by an interactive `pw-cli`: it goes away with it.
fn null_sink(name: &str) -> Proc {
    null_sink_with(name, "")
}

/// Same, with extra node properties.
fn null_sink_with(name: &str, props: &str) -> Proc {
    use std::io::Write;
    let mut cli = Command::new("pw-cli").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    writeln!(
        cli.stdin.as_mut().unwrap(),
        "create-node adapter {{ factory.name = support.null-audio-sink node.name = \"{name}\" media.class = Audio/Sink \
         audio.position = [ FL FR ] audio.rate = 48000 node.virtual = true priority.session = 0 priority.driver = 1 \
         monitor.channel-volumes = true {props} }}"
    )
    .unwrap();
    Proc(cli)
}

#[test]
fn dts_runs_in_pipewire_as_a_smart_filter() {
    if !usable() {
        return;
    }
    let id = std::process::id();
    let sink = format!("predator_audio_test_sink_{id}");
    let node = format!("predator_audio_test_dts_{id}");
    let mut o = Options::new(plugin());
    o.node = node.clone();
    o.smart_target = Some(sink.clone());
    // Also pin the filter's own output to the test sink: other audio daemons that grab untargeted streams
    // (AcerUltraX does) must not take it.
    o.target = Some(sink.clone());
    o.sound = Sound::Music;
    o.output = Output::Speakers;
    let tmp = TempDir::new(&format!("predator-audio-e2e-{id}"));
    let dir = tmp.0.clone();
    let conf = dir.join("pipewire.conf");
    std::fs::write(&conf, host::config(&o)).unwrap();
    let _sink = null_sink(&sink);
    let _pw = Proc(Command::new("pipewire").arg("-c").arg(&conf).stdout(Stdio::null()).spawn().unwrap());
    let filter_id = wait_for("the filter node", || dump().node_id(&node));
    wait_for("the test sink", || dump().node_id(&sink));
    let sink_volume = wait_for("the test sink's volume", || volume(&sink));

    // Record the test sink's monitor, linked by hand: a capture stream aimed at the sink would itself be put
    // behind the smart filter's input and record the dry signal.
    let rec_path = dir.join("rec.raw");
    let rec_name = format!("predator_audio_test_rec_{id}");
    let mut rec = Proc(
        Command::new("pw-record")
            .args(["-P", &format!("{{ node.autoconnect = false node.name = {rec_name} }}")])
            .args(["--raw", "--rate", "48000", "--channels", "2", "--format", "f32"])
            .arg(&rec_path)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the recorder", || dump().node_id(&rec_name));
    for (from, to) in [("monitor_FL", "input_FL"), ("monitor_FR", "input_FR")] {
        let ok = Command::new("pw-link").arg(format!("{sink}:{from}")).arg(format!("{rec_name}:{to}")).status().unwrap();
        assert!(ok.success(), "pw-link {sink}:{from}");
    }
    std::thread::sleep(Duration::from_millis(300));
    let (l, r) = signal();
    let play_path = dir.join("play.raw");
    std::fs::write(&play_path, interleave(&l, &r)).unwrap();
    let mut play = Command::new("pw-cat")
        .args(["-p", "--raw", "--target", &sink, "--rate", "48000", "--channels", "2", "--format", "f32"])
        .arg(&play_path)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // While playing, WirePlumber links the stream into the filter and the filter into the sink.
    wait_for("the stream linked through the filter", || {
        let objects = raw_dump();
        let id_of = |name: &str| objects.iter().find(|o| o["info"]["props"]["node.name"] == name).and_then(|o| o["id"].as_u64());
        let (out_id, sink_id) = (id_of(&format!("{node}.output"))?, id_of(&sink)?);
        let link = |from: Option<u64>, to: u64| {
            objects.iter().any(|o| {
                o["type"].as_str().is_some_and(|t| t.ends_with(":Link"))
                    && o["info"]["input-node-id"].as_u64() == Some(to)
                    && from.is_none_or(|f| o["info"]["output-node-id"].as_u64() == Some(f))
            })
        };
        (link(None, filter_id) && link(Some(out_id), sink_id)).then_some(())
    });
    assert!(play.wait().unwrap().success());
    std::thread::sleep(Duration::from_millis(600));
    let _ = rec.0.kill();
    let _ = rec.0.wait();

    // The recording is the offline chain's output, give or take where recording started.
    let (gl, gr) = deinterleave(&std::fs::read(&rec_path).unwrap());
    let d = dts_dir();
    let mut chain = Chain::new(Library::load(&d).unwrap(), &Config::load(&d).unwrap(), Sound::Music, Output::Speakers, RATE).unwrap();
    let (mut wl, mut wr) = (vec![0f32; l.len()], vec![0f32; l.len()]);
    chain.process(&l, &r, &mut wl, &mut wr).unwrap();
    let (g0, w0) = (first_sound(&gl), first_sound(&wl));
    // Compare the last 2 s of the tones, where both have settled; refine the alignment by a few samples.
    let len = 2 * RATE as usize;
    let w_at = w0 + RATE as usize / 2;
    let best = (-256i64..=256)
        .map(|k| {
            let g_at = (g0 as i64 + RATE as i64 / 2 + k) as usize;
            (k, correlation(&gl[g_at..g_at + len], &wl[w_at..w_at + len]))
        })
        .fold((0, f64::MIN), |a, b| if b.1 > a.1 { b } else { a });
    let g_at = (g0 as i64 + RATE as i64 / 2 + best.0) as usize;
    let cl = best.1;
    let cr = correlation(&gr[g_at..g_at + len], &wr[w_at..w_at + len]);
    let gain = rms(&gl[g_at..g_at + len]) / rms(&wl[w_at..w_at + len]);
    let dry = correlation(&gl[g_at..g_at + len], &l[w_at..w_at + len]);
    eprintln!("volumes: sink {sink_volume:?}, filter {:?}, filter output {:?}", volume(&node), volume(&format!("{node}.output")));
    assert_eq!(volume(&node), Some((vec![1.0, 1.0], false)), "a saved volume was applied in front of DTS");
    eprintln!("correlation with offline DTS: L {cl:.5} R {cr:.5}, level ratio {gain:.4}; with the dry signal {dry:.4}");
    assert!(cl > 0.999 && cr > 0.999, "PipeWire output is not the DTS chain's: {cl} {cr}");
    assert!((gain - 1.0).abs() < 0.02, "level differs from the offline chain: {gain}");
    assert!(dry.abs() < 0.9, "the output is the unprocessed input: {dry}");

    // Changing the mode on the running filter (what `predator-audio mode` does).
    service::set_control(filter_id, "Mode", 2).unwrap();
    wait_for("Mode = Movie on the filter", || (control(&node, "Mode") == Some(2.0)).then_some(()));
    service::set_control(filter_id, "Output", 1).unwrap();
    wait_for("Output = Headphones on the filter", || (control(&node, "Output") == Some(1.0)).then_some(()));

    // Playing a stream never touched the sink's volume (the bug this replaces).
    assert_eq!(volume(&sink), Some(sink_volume), "the output's volume changed while streams played");
}

/// The whole service as systemd runs it: `predator-audio run` starts the filter with the saved mode, sets
/// the output type from the sink it stands in front of, `predator-audio mode` changes the mode live, and
/// stopping the service removes the filter.
#[test]
fn service_runs_follows_the_output_and_switches_modes() {
    if !usable() {
        return;
    }
    let id = std::process::id();
    let sink = format!("predator_audio_svc_sink_{id}");
    let node = format!("predator_audio_svc_dts_{id}");
    let tmp = TempDir::new(&format!("predator-audio-svc-{id}"));
    let config = tmp.0.join("config");
    std::fs::create_dir_all(config.join("predator-audio")).unwrap();
    std::fs::write(config.join("predator-audio/mode"), "movie\n").unwrap();
    let plugin = plugin();
    let cmd = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_predator-audio"));
        c.args(args)
            .env("PREDATOR_AUDIO_NODE", &node)
            .env("PREDATOR_AUDIO_TARGET", &sink)
            .env("PREDATOR_AUDIO_PLUGIN", &plugin)
            .env("XDG_CONFIG_HOME", &config);
        c
    };
    // A sink that looks like Bluetooth earbuds: the service must pick Acer's headphone tuning for it.
    let _sink = null_sink_with(&sink, "device.api = bluez5 device.form-factor = headset");
    wait_for("the test sink", || dump().node_id(&sink));
    // DTS's headphone profiles, when this machine has imported them: "Generic Earbuds" chosen beforehand.
    let catalog = headphones::catalog(&headphones::dir()).ok();
    let pick = |words: &str| catalog.as_ref().map(|c| headphones::search(c, words)[0].clone());
    let earbuds = pick("Generic Earbuds");
    if let Some(p) = &earbuds {
        std::fs::write(config.join("predator-audio/headphones"), &p.id).unwrap();
    }
    let log = tmp.0.join("service.log");
    let mut svc = Proc(cmd(&["run"]).stderr(std::fs::File::create(&log).unwrap()).spawn().unwrap());
    let show_log = || eprintln!("--- service log ---\n{}", std::fs::read_to_string(&log).unwrap_or_default());
    let filter = wait_for("the service's filter", || dump().node_id(&node));
    wait_for("Mode = Movie, the saved mode", || (control(&node, "Mode") == Some(2.0)).then_some(()));
    wait_for("Output = Headphones, set by the service", || (control(&node, "Output") == Some(1.0)).then_some(()));
    if let (Some(earbuds), Some(catalog)) = (&earbuds, &catalog) {
        // Something playing, so PipeWire runs the filter and the plugin builds its chains (30 s, quiet).
        let tone: Vec<f32> = (0..48_000 * 30).map(|i| 0.01 * (i as f32 * 0.05).sin()).collect();
        let tone_path = tmp.0.join("tone.raw");
        std::fs::write(&tone_path, interleave(&tone, &tone)).unwrap();
        let _play = Proc(
            Command::new("pw-cat")
                .args(["-p", "--raw", "--target", &sink, "--rate", "48000", "--channels", "2", "--format", "f32"])
                .arg(&tone_path)
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        // The Bluetooth variant of the chosen profile, because the sink is a bluez5 one.
        let bt = earbuds.profile(headphones::Route::Bluetooth).unwrap() as f64;
        assert_ne!(Some(bt as u32), earbuds.profile(headphones::Route::Wired), "the generic earbuds differ per connection");
        wait_for("Headphone = the earbuds' Bluetooth profile", || (control(&node, "Headphone") == Some(bt)).then_some(()));
        // Changed live: a wired-only product falls back to its wired profile, then back to Acer's tuning.
        let wired_only = catalog.iter().find(|p| p.profiles.len() == 1 && p.profiles.contains_key(&headphones::Route::Wired)).unwrap();
        let built = |n: f64| std::fs::read_to_string(&log).unwrap().contains(&format!("on Headphones (headphone profile {n}) ready"));
        let settle = |n: f64| {
            for _ in 0..100 {
                if built(n) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            show_log();
            panic!("the plugin built no chain with headphone profile {n}");
        };
        settle(bt);
        let o = cmd(&["headphones", "set", &wired_only.id]).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let n = wired_only.profile(headphones::Route::Wired).unwrap() as f64;
        wait_for("Headphone = the wired-only product's profile", || (control(&node, "Headphone") == Some(n)).then_some(()));
        settle(n);
        let o = cmd(&["headphones", "off"]).output().unwrap();
        assert!(o.status.success() && !config.join("predator-audio/headphones").exists());
        wait_for("Headphone = 0, Acer's tuning", || (control(&node, "Headphone") == Some(0.0)).then_some(()));
        // The plugin rebuilt the chain for each (its log line says which profile it plays).
        settle(0.0);
    } else {
        eprintln!("headphone part skipped: no imported DTS headphone profiles (predator-audio headphones import)");
    }

    let o = cmd(&["mode", "game1"]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "game1", "applied live, no 'when the service starts'");
    wait_for("Mode = Game1 on the running filter", || (control(&node, "Mode") == Some(4.0)).then_some(()));
    let status = cmd(&["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains(&format!("running (node {filter})")));

    show_log();
    // Stopping the service as systemd does (SIGTERM): it exits cleanly and takes its PipeWire process along.
    unsafe { libc::kill(svc.0.id() as i32, libc::SIGTERM) };
    let status = svc.0.wait().unwrap();
    assert!(status.success(), "the service did not stop cleanly: {status}");
    assert!(std::fs::read_to_string(&log).unwrap().contains("stopping (signal 15)"));
    wait_for("the filter to go away", || dump().node_id(&node).is_none().then_some(()));
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("predator-audio");
    let _ = std::fs::remove_file(runtime.join(format!("{node}.conf")));
}

/// The live session's own graph, as `pw-dump` prints it (not hand-written fixtures): the default output is
/// found and classified.
#[test]
fn live_graph_has_a_classified_default_output() {
    if Command::new("pw-cli").args(["info", "0"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
        return;
    }
    let g = dump();
    let Some(sink) = g.default_sink() else {
        eprintln!("skipped: the session has no default sink");
        return;
    };
    let output = g.output();
    eprintln!("default sink {sink}: {output:?}");
    // A virtual default (another filter, a null sink) is fine to leave unclassified; a device must not be.
    if sink.starts_with("alsa_output.") || sink.starts_with("bluez_output.") {
        assert!(output.is_some(), "{sink} not classified");
    }
}
