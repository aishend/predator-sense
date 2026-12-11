//! Loader for one 64-bit Windows DLL: maps it, relocates it, binds its imports to [`crate::win`], sets up its
//! static TLS and a minimal Windows thread block (TEB) on every thread that calls into it, then runs its
//! start-up code. Only what DTS's `dtstech64.dll` needs; anything else is refused at load time.
//!
//! On x86-64 Linux the `gs` segment is unused, so each thread's `gs` base points at its own TEB, as on
//! Windows. Code in the DLL reads TEB+0x08/0x10 (stack bounds), +0x30 (itself), +0x58 (TLS array) and
//! +0x60 (PEB: global flags and process parameters, all zero here).

use std::{
    cell::Cell,
    collections::HashMap,
    ffi::{CStr, c_void},
    fmt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Format(&'static str),
    /// Imports this loader has no implementation for.
    Imports(Vec<String>),
    /// The DLL's start-up code (`DllMain`) refused to load.
    Init,
    AlreadyLoaded(PathBuf),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Format(e) => write!(f, "not a usable 64-bit Windows DLL: {e}"),
            Error::Imports(v) => write!(f, "unsupported Windows functions: {}", v.join(", ")),
            Error::Init => write!(f, "the DLL's start-up code failed"),
            Error::AlreadyLoaded(p) => write!(f, "another DLL is already loaded: {}", p.display()),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub struct Module {
    pub(crate) base: usize,
    pub(crate) path: PathBuf,
    exports: HashMap<String, usize>,
    entry: usize,
    tls: Option<Tls>,
    /// Folder the DLL is told it was installed in (Windows' DriverStore), where it finds its data files.
    pub(crate) driver_store: PathBuf,
}

struct Tls {
    template: usize,
    template_len: usize,
    zero_fill: usize,
    callbacks: Vec<usize>,
}

// TEB fields the DLL reads.
const TEB_STACK_BASE: usize = 0x08;
const TEB_STACK_LIMIT: usize = 0x10;
const TEB_SELF: usize = 0x30;
const TEB_TLS: usize = 0x58;
const TEB_PEB: usize = 0x60;

const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_THREAD_ATTACH: u32 = 2;
const PAGE: usize = 4096;

type EntryFn = unsafe extern "win64" fn(usize, u32, usize) -> i32;

static MODULE: OnceLock<Module> = OnceLock::new();

/// Like Windows' loader lock: the DLL's start-up code (process and thread attach) never runs concurrently.
fn loader_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The loaded DLL, if any.
pub(crate) fn current() -> Option<&'static Module> {
    MODULE.get()
}

fn rd16(b: &[u8], o: usize) -> Result<u16, Error> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or(Error::Format("truncated"))
}
fn rd32(b: &[u8], o: usize) -> Result<u32, Error> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or(Error::Format("truncated"))
}
fn rd64(b: &[u8], o: usize) -> Result<u64, Error> {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).ok_or(Error::Format("truncated"))
}

/// Load `dll` (once per process) and run its start-up code on this thread. `driver_store` is the folder the
/// DLL will read its data files from.
pub fn load(dll: &Path, driver_store: &Path) -> Result<&'static Module, Error> {
    // One thread maps the DLL and runs its process start-up; the others wait, then only attach themselves.
    let _g = loader_lock();
    if let Some(m) = MODULE.get() {
        if m.path != dll {
            return Err(Error::AlreadyLoaded(m.path.clone()));
        }
        if TEB.get() == 0 {
            enter_thread(m, DLL_THREAD_ATTACH)?;
        }
        return Ok(m);
    }
    let file = std::fs::read(dll)?;
    let mut module = map(&file)?;
    module.path = dll.to_path_buf();
    module.driver_store = driver_store.to_path_buf();
    // `set` cannot fail: only this thread, holding the lock, ever sets it.
    let _ = MODULE.set(module);
    let m = MODULE.get().unwrap();
    enter_thread(m, DLL_PROCESS_ATTACH)?;
    Ok(m)
}

impl Module {
    pub fn export(&self, name: &str) -> Option<*const c_void> {
        self.exports.get(name).map(|&a| a as *const c_void)
    }

    pub(crate) fn export_addr(&self, name: &str) -> Option<usize> {
        self.exports.get(name).copied()
    }

    /// Prepare the calling thread to run the DLL's code: call before any call into it, on every thread.
    pub fn enter(&self) {
        if TEB.get() == 0 {
            let _g = loader_lock();
            // Thread attach cannot fail for this DLL's runtime; a failure would show in the next call anyway.
            let _ = enter_thread(self, DLL_THREAD_ATTACH);
        }
    }
}

/// Map the image into memory, relocate it and bind its imports. Does not run any of its code.
fn map(file: &[u8]) -> Result<Module, Error> {
    let pe = rd32(file, 0x3c)? as usize;
    if file.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err(Error::Format("no PE signature"));
    }
    if rd16(file, pe + 4)? != 0x8664 {
        return Err(Error::Format("not x86-64"));
    }
    let sections = rd16(file, pe + 6)? as usize;
    let opt_size = rd16(file, pe + 20)? as usize;
    let opt = pe + 24;
    if rd16(file, opt)? != 0x20b {
        return Err(Error::Format("not PE32+"));
    }
    let entry_rva = rd32(file, opt + 16)? as usize;
    let image_base = rd64(file, opt + 24)?;
    if (rd32(file, opt + 32)? as usize) < PAGE {
        return Err(Error::Format("section alignment below page size"));
    }
    let image_size = (rd32(file, opt + 56)? as usize).next_multiple_of(PAGE);
    let headers_size = rd32(file, opt + 60)? as usize;
    let dir = |i: usize| -> Result<(usize, usize), Error> {
        Ok((rd32(file, opt + 112 + 8 * i)? as usize, rd32(file, opt + 116 + 8 * i)? as usize))
    };

    // SAFETY: a fresh private anonymous mapping; nothing else refers to it.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            image_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error().into());
    }
    let base = base as usize;
    // SAFETY: `img` covers exactly the mapping made above, which lives for the rest of the process.
    let img = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, image_size) };
    let copy = |img: &mut [u8], to: usize, from: usize, len: usize| -> Result<(), Error> {
        let src = file.get(from..from + len).ok_or(Error::Format("section outside the file"))?;
        img.get_mut(to..to + len).ok_or(Error::Format("section outside the image"))?.copy_from_slice(src);
        Ok(())
    };
    copy(img, 0, 0, headers_size.min(file.len()))?;
    let section_table = opt + opt_size;
    let mut layout = Vec::new();
    for i in 0..sections {
        let s = section_table + 40 * i;
        let (vsize, va) = (rd32(file, s + 8)? as usize, rd32(file, s + 12)? as usize);
        let (raw_size, raw) = (rd32(file, s + 16)? as usize, rd32(file, s + 20)? as usize);
        let flags = rd32(file, s + 36)?;
        let len = if vsize == 0 { raw_size } else { raw_size.min(vsize) };
        copy(img, va, raw, len)?;
        layout.push((va, vsize.max(raw_size), flags));
    }

    // Relocations: only 64-bit absolute ones occur in x86-64 images.
    let delta = (base as u64).wrapping_sub(image_base);
    let (reloc, reloc_len) = dir(5)?;
    let mut o = reloc;
    while delta != 0 && o + 8 <= reloc + reloc_len {
        let (page, size) = (rd32(img, o)? as usize, rd32(img, o + 4)? as usize);
        if size < 8 {
            break;
        }
        for e in (o + 8..o + size).step_by(2) {
            let e = rd16(img, e)?;
            match e >> 12 {
                0 => {}
                10 => {
                    let at = page + (e & 0xfff) as usize;
                    let v = rd64(img, at)?.wrapping_add(delta);
                    img[at..at + 8].copy_from_slice(&v.to_le_bytes());
                }
                _ => return Err(Error::Format("unsupported relocation type")),
            }
        }
        o += size;
    }

    // Imports, bound by name to this crate's implementations.
    let (imports, _) = dir(1)?;
    let mut missing = Vec::new();
    let mut d = imports;
    while imports != 0 && rd32(img, d + 12)? != 0 {
        let lookup = match rd32(img, d)? {
            0 => rd32(img, d + 16)?,
            r => r,
        } as usize;
        let iat = rd32(img, d + 16)? as usize;
        let dll = cstr(img, rd32(img, d + 12)? as usize)?.to_ascii_lowercase();
        for k in 0.. {
            let t = rd64(img, lookup + 8 * k)?;
            if t == 0 {
                break;
            }
            if t >> 63 != 0 {
                missing.push(format!("{dll}!#{}", t & 0xffff));
                continue;
            }
            let name = cstr(img, t as usize + 2)?;
            match crate::win::resolve(&dll, &name) {
                Some(f) => img[iat + 8 * k..iat + 8 * k + 8].copy_from_slice(&(f as u64).to_le_bytes()),
                None => missing.push(format!("{dll}!{name}")),
            }
        }
        d += 20;
    }
    if !missing.is_empty() {
        return Err(Error::Imports(missing));
    }

    let (exp, _) = dir(0)?;
    let mut exports = HashMap::new();
    if exp != 0 {
        let names = rd32(img, exp + 24)? as usize;
        let (funcs, name_ptrs, ords) =
            (rd32(img, exp + 28)? as usize, rd32(img, exp + 32)? as usize, rd32(img, exp + 36)? as usize);
        for i in 0..names {
            let name = cstr(img, rd32(img, name_ptrs + 4 * i)? as usize)?;
            let ord = rd16(img, ords + 2 * i)? as usize;
            exports.insert(name, base + rd32(img, funcs + 4 * ord)? as usize);
        }
    }

    // Static TLS: the addresses in the directory are absolute and already relocated.
    let (tls_dir, _) = dir(9)?;
    let tls = if tls_dir == 0 {
        None
    } else {
        let (start, end) = (rd64(img, tls_dir)? as usize, rd64(img, tls_dir + 8)? as usize);
        let index = rd64(img, tls_dir + 16)? as usize;
        let mut callbacks = Vec::new();
        let mut cb = rd64(img, tls_dir + 24)? as usize;
        while cb != 0 {
            // SAFETY: the callback array lies inside the image (checked against its bounds).
            let f = rd64(img, cb.checked_sub(base).ok_or(Error::Format("TLS callbacks outside the image"))?)?;
            if f == 0 {
                break;
            }
            callbacks.push(f as usize);
            cb += 8;
        }
        // This loader gives the DLL TLS slot 0.
        let at = index.checked_sub(base).ok_or(Error::Format("TLS index outside the image"))?;
        img.get_mut(at..at + 4).ok_or(Error::Format("TLS index outside the image"))?.fill(0);
        Some(Tls {
            template: start,
            template_len: end.saturating_sub(start),
            zero_fill: rd32(img, tls_dir + 32)? as usize,
            callbacks,
        })
    };

    for &(va, len, flags) in &layout {
        let mut prot = 0;
        if flags & 0x4000_0000 != 0 {
            prot |= libc::PROT_READ;
        }
        if flags & 0x8000_0000 != 0 {
            prot |= libc::PROT_WRITE;
        }
        if flags & 0x2000_0000 != 0 {
            prot |= libc::PROT_EXEC | libc::PROT_READ;
        }
        // SAFETY: page-aligned range inside the mapping.
        unsafe { libc::mprotect((base + va) as *mut c_void, len.next_multiple_of(PAGE), prot) };
    }
    // SAFETY: as above; the headers are only read.
    unsafe { libc::mprotect(base as *mut c_void, headers_size.next_multiple_of(PAGE), libc::PROT_READ) };

    Ok(Module {
        base,
        path: PathBuf::new(),
        exports,
        entry: if entry_rva == 0 { 0 } else { base + entry_rva },
        tls,
        driver_store: PathBuf::new(),
    })
}

fn cstr(img: &[u8], at: usize) -> Result<String, Error> {
    let s = img.get(at..).ok_or(Error::Format("name outside the image"))?;
    Ok(CStr::from_bytes_until_nul(s).map_err(|_| Error::Format("unterminated name"))?.to_string_lossy().into())
}

thread_local! {
    /// This thread's TEB, or 0 before [`enter_thread`].
    static TEB: Cell<usize> = const { Cell::new(0) };
}

/// The PEB and process parameters every TEB points to; the DLL only reads zeroes from them.
fn peb() -> usize {
    static PEB: OnceLock<usize> = OnceLock::new();
    *PEB.get_or_init(|| {
        let params = Box::leak(vec![0u8; 0x400].into_boxed_slice()).as_ptr() as usize;
        let peb = Box::leak(vec![0u8; 0x800].into_boxed_slice());
        peb[0x20..0x28].copy_from_slice(&(params as u64).to_le_bytes());
        peb.as_ptr() as usize
    })
}

/// Give this thread a TEB and the DLL's TLS block, point `gs` at it and run the DLL's TLS callbacks and entry
/// point with `reason`.
fn enter_thread(m: &Module, reason: u32) -> Result<(), Error> {
    let (stack_low, stack_high) = stack_bounds();
    let teb = Box::leak(vec![0u64; 0x1000 / 8].into_boxed_slice());
    let teb_addr = teb.as_ptr() as usize;
    teb[TEB_STACK_BASE / 8] = stack_high as u64;
    teb[TEB_STACK_LIMIT / 8] = stack_low as u64;
    teb[TEB_SELF / 8] = teb_addr as u64;
    teb[TEB_PEB / 8] = peb() as u64;
    if let Some(t) = &m.tls {
        // 16-byte aligned block: the template followed by zeroes.
        let words = (t.template_len + t.zero_fill).div_ceil(16).max(1);
        let block = Box::leak(vec![0u128; words].into_boxed_slice());
        // SAFETY: the template lies inside the mapped image; the block is at least as large.
        unsafe { std::ptr::copy_nonoverlapping(t.template as *const u8, block.as_mut_ptr().cast(), t.template_len) };
        let slots = Box::leak(vec![0u64; 64].into_boxed_slice());
        slots[0] = block.as_ptr() as u64;
        teb[TEB_TLS / 8] = slots.as_ptr() as u64;
    }
    // SAFETY: ARCH_SET_GS only changes this thread's gs base, which nothing on Linux x86-64 uses.
    if unsafe { libc::syscall(libc::SYS_arch_prctl, 0x1001, teb_addr) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    TEB.set(teb_addr);
    for &cb in m.tls.iter().flat_map(|t| &t.callbacks) {
        // SAFETY: a TLS callback of the loaded image, called as Windows does.
        unsafe { std::mem::transmute::<usize, EntryFn>(cb)(m.base, reason, 0) };
    }
    if m.entry != 0 {
        // SAFETY: the image's entry point (DllMain), called as Windows does.
        let ok = unsafe { std::mem::transmute::<usize, EntryFn>(m.entry)(m.base, reason, 0) };
        if ok == 0 && reason == DLL_PROCESS_ATTACH {
            return Err(Error::Init);
        }
    }
    Ok(())
}

fn stack_bounds() -> (usize, usize) {
    // SAFETY: plain queries of the calling thread's attributes.
    unsafe {
        let mut attr: libc::pthread_attr_t = std::mem::zeroed();
        let (mut addr, mut size) = (std::ptr::null_mut(), 0usize);
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0 {
            libc::pthread_attr_getstack(&attr, &mut addr, &mut size);
            libc::pthread_attr_destroy(&mut attr);
        }
        (addr as usize, addr as usize + size)
    }
}
