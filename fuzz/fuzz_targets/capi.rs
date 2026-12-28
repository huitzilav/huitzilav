// SPDX-License-Identifier: MPL-2.0
#![no_main]

//! The exported C functions. An input with several parts (see [`HlsParts`]) is played as HLS, any other as a file.
//! Draw every subtitle track, including text through a host renderer.

use huitzil_core::IoError;
use huitzil_fuzz::{Control, HlsParts, Host, MemSource};
use libfuzzer_sys::fuzz_target;
use std::rc::Rc;

struct Fetch {
    host: Host,
    parts: HlsParts,
    loaded: bool,
}

impl huitzil::HlsFetch for Fetch {
    type Stream = MemSource;

    /// The first playlist request gets the playlist, later ones the reloaded one.
    fn open(
        &mut self,
        kind: u32,
        uri: &str,
        range: Option<(u64, u64)>,
    ) -> Result<Option<MemSource>, IoError> {
        if kind != 1 {
            let data = self.parts.segment(uri, range)?;
            return Ok(Some(self.host.source(data)));
        }
        let data = if !std::mem::replace(&mut self.loaded, true) {
            Rc::from(self.parts.playlist.as_slice())
        } else if let Some(reload) = &self.parts.reload {
            Rc::from(reload.as_slice())
        } else {
            return Ok(None);
        };
        Ok(Some(self.host.source_once(data)))
    }
}

fuzz_target!(|input: &[u8]| {
    let Some((control, bytes)) = Control::split(input) else {
        return;
    };
    let host = Host::new(control);
    let interrupt = input[0] & 8 != 0;
    if let Some(parts) = HlsParts::split(bytes, control) {
        let fetch = Fetch {
            host: host.clone(),
            parts,
            loaded: false,
        };
        huitzil::exercise_hls(
            "https://example.com/v/index.m3u8",
            fetch,
            || host.set_opened(),
            control.seek_targets(),
            (
                control.start_hint(),
                control.seek_tolerance_us(),
                control.hls_tolerances(),
            ),
            control.seeks_first(),
            interrupt,
        );
        return;
    }
    let data: Rc<[u8]> = bytes.into();
    huitzil::exercise(
        || host.source(data.clone()),
        || host.set_opened(),
        control.seek_targets(),
        control.start_hint(),
        control.seeks_first(),
        interrupt,
        control.decodes_sound(),
    );
});
