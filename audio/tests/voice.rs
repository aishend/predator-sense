//! Purified Voice end to end on the real PipeWire session: `predator-audio voice run` (as systemd runs it)
//! stands in front of a microphone, and recording from that microphone gives the cleaned signal. The
//! microphone is a virtual one fed with a known signal, so nothing of the user's devices is touched. Needs
//! PipeWire and deepfilternet-ladspa; without them the test says so and passes.

use predator_audio::voice;
use serde_json::Value;
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const RATE: usize = 48_000;

/// Killed on drop, so a failing assertion never leaves a filter in the user's session.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn raw_dump() -> Vec<Value> {
    let out = Command::new("pw-dump").arg("--no-colors").output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn id_of(objects: &[Value], name: &str) -> Option<u64> {
    objects.iter().find(|o| o["info"]["props"]["node.name"] == name).and_then(|o| o["id"].as_u64())
}

fn linked(objects: &[Value], from: u64, to: u64) -> bool {
    objects.iter().any(|o| {
        o["type"].as_str().is_some_and(|t| t.ends_with(":Link"))
            && o["info"]["output-node-id"].as_u64() == Some(from)
            && o["info"]["input-node-id"].as_u64() == Some(to)
    })
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(x) = f() {
            return x;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn noise(n: usize, level: f32) -> Vec<f32> {
    let mut s = 0x9e37_79b9u32;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (s as f32 / u32::MAX as f32 - 0.5) * 2.0 * level
        })
        .collect()
}

/// Something voice-like: a 130 Hz glottal-ish tone with vowel formants, in syllables (4 a second).
fn vowels(n: usize) -> Vec<f32> {
    let tau = std::f32::consts::TAU;
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let f0 = 130.0 + 15.0 * (tau * 0.7 * t).sin();
            let syllable = (tau * 2.0 * t).sin().max(0.0);
            let formant = |h: f32| {
                let f = h * f0;
                [(700.0, 1.0), (1200.0, 0.6), (2600.0, 0.25)].iter().map(|(c, g)| g / (1.0 + ((f - c) / 120.0f32).powi(2))).sum::<f32>()
            };
            let x: f32 = (1..30).map(|h| formant(h as f32) * (tau * h as f32 * f0 * t).sin()).sum();
            0.12 * syllable * x
        })
        .collect()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-9).log10()
}

#[test]
fn purified_voice_cleans_the_microphone() {
    let ok = Command::new("pw-cli").args(["info", "0"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipped: no PipeWire session");
        return;
    }
    let Some(plugin) = voice::plugin_path() else {
        eprintln!("skipped: no {} (deepfilternet-ladspa)", voice::PLUGIN_FILE);
        return;
    };
    let id = std::process::id();
    let mic = format!("predator_voice_test_mic_{id}");
    let node = format!("predator_voice_test_{id}");
    let player = format!("predator_voice_test_player_{id}");
    let tmp = std::env::temp_dir().join(format!("predator-voice-e2e-{id}"));
    std::fs::create_dir_all(&tmp).unwrap();

    // The microphone: a virtual source, fed below by a player linked into it by hand.
    use std::io::Write;
    let mut cli = Proc(Command::new("pw-cli").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    writeln!(
        cli.0.stdin.as_mut().unwrap(),
        "create-node adapter {{ factory.name = support.null-audio-sink node.name = \"{mic}\" media.class = Audio/Source/Virtual \
         audio.position = [ MONO ] audio.rate = 48000 node.virtual = true priority.session = 0 }}"
    )
    .unwrap();
    wait_for("the test microphone", || id_of(&raw_dump(), &mic));

    let log = tmp.join("voice.log");
    let _svc = Proc(
        Command::new(env!("CARGO_BIN_EXE_predator-audio"))
            .args(["voice", "run"])
            .env("PREDATOR_VOICE_NODE", &node)
            .env("PREDATOR_VOICE_TARGET", &mic)
            .env("PREDATOR_VOICE_PLUGIN", &plugin)
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let show_log = || eprintln!("--- voice log ---\n{}", std::fs::read_to_string(&log).unwrap_or_default());
    wait_for("the Purified Voice source", || id_of(&raw_dump(), &node));

    // 2 s of noise alone, then 4 s of "voice" in the same noise.
    let (quiet, talk) = (2 * RATE, 4 * RATE);
    let n = noise(quiet + talk, 0.05);
    let v = vowels(talk);
    let input: Vec<f32> = (0..quiet + talk).map(|i| n[i] + if i >= quiet { v[i - quiet] } else { 0.0 }).collect();
    let play_path = tmp.join("play.raw");
    std::fs::write(&play_path, input.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();

    // Recording from the microphone, as an application does: WirePlumber must put the filter in between.
    let rec_path = tmp.join("rec.raw");
    let mut rec = Proc(
        Command::new("pw-cat")
            .args(["--record", "--raw", "--target", &mic, "--rate", "48000", "--channels", "1", "--format", "f32"])
            .args(["-P", &format!("{{ node.name = \"predator_voice_test_rec_{id}\" }}")])
            .arg(&rec_path)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let rec_node = format!("predator_voice_test_rec_{id}");
    wait_for("mic -> filter -> recorder", || {
        let o = raw_dump();
        let (m, f, r) = (id_of(&o, &mic)?, id_of(&o, &node)?, id_of(&o, &rec_node)?);
        let capture = id_of(&o, &format!("{node}.capture"))?;
        (linked(&o, m, capture) && linked(&o, f, r)).then_some(())
    });
    eprintln!("linked: {mic} -> {node}.capture, {node} -> recorder");

    let mut play = Proc(
        Command::new("pw-cat")
            .args(["-p", "--raw", "--target", "0", "--rate", "48000", "--channels", "1", "--format", "f32"])
            .args(["-P", &format!("{{ node.name = \"{player}\" node.autoconnect = false }}")])
            .arg(&play_path)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the player", || id_of(&raw_dump(), &player));
    let out = Command::new("pw-link").args([format!("{player}:output_MONO"), format!("{mic}:input_MONO")]).output().unwrap();
    if !out.status.success() {
        // Port names differ between versions: link the first output to the first input.
        let ok = Command::new("pw-link").args([&player, &mic]).status().unwrap().success();
        assert!(ok, "pw-link: {}", String::from_utf8_lossy(&out.stderr));
    }
    let _ = play.0.wait();
    std::thread::sleep(Duration::from_millis(500));
    let _ = rec.0.kill();
    let _ = rec.0.wait();

    let bytes = std::fs::read(&rec_path).unwrap();
    let got: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    // Where the played signal starts in the recording: the first block clearly above silence.
    let block = RATE / 100;
    let start = got.chunks(block).position(|b| rms(b) > 1e-4).map(|k| k * block);
    let Some(start) = start else {
        show_log();
        panic!("nothing came through the filter ({} samples recorded)", got.len());
    };
    assert!(got.len() >= start + quiet + talk, "recording too short: {} samples from {start}", got.len());
    // Skip the first half second: the network starts from nothing.
    let noise_in = rms(&input[RATE / 2..quiet]);
    let noise_out = rms(&got[start + RATE / 2..start + quiet]);
    let talk_in = rms(&input[quiet + RATE / 2..quiet + talk]);
    let talk_out = rms(&got[start + quiet + RATE / 2..start + quiet + talk]);
    let noise_drop = db(noise_in) - db(noise_out);
    let talk_drop = db(talk_in) - db(talk_out);
    eprintln!("noise alone: {:.1} dBFS in, {:.1} dBFS out ({noise_drop:.1} dB less)", db(noise_in), db(noise_out));
    eprintln!("voice in noise: {:.1} dBFS in, {:.1} dBFS out ({talk_drop:.1} dB less)", db(talk_in), db(talk_out));
    show_log();
    assert!(noise_drop > 15.0, "the noise was not suppressed: {noise_drop:.1} dB");
    assert!(talk_drop < noise_drop - 10.0, "the voice went with the noise: {talk_drop:.1} dB vs {noise_drop:.1} dB");
    let _ = std::fs::remove_dir_all(&tmp);
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("predator-audio");
    let _ = std::fs::remove_file(runtime.join(format!("{node}.conf")));
}
