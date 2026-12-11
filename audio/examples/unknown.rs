//! List settings in Acer's configuration that the engine has no control for.
use predator_audio::{engine::{Engine, Library, Position}, oem::Config};
use std::collections::BTreeSet;
fn main() {
    let dir = predator_audio::dts_dir();
    let cfg = Config::load(&dir).unwrap();
    let lib = Library::load(&dir).unwrap();
    for pos in [Position::Sfx, Position::Mfx] {
        let e = Engine::new(lib, pos).unwrap();
        let mut missing = BTreeSet::new();
        for m in &cfg.modes { for s in m.for_engine(pos) { if e.control(&s.name).is_none() { missing.insert(format!("{} = {}", s.name, s.value)); } } }
        println!("{pos:?}: {missing:#?}");
    }
}
