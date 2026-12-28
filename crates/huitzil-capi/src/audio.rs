// SPDX-License-Identifier: MPL-2.0
//! Sound decoders. They know nothing of the demuxer handles: a track and its packets are all they need.
use super::*;
use huitzil_audio as audio;
use huitzil_core::{AudioParams, CodecConfig, Rational, SideData, SideDataKind, TrackKind};
use std::ffi::CString;

/// Opaque C handle. Only pass pointers returned by `huitzil_audio_open`.
pub struct Audio {
    decoder: audio::AudioDecoder,
    /// Its buffers are used again for every packet.
    packet: huitzil_core::Packet,
    samples: Vec<f32>,
    name: CString,
    poisoned: bool,
}

impl From<audio::Error> for Status {
    fn from(e: audio::Error) -> Self {
        match e {
            audio::Error::Unsupported => Self::Unsupported,
            audio::Error::Allocation => Self::Memory,
            audio::Error::Damaged | audio::Error::Foreign(_) => Self::Data,
        }
    }
}

/// CAPI-D28. What the decoders look at in a track.
fn track(t: &Track) -> Result<huitzil_core::Track, Status> {
    Ok(huitzil_core::Track {
        id: 0,
        kind: TrackKind::Audio,
        time_base: Rational::new(t.tb_num, t.tb_den),
        codec: CodecConfig {
            codec: audio_codec(t).ok_or(Status::Unsupported)?,
            extradata: bytes(t.extradata, t.extradata_size)?.to_vec(),
            video: None,
            audio: Some(AudioParams {
                profile: None,
                sample_rate: t.sample_rate,
                channels: t.channels.try_into().map_err(|_| Status::Arg)?,
                bits_per_sample: t.bits_per_sample.try_into().ok(),
            }),
            nal_format: None,
        },
        language: None,
        default: true,
        duration: None,
        name: None,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        original: false,
        commentary: false,
        codec_delay_ns: None,
        seek_preroll_ns: None,
        block_addition_mappings: Vec::new(),
    })
}

/// CAPI-D30. A decoder that the host brings along.
struct HostCodec {
    calls: AudioCodec,
    name: String,
    /// As the host described it, without what it lends only for the call.
    track: Track,
}
// SAFETY: the context pointer is only handed back to the host, on the thread that makes the call. The host serializes
// the calls on a decoder and may move it between threads only if its own context allows that.
unsafe impl Send for HostCodec {}
// SAFETY: as above. Nobody else shares the codec, each decoder has its own.
unsafe impl Sync for HostCodec {}

fn host_result(status: i32) -> Result<(), audio::Error> {
    match status {
        0 => Ok(()),
        -4 => Err(audio::Error::Unsupported),
        -5 => Err(audio::Error::Allocation),
        _ => Err(audio::Error::Damaged),
    }
}
impl HostCodec {
    fn new(p: *const AudioCodec, t: &Track) -> Result<Self, Status> {
        let calls = input(p)?;
        if calls.name.is_null()
            || calls.open.is_none()
            || calls.decode.is_none()
            || calls.close.is_none()
            || calls.flags > 1
        {
            return Err(Status::Arg);
        }
        // SAFETY: the host supplies a NUL-terminated name.
        let name = unsafe { CStr::from_ptr(calls.name) };
        Ok(Self {
            calls,
            name: name.to_string_lossy().into_owned(),
            track: Track {
                struct_size: size_of::<Track>() as _,
                language: ptr::null(),
                name: ptr::null(),
                side_data_count: 0,
                side_data: ptr::null(),
                reserved: Default::default(),
                ..*t
            },
        })
    }
}
impl audio::Codec for HostCodec {
    fn name(&self) -> &str {
        &self.name
    }
    fn supports(&self, _: &huitzil_core::Track) -> bool {
        true // its open says so
    }
    fn decoder(
        &self,
        track: &huitzil_core::Track,
    ) -> Result<Box<dyn audio::Decoder>, audio::Error> {
        let settings = &track.codec.extradata;
        let track = Track {
            extradata: if settings.is_empty() {
                ptr::null()
            } else {
                settings.as_ptr()
            },
            extradata_size: settings.len() as _,
            ..self.track
        };
        let open = self.calls.open.ok_or(audio::Error::Unsupported)?;
        let mut context = ptr::null_mut();
        host_result(open(self.calls.opaque, &track, &mut context))?;
        Ok(Box::new(HostDecoder {
            calls: self.calls,
            context,
        }))
    }
}

fn sample_count(frames: u64, channels: u16) -> Option<usize> {
    let count = u128::from(frames) * u128::from(channels);
    (count <= (isize::MAX as usize / size_of::<f32>()) as u128).then_some(count as usize)
}

#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    fn kani_sample_count() {
        let (frames, channels) = (kani::any(), kani::any());
        let count = super::sample_count(frames, channels);
        let exact = u128::from(frames) * u128::from(channels);
        assert_eq!(count.is_some(), exact * 4 <= isize::MAX as u128);
        if let Some(n) = count {
            assert_eq!(n as u128, exact);
        }
    }
}

struct HostDecoder {
    calls: AudioCodec,
    context: Ptr,
}
// SAFETY: see HostCodec.
unsafe impl Send for HostDecoder {}
impl audio::Decoder for HostDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        out: &mut Vec<f32>,
    ) -> Result<audio::AudioFormat, audio::Error> {
        out.clear();
        let decode = self.calls.decode.ok_or(audio::Error::Unsupported)?;
        let mut s = Samples {
            struct_size: size_of::<Samples>() as _,
            ..Default::default()
        };
        // The rest is there for later versions.
        let packet = Packet {
            struct_size: size_of::<Packet>() as _,
            pts: i64::MIN,
            dts: i64::MIN,
            duration: i64::MIN,
            pos: u64::MAX,
            data: if data.is_empty() {
                ptr::null_mut()
            } else {
                data.as_ptr().cast_mut().cast()
            },
            size: data.len() as _,
            ..Default::default()
        };
        host_result(decode(self.context, &packet, &mut s))?;
        let channels = u16::try_from(s.channels).map_err(|_| audio::Error::Damaged)?;
        let count = sample_count(s.frames, channels).ok_or(audio::Error::Damaged)?;
        if count > 0 {
            check(s.data).map_err(|_| audio::Error::Damaged)?;
            out.try_reserve(count)
                .map_err(|_| audio::Error::Allocation)?;
            // SAFETY: the host keeps frames times channels samples alive until its next callback for this decoder.
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(s.data, count) });
        }
        Ok(audio::AudioFormat {
            sample_rate: s.sample_rate,
            channels,
            layout: s.layout,
        })
    }
    fn reset(&mut self) {
        if let Some(reset) = self.calls.reset {
            reset(self.context)
        }
    }
}
impl Drop for HostDecoder {
    fn drop(&mut self) {
        if let Some(close) = self.calls.close {
            close(self.context)
        }
    }
}

// CAPI-D05, for this kind of handle.
fn call(h: *mut Audio, f: impl FnOnce(&mut Audio) -> Call) -> i32 {
    guard(|| {
        check(h)?;
        // SAFETY: the host passes a live handle and serializes its calls.
        let h = unsafe { &mut *h };
        if h.poisoned {
            return Err(Status::Internal);
        }
        h.poisoned = true;
        let result = f(h);
        h.poisoned = false;
        result
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_audio_open(
    t: *const Track,
    codec: *const AudioCodec,
    out: *mut *mut Audio,
) -> i32 {
    guard(|| {
        check(out)?;
        let t = input(t)?;
        let mut codecs = audio::Codecs::builtin();
        if !codec.is_null() {
            let codec = HostCodec::new(codec, &t)?;
            codecs = if codec.calls.flags & 1 != 0 {
                codecs.fall_back(codec)
            } else {
                codecs.prefer(codec)
            };
        }
        let decoder = codecs.open(&track(&t)?)?;
        write(
            out,
            Box::into_raw(Box::new(Audio {
                decoder,
                packet: huitzil_core::Packet {
                    side_data: Vec::new(),
                    track_id: 0,
                    pts: None,
                    dts: None,
                    duration: 0,
                    keyframe: true,
                    pos: 0,
                    data: PacketBuf::from_vec(Vec::new()),
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                },
                samples: Vec::new(),
                name: CString::default(),
                poisoned: false,
            })),
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_audio_info(h: *mut Audio, out: *mut AudioFormat) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        h.name = CString::new(h.decoder.codec_name()).unwrap_or_default();
        let format = h.decoder.format();
        write(
            out,
            AudioFormat {
                struct_size: size_of::<AudioFormat>() as _,
                sample_rate: format.sample_rate,
                channels: format.channels.into(),
                layout: format.layout,
                codec: h.name.as_ptr(),
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_audio_decode(
    h: *mut Audio,
    p: *const Packet,
    out: *mut Samples,
) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        // CAPI-D29. The samples of the packet before are gone, whatever happens.
        // SAFETY: the descriptor is checked and the host grants exclusive access.
        unsafe {
            ptr::addr_of_mut!((*out).data).write(ptr::null());
            ptr::addr_of_mut!((*out).frames).write(0);
        }
        let p = input(p)?;
        let data = bytes(p.data.cast_const().cast(), p.size)?;
        let packet = &mut h.packet;
        packet.side_data.clear();
        if p.side_data_count != 0 {
            check(p.side_data)?;
        }
        for i in 0..p.side_data_count as usize {
            // SAFETY: the host passes on the list of huitzil_read_packet while it is valid.
            let entry = input(unsafe { p.side_data.add(i) })?;
            if entry.kind == 5 {
                packet.side_data.push(SideData {
                    kind: SideDataKind::NewExtradata,
                    id: 0,
                    mapping_type: 0,
                    data: bytes(entry.data, entry.size)?.to_vec(),
                });
            }
        }
        // CAPI-D29. The buffer is kept.
        let empty = PacketBuf::from_vec(Vec::new());
        let mut copy = std::mem::replace(&mut packet.data, empty).into_vec();
        copy.clear();
        copy.try_reserve(data.len()).map_err(|_| Status::Memory)?;
        copy.extend_from_slice(data);
        packet.data = PacketBuf::from_vec(copy);
        packet.duration = p.duration.max(0); // unknown is negative
        packet.trim_start_samples = p.trim_start;
        packet.trim_end_samples = p.trim_end;
        let done = h.decoder.decode(packet, &mut h.samples)?;
        let format = h.decoder.format();
        write(
            out,
            Samples {
                struct_size: size_of::<Samples>() as _,
                sample_rate: format.sample_rate,
                channels: format.channels.into(),
                layout: format.layout,
                data: if h.samples.is_empty() {
                    ptr::null()
                } else {
                    h.samples.as_ptr()
                },
                frames: done.frames as _,
                cut_start: done.cut_start as _,
                format_changed: done.format_changed.into(),
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_audio_reset(h: *mut Audio) -> i32 {
    call(h, |h| {
        h.decoder.reset();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_audio_destroy(h: *mut Audio) -> i32 {
    guard(|| {
        if !h.is_null() {
            check(h)?;
            // SAFETY: the host gives up the unique live pointer returned by huitzil_audio_open exactly once.
            drop(unsafe { Box::from_raw(h) })
        }
        Ok(Status::Ok)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sound_codec_comes_back() {
        let sound: Vec<u32> = (0..=43)
            .filter(|&n| {
                let t = Track {
                    codec: n,
                    bits_per_sample: 24,
                    ..Default::default()
                };
                audio_codec(&t).is_some_and(|id| {
                    assert_eq!(codec(id), n);
                    true
                })
            })
            .collect();
        assert_eq!(
            sound,
            [0, 5, 6, 7, 8, 9, 14, 15, 16, 17, 18, 19, 20, 31, 32, 33, 34]
        );
    }
}
