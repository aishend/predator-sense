//! The `predator-audio` command, run as a user would, with its config and data folders in a temporary place.

use std::{
    path::PathBuf,
    process::{Command, Output},
};

struct Env(PathBuf);

impl Env {
    fn new(name: &str) -> Env {
        let d = std::env::temp_dir().join(format!("predator-audio-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Env(d)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_predator-audio"))
            .args(args)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("PREDATOR_AUDIO_DTS", self.0.join("dts"))
            .env("PREDATOR_AUDIO_PLUGIN", "/test/libpredator_audio.so")
            // Never the user's running service.
            .env("PREDATOR_AUDIO_NODE", format!("predator_audio_cli_test_{}", std::process::id()))
            .output()
            .unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn help_and_bad_usage() {
    let e = Env::new("help");
    let o = e.run(&["--help"]);
    assert!(o.status.success() && out(&o).contains("setup [ZIP]"));
    for bad in [&[][..], &["frobnicate"], &["mode", "a", "b"], &["setup", "a", "b"]] {
        let o = e.run(bad);
        assert_eq!(o.status.code(), Some(1), "{bad:?}");
        assert!(err(&o).contains("usage:"), "{bad:?}");
    }
}

#[test]
fn mode_is_saved_and_shown() {
    let e = Env::new("mode");
    assert_eq!(out(&e.run(&["mode"])).trim(), "music", "Music by default");
    for (arg, saved) in [("Movie", "movie"), ("game2", "game2"), ("OFF", "off"), ("custom", "custom")] {
        let o = e.run(&["mode", arg]);
        assert!(o.status.success(), "{arg}: {}", err(&o));
        assert_eq!(std::fs::read_to_string(e.0.join("config/predator-audio/mode")).unwrap().trim(), saved);
        assert_eq!(out(&e.run(&["mode"])).trim(), saved);
    }
    let o = e.run(&["mode", "loud"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("unknown mode") && err(&o).contains("Game3"), "{}", err(&o));
    assert_eq!(out(&e.run(&["mode"])).trim(), "custom", "a bad mode changes nothing");
    // A damaged file means the default.
    std::fs::write(e.0.join("config/predator-audio/mode"), "???").unwrap();
    assert_eq!(out(&e.run(&["mode"])).trim(), "music");
}

#[test]
fn config_follows_the_saved_mode() {
    let e = Env::new("config");
    assert!(e.run(&["mode", "voice"]).status.success());
    let o = e.run(&["config"]);
    assert!(o.status.success());
    let c = out(&o);
    assert!(c.contains("\"Mode\" = 3"), "{c}");
    assert!(c.contains("plugin = \"/test/libpredator_audio.so\""));
    assert!(c.contains("filter.smart = true"));
}

#[test]
fn status_without_files() {
    let e = Env::new("status");
    let o = e.run(&["status"]);
    assert!(o.status.success());
    let s = out(&o);
    assert!(s.contains("missing (predator-audio setup)") && s.contains("mode:       music"), "{s}");
    let j: serde_json::Value = serde_json::from_slice(&e.run(&["status", "--json"]).stdout).unwrap();
    assert_eq!(j["installed"], false);
    assert_eq!(j["mode"], "music");
    assert_eq!(j["modes"].as_array().unwrap().len(), 8);
    assert!(j["node"].is_null(), "no filter of this test runs");
}

#[test]
fn setup_refuses_a_wrong_zip() {
    let e = Env::new("setup");
    let zip = e.0.join("x.zip");
    std::fs::write(&zip, "nope").unwrap();
    let o = e.run(&["setup", zip.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("is not Acer's package"), "{}", err(&o));
    assert!(!e.0.join("dts").exists());
}

/// `setup` without a zip downloads into the cache with curl. A stand-in `curl` first in PATH plays Acer's
/// server: it serves the real package, fails, or serves junk. Nothing goes on the network.
#[test]
fn setup_downloads_verifies_and_caches() {
    use std::os::unix::fs::PermissionsExt;
    let real = predator_audio::setup::cache_dir().join(predator_audio::setup::PACKAGE);
    let e = Env::new("download");
    let bin = e.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = |body: &str| {
        let script = format!("#!/bin/sh\nwhile [ \"$1\" != --output ]; do shift; done\nout=\"$2\"\n{body}\n");
        let p = bin.join("curl");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_predator-audio"))
            .args(args)
            .env("PATH", &path)
            .env("XDG_CONFIG_HOME", e.0.join("config"))
            .env("XDG_CACHE_HOME", e.0.join("cache"))
            .env("PREDATOR_AUDIO_DTS", e.0.join("dts"))
            .env("PREDATOR_AUDIO_NODE", format!("predator_audio_cli_test_{}", std::process::id()))
            .output()
            .unwrap()
    };
    let cache = e.0.join("cache/predator-audio");
    let leftovers = || std::fs::read_dir(&cache).map(|d| d.count()).unwrap_or(0);

    // The server is down.
    fake("echo 'curl: (22) The requested URL returned error: 403' >&2; exit 22");
    let o = run(&["setup"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("could not download") && err(&o).contains("acer.com"), "{}", err(&o));
    assert_eq!(leftovers(), 0, "no partial download left");

    // It serves something else.
    fake("echo '<html>blocked</html>' > \"$out\"");
    let o = run(&["setup"]);
    assert!(err(&o).contains("is not Acer's package"), "{}", err(&o));
    assert_eq!(leftovers(), 0);
    assert!(!e.0.join("dts").exists());

    if !real.exists() {
        eprintln!("skipped the successful download: no cached package to serve");
        return;
    }
    // It serves the package.
    fake(&format!("cp '{}' \"$out\"", real.display()));
    let o = run(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("DTS installed"));
    assert!(e.0.join("dts/dtstech64.dll").exists());
    assert!(cache.join(predator_audio::setup::PACKAGE).exists());
    // Again with the server down: the cached package is used.
    fake("exit 7");
    std::fs::remove_dir_all(e.0.join("dts")).unwrap();
    let o = run(&["setup"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(e.0.join("dts/dtstech64.dll").exists());
    // `status` now sees the files.
    let o = run(&["status"]);
    assert!(out(&o).contains(&e.0.join("dts").display().to_string()), "{}", out(&o));
}

/// A small imported catalog, where `headphones::dir()` looks for it (next to the DTS folder).
fn catalog(e: &Env) {
    let dir = e.0.join("headphones");
    std::fs::create_dir_all(&dir).unwrap();
    let json = r#"[
        { "id": "f08a-13", "brand": "Generic", "name": "Earbuds", "kind": "Ear-buds", "profiles": { "wired": 1, "bluetooth": 2, "usb": 3 } },
        { "id": "b-700", "brand": "Bose", "name": "Noise Cancelling 700", "kind": "Over-Ear", "profiles": { "bluetooth": 4 } },
        { "id": "b-qc25", "brand": "Bose", "name": "QC25", "kind": "Over-Ear", "profiles": { "wired": 5 } },
        { "id": "m-1", "brand": "1MORE", "name": "1MORE Spearhead", "kind": "In-Ear", "profiles": { "wired": 6 } }
    ]"#;
    std::fs::write(dir.join("catalog.json"), json).unwrap();
}

#[test]
fn headphones_without_profiles_say_how_to_get_them() {
    let e = Env::new("hp-none");
    assert_eq!(out(&e.run(&["headphones"])).trim(), "Acer's own headphone tuning");
    for args in [&["headphones", "list"][..], &["headphones", "list", "--json"], &["headphones", "set", "bose"]] {
        let o = e.run(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(err(&o).contains("predator-audio headphones import"), "{args:?}: {}", err(&o));
    }
}

#[test]
fn headphones_list_search_and_json() {
    let e = Env::new("hp-list");
    catalog(&e);
    let all = out(&e.run(&["headphones", "list"]));
    assert_eq!(all.lines().count(), 4, "{all}");
    assert!(all.contains("1MORE Spearhead ") && !all.contains("1MORE 1MORE"), "brand not repeated: {all}");
    let bose = out(&e.run(&["headphones", "list", "bose"]));
    assert_eq!(bose.lines().count(), 2, "{bose}");
    assert!(bose.contains("bluetooth") && bose.contains("b-700"));
    let json: serde_json::Value = serde_json::from_str(&out(&e.run(&["headphones", "list", "--json"]))).unwrap();
    let list = json.as_array().unwrap();
    assert_eq!(list.len(), 4);
    let generic = list.iter().find(|p| p["id"] == "f08a-13").unwrap();
    assert_eq!(generic["label"], "Generic Earbuds");
    assert_eq!(generic["routes"], serde_json::json!(["wired", "bluetooth", "usb"]));
}

#[test]
fn headphones_set_show_and_off() {
    let e = Env::new("hp-set");
    catalog(&e);
    let saved = e.0.join("config/predator-audio/headphones");
    // One match: chosen, shown, marked in the list. The service does not run here: applied when it starts.
    let o = e.run(&["headphones", "set", "noise", "cancelling"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("Bose Noise Cancelling 700") && out(&o).contains("applied when the service starts"), "{}", out(&o));
    assert_eq!(std::fs::read_to_string(&saved).unwrap().trim(), "b-700");
    assert_eq!(out(&e.run(&["headphones"])).trim(), "Bose Noise Cancelling 700 (b-700)");
    assert!(out(&e.run(&["headphones", "list"])).lines().any(|l| l.starts_with('*') && l.contains("b-700")));
    assert!(out(&e.run(&["status"])).contains("headphones: b-700"));
    // By id, and the exact label wins over a longer one.
    assert!(e.run(&["headphones", "set", "f08a-13"]).status.success());
    assert_eq!(std::fs::read_to_string(&saved).unwrap().trim(), "f08a-13");
    // Several or no matches: refused, the choice stays.
    let o = e.run(&["headphones", "set", "bose"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("matches 2 headphones"), "{}", err(&o));
    let o = e.run(&["headphones", "set", "sennheiser"]);
    assert!(err(&o).contains("no headphones match"), "{}", err(&o));
    assert_eq!(std::fs::read_to_string(&saved).unwrap().trim(), "f08a-13");
    // A choice no longer in the catalog (a newer import dropped it).
    std::fs::write(&saved, "gone-id\n").unwrap();
    assert!(out(&e.run(&["headphones"])).contains("gone-id: not in the imported profiles"));
    // Off: Acer's tuning.
    let o = e.run(&["headphones", "off"]);
    assert!(o.status.success() && out(&o).contains("Acer's own headphone tuning"));
    assert!(!saved.exists());
    assert_eq!(out(&e.run(&["headphones"])).trim(), "Acer's own headphone tuning");
    assert_eq!(e.run(&["headphones", "set"]).status.code(), Some(1), "set needs a name");
}

#[test]
fn headphones_import_refuses_a_wrong_zip() {
    let e = Env::new("hp-import");
    let zip = e.0.join("other.zip");
    std::fs::write(&zip, b"not Acer's package").unwrap();
    let o = e.run(&["headphones", "import", zip.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("is not Acer's package XPERI DTS Utility"), "{}", err(&o));
}

#[test]
fn voice_state_and_a_missing_plugin() {
    let e = Env::new("voice");
    // Read only: the state of the user's unit, whatever it is.
    let o = e.run(&["voice"]);
    assert!(o.status.success());
    assert!(["on", "off", "on, but", "running until"].iter().any(|s| out(&o).starts_with(s)), "{}", out(&o));
    // `voice run` with no plugin anywhere: a clear error, no PipeWire started.
    let node = format!("predator_voice_cli_test_{}", std::process::id());
    let o = Command::new(env!("CARGO_BIN_EXE_predator-audio"))
        .args(["voice", "run"])
        .env("PREDATOR_VOICE_NODE", &node)
        .env("LADSPA_PATH", e.0.join("none"))
        .env("PREDATOR_VOICE_PLUGIN", "")
        .env("PATH", "/nonexistent")
        .output()
        .unwrap();
    if !std::path::Path::new("/usr/lib/ladspa/libdeep_filter_ladspa.so").exists() {
        assert!(err(&o).contains("install deepfilternet-ladspa"), "{}", err(&o));
    } else {
        // Installed: the config is written and only PipeWire is missing from this PATH.
        assert!(err(&o).contains("pipewire:") && err(&o).contains(&node), "{}", err(&o));
    }
    assert_eq!(o.status.code(), Some(1));
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join("predator-audio");
    let _ = std::fs::remove_file(runtime.join(format!("{node}.conf")));
}
