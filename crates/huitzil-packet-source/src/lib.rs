// SPDX-License-Identifier: MPL-2.0
mod api;
#[cfg(feature = "hls")]
mod engine;
#[cfg(feature = "hls")]
mod link;
#[cfg(feature = "http")]
mod lists;
mod memory;
#[cfg(feature = "hls")]
mod net;
#[cfg(feature = "hls")]
mod queue;
#[cfg(feature = "hls")]
mod source;
mod tracks;
pub mod types;
#[cfg(feature = "hls")]
mod worker;
pub use api::huitzil_packet_source_get_api;
#[cfg(feature = "hls")]
mod waiting;

mod file;
mod file_tracks;
pub use api::api;
pub use file::{FileConfig, FileFormat, file_source};
#[cfg(feature = "http")]
pub use lists::{ListMonitor, list_source};
#[cfg(all(test, feature = "hls"))]
#[path = "../tests/contract/mod.rs"]
mod contract;

#[cfg(test)]
#[path = "../tests/contract/file_tracks.rs"]
mod file_contract;
