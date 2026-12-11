//! The user service: runs the DTS filter in its own PipeWire process and keeps its output type in step with
//! the default sink. The chosen sound mode is kept in `~/.config/predator-audio/mode`.

use crate::{
    headphones::{self, Route},
    host::{self, Options},
    oem::{Output, Sound},
    route::Graph,
};
use std::{
    io::BufReader,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("predator-audio")
}

/// The saved sound mode; Music if none is saved or the file is not understood.
pub fn saved_sound() -> Sound {
    std::fs::read_to_string(config_dir().join("mode")).ok().and_then(|s| Sound::from_name(s.trim())).unwrap_or(Sound::Music)
}

pub fn save_sound(sound: Sound) -> std::io::Result<()> {
    std::fs::create_dir_all(config_dir())?;
    let tmp = config_dir().join(".mode");
    std::fs::write(&tmp, format!("{}\n", sound.name()))?;
    std::fs::rename(tmp, config_dir().join("mode"))
}

fn index<T: PartialEq>(all: &[T], x: &T) -> usize {
    all.iter().position(|y| y == x).unwrap_or(0)
}

/// Set a control of the running filter (`pw-cli` talks to the PipeWire server; nothing is polled).
pub fn set_control(node: u64, control: &str, value: usize) -> Result<(), String> {
    let out = Command::new("pw-cli")
        .args(["set-param", &node.to_string(), "Props", &format!("{{ params = [ \"dts:{control}\" {value} ] }}")])
        .output()
        .map_err(|e| format!("pw-cli: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

/// Make the sink with id `id` the default output (as choosing it in a sound menu does).
pub fn set_default(id: u64) -> Result<(), String> {
    let out = Command::new("wpctl").args(["set-default", &id.to_string()]).output().map_err(|e| format!("wpctl: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

/// The service's filter. `PREDATOR_AUDIO_NODE` renames it and `PREDATOR_AUDIO_TARGET` puts it in front of
/// one sink only, instead of the default output: both exist for tests, which must leave the session alone.
pub fn options() -> Options {
    let mut o = Options::new(host::plugin_path());
    o.sound = saved_sound();
    if let Ok(node) = std::env::var("PREDATOR_AUDIO_NODE") {
        o.node = node;
    }
    if let Ok(t) = std::env::var("PREDATOR_AUDIO_TARGET") {
        o.smart_target = Some(t.clone());
        o.target = Some(t);
    }
    o
}

/// The PipeWire graph now, from one `pw-dump`.
fn snapshot() -> Option<Graph> {
    let out = Command::new("pw-dump").arg("--no-colors").output().ok()?;
    let mut g = Graph::default();
    g.update(&serde_json::from_slice(&out.stdout).ok()?);
    Some(g)
}

/// Id of the running filter node.
pub fn filter_node() -> Option<u64> {
    snapshot()?.node_id(&options().node)
}

/// The `Headphone` control for an output: the chosen DTS profile for its connection on headphones, else 0
/// (Acer's own tuning; DTS's profiles are for headphones only).
pub fn headphone_control(output: Output, route: Route) -> u32 {
    if output == Output::Headphones { headphones::control(route) } else { 0 }
}

/// Apply a new headphone choice to the running filter. `Ok(false)` if the service does not run.
pub fn refresh_headphone() -> Result<bool, String> {
    let Some(g) = snapshot() else { return Ok(false) };
    let o = options();
    let Some(node) = g.node_id(&o.node) else { return Ok(false) };
    let sink = match &o.smart_target {
        Some(s) => g.sink(s),
        None => g.sink_behind(&o.node).and_then(|s| g.sink(&s)),
    };
    let value = sink.map_or(0, |(output, route)| headphone_control(output, route));
    set_control(node, "Headphone", value as usize).map(|()| true)
}

/// Switch the sound mode: saved for next time and applied now if the service runs.
pub fn set_sound(sound: Sound) -> Result<bool, String> {
    save_sound(sound).map_err(|e| format!("{}: {e}", config_dir().display()))?;
    match filter_node() {
        Some(id) => set_control(id, "Mode", index(&Sound::ALL, &sound)).map(|()| true),
        None => Ok(false),
    }
}

fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    // SAFETY: prctl is async-signal-safe. The children die with this process, so systemd never leaves an
    // orphaned PipeWire filter behind.
    unsafe {
        cmd.pre_exec(|| {
            // The service blocks SIGTERM for its own use (exit_on_signal); the child must not inherit that.
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    };
    cmd.spawn()
}

/// Run until PipeWire or the monitor stops (systemd restarts the service).
/// Stop cleanly on SIGTERM/SIGINT (systemd stop, Ctrl-C), with a line in the journal; the PipeWire
/// processes follow (they get SIGTERM when this process ends, see [`spawn`]). The signals are blocked
/// before any thread or child starts, so only the waiting thread receives them.
fn exit_on_signal() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut sig = 0;
            libc::sigwait(&set, &mut sig);
            eprintln!("predator-audio: stopping (signal {sig})");
            std::process::exit(0);
        });
    }
}

pub fn run() -> Result<(), String> {
    exit_on_signal();
    eprintln!("predator-audio {} starting: DTS files in {}", env!("CARGO_PKG_VERSION"), crate::dts_dir().display());
    if !crate::dts_dir().join("dtstech64.dll").exists() {
        eprintln!("predator-audio: no DTS files in {}; run `predator-audio setup`. Audio passes through.", crate::dts_dir().display());
    }
    let o = options();
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("predator-audio");
    std::fs::create_dir_all(&runtime).map_err(|e| format!("{}: {e}", runtime.display()))?;
    let conf = runtime.join(format!("{}.conf", o.node));
    std::fs::write(&conf, host::config(&o)).map_err(|e| format!("{}: {e}", conf.display()))?;
    let mut pw = spawn(Command::new("pipewire").arg("-c").arg(&conf)).map_err(|e| format!("pipewire: {e}"))?;
    let mut dump = spawn(Command::new("pw-dump").args(["--monitor", "--no-colors"]).stdout(Stdio::piped()))
        .map_err(|e| format!("pw-dump: {e}"))?;
    let stdout = dump.stdout.take().ok_or("pw-dump: no output")?;
    let mut follower = Follower::new(&o);
    let mut guard = (o.smart_target.is_none()).then(|| DefaultGuard::new(&o.node));
    let mut g = Graph::default();
    let stream = serde_json::Deserializer::from_reader(BufReader::new(stdout)).into_iter::<serde_json::Value>();
    for batch in stream {
        let Ok(batch) = batch else { break };
        g.update(&batch);
        if let Some((device, id)) = guard.as_mut().and_then(|d| d.next(&g)) {
            match set_default(id) {
                Ok(()) => eprintln!("predator-audio: the filter itself was chosen as the output; back to {device} (DTS stays on)"),
                Err(e) => eprintln!("predator-audio: could not make {device} the default output: {e}"),
            }
        }
        if let Some(c) = follower.next(&g) {
            let result = set_control(c.node, "Headphone", c.headphone as usize)
                .and_then(|()| set_control(c.node, "Output", index(&Output::ALL, &c.output)));
            match result {
                Ok(()) => eprintln!("predator-audio: output is {:?} ({}), headphone profile {}", c.output, c.route.name(), c.headphone),
                Err(e) => {
                    eprintln!("predator-audio: could not set the output: {e}");
                    follower.forget();
                }
            }
        }
        if let Ok(Some(status)) = pw.try_wait() {
            let _ = dump.kill();
            return Err(format!("pipewire exited: {status}"));
        }
    }
    let _ = pw.kill();
    let _ = pw.wait();
    let _ = dump.wait();
    Err("pw-dump stopped".into())
}

/// Keeps the filter itself from being the default output. It is listed among the outputs, but choosing it
/// puts no device behind it on purpose, and volume keys then change the filter's volume (in front of DTS)
/// instead of the device's. When that happens, the last device that was the default (else the one the filter
/// plays into) becomes the default again; as a smart filter, DTS stays in front of it.
pub struct DefaultGuard {
    node: String,
    last_device: Option<String>,
    asked: Option<String>,
}

impl DefaultGuard {
    pub fn new(node: &str) -> DefaultGuard {
        DefaultGuard { node: node.into(), last_device: None, asked: None }
    }

    /// The device (name, id) to make the default now, if any; each one is asked for once.
    pub fn next(&mut self, g: &Graph) -> Option<(String, u64)> {
        let d = g.default_sink()?;
        if d != self.node {
            if g.node_id(&d).is_some() {
                self.last_device = Some(d);
            }
            self.asked = None;
            return None;
        }
        let device = self
            .last_device
            .clone()
            .filter(|n| g.node_id(n).is_some())
            .or_else(|| g.linked_to(&format!("{}.output", self.node)))?;
        if self.asked.as_ref() == Some(&device) {
            return None;
        }
        let id = g.node_id(&device)?;
        self.asked = Some(device.clone());
        Some((device, id))
    }
}

/// What the filter's controls must be for the sink it stands in front of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Controls {
    pub node: u64,
    pub output: Output,
    pub route: Route,
    /// The `Headphone` control (see [`headphone_control`]).
    pub headphone: u32,
}

/// Decides when the filter's controls must change: only when the filter node, the output or its connection
/// changed (the headphone choice is read then; `predator-audio headphones set` applies it itself).
pub struct Follower {
    node: String,
    /// The sink the filter stands in front of; the default one if `None`.
    sink: Option<String>,
    applied: Option<(u64, Output, Route)>,
    headphone: fn(Output, Route) -> u32,
}

impl Follower {
    pub fn new(o: &Options) -> Follower {
        Follower::with(o, headphone_control)
    }

    /// With another source for the `Headphone` control (tests).
    pub fn with(o: &Options, headphone: fn(Output, Route) -> u32) -> Follower {
        Follower { node: o.node.clone(), sink: o.smart_target.clone(), applied: None, headphone }
    }

    pub fn next(&mut self, g: &Graph) -> Option<Controls> {
        let sink = match &self.sink {
            Some(s) => g.sink(s),
            None => g.sink(&g.sink_behind(&self.node)?),
        };
        let (output, route) = sink?;
        let want = (g.node_id(&self.node)?, output, route);
        if self.applied == Some(want) {
            return None;
        }
        self.applied = Some(want);
        Some(Controls { node: want.0, output, route, headphone: (self.headphone)(output, route) })
    }

    pub fn forget(&mut self) {
        self.applied = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn graph(filter: Option<u64>, name: &str) -> Graph {
        let mut objects = vec![
            json!({ "id": 31, "type": "PipeWire:Interface:Metadata", "props": { "metadata.name": "default" }, "info": null,
                    "metadata": [ { "subject": 0, "key": "default.audio.sink", "value": { "name": name } } ] }),
            json!({ "id": 71, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": name, "device.api": "alsa" } } }),
        ];
        if let Some(id) = filter {
            objects.push(json!({ "id": id, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": host::NODE } } }));
        }
        let mut g = Graph::default();
        g.update(&serde_json::Value::Array(objects));
        g
    }

    fn fake_profile(output: Output, route: Route) -> u32 {
        if output == Output::Headphones { 10 + route as u32 } else { 0 }
    }

    fn at(node: u64, output: Output) -> Option<(u64, Output, u32)> {
        Some((node, output, fake_profile(output, Route::Wired)))
    }

    fn short(c: Option<Controls>) -> Option<(u64, Output, u32)> {
        c.map(|c| (c.node, c.output, c.headphone))
    }

    fn with_default(g: &mut Graph, sink: &str) {
        g.update(&json!([{ "id": 31, "type": "PipeWire:Interface:Metadata", "props": { "metadata.name": "default" },
            "metadata": [ { "subject": 0, "key": "default.audio.sink", "value": { "name": sink } } ] }]));
    }

    #[test]
    fn guard_puts_the_last_device_back() {
        let mut d = DefaultGuard::new("predator_dts");
        let mut g = graph(Some(90), "bose");
        g.update(&json!([{ "id": 72, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": "speakers" } } }]));
        assert_eq!(d.next(&g), None, "a device is the default: nothing to do");
        with_default(&mut g, "predator_dts");
        assert_eq!(d.next(&g), Some(("bose".into(), 71)));
        assert_eq!(d.next(&g), None, "asked once");
        with_default(&mut g, "bose");
        assert_eq!(d.next(&g), None);
        // The last device is gone: the one the filter plays into.
        with_default(&mut g, "speakers");
        assert_eq!(d.next(&g), None);
        g.update(&json!([{ "id": 72, "info": null },
            { "id": 95, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": "predator_dts.output" } } },
            { "id": 300, "type": "PipeWire:Interface:Link", "info": { "output-node-id": 95, "input-node-id": 71 } }]));
        with_default(&mut g, "predator_dts");
        assert_eq!(d.next(&g), Some(("bose".into(), 71)));
    }

    #[test]
    fn guard_waits_while_nothing_is_known() {
        let mut d = DefaultGuard::new("predator_dts");
        let mut g = Graph::default();
        with_default(&mut g, "predator_dts");
        assert_eq!(d.next(&g), None, "no earlier device and not linked yet");
    }

    #[test]
    fn follower_applies_only_changes() {
        let mut f = Follower::with(&Options::new("/p.so".into()), fake_profile);
        assert_eq!(short(f.next(&graph(None, "spk.Speaker"))), None, "no filter yet");
        assert_eq!(short(f.next(&graph(Some(90), "spk.Speaker"))), at(90, Output::Speakers));
        assert_eq!(short(f.next(&graph(Some(90), "spk.Speaker"))), None, "nothing changed");
        assert_eq!(short(f.next(&graph(Some(90), "hp.Headphones"))), at(90, Output::Headphones));
        // The filter restarted: new node, same output, must be set again.
        assert_eq!(short(f.next(&graph(Some(95), "hp.Headphones"))), at(95, Output::Headphones));
        f.forget();
        assert_eq!(short(f.next(&graph(Some(95), "hp.Headphones"))), at(95, Output::Headphones), "retry after a failure");
    }

    #[test]
    fn follower_picks_the_profile_for_the_connection() {
        let mut f = Follower::with(&Options::new("/p.so".into()), fake_profile);
        let bt = "bluez_output.AC_BF.1";
        let mut g = graph(Some(90), bt);
        g.update(&json!([{ "id": 71, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": bt, "device.api": "bluez5", "device.form-factor": "headset" } } }]));
        let c = f.next(&g).unwrap();
        assert_eq!((c.output, c.route, c.headphone), (Output::Headphones, Route::Bluetooth, 11));
    }

    #[test]
    fn headphone_control_only_on_headphones() {
        assert_eq!(headphone_control(Output::Speakers, Route::Wired), 0);
        assert_eq!(headphone_control(Output::External, Route::Bluetooth), 0);
    }

    #[test]
    fn follower_with_a_fixed_sink_ignores_the_default() {
        let mut o = Options::new("/p.so".into());
        o.smart_target = Some("hp.Headphones".into());
        let mut f = Follower::with(&o, |_, _| 0);
        let mut g = graph(Some(90), "spk.Speaker");
        g.update(&json!([{ "id": 72, "type": "PipeWire:Interface:Node", "info": { "props": { "node.name": "hp.Headphones", "device.api": "alsa" } } }]));
        assert_eq!(short(f.next(&g)), Some((90, Output::Headphones, 0)), "Acer's tuning: nothing chosen");
    }

    #[test]
    fn index_falls_back_to_first() {
        assert_eq!(index(&Output::ALL, &Output::External), 2);
        assert_eq!(index(&[1, 2], &3), 0);
    }
}
