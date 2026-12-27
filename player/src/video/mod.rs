// SPDX-License-Identifier: MPL-2.0
mod nal;
mod surface;

use crate::{
    Failure::{Open, Read, Unsupported},
    Options, Result, Session,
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
use huitzil_core::{CodecId, Packet, SideDataKind, Track};
use std::{
    fs::File,
    io::{BufWriter, Write},
    rc::Rc,
    sync::Arc,
};
pub use surface::{Picture, Storage};

pub struct Frame {
    pub time: f64,
    pub size: Resolution,
    pub picture: Arc<Picture>,
    pub top_left: bool,
}

struct Decoder {
    decoder: DynStatelessVideoDecoder<Picture>,
    display: Rc<Display>,
    pool: surface::Pool,
    track: Track,
    buf: Vec<u8>,
    first: bool,
    top_left: bool,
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
            top_left: false,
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
                    let (ten, top_left) = nal::layout(&self.track.codec, &self.buf);
                    self.top_left = top_left;
                    self.pool.resize(&self.display, info, ten)?;
                }
                DecoderEvent::FrameReady(handle) => {
                    handle.sync().map_err(|_| Read)?;
                    let frame = Frame {
                        time: seconds(&self.track, handle.timestamp() as i64),
                        size: handle.display_resolution(),
                        picture: handle.video_frame(),
                        top_left: self.top_left,
                    };
                    emit(frame, &self.display)?;
                }
            }
        }
        Ok(())
    }
}

pub fn run(session: &Session, o: &Options) {
    let result = guarded(|| worker(session, o));
    if let Err(error) = result {
        let mut s = session.state.lock().unwrap();
        if s.done.is_some() {
            return;
        }
        eprintln!("picture unavailable: VA-API decoding or picture output failed");
        s.video.track = None;
        s.video.seek();
        if s.track.is_none() || o.pictures.is_some() {
            s.done = Some(Err(if o.pictures.is_some() {
                error
            } else {
                Unsupported(None)
            }));
            session.interrupt.interrupt();
        }
        session.changed.notify_all();
    }
}

fn worker(session: &Session, o: &Options) -> Result<()> {
    let mut s = session.state.lock().unwrap();
    while !s.opened && s.done.is_none() {
        s = session.changed.wait(s).unwrap()
    }
    let Some(track) = s.video.track.clone() else {
        return Ok(());
    };
    drop(s);
    let mut out = o
        .pictures
        .as_ref()
        .map(File::create_new)
        .transpose()
        .map_err(|_| Open)?
        .map(BufWriter::new);
    let mut decoder = Decoder::new(track.clone())?;
    let mut generation = 0;
    loop {
        let mut s = session.state.lock().unwrap();
        if s.done.is_some() || s.video.track.is_none() {
            return Ok(());
        }
        if generation != s.generation {
            generation = s.generation;
            drop(s);
            decoder = Decoder::new(track.clone())?;
            continue;
        }
        let packet = s.video.queue.pop();
        if packet.is_none() && (!s.video.eof || s.video.drained) {
            drop(session.changed.wait(s).unwrap());
            continue;
        }
        session.changed.notify_all();
        let origin = s.origin.unwrap_or_default();
        drop(s);
        decoder.decode(packet.as_ref(), |mut f, d| {
            f.time -= origin;
            if let Some(out) = &mut out {
                let hash = f.picture.checksum(d, &f.size)?;
                writeln!(out, "{:.6} {hash:016x}", f.time).map_err(|_| Read)?;
            }
            submit(session, generation, f);
            Ok(())
        })?;
        if packet.is_none() {
            if let Some(out) = &mut out {
                out.flush().map_err(|_| Read)?
            }
            let mut s = session.state.lock().unwrap();
            if generation == s.generation {
                s.video.drained = true;
                session.changed.notify_all()
            }
        }
    }
}

fn submit(session: &Session, generation: u64, f: Frame) {
    let mut s = session.state.lock().unwrap();
    if generation > 0 && f.time + 0.000_001 < s.target {
        return;
    }
    while s.generation == generation
        && s.done.is_none()
        && s.video.track.is_some()
        && s.video.frames.len() >= 4
    {
        s = session.changed.wait(s).unwrap()
    }
    if generation != s.generation || s.done.is_some() || s.video.track.is_none() {
        return;
    }
    s.report.video.width = f.size.width;
    s.report.video.height = f.size.height;
    s.report.video.bits = if f.picture.ten { 10 } else { 8 };
    s.video.frames.push_back(f);
    session.changed.notify_all();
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
