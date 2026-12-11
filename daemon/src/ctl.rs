//! predatorctl: command line client (handy for Hyprland keybinds).

use serde_json::{Value, json};

#[path = "dptf.rs"]
#[allow(dead_code)] // apply() is the daemon's (root)
mod dptf;

const USAGE: &str = "usage: predatorctl status
       predatorctl mode quiet|balanced|performance|turbo|eco        (now)
       predatorctl charger-mode|battery-mode <mode>               (applied on plug/unplug)
       predatorctl fan auto|max|custom|curve
       predatorctl light <effect> [#rrggbb] [brightness]
       predatorctl rear #rrggbb [brightness]
       predatorctl set <option> <json value>    e.g. set battery_limit true
       predatorctl agent     user service: screen Hz for charger/battery, 95 °C alerts
       predatorctl dptf      Acer's CPU power limits per mode (BIOS tables) and what is applied
       predatorctl report [FILE]   versions, state and the last 48 h of logs of every part, in one file to share";

const MODES: [(&str, u8); 5] = [("quiet", 0), ("balanced", 1), ("performance", 4), ("turbo", 5), ("eco", 6)];

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    if a == ["dptf"] {
        return dptf_report();
    }
    match a.as_slice() {
        ["report"] => return report(None),
        // A file name, never an option (`report --help` used to write a file called "--help").
        ["report", f] if !f.starts_with('-') => return report(Some(f)),
        ["report", ..] => fail(USAGE),
        _ => {}
    }
    let bus = if std::env::var_os("PREDATOR_SIM").is_some() { zbus::blocking::Connection::session() } else { zbus::blocking::Connection::system() };
    let conn = bus.unwrap_or_else(|e| fail(&e.to_string()));
    let call = |method: &str, body: &dyn erased::Body| -> String { body.call(&conn, method).unwrap_or_else(|e| fail(&e.to_string())) };
    let get = |m: &str| -> Value { serde_json::from_str(&call(m, &())).unwrap() };
    let mode = |name: &str| MODES.iter().find(|m| m.0 == name).map(|m| m.1).unwrap_or_else(|| fail(USAGE));

    match a.as_slice() {
        ["status"] | [] => {
            let (st, se) = (get("GetState"), get("GetSensors"));
            let name = |v: &Value| MODES.iter().find(|m| Some(m.1 as u64) == v.as_u64()).map_or("?", |m| m.0);
            println!("mode      {}  (AC: {}, battery: {})", name(&st["mode"]), name(&st["ac_mode"]), name(&st["dc_mode"]));
            println!("CPU       {}°C  {} RPM", se["cpu_temp"], se["cpu_fan"]);
            println!("GPU       {}°C  {} RPM", se["gpu_temp"], se["gpu_fan"]);
            println!("fans      {}", st["fan"]["mode"]);
            println!("lighting  {} {}%", st["light"]["effect"], st["light"]["brightness"]);
            println!("battery   80% limit {}", st["battery_limit"]);
        }
        ["mode", m] => { call("SetMode", &mode(m)); }
        ["charger-mode", m] => { call("SetChargerMode", &mode(m)); }
        ["battery-mode", m] => { call("SetBatteryMode", &mode(m)); }
        ["fan", m] => {
            let mut f = get("GetState")["fan"].clone();
            f["mode"] = json!(m);
            call("SetFan", &(now_mode(&get("GetState")), f.to_string()));
        }
        ["rear", color, rest @ ..] => {
            let mut l = get("GetState")["rear"].clone();
            l["color"] = json!(color);
            if let Some(b) = rest.first() {
                l["brightness"] = json!(b.parse::<u8>().unwrap_or_else(|_| fail(USAGE)));
            }
            call("SetRear", &(now_mode(&get("GetState")), l.to_string()));
        }
        [which @ "light", effect, rest @ ..] => {
            let mut l = get("GetState")[*which].clone();
            l["effect"] = json!(effect);
            if let Some(c) = rest.first() {
                l["color"] = json!(c);
                l["zones"] = json!([c, c, c, c]);
            }
            if let Some(b) = rest.get(1) {
                l["brightness"] = json!(b.parse::<u8>().unwrap_or_else(|_| fail(USAGE)));
            }
            call("SetLight", &(now_mode(&get("GetState")), l.to_string()));
        }
        ["set", key, value] => { call("SetOption", &(*key, *value)); }
        ["agent"] => agent(&conn),
        _ => fail(USAGE),
    }
}

/// Built-in panel (eDP-1) through hyprctl: (refresh rate, "XxY" position, scale).
fn panel() -> Option<(u32, String, f64)> {
    let out = std::process::Command::new("hyprctl").args(["monitors", "-j"]).output().ok()?;
    let mons: Value = serde_json::from_slice(&out.stdout).ok()?;
    let m = mons.as_array()?.iter().find(|m| m["name"] == "eDP-1")?;
    Some((m["refreshRate"].as_f64()?.round() as u32, format!("{}x{}", m["x"], m["y"]), m["scale"].as_f64()?))
}

/// The user-session half of the service, run by predator-sense-agent.service:
/// - turns the screen back on after suspend/hibernate (NVIDIA can leave it black);
/// - sets the panel refresh rate chosen for charger / battery when the charger is
///   plugged or unplugged, at login and after a Hyprland config reload; a rate you
///   set by hand in between is left alone;
/// - desktop notification at 95 °C, again only after the part cooled below 85 °C and at most every 10 min.
fn agent(sys: &zbus::blocking::Connection) -> ! {
    eprintln!("predatorctl agent {} starting", env!("CARGO_PKG_VERSION"));
    let session = zbus::blocking::Connection::session().unwrap_or_else(|e| fail(&e.to_string()));
    // started before Hyprland exported its socket to systemd: find the instance ourselves
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        let dir = format!("{}/hypr", std::env::var("XDG_RUNTIME_DIR").unwrap_or_default());
        let newest = std::fs::read_dir(dir).into_iter().flatten().flatten().max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        if let Some(e) = newest {
            unsafe { std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", e.file_name()) };
        }
    }
    // Hyprland reloads its config (monitors.lua sets the mode again): event on socket2
    let reloaded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = reloaded.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let sock = format!(
            "{}/hypr/{}/.socket2.sock",
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_default(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default()
        );
        let Ok(stream) = std::os::unix::net::UnixStream::connect(sock) else { return };
        for line in std::io::BufReader::new(stream).lines().map_while(Result::ok) {
            if line.starts_with("configreloaded>>") {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    });
    // After suspend/hibernate the NVIDIA panel can stay black (DPMS stays off):
    // turn it back on when logind says we are awake again.
    let sys2 = sys.clone();
    std::thread::spawn(move || {
        let Ok(p) = zbus::blocking::Proxy::new(&sys2, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager") else { return };
        let Ok(signals) = p.receive_signal("PrepareForSleep") else { return };
        for m in signals {
            if matches!(m.body().deserialize::<bool>(), Ok(false)) {
                for wait in [2, 4] {
                    std::thread::sleep(std::time::Duration::from_secs(wait));
                    let _ = std::process::Command::new("hyprctl").args(["dispatch", r#"hl.dsp.dpms({ action = "on" })"#]).output();
                }
                eprintln!("resumed: screen turned on");
            }
        }
    });
    let mut last_ac: Option<bool> = None;
    let mut armed = [true; 2];
    let mut last_alert: [Option<std::time::Instant>; 2] = [None; 2];
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let get = |m: &str| erased::Body::call(&(), sys, m).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
        if let Some(st) = get("GetPower") { // no firmware calls: they stall the CPU
            let ac = st["ac"] == true;
            let event = last_ac != Some(ac) || reloaded.swap(false, std::sync::atomic::Ordering::Relaxed);
            last_ac = Some(ac);
            let want = st[if ac { "refresh_ac" } else { "refresh_dc" }].as_u64().unwrap_or(165) as u32;
            if let Some((hz, pos, scale)) = panel().filter(|p| event && p.0 != want) {
                let _ = hz;
                // keep the position and scale the monitor already has (set in monitors.lua)
                let lua = format!(r#"hl.monitor({{ output = "eDP-1", mode = "2560x1600@{want}", position = "{pos}", scale = {scale} }})"#);
                let _ = std::process::Command::new("hyprctl").args(["eval", &lua]).output();
                eprintln!("screen set to {want} Hz ({})", if st["ac"] == true { "charger" } else { "battery" });
            }
        }
        let Some(se) = get("GetTemps") else { continue }; // no firmware calls: they stall the CPU
        for (i, (key, part)) in [("cpu_temp", "CPU"), ("gpu_temp", "GPU")].into_iter().enumerate() {
            match se[key].as_f64() {
                Some(t) if t >= 95.0 && armed[i] && last_alert[i].is_none_or(|l| l.elapsed().as_secs() >= 600) => {
                    armed[i] = false;
                    last_alert[i] = Some(std::time::Instant::now());
                    let hints = std::collections::HashMap::from([("urgency", zbus::zvariant::Value::U8(2))]);
                    let body = format!("{part} is at {t:.0} °C. Check the fans or switch to a quieter mode.");
                    let _ = session.call_method(
                        Some("org.freedesktop.Notifications"),
                        "/org/freedesktop/Notifications",
                        Some("org.freedesktop.Notifications"),
                        "Notify",
                        &("Predator Sense", 0u32, "predator-sense", format!("{part} temperature high"), body, Vec::<&str>::new(), hints, 10000i32),
                    );
                }
                Some(t) if t < 85.0 => armed[i] = true,
                _ => {}
            }
        }
    }
}

/// predatorctl changes the settings of the mode that is active now.
fn now_mode(st: &Value) -> u8 {
    st["mode"].as_u64().unwrap_or(1) as u8
}

/// Read-only: the tables come from sysfs, which any user can read.
fn dptf_report() {
    let targets = dptf::load().unwrap_or_else(|e| fail(&e.to_string()));
    let mw = |v: Option<u64>| v.map_or("-".into(), |v| format!("{} W", v / 1000));
    println!("{:<22} {:>5} {:>8} {:>8} {:>8} {:>4}", "Acer target", "ODVP0", "PL1 min", "PL1 max", "PL2", "TCC");
    for t in &targets {
        let oem0 = t.oem0.map_or("-".into(), |v| v.to_string());
        let tcc = t.tcc_offset.map_or("-".into(), |v| v.to_string());
        println!("{:<22} {:>5} {:>8} {:>8} {:>8} {:>4}", t.name, oem0, mw(t.pl1_min_mw), mw(t.pl1_max_mw), mw(t.pl2_mw), tcc);
    }
    let odvp = std::fs::read_to_string(dptf::ODVP0).unwrap_or_default();
    let (pl1, pl2, tcc) = dptf::applied();
    println!("\nODVP0 {}  applied: PL1 {}  PL2 {}  TCC offset {}", odvp.trim(), mw(pl1), mw(pl2), tcc.map_or("-".into(), |v| v.to_string()));
    match dptf::current(&targets) {
        Some(t) if (pl1, pl2, tcc) == (t.pl1_max_mw, t.pl2_mw, t.tcc_offset) => println!("matches {}", t.name),
        Some(t) => println!("differs from {} (is predator-sensed running and up to date?)", t.name),
        None => println!("no Acer target for this ODVP0"),
    }
}

/// One file with everything needed to look into a problem later: versions, the state of every part and the
/// journal of its services. Nothing is sent anywhere; the user decides whom to give it to.
fn report(path: Option<&str>) {
    use std::{fmt::Write, process::Command};
    let run = |cmd: &str, args: &[&str]| -> String {
        match Command::new(cmd).args(args).output() {
            Ok(o) => {
                let mut t = String::from_utf8_lossy(&o.stdout).into_owned();
                t.push_str(&String::from_utf8_lossy(&o.stderr));
                if !o.status.success() {
                    let _ = write!(t, "({cmd} exited with {})", o.status);
                }
                t
            }
            Err(e) => format!("({cmd}: {e})"),
        }
    };
    let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "predatorctl".into());
    let read = |p: &str| std::fs::read_to_string(p).map(|s| s.trim().to_owned()).unwrap_or_else(|e| format!("({e})"));
    let since = "-48h";
    let sections: Vec<(&str, String)> = vec![
        ("versions", format!(
            "predatorctl {}\n{}kernel {}\nBIOS {}\nmodel {}",
            env!("CARGO_PKG_VERSION"),
            run("pacman", &["-Q", "predator-sense", "pipewire", "wireplumber", "deepfilternet-ladspa"]),
            read("/proc/sys/kernel/osrelease"),
            read("/sys/class/dmi/id/bios_version"),
            read("/sys/class/dmi/id/product_name"),
        )),
        ("predatorctl status", run(&me, &["status"])),
        ("predatorctl dptf", run(&me, &["dptf"])),
        ("predator-audio status", run("predator-audio", &["status", "--json"])),
        ("predator-audio headphones", run("predator-audio", &["headphones"])),
        ("services", run("systemctl", &["--no-pager", "status", "predator-sensed"])
            + &run("systemctl", &["--user", "--no-pager", "status", "predator-audio", "predator-voice", "predator-sense-agent"])),
        ("sound devices", run("wpctl", &["status"])),
        ("journal predator-sensed", run("journalctl", &["--no-pager", "-o", "short-iso", "--since", since, "-u", "predator-sensed"])),
        ("journal user services", run("journalctl", &[
            "--user", "--no-pager", "-o", "short-iso", "--since", since,
            "-u", "predator-audio", "-u", "predator-voice", "-u", "predator-sense-agent",
        ])),
        ("kernel: predator_wmi and acer_wmi", run("journalctl", &["-k", "--no-pager", "-o", "short-iso", "--since", since, "--grep", "predator|acer|wmi"])),
    ];
    let mut text = String::new();
    for (title, body) in sections {
        let _ = writeln!(text, "===== {title} =====\n{}\n", body.trim_end());
    }
    let file = match path {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let stamp = run("date", &["+%Y%m%d-%H%M%S"]);
            std::env::temp_dir().join(format!("predator-sense-report-{}.txt", stamp.trim()))
        }
    };
    std::fs::write(&file, text).unwrap_or_else(|e| fail(&format!("{}: {e}", file.display())));
    println!("{}", file.display());
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

/// Lets one closure send bodies of different types.
mod erased {
    pub trait Body {
        fn call(&self, c: &zbus::blocking::Connection, method: &str) -> zbus::Result<String>;
    }
    impl<T: serde::Serialize + zbus::zvariant::DynamicType> Body for T {
        fn call(&self, c: &zbus::blocking::Connection, method: &str) -> zbus::Result<String> {
            let r = c.call_method(Some("org.predatorsense.Daemon"), "/org/predatorsense/Daemon", Some("org.predatorsense.Daemon1"), method, self)?;
            Ok(r.body().deserialize::<String>().unwrap_or_default())
        }
    }
}
