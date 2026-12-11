//! The processing chain for one sound mode and output: Acer's SFX engine, then its MFX engine, each left out
//! when Acer bypasses it in that mode (an engine adds 1024 frames of delay even when it does nothing).

use crate::{
    engine::{self, Engine, Library, Position},
    oem::{Config, Output, Sound},
};

pub struct Chain {
    pub sound: Sound,
    pub output: Output,
    pub rate: u32,
    /// The headphone profile number it was built with (0: Acer's own tuning); a label for its user.
    pub profile: u32,
    sfx: Option<Engine>,
    mfx: Option<Engine>,
    /// Intermediate stereo buffers between the engines.
    mid: [Vec<f32>; 2],
}

impl Chain {
    pub fn new(lib: Library, cfg: &Config, sound: Sound, output: Output, rate: u32) -> Result<Chain, Error> {
        Chain::with_headphone(lib, cfg, sound, output, rate, None)
    }

    /// With a DTS headphone profile (its name as the engine resolves it, see [`crate::headphones::blob_name`])
    /// in place of Acer's own headphone tuning. Only on headphones, and only the MFX engine applies one.
    pub fn with_headphone(
        lib: Library,
        cfg: &Config,
        sound: Sound,
        output: Output,
        rate: u32,
        headphone: Option<&str>,
    ) -> Result<Chain, Error> {
        let mode = cfg.mode(sound, output)?;
        let headphone = headphone.filter(|_| output == Output::Headphones);
        let make = |pos| -> Result<Option<Engine>, Error> {
            if !mode.engine_active(pos) {
                return Ok(None);
            }
            let mut e = Engine::new(lib, pos)?;
            e.init(2, rate)?;
            mode.apply(&mut e)?;
            if let (Some(blob), Position::Mfx) = (headphone, pos) {
                // The engine reads the file now and keeps its previous profile if it is not a valid one.
                let rate_control = if rate == 44_100 { "Eagle-HPEQ Blob 44k" } else { "Eagle-HPEQ Blob 48k" };
                e.set_str(rate_control, blob)?;
            }
            Ok(Some(e))
        };
        Ok(Chain { sound, output, rate, profile: 0, sfx: make(Position::Sfx)?, mfx: make(Position::Mfx)?, mid: [Vec::new(), Vec::new()] })
    }

    /// Delay of the chain in frames.
    pub fn latency(&self) -> usize {
        [&self.sfx, &self.mfx].iter().filter_map(|e| e.as_ref()).map(Engine::max_block).sum()
    }

    pub fn engines(&self) -> (bool, bool) {
        (self.sfx.is_some(), self.mfx.is_some())
    }

    /// Process one stereo block. Allocates only when a block is longer than any before it.
    pub fn process(&mut self, l: &[f32], r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) -> Result<(), Error> {
        let n = l.len();
        match (&mut self.sfx, &mut self.mfx) {
            (None, None) => {
                out_l.copy_from_slice(l);
                out_r.copy_from_slice(r);
            }
            (Some(e), None) | (None, Some(e)) => e.process(&[l, r], &mut [out_l, out_r])?,
            (Some(s), Some(m)) => {
                for b in &mut self.mid {
                    if b.len() < n {
                        b.resize(n, 0.0);
                    }
                }
                let [ml, mr] = &mut self.mid;
                s.process(&[l, r], &mut [&mut ml[..n], &mut mr[..n]])?;
                m.process(&[&ml[..n], &mr[..n]], &mut [out_l, out_r])?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Error {
    Engine(engine::Error),
    Config(crate::oem::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Engine(e) => e.fmt(f),
            Error::Config(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<engine::Error> for Error {
    fn from(e: engine::Error) -> Self {
        Error::Engine(e)
    }
}

impl From<crate::oem::Error> for Error {
    fn from(e: crate::oem::Error) -> Self {
        Error::Config(e)
    }
}
