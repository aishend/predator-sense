//! Installs Acer's DTS engine and this laptop's tuning from Acer's own driver package.
//!
//! Nothing of Acer's is shipped with predator-sense: the package comes from Acer's support site, is checked
//! against the SHA-256 of the version this code was tested with, and only the files DTS needs are taken out.

use crate::oem;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

/// "XPERI DTS" 1.16.11.0 for Windows 11, from the PHN16-72 driver page.
pub const PACKAGE: &str = "XPERI DTS_XPERI_1.16.11.0_W11x64_A.zip";
pub const URL: &str =
    "https://global-download.acer.com/GDFiles/Driver/XPERI%20DTS/XPERI%20DTS_XPERI_1.16.11.0_W11x64_A.zip?acerid=639186452537632000";
pub const SHA256: &str = "47276e9ee623e2b74a7a77406fc3bf3716827697c0a7171589bc30ee026b1adb";
/// Page to download it from by hand.
pub const SUPPORT_PAGE: &str = "https://www.acer.com/us-en/support/product-support/PHN16-72";

const ENGINE: &str = "DTS_UWP_APO4x_Core_MSFT_1_16_4_0_25H2/dtstech64.dll";
const TUNING: &str = "DTS_UWP_APO4x_MSFT_Acer_EXT_1_16_11_0/Acer10251731/";

#[derive(Debug)]
pub enum Error {
    Io(PathBuf, std::io::Error),
    Checksum { path: PathBuf, package: &'static str, expected: &'static str, found: String },
    Download { package: &'static str, reason: String },
    Extract(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Checksum { path, package, expected, found } => {
                write!(f, "{} is not Acer's package {package} (SHA-256 {found}, expected {expected})", path.display())
            }
            Error::Download { package, reason } => write!(
                f,
                "could not download {package} ({reason}).\nDownload it from {SUPPORT_PAGE} (Drivers) and give the zip to the command:\n  predator-audio setup <zip>               (XPERI DTS)\n  predator-audio headphones import <zip>   (XPERI DTS Utility)"
            ),
            Error::Extract(e) => write!(f, "could not extract the DTS files: {e}"),
        }
    }
}

impl std::error::Error for Error {}

pub fn sha256(path: &Path) -> Result<String, Error> {
    let mut f = std::fs::File::open(path).map_err(|e| Error::Io(path.into(), e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::Io(path.into(), e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Check that `path` is Acer's `package`, by its SHA-256.
pub fn verify_package(path: &Path, package: &'static str, expected: &'static str) -> Result<(), Error> {
    let found = sha256(path)?;
    if found == expected { Ok(()) } else { Err(Error::Checksum { path: path.into(), package, expected, found }) }
}

/// Check that `path` has the SHA-256 `expected` (for packages other than the DTS one).
pub fn verify_sha256(path: &Path, expected: &'static str) -> Result<(), Error> {
    verify_package(path, "the expected one", expected)
}

/// Check that `path` is the DTS package this code was tested with.
pub fn verify(path: &Path) -> Result<(), Error> {
    verify_package(path, PACKAGE, SHA256)
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    base.join("predator-audio")
}

/// The DTS package: `given`, else the cached copy, else a fresh download into the cache.
pub fn package(given: Option<&Path>) -> Result<PathBuf, Error> {
    fetch(given, PACKAGE, URL, SHA256)
}

/// One of Acer's packages: `given`, else the cached copy, else a fresh download from `url` into the cache;
/// whichever it is, it must have the SHA-256 `sha`.
pub fn fetch(given: Option<&Path>, package: &'static str, url: &str, sha: &'static str) -> Result<PathBuf, Error> {
    if let Some(p) = given {
        verify_package(p, package, sha)?;
        return Ok(p.into());
    }
    let cached = cache_dir().join(package);
    if cached.exists() && verify_package(&cached, package, sha).is_ok() {
        return Ok(cached);
    }
    std::fs::create_dir_all(cache_dir()).map_err(|e| Error::Io(cache_dir(), e))?;
    let part = cached.with_extension("part");
    let download = |reason: String| Error::Download { package, reason };
    let status = Command::new("curl")
        .args(["--fail", "--location", "--silent", "--show-error", "--output"])
        .arg(&part)
        .arg(url)
        .status()
        .map_err(|e| download(format!("curl: {e}")))?;
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(download(format!("curl {status}")));
    }
    if let Err(e) = verify_package(&part, package, sha) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &cached).map_err(|e| Error::Io(cached.clone(), e))?;
    Ok(cached)
}

/// Extract the engine and the PHN16-72 tuning from `zip` into `dest`, replacing what is there.
pub fn install(zip: &Path, dest: &Path) -> Result<(), Error> {
    verify(zip)?;
    let parent = dest.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| Error::Io(parent.into(), e))?;
    let tmp = parent.join(format!(".dts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| Error::Io(tmp.clone(), e))?;
    let root = PACKAGE.trim_end_matches("_A.zip");
    let out = Command::new("unzip")
        .args(["-q", "-j", "-o"])
        .arg(zip)
        .arg(format!("{root}/{ENGINE}"))
        .arg(format!("{root}/{TUNING}*"))
        .arg("-d")
        .arg(&tmp)
        .output()
        .map_err(|e| Error::Extract(format!("unzip: {e}")))?;
    let fail = |msg: String| {
        let _ = std::fs::remove_dir_all(&tmp);
        Err(Error::Extract(msg))
    };
    if !out.status.success() {
        return fail(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    for needed in ["dtstech64.dll", &oem::file_name()] {
        if !tmp.join(needed).exists() {
            return fail(format!("{needed} is not in the package"));
        }
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(|e| Error::Io(dest.into(), e))?;
    }
    std::fs::rename(&tmp, dest).map_err(|e| Error::Io(dest.into(), e))
}
