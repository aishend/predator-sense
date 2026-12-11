//! Installing Acer's files from their package. Uses the cached package when there is one (never downloads).

use predator_audio::{oem, setup};
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("predator-audio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cached() -> Option<PathBuf> {
    let p = setup::cache_dir().join(setup::PACKAGE);
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipped: no {} in {}", setup::PACKAGE, setup::cache_dir().display());
        None
    }
}

fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn sha256_of_known_data() {
    let t = TempDir::new("sha");
    let f = t.0.join("abc");
    std::fs::write(&f, "abc").unwrap();
    assert_eq!(setup::sha256(&f).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert!(matches!(setup::sha256(&t.0.join("missing")), Err(setup::Error::Io(..))));
}

#[test]
fn a_wrong_package_is_refused_and_nothing_is_touched() {
    let t = TempDir::new("wrong");
    let zip = t.0.join("fake.zip");
    std::fs::write(&zip, "not Acer's package").unwrap();
    let dest = t.0.join("dts");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("keep"), "x").unwrap();
    let e = setup::install(&zip, &dest).unwrap_err();
    assert!(matches!(e, setup::Error::Checksum { .. }), "{e}");
    assert!(e.to_string().contains(setup::SHA256));
    assert!(matches!(setup::package(Some(&zip)), Err(setup::Error::Checksum { .. })));
    assert_eq!(listing(&dest), ["keep"]);
}

#[test]
fn download_error_tells_where_to_get_the_package() {
    let msg = setup::Error::Download { package: setup::PACKAGE, reason: "curl exit status: 22".into() }.to_string();
    assert!(msg.contains(setup::SUPPORT_PAGE) && msg.contains("predator-audio setup <zip>") && msg.contains(setup::PACKAGE), "{msg}");
}

#[test]
fn installs_engine_and_tuning_from_acer_package() {
    let Some(zip) = cached() else { return };
    assert_eq!(setup::package(Some(&zip)).unwrap(), zip);
    let t = TempDir::new("install");
    let dest = t.0.join("share/predator-audio/dts");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("stale"), "old install").unwrap();
    setup::install(&zip, &dest).unwrap();
    let files = listing(&dest);
    assert!(!files.contains(&"stale".to_string()), "old files are replaced");
    for f in ["dtstech64.dll", &oem::file_name(), "dts-postprocessing_10251731.lic", "dts_hpeq_48k_10251731.bin", "dts_ctc_blob_10251731.bin"] {
        assert!(files.iter().any(|x| x == f), "{f} missing from {files:?}");
    }
    // Only this laptop's tuning, nothing else from the package.
    assert!(files.iter().all(|f| f == "dtstech64.dll" || f.contains("10251731")), "{files:?}");
    assert_eq!(files.len(), 31, "{files:?}");
    // What the config refers to is there.
    let cfg = oem::Config::load(&dest).unwrap();
    assert_eq!(cfg.modes.len(), 24);
    // No temporary folders left behind.
    assert_eq!(listing(dest.parent().unwrap()), ["dts"]);
    // Installing again over a complete install works.
    setup::install(&zip, &dest).unwrap();
    assert_eq!(listing(&dest), files);
}
