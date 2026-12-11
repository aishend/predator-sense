//! Acer's DTS configuration for this laptop: `dts_apo4_oem_config_10251731.xml`.
//!
//! It lists 24 operating modes: 8 sound modes (Off, Music, Movie, Voice, Game1-3, Custom Audio) for each of 3
//! outputs (internal speakers, headphones, external speakers). Each mode is a list of engine controls,
//! `SFX:`/`MFX:`-prefixed for one engine or unprefixed for both. `APO4-*` controls belong to Windows' audio
//! component, not to the engine.

use crate::engine::{self, Engine, Position};
use std::{fmt, path::Path};

pub const SSID: &str = "10251731";

pub fn file_name() -> String {
    format!("dts_apo4_oem_config_{SSID}.xml")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Output {
    Speakers,
    Headphones,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sound {
    Off,
    Music,
    Movie,
    Voice,
    Game1,
    Game2,
    Game3,
    Custom,
}

impl Sound {
    pub const ALL: [Sound; 8] =
        [Sound::Off, Sound::Music, Sound::Movie, Sound::Voice, Sound::Game1, Sound::Game2, Sound::Game3, Sound::Custom];

    fn apo_name(self) -> &'static str {
        match self {
            Sound::Off => "APO4-Off",
            Sound::Music => "APO4-Music",
            Sound::Movie => "APO4-Movie",
            Sound::Voice => "APO4-Voice",
            Sound::Game1 => "APO4-Game1",
            Sound::Game2 => "APO4-Game2",
            Sound::Game3 => "APO4-Game3",
            Sound::Custom => "APO4-Custom Audio",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Sound::Off => "off",
            Sound::Music => "music",
            Sound::Movie => "movie",
            Sound::Voice => "voice",
            Sound::Game1 => "game1",
            Sound::Game2 => "game2",
            Sound::Game3 => "game3",
            Sound::Custom => "custom",
        }
    }

    pub fn from_name(s: &str) -> Option<Sound> {
        Sound::ALL.into_iter().find(|m| m.name() == s)
    }
}

impl Output {
    pub const ALL: [Output; 3] = [Output::Speakers, Output::Headphones, Output::External];

    fn apo_name(self) -> &'static str {
        match self {
            Output::Speakers => "APO4-Internal Stereo",
            Output::Headphones => "APO4-Headphone",
            Output::External => "APO4-External Stereo",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    /// `None`: applies to both engines.
    pub position: Option<Position>,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct Mode {
    pub sound: Sound,
    pub output: Output,
    pub settings: Vec<Setting>,
}

impl Mode {
    /// The settings for the engine at `position`, in file order.
    pub fn for_engine(&self, position: Position) -> impl Iterator<Item = &Setting> {
        self.settings.iter().filter(move |s| s.position.is_none_or(|p| p == position))
    }

    /// Whether the engine at `position` changes the sound in this mode: not when Acer bypasses it. Each engine
    /// adds one block (1024 frames, 21 ms) of delay, so a bypassed engine is left out of the chain. (Engines
    /// with every block off still widen the stereo image on the speakers, so only `Bypass` counts.)
    pub fn engine_active(&self, position: Position) -> bool {
        !self.for_engine(position).any(|s| s.name == "Eagle-Bypass Enable" && s.value == "1")
    }

    /// Apply this mode's settings to `engine`. Settings the engine has no control for are skipped and
    /// returned (in this laptop's file only `Eagle-PEREQ Hearing Test`, for an EQ every mode bypasses).
    pub fn apply(&self, engine: &mut Engine) -> Result<Vec<&Setting>, engine::Error> {
        let pos = engine.position();
        let mut skipped = Vec::new();
        for s in self.for_engine(pos) {
            if engine.control(&s.name).is_none() {
                skipped.push(s);
                continue;
            }
            engine.set(&s.name, &s.value)?;
        }
        Ok(skipped)
    }
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Xml(String),
    Missing(Sound, Output),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Xml(e) => write!(f, "Acer's DTS configuration is unreadable: {e}"),
            Error::Missing(s, o) => write!(f, "Acer's DTS configuration has no {s:?} mode for {o:?}"),
        }
    }
}

impl std::error::Error for Error {}

pub struct Config {
    pub modes: Vec<Mode>,
}

impl Config {
    pub fn load(dir: &Path) -> Result<Config, Error> {
        let text = std::fs::read_to_string(dir.join(file_name())).map_err(Error::Io)?;
        Config::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Config, Error> {
        let doc = roxmltree::Document::parse(text).map_err(|e| Error::Xml(e.to_string()))?;
        let mut modes = Vec::new();
        for om in doc.root_element().children().filter(|n| n.has_tag_name("operating_mode")) {
            let (mut sound, mut output, mut settings) = (None, None, Vec::new());
            for c in om.children().filter(|n| n.has_tag_name("control")) {
                let name = c.attribute("name").unwrap_or_default();
                let value = c.text().unwrap_or_default().trim().to_string();
                match name {
                    "APO4-Operating Mode" => sound = Sound::ALL.into_iter().find(|s| s.apo_name() == value),
                    "APO4-Speaker Type" => output = Output::ALL.into_iter().find(|o| o.apo_name() == value),
                    n if n.starts_with("APO4-") => {}
                    n => {
                        let (position, name) = match n.split_once(':') {
                            Some(("SFX", rest)) => (Some(Position::Sfx), rest),
                            Some(("MFX", rest)) => (Some(Position::Mfx), rest),
                            Some((other, _)) => return Err(Error::Xml(format!("unknown engine {other} in {n}"))),
                            None => (None, n),
                        };
                        settings.push(Setting { position, name: name.into(), value });
                    }
                }
            }
            if let (Some(sound), Some(output)) = (sound, output) {
                modes.push(Mode { sound, output, settings });
            }
        }
        Ok(Config { modes })
    }

    pub fn mode(&self, sound: Sound, output: Output) -> Result<&Mode, Error> {
        self.modes.iter().find(|m| m.sound == sound && m.output == output).ok_or(Error::Missing(sound, output))
    }
}
