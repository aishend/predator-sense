//! Headphone tuning from DTS's headphone database, the "Headphone tuning" of Acer's "XPERI DTS Utility".
//!
//! The DTS Sound Unbound app in that package ships two SQLite databases: one lists headphone products
//! (brand, name, kind), the other holds an HPEQ profile per product, connection (wired, Bluetooth, USB) and
//! sample rate. A profile is the same 11552-byte HPEQ blob Acer's own tuning uses, stored AES-128-ECB
//! encrypted with PKCS#7 padding. The key is not published here: `import` finds it in the app's own code by
//! trying its strings on a profile, then stores the profiles decrypted.
//!
//! The DTS engine applies a headphone profile on its MFX instance (`Eagle-HPEQ Blob 48k/44k`); Acer's
//! configuration only sets a neutral profile on SFX, where the engine ignores it.
//!
//! Layout under [`dir`]: `catalog.json` (the products and their profile numbers) and
//! `profiles/<number>_48k.bin` / `_44k.bin`. The chosen product is kept in `~/.config/predator-audio/headphones`.

use crate::setup;
use aes::{
    Aes128,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

/// "XPERI DTS Utility" 2026.1.2.0 for Windows 11, from the PHN16-72 driver page.
pub const PACKAGE: &str = "XPERI DTS Utility_XPERI_2026.1.2.0_W11x64_A.zip";
pub const URL: &str = "https://global-download.acer.com/GDFiles/Driver/XPERI%20DTS%20Utility/XPERI%20DTS%20Utility_XPERI_2026.1.2.0_W11x64_A.zip?acerid=639114103200274707";
pub const SHA256: &str = "7263dfa91517112407ec17fc0f5c086edf9371f87c238310e6f6040098fff161";

/// Inside the package: the app bundle, its x64 package, and what is taken from it.
const BUNDLE_SUFFIX: &str = ".appxbundle";
const APP_PATTERN: &str = "*_x64.msix";
const TUNING_DB: &str = "Data/HeadphoneTuning/offlinedatabase_tuning_*.db";
const UI_DB: &str = "Data/HeadphoneTuning/offlinedatabase_ui_*.db";
const APP_CODE: &str = "DTSSoundUnbound2.dll";

/// Plain size of a profile; anything else in the database is not an HPEQ profile.
pub const PROFILE_SIZE: usize = 11552;

/// How the headphones are connected: DTS tunes the same product differently per connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Route {
    Wired,
    Bluetooth,
    Usb,
}

impl Route {
    pub const ALL: [Route; 3] = [Route::Wired, Route::Bluetooth, Route::Usb];

    pub fn name(self) -> &'static str {
        match self {
            Route::Wired => "wired",
            Route::Bluetooth => "bluetooth",
            Route::Usb => "usb",
        }
    }

    pub fn from_name(s: &str) -> Option<Route> {
        Route::ALL.into_iter().find(|r| r.name() == s)
    }

    /// The database's `AudioRouteEnum.Value`.
    fn from_db(s: &str) -> Option<Route> {
        match s.to_ascii_lowercase().as_str() {
            "line-out" => Some(Route::Wired),
            "bluetooth" => Some(Route::Bluetooth),
            "usb" => Some(Route::Usb),
            _ => None,
        }
    }
}

/// One headphone product and its profile numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    pub id: String,
    pub brand: String,
    pub name: String,
    pub kind: String,
    pub profiles: BTreeMap<Route, u32>,
}

impl Product {
    pub fn label(&self) -> String {
        // Some of DTS's product names already start with the brand.
        let starts_with_brand = self.name.to_lowercase().starts_with(&format!("{} ", self.brand.to_lowercase()));
        if starts_with_brand || self.name.eq_ignore_ascii_case(&self.brand) {
            self.name.clone()
        } else {
            format!("{} {}", self.brand, self.name)
        }
    }

    /// The profile for `route`; else the wired one, else any (a product tuned for one connection only).
    pub fn profile(&self, route: Route) -> Option<u32> {
        self.profiles.get(&route).or_else(|| self.profiles.get(&Route::Wired)).or_else(|| self.profiles.values().next()).copied()
    }

    fn to_json(&self) -> Value {
        let profiles: serde_json::Map<String, Value> = self.profiles.iter().map(|(r, n)| (r.name().into(), json!(n))).collect();
        json!({ "id": self.id, "brand": self.brand, "name": self.name, "kind": self.kind, "profiles": profiles })
    }

    fn from_json(v: &Value) -> Option<Product> {
        let s = |k: &str| v[k].as_str().map(str::to_owned);
        let profiles = v["profiles"]
            .as_object()?
            .iter()
            .filter_map(|(k, n)| Some((Route::from_name(k)?, u32::try_from(n.as_u64()?).ok()?)))
            .collect();
        Some(Product { id: s("id")?, brand: s("brand")?, name: s("name")?, kind: s("kind")?, profiles })
    }
}

#[derive(Debug)]
pub enum Error {
    Setup(setup::Error),
    Io(PathBuf, std::io::Error),
    Extract(String),
    Database(String),
    NoKey,
    Catalog(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Setup(e) => write!(f, "{e}"),
            Error::Io(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Extract(e) => write!(f, "could not extract the headphone database: {e}"),
            Error::Database(e) => write!(f, "headphone database: {e}"),
            Error::NoKey => write!(f, "the DTS app in this package does not decrypt its headphone profiles as expected"),
            Error::Catalog(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Where the imported profiles live: next to the DTS files (`../headphones` from the engine's directory,
/// which is how the engine is given their names).
pub fn dir() -> PathBuf {
    crate::dts_dir().with_file_name("headphones")
}

/// The name the DTS engine is given for profile `n` at `rate` (it resolves names in its own directory).
pub fn blob_name(n: u32, rate: u32) -> String {
    format!("../headphones/profiles/{n}_{}k.bin", if rate == 44_100 { 44 } else { 48 })
}

/// The Acer package: the given zip, else the cached copy, else a download into the cache.
pub fn package(given: Option<&Path>) -> Result<PathBuf, Error> {
    setup::fetch(given, PACKAGE, URL, SHA256).map_err(Error::Setup)
}

// ---------------------------------------------------------------------------------------------------------
// Decryption

/// AES-128-ECB with PKCS#7 padding, as the app stores its profiles. `None` if `data` is not that.
pub fn decrypt(key: &[u8; 16], data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return None;
    }
    let cipher = Aes128::new(&Array::from(*key));
    let mut out = data.to_vec();
    for chunk in out.as_chunks_mut::<16>().0 {
        let mut block = Array::from(*chunk);
        cipher.decrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    let pad = *out.last()? as usize;
    if !(1..=16).contains(&pad) || out[out.len() - pad..].iter().any(|&b| b as usize != pad) {
        return None;
    }
    out.truncate(out.len() - pad);
    Some(out)
}

/// 16-character strings of `code`, plain or UTF-16: the candidates for the key.
fn key_candidates(code: &[u8]) -> Vec<[u8; 16]> {
    let printable = |b: u8| (0x21..0x7f).contains(&b);
    let mut out = Vec::new();
    let mut push = |run: &[u8]| {
        if let Ok(k) = <[u8; 16]>::try_from(run)
            && !out.contains(&k)
        {
            out.push(k);
        }
    };
    for run in code.split(|&b| !printable(b)) {
        push(run);
    }
    // UTF-16LE: printable bytes each followed by a zero.
    // Both alignments, each on its own (a run never spans from one to the other).
    for start in [0, 1] {
        let mut run = Vec::new();
        for [c, hi] in code.get(start..).unwrap_or_default().as_chunks::<2>().0 {
            if printable(*c) && *hi == 0 {
                run.push(*c);
            } else {
                push(&run);
                run.clear();
            }
        }
        push(&run);
    }
    out
}

/// The key that turns `sample` into a profile of `plain_len` bytes, among the strings of the app's `code`.
pub fn find_key(code: &[u8], sample: &[u8], plain_len: usize) -> Option<[u8; 16]> {
    key_candidates(code).into_iter().find(|k| decrypt(k, sample).is_some_and(|p| p.len() == plain_len))
}

// ---------------------------------------------------------------------------------------------------------
// Import

/// One encrypted profile row of the tuning database.
struct Asset {
    product: String,
    route: Route,
    rate: u32,
    size: usize,
    data: Vec<u8>,
}

fn db_error(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

fn open(path: &Path) -> Result<rusqlite::Connection, Error> {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)
}

fn assets(tuning: &Path) -> Result<Vec<Asset>, Error> {
    let db = open(tuning)?;
    let mut q = db
        .prepare(
            "SELECT Asset.Uuid, AudioRouteEnum.Value, SampleRateEnum.Value, Asset.Filesize, Asset.Data FROM Asset \
             JOIN AudioRouteEnum ON AudioRouteEnum.Id = Asset.AudioRouteEnum \
             JOIN SampleRateEnum ON SampleRateEnum.Id = Asset.SampleRateEnum ORDER BY Asset.Id",
        )
        .map_err(db_error)?;
    let rows = q
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, Vec<u8>>(4)?)))
        .map_err(db_error)?;
    let mut out = Vec::new();
    for row in rows {
        let (product, route, rate, size, data) = row.map_err(db_error)?;
        let Some(route) = Route::from_db(&route) else { continue };
        out.push(Asset { product, route, rate: rate as u32, size: size as usize, data });
    }
    Ok(out)
}

/// Products of the UI database: (id, brand, name, kind). Brandless entries are DTS's generic profiles.
fn products(ui: &Path) -> Result<Vec<(String, String, String, String)>, Error> {
    let db = open(ui)?;
    let mut q = db
        .prepare("SELECT Product.Uuid, COALESCE(Brand.Name, ''), Product.Name, Product.SubType FROM Product LEFT JOIN Brand ON Brand.Id = Product.BrandId")
        .map_err(db_error)?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(db_error)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, brand, name, kind): (String, String, String, String) = row.map_err(db_error)?;
        let brand = if brand.is_empty() { "Generic".into() } else { brand };
        out.push((id, brand, name, kind));
    }
    Ok(out)
}

/// Decrypt every profile of the two databases into `dest` (replacing it) and write the catalog. `code` is the
/// app's code, where the key is. Returns the catalog.
pub fn import_databases(tuning: &Path, ui: &Path, code: &[u8], dest: &Path) -> Result<Vec<Product>, Error> {
    let assets = assets(tuning)?;
    let sample = assets.iter().find(|a| a.size == PROFILE_SIZE).ok_or(Error::Database("no headphone profiles".into()))?;
    let key = find_key(code, &sample.data, sample.size).ok_or(Error::NoKey)?;
    let tmp = dest.with_file_name(format!(".headphones-{}", std::process::id()));
    if let Some(parent) = dest.parent() {
        remove_stale(parent);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("profiles")).map_err(|e| Error::Io(tmp.clone(), e))?;

    // Number every (product, connection) pair that has both sample rates, in database order.
    let mut numbers: BTreeMap<(String, Route), u32> = BTreeMap::new();
    let mut rates: BTreeMap<u32, [bool; 2]> = BTreeMap::new();
    for a in &assets {
        let Some(plain) = decrypt(&key, &a.data).filter(|p| p.len() == a.size && a.size == PROFILE_SIZE) else {
            eprintln!("predator-audio: skipped a damaged profile of {} ({})", a.product, a.route.name());
            continue;
        };
        let next = numbers.len() as u32 + 1;
        let n = *numbers.entry((a.product.clone(), a.route)).or_insert(next);
        let file = tmp.join("profiles").join(format!("{n}_{}k.bin", if a.rate == 44_100 { 44 } else { 48 }));
        std::fs::write(&file, plain).map_err(|e| Error::Io(file, e))?;
        rates.entry(n).or_default()[usize::from(a.rate != 44_100)] = true;
    }
    // The engine needs both rates: a pair left with one (the other row damaged) is dropped.
    numbers.retain(|(product, route), n| {
        let complete = rates.get(n) == Some(&[true, true]);
        if !complete {
            eprintln!("predator-audio: skipped {product} ({}): not available at both 44.1 and 48 kHz", route.name());
            for r in [44, 48] {
                let _ = std::fs::remove_file(tmp.join("profiles").join(format!("{n}_{r}k.bin")));
            }
        }
        complete
    });
    let mut catalog: Vec<Product> = products(ui)?
        .into_iter()
        .map(|(id, brand, name, kind)| {
            let profiles = numbers.iter().filter(|((p, _), _)| *p == id).map(|((_, r), n)| (*r, *n)).collect();
            Product { id, brand, name, kind, profiles }
        })
        .filter(|p| !p.profiles.is_empty())
        .collect();
    catalog.sort_by_key(|p| (p.brand.to_lowercase(), p.name.to_lowercase()));
    let json = Value::Array(catalog.iter().map(Product::to_json).collect());
    let file = tmp.join("catalog.json");
    std::fs::write(&file, serde_json::to_vec_pretty(&json).unwrap()).map_err(|e| Error::Io(file, e))?;
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(|e| Error::Io(dest.into(), e))?;
    }
    std::fs::rename(&tmp, dest).map_err(|e| Error::Io(dest.into(), e))?;
    eprintln!("predator-audio: {} headphone profiles (44.1 and 48 kHz) for {} products", numbers.len(), catalog.len());
    Ok(catalog)
}

/// Unzip `pattern` from `zip` into `out` (one file, `unzip -p`).
fn unzip_one(zip: &Path, pattern: &str, out: &Path) -> Result<(), Error> {
    let file = std::fs::File::create(out).map_err(|e| Error::Io(out.into(), e))?;
    let status = Command::new("unzip")
        .args(["-p", "-C"])
        .arg(zip)
        .arg(pattern)
        .stdout(file)
        .status()
        .map_err(|e| Error::Extract(format!("unzip: {e}")))?;
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    if !status.success() || size == 0 {
        return Err(Error::Extract(format!("{pattern} is not in {}", zip.display())));
    }
    Ok(())
}

/// The name of the first entry of `zip` ending in `suffix`.
fn entry_ending(zip: &Path, suffix: &str) -> Result<String, Error> {
    let out = Command::new("unzip").arg("-Z1").arg(zip).output().map_err(|e| Error::Extract(format!("unzip: {e}")))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|l| l.ends_with(suffix))
        .map(str::to_owned)
        .ok_or_else(|| Error::Extract(format!("no {suffix} in {}", zip.display())))
}

/// Remove the `.headphones-<pid>` work directories in `dir` whose process is gone: an import that was
/// stopped half-way (Ctrl-C, a killed test) would otherwise leave hundreds of MB behind for good.
pub fn remove_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(".headphones-")).and_then(|p| p.parse::<u32>().ok()) else { continue };
        if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() {
            eprintln!("predator-audio: removing what an interrupted import left behind: {}", e.path().display());
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Import the headphone profiles from Acer's "XPERI DTS Utility" package into `dest`. The package nests
/// the app three deep (zip, app bundle, app package); the intermediate files go to a temporary directory.
pub fn import(zip: &Path, dest: &Path) -> Result<Vec<Product>, Error> {
    setup::verify_sha256(zip, SHA256).map_err(Error::Setup)?;
    remove_stale(&setup::cache_dir());
    let work = setup::cache_dir().join(format!(".headphones-{}", std::process::id()));
    std::fs::create_dir_all(&work).map_err(|e| Error::Io(work.clone(), e))?;
    let result = (|| {
        let bundle = work.join("app.appxbundle");
        unzip_one(zip, &entry_ending(zip, BUNDLE_SUFFIX)?, &bundle)?;
        let app = work.join("app.msix");
        unzip_one(&bundle, APP_PATTERN, &app)?;
        std::fs::remove_file(&bundle).map_err(|e| Error::Io(bundle, e))?;
        let (tuning, ui, code) = (work.join("tuning.db"), work.join("ui.db"), work.join("app.dll"));
        unzip_one(&app, TUNING_DB, &tuning)?;
        unzip_one(&app, UI_DB, &ui)?;
        unzip_one(&app, APP_CODE, &code)?;
        let code = std::fs::read(&code).map_err(|e| Error::Io(code, e))?;
        import_databases(&tuning, &ui, &code, dest)
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

// ---------------------------------------------------------------------------------------------------------
// Catalog and choice

pub fn catalog(dir: &Path) -> Result<Vec<Product>, Error> {
    let file = dir.join("catalog.json");
    let text = std::fs::read(&file).map_err(|_| Error::Catalog("no headphone profiles yet; run `predator-audio headphones import`".into()))?;
    let v: Value = serde_json::from_slice(&text).map_err(|e| Error::Catalog(format!("{}: {e}", file.display())))?;
    Ok(v.as_array().into_iter().flatten().filter_map(Product::from_json).collect())
}

/// Products matching `query`: an exact id, else every product whose "brand name" contains all its words.
pub fn search<'a>(catalog: &'a [Product], query: &str) -> Vec<&'a Product> {
    if let Some(p) = catalog.iter().find(|p| p.id.eq_ignore_ascii_case(query.trim())) {
        return vec![p];
    }
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let matches: Vec<&Product> = catalog.iter().filter(|p| {
        let label = format!("{} {} {}", p.label(), p.kind, p.id).to_lowercase();
        words.iter().all(|w| label.contains(w))
    }).collect();
    // An exact label wins over the longer names that contain it.
    match matches.iter().find(|p| p.label().eq_ignore_ascii_case(query.trim())) {
        Some(p) => vec![*p],
        None => matches,
    }
}

fn choice_file() -> PathBuf {
    crate::service::config_dir().join("headphones")
}

/// The chosen product id; `None`: Acer's own headphone tuning.
pub fn chosen() -> Option<String> {
    std::fs::read_to_string(choice_file()).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

pub fn choose(id: Option<&str>) -> std::io::Result<()> {
    let dir = crate::service::config_dir();
    match id {
        None => match std::fs::remove_file(choice_file()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Some(id) => {
            std::fs::create_dir_all(&dir)?;
            let tmp = dir.join(".headphones");
            std::fs::write(&tmp, format!("{id}\n"))?;
            std::fs::rename(tmp, choice_file())
        }
    }
}

/// The filter's `Headphone` control for the chosen product on `route`: its profile number, 0 for Acer's own
/// tuning (nothing chosen, nothing imported, or a product no longer in the catalog).
pub fn control(route: Route) -> u32 {
    let Some(id) = chosen() else { return 0 };
    let Ok(catalog) = catalog(&dir()) else { return 0 };
    catalog.iter().find(|p| p.id == id).and_then(|p| p.profile(route)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stale_work_directories_are_removed() {
        let dir = std::env::temp_dir().join(format!("predator-audio-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // pid_max is at most 4194304: this process cannot exist. Ours, a live one (pid 1) and other names stay.
        let (dead, mine, live) = (dir.join(".headphones-4194305"), dir.join(format!(".headphones-{}", std::process::id())), dir.join(".headphones-1"));
        for d in [&dead, &mine, &live, &dir.join(".headphones-x"), &dir.join("profiles")] {
            std::fs::create_dir_all(d.join("sub")).unwrap();
        }
        super::remove_stale(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [".headphones-1".to_string(), format!(".headphones-{}", std::process::id()), ".headphones-x".into(), "profiles".into()]);
        super::remove_stale(&dir.join("missing"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;
    use aes::cipher::BlockCipherEncrypt;

    const KEY: [u8; 16] = *b"TestKey-16bytes!";

    fn encrypt(key: &[u8; 16], plain: &[u8]) -> Vec<u8> {
        let pad = 16 - plain.len() % 16;
        let mut out = [plain, &vec![pad as u8; pad]].concat();
        let c = Aes128::new(&Array::from(*key));
        for chunk in out.as_chunks_mut::<16>().0 {
            let mut b = Array::from(*chunk);
            c.encrypt_block(&mut b);
            chunk.copy_from_slice(&b);
        }
        out
    }

    #[test]
    fn decrypt_round_trip_and_rejects() {
        let plain: Vec<u8> = (0..PROFILE_SIZE).map(|i| (i % 251) as u8).collect();
        let ct = encrypt(&KEY, &plain);
        assert_eq!(ct.len(), PROFILE_SIZE + 16, "a whole padding block, as in DTS's files");
        assert_eq!(decrypt(&KEY, &ct).unwrap(), plain);
        assert_eq!(decrypt(b"Another-key-here", &ct).filter(|p| p.len() == PROFILE_SIZE), None);
        assert_eq!(decrypt(&KEY, &ct[..15]), None, "not whole blocks");
        assert_eq!(decrypt(&KEY, &[]), None);
    }

    #[test]
    fn finds_the_key_among_plain_and_utf16_strings() {
        let plain = vec![7u8; 64];
        let ct = encrypt(&KEY, &plain);
        let utf16: Vec<u8> = "TestKey-16bytes!".bytes().flat_map(|b| [b, 0]).collect();
        let code = [b"\x00junk\x00Some-other-16chr\x01".as_slice(), &utf16, b"\x00"].concat();
        assert_eq!(find_key(&code, &ct, 64), Some(KEY), "UTF-16");
        let code = [b"..\x00TestKey-16bytes!\x00..".as_slice()].concat();
        assert_eq!(find_key(&code, &ct, 64), Some(KEY), "plain");
        assert_eq!(find_key(b"\x00nothing-matches!\x00", &ct, 64), None);
    }

    fn product(id: &str, brand: &str, name: &str, profiles: &[(Route, u32)]) -> Product {
        Product { id: id.into(), brand: brand.into(), name: name.into(), kind: "In-Ear".into(), profiles: profiles.iter().copied().collect() }
    }

    #[test]
    fn profile_per_route_with_fallbacks() {
        let both = product("a", "B", "N", &[(Route::Wired, 1), (Route::Bluetooth, 2)]);
        assert_eq!(both.profile(Route::Bluetooth), Some(2));
        assert_eq!(both.profile(Route::Usb), Some(1), "wired when there is none for USB");
        let bt = product("b", "B", "N", &[(Route::Bluetooth, 5)]);
        assert_eq!(bt.profile(Route::Wired), Some(5), "the only one there is");
        assert_eq!(product("c", "B", "N", &[]).profile(Route::Wired), None);
    }

    #[test]
    fn label_does_not_repeat_the_brand() {
        assert_eq!(product("a", "Bose", "QC25", &[]).label(), "Bose QC25");
        assert_eq!(product("b", "1MORE", "1MORE Spearhead VR", &[]).label(), "1MORE Spearhead VR");
        assert_eq!(product("c", "AmazonBasics", "amazonbasics In Ear", &[]).label(), "amazonbasics In Ear");
        assert_eq!(product("d", "Sony", "Sony", &[]).label(), "Sony");
        assert_eq!(product("e", "Sony", "Sonyx 1", &[]).label(), "Sony Sonyx 1", "a word that only starts like the brand");
    }

    #[test]
    fn search_by_id_words_and_exact_label() {
        let c = vec![
            product("f08a-13", "Generic", "Earbuds", &[(Route::Bluetooth, 1)]),
            product("x1", "Bose", "QC25", &[(Route::Wired, 2)]),
            product("x2", "Bose", "QC20", &[(Route::Wired, 3)]),
            product("x3", "Bose", "QC20i", &[(Route::Wired, 4)]),
        ];
        assert_eq!(search(&c, "F08A-13")[0].name, "Earbuds");
        assert_eq!(search(&c, "bose qc").len(), 3);
        assert_eq!(search(&c, "Bose QC20").len(), 1, "exact label beats QC20i");
        assert!(search(&c, "sony").is_empty());
    }

    #[test]
    fn catalog_json_round_trip() {
        let p = product("id", "Generic", "Earbuds", &[(Route::Wired, 1), (Route::Usb, 3)]);
        assert_eq!(Product::from_json(&p.to_json()), Some(p));
        assert_eq!(Product::from_json(&json!({"id": 1})), None);
    }

    #[test]
    fn blob_names_point_next_to_the_dts_files() {
        assert_eq!(blob_name(12, 48_000), "../headphones/profiles/12_48k.bin");
        assert_eq!(blob_name(12, 44_100), "../headphones/profiles/12_44k.bin");
    }

    /// A miniature of DTS's two databases, encrypted with a key hidden in fake app code.
    #[test]
    fn import_from_databases() {
        let t = std::env::temp_dir().join(format!("pa-hp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        let (tuning, ui) = (t.join("tuning.db"), t.join("ui.db"));
        let db = rusqlite::Connection::open(&tuning).unwrap();
        db.execute_batch(
            "CREATE TABLE AudioRouteEnum (Id INTEGER, Value TEXT); INSERT INTO AudioRouteEnum VALUES (2,'Line-Out'),(3,'Bluetooth'),(14,'USB');
             CREATE TABLE SampleRateEnum (Id INTEGER, Value INTEGER); INSERT INTO SampleRateEnum VALUES (1,44100),(2,48000);
             CREATE TABLE Asset (Id INTEGER, Uri TEXT, Data BLOB, Filesize INTEGER, AudioRouteEnum INTEGER, SampleRateEnum INTEGER, Uuid TEXT);",
        )
        .unwrap();
        let profile = |seed: u8| -> Vec<u8> { (0..PROFILE_SIZE).map(|i| (i as u8).wrapping_mul(seed)).collect() };
        let mut id = 0;
        for (uuid, route, seed) in [("generic", 3, 3u8), ("bose", 2, 5), ("bose", 3, 7)] {
            for rate in [1, 2] {
                id += 1;
                db.execute(
                    "INSERT INTO Asset VALUES (?1, 'x', ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![id, encrypt(&KEY, &profile(seed + rate)), PROFILE_SIZE as i64, route, rate, uuid],
                )
                .unwrap();
            }
        }
        // A damaged row is skipped, not fatal.
        db.execute("INSERT INTO Asset VALUES (99, 'x', x'00', 11552, 2, 2, 'bose')", []).unwrap();
        // A USB profile with only its 44.1 kHz row intact: dropped, the engine needs both rates.
        let usb44 = encrypt(&KEY, &profile(11));
        db.execute("INSERT INTO Asset VALUES (100, 'x', ?1, 11552, 14, 1, 'bose')", [usb44]).unwrap();
        db.execute("INSERT INTO Asset VALUES (101, 'x', x'0102', 11552, 14, 2, 'bose')", []).unwrap();
        drop(db);
        let db = rusqlite::Connection::open(&ui).unwrap();
        db.execute_batch(
            "CREATE TABLE Brand (Id INTEGER, Uuid TEXT, Name TEXT); INSERT INTO Brand VALUES (1,'b','Bose');
             CREATE TABLE Product (Id INTEGER, Uuid TEXT, BrandId INTEGER, Name TEXT, SubType TEXT);
             INSERT INTO Product VALUES (1,'generic',NULL,'Earbuds','Ear-buds'),(2,'bose',1,'QC20','In-Ear'),(3,'none',1,'Unprofiled','In-Ear');",
        )
        .unwrap();
        drop(db);
        let code = [b"MZ\x00\x00".as_slice(), b"TestKey-16bytes!", b"\x00"].concat();
        let dest = t.join("headphones");
        let c = import_databases(&tuning, &ui, &code, &dest).unwrap();
        assert_eq!(c.iter().map(Product::label).collect::<Vec<_>>(), ["Bose QC20", "Generic Earbuds"], "no product without profiles");
        assert_eq!(catalog(&dest).unwrap(), c);
        let bose = &c[0];
        let n = bose.profile(Route::Bluetooth).unwrap();
        assert_eq!(std::fs::read(dest.join(format!("profiles/{n}_48k.bin"))).unwrap(), profile(7 + 2));
        assert_eq!(std::fs::read(dest.join(format!("profiles/{n}_44k.bin"))).unwrap(), profile(7 + 1));
        assert_ne!(bose.profile(Route::Wired), Some(n));
        assert!(!bose.profiles.contains_key(&Route::Usb), "USB had only one rate");
        let files = std::fs::read_dir(dest.join("profiles")).unwrap().count();
        assert_eq!(files, 2 * c.iter().map(|p| p.profiles.len()).sum::<usize>(), "two files per profile, no leftovers");
        // A wrong key in the app code: refused, nothing replaced.
        assert!(matches!(import_databases(&tuning, &ui, b"\x00Not-the-key-123!\x00", &dest), Err(Error::NoKey)));
        assert!(dest.join("catalog.json").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }
}
