//! predator-audio: Acer's DTS:X Ultra for the Predator PHN16-72 on PipeWire (a systemd user service).

use predator_audio::{dts_dir, headphones, host, oem::Sound, service, setup, voice};
use std::{path::PathBuf, process::ExitCode};

const USAGE: &str = "usage: predator-audio <command>

  setup [ZIP]     install the DTS engine and this laptop's tuning from Acer's \"XPERI DTS\" package
                  (downloaded, or the zip you got from Acer's support page)
  mode [SOUND]    show or set the sound mode: Off, Music, Movie, Voice, Game1, Game2, Game3, Custom
  headphones                  show the headphone tuning in use
  headphones import [ZIP]     import DTS's headphone profiles from Acer's \"XPERI DTS Utility\" package
  headphones list [WORDS]     list the headphones with a DTS profile (all, or those matching WORDS)
  headphones list --json      the same, all of them, as JSON (for the Predator Sense app)
  headphones set NAME|ID      tune for these headphones (\"Generic Earbuds\" for earbuds DTS does not list)
  headphones off              back to Acer's own headphone tuning
  voice [on|off]  show, or turn on or off, Purified Voice (DeepFilterNet noise suppression on the microphone)
  status [--json] show what is installed and running
  run             run the DTS filter (what the systemd user service does)
  config          print the PipeWire configuration the service uses";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["setup"] => setup(None),
        ["setup", zip] => setup(Some(PathBuf::from(zip))),
        ["mode"] => {
            println!("{}", service::saved_sound().name());
            Ok(())
        }
        ["mode", name] => mode(name),
        ["headphones"] => headphones_show(),
        ["headphones", "import"] => headphones_import(None),
        ["headphones", "import", zip] => headphones_import(Some(PathBuf::from(zip))),
        ["headphones", "list", "--json"] => headphones_list_json(),
        ["headphones", "list", words @ ..] => headphones_list(&words.join(" ")),
        ["headphones", "set", words @ ..] if !words.is_empty() => headphones_set(Some(&words.join(" "))),
        ["headphones", "off"] => headphones_set(None),
        ["voice"] => {
            println!("{}", voice_state());
            Ok(())
        }
        ["voice", "on"] => voice::set(true).map(|()| println!("{}", voice_state())),
        ["voice", "off"] => voice::set(false).map(|()| println!("{}", voice_state())),
        ["voice", "run"] => voice::run(),
        ["status"] => {
            status();
            Ok(())
        }
        ["status", "--json"] => {
            println!("{}", status_json());
            Ok(())
        }
        ["run"] => service::run(),
        ["config"] => {
            print!("{}", host::config(&service::options()));
            Ok(())
        }
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("predator-audio: {e}");
            ExitCode::FAILURE
        }
    }
}

fn setup(zip: Option<PathBuf>) -> Result<(), String> {
    let zip = setup::package(zip.as_deref()).map_err(|e| e.to_string())?;
    setup::install(&zip, &dts_dir()).map_err(|e| e.to_string())?;
    println!("DTS installed in {}", dts_dir().display());
    Ok(())
}

fn mode(name: &str) -> Result<(), String> {
    let sound = Sound::ALL
        .iter()
        .copied()
        .find(|s| s.name().eq_ignore_ascii_case(name) || format!("{s:?}").eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("unknown mode {name:?}; one of: {}", Sound::ALL.map(|s| format!("{s:?}")).join(", ")))?;
    let live = service::set_sound(sound)?;
    println!("{}{}", sound.name(), if live { "" } else { " (applied when the service starts)" });
    Ok(())
}

fn headphones_import(zip: Option<PathBuf>) -> Result<(), String> {
    let zip = headphones::package(zip.as_deref()).map_err(|e| e.to_string())?;
    let catalog = headphones::import(&zip, &headphones::dir()).map_err(|e| e.to_string())?;
    println!("{} headphones with DTS profiles in {}", catalog.len(), headphones::dir().display());
    Ok(())
}

fn headphones_list(words: &str) -> Result<(), String> {
    let catalog = headphones::catalog(&headphones::dir()).map_err(|e| e.to_string())?;
    let chosen = headphones::chosen();
    for p in headphones::search(&catalog, words) {
        let routes: Vec<&str> = p.profiles.keys().map(|r| r.name()).collect();
        let mark = if chosen.as_deref() == Some(&p.id) { "*" } else { " " };
        println!("{mark} {:<45} {:<16} {:<22} {}", p.label(), p.kind, routes.join(","), p.id);
    }
    Ok(())
}

fn headphones_list_json() -> Result<(), String> {
    let catalog = headphones::catalog(&headphones::dir()).map_err(|e| e.to_string())?;
    let list: Vec<serde_json::Value> = catalog
        .iter()
        .map(|p| {
            let routes: Vec<&str> = p.profiles.keys().map(|r| r.name()).collect();
            serde_json::json!({ "id": p.id, "label": p.label(), "kind": p.kind, "routes": routes })
        })
        .collect();
    println!("{}", serde_json::Value::Array(list));
    Ok(())
}

fn headphones_show() -> Result<(), String> {
    let Some(id) = headphones::chosen() else {
        println!("Acer's own headphone tuning");
        return Ok(());
    };
    let catalog = headphones::catalog(&headphones::dir()).map_err(|e| e.to_string())?;
    match catalog.iter().find(|p| p.id == id) {
        Some(p) => println!("{} ({})", p.label(), p.id),
        None => println!("{id}: not in the imported profiles; Acer's own tuning is used"),
    }
    Ok(())
}

fn headphones_set(query: Option<&str>) -> Result<(), String> {
    let id = match query {
        None => None,
        Some(q) => {
            let catalog = headphones::catalog(&headphones::dir()).map_err(|e| e.to_string())?;
            match headphones::search(&catalog, q).as_slice() {
                [p] => {
                    println!("{}", p.label());
                    Some(p.id.clone())
                }
                [] => return Err(format!("no headphones match {q:?}; see `predator-audio headphones list`")),
                many => {
                    let names: Vec<String> = many.iter().take(10).map(|p| p.label()).collect();
                    return Err(format!("{q:?} matches {} headphones: {}", many.len(), names.join(", ")));
                }
            }
        }
    };
    headphones::choose(id.as_deref()).map_err(|e| format!("{}: {e}", service::config_dir().display()))?;
    if id.is_none() {
        println!("Acer's own headphone tuning");
    }
    if service::refresh_headphone()? { Ok(()) } else {
        println!("(applied when the service starts)");
        Ok(())
    }
}

fn voice_state() -> &'static str {
    match (voice::enabled(), voice::active()) {
        (true, true) => "on",
        (true, false) => "on, but not running (journalctl --user -u predator-voice)",
        (false, true) => "running until logout (not enabled)",
        (false, false) => "off",
    }
}

fn status_json() -> serde_json::Value {
    serde_json::json!({
        "installed": dts_dir().join("dtstech64.dll").exists(),
        "dir": dts_dir(),
        "mode": service::saved_sound().name(),
        "modes": Sound::ALL.map(|s| s.name()),
        "node": service::filter_node(),
        "headphones": headphones::chosen(),
        "voice": voice::active(),
    })
}

fn status() {
    let installed = dts_dir().join("dtstech64.dll").exists();
    println!("DTS files:  {}", if installed { dts_dir().display().to_string() } else { "missing (predator-audio setup)".into() });
    println!("plugin:     {}", host::plugin_path().display());
    println!("mode:       {}", service::saved_sound().name());
    println!("headphones: {}", headphones::chosen().unwrap_or_else(|| "Acer's own tuning".into()));
    println!("voice:      {}", voice_state());
    match service::filter_node() {
        Some(id) => println!("filter:     running (node {id})"),
        None => println!("filter:     not running"),
    }
}
