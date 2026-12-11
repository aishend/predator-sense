//! Acer's DPTF power policy, read from the firmware and applied the way Windows' Intel DTT applies it.
//!
//! The BIOS carries Acer's tuning in the INT3400 "data vault" (GDDV), exposed by the kernel's
//! `int3400_thermal` driver as `/sys/bus/platform/devices/INTC10A0:00/data_vault`. Two of its tables decide
//! the CPU power limits per performance mode:
//!
//! * APCT (adaptive conditions) picks a target from the OEM variable ODVP0, which the firmware sets on every
//!   mode change (Quiet 0, Balanced 1, Performance 2, Turbo 3-5 on this laptop);
//! * APAT (adaptive actions) gives each target its PL1 range, PL2 and TCC offset.
//!
//! Only these per-mode limits are applied: at startup, after resume and whenever the firmware changes ODVP
//! (it notifies INT3400, and the kernel turns that into a uevent, see [`watch`]). The passive tables (PSVT) would need the
//! EC temperature sensors read every two seconds, and every EC read is a firmware (SMM) call that stalls all
//! cores; the EC keeps cooling the laptop with its own fan curves.
//!
//! Format (as written by Intel's DPTF tools): a 0x94-byte header, `REPO`, an LZMA-alone stream; inside, a
//! header and `KEYS` followed by `u32 flags, u32 len, key, u32 type, u32 len, value` records. Values are
//! serialised ACPI packages: an integer is `4, u64`, a string `8, u64 length, bytes`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const DATA_VAULT: &str = "/sys/bus/platform/devices/INTC10A0:00/data_vault";
pub const ODVP0: &str = "/sys/bus/platform/devices/INTC10A0:00/odvp0";
/// The RAPL interface DTT drives (MMIO); the effective limit is the lower of it and the MSR one.
pub const RAPL: &str = "/sys/class/powercap/intel-rapl-mmio:0";

/// APCT condition 19: the OEM variable ODVP0. Comparison 1: equal. Condition 1: always true.
const COND_OEM0: u64 = 19;
const COND_DEFAULT: u64 = 1;
const CMP_EQUAL: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Int(u64),
    Str(String),
}

/// One APAT target: the limits Acer sets for one mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    pub id: u64,
    pub name: String,
    /// ODVP0 value that selects it (APCT).
    pub oem0: Option<u64>,
    pub pl1_max_mw: Option<u64>,
    pub pl1_min_mw: Option<u64>,
    pub pl2_mw: Option<u64>,
    pub tcc_offset: Option<u64>,
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Format(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{DATA_VAULT}: {e}"),
            Error::Format(w) => write!(f, "{DATA_VAULT}: not a DPTF data vault ({w})"),
        }
    }
}

/// The decompressed key/value store of a raw data vault.
pub fn decode(raw: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, Error> {
    let at = raw.windows(4).position(|w| w == b"REPO").ok_or(Error::Format("no REPO block"))?;
    let mut plain = Vec::new();
    lzma_rs::lzma_decompress(&mut &raw[at + 4..], &mut plain).map_err(|_| Error::Format("bad LZMA stream"))?;
    let keys = plain.windows(4).position(|w| w == b"KEYS").ok_or(Error::Format("no KEYS block"))?;
    let u32_at = |b: &[u8], i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize);
    let mut out = BTreeMap::new();
    let mut i = keys + 4;
    while i < plain.len() {
        // Records start with flags and a key length; find the next key (always an absolute path).
        let Some(klen) = u32_at(&plain, i + 4) else { break };
        if !(2..512).contains(&klen) || plain.get(i + 8) != Some(&b'/') {
            i += 1;
            continue;
        }
        let key = &plain[i + 8..i + 8 + klen];
        let Some(vlen) = u32_at(&plain, i + 12 + klen) else { break };
        let start = i + 16 + klen;
        let Some(value) = plain.get(start..start + vlen) else { return Err(Error::Format("truncated value")) };
        out.insert(String::from_utf8_lossy(key).trim_end_matches('\0').to_owned(), value.to_vec());
        i = start + vlen;
    }
    if out.is_empty() { Err(Error::Format("no keys")) } else { Ok(out) }
}

/// The items of a serialised ACPI package.
pub fn items(b: &[u8]) -> Vec<Item> {
    let mut out = Vec::new();
    let mut i = 0;
    while let (Some(t), Some(v)) = (b.get(i..i + 4), b.get(i + 4..i + 12)) {
        let v = u64::from_le_bytes(v.try_into().unwrap());
        match u32::from_le_bytes(t.try_into().unwrap()) {
            4 => {
                out.push(Item::Int(v));
                i += 12;
            }
            8 => {
                let Some(s) = b.get(i + 12..i + 12 + v as usize) else { break };
                out.push(Item::Str(String::from_utf8_lossy(s).trim_end_matches('\0').to_owned()));
                i += 12 + v as usize;
            }
            _ => break,
        }
    }
    out
}

/// An integer item; APAT writes its arguments as decimal text.
fn int(i: Option<&Item>) -> Option<u64> {
    match i {
        Some(Item::Int(v)) => Some(*v),
        Some(Item::Str(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Targets from APAT (`revision, {target, name, participant, domain, code, argument}*`) and the ODVP0 value
/// APCT (`revision, {target, count, {condition, device, domain, comparison, argument[, operation]}*count}*`)
/// selects each with.
pub fn targets(store: &BTreeMap<String, Vec<u8>>) -> Result<Vec<Target>, Error> {
    let apat = items(store.get("/shared/export/apat").ok_or(Error::Format("no APAT"))?);
    let apct = items(store.get("/shared/export/apct").ok_or(Error::Format("no APCT"))?);
    let mut by_id: BTreeMap<u64, Target> = BTreeMap::new();
    for row in apat.get(1..).unwrap_or_default().as_chunks::<6>().0 {
        let (Some(id), Item::Str(name), Item::Str(code)) = (int(row.first()), &row[1], &row[4]) else { continue };
        let t = by_id.entry(id).or_insert_with(|| Target { id, name: name.clone(), ..Target::default() });
        let v = int(row.get(5));
        match code.as_str() {
            "PL1MAX" => t.pl1_max_mw = v,
            "PL1MIN" => t.pl1_min_mw = v,
            "PL2PowerLimit" => t.pl2_mw = v,
            "TccOffset" => t.tcc_offset = v,
            _ => {}
        }
    }
    let mut i = 1;
    while let (Some(id), Some(n)) = (int(apct.get(i)), int(apct.get(i + 1)).map(|n| n as usize)) {
        // Each condition is `condition, device, domain, comparison, argument`, and all but the last are
        // followed by the operation joining it to the next.
        let len = (5 * n + n.saturating_sub(1)).max(1);
        let conds = apct.get(i + 2..i + 2 + len).ok_or(Error::Format("truncated APCT"))?;
        let mut oem0 = None;
        let mut only_oem0 = true;
        for c in (0..n).map(|k| &conds[6 * k..6 * k + 5]) {
            match (int(c.first()), int(c.get(3)), int(c.get(4))) {
                (Some(COND_OEM0), Some(CMP_EQUAL), Some(v)) => oem0 = Some(v),
                (Some(COND_DEFAULT), ..) => {}
                _ => only_oem0 = false,
            }
        }
        if let (Some(t), true) = (by_id.get_mut(&id), only_oem0) {
            t.oem0 = oem0;
        }
        i += 2 + len;
    }
    Ok(by_id.into_values().collect())
}

/// Acer's targets from the firmware of this laptop.
pub fn load() -> Result<Vec<Target>, Error> {
    targets(&decode(&std::fs::read(DATA_VAULT).map_err(Error::Io)?)?)
}

/// The target the firmware's current ODVP0 selects.
pub fn current(targets: &[Target]) -> Option<&Target> {
    let oem0 = std::fs::read_to_string(ODVP0).ok()?.trim().parse::<u64>().ok()?;
    targets.iter().find(|t| t.oem0 == Some(oem0))
}

/// Where the limits are set: the RAPL (MMIO) power zone and the thermal cooling devices.
pub struct Sysfs {
    pub rapl: PathBuf,
    pub thermal: PathBuf,
}

impl Sysfs {
    pub fn real() -> Sysfs {
        Sysfs { rapl: RAPL.into(), thermal: "/sys/class/thermal".into() }
    }

    /// What is set now: PL1 and PL2 in mW, and the TCC offset.
    pub fn applied(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        let uw = |c: &str| std::fs::read_to_string(self.rapl.join(c)).ok()?.trim().parse::<u64>().ok().map(|v| v / 1000);
        let tcc = self.tcc_device().and_then(|d| std::fs::read_to_string(d.join("cur_state")).ok()?.trim().parse().ok());
        (uw("constraint_0_power_limit_uw"), uw("constraint_1_power_limit_uw"), tcc)
    }

    fn tcc_device(&self) -> Option<PathBuf> {
        let mut devices: Vec<PathBuf> = std::fs::read_dir(&self.thermal).ok()?.flatten().map(|e| e.path()).collect();
        devices.sort();
        devices.into_iter().find(|p| std::fs::read_to_string(p.join("type")).is_ok_and(|t| t.trim() == "TCC Offset"))
    }

    /// Set `t`'s limits (root). Writes only what differs, and reports what it changed.
    pub fn apply(&self, t: &Target) -> Vec<String> {
        let mut done = Vec::new();
        let (pl1, pl2, tcc) = self.applied();
        let mut set = |path: &Path, want: u64, now: Option<u64>, what: &str, value: String| {
            if now != Some(want) && std::fs::write(path, value).is_ok() {
                done.push(format!("{what} {want}"));
            }
        };
        if let Some(w) = t.pl1_max_mw {
            set(&self.rapl.join("constraint_0_power_limit_uw"), w, pl1, "PL1 mW", (w * 1000).to_string());
        }
        if let Some(w) = t.pl2_mw {
            set(&self.rapl.join("constraint_1_power_limit_uw"), w, pl2, "PL2 mW", (w * 1000).to_string());
        }
        if let (Some(o), Some(d)) = (t.tcc_offset, self.tcc_device()) {
            set(&d.join("cur_state"), o, tcc, "TCC offset", o.to_string());
        }
        done
    }
}

/// What is set now on this laptop (see [`Sysfs::applied`]).
pub fn applied() -> (Option<u64>, Option<u64>, Option<u64>) {
    Sysfs::real().applied()
}

/// Set `t`'s limits on this laptop (see [`Sysfs::apply`]).
pub fn apply(t: &Target) -> Vec<String> {
    Sysfs::real().apply(t)
}

/// Whether a kernel uevent is the INT3400 "power capability changed" event the firmware raises with every
/// ODVP change (`NAME=INT3400 Thermal`, `EVENT=6`, `THERMAL_DEVICE_POWER_CAPABILITY_CHANGED`).
pub fn is_odvp_event(msg: &[u8]) -> bool {
    let mut fields = msg.split(|&b| b == 0);
    let (mut name, mut event) = (false, false);
    for f in &mut fields {
        name |= f == b"NAME=INT3400 Thermal";
        event |= f == b"EVENT=6";
    }
    name && event
}

/// Call `f` on every ODVP change, from the kernel's uevent socket (blocks; event-driven, nothing polled).
pub fn watch(mut f: impl FnMut()) -> std::io::Result<()> {
    // SAFETY: plain socket calls on a socket owned here; `addr` and `buf` outlive them.
    unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = 1; // kernel events
        if libc::bind(fd, (&raw const addr).cast(), std::mem::size_of::<libc::sockaddr_nl>() as u32) < 0 {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        let mut buf = vec![0u8; 8192];
        loop {
            let n = libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0);
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                libc::close(fd);
                return Err(e);
            }
            if is_odvp_event(&buf[..n as usize]) {
                f();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(v: u64) -> Vec<u8> {
        [4u32.to_le_bytes().as_slice(), &v.to_le_bytes()].concat()
    }
    fn str(s: &str) -> Vec<u8> {
        let b = [s.as_bytes(), b"\0"].concat();
        [8u32.to_le_bytes().as_slice(), &(b.len() as u64).to_le_bytes(), &b].concat()
    }

    fn store() -> BTreeMap<String, Vec<u8>> {
        let mut apat = int(2);
        for (id, name, code, v) in [(7, "Quiet", "PL1MAX", 55000), (7, "Quiet", "TccOffset", 8u64), (8, "Default", "PL1MAX", 85000)] {
            // Arguments are text in Acer's table.
            apat.extend([int(id), str(name), str("\\_SB_.PC00.TCPU"), int(9), str(code), str(&v.to_string())].concat());
        }
        apat.extend([int(8), str("Default"), str("\\_SB_.IETM"), int(14), str("PSVT"), str("x6_default")].concat());
        let mut apct = int(2);
        for (id, oem0) in [(7, 0), (8, 1)] {
            // Two conditions: ODVP0 == oem0, then a filler "default" one (no operation after the last).
            apct.extend([int(id), int(2), int(19), str("\\_SB_.IETM"), int(14), int(1), int(oem0), int(1)].concat());
            apct.extend([int(1), str("1"), int(1), int(1), int(1)].concat());
        }
        BTreeMap::from([("/shared/export/apat".into(), apat), ("/shared/export/apct".into(), apct)])
    }

    #[test]
    fn targets_from_apat_and_apct() {
        let t = targets(&store()).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0], Target { id: 7, name: "Quiet".into(), oem0: Some(0), pl1_max_mw: Some(55000), tcc_offset: Some(8), ..Target::default() });
        assert_eq!((t[1].oem0, t[1].pl1_max_mw, t[1].tcc_offset), (Some(1), Some(85000), None));
    }

    #[test]
    fn items_stop_at_garbage() {
        assert_eq!(items(&[int(5), str("ab"), vec![9, 9]].concat()), vec![Item::Int(5), Item::Str("ab".into())]);
        assert_eq!(items(&[]), vec![]);
    }

    #[test]
    fn odvp_event() {
        let ev = b"change@/devices/virtual/thermal/thermal_zone2\0ACTION=change\0NAME=INT3400 Thermal\0TEMP=20000\0EVENT=6\0";
        assert!(is_odvp_event(ev));
        assert!(!is_odvp_event(b"change@/x\0NAME=INT3400 Thermal\0EVENT=1\0"), "another thermal event");
        assert!(!is_odvp_event(b"change@/x\0NAME=SEN2\0EVENT=6\0"), "another zone");
    }

    #[test]
    fn decode_rejects_other_data() {
        assert!(matches!(decode(b"nothing here"), Err(Error::Format("no REPO block"))));
        assert!(matches!(decode(b"REPOxxxx"), Err(Error::Format("bad LZMA stream"))));
    }

    /// This laptop's firmware (skipped elsewhere): every mode the firmware can select has Acer's limits.
    /// A fake sysfs: RAPL files and a few cooling devices, one of them the TCC offset.
    fn fake_sysfs(name: &str) -> Sysfs {
        let root = std::env::temp_dir().join(format!("predator-dptf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s = Sysfs { rapl: root.join("rapl"), thermal: root.join("thermal") };
        std::fs::create_dir_all(&s.rapl).unwrap();
        std::fs::write(s.rapl.join("constraint_0_power_limit_uw"), "115000000\n").unwrap();
        std::fs::write(s.rapl.join("constraint_1_power_limit_uw"), "157000000\n").unwrap();
        for (dev, kind) in [("cooling_device0", "Processor"), ("cooling_device7", "TCC Offset"), ("cooling_device9", "Fan")] {
            let d = s.thermal.join(dev);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("type"), format!("{kind}\n")).unwrap();
            std::fs::write(d.join("cur_state"), "0\n").unwrap();
        }
        s
    }

    fn target(pl1: u64, pl2: u64, tcc: u64) -> Target {
        Target { id: 1, name: "T".into(), oem0: Some(0), pl1_max_mw: Some(pl1), pl1_min_mw: None, pl2_mw: Some(pl2), tcc_offset: Some(tcc) }
    }

    #[test]
    fn apply_writes_only_what_differs() {
        let s = fake_sysfs("apply");
        assert_eq!(s.applied(), (Some(115000), Some(157000), Some(0)));
        // Quiet: PL1 and TCC change, PL2 is already right.
        assert_eq!(s.apply(&target(55000, 157000, 8)), ["PL1 mW 55000", "TCC offset 8"]);
        assert_eq!(s.applied(), (Some(55000), Some(157000), Some(8)));
        assert_eq!(std::fs::read_to_string(s.rapl.join("constraint_0_power_limit_uw")).unwrap(), "55000000");
        assert_eq!(std::fs::read_to_string(s.thermal.join("cooling_device0/cur_state")).unwrap(), "0\n", "other devices untouched");
        // Again: nothing to do.
        assert!(s.apply(&target(55000, 157000, 8)).is_empty());
        // Turbo.
        assert_eq!(s.apply(&target(115000, 157000, 0)), ["PL1 mW 115000", "TCC offset 0"]);
        let _ = std::fs::remove_dir_all(s.rapl.parent().unwrap());
    }

    #[test]
    fn apply_without_tcc_device_or_limits() {
        let s = fake_sysfs("partial");
        std::fs::remove_dir_all(s.thermal.join("cooling_device7")).unwrap();
        assert_eq!(s.applied().2, None);
        let t = Target { pl2_mw: None, ..target(85000, 0, 8) };
        assert_eq!(s.apply(&t), ["PL1 mW 85000"], "no PL2 in the target, no TCC device");
        let none = Sysfs { rapl: "/nonexistent".into(), thermal: "/nonexistent".into() };
        assert_eq!(none.applied(), (None, None, None));
        assert!(none.apply(&target(1, 2, 3)).is_empty(), "nothing writable: nothing reported");
        let _ = std::fs::remove_dir_all(s.rapl.parent().unwrap());
    }

    #[test]
    fn errors_name_the_data_vault() {
        assert!(Error::Format("x").to_string().contains("not a DPTF data vault (x)"));
        assert!(Error::Io(std::io::Error::other("denied")).to_string().contains("denied"));
    }

    #[test]
    fn this_laptops_firmware() {
        let Ok(raw) = std::fs::read(DATA_VAULT) else { return };
        let t = targets(&decode(&raw).unwrap()).unwrap();
        let by_oem0 = |v| t.iter().find(|t| t.oem0 == Some(v)).unwrap();
        assert_eq!(by_oem0(0).pl1_max_mw, Some(55000), "Quiet");
        assert_eq!(by_oem0(1).pl1_max_mw, Some(85000), "Balanced");
        assert_eq!(by_oem0(2).pl1_max_mw, Some(95000), "Performance");
        assert_eq!(by_oem0(3).pl1_max_mw, Some(115000), "Turbo");
        assert!(t.iter().all(|t| t.pl2_mw == Some(157000) && t.tcc_offset.is_some()));
        assert!(current(&t).is_some(), "the firmware's ODVP0 selects one");
    }
}
