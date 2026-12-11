//! predator-sensed: root service for the Acer Predator PHN16-72.
//! System-bus API org.predatorsense.Daemon1; reads are open, changes need the
//! polkit action org.predatorsense.control. `--simulate` fakes the firmware on the session bus.

mod daemon;
mod dptf;
mod gpu;
mod hw;
mod power;
mod wmi;

use daemon::{Daemon, Fan, Light};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::Duration};
use zbus::{Connection, fdo, interface, message::Header, object_server::SignalEmitter, zvariant::Value};

const NAME: &str = "org.predatorsense.Daemon";
const PATH: &str = "/org/predatorsense/Daemon";

struct Bus {
    d: Arc<Mutex<Daemon>>,
    auth: bool,
}

fn parse<T: serde::de::DeserializeOwned>(j: &str) -> fdo::Result<T> {
    serde_json::from_str(j).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))
}

/// Who sent a request, for the journal: "predator-sense[1234]", from the sender's process.
async fn caller(c: &Connection, h: &Header<'_>) -> String {
    let Some(sender) = h.sender() else { return "?".into() };
    let pid = match fdo::DBusProxy::new(c).await {
        Ok(p) => p.get_connection_unix_process_id(sender.clone().into()).await.ok(),
        Err(_) => None,
    };
    match pid {
        Some(pid) => {
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            format!("{}[{pid}]", comm.trim())
        }
        None => sender.to_string(),
    }
}

impl Bus {
    /// Check that the sender may change settings; gives who it is, for the journal.
    async fn check(&self, c: &Connection, h: &Header<'_>) -> fdo::Result<String> {
        let who = caller(c, h).await;
        if !self.auth {
            return Ok(who);
        }
        let sender = h.sender().ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?;
        if fdo::DBusProxy::new(c).await?.get_connection_unix_user(sender.clone().into()).await? == 0 {
            return Ok(who); // root, e.g. sudo predatorctl
        }
        let subject = ("system-bus-name", HashMap::from([("name", Value::from(sender.as_str()))]));
        let reply = c
            .call_method(
                Some("org.freedesktop.PolicyKit1"),
                "/org/freedesktop/PolicyKit1/Authority",
                Some("org.freedesktop.PolicyKit1.Authority"),
                "CheckAuthorization",
                &(subject, "org.predatorsense.control", HashMap::<&str, &str>::new(), 1u32, ""),
            )
            .await?;
        let (ok, _, _): (bool, bool, HashMap<String, String>) = reply.body().deserialize()?;
        if ok {
            Ok(who)
        } else {
            eprintln!("request from {who} refused: not authorized by polkit");
            Err(fdo::Error::AccessDenied("not authorized".into()))
        }
    }

    /// Carry out a request, with one journal line: what, who asked, and how it went.
    fn run(&self, who: &str, what: &str, f: impl FnOnce(&mut Daemon) -> daemon::R) -> fdo::Result<()> {
        let r = f(&mut self.d.lock().unwrap());
        match &r {
            Ok(()) => eprintln!("request {what} from {who}: done"),
            Err(e) => eprintln!("request {what} from {who}: failed: {e}"),
        }
        r.map_err(fdo::Error::Failed)
    }
}

#[interface(name = "org.predatorsense.Daemon1")]
impl Bus {
    fn get_info(&self) -> String {
        self.d.lock().unwrap().info().to_string()
    }
    fn get_state(&self) -> String {
        self.d.lock().unwrap().state().to_string()
    }
    fn get_sensors(&self) -> String {
        self.d.lock().unwrap().sensors().to_string()
    }
    /// Power source and screen Hz settings, with no firmware call (for the agent).
    fn get_power(&self) -> String {
        self.d.lock().unwrap().power_info().to_string()
    }
    /// CPU and GPU temperatures only, with no firmware call (for the alerts agent).
    fn get_temps(&self) -> String {
        let [cpu, gpu] = self.d.lock().unwrap().temps();
        serde_json::json!({ "cpu_temp": cpu, "gpu_temp": gpu }).to_string()
    }
    async fn set_mode(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8) -> fdo::Result<()> {
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetMode {mode}"), |d| d.set_mode(mode))
    }
    async fn set_charger_mode(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8) -> fdo::Result<()> {
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetChargerMode {mode}"), |d| d.set_policy(true, mode))
    }
    async fn set_battery_mode(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8) -> fdo::Result<()> {
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetBatteryMode {mode}"), |d| d.set_policy(false, mode))
    }
    /// Settings of one mode (`mode`), applied at once when it is the current mode.
    async fn set_fan(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8, json: &str) -> fdo::Result<()> {
        let f: Fan = parse(json)?;
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetFan mode {mode} {json}"), |d| d.set_fan(mode, f))
    }
    async fn set_light(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8, json: &str) -> fdo::Result<()> {
        let l: Light = parse(json)?;
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetLight mode {mode} {json}"), |d| d.set_light(mode, l, false))
    }
    async fn set_rear(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, mode: u8, json: &str) -> fdo::Result<()> {
        let l: Light = parse(json)?;
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetRear mode {mode} {json}"), |d| d.set_light(mode, l, true))
    }
    async fn set_option(&self, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>, key: &str, json: &str) -> fdo::Result<()> {
        let v: serde_json::Value = parse(json)?;
        let who = self.check(c, &h).await?;
        self.run(&who, &format!("SetOption {key} {json}"), |d| d.set_option(key, &v))
    }
    #[zbus(signal)]
    async fn state_changed(e: &SignalEmitter<'_>, state: &str) -> zbus::Result<()>;
}

/// Stop cleanly on SIGTERM/SIGINT (systemd stop, Ctrl-C): a normal exit, with a line in the journal. The
/// signals are blocked here, before any thread starts, so only the waiting thread receives them.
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
            eprintln!("predator-sensed: stopping (signal {sig})");
            std::process::exit(0);
        });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    exit_on_signal();
    let sim = std::env::args().any(|a| a == "--simulate");
    eprintln!("predator-sensed {} starting{}", env!("CARGO_PKG_VERSION"), if sim { " (simulated firmware)" } else { "" });
    let d = Daemon::new(sim).map_err(|e| format!("/dev/predator-wmi: {e} (is the predator_wmi module loaded?)"))?;
    let d = Arc::new(Mutex::new(d));
    let builder = if sim { zbus::blocking::connection::Builder::session()? } else { zbus::blocking::connection::Builder::system()? };
    let conn = builder.name(NAME)?.serve_at(PATH, Bus { d: d.clone(), auth: !sim })?.build()?;

    // Restore everything after resume, like PSSdk.ServiceResume (the EC forgets fan/lighting state).
    let (d2, c2) = (d.clone(), conn.clone());
    std::thread::spawn(move || {
        let Ok(p) = zbus::blocking::Proxy::new(&c2, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager") else { return };
        let Ok(signals) = p.receive_signal("PrepareForSleep") else { return };
        for m in signals {
            if matches!(m.body().deserialize::<bool>(), Ok(false)) {
                std::thread::sleep(Duration::from_secs(2));
                d2.lock().unwrap().restore("resume");
            }
        }
    });

    // Acer's power limits follow the firmware's ODVP changes (mode key, app, plug/unplug).
    if !sim {
        let d4 = d.clone();
        std::thread::spawn(move || {
            if let Err(e) = dptf::watch(|| d4.lock().unwrap().apply_dptf()) {
                eprintln!("dptf: cannot watch kernel events: {e}");
            }
        });
    }

    // Power profile picked in Noctalia (power-profiles-daemon) -> matching mode.
    if !sim {
        let d3 = d.clone();
        std::thread::spawn(move || {
            if let Ok(bus) = zbus::blocking::Connection::system() {
                power::watch_ppd(&bus, || d3.lock().unwrap().sync_ppd(), |p| d3.lock().unwrap().ppd_changed(p));
            }
        });
    }

    let iface = conn.object_server().interface::<_, Bus>(PATH)?;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let changed = {
            let mut d = d.lock().unwrap();
            d.poll();
            std::mem::take(&mut d.dirty).then(|| d.state().to_string())
        };
        if let Some(s) = changed {
            let _ = zbus::block_on(Bus::state_changed(iface.signal_emitter(), &s));
        }
    }
}
