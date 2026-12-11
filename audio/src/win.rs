//! The Windows functions `dtstech64.dll` imports, implemented on Linux. Mostly its statically linked C
//! runtime's needs (heap, locks, thread-local slots, code pages) plus reading its data files and one registry
//! value: `HKLM\SOFTWARE\DTS\APO\DriverStorePath`, the folder those files are in.
//!
//! Exceptions and process exit only happen when the DLL fails fatally: they abort with a message.
//! Set `PREDATOR_AUDIO_TRACE=1` to log the calls that touch files, the registry or debug output.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
};

type Bool = i32;
type Handle = usize;
const INVALID_HANDLE: Handle = usize::MAX;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_TIMEOUT: u32 = 1460;

const CP_UTF8: u32 = 65001;

fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PREDATOR_AUDIO_TRACE").is_some_and(|v| v != "0"))
}

macro_rules! trace {
    ($($t:tt)*) => { if trace_on() { eprintln!("[dts] {}", format_args!($($t)*)); } };
}

fn fatal(what: &str) -> ! {
    eprintln!("[dts] fatal: the DTS engine called {what}");
    std::process::abort()
}

/// The implementation of `dll!name`, if there is one.
pub(crate) fn resolve(dll: &str, name: &str) -> Option<usize> {
    macro_rules! table {
        ($($f:ident),* $(,)?) => {
            match name { $(stringify!($f) => Some($f as *const () as usize),)* _ => None }
        };
    }
    match dll {
        "advapi32.dll" => table!(RegCloseKey, RegOpenKeyExW, RegQueryValueExW),
        "api-ms-win-core-path-l1-1-0.dll" => table!(PathCchAddBackslash, PathCchRemoveFileSpec),
        "kernel32.dll" => table!(
            AcquireSRWLockExclusive, CloseHandle, CreateFileW, DecodePointer, DeleteCriticalSection,
            EncodePointer, EnterCriticalSection, EnumSystemLocalesW, ExitProcess, FindClose, FindFirstFileExW,
            FindNextFileW, FlsAlloc, FlsFree, FlsGetValue, FlsSetValue, FlushFileBuffers, FreeEnvironmentStringsW,
            FreeLibrary, GetACP, GetCPInfo, GetCommandLineA, GetCommandLineW, GetConsoleMode, GetConsoleOutputCP,
            GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetEnvironmentStringsW, GetFileAttributesW,
            GetFileSizeEx, GetFileType, GetLastError, GetLocaleInfoW, GetModuleFileNameW, GetModuleHandleExW,
            GetModuleHandleW, GetOEMCP, GetProcAddress, GetProcessHeap, GetStartupInfoW, GetStdHandle,
            GetStringTypeW, GetSystemDirectoryW, GetSystemTimeAsFileTime, GetUserDefaultLCID, HeapAlloc, HeapFree,
            HeapReAlloc, HeapSize, InitializeCriticalSectionAndSpinCount, InitializeCriticalSectionEx,
            InitializeSListHead, InterlockedFlushSList, IsDebuggerPresent, IsProcessorFeaturePresent,
            IsValidCodePage, IsValidLocale, LCMapStringEx, LCMapStringW, LeaveCriticalSection, LoadLibraryExW,
            MultiByteToWideChar, OutputDebugStringA, QueryPerformanceCounter, RaiseException, ReadConsoleW,
            ReadFile, ReleaseSRWLockExclusive, RtlCaptureContext, RtlLookupFunctionEntry, RtlPcToFileHeader,
            RtlUnwind, RtlUnwindEx, RtlVirtualUnwind, SetEndOfFile, SetFilePointerEx, SetLastError, SetStdHandle,
            SetUnhandledExceptionFilter, SleepConditionVariableSRW, TerminateProcess, TlsAlloc, TlsFree,
            TlsGetValue, TlsSetValue, UnhandledExceptionFilter, VirtualProtect, WakeAllConditionVariable,
            WideCharToMultiByte, WriteConsoleW, WriteFile,
        ),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------------- strings

unsafe fn wlen(s: *const u16) -> usize {
    let mut n = 0;
    while unsafe { *s.add(n) } != 0 {
        n += 1;
    }
    n
}

/// A NUL-terminated UTF-16 string, or `None` for a null pointer.
unsafe fn wstr(s: *const u16) -> Option<String> {
    (!s.is_null()).then(|| String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, wlen(s)) }))
}

/// Write `s` and a NUL into a buffer of `cap` UTF-16 units; returns the length without the NUL, or `None` if it
/// does not fit.
unsafe fn put_w(buf: *mut u16, cap: usize, s: &str) -> Option<usize> {
    let w: Vec<u16> = s.encode_utf16().collect();
    if buf.is_null() || w.len() + 1 > cap {
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(w.as_ptr(), buf, w.len());
        *buf.add(w.len()) = 0;
    }
    Some(w.len())
}

/// A Windows path as the DLL builds it (from the DriverStore value plus file names) as a Linux path.
fn linux_path(p: &str) -> String {
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    p.replace('\\', "/")
}

// ----------------------------------------------------------------------------------------- errors, process

thread_local! {
    static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
}

fn set_error(e: u32) {
    LAST_ERROR.set(e);
}

unsafe extern "win64" fn GetLastError() -> u32 {
    LAST_ERROR.get()
}
unsafe extern "win64" fn SetLastError(e: u32) {
    set_error(e)
}
unsafe extern "win64" fn GetCurrentProcess() -> Handle {
    usize::MAX
}
unsafe extern "win64" fn GetCurrentProcessId() -> u32 {
    std::process::id()
}
unsafe extern "win64" fn GetCurrentThreadId() -> u32 {
    // SAFETY: plain query.
    unsafe { libc::gettid() as u32 }
}
unsafe extern "win64" fn ExitProcess(code: u32) -> ! {
    fatal(&format!("ExitProcess({code})"))
}
unsafe extern "win64" fn TerminateProcess(_: Handle, code: u32) -> Bool {
    fatal(&format!("TerminateProcess({code})"))
}
unsafe extern "win64" fn IsDebuggerPresent() -> Bool {
    0
}
unsafe extern "win64" fn IsProcessorFeaturePresent(feature: u32) -> Bool {
    // SSE, SSE2, SSE3 (always on x86-64). Not __fastfail (23): the C runtime then reports failures through
    // TerminateProcess, which aborts with a message.
    matches!(feature, 6 | 10 | 13) as Bool
}
unsafe extern "win64" fn EncodePointer(p: usize) -> usize {
    p
}
unsafe extern "win64" fn DecodePointer(p: usize) -> usize {
    p
}
unsafe extern "win64" fn QueryPerformanceCounter(out: *mut i64) -> Bool {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out pointers.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
        *out = t.tv_sec * 1_000_000_000 + t.tv_nsec;
    }
    1
}
unsafe extern "win64" fn GetSystemTimeAsFileTime(out: *mut u64) {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    // FILETIME: 100 ns units since 1601.
    unsafe { *out = since.as_nanos() as u64 / 100 + 116_444_736_000_000_000 };
}
unsafe extern "win64" fn OutputDebugStringA(s: *const c_char) {
    if !s.is_null() {
        trace!("{}", unsafe { CStr::from_ptr(s) }.to_string_lossy().trim_end());
    }
}
unsafe extern "win64" fn RaiseException(code: u32, _: u32, _: u32, _: *const usize) {
    fatal(&format!("RaiseException({code:#x}): it threw an exception"))
}
unsafe extern "win64" fn RtlCaptureContext(_: *mut c_void) {
    fatal("RtlCaptureContext: it reported a failure")
}
unsafe extern "win64" fn RtlLookupFunctionEntry(_: u64, _: *mut u64, _: *mut c_void) -> usize {
    fatal("RtlLookupFunctionEntry: it is unwinding an exception")
}
unsafe extern "win64" fn RtlPcToFileHeader(_: usize, _: *mut usize) -> usize {
    fatal("RtlPcToFileHeader: it is handling an exception")
}
unsafe extern "win64" fn RtlUnwind(_: usize, _: usize, _: usize, _: usize) {
    fatal("RtlUnwind: it is unwinding an exception")
}
unsafe extern "win64" fn RtlUnwindEx(_: usize, _: usize, _: usize, _: usize, _: usize, _: usize) {
    fatal("RtlUnwindEx: it is unwinding an exception")
}
unsafe extern "win64" fn RtlVirtualUnwind(
    _: u32,
    _: u64,
    _: u64,
    _: usize,
    _: usize,
    _: usize,
    _: usize,
    _: usize,
) -> usize {
    fatal("RtlVirtualUnwind: it is unwinding an exception")
}
unsafe extern "win64" fn SetUnhandledExceptionFilter(_: usize) -> usize {
    0
}
unsafe extern "win64" fn UnhandledExceptionFilter(_: usize) -> i32 {
    fatal("UnhandledExceptionFilter: it crashed")
}
unsafe extern "win64" fn VirtualProtect(addr: usize, size: usize, prot: u32, old: *mut u32) -> Bool {
    let p = match prot & 0xff {
        0x01 => libc::PROT_NONE,
        0x02 => libc::PROT_READ,
        0x04 | 0x08 => libc::PROT_READ | libc::PROT_WRITE,
        0x10 | 0x20 => libc::PROT_READ | libc::PROT_EXEC,
        _ => libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
    };
    let start = addr & !4095;
    // SAFETY: the DLL only changes protection of its own pages.
    let ok = unsafe { libc::mprotect(start as *mut c_void, (addr + size - start).next_multiple_of(4096), p) } == 0;
    if !old.is_null() {
        unsafe { *old = 0x04 };
    }
    ok as Bool
}

// ----------------------------------------------------------------------------------------- environment

unsafe extern "win64" fn GetCommandLineA() -> *const c_char {
    c"dtstech".as_ptr()
}
unsafe extern "win64" fn GetCommandLineW() -> *const u16 {
    static S: [u16; 8] = [b'd' as u16, b't' as u16, b's' as u16, b't' as u16, b'e' as u16, b'c' as u16, b'h' as u16, 0];
    S.as_ptr()
}
unsafe extern "win64" fn GetEnvironmentStringsW() -> *const u16 {
    static EMPTY: [u16; 2] = [0, 0];
    EMPTY.as_ptr()
}
unsafe extern "win64" fn FreeEnvironmentStringsW(_: *const u16) -> Bool {
    1
}
unsafe extern "win64" fn GetStartupInfoW(info: *mut u8) {
    // STARTUPINFOW is 104 bytes; only `cb` is set.
    unsafe {
        std::ptr::write_bytes(info, 0, 104);
        *(info as *mut u32) = 104;
    }
}
unsafe extern "win64" fn GetSystemDirectoryW(buf: *mut u16, cap: u32) -> u32 {
    let s = r"C:\Windows\System32";
    match unsafe { put_w(buf, cap as usize, s) } {
        Some(n) => n as u32,
        None => s.len() as u32 + 1,
    }
}

// ------------------------------------------------------------------------------------------------ modules

unsafe extern "win64" fn GetModuleHandleW(name: *const u16) -> Handle {
    let Some(m) = crate::pe::current() else { return 0 };
    match unsafe { wstr(name) } {
        None => m.base,
        Some(n) if m.path.file_name().is_some_and(|f| f.eq_ignore_ascii_case(&n)) => m.base,
        Some(n) => {
            trace!("GetModuleHandleW({n}): not loaded");
            set_error(ERROR_MOD_NOT_FOUND);
            0
        }
    }
}
unsafe extern "win64" fn GetModuleHandleExW(_: u32, _: *const u16, out: *mut Handle) -> Bool {
    let base = crate::pe::current().map_or(0, |m| m.base);
    if !out.is_null() {
        unsafe { *out = base };
    }
    (base != 0) as Bool
}
unsafe extern "win64" fn GetModuleFileNameW(_: Handle, buf: *mut u16, cap: u32) -> u32 {
    let path = crate::pe::current().map(|m| m.path.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(n) = unsafe { put_w(buf, cap as usize, &path) } {
        return n as u32;
    }
    // Truncated, as Windows does.
    let w: Vec<u16> = path.encode_utf16().take((cap as usize).saturating_sub(1)).collect();
    if cap > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(w.as_ptr(), buf, w.len());
            *buf.add(w.len()) = 0;
        }
    }
    set_error(ERROR_INSUFFICIENT_BUFFER);
    cap
}
unsafe extern "win64" fn GetProcAddress(h: Handle, name: *const c_char) -> usize {
    let name = if (name as usize) < 0x10000 { None } else { Some(unsafe { CStr::from_ptr(name) }.to_string_lossy()) };
    let found = crate::pe::current()
        .filter(|m| m.base == h)
        .and_then(|m| name.as_deref().and_then(|n| m.export_addr(n)));
    if found.is_none() {
        trace!("GetProcAddress({h:#x}, {name:?}): not found");
        set_error(ERROR_PROC_NOT_FOUND);
    }
    found.unwrap_or(0)
}
unsafe extern "win64" fn LoadLibraryExW(name: *const u16, _: Handle, _: u32) -> Handle {
    // The C runtime probes for optional system DLLs and copes with their absence.
    trace!("LoadLibraryExW({:?}): not available", unsafe { wstr(name) });
    set_error(ERROR_MOD_NOT_FOUND);
    0
}
unsafe extern "win64" fn FreeLibrary(_: Handle) -> Bool {
    1
}

// --------------------------------------------------------------------------------------------------- heap

/// Every block carries its size in a 16-byte header, so `HeapSize` is exact and blocks stay 16-byte aligned.
const HDR: usize = 16;
const HEAP_ZERO_MEMORY: u32 = 0x08;
const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 0x10;

unsafe extern "win64" fn GetProcessHeap() -> Handle {
    0x7000
}
unsafe extern "win64" fn HeapAlloc(_: Handle, flags: u32, size: usize) -> *mut u8 {
    unsafe {
        let p = if flags & HEAP_ZERO_MEMORY != 0 { libc::calloc(1, size + HDR) } else { libc::malloc(size + HDR) }
            as *mut u8;
        if p.is_null() {
            return p;
        }
        *(p as *mut usize) = size;
        p.add(HDR)
    }
}
unsafe extern "win64" fn HeapFree(_: Handle, _: u32, p: *mut u8) -> Bool {
    if !p.is_null() {
        unsafe { libc::free(p.sub(HDR).cast()) };
    }
    1
}
unsafe extern "win64" fn HeapSize(_: Handle, _: u32, p: *const u8) -> usize {
    if p.is_null() { usize::MAX } else { unsafe { *(p.sub(HDR) as *const usize) } }
}
unsafe extern "win64" fn HeapReAlloc(h: Handle, flags: u32, p: *mut u8, size: usize) -> *mut u8 {
    if p.is_null() {
        return unsafe { HeapAlloc(h, flags, size) };
    }
    if flags & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
        return std::ptr::null_mut();
    }
    unsafe {
        let old = *(p.sub(HDR) as *const usize);
        let q = libc::realloc(p.sub(HDR).cast(), size + HDR) as *mut u8;
        if q.is_null() {
            return q;
        }
        *(q as *mut usize) = size;
        if flags & HEAP_ZERO_MEMORY != 0 && size > old {
            std::ptr::write_bytes(q.add(HDR + old), 0, size - old);
        }
        q.add(HDR)
    }
}

// ------------------------------------------------------------------------------------- locks and conditions

/// A CRITICAL_SECTION (40 bytes) holds a pointer to a recursive pthread mutex in its first field.
unsafe fn cs_mutex(cs: *mut usize) -> *mut libc::pthread_mutex_t {
    unsafe { *cs as *mut libc::pthread_mutex_t }
}
unsafe extern "win64" fn InitializeCriticalSectionEx(cs: *mut usize, _: u32, _: u32) -> Bool {
    unsafe {
        let m = Box::into_raw(Box::new(std::mem::zeroed::<libc::pthread_mutex_t>()));
        let mut a: libc::pthread_mutexattr_t = std::mem::zeroed();
        libc::pthread_mutexattr_init(&mut a);
        libc::pthread_mutexattr_settype(&mut a, libc::PTHREAD_MUTEX_RECURSIVE);
        libc::pthread_mutex_init(m, &a);
        libc::pthread_mutexattr_destroy(&mut a);
        std::ptr::write_bytes(cs.cast::<u8>(), 0, 40);
        *cs = m as usize;
    }
    1
}
unsafe extern "win64" fn InitializeCriticalSectionAndSpinCount(cs: *mut usize, spin: u32) -> Bool {
    unsafe { InitializeCriticalSectionEx(cs, spin, 0) }
}
unsafe extern "win64" fn DeleteCriticalSection(cs: *mut usize) {
    unsafe {
        let m = cs_mutex(cs);
        if !m.is_null() {
            libc::pthread_mutex_destroy(m);
            drop(Box::from_raw(m));
            *cs = 0;
        }
    }
}
unsafe extern "win64" fn EnterCriticalSection(cs: *mut usize) {
    unsafe { libc::pthread_mutex_lock(cs_mutex(cs)) };
}
unsafe extern "win64" fn LeaveCriticalSection(cs: *mut usize) {
    unsafe { libc::pthread_mutex_unlock(cs_mutex(cs)) };
}

fn futex_wait(word: &AtomicU32, expected: u32, timeout_ms: Option<u32>) -> bool {
    let ts = timeout_ms.map(|ms| libc::timespec { tv_sec: (ms / 1000) as i64, tv_nsec: (ms % 1000) as i64 * 1_000_000 });
    let tp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: `word` is a live 4-byte aligned atomic.
    let r = unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG, expected, tp) };
    !(r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ETIMEDOUT))
}
fn futex_wake(word: &AtomicU32, n: i32) {
    // SAFETY: as above.
    unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, n) };
}

/// An SRWLOCK (pointer-sized, zero = unlocked) used only exclusively: a futex mutex on its low 32 bits
/// (0 free, 1 held, 2 held with waiters).
unsafe fn word<'a>(p: *mut usize) -> &'a AtomicU32 {
    unsafe { AtomicU32::from_ptr(p.cast()) }
}
unsafe extern "win64" fn AcquireSRWLockExclusive(lock: *mut usize) {
    let w = unsafe { word(lock) };
    if w.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
        return;
    }
    while w.swap(2, Ordering::Acquire) != 0 {
        futex_wait(w, 2, None);
    }
}
unsafe extern "win64" fn ReleaseSRWLockExclusive(lock: *mut usize) {
    let w = unsafe { word(lock) };
    if w.swap(0, Ordering::Release) == 2 {
        futex_wake(w, 1);
    }
}
/// A CONDITION_VARIABLE (pointer-sized) is a sequence number on its low 32 bits.
unsafe extern "win64" fn SleepConditionVariableSRW(cv: *mut usize, lock: *mut usize, ms: u32, _: u32) -> Bool {
    let c = unsafe { word(cv) };
    let seq = c.load(Ordering::Relaxed);
    unsafe { ReleaseSRWLockExclusive(lock) };
    let woke = futex_wait(c, seq, (ms != u32::MAX).then_some(ms));
    unsafe { AcquireSRWLockExclusive(lock) };
    if !woke {
        set_error(ERROR_TIMEOUT);
    }
    woke as Bool
}
unsafe extern "win64" fn WakeAllConditionVariable(cv: *mut usize) {
    let c = unsafe { word(cv) };
    c.fetch_add(1, Ordering::Release);
    futex_wake(c, i32::MAX);
}

/// The C runtime's lock-free list of freed blocks: only ever created and flushed, so it stays empty.
unsafe extern "win64" fn InitializeSListHead(head: *mut u8) {
    unsafe { std::ptr::write_bytes(head, 0, 16) };
}
unsafe extern "win64" fn InterlockedFlushSList(head: *mut usize) -> usize {
    unsafe { std::sync::atomic::AtomicUsize::from_ptr(head) }.swap(0, Ordering::AcqRel)
}

// ------------------------------------------------------------------------------ thread and fiber local slots

const SLOTS: usize = 128;
const OUT_OF_INDEXES: u32 = u32::MAX;

thread_local! {
    static FLS: RefCell<[usize; SLOTS]> = const { RefCell::new([0; SLOTS]) };
    static TLS: RefCell<[usize; SLOTS]> = const { RefCell::new([0; SLOTS]) };
}

fn alloc_slot(next: &AtomicUsize) -> u32 {
    let i = next.fetch_add(1, Ordering::Relaxed);
    if i < SLOTS { i as u32 } else { OUT_OF_INDEXES }
}

unsafe extern "win64" fn FlsAlloc(_callback: usize) -> u32 {
    // Callbacks would run at thread exit; the DLL's threads live as long as the process.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    alloc_slot(&NEXT)
}
unsafe extern "win64" fn FlsFree(_: u32) -> Bool {
    1
}
unsafe extern "win64" fn FlsGetValue(i: u32) -> usize {
    FLS.with_borrow(|s| s.get(i as usize).copied().unwrap_or(0))
}
unsafe extern "win64" fn FlsSetValue(i: u32, v: usize) -> Bool {
    FLS.with_borrow_mut(|s| s.get_mut(i as usize).map(|x| *x = v).is_some()) as Bool
}
unsafe extern "win64" fn TlsAlloc() -> u32 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    alloc_slot(&NEXT)
}
unsafe extern "win64" fn TlsFree(_: u32) -> Bool {
    1
}
unsafe extern "win64" fn TlsGetValue(i: u32) -> usize {
    set_error(0);
    TLS.with_borrow(|s| s.get(i as usize).copied().unwrap_or(0))
}
unsafe extern "win64" fn TlsSetValue(i: u32, v: usize) -> Bool {
    TLS.with_borrow_mut(|s| s.get_mut(i as usize).map(|x| *x = v).is_some()) as Bool
}

// ---------------------------------------------------------------------------------- code pages and locale

unsafe extern "win64" fn GetACP() -> u32 {
    CP_UTF8
}
unsafe extern "win64" fn GetOEMCP() -> u32 {
    CP_UTF8
}
unsafe extern "win64" fn GetConsoleOutputCP() -> u32 {
    CP_UTF8
}
unsafe extern "win64" fn IsValidCodePage(cp: u32) -> Bool {
    matches!(cp, CP_UTF8 | 1252 | 437 | 20127) as Bool
}
/// CPINFO: MaxCharSize, DefaultChar[2], LeadByte[12].
unsafe extern "win64" fn GetCPInfo(cp: u32, info: *mut u8) -> Bool {
    unsafe {
        std::ptr::write_bytes(info, 0, 18);
        *(info as *mut u32) = if cp == CP_UTF8 { 4 } else { 1 };
        *info.add(4) = b'?';
    }
    1
}
unsafe extern "win64" fn GetUserDefaultLCID() -> u32 {
    0x409
}
unsafe extern "win64" fn IsValidLocale(_: u32, _: u32) -> Bool {
    1
}
unsafe extern "win64" fn EnumSystemLocalesW(_: usize, _: u32) -> Bool {
    1
}
unsafe extern "win64" fn GetLocaleInfoW(lcid: u32, kind: u32, _: *mut u16, _: i32) -> i32 {
    trace!("GetLocaleInfoW({lcid:#x}, {kind:#x}): not available");
    set_error(ERROR_FILE_NOT_FOUND);
    0
}

unsafe fn decode(cp: u32, src: &[u8]) -> Vec<u16> {
    if cp == CP_UTF8 {
        String::from_utf8_lossy(src).encode_utf16().collect()
    } else {
        src.iter().map(|&b| b as u16).collect()
    }
}

unsafe extern "win64" fn MultiByteToWideChar(
    cp: u32,
    _: u32,
    src: *const u8,
    len: i32,
    dst: *mut u16,
    cap: i32,
) -> i32 {
    let len = if len < 0 { (unsafe { libc::strlen(src.cast()) }) + 1 } else { len as usize };
    let w = unsafe { decode(cp, std::slice::from_raw_parts(src, len)) };
    if cap == 0 {
        return w.len() as i32;
    }
    if w.len() > cap as usize {
        set_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), dst, w.len()) };
    w.len() as i32
}

unsafe extern "win64" fn WideCharToMultiByte(
    cp: u32,
    _: u32,
    src: *const u16,
    len: i32,
    dst: *mut u8,
    cap: i32,
    _: *const c_char,
    used_default: *mut Bool,
) -> i32 {
    let len = if len < 0 { (unsafe { wlen(src) }) + 1 } else { len as usize };
    let w = unsafe { std::slice::from_raw_parts(src, len) };
    let mut lossy = false;
    let bytes: Vec<u8> = if cp == CP_UTF8 {
        String::from_utf16_lossy(w).into_bytes()
    } else {
        w.iter()
            .map(|&c| {
                if c < 0x100 {
                    c as u8
                } else {
                    lossy = true;
                    b'?'
                }
            })
            .collect()
    };
    if !used_default.is_null() {
        unsafe { *used_default = lossy as Bool };
    }
    if cap == 0 {
        return bytes.len() as i32;
    }
    if bytes.len() > cap as usize {
        set_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
    bytes.len() as i32
}

/// CT_CTYPE1 classes of a UTF-16 unit (ASCII rules; everything else is "alpha" so it is never mistaken for
/// a separator).
fn ctype1(c: u16) -> u16 {
    const UPPER: u16 = 0x1;
    const LOWER: u16 = 0x2;
    const DIGIT: u16 = 0x4;
    const SPACE: u16 = 0x8;
    const PUNCT: u16 = 0x10;
    const CNTRL: u16 = 0x20;
    const BLANK: u16 = 0x40;
    const XDIGIT: u16 = 0x80;
    const ALPHA: u16 = 0x100;
    if c >= 0x80 {
        return ALPHA;
    }
    let b = c as u8;
    let mut t = 0;
    if b.is_ascii_uppercase() {
        t |= UPPER | ALPHA;
    }
    if b.is_ascii_lowercase() {
        t |= LOWER | ALPHA;
    }
    if b.is_ascii_digit() {
        t |= DIGIT;
    }
    if b.is_ascii_hexdigit() {
        t |= XDIGIT;
    }
    if matches!(b, b' ' | b'\t'..=b'\r') {
        t |= SPACE;
    }
    if matches!(b, b' ' | b'\t') {
        t |= BLANK;
    }
    if b.is_ascii_punctuation() {
        t |= PUNCT;
    }
    if b.is_ascii_control() {
        t |= CNTRL;
    }
    t
}

unsafe extern "win64" fn GetStringTypeW(kind: u32, src: *const u16, len: i32, out: *mut u16) -> Bool {
    if kind != 1 {
        return 0;
    }
    let len = if len < 0 { (unsafe { wlen(src) }) + 1 } else { len as usize };
    for i in 0..len {
        unsafe { *out.add(i) = ctype1(*src.add(i)) };
    }
    1
}

const LCMAP_LOWERCASE: u32 = 0x100;
const LCMAP_UPPERCASE: u32 = 0x200;

unsafe fn lcmap(flags: u32, src: *const u16, len: i32, dst: *mut u16, cap: i32) -> i32 {
    let len = if len < 0 { (unsafe { wlen(src) }) + 1 } else { len as usize };
    if cap == 0 {
        return len as i32;
    }
    if len > cap as usize {
        set_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    for i in 0..len {
        let c = unsafe { *src.add(i) };
        let m = if c < 0x80 {
            let b = c as u8;
            if flags & LCMAP_LOWERCASE != 0 {
                b.to_ascii_lowercase() as u16
            } else if flags & LCMAP_UPPERCASE != 0 {
                b.to_ascii_uppercase() as u16
            } else {
                c
            }
        } else {
            c
        };
        unsafe { *dst.add(i) = m };
    }
    len as i32
}
unsafe extern "win64" fn LCMapStringW(_: u32, flags: u32, src: *const u16, len: i32, dst: *mut u16, cap: i32) -> i32 {
    unsafe { lcmap(flags, src, len, dst, cap) }
}
unsafe extern "win64" fn LCMapStringEx(
    _: *const u16,
    flags: u32,
    src: *const u16,
    len: i32,
    dst: *mut u16,
    cap: i32,
    _: usize,
    _: usize,
    _: usize,
) -> i32 {
    unsafe { lcmap(flags, src, len, dst, cap) }
}

// ------------------------------------------------------------------------------------------ files, console

const STD_IN: Handle = 0x10;
const STD_OUT: Handle = 0x11;
const STD_ERR: Handle = 0x12;

fn files() -> &'static Mutex<HashMap<Handle, File>> {
    static F: OnceLock<Mutex<HashMap<Handle, File>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

unsafe extern "win64" fn GetStdHandle(which: u32) -> Handle {
    match which as i32 {
        -10 => STD_IN,
        -11 => STD_OUT,
        -12 => STD_ERR,
        _ => INVALID_HANDLE,
    }
}
unsafe extern "win64" fn SetStdHandle(_: u32, _: Handle) -> Bool {
    1
}
unsafe extern "win64" fn GetFileType(h: Handle) -> u32 {
    match h {
        STD_IN | STD_OUT | STD_ERR => 2, // FILE_TYPE_CHAR
        _ if files().lock().unwrap().contains_key(&h) => 1,
        _ => 0,
    }
}
unsafe extern "win64" fn GetConsoleMode(_: Handle, _: *mut u32) -> Bool {
    0
}
unsafe extern "win64" fn ReadConsoleW(_: Handle, _: *mut u16, _: u32, read: *mut u32, _: usize) -> Bool {
    if !read.is_null() {
        unsafe { *read = 0 };
    }
    0
}
unsafe extern "win64" fn WriteConsoleW(_: Handle, buf: *const u16, n: u32, written: *mut u32, _: usize) -> Bool {
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(buf, n as usize) });
    trace!("console: {}", s.trim_end());
    if !written.is_null() {
        unsafe { *written = n };
    }
    1
}

unsafe extern "win64" fn CreateFileW(
    name: *const u16,
    access: u32,
    _share: u32,
    _: usize,
    disposition: u32,
    _: u32,
    _: Handle,
) -> Handle {
    let Some(name) = (unsafe { wstr(name) }) else {
        set_error(ERROR_PATH_NOT_FOUND);
        return INVALID_HANDLE;
    };
    let path = linux_path(&name);
    let write = access & 0x4000_0000 != 0; // GENERIC_WRITE
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    match disposition {
        1 => o.write(true).create_new(true),             // CREATE_NEW
        2 => o.write(true).create(true).truncate(true),  // CREATE_ALWAYS
        4 => o.write(true).create(true),                 // OPEN_ALWAYS
        5 => o.write(true).truncate(true),               // TRUNCATE_EXISTING
        _ => o.write(write),                             // OPEN_EXISTING
    };
    match o.open(&path) {
        Ok(f) => {
            static NEXT: AtomicUsize = AtomicUsize::new(0x1000);
            let h = NEXT.fetch_add(4, Ordering::Relaxed);
            files().lock().unwrap().insert(h, f);
            trace!("CreateFileW({path}) = {h:#x}");
            h
        }
        Err(e) => {
            trace!("CreateFileW({path}): {e}");
            set_error(if e.kind() == std::io::ErrorKind::NotFound { ERROR_FILE_NOT_FOUND } else { 5 });
            INVALID_HANDLE
        }
    }
}

fn with_file<T>(h: Handle, f: impl FnOnce(&mut File) -> std::io::Result<T>) -> Option<T> {
    let mut files = files().lock().unwrap();
    let Some(file) = files.get_mut(&h) else {
        set_error(ERROR_INVALID_HANDLE);
        return None;
    };
    f(file).map_err(|e| set_error(e.raw_os_error().unwrap_or(1) as u32)).ok()
}

unsafe extern "win64" fn CloseHandle(h: Handle) -> Bool {
    files().lock().unwrap().remove(&h);
    1
}
unsafe extern "win64" fn ReadFile(h: Handle, buf: *mut u8, n: u32, read: *mut u32, _: usize) -> Bool {
    let r = with_file(h, |f| f.read(unsafe { std::slice::from_raw_parts_mut(buf, n as usize) }));
    if !read.is_null() {
        unsafe { *read = r.unwrap_or(0) as u32 };
    }
    r.is_some() as Bool
}
unsafe extern "win64" fn WriteFile(h: Handle, buf: *const u8, n: u32, written: *mut u32, _: usize) -> Bool {
    let data = unsafe { std::slice::from_raw_parts(buf, n as usize) };
    let ok = match h {
        STD_OUT | STD_ERR => {
            trace!("stdout: {}", String::from_utf8_lossy(data).trim_end());
            true
        }
        _ => with_file(h, |f| f.write_all(data)).is_some(),
    };
    if !written.is_null() {
        unsafe { *written = if ok { n } else { 0 } };
    }
    ok as Bool
}
unsafe extern "win64" fn FlushFileBuffers(_: Handle) -> Bool {
    1
}
unsafe extern "win64" fn GetFileSizeEx(h: Handle, size: *mut i64) -> Bool {
    match with_file(h, |f| f.metadata()) {
        Some(m) => {
            unsafe { *size = m.len() as i64 };
            1
        }
        None => 0,
    }
}
unsafe extern "win64" fn SetFilePointerEx(h: Handle, dist: i64, new: *mut i64, method: u32) -> Bool {
    let to = match method {
        0 => SeekFrom::Start(dist as u64),
        1 => SeekFrom::Current(dist),
        _ => SeekFrom::End(dist),
    };
    match with_file(h, |f| f.seek(to)) {
        Some(p) => {
            if !new.is_null() {
                unsafe { *new = p as i64 };
            }
            1
        }
        None => 0,
    }
}
unsafe extern "win64" fn SetEndOfFile(h: Handle) -> Bool {
    with_file(h, |f| {
        let p = f.stream_position()?;
        f.set_len(p)
    })
    .is_some() as Bool
}
unsafe extern "win64" fn GetFileAttributesW(name: *const u16) -> u32 {
    let path = unsafe { wstr(name) }.map(|n| linux_path(&n)).unwrap_or_default();
    match std::fs::metadata(&path) {
        Ok(m) if m.is_dir() => 0x10,
        Ok(_) => 0x80,
        Err(_) => {
            trace!("GetFileAttributesW({path}): not found");
            set_error(ERROR_FILE_NOT_FOUND);
            u32::MAX
        }
    }
}
unsafe extern "win64" fn FindFirstFileExW(name: *const u16, _: u32, _: *mut u8, _: u32, _: usize, _: u32) -> Handle {
    trace!("FindFirstFileExW({:?}): not available", unsafe { wstr(name) });
    set_error(ERROR_FILE_NOT_FOUND);
    INVALID_HANDLE
}
unsafe extern "win64" fn FindNextFileW(_: Handle, _: *mut u8) -> Bool {
    set_error(ERROR_NO_MORE_FILES);
    0
}
unsafe extern "win64" fn FindClose(_: Handle) -> Bool {
    1
}

/// `PathCchAddBackslash`: S_OK when added, S_FALSE when already there.
unsafe extern "win64" fn PathCchAddBackslash(path: *mut u16, cap: usize) -> i32 {
    let n = unsafe { wlen(path) };
    if n > 0 && unsafe { *path.add(n - 1) } == b'\\' as u16 {
        return 1;
    }
    if n + 2 > cap {
        return 0x8007_007au32 as i32; // HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)
    }
    unsafe {
        *path.add(n) = b'\\' as u16;
        *path.add(n + 1) = 0;
    }
    0
}
/// `PathCchRemoveFileSpec`: cut the last path component.
unsafe extern "win64" fn PathCchRemoveFileSpec(path: *mut u16, _: usize) -> i32 {
    let n = unsafe { wlen(path) };
    let s = unsafe { std::slice::from_raw_parts(path, n) };
    match s.iter().rposition(|&c| c == b'\\' as u16 || c == b'/' as u16) {
        Some(i) => {
            unsafe { *path.add(i) = 0 };
            0
        }
        None => 1,
    }
}

// ------------------------------------------------------------------------------------------------ registry

const HKEY_DTS: Handle = 0x5100;
const DTS_KEY: &str = r"SOFTWARE\DTS\APO";

unsafe extern "win64" fn RegOpenKeyExW(root: Handle, sub: *const u16, _: u32, _: u32, out: *mut Handle) -> i32 {
    let sub = unsafe { wstr(sub) }.unwrap_or_default();
    if sub.eq_ignore_ascii_case(DTS_KEY) {
        unsafe { *out = HKEY_DTS };
        return 0;
    }
    trace!("RegOpenKeyExW({root:#x}, {sub}): no such key");
    ERROR_FILE_NOT_FOUND as i32
}
unsafe extern "win64" fn RegCloseKey(_: Handle) -> i32 {
    0
}
unsafe extern "win64" fn RegQueryValueExW(
    key: Handle,
    name: *const u16,
    _: *mut u32,
    kind: *mut u32,
    data: *mut u8,
    size: *mut u32,
) -> i32 {
    let name = unsafe { wstr(name) }.unwrap_or_default();
    let value = match crate::pe::current() {
        Some(m) if key == HKEY_DTS && name.eq_ignore_ascii_case("DriverStorePath") => {
            m.driver_store.to_string_lossy().into_owned()
        }
        _ => {
            trace!("RegQueryValueExW({key:#x}, {name}): no such value");
            return ERROR_FILE_NOT_FOUND as i32;
        }
    };
    trace!("RegQueryValueExW({name}) = {value}");
    let bytes: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    unsafe {
        if !kind.is_null() {
            *kind = 1; // REG_SZ
        }
        if size.is_null() {
            return if data.is_null() { 0 } else { ERROR_INSUFFICIENT_BUFFER as i32 };
        }
        let cap = *size as usize;
        *size = bytes.len() as u32;
        if data.is_null() {
            return 0;
        }
        if cap < bytes.len() {
            return ERROR_MORE_DATA as i32;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    #[test]
    fn every_import_of_the_engine_resolves() {
        // The full import list of dtstech64.dll 1.16.4 (what `pe::map` binds); one missing name and the DLL
        // would not load.
        for f in [
            "AcquireSRWLockExclusive", "CloseHandle", "CreateFileW", "GetProcessHeap", "HeapAlloc", "HeapFree",
            "HeapReAlloc", "HeapSize", "MultiByteToWideChar", "WideCharToMultiByte", "TlsAlloc", "FlsAlloc",
            "SleepConditionVariableSRW", "WakeAllConditionVariable", "RtlUnwindEx", "GetStringTypeW",
        ] {
            assert!(resolve("kernel32.dll", f).is_some(), "{f}");
        }
        assert!(resolve("advapi32.dll", "RegQueryValueExW").is_some());
        assert!(resolve("api-ms-win-core-path-l1-1-0.dll", "PathCchRemoveFileSpec").is_some());
        assert_eq!(resolve("kernel32.dll", "CreateProcessW"), None);
        assert_eq!(resolve("user32.dll", "MessageBoxW"), None);
    }

    #[test]
    fn paths() {
        assert_eq!(linux_path(r"\\?\/home/u/dts\file.bin"), "/home/u/dts/file.bin");
        assert_eq!(linux_path(r"/a/b\c"), "/a/b/c");
        let mut buf = [0u16; 16];
        unsafe {
            assert_eq!(put_w(buf.as_mut_ptr(), 4, "abc"), Some(3));
            assert_eq!(wstr(buf.as_ptr()).as_deref(), Some("abc"));
            assert_eq!(put_w(buf.as_mut_ptr(), 3, "abc"), None, "no room for the NUL");
            assert_eq!(put_w(std::ptr::null_mut(), 9, "abc"), None);
            assert_eq!(wstr(std::ptr::null()), None);
            // PathCch: add a backslash once, then cut components.
            let mut p = [0u16; 32];
            p[..w("C:\\dir\\f.bin").len()].copy_from_slice(&w("C:\\dir\\f.bin"));
            assert_eq!(PathCchRemoveFileSpec(p.as_mut_ptr(), 32), 0);
            assert_eq!(wstr(p.as_ptr()).as_deref(), Some("C:\\dir"));
            assert_eq!(PathCchAddBackslash(p.as_mut_ptr(), 32), 0);
            assert_eq!(wstr(p.as_ptr()).as_deref(), Some("C:\\dir\\"));
            assert_eq!(PathCchAddBackslash(p.as_mut_ptr(), 32), 1, "S_FALSE: already there");
            let mut tight = w("ab");
            assert_eq!(PathCchAddBackslash(tight.as_mut_ptr(), 3), 0x8007_007au32 as i32);
            let mut name = w("file");
            assert_eq!(PathCchRemoveFileSpec(name.as_mut_ptr(), 5), 1, "nothing to remove");
            let mut sys = [0u16; 32];
            assert_eq!(GetSystemDirectoryW(sys.as_mut_ptr(), 32), 19);
            assert_eq!(GetSystemDirectoryW(sys.as_mut_ptr(), 5), 20, "size needed, with the NUL");
        }
    }

    #[test]
    fn heap() {
        unsafe {
            let h = GetProcessHeap();
            let p = HeapAlloc(h, HEAP_ZERO_MEMORY, 100);
            assert!(!p.is_null() && (p as usize).is_multiple_of(16));
            assert_eq!(HeapSize(h, 0, p), 100);
            assert!(std::slice::from_raw_parts(p, 100).iter().all(|&b| b == 0));
            std::ptr::write_bytes(p, 0xab, 100);
            let q = HeapReAlloc(h, HEAP_ZERO_MEMORY, p, 300);
            assert_eq!(HeapSize(h, 0, q), 300);
            let s = std::slice::from_raw_parts(q, 300);
            assert!(s[..100].iter().all(|&b| b == 0xab), "contents kept");
            assert!(s[100..].iter().all(|&b| b == 0), "growth zeroed");
            assert!(HeapReAlloc(h, HEAP_REALLOC_IN_PLACE_ONLY, q, 400).is_null());
            let r = HeapReAlloc(h, 0, q, 10);
            assert_eq!(HeapSize(h, 0, r), 10);
            assert_eq!(HeapFree(h, 0, r), 1);
            assert_eq!(HeapFree(h, 0, std::ptr::null_mut()), 1);
            assert_eq!(HeapSize(h, 0, std::ptr::null()), usize::MAX);
            let n = HeapReAlloc(h, 0, std::ptr::null_mut(), 8);
            assert_eq!(HeapSize(h, 0, n), 8);
            HeapFree(h, 0, n);
            let mut cs = [0usize; 5];
            assert_eq!(InitializeCriticalSectionAndSpinCount(cs.as_mut_ptr(), 4000), 1);
            EnterCriticalSection(cs.as_mut_ptr());
            EnterCriticalSection(cs.as_mut_ptr()); // recursive, as on Windows
            LeaveCriticalSection(cs.as_mut_ptr());
            LeaveCriticalSection(cs.as_mut_ptr());
            DeleteCriticalSection(cs.as_mut_ptr());
            assert_eq!(cs[0], 0);
            DeleteCriticalSection(cs.as_mut_ptr()); // twice is harmless
        }
    }

    #[test]
    fn srw_lock_and_condition_variable() {
        use std::sync::Arc;
        struct Shared {
            lock: std::cell::UnsafeCell<usize>,
            cv: std::cell::UnsafeCell<usize>,
            value: std::cell::UnsafeCell<u32>,
        }
        unsafe impl Sync for Shared {}
        let s = Arc::new(Shared { lock: 0.into(), cv: 0.into(), value: 0.into() });
        // Mutual exclusion: 4 threads × 10000 unsynchronized increments under the lock.
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let s = s.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        unsafe {
                            AcquireSRWLockExclusive(s.lock.get());
                            *s.value.get() += 1;
                            ReleaseSRWLockExclusive(s.lock.get());
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(unsafe { *s.value.get() }, 40_000);
        // A waiter is woken by WakeAll.
        let s2 = s.clone();
        let waiter = std::thread::spawn(move || unsafe {
            AcquireSRWLockExclusive(s2.lock.get());
            while *s2.value.get() != 0 {
                assert_eq!(SleepConditionVariableSRW(s2.cv.get(), s2.lock.get(), 5000, 0), 1);
            }
            ReleaseSRWLockExclusive(s2.lock.get());
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        unsafe {
            AcquireSRWLockExclusive(s.lock.get());
            *s.value.get() = 0;
            ReleaseSRWLockExclusive(s.lock.get());
            WakeAllConditionVariable(s.cv.get());
        }
        waiter.join().unwrap();
        // Timeout.
        unsafe {
            AcquireSRWLockExclusive(s.lock.get());
            let t = std::time::Instant::now();
            assert_eq!(SleepConditionVariableSRW(s.cv.get(), s.lock.get(), 30, 0), 0);
            assert!(t.elapsed() >= std::time::Duration::from_millis(25));
            assert_eq!(GetLastError(), ERROR_TIMEOUT);
            ReleaseSRWLockExclusive(s.lock.get());
        }
        let mut head = [7usize, 9];
        unsafe {
            InitializeSListHead(head.as_mut_ptr().cast());
            assert_eq!(head, [0, 0]);
            head[0] = 42;
            assert_eq!(InterlockedFlushSList(head.as_mut_ptr()), 42);
            assert_eq!(head[0], 0);
        }
    }

    #[test]
    fn thread_and_fiber_slots_are_per_thread() {
        unsafe {
            let (t, f) = (TlsAlloc(), FlsAlloc(0));
            assert!(t < SLOTS as u32 && f < SLOTS as u32);
            assert_eq!(TlsSetValue(t, 11), 1);
            assert_eq!(FlsSetValue(f, 22), 1);
            assert_eq!((TlsGetValue(t), FlsGetValue(f)), (11, 22));
            let other = std::thread::spawn(move || (TlsGetValue(t), FlsGetValue(f))).join().unwrap();
            assert_eq!(other, (0, 0), "other threads start empty");
            assert_eq!(TlsSetValue(OUT_OF_INDEXES, 1), 0);
            assert_eq!(FlsSetValue(OUT_OF_INDEXES, 1), 0);
            assert_eq!(TlsGetValue(OUT_OF_INDEXES), 0);
            assert_eq!((TlsFree(t), FlsFree(f)), (1, 1));
        }
        let next = AtomicUsize::new(SLOTS - 1);
        assert_eq!(alloc_slot(&next), SLOTS as u32 - 1);
        assert_eq!(alloc_slot(&next), OUT_OF_INDEXES, "no slot past the table");
    }

    #[test]
    fn code_pages() {
        unsafe {
            assert_eq!((GetACP(), GetOEMCP(), GetConsoleOutputCP()), (CP_UTF8, CP_UTF8, CP_UTF8));
            assert_eq!((IsValidCodePage(CP_UTF8), IsValidCodePage(1252), IsValidCodePage(932)), (1, 1, 0));
            let mut info = [0xffu8; 18];
            GetCPInfo(CP_UTF8, info.as_mut_ptr());
            assert_eq!((u32::from_le_bytes(info[..4].try_into().unwrap()), info[4], info[17]), (4, b'?', 0));
            GetCPInfo(1252, info.as_mut_ptr());
            assert_eq!(info[0], 1);
            // UTF-8 ⇄ UTF-16, with sizes asked first, as the C runtime does.
            let src = "Olá ♫\0";
            let n = MultiByteToWideChar(CP_UTF8, 0, src.as_ptr(), -1, std::ptr::null_mut(), 0);
            assert_eq!(n, 6);
            let mut wide = vec![0u16; n as usize];
            assert_eq!(MultiByteToWideChar(CP_UTF8, 0, src.as_ptr(), -1, wide.as_mut_ptr(), n), 6);
            assert_eq!(wide, w("Olá ♫"));
            assert_eq!(MultiByteToWideChar(CP_UTF8, 0, src.as_ptr(), -1, wide.as_mut_ptr(), 2), 0);
            assert_eq!(GetLastError(), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(MultiByteToWideChar(1252, 0, [0xe1u8].as_ptr(), 1, wide.as_mut_ptr(), 6), 1);
            assert_eq!(wide[0], 0xe1);
            let mut used = 9;
            let m = WideCharToMultiByte(CP_UTF8, 0, w("Olá ♫").as_ptr(), -1, std::ptr::null_mut(), 0, std::ptr::null(), &mut used);
            assert_eq!((m, used), (src.len() as i32, 0));
            let mut bytes = vec![0u8; m as usize];
            WideCharToMultiByte(CP_UTF8, 0, w("Olá ♫").as_ptr(), -1, bytes.as_mut_ptr(), m, std::ptr::null(), std::ptr::null_mut());
            assert_eq!(bytes, src.as_bytes());
            assert_eq!(WideCharToMultiByte(CP_UTF8, 0, w("abc").as_ptr(), 3, bytes.as_mut_ptr(), 2, std::ptr::null(), std::ptr::null_mut()), 0);
            let mut one = [0u8; 4];
            assert_eq!(WideCharToMultiByte(1252, 0, w("a♫").as_ptr(), 2, one.as_mut_ptr(), 4, std::ptr::null(), &mut used), 2);
            assert_eq!((&one[..2], used), (&b"a?"[..], 1));
        }
    }

    #[test]
    fn character_types_and_case_mapping() {
        unsafe {
            let s = w("aZ5 \t,\x01é");
            let mut t = [0u16; 9];
            assert_eq!(GetStringTypeW(1, s.as_ptr(), -1, t.as_mut_ptr()), 1);
            assert_eq!(t[0], 0x2 | 0x100 | 0x80, "a: lower, alpha, hex");
            assert_eq!(t[1], 0x1 | 0x100);
            assert_eq!(t[2], 0x4 | 0x80);
            assert_eq!(t[3], 0x8 | 0x40);
            assert_eq!(t[4], 0x8 | 0x40 | 0x20, "tab: space, blank, control");
            assert_eq!(t[5], 0x10);
            assert_eq!(t[6], 0x20);
            assert_eq!(t[7], 0x100, "non-ASCII counts as a letter");
            assert_eq!(t[8], 0x20, "the NUL");
            assert_eq!(GetStringTypeW(2, s.as_ptr(), -1, t.as_mut_ptr()), 0, "only CT_CTYPE1");
            let src = w("MiXé");
            let mut out = [0u16; 5];
            assert_eq!(LCMapStringW(0x409, LCMAP_UPPERCASE, src.as_ptr(), -1, std::ptr::null_mut(), 0), 5);
            assert_eq!(LCMapStringW(0x409, LCMAP_UPPERCASE, src.as_ptr(), -1, out.as_mut_ptr(), 5), 5);
            assert_eq!(out.to_vec(), w("MIXé"));
            assert_eq!(LCMapStringEx(std::ptr::null(), LCMAP_LOWERCASE, src.as_ptr(), 4, out.as_mut_ptr(), 5, 0, 0, 0), 4);
            assert_eq!(&out[..4], &w("mixé")[..4]);
            assert_eq!(LCMapStringW(0, 0, src.as_ptr(), 4, out.as_mut_ptr(), 5), 4);
            assert_eq!(&out[..4], &src[..4]);
            assert_eq!(LCMapStringW(0, LCMAP_LOWERCASE, src.as_ptr(), 4, out.as_mut_ptr(), 2), 0);
            assert_eq!(GetLastError(), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!((GetUserDefaultLCID(), IsValidLocale(0x409, 1), EnumSystemLocalesW(0, 0)), (0x409, 1, 1));
            assert_eq!(GetLocaleInfoW(0x409, 1, std::ptr::null_mut(), 0), 0);
        }
    }

    #[test]
    fn files() {
        let dir = std::env::temp_dir().join(format!("predator-audio-win-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = format!("{}\\data.bin", dir.display());
        unsafe {
            let name = w(&path);
            // CREATE_NEW, then write, seek, read back, truncate.
            let h = CreateFileW(name.as_ptr(), 0xC000_0000, 0, 0, 1, 0, 0);
            assert_ne!(h, INVALID_HANDLE);
            assert_eq!(GetFileType(h), 1);
            let mut n = 0;
            assert_eq!(WriteFile(h, b"hello world".as_ptr(), 11, &mut n, 0), 1);
            assert_eq!(n, 11);
            assert_eq!(FlushFileBuffers(h), 1);
            let mut size = 0;
            assert_eq!(GetFileSizeEx(h, &mut size), 1);
            assert_eq!(size, 11);
            let mut pos = 0;
            assert_eq!(SetFilePointerEx(h, 6, &mut pos, 0), 1);
            assert_eq!(pos, 6);
            let mut buf = [0u8; 16];
            assert_eq!(ReadFile(h, buf.as_mut_ptr(), 16, &mut n, 0), 1);
            assert_eq!(&buf[..n as usize], b"world");
            assert_eq!(SetFilePointerEx(h, -6, &mut pos, 1), 1);
            assert_eq!(pos, 5);
            assert_eq!(SetEndOfFile(h), 1);
            assert_eq!(SetFilePointerEx(h, 0, &mut pos, 2), 1);
            assert_eq!(pos, 5);
            assert_eq!(SetFilePointerEx(h, 0, std::ptr::null_mut(), 0), 1);
            assert_eq!(CloseHandle(h), 1);
            assert_eq!(std::fs::read(dir.join("data.bin")).unwrap(), b"hello");
            // CREATE_NEW on an existing file fails; OPEN_EXISTING reads; attributes.
            assert_eq!(CreateFileW(name.as_ptr(), 0x4000_0000, 0, 0, 1, 0, 0), INVALID_HANDLE);
            assert_eq!(GetLastError(), 5);
            let h = CreateFileW(name.as_ptr(), 0x8000_0000, 0, 0, 3, 0, 0);
            assert_eq!(ReadFile(h, buf.as_mut_ptr(), 16, std::ptr::null_mut(), 0), 1);
            CloseHandle(h);
            assert_eq!(GetFileAttributesW(name.as_ptr()), 0x80);
            assert_eq!(GetFileAttributesW(w(&dir.display().to_string()).as_ptr()), 0x10);
            // OPEN_ALWAYS, TRUNCATE_EXISTING, CREATE_ALWAYS.
            for disposition in [4, 5, 2] {
                let h = CreateFileW(name.as_ptr(), 0x4000_0000, 0, 0, disposition, 0, 0);
                assert_ne!(h, INVALID_HANDLE, "{disposition}");
                CloseHandle(h);
            }
            assert_eq!(std::fs::metadata(dir.join("data.bin")).unwrap().len(), 0);
            // Missing files and bad handles.
            let missing = w(&format!("{}\\nope.bin", dir.display()));
            assert_eq!(CreateFileW(missing.as_ptr(), 0x8000_0000, 0, 0, 3, 0, 0), INVALID_HANDLE);
            assert_eq!(GetLastError(), ERROR_FILE_NOT_FOUND);
            assert_eq!(GetFileAttributesW(missing.as_ptr()), u32::MAX);
            assert_eq!(CreateFileW(std::ptr::null(), 0, 0, 0, 3, 0, 0), INVALID_HANDLE);
            assert_eq!(GetLastError(), ERROR_PATH_NOT_FOUND);
            assert_eq!(ReadFile(0xdead, buf.as_mut_ptr(), 1, &mut n, 0), 0);
            assert_eq!((n, GetLastError()), (0, ERROR_INVALID_HANDLE));
            assert_eq!(WriteFile(0xdead, buf.as_ptr(), 1, &mut n, 0), 0);
            assert_eq!(GetFileSizeEx(0xdead, &mut size), 0);
            assert_eq!(SetFilePointerEx(0xdead, 0, &mut pos, 0), 0);
            assert_eq!(SetEndOfFile(0xdead), 0);
            assert_eq!(GetFileType(0xdead), 0);
            assert_eq!(FindFirstFileExW(name.as_ptr(), 0, std::ptr::null_mut(), 0, 0, 0), INVALID_HANDLE);
            assert_eq!(FindNextFileW(0, std::ptr::null_mut()), 0);
            assert_eq!(GetLastError(), ERROR_NO_MORE_FILES);
            assert_eq!(FindClose(0), 1);
            // Standard handles and the console.
            let out = GetStdHandle(-11i32 as u32);
            assert_eq!((GetStdHandle(-10i32 as u32), out, GetStdHandle(-12i32 as u32)), (STD_IN, STD_OUT, STD_ERR));
            assert_eq!(GetStdHandle(7), INVALID_HANDLE);
            assert_eq!((GetFileType(out), SetStdHandle(0, 0), GetConsoleMode(out, std::ptr::null_mut())), (2, 1, 0));
            assert_eq!(WriteFile(out, b"x".as_ptr(), 1, &mut n, 0), 1);
            assert_eq!(WriteConsoleW(out, w("hi").as_ptr(), 2, &mut n, 0), 1);
            assert_eq!(n, 2);
            assert_eq!(ReadConsoleW(STD_IN, std::ptr::null_mut(), 0, &mut n, 0), 0);
            assert_eq!(n, 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_and_modules_without_a_loaded_dll() {
        unsafe {
            let mut key = 0;
            assert_eq!(RegOpenKeyExW(0x8000_0002, w(r"software\dts\apo").as_ptr(), 0, 0, &mut key), 0);
            assert_eq!(key, HKEY_DTS);
            assert_eq!(RegOpenKeyExW(0x8000_0002, w(r"SOFTWARE\Other").as_ptr(), 0, 0, &mut key), ERROR_FILE_NOT_FOUND as i32);
            assert_eq!(RegCloseKey(key), 0);
            // No module loaded in this test process: the value and the module are unknown.
            let mut size = 0;
            let r = RegQueryValueExW(HKEY_DTS, w("DriverStorePath").as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut size);
            if crate::pe::current().is_none() {
                assert_eq!(r, ERROR_FILE_NOT_FOUND as i32);
                assert_eq!(GetModuleHandleW(std::ptr::null()), 0);
                let mut h = 1;
                assert_eq!(GetModuleHandleExW(0, std::ptr::null(), &mut h), 0);
                assert_eq!(h, 0);
                assert_eq!(GetProcAddress(0, c"DTSTechCreateProcess".as_ptr()), 0);
                assert_eq!(GetLastError(), ERROR_PROC_NOT_FOUND);
                let mut buf = [1u16; 4];
                assert_eq!(GetModuleFileNameW(0, buf.as_mut_ptr(), 4), 0);
            }
            assert_eq!(LoadLibraryExW(w("kernel32.dll").as_ptr(), 0, 0), 0);
            assert_eq!(GetLastError(), ERROR_MOD_NOT_FOUND);
            assert_eq!(FreeLibrary(0), 1);
        }
    }

    #[test]
    fn process_and_environment() {
        unsafe {
            SetLastError(1234);
            assert_eq!(GetLastError(), 1234);
            assert_eq!(GetCurrentProcessId(), std::process::id());
            assert_ne!(GetCurrentThreadId(), 0);
            assert_eq!(GetCurrentProcess(), usize::MAX);
            assert_eq!(IsDebuggerPresent(), 0);
            assert_eq!((IsProcessorFeaturePresent(10), IsProcessorFeaturePresent(23)), (1, 0), "SSE2 yes, __fastfail no");
            assert_eq!((EncodePointer(0x1234), DecodePointer(0x1234)), (0x1234, 0x1234));
            let (mut a, mut b) = (0, 0);
            QueryPerformanceCounter(&mut a);
            QueryPerformanceCounter(&mut b);
            assert!(b >= a && a > 0);
            let mut ft = 0;
            GetSystemTimeAsFileTime(&mut ft);
            assert!(ft > 133_000_000_000_000_000, "after 2022 in FILETIME units");
            OutputDebugStringA(c"debug message".as_ptr());
            OutputDebugStringA(std::ptr::null());
            assert_eq!(CStr::from_ptr(GetCommandLineA()), c"dtstech");
            assert_eq!(wstr(GetCommandLineW()).as_deref(), Some("dtstech"));
            assert_eq!(*GetEnvironmentStringsW(), 0);
            assert_eq!(FreeEnvironmentStringsW(std::ptr::null()), 1);
            let mut si = [0xffu8; 104];
            GetStartupInfoW(si.as_mut_ptr());
            assert_eq!(u32::from_le_bytes(si[..4].try_into().unwrap()), 104);
            assert!(si[4..].iter().all(|&b| b == 0));
            assert_eq!(SetUnhandledExceptionFilter(0), 0);
            // VirtualProtect on a page of our own.
            let page = libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0);
            let mut old = 0;
            for prot in [0x04, 0x02, 0x20, 0x40, 0x01] {
                assert_eq!(VirtualProtect(page as usize + 8, 16, prot, &mut old), 1, "{prot:#x}");
            }
            assert_eq!(VirtualProtect(page as usize, 16, 0x04, std::ptr::null_mut()), 1);
            *(page as *mut u8) = 1; // writable again
            libc::munmap(page, 4096);
        }
    }

    /// The functions the DLL only calls when it fails fatally abort the process with a message. Checked in a
    /// child process (this test binary, running only the test below).
    #[test]
    fn fatal_paths_abort_with_a_message() {
        for which in ["ExitProcess", "RaiseException", "RtlCaptureContext", "UnhandledExceptionFilter", "TerminateProcess", "RtlUnwind", "RtlUnwindEx", "RtlVirtualUnwind", "RtlLookupFunctionEntry", "RtlPcToFileHeader"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "win::tests::fatal_child", "--include-ignored", "--nocapture"])
                .env("PREDATOR_AUDIO_FATAL", which)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{which} returned");
            assert!(err.contains(&format!("fatal: the DTS engine called {which}")), "{which}: {err}");
        }
    }

    #[test]
    #[ignore = "run by fatal_paths_abort_with_a_message"]
    fn fatal_child() {
        unsafe {
            match std::env::var("PREDATOR_AUDIO_FATAL").as_deref() {
                Ok("ExitProcess") => ExitProcess(3),
                Ok("RaiseException") => RaiseException(0xe06d_7363, 0, 0, std::ptr::null()),
                Ok("RtlCaptureContext") => RtlCaptureContext(std::ptr::null_mut()),
                Ok("UnhandledExceptionFilter") => {
                    UnhandledExceptionFilter(0);
                }
                Ok("TerminateProcess") => {
                    TerminateProcess(0, 1);
                }
                Ok("RtlUnwind") => RtlUnwind(0, 0, 0, 0),
                Ok("RtlUnwindEx") => RtlUnwindEx(0, 0, 0, 0, 0, 0),
                Ok("RtlVirtualUnwind") => {
                    RtlVirtualUnwind(0, 0, 0, 0, 0, 0, 0, 0);
                }
                Ok("RtlLookupFunctionEntry") => {
                    RtlLookupFunctionEntry(0, std::ptr::null_mut(), std::ptr::null_mut());
                }
                Ok("RtlPcToFileHeader") => {
                    RtlPcToFileHeader(0, std::ptr::null_mut());
                }
                _ => {}
            }
        }
    }
}
