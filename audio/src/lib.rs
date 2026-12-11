//! DTS:X Ultra for the Acer Predator PHN16-72 (sound codec SSID 10251731) on Linux.
//!
//! Acer ships the DTS engine (`dtstech64.dll`, DTS Eagle 2.0.19) and this laptop's tuning only for Windows.
//! This crate loads that engine as it is, gives it the few Windows functions it needs, and feeds it
//! Acer's configuration for this laptop. No Acer or DTS file is part of this repository: `setup` fetches
//! Acer's driver package for this laptop from Acer.

pub mod chain;
pub mod engine;
pub mod headphones;
pub mod host;
pub mod ladspa;
pub mod oem;
pub mod pe;
pub mod route;
pub mod service;
pub mod setup;
pub mod voice;
mod win;

use std::path::PathBuf;

/// Folder with Acer's DTS engine and this laptop's tuning: `$PREDATOR_AUDIO_DTS`, else
/// `$XDG_DATA_HOME/predator-audio/dts` (`~/.local/share/predator-audio/dts`).
pub fn dts_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PREDATOR_AUDIO_DTS") {
        return d.into();
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    data.join("predator-audio/dts")
}
