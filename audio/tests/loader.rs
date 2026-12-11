//! Loads the real DTS engine of this laptop. Needs Acer's files in `~/.local/share/predator-audio/dts`
//! (`predatorctl audio setup`); without them the tests say so and pass.

use std::{ffi::CStr, path::PathBuf};

fn dts_dir() -> Option<PathBuf> {
    let d = std::env::var_os("PREDATOR_AUDIO_DTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/share/predator-audio/dts"));
    if d.join("dtstech64.dll").exists() {
        Some(d)
    } else {
        eprintln!("skipped: no DTS engine in {}", d.display());
        None
    }
}

#[test]
fn loads_engine_and_lists_eagle() {
    let Some(dir) = dts_dir() else { return };
    let m = predator_audio::pe::load(&dir.join("dtstech64.dll"), &dir).expect("load");
    m.enter();
    for name in ["DTSTechCreateProcess", "DTSTechDestroyProcess", "DTSTechEnumProcesses"] {
        assert!(m.export(name).is_some(), "{name} missing");
    }

    type Callback = unsafe extern "win64" fn(*const i8, *mut Vec<String>);
    type Enum = unsafe extern "win64" fn(Callback, *mut Vec<String>);
    unsafe extern "win64" fn collect(name: *const i8, out: *mut Vec<String>) {
        unsafe { (*out).push(CStr::from_ptr(name).to_string_lossy().into()) };
    }
    let mut names = Vec::new();
    unsafe { std::mem::transmute::<*const std::ffi::c_void, Enum>(m.export("DTSTechEnumProcesses").unwrap())(collect, &mut names) };
    assert_eq!(names, ["DTS Eagle"]);
}
