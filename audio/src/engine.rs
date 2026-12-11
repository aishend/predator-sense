//! The DTS Eagle engine object (`DTSTech_Eagle` in `dtstech64.dll`, Eagle 2.0.19), driven through its vtable.
//!
//! `DTSTechCreateProcess("DTS Eagle", &obj, position)` makes an engine for one place in Windows' audio
//! chain; this crate uses "SFX" (per-stream effects) followed by "MFX" (effects on the mix). Its controls are
//! set by name, with the names and values of Acer's configuration file.

use crate::pe::{self, Module};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fmt,
    path::Path,
};

/// Vtable slots, from the engine's RTTI vtable and its code.
mod slot {
    pub const MAX_BLOCK: usize = 4;
    pub const CONTROLS: usize = 6;
    pub const SET_INT: usize = 8;
    pub const SET_STR: usize = 9;
    pub const GET: usize = 11;
    pub const INIT: usize = 19;
    pub const PROCESS: usize = 20;
}

type CreateFn = unsafe extern "win64" fn(*const c_char, *mut *mut c_void, *const c_char) -> u8;
type DestroyFn = unsafe extern "win64" fn(*mut c_void);
type MaxBlockFn = unsafe extern "win64" fn(*mut c_void) -> u32;
type ControlsFn = unsafe extern "win64" fn(*mut c_void, *mut *const u8) -> i64;
type SetIntFn = unsafe extern "win64" fn(*mut c_void, *const c_char, i32) -> u8;
type SetStrFn = unsafe extern "win64" fn(*mut c_void, *const c_char, *const c_char) -> u8;
type GetFn = unsafe extern "win64" fn(*mut c_void, *const c_char, *mut u32) -> u8;
type InitFn = unsafe extern "win64" fn(*mut c_void, i32, i32) -> u8;
type ProcessFn = unsafe extern "win64" fn(*mut c_void, *mut Chan, *mut Chan, u32) -> u8;

/// One channel in the list `process` reads its inputs from and writes its outputs to.
#[repr(C)]
struct Chan {
    buf: *mut f32,
    ch: i32,
    _pad: i32,
    next: *mut Chan,
}

#[derive(Debug)]
pub enum Error {
    Load(pe::Error),
    Missing(&'static str),
    Create,
    Init { channels: usize, rate: u32 },
    Control { name: String, value: String },
    UnknownControl(String),
    Process,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Load(e) => write!(f, "cannot load the DTS engine: {e}"),
            Error::Missing(n) => write!(f, "the DTS engine has no {n}"),
            Error::Create => write!(f, "the DTS engine refused to start"),
            Error::Init { channels, rate } => write!(f, "the DTS engine refused {channels} channels at {rate} Hz"),
            Error::Control { name, value } => write!(f, "the DTS engine refused {name} = {value}"),
            Error::UnknownControl(n) => write!(f, "the DTS engine has no control {n}"),
            Error::Process => write!(f, "the DTS engine failed to process audio"),
        }
    }
}

impl std::error::Error for Error {}

/// Where an engine sits in Windows' chain, as named in Acer's configuration (`SFX:`/`MFX:` prefixes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Position {
    Sfx,
    Mfx,
}

impl Position {
    pub fn name(self) -> &'static str {
        match self {
            Position::Sfx => "SFX",
            Position::Mfx => "MFX",
        }
    }
}

/// One entry of the engine's control table (0x30 bytes each).
#[derive(Debug, Clone, PartialEq)]
pub struct Control {
    pub name: String,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    /// Names of the values of an enumerated control; empty for numbers and text.
    pub choices: Vec<String>,
    /// Raw kind field (+0x28) and scale (+0x2c) of the table entry.
    pub kind: i32,
    pub scale: f32,
}

#[derive(Clone, Copy)]
pub struct Library {
    module: &'static Module,
    create: CreateFn,
    destroy: DestroyFn,
}

impl Library {
    /// Load `dtstech64.dll` from `dir`, the folder that also holds Acer's tuning files the engine reads.
    pub fn load(dir: &Path) -> Result<Library, Error> {
        // With the trailing separator the engine finds its files on its first attempt.
        let store = dir.join("");
        let module = pe::load(&dir.join("dtstech64.dll"), &store).map_err(Error::Load)?;
        let get = |n: &'static str| module.export(n).ok_or(Error::Missing(n));
        // SAFETY: the exports have these signatures (see the module documentation).
        unsafe {
            Ok(Library {
                module,
                create: std::mem::transmute::<*const c_void, CreateFn>(get("DTSTechCreateProcess")?),
                destroy: std::mem::transmute::<*const c_void, DestroyFn>(get("DTSTechDestroyProcess")?),
            })
        }
    }
}

pub struct Engine {
    lib: Library,
    obj: *mut c_void,
    position: Position,
    channels: usize,
    controls: Vec<Control>,
}

// SAFETY: the engine object is plain memory; every call first prepares the calling thread (`enter`), and
// `&mut self` keeps calls on one engine sequential.
unsafe impl Send for Engine {}

impl Engine {
    pub fn new(lib: Library, position: Position) -> Result<Engine, Error> {
        lib.module.enter();
        let pos = CString::new(position.name()).unwrap();
        let mut obj = std::ptr::null_mut();
        // SAFETY: valid strings and out pointer.
        let ok = unsafe { (lib.create)(c"DTS Eagle".as_ptr(), &mut obj, pos.as_ptr()) } != 0;
        if !ok || obj.is_null() {
            return Err(Error::Create);
        }
        let mut e = Engine { lib, obj, position, channels: 0, controls: Vec::new() };
        e.controls = e.read_controls();
        Ok(e)
    }

    /// The function in vtable slot `i`.
    unsafe fn vfn<T: Copy>(&self, i: usize) -> T {
        self.lib.module.enter();
        // SAFETY: `obj` is a live engine whose first field is its vtable of at least 26 entries.
        unsafe { std::mem::transmute_copy(&*(*(self.obj as *const *const usize)).add(i)) }
    }

    pub fn position(&self) -> Position {
        self.position
    }

    /// Most frames one call to the engine processes; `process` splits longer buffers.
    pub fn max_block(&self) -> usize {
        // SAFETY: slot signature as declared.
        unsafe { self.vfn::<MaxBlockFn>(slot::MAX_BLOCK)(self.obj) as usize }
    }

    pub fn init(&mut self, channels: usize, rate: u32) -> Result<(), Error> {
        // SAFETY: slot signature as declared.
        if unsafe { self.vfn::<InitFn>(slot::INIT)(self.obj, channels as i32, rate as i32) } == 0 {
            return Err(Error::Init { channels, rate });
        }
        self.channels = channels;
        Ok(())
    }

    fn read_controls(&self) -> Vec<Control> {
        let mut table = std::ptr::null();
        // SAFETY: the engine returns a pointer to its static table and the number of entries.
        let n = unsafe { self.vfn::<ControlsFn>(slot::CONTROLS)(self.obj, &mut table) };
        if table.is_null() {
            return Vec::new();
        }
        (0..n.max(0) as usize).map(|i| unsafe { read_control(table.add(i * 0x30)) }).collect()
    }

    pub fn controls(&self) -> &[Control] {
        &self.controls
    }

    pub fn control(&self, name: &str) -> Option<&Control> {
        self.controls.iter().find(|c| c.name == name)
    }

    pub fn set_int(&mut self, name: &str, value: i32) -> Result<(), Error> {
        let n = CString::new(name).map_err(|_| Error::UnknownControl(name.into()))?;
        // SAFETY: slot signature as declared (the value is passed in r8).
        if unsafe { self.vfn::<SetIntFn>(slot::SET_INT)(self.obj, n.as_ptr(), value) } == 0 {
            return Err(Error::Control { name: name.into(), value: value.to_string() });
        }
        Ok(())
    }

    pub fn set_str(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let bad = || Error::Control { name: name.into(), value: value.into() };
        let (n, v) = (CString::new(name).map_err(|_| bad())?, CString::new(value).map_err(|_| bad())?);
        // SAFETY: slot signature as declared.
        if unsafe { self.vfn::<SetStrFn>(slot::SET_STR)(self.obj, n.as_ptr(), v.as_ptr()) } == 0 {
            return Err(bad());
        }
        Ok(())
    }

    /// Set a control from its text in Acer's configuration: a choice name or file name as text, else a number.
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let c = self.control(name).ok_or_else(|| Error::UnknownControl(name.into()))?;
        match value.trim().parse::<i32>() {
            Ok(v) if c.choices.is_empty() => self.set_int(name, v),
            _ => self.set_str(name, value.trim()),
        }
    }

    /// The raw 32 bits the engine stores for a control: an `i32` for integer controls (and choice indexes), an
    /// `f32` for the few real-valued ones.
    fn get_raw(&self, name: &str) -> Option<u32> {
        let n = CString::new(name).ok()?;
        let mut v = 0u32;
        // SAFETY: slot signature as declared; the engine writes 4 bytes.
        (unsafe { self.vfn::<GetFn>(slot::GET)(self.obj, n.as_ptr(), &mut v) } != 0).then_some(v)
    }

    pub fn get_int(&self, name: &str) -> Option<i32> {
        self.get_raw(name).map(|v| v as i32)
    }

    pub fn get_float(&self, name: &str) -> Option<f32> {
        self.get_raw(name).map(f32::from_bits)
    }

    /// Process planar stereo (or more channels, as initialised): `input[c]` and `output[c]` per channel, all
    /// the same length.
    pub fn process(&mut self, input: &[&[f32]], output: &mut [&mut [f32]]) -> Result<(), Error> {
        let ch = self.channels;
        assert!(ch > 0 && input.len() >= ch && output.len() >= ch, "engine not initialised for these channels");
        let len = input[0].len();
        let block = self.max_block().max(1);
        let process = unsafe { self.vfn::<ProcessFn>(slot::PROCESS) };
        let mut off = 0;
        while off < len {
            let n = block.min(len - off);
            let mut ins: Vec<Chan> = (0..ch)
                .map(|c| Chan { buf: input[c][off..].as_ptr().cast_mut(), ch: c as i32, _pad: 0, next: std::ptr::null_mut() })
                .collect();
            let mut outs: Vec<Chan> = (0..ch)
                .map(|c| Chan { buf: output[c][off..].as_mut_ptr(), ch: c as i32, _pad: 0, next: std::ptr::null_mut() })
                .collect();
            for list in [&mut ins, &mut outs] {
                for c in 0..ch - 1 {
                    list[c].next = &mut list[c + 1];
                }
            }
            // SAFETY: each buffer holds at least `n` frames from `off`; the engine only reads inputs.
            if unsafe { process(self.obj, ins.as_mut_ptr(), outs.as_mut_ptr(), n as u32) } == 0 {
                return Err(Error::Process);
            }
            off += n;
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.lib.module.enter();
        // SAFETY: `obj` came from this library's create function and is destroyed once.
        unsafe { (self.lib.destroy)(self.obj) };
    }
}

/// A control table entry: +0 name, +8 min, +0xc max, +0x10 default, +0x18 choice count, +0x20 choice names.
unsafe fn read_control(e: *const u8) -> Control {
    unsafe {
        let rd = |o: usize| *(e.add(o) as *const i32);
        let text = |p: *const c_char| if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into() };
        let count = rd(0x18).clamp(0, 256) as usize;
        let names = *(e.add(0x20) as *const *const *const c_char);
        let choices = if names.is_null() { Vec::new() } else { (0..count).map(|i| text(*names.add(i))).collect() };
        Control {
            name: text(*(e as *const *const c_char)),
            min: rd(0x08),
            max: rd(0x0c),
            default: rd(0x10),
            choices,
            kind: rd(0x28),
            scale: *(e.add(0x2c) as *const f32),
        }
    }
}
