// SPDX-License-Identifier: MPL-2.0
mod nal;
mod surface;

use crate::{
    Failure::{Open, Read, Unsupported},
    Options, Result, input,
    reader::seconds,
};
use cros_codecs::{
    BlockingMode, Resolution,
    decoder::{
        DecodedHandle, DecoderEvent,
        stateless::{
            DecodeError, DynStatelessVideoDecoder, StatelessDecoder, StatelessVideoDecoder,
            h264::H264, h265::H265, vp8::Vp8, vp9::Vp9,
        },
    },
    libva::Display,
};
use huitzil_core::{CodecId, Packet, SideDataKind, Track, TrackKind};
use std::{
    fs::File,
    io::{BufWriter, Write},
    rc::Rc,
    sync::Arc,
};
pub use surface::Picture;

pub struct Frame {
    pub time: f64,
    pub size: Resolution,
    pub picture: Arc<Picture>,
}

struct Decoder {
    decoder: DynStatelessVideoDecoder<Picture>,
    display: Rc<Display>,
    pool: surface::Pool,
    track: Track,
    buf: Vec<u8>,
    first: bool,
}

impl Decoder {
    fn new(track: Track) -> Result<Self> {
        let display = Display::open().ok_or(Read)?;
        let mode = BlockingMode::Blocking;
        let decoder = match track.codec.codec {
            CodecId::H264 => StatelessDecoder::<H264, _>::new_vaapi(display.clone(), mode)
                .map_err(|_| Read)?
                .into_trait_object(),
            CodecId::Hevc => StatelessDecoder::<H265, _>::new_vaapi(display.clone(), mode)
                .map_err(|_| Read)?
                .into_trait_object(),
            CodecId::Vp8 => StatelessDecoder::<Vp8, _>::new_vaapi(display.clone(), mode)
                .map_err(|_| Read)?
                .into_trait_object(),
            CodecId::Vp9 => StatelessDecoder::<Vp9, _>::new_vaapi(display.clone(), mode)
                .map_err(|_| Read)?
                .into_trait_object(),
            _ => return Err(Read),
        };
        Ok(Self {
            decoder,
            display,
            pool: Default::default(),
            track,
            buf: vec![],
            first: true,
        })
    }

    fn decode(
        &mut self,
        packet: Option<&Packet>,
        mut emit: impl FnMut(Frame, &Rc<Display>) -> Result<()>,
    ) -> Result<()> {
        let Some(packet) = packet else {
            self.decoder.flush().map_err(|_| Read)?;
            return self.events(&mut emit);
        };
        for data in &packet.side_data {
            if data.kind == SideDataKind::NewExtradata {
                self.track.codec.extradata.clone_from(&data.data);
                self.first = true;
            }
        }
        nal::prepare(&mut self.buf, &self.track.codec, &packet.data, self.first)?;
        self.first = false;
        let stamp = packet.pts.or(packet.dts).unwrap_or_default() as u64;
        let mut at = 0;
        let mut stalls = 0;
        while at < self.buf.len() {
            match self
                .decoder
                .decode(stamp, &self.buf[at..], &mut || self.pool.take())
            {
                Ok(0) | Err(DecodeError::CheckEvents | DecodeError::NotEnoughOutputBuffers(_)) => {
                    stalls += 1;
                    if stalls > 16 {
                        return Err(Read);
                    }
                }
                Ok(n) => {
                    at += n;
                    stalls = 0;
                }
                Err(_) => return Err(Read),
            }
            self.events(&mut emit)?;
        }
        Ok(())
    }
    fn events(&mut self, emit: &mut impl FnMut(Frame, &Rc<Display>) -> Result<()>) -> Result<()> {
        while let Some(event) = self.decoder.next_event() {
            match event {
                DecoderEvent::FormatChanged => {
                    let info = self.decoder.stream_info().ok_or(Read)?;
                    self.pool.resize(
                        &self.display,
                        info,
                        nal::ten_bit(&self.track.codec, &self.buf),
                    )?;
                }
                DecoderEvent::FrameReady(handle) => {
                    handle.sync().map_err(|_| Read)?;
                    let frame = Frame {
                        time: seconds(&self.track, handle.timestamp() as i64),
                        size: handle.display_resolution(),
                        picture: handle.video_frame(),
                    };
                    emit(frame, &self.display)?;
                }
            }
        }
        Ok(())
    }
}

pub fn dump(options: &Options, path: &str) -> Result<()> {
    let mut source = input::open(options, huitzil_transport_http::Interrupter::new())?;
    let track = source
        .tracks()
        .iter()
        .find(|t| t.kind == TrackKind::Video)
        .ok_or(Unsupported(None))?
        .clone();
    let origin = source.origin().unwrap_or_default();
    let mut decoder = Decoder::new(track.clone())?;
    let mut out = BufWriter::new(File::create_new(path).map_err(|_| Open)?);
    loop {
        let packet = source.packet()?;
        if packet.as_ref().is_some_and(|p| p.track_id != track.id) {
            continue;
        }
        decoder.decode(packet.as_ref(), |f, d| {
            let hash = f.picture.checksum(d, &f.size)?;
            writeln!(out, "{:.6} {hash:016x}", f.time - origin).map_err(|_| Read)
        })?;
        if packet.is_none() {
            return out.flush().map_err(|_| Read);
        }
    }
}

// A decoder panic must not leave a terminal in raw mode or stop the audio.
// Leave diagnostics from other threads and from normal player code alone.
thread_local! {static DECODING:std::cell::Cell<bool>=const { std::cell::Cell::new(false) };}
pub fn guarded<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !DECODING.get() {
                previous(info)
            }
        }));
    });
    DECODING.set(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    DECODING.set(false);
    result.unwrap_or(Err(Read))
}
