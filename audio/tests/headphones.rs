//! Importing DTS's headphone profiles from Acer's own "XPERI DTS Utility" package, as `predator-audio
//! headphones import` does. Needs the package in the cache (`~/.cache/predator-audio`); without it the test
//! says so and passes.

use predator_audio::{
    headphones::{self, Route},
    setup,
};
use std::path::PathBuf;

#[test]
fn imports_every_profile_from_acers_package() {
    let zip = setup::cache_dir().join(headphones::PACKAGE);
    if !zip.exists() {
        eprintln!("skipped: {} not in the cache", headphones::PACKAGE);
        return;
    }
    let dest = std::env::temp_dir().join(format!("predator-audio-hp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dest);
    let catalog = headphones::import(&zip, &dest).unwrap();
    eprintln!("{} products", catalog.len());
    assert!(catalog.len() > 500, "{}", catalog.len());
    // Every profile the catalog names exists for both rates, with DTS's size.
    let mut n = 0;
    for p in &catalog {
        for profile in p.profiles.values() {
            for rate in ["44k", "48k"] {
                let f = dest.join(format!("profiles/{profile}_{rate}.bin"));
                assert_eq!(std::fs::metadata(&f).map(|m| m.len()).ok(), Some(headphones::PROFILE_SIZE as u64), "{}", f.display());
                n += 1;
            }
        }
    }
    eprintln!("{n} profile files");
    // The generic models have one profile per connection, and the catalog reads back the same.
    let generic = headphones::search(&catalog, "Generic Earbuds")[0];
    assert_eq!(generic.profiles.keys().copied().collect::<Vec<_>>(), [Route::Wired, Route::Bluetooth, Route::Usb]);
    assert_eq!(headphones::catalog(&dest).unwrap(), catalog);
    // Nothing left behind in the cache.
    let leftovers: Vec<PathBuf> = std::fs::read_dir(setup::cache_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".headphones"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    std::fs::remove_dir_all(&dest).unwrap();
}
