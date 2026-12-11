//! End to end without the hardware: `predator-sensed --simulate` (fake firmware, nothing written to the
//! system) on a private D-Bus session bus, driven by the real `predatorctl` the way users and keybinds drive
//! it. Every command goes through D-Bus, the daemon's logic and back into `predatorctl status`.

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

/// Stopped on drop, pass or fail: SIGTERM as systemd sends it (the daemon exits cleanly), else killed.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        for _ in 0..50 {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Sim {
    bus: String,
    log: std::path::PathBuf,
    _dbus: Proc,
    _daemon: Proc,
}

impl Sim {
    fn start() -> Option<Sim> {
        let mut dbus = match Command::new("dbus-daemon").args(["--session", "--nofork", "--print-address=1"]).stdout(Stdio::piped()).spawn() {
            Ok(c) => Proc(c),
            Err(e) => {
                eprintln!("skipped: no dbus-daemon ({e})");
                return None;
            }
        };
        let mut line = String::new();
        BufReader::new(dbus.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let bus = line.trim().to_owned();
        assert!(bus.starts_with("unix:"), "dbus-daemon printed {bus:?}");
        let log = std::env::temp_dir().join(format!("predator-sim-{}.log", std::process::id()));
        let daemon = Command::new(env!("CARGO_BIN_EXE_predator-sensed"))
            .arg("--simulate")
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let sim = Sim { bus, log, _dbus: dbus, _daemon: Proc(daemon) };
        let start = Instant::now();
        while !sim.ctl(&["status"]).status.success() {
            assert!(start.elapsed() < Duration::from_secs(10), "the simulated daemon never answered");
            std::thread::sleep(Duration::from_millis(100));
        }
        Some(sim)
    }

    fn ctl(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_predatorctl"))
            .args(args)
            .env("PREDATOR_SIM", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", &self.bus)
            .output()
            .unwrap()
    }

    /// Run a command that must succeed, then return `predatorctl status`.
    fn run(&self, args: &[&str]) -> String {
        let o = self.ctl(args);
        assert!(o.status.success(), "predatorctl {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        let s = self.ctl(&["status"]);
        String::from_utf8_lossy(&s.stdout).into_owned()
    }
}

fn line<'a>(status: &'a str, key: &str) -> &'a str {
    status.lines().find(|l| l.starts_with(key)).unwrap_or_else(|| panic!("no {key} line in:\n{status}"))
}

#[test]
fn predatorctl_drives_the_simulated_daemon() {
    let Some(sim) = Sim::start() else { return };
    let first = sim.run(&["status"]);
    eprintln!("{first}");
    for key in ["mode", "CPU", "GPU", "fans", "lighting", "battery"] {
        line(&first, key);
    }

    // Modes, now and for charger / battery.
    for m in ["quiet", "performance", "turbo", "eco", "balanced"] {
        let s = sim.run(&["mode", m]);
        assert!(line(&s, "mode").starts_with(&format!("mode      {m} ")), "{m}: {s}");
    }
    let s = sim.run(&["charger-mode", "turbo"]);
    assert!(line(&s, "mode").contains("AC: turbo"), "{s}");
    let s = sim.run(&["battery-mode", "quiet"]);
    assert!(line(&s, "mode").contains("battery: quiet"), "{s}");
    let s = sim.run(&["battery-mode", "eco"]);
    assert!(line(&s, "mode").contains("battery: eco"), "{s}");

    // Fans.
    for f in ["max", "auto"] {
        let s = sim.run(&["fan", f]);
        assert!(line(&s, "fans").contains(f), "{f}: {s}");
    }

    // Keyboard lighting: every effect, then a colour and brightness.
    for e in ["static", "breathing", "neon", "wave", "shifting", "zoom", "meteor", "twinkling"] {
        let s = sim.run(&["light", e]);
        assert!(line(&s, "lighting").contains(e), "{e}: {s}");
    }
    let s = sim.run(&["light", "static", "#00ff88", "40"]);
    assert!(line(&s, "lighting").contains("static") && line(&s, "lighting").ends_with("40%"), "{s}");

    // Rear logo and options.
    sim.run(&["rear", "#ff0000", "60"]);
    let s = sim.run(&["set", "battery_limit", "true"]);
    assert!(line(&s, "battery").ends_with("true"), "{s}");
    let s = sim.run(&["set", "battery_limit", "false"]);
    assert!(line(&s, "battery").ends_with("false"), "{s}");
    for (k, v) in [("boot_sound", "false"), ("kb_timeout", "true"), ("kb_off", "true"), ("kb_off", "false"), ("rear_off", "true"), ("rear_off", "false")] {
        sim.run(&["set", k, v]);
    }

    // Mistakes are refused with the usage, and change nothing.
    let before = sim.run(&["status"]);
    for bad in [&["mode", "fastest"][..], &["light", "static", "#fff", "loud"], &["rear", "#fff", "x"], &["frobnicate"]] {
        let o = sim.ctl(bad);
        assert!(!o.status.success(), "{bad:?} was accepted");
        assert!(String::from_utf8_lossy(&o.stderr).contains("usage"), "{bad:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
    let o = sim.ctl(&["set", "no_such_option", "1"]);
    assert!(!o.stderr.is_empty(), "the refusal says why");
    assert!(!o.status.success(), "an unknown option was accepted");
    assert_eq!(sim.run(&["status"]).lines().next(), before.lines().next());

    // The journal says which version started, and every request: what, who asked, how it went.
    let log = std::fs::read_to_string(&sim.log).unwrap();
    assert!(log.starts_with(&format!("predator-sensed {} starting (simulated firmware)", env!("CARGO_PKG_VERSION"))), "{log}");
    for line in ["request SetMode 5 from predatorctl[", "request SetBatteryMode 6 from predatorctl[", "request SetOption battery_limit true from predatorctl["] {
        assert!(log.lines().any(|l| l.starts_with(line) && l.ends_with(": done")), "no {line:?} in:\n{log}");
    }
    assert!(log.lines().any(|l| l.starts_with("request SetOption no_such_option 1 from predatorctl[") && l.contains(": failed: ")), "{log}");
}

impl Drop for Sim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.log);
    }
}

/// `predatorctl report` gathers everything into one file, whatever is missing.
#[test]
fn predatorctl_report_has_every_section() {
    let file = std::env::temp_dir().join(format!("predator-report-{}.txt", std::process::id()));
    let o = Command::new(env!("CARGO_BIN_EXE_predatorctl")).args(["report", file.to_str().unwrap()]).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), file.to_str().unwrap());
    let text = std::fs::read_to_string(&file).unwrap();
    for s in ["versions", "predatorctl status", "predatorctl dptf", "predator-audio status", "services", "sound devices", "journal predator-sensed", "journal user services"] {
        assert!(text.contains(&format!("===== {s} =====")), "no {s} section");
    }
    assert!(text.contains(&format!("predatorctl {}", env!("CARGO_PKG_VERSION"))));
    std::fs::remove_file(&file).unwrap();

    // Options and extra words are refused with the usage, and no file is written.
    let dir = std::env::temp_dir().join(format!("predator-report-args-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for bad in [&["report", "--help"][..], &["report", "-o"], &["report", "a", "b"]] {
        let o = Command::new(env!("CARGO_BIN_EXE_predatorctl")).args(bad).current_dir(&dir).output().unwrap();
        assert!(!o.status.success(), "{bad:?} was accepted");
        assert!(String::from_utf8_lossy(&o.stderr).contains("predatorctl report"), "{bad:?}: no usage");
    }
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "a bad report call wrote a file");
    std::fs::remove_dir(&dir).unwrap();
}

/// `predatorctl dptf` reads the firmware's tables itself (no daemon, no root): on this laptop the four
/// modes' targets and what is applied; elsewhere a clear error.
#[test]
fn predatorctl_dptf_report() {
    let o = Command::new(env!("CARGO_BIN_EXE_predatorctl")).arg("dptf").output().unwrap();
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    if std::path::Path::new("/sys/bus/platform/devices/INTC10A0:00/data_vault").exists() {
        assert!(o.status.success(), "{err}");
        for t in ["_Quiet", "_Default", "_Peformance", "_Turbo", "ODVP0", "PL1 max"] {
            assert!(out.contains(t), "{t} missing:\n{out}");
        }
        assert!(out.lines().last().is_some_and(|l| l.starts_with("matches ") || l.starts_with("differs ")), "{out}");
    } else {
        assert!(!o.status.success() && err.contains("data_vault"), "{err}");
    }
}
