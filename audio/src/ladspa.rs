//! LADSPA plugin "predator_dts" for PipeWire's filter-chain: stereo in, stereo out, DTS on the way.
//!
//! Control ports pick Acer's sound mode and the kind of output. Chains are built on a worker thread (loading
//! tuning files is file I/O); the audio thread only ever `try_lock`s, never waits. A new chain is warmed up
//! next to what plays now, then cross-faded in (see [`WARMUP`]). Until the first chain is ready, or if Acer's
//! files are missing, audio passes through unchanged.

use crate::{
    chain::Chain,
    dts_dir,
    engine::Library,
    oem::{Config, Output, Sound},
};
use std::{
    ffi::{c_char, c_int, c_ulong, c_void},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

pub const LABEL: &str = "predator_dts";
const UNIQUE_ID: c_ulong = 0x5044_5453; // "PDTS"

pub const IN_L: usize = 0;
pub const IN_R: usize = 1;
pub const OUT_L: usize = 2;
pub const OUT_R: usize = 3;
pub const MODE: usize = 4;
pub const OUTPUT: usize = 5;
pub const LATENCY: usize = 6;
/// DTS headphone profile number (see [`crate::headphones`]); 0: Acer's own headphone tuning.
pub const HEADPHONE: usize = 7;
const PORTS: usize = 8;

// LADSPA port and hint flags.
const PORT_INPUT: c_int = 0x1;
const PORT_OUTPUT: c_int = 0x2;
const PORT_CONTROL: c_int = 0x4;
const PORT_AUDIO: c_int = 0x8;
const HINT_BOUNDED_BELOW: c_int = 0x1;
const HINT_BOUNDED_ABOVE: c_int = 0x2;
const HINT_INTEGER: c_int = 0x20;
const HINT_DEFAULT_MINIMUM: c_int = 0x40;
const HINT_DEFAULT_1: c_int = 0x240;

#[repr(C)]
pub struct PortRangeHint {
    hint: c_int,
    lower: f32,
    upper: f32,
}

#[repr(C)]
pub struct Descriptor {
    unique_id: c_ulong,
    label: *const c_char,
    properties: c_int,
    name: *const c_char,
    maker: *const c_char,
    copyright: *const c_char,
    port_count: c_ulong,
    port_descriptors: *const c_int,
    port_names: *const *const c_char,
    port_range_hints: *const PortRangeHint,
    implementation_data: *mut c_void,
    instantiate: unsafe extern "C" fn(*const Descriptor, c_ulong) -> *mut c_void,
    connect_port: unsafe extern "C" fn(*mut c_void, c_ulong, *mut f32),
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: unsafe extern "C" fn(*mut c_void, c_ulong),
    run_adding: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
    set_run_adding_gain: Option<unsafe extern "C" fn(*mut c_void, f32)>,
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: unsafe extern "C" fn(*mut c_void),
}

// SAFETY: the descriptor is immutable static data.
unsafe impl Sync for Descriptor {}

struct Ptrs<const N: usize>([*const c_char; N]);
// SAFETY: pointers to static C strings.
unsafe impl<const N: usize> Sync for Ptrs<N> {}

static PORT_DESCRIPTORS: [c_int; PORTS] = [
    PORT_INPUT | PORT_AUDIO,
    PORT_INPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
    PORT_OUTPUT | PORT_AUDIO,
    PORT_INPUT | PORT_CONTROL,
    PORT_INPUT | PORT_CONTROL,
    PORT_OUTPUT | PORT_CONTROL,
    PORT_INPUT | PORT_CONTROL,
];
static PORT_NAMES: Ptrs<PORTS> = Ptrs([
    c"In L".as_ptr(),
    c"In R".as_ptr(),
    c"Out L".as_ptr(),
    c"Out R".as_ptr(),
    c"Mode".as_ptr(),
    c"Output".as_ptr(),
    c"Latency".as_ptr(),
    c"Headphone".as_ptr(),
]);
const BOUNDED_INT: c_int = HINT_BOUNDED_BELOW | HINT_BOUNDED_ABOVE | HINT_INTEGER;
static PORT_HINTS: [PortRangeHint; PORTS] = [
    PortRangeHint { hint: 0, lower: 0.0, upper: 0.0 },
    PortRangeHint { hint: 0, lower: 0.0, upper: 0.0 },
    PortRangeHint { hint: 0, lower: 0.0, upper: 0.0 },
    PortRangeHint { hint: 0, lower: 0.0, upper: 0.0 },
    // Mode: index into `Sound::ALL`, Music by default.
    PortRangeHint { hint: BOUNDED_INT | HINT_DEFAULT_1, lower: 0.0, upper: 7.0 },
    // Output: index into `Output::ALL`, the speakers by default.
    PortRangeHint { hint: BOUNDED_INT | HINT_DEFAULT_MINIMUM, lower: 0.0, upper: 2.0 },
    PortRangeHint { hint: 0, lower: 0.0, upper: 0.0 },
    // Headphone: profile number, none by default.
    PortRangeHint { hint: BOUNDED_INT | HINT_DEFAULT_MINIMUM, lower: 0.0, upper: 65535.0 },
];

static DESCRIPTOR: Descriptor = Descriptor {
    unique_id: UNIQUE_ID,
    label: c"predator_dts".as_ptr(),
    properties: 0,
    name: c"DTS:X Ultra (Acer Predator PHN16-72)".as_ptr(),
    maker: c"predator-sense".as_ptr(),
    copyright: c"GPL-2.0-or-later (plugin); the DTS engine and tuning are Acer's".as_ptr(),
    port_count: PORTS as c_ulong,
    port_descriptors: PORT_DESCRIPTORS.as_ptr(),
    port_names: PORT_NAMES.0.as_ptr(),
    port_range_hints: PORT_HINTS.as_ptr(),
    implementation_data: std::ptr::null_mut(),
    instantiate,
    connect_port,
    activate: Some(activate),
    run,
    run_adding: None,
    set_run_adding_gain: None,
    deactivate: None,
    cleanup,
};

/// The LADSPA entry point.
///
/// # Safety
/// Called by LADSPA hosts; returns a pointer to static data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ladspa_descriptor(index: c_ulong) -> *const Descriptor {
    if index == 0 { &DESCRIPTOR } else { std::ptr::null() }
}

/// What the audio thread asks the worker for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Want {
    sound: Sound,
    output: Output,
    /// Headphone profile; always 0 off headphones, so other outputs are not rebuilt when it changes.
    headphone: u32,
}

impl Want {
    fn new(sound: Sound, output: Output, headphone: f32) -> Want {
        let headphone = if output == Output::Headphones { headphone.round().clamp(0.0, 65535.0) as u32 } else { 0 };
        Want { sound, output, headphone }
    }
}

#[derive(Default)]
struct Shared {
    /// Latest request; the worker builds the chain for it.
    want: Option<Want>,
    /// Built chain waiting for the audio thread.
    ready: Option<Chain>,
    /// Chains the audio thread is done with, freed by the worker.
    retired: Vec<Chain>,
    stop: bool,
}

struct Worker {
    shared: Mutex<Shared>,
    wake: Condvar,
    /// Blocks the engine failed on (the audio thread passes those through); the worker reports them.
    errors: AtomicU32,
}

/// A new chain starts with its input faded in over `RAMP` frames (an abrupt start makes the engine ring), runs
/// next to the old one for `WARMUP` frames (its delay line full and its transients and adaptive gains
/// settled: they last up to ~3400 frames), then takes over in a `FADE`-frame cross-fade, whatever the block
/// size. About 190 ms from the chain being ready to it being heard alone.
const RAMP: usize = 1024;
const WARMUP: usize = 8192;
const FADE: usize = 1024;

/// A chain on its way in, and how many frames it has been fed.
struct Incoming {
    chain: Chain,
    fed: usize,
}

pub struct Plugin {
    rate: u32,
    ports: [*mut f32; PORTS],
    worker: Arc<Worker>,
    thread: Option<std::thread::JoinHandle<()>>,
    asked: Option<Want>,
    current: Option<Chain>,
    next: Option<Incoming>,
    /// Chains waiting to go back to the worker when its lock is free.
    to_retire: Vec<Chain>,
    /// Copies of the inputs (the host may pass the same buffer as input and output), the new chain's faded-in
    /// input and its output.
    scratch: [Vec<f32>; 6],
}

fn sound_at(v: f32) -> Sound {
    Sound::ALL[(v.round().max(0.0) as usize).min(Sound::ALL.len() - 1)]
}

fn output_at(v: f32) -> Output {
    Output::ALL[(v.round().max(0.0) as usize).min(Output::ALL.len() - 1)]
}

impl Plugin {
    pub fn new(rate: u32) -> Plugin {
        let worker = Arc::new(Worker { shared: Mutex::new(Shared::default()), wake: Condvar::new(), errors: AtomicU32::new(0) });
        let w = worker.clone();
        let thread = std::thread::Builder::new().name("dts-worker".into()).spawn(move || work(&w, rate)).ok();
        Plugin {
            rate,
            ports: [std::ptr::null_mut(); PORTS],
            worker,
            thread,
            asked: None,
            current: None,
            next: None,
            to_retire: Vec::new(),
            scratch: Default::default(),
        }
    }

    /// The sound mode and output now playing; `None` while audio passes through.
    pub fn active(&self) -> Option<(Sound, Output)> {
        self.current.as_ref().map(|c| (c.sound, c.output))
    }

    /// The headphone profile now playing (0: Acer's own tuning); `None` while audio passes through.
    pub fn active_profile(&self) -> Option<u32> {
        self.current.as_ref().map(|c| c.profile)
    }

    /// Process `n` frames with the ports as connected.
    ///
    /// # Safety
    /// All ports must be connected to buffers of at least `n` frames (controls: one value).
    pub unsafe fn run(&mut self, n: usize) {
        let p = self.ports;
        // Latency (an output) and Headphone (newer than the other controls) may be left unconnected.
        if p.iter().enumerate().any(|(i, x)| x.is_null() && i != LATENCY && i != HEADPHONE) {
            return;
        }
        // SAFETY: the host connected every port to a buffer of at least `n` frames; inputs and outputs may
        // alias, so the inputs are copied before any output is written.
        let (want, l, r, ol, or) = unsafe {
            let headphone = if p[HEADPHONE].is_null() { 0.0 } else { *p[HEADPHONE] };
            let want = Want::new(sound_at(*p[MODE]), output_at(*p[OUTPUT]), headphone);
            (want, std::slice::from_raw_parts(p[IN_L], n), std::slice::from_raw_parts(p[IN_R], n), p[OUT_L], p[OUT_R])
        };
        self.exchange(want);

        let mut scratch = std::mem::take(&mut self.scratch);
        for b in &mut scratch {
            if b.len() < n {
                b.resize(n, 0.0);
            }
        }
        let [sl, sr, fl, fr, nl, nr] = &mut scratch;
        let (inl, inr, fl, fr, nl, nr) = (&mut sl[..n], &mut sr[..n], &mut fl[..n], &mut fr[..n], &mut nl[..n], &mut nr[..n]);
        inl.copy_from_slice(l);
        inr.copy_from_slice(r);
        // SAFETY: as above; the inputs are no longer used directly.
        let (ol, or) = unsafe { (std::slice::from_raw_parts_mut(ol, n), std::slice::from_raw_parts_mut(or, n)) };

        let processed = match &mut self.current {
            Some(c) => c.process(inl, inr, ol, or).is_ok() || self.failed(),
            None => false,
        };
        if !processed {
            ol.copy_from_slice(inl);
            or.copy_from_slice(inr);
        }
        if let Some(mut inc) = self.next.take() {
            for i in 0..n {
                let g = ((inc.fed + i) as f32 / RAMP as f32).min(1.0);
                fl[i] = inl[i] * g;
                fr[i] = inr[i] * g;
            }
            if inc.chain.process(fl, fr, nl, nr).is_err() {
                self.failed();
                self.to_retire.push(inc.chain);
            } else {
                for i in 0..n {
                    let k = inc.fed + i;
                    if k >= WARMUP {
                        let t = ((k - WARMUP + 1) as f32 / FADE as f32).min(1.0);
                        ol[i] = ol[i] * (1.0 - t) + nl[i] * t;
                        or[i] = or[i] * (1.0 - t) + nr[i] * t;
                    }
                }
                inc.fed += n;
                if inc.fed >= WARMUP + FADE {
                    if let Some(old) = self.current.replace(inc.chain) {
                        self.to_retire.push(old);
                    }
                } else {
                    self.next = Some(inc);
                }
            }
        }
        self.scratch = scratch;
        if !p[LATENCY].is_null() {
            let lat = self.current.as_ref().map_or(0, Chain::latency);
            // SAFETY: a connected control output holds one value.
            unsafe { *p[LATENCY] = lat as f32 };
        }
    }

    /// Count a block the engine failed on; wakes the worker to report the first. Returns false.
    fn failed(&self) -> bool {
        if self.worker.errors.fetch_add(1, Ordering::Relaxed) == 0 {
            self.worker.wake.notify_one();
        }
        false
    }

    /// Ask for the chain `want`, pick up a built one and hand back old ones: never blocking.
    fn exchange(&mut self, want: Want) {
        let changed = self.asked != Some(want);
        let can_take = self.next.is_none();
        if !changed && self.to_retire.is_empty() && !can_take {
            return;
        }
        let Ok(mut s) = self.worker.shared.try_lock() else { return };
        if changed {
            // A chain still warming up for the previous request is no use any more.
            if let Some(stale) = self.next.take() {
                self.to_retire.push(stale.chain);
            }
            s.want = Some(want);
            self.asked = Some(want);
            self.worker.wake.notify_one();
        }
        if self.next.is_none()
            && let Some(c) = s.ready.take()
        {
            if Some(Want { sound: c.sound, output: c.output, headphone: c.profile }) == self.asked && c.rate == self.rate {
                // Faded in from whatever plays now: another chain, or the unprocessed audio.
                self.next = Some(Incoming { chain: c, fed: 0 });
            } else {
                s.retired.push(c);
            }
        }
        if !self.to_retire.is_empty() {
            s.retired.append(&mut self.to_retire);
            self.worker.wake.notify_one();
        }
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        if let Ok(mut s) = self.worker.shared.lock() {
            s.stop = true;
        }
        self.worker.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The worker: builds requested chains, frees retired ones.
fn work(w: &Worker, rate: u32) {
    let dir = dts_dir();
    let setup = Library::load(&dir).map_err(|e| e.to_string()).and_then(|lib| {
        Config::load(&dir).map(|cfg| (lib, cfg)).map_err(|e| e.to_string())
    });
    if let Err(e) = &setup {
        eprintln!("predator_dts: DTS off, audio passes through: {e} (run `predator-audio setup`)");
    }
    let mut built: Option<Want> = None;
    let mut reported = 0;
    loop {
        let (want, retired) = {
            let mut s = w.shared.lock().unwrap_or_else(|e| e.into_inner());
            while !s.stop
                && s.retired.is_empty()
                && (s.want.is_none() || s.want == built)
                && w.errors.load(Ordering::Relaxed) == reported
            {
                s = w.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.stop {
                return;
            }
            (s.want.filter(|x| Some(*x) != built), std::mem::take(&mut s.retired))
        };
        drop(retired);
        let errors = w.errors.load(Ordering::Relaxed);
        if errors != reported {
            if reported == 0 {
                eprintln!("predator_dts: the DTS engine failed on a block; such blocks pass through unprocessed");
            }
            reported = errors;
        }
        let (Some(want), Ok((lib, cfg))) = (want, &setup) else { continue };
        built = Some(want);
        let blob = (want.headphone > 0).then(|| crate::headphones::blob_name(want.headphone, rate));
        match Chain::with_headphone(*lib, cfg, want.sound, want.output, rate, blob.as_deref()) {
            Ok(mut c) => {
                c.profile = want.headphone;
                eprintln!(
                    "predator_dts: {:?} on {:?} (headphone profile {}) ready, {} frames of delay",
                    want.sound,
                    want.output,
                    want.headphone,
                    c.latency()
                );
                let mut s = w.shared.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(stale) = s.ready.replace(c) {
                    s.retired.push(stale);
                }
            }
            Err(e) => eprintln!("predator_dts: {:?} on {:?} (headphone profile {}): {e}", want.sound, want.output, want.headphone),
        }
    }
}

unsafe extern "C" fn instantiate(_: *const Descriptor, rate: c_ulong) -> *mut c_void {
    Box::into_raw(Box::new(Plugin::new(rate as u32))).cast()
}

unsafe extern "C" fn connect_port(h: *mut c_void, port: c_ulong, data: *mut f32) {
    // SAFETY: `h` came from `instantiate`.
    let p = unsafe { &mut *(h as *mut Plugin) };
    if let Some(slot) = p.ports.get_mut(port as usize) {
        *slot = data;
    }
}

unsafe extern "C" fn activate(_: *mut c_void) {}

unsafe extern "C" fn run(h: *mut c_void, n: c_ulong) {
    // SAFETY: `h` came from `instantiate`; the host connected the ports. A panic must not cross into C.
    let p = unsafe { &mut *(h as *mut Plugin) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { p.run(n as usize) }));
}

unsafe extern "C" fn cleanup(h: *mut c_void) {
    // SAFETY: `h` came from `instantiate` and is not used afterwards.
    drop(unsafe { Box::from_raw(h as *mut Plugin) });
}

/// Connect `port` of a plugin made by [`Plugin::new`] (for tests and hosts written in Rust).
///
/// # Safety
/// `data` must stay valid while the plugin runs.
pub unsafe fn connect(p: &mut Plugin, port: usize, data: *mut f32) {
    p.ports[port] = data;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    /// The plugin as PipeWire's filter-chain sees it: only through the C descriptor.
    #[test]
    fn descriptor_and_c_entry_points() {
        unsafe {
            assert!(ladspa_descriptor(1).is_null());
            let d = &*ladspa_descriptor(0);
            assert_eq!(CStr::from_ptr(d.label).to_str(), Ok(LABEL));
            assert_eq!(d.unique_id, UNIQUE_ID);
            assert_eq!(d.port_count as usize, PORTS);
            let names: Vec<&str> = (0..PORTS).map(|i| CStr::from_ptr(*d.port_names.add(i)).to_str().unwrap()).collect();
            assert_eq!(names, ["In L", "In R", "Out L", "Out R", "Mode", "Output", "Latency", "Headphone"]);
            let kinds: Vec<c_int> = (0..PORTS).map(|i| *d.port_descriptors.add(i)).collect();
            assert_eq!(kinds.iter().filter(|k| **k == PORT_INPUT | PORT_AUDIO).count(), 2);
            assert_eq!(kinds.iter().filter(|k| **k == PORT_OUTPUT | PORT_AUDIO).count(), 2);
            assert_eq!(kinds[LATENCY], PORT_OUTPUT | PORT_CONTROL);
            assert_eq!(kinds[HEADPHONE], PORT_INPUT | PORT_CONTROL);
            let hp = &*d.port_range_hints.add(HEADPHONE);
            assert_eq!((hp.lower, hp.hint & 0x3c0), (0.0, HINT_DEFAULT_MINIMUM), "Acer's tuning by default");
            let mode = &*d.port_range_hints.add(MODE);
            assert_eq!((mode.lower, mode.upper), (0.0, (Sound::ALL.len() - 1) as f32));
            assert_eq!(mode.hint & 0x3c0, HINT_DEFAULT_1, "Music by default");
            let output = &*d.port_range_hints.add(OUTPUT);
            assert_eq!((output.lower, output.upper), (0.0, (Output::ALL.len() - 1) as f32));
            assert_eq!(Sound::ALL[1], Sound::Music);

            let h = (d.instantiate)(d, 48_000);
            let x: Vec<f32> = (0..256).map(|i| (i as f32 * 0.1).sin()).collect();
            let (mut l, mut r, mut ol, mut or) = (x.clone(), x.clone(), vec![9f32; 256], vec![9f32; 256]);
            let (mut m, mut o, mut lat) = (1f32, 0f32, -1f32);
            // Not every port connected yet: run does nothing (and does not crash).
            (d.connect_port)(h, IN_L as c_ulong, l.as_mut_ptr());
            (d.run)(h, 256);
            assert!(ol.iter().all(|v| *v == 9.0));
            for (port, ptr) in [(IN_R, r.as_mut_ptr()), (OUT_L, ol.as_mut_ptr()), (OUT_R, or.as_mut_ptr()), (MODE, &mut m), (OUTPUT, &mut o), (LATENCY, &mut lat)] {
                (d.connect_port)(h, port as c_ulong, ptr);
            }
            (d.connect_port)(h, 99, std::ptr::null_mut()); // out of range: ignored
            (d.activate.unwrap())(h);
            // A new chain plays only after its warm-up: the first block always passes through.
            (d.run)(h, 256);
            assert_eq!((ol.as_slice(), or.as_slice()), (x.as_slice(), x.as_slice()));
            assert_eq!(lat, 0.0);
            // Odd control values are clamped, never out of range.
            std::ptr::write(&raw mut m, 99.0); // the plugin reads it through the connected pointer
            std::ptr::write(&raw mut o, -5.0);
            (d.run)(h, 256);
            assert_eq!(sound_at(99.0), Sound::Custom);
            assert_eq!(output_at(-5.0), Output::Speakers);
            assert_eq!(sound_at(f32::NAN), Sound::Off);
            // The headphone profile only counts on headphones (other outputs are not rebuilt for it).
            assert_eq!(Want::new(Sound::Music, Output::Speakers, 12.0).headphone, 0);
            assert_eq!(Want::new(Sound::Music, Output::Headphones, 12.4).headphone, 12);
            assert_eq!(Want::new(Sound::Music, Output::Headphones, -3.0).headphone, 0);
            assert_eq!(Want::new(Sound::Music, Output::Headphones, f32::NAN).headphone, 0);
            (d.cleanup)(h);
        }
    }
}
