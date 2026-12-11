//! Print the DTS engine's control table: `cargo run -p predator-audio --example controls`.
use predator_audio::engine::{Engine, Library, Position};
fn main() {
    let dir = predator_audio::dts_dir();
    let mut e = Engine::new(Library::load(&dir).unwrap(), Position::Mfx).unwrap();
    e.init(2, 48_000).unwrap();
    for c in e.controls().to_vec() {
        let raw = e.get_int(&c.name);
        println!("{:42} kind={} scale={:<8} min={:<7} max={:<7} def={:<6} raw={:?} choices={}", c.name, c.kind, c.scale, c.min, c.max, c.default, raw.map(|r| format!("{r:#x}")), c.choices.len());
    }
}
