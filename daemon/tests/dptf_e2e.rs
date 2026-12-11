//! End to end on the real laptop, against the installed predator-sensed: every mode change must leave
//! Acer's power limits for that mode applied. It changes the performance mode (and puts back the one it
//! found), so it only runs on request:
//!
//!     cargo test -p predator-sensed --test dptf_e2e -- --ignored --nocapture

use std::{process::Command, thread::sleep, time::Duration};

fn ctl(args: &[&str]) -> String {
    let out = Command::new("predatorctl").args(args).output().expect("predatorctl (is predator-sense installed?)");
    assert!(out.status.success(), "predatorctl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore = "changes the laptop's performance mode"]
fn every_mode_gets_acers_limits() {
    let status = ctl(&["status"]);
    let before = status.lines().find_map(|l| l.strip_prefix("mode")).and_then(|l| l.split_whitespace().next()).unwrap().to_owned();
    // Acer's target names end in the mode (its own spelling: "Peformance", "Default" for balanced).
    let target = |mode: &str| match mode {
        "quiet" => "_Quiet",
        "performance" => "_Peformance",
        "turbo" => "_Turbo",
        _ => "_Default",
    };
    let on_ac = std::fs::read_dir("/sys/class/power_supply")
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("online")).ok())
        .any(|v| v.trim() == "1");
    let mut modes = vec!["quiet", "performance", "balanced", "quiet", "balanced"];
    if on_ac {
        // Turbo needs the charger.
        modes.extend(["turbo", "quiet", "turbo", "balanced"]);
    } else {
        eprintln!("on battery: Turbo not tested");
    }
    for mode in modes {
        ctl(&["mode", mode]);
        // The firmware signals the ODVP change a moment after the mode switch; the daemon reacts to it.
        let mut report = String::new();
        for _ in 0..20 {
            sleep(Duration::from_millis(100));
            report = ctl(&["dptf"]);
            if report.lines().last().is_some_and(|l| l.starts_with("matches ") && l.ends_with(target(mode))) {
                break;
            }
        }
        let last: Vec<_> = report.lines().rev().take(2).collect();
        eprintln!("{mode}: {} | {}", last[1], last[0]);
        let ok = report.lines().last().is_some_and(|l| l.starts_with("matches ") && l.ends_with(target(mode)));
        assert!(ok, "{mode}: Acer's {} limits not applied\n{report}", target(mode));
    }
    ctl(&["mode", &before]);
}
