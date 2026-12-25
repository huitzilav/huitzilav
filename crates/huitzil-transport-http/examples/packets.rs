// SPDX-License-Identifier: MPL-2.0
//! Opens a film on a web server, skips to a time and prints the next packets.
//!
//! ```sh
//! cargo run --release -p huitzil-transport-http --example packets -- https://example.org/film.mkv 600
//! ```
use huitzil_container::{any::AnyDemuxer, detect_format};
use huitzil_core::{HeapAllocator, Limits};
use huitzil_transport_http::{HttpClient, HttpClientConfig, HttpConfig, SharedReader};
use std::{error::Error, sync::Arc};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let url = args.next().ok_or("usage: packets <url> [seconds]")?;
    let seconds: i64 = args.next().map_or(Ok(0), |s| s.parse())?;

    // One client for the whole app: it keeps connections for the next film.
    let client = HttpClient::new(&HttpClientConfig::default())?;
    let mut config = HttpConfig::new(url);
    config.own_connections = true; // the fast reader, off by default
    config.http2 = true; // used if the server offers it
    let reader = Arc::new(SharedReader::new(&client, config));
    reader.open()?;

    let mut start = [0; 4096];
    let n = reader.read_at(0, &mut start)?;
    let format = detect_format(&start[..n]).ok_or("unknown format")?;

    let mut film = AnyDemuxer::open(format, reader.view(0), HeapAllocator, Limits::default())?;
    for t in film.tracks() {
        println!("track {}: {:?} {:?}", t.id, t.kind, t.codec);
    }
    if seconds > 0 {
        let landed = film.seek(seconds * 1_000_000)?;
        println!("{landed:?}");
    }
    for _ in 0..10 {
        let Some(p) = film.read_packet()? else {
            break;
        };
        // Hand `p.data` to the platform's decoder here.
        println!(
            "track {} pts {:?} {} bytes",
            p.track_id,
            p.pts,
            p.data.len()
        );
    }
    Ok(())
}
