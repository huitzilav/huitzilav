// SPDX-License-Identifier: MPL-2.0
//! Sound decoders from other Rust libraries, ready to plug into [`huitzil_audio`].
//!
//! Each one is behind a feature, and none is on by default:
//!
//! | Feature | Type | Library | Its licence |
//! |---|---|---|---|
//! | `aac` | `Ruaac` | `ruaac` | MIT |
//! | `opus` | `OpusPure` | `opus-pure` | BSD-3-Clause |
//!
//! ```no_run
//! # #[cfg(feature = "aac")]
//! # fn open(track: &huitzil_core::Track) -> Result<(), huitzil_audio::Error> {
//! use huitzil_audio::Codecs;
//! let codecs = Codecs::builtin().fall_back(huitzil_audio_adapters::Ruaac);
//! let decoder = codecs.open(track)?;
//! # Ok(()) }
//! ```
//!
//! Before you ship a product that decodes AAC, check whether you need a patent licence for it. `aac` includes HE-AAC, on
//! which some US patents may run until late 2027.
#![forbid(unsafe_code)]
#[cfg(feature = "aac")]
mod aac;
#[cfg(feature = "opus")]
mod opus;
#[cfg(feature = "aac")]
pub use aac::Ruaac;
#[cfg(feature = "opus")]
pub use opus::OpusPure;

#[cfg(any(feature = "aac", feature = "opus"))]
fn foreign(error: impl std::fmt::Display) -> huitzil_audio::Error {
    huitzil_audio::Error::Foreign(error.to_string())
}
