// SPDX-License-Identifier: MPL-2.0
//! Subtitle drawing for one track, independent of the demuxer.
use super::*;
use ffi::{HUITZIL_CC1, HUITZIL_CC2, HUITZIL_CC3, HUITZIL_CC4};
use ffi::{HUITZIL_IMAGE_FORCED, HUITZIL_MASK, HUITZIL_RGBA, HUITZIL_TEXT_BOLD, HUITZIL_TEXT_BOX};
use huitzil_core::{CodecConfig, NalFormat, Rational, SideData, SideDataKind, TrackKind};
use huitzil_subtitles::{self as subs, CaptionChannel, Pixels};
use std::ffi::CString;

impl From<subs::Error> for Status {
    fn from(e: subs::Error) -> Self {
        match e {
            subs::Error::Unsupported => Self::Unsupported,
            subs::Error::Full => Self::Limit,
            subs::Error::Damaged | subs::Error::Foreign(_) => Self::Data,
        }
    }
}

fn subtitle_codec(n: u32) -> Option<CodecId> {
    Some(match n {
        21 => CodecId::DvbSubtitle,
        23 => CodecId::HdmvPgs,
        35 => CodecId::SubRip,
        36 => CodecId::Ass,
        37 => CodecId::WebVtt,
        38 => CodecId::DvdSubtitle,
        _ => return None,
    })
}

/// CAPI-D35. Captions need to know how the video data is laid out.
fn captioned(t: Track) -> Result<huitzil_core::Track, Status> {
    let codec = match t.codec {
        ffi::HUITZIL_CODEC_H264 => CodecId::H264,
        ffi::HUITZIL_CODEC_HEVC => CodecId::Hevc,
        ffi::HUITZIL_CODEC_MPEG2VIDEO => CodecId::Mpeg2Video,
        ffi::HUITZIL_CODEC_CEA608 => CodecId::Cea608,
        _ => return Err(Status::Unsupported),
    };
    let nal_format = match t.bitstream {
        0 => None,
        n @ 1..=4 => Some(NalFormat::LengthPrefixed(n as u8)),
        ffi::HUITZIL_ANNEX_B => Some(NalFormat::AnnexB),
        _ => return Err(Status::Arg),
    };
    Ok(track(t, codec, &[], nal_format))
}

fn track(
    t: Track,
    codec: CodecId,
    extradata: &[u8],
    nal_format: Option<NalFormat>,
) -> huitzil_core::Track {
    huitzil_core::Track {
        id: 0,
        kind: TrackKind::Subtitle, // nobody asks
        time_base: Rational::new(t.tb_num, t.tb_den),
        codec: CodecConfig {
            codec,
            extradata: extradata.to_vec(),
            video: None,
            audio: None,
            nal_format,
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
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_text_style_default(out: *mut TextStyle) -> i32 {
    guard(|| {
        descriptor(out)?;
        let s = subs::TextStyle::default();
        write(
            out,
            TextStyle {
                struct_size: size_of::<TextStyle>() as _,
                font: c"sans-serif".as_ptr(),
                flags: (u32::from(s.bold) * HUITZIL_TEXT_BOLD)
                    | (u32::from(s.background.is_some()) * HUITZIL_TEXT_BOX),
                size: s.size,
                outline: s.outline,
                shadow: s.shadow,
                margin: s.margin,
                color: s.color,
                outline_color: s.outline_color,
                background: s.background.unwrap_or_default(),
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}

fn style(p: *const TextStyle) -> Result<subs::TextStyle, Status> {
    if p.is_null() {
        return Ok(subs::TextStyle::default());
    }
    let s = input(p)?;
    if s.flags & !(HUITZIL_TEXT_BOLD | HUITZIL_TEXT_BOX) != 0
        || [s.size, s.outline, s.shadow, s.margin]
            .iter()
            .any(|x| !(0.0..=1.0).contains(x))
    {
        return Err(Status::Arg);
    }
    check(s.font)?;
    // SAFETY: the caller supplies a NUL-terminated family name through open.
    let font = unsafe { CStr::from_ptr(s.font) }
        .to_str()
        .map_err(|_| Status::Arg)?
        .to_owned();
    Ok(subs::TextStyle {
        font,
        size: s.size,
        bold: s.flags & HUITZIL_TEXT_BOLD != 0,
        color: s.color,
        outline: s.outline,
        outline_color: s.outline_color,
        shadow: s.shadow,
        background: (s.flags & HUITZIL_TEXT_BOX != 0).then_some(s.background),
        margin: s.margin,
    })
}

fn image_bytes(kind: u32, width: u32, height: u32) -> Option<usize> {
    let pixels = u128::from(width) * u128::from(height);
    let len = match kind {
        HUITZIL_RGBA => pixels * 4,
        HUITZIL_MASK => pixels,
        _ => return None,
    };
    (len <= isize::MAX as u128).then_some(len as usize)
}

#[cfg(kani)]
mod kani_proofs {
    #[kani::proof]
    fn kani_image_bytes() {
        let (kind, w, h) = (kani::any(), kani::any(), kani::any());
        let bytes = super::image_bytes(kind, w, h);
        let pixels = u128::from(w) * u128::from(h);
        let exact = match kind {
            1 => pixels << 2,
            2 => pixels,
            _ => {
                assert!(bytes.is_none());
                return;
            }
        };
        assert_eq!(bytes.is_some(), exact <= isize::MAX as u128);
        if let Some(n) = bytes {
            assert_eq!(n as u128, exact);
        }
    }
}

// CAPI-D34. The host keeps the array and pixels until its next callback.
fn copy_images(images: *const Image, count: u64) -> Result<Vec<subs::Image>, Status> {
    if count == 0 {
        return Ok(Vec::new());
    }
    check(images)?;
    if count > 4096 || !fits_slice(images.addr(), count * size_of::<Image>() as u64) {
        return Err(Status::Data);
    }
    let mut remaining = 256usize << 20;
    let mut result = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        // SAFETY: the renderer supplies count descriptors and the array fits.
        let image = input(unsafe { images.add(i) })?;
        let len = image_bytes(image.kind, image.width, image.height).ok_or(Status::Data)?;
        if image.size != len as u64 || len > remaining {
            return Err(Status::Data);
        }
        if len == 0 {
            continue;
        }
        remaining -= len;
        let data = bytes(image.pixels, image.size)?;
        let mut copy = Vec::new();
        copy.try_reserve(len).map_err(|_| Status::Memory)?;
        copy.extend_from_slice(data);
        let pixels = if image.kind == HUITZIL_RGBA {
            Pixels::Rgba(Arc::new(copy))
        } else {
            Pixels::Mask {
                coverage: Arc::new(copy),
                color: image.color,
            }
        };
        result.push(subs::Image {
            x: image.x,
            y: image.y,
            width: image.width,
            height: image.height,
            pixels,
            forced: image.flags & HUITZIL_IMAGE_FORCED != 0,
        });
    }
    Ok(result)
}

struct HostRenderer(TextRenderer);
impl HostRenderer {
    fn required(self) -> Result<Box<dyn subs::TextRenderer>, Status> {
        if self.0.draw.is_none() {
            return Err(Status::Unsupported);
        }
        Ok(Box::new(self))
    }
}
// SAFETY: the caller serializes calls and only moves the handle if the context allows it.
unsafe impl Send for HostRenderer {}
impl subs::TextRenderer for HostRenderer {
    fn draw(&mut self, script: &str, (w, h): (u32, u32)) -> Result<Vec<subs::Image>, subs::Error> {
        let draw = self.0.draw.ok_or(subs::Error::Damaged)?;
        let text = CString::new(script).map_err(|_| subs::Error::Damaged)?;
        let (mut images, mut count) = (ptr::null(), 0);
        if draw(
            self.0.opaque,
            text.as_ptr(),
            script.len() as _,
            w,
            h,
            &mut images,
            &mut count,
        ) != 0
        {
            return Err(subs::Error::Damaged);
        }
        copy_images(images, count).map_err(|_| subs::Error::Damaged)
    }
}

/// Opaque C handle. Only pass pointers returned by huitzil_subtitles_open or huitzil_captions_open.
pub struct Subtitles {
    decoder: subs::Subtitles,
    renderer: TextRenderer,
    cache: ImageCache,
    poisoned: bool,
}

impl Drop for Subtitles {
    fn drop(&mut self) {
        // Ownership starts at successful open, even on tracks that never call draw.
        if let Some(close) = self.renderer.close {
            close(self.renderer.opaque)
        }
    }
}

#[derive(Default)]
struct ImageCache {
    last_id: u64,
    place: [f64; 4],
    pixels: Vec<(Pixels, u64)>,
    images: Vec<Image>,
}

fn buffer(p: &Pixels) -> &Arc<Vec<u8>> {
    match p {
        Pixels::Rgba(data) | Pixels::Mask { coverage: data, .. } => data,
    }
}

impl ImageCache {
    // CAPI-D33. Keep the last nonempty picture alive so a new allocation cannot reuse its address.
    fn update(&mut self, images: &[subs::Image]) {
        if images.is_empty() {
            return;
        }
        let mut next = Vec::with_capacity(images.len());
        self.images.clear();
        for image in images {
            let data = buffer(&image.pixels);
            let id = if let Some((_, id)) = next
                .iter()
                .chain(&self.pixels)
                .find(|(p, _)| Arc::ptr_eq(buffer(p), data))
            {
                *id
            } else {
                self.last_id += 1;
                self.last_id
            };
            next.push((image.pixels.clone(), id));
            let (kind, color) = match image.pixels {
                Pixels::Rgba(_) => (HUITZIL_RGBA, [0; 4]),
                Pixels::Mask { color, .. } => (HUITZIL_MASK, color),
            };
            self.images.push(Image {
                struct_size: size_of::<Image>() as _,
                kind,
                id,
                x: image.x,
                y: image.y,
                width: image.width,
                height: image.height,
                pixels: data.as_ptr(),
                size: data.len() as _,
                color,
                flags: u32::from(image.forced) * HUITZIL_IMAGE_FORCED,
                ..Default::default()
            });
        }
        self.pixels = next;
    }
}

fn call(h: *mut Subtitles, f: impl FnOnce(&mut Subtitles) -> Call) -> i32 {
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
pub(super) extern "C" fn huitzil_subtitles_open(
    t: *const Track,
    r: *const TextRenderer,
    s: *const TextStyle,
    out: *mut *mut Subtitles,
) -> i32 {
    guard(|| {
        check(out)?;
        let t = input(t)?;
        let codec = subtitle_codec(t.codec).ok_or(Status::Unsupported)?;
        let extradata = bytes(t.extradata, t.extradata_size)?;
        let track = track(t, codec, extradata, None);
        open(r, s, out, |renderer, style| {
            Ok(match codec {
                CodecId::SubRip | CodecId::Ass | CodecId::WebVtt => {
                    subs::Subtitles::text(&track, renderer.required()?, style)?
                }
                _ => subs::Subtitles::new(&track)?,
            })
        })
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_from_sup(
    data: *const u8,
    size: u64,
    out: *mut *mut Subtitles,
) -> i32 {
    guard(|| {
        check(out)?;
        let data = bytes(data, size)?;
        open(ptr::null(), ptr::null(), out, |_, _| {
            Ok(subs::Subtitles::from_sup(data)?)
        })
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_from_vobsub(
    idx: *const u8,
    idx_size: u64,
    sub: *const u8,
    sub_size: u64,
    track_index: i32,
    out: *mut *mut Subtitles,
) -> i32 {
    guard(|| {
        check(out)?;
        let idx = bytes(idx, idx_size)?;
        let sub = bytes(sub, sub_size)?;
        let track_index = (track_index >= 0).then_some(track_index as u32);
        open(ptr::null(), ptr::null(), out, |_, _| {
            Ok(subs::Subtitles::from_vobsub(idx, sub, track_index)?)
        })
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_set_pq_palette(h: *mut Subtitles, pq: i32) -> i32 {
    call(h, |h| {
        h.decoder.set_pq_palette(pq != 0);
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_captions_open(
    t: *const Track,
    channel: u32,
    r: *const TextRenderer,
    s: *const TextStyle,
    out: *mut *mut Subtitles,
) -> i32 {
    guard(|| {
        check(out)?;
        let track = captioned(input(t)?)?;
        let channel = match channel {
            HUITZIL_CC1 => CaptionChannel::Cc1,
            HUITZIL_CC2 => CaptionChannel::Cc2,
            HUITZIL_CC3 => CaptionChannel::Cc3,
            HUITZIL_CC4 => CaptionChannel::Cc4,
            _ => return Err(Status::Arg),
        };
        open(r, s, out, |renderer, style| {
            Ok(subs::Subtitles::captions(
                &track,
                channel,
                renderer.required()?,
                style,
            )?)
        })
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_captions_708_open(
    t: *const Track,
    service: u32,
    r: *const TextRenderer,
    s: *const TextStyle,
    out: *mut *mut Subtitles,
) -> i32 {
    guard(|| {
        check(out)?;
        let track = captioned(input(t)?)?;
        if !(1..=63).contains(&service) {
            return Err(Status::Arg);
        }
        open(r, s, out, |renderer, style| {
            Ok(subs::Subtitles::captions_708(
                &track,
                service as u8,
                renderer.required()?,
                style,
            )?)
        })
    })
}

fn open(
    r: *const TextRenderer,
    s: *const TextStyle,
    out: *mut *mut Subtitles,
    decoder: impl FnOnce(HostRenderer, subs::TextStyle) -> Result<subs::Subtitles, Status>,
) -> Call {
    let renderer = if r.is_null() {
        TextRenderer::default()
    } else {
        let calls = input(r)?;
        if calls.flags != 0 || calls.draw.is_none() {
            return Err(Status::Arg);
        }
        calls
    };
    let decoder = decoder(HostRenderer(renderer), style(s)?)?;
    write(
        out,
        Box::into_raw(Box::new(Subtitles {
            decoder,
            renderer,
            cache: ImageCache::default(),
            poisoned: false,
        })),
    );
    Ok(Status::Ok)
}

/// The host's own bytes, for calls that keep nothing of them.
struct Borrowed(&'static [u8]);
impl HostBuffer for Borrowed {
    fn bytes(&self) -> &[u8] {
        self.0
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        unreachable!("subtitle packets are only read")
    }
}

/// CAPI-D35. Only for the length of a call. Video packets are large, and captions a few bytes of them.
fn packet(p: &Packet) -> Result<huitzil_core::Packet, Status> {
    let time = |t| (t != i64::MIN).then_some(t);
    Ok(huitzil_core::Packet {
        track_id: 0,
        pts: time(p.pts),
        dts: time(p.dts),
        duration: p.duration.max(0),
        data: PacketBuf::Host(Box::new(Borrowed(bytes(p.data.cast(), p.size)?))),
        side_data: Vec::new(),
        keyframe: true,
        pos: 0,
        trim_start_samples: 0,
        trim_end_samples: 0,
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_caption_channels(
    t: *const Track,
    p: *const Packet,
    out: *mut u32,
) -> i32 {
    guard(|| {
        check(out)?;
        write(out, 0);
        let track = captioned(input(t)?)?;
        let packet = packet(&input(p)?)?;
        let found = subs::caption_channels(&track, &packet).fold(0, |found, channel| {
            found
                | match channel {
                    CaptionChannel::Cc1 => HUITZIL_CC1,
                    CaptionChannel::Cc2 => HUITZIL_CC2,
                    CaptionChannel::Cc3 => HUITZIL_CC3,
                    CaptionChannel::Cc4 => HUITZIL_CC4,
                }
        });
        write(out, found);
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_push(h: *mut Subtitles, p: *const Packet) -> i32 {
    call(h, |h| {
        let p = input(p)?;
        let mut packet = packet(&p)?;
        if p.side_data_count != 0 {
            check(p.side_data)?;
            if !fits_slice(
                p.side_data.addr(),
                u64::from(p.side_data_count) * size_of::<Side>() as u64,
            ) {
                return Err(Status::Arg);
            }
        }
        for i in 0..p.side_data_count as usize {
            // SAFETY: the host keeps the packet list alive through push.
            let e = input(unsafe { p.side_data.add(i) })?;
            if e.kind == ffi::HUITZIL_BLOCK_ADDITIONAL {
                packet.side_data.push(SideData {
                    kind: SideDataKind::BlockAdditional,
                    id: e.id,
                    mapping_type: e.mapping_type,
                    data: bytes(e.data, e.size)?.to_vec(),
                });
            }
        }
        h.decoder.push(&packet)?;
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_end(h: *mut Subtitles) -> i32 {
    call(h, |h| {
        h.decoder.end();
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_draw(
    h: *mut Subtitles,
    time: i64,
    w: u32,
    height: u32,
    out: *mut Picture,
) -> i32 {
    if descriptor(out).is_err() {
        return Status::Arg as i32;
    }
    // SAFETY: the checked output is writable even when the handle is poisoned.
    unsafe {
        ptr::addr_of_mut!((*out).images).write(ptr::null());
        ptr::addr_of_mut!((*out).image_count).write(0);
    }
    call(h, |h| {
        let picture = h.decoder.draw(time, (w, height))?;
        let place = picture.place(w.into(), height.into());
        let moved = !picture.images.is_empty() && place != h.cache.place;
        if picture.changed {
            h.cache.update(picture.images);
        }
        h.cache.place = place;
        let mut result = Picture {
            struct_size: size_of::<Picture>() as _,
            changed: (picture.changed || moved).into(),
            canvas_width: picture.canvas.0,
            canvas_height: picture.canvas.1,
            place,
            images: if picture.images.is_empty() {
                ptr::null()
            } else {
                h.cache.images.as_ptr()
            },
            image_count: picture.images.len() as _,
            ..Default::default()
        };
        result.next_change_us = h.decoder.next_change().unwrap_or(i64::MIN);
        write(out, result);
        Ok(Status::Ok)
    })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_reset(h: *mut Subtitles) -> i32 {
    call(h, |h| {
        h.decoder.reset();
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_subtitles_destroy(h: *mut Subtitles) -> i32 {
    guard(|| {
        if !h.is_null() {
            check(h)?;
            // SAFETY: the host gives up the unique pointer returned by open exactly once.
            drop(unsafe { Box::from_raw(h) })
        }
        Ok(Status::Ok)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_subtitle_codec_comes_back() {
        let ids: Vec<_> = (0..=44)
            .filter(|&n| {
                subtitle_codec(n).is_some_and(|c| {
                    assert_eq!(codec(c), n);
                    true
                })
            })
            .collect();
        assert_eq!(ids, [21, 23, 35, 36, 37, 38]);
    }

    #[test]
    fn mask_id_follows_the_allocation() {
        let mut cache = ImageCache::default();
        let coverage = Arc::new(vec![255]);
        for color in [1, 2, 3] {
            let image = subs::Image {
                x: color.into(),
                y: 0,
                width: 1,
                height: 1,
                pixels: Pixels::Mask {
                    coverage: coverage.clone(),
                    color: [color; 4],
                },
                forced: false,
            };
            cache.update(&[image.clone(), image]);
            assert_eq!((cache.images[0].id, cache.images[1].id), (1, 1));
            assert_eq!(cache.images[1].color, [color; 4]);
            cache.update(&[]);
        }
    }

    #[test]
    fn panic_poisons_until_destroy() {
        let t = Track {
            struct_size: size_of::<Track>() as _,
            codec: 23,
            tb_num: 1,
            tb_den: 1000,
            ..Default::default()
        };
        let mut h = ptr::null_mut();
        assert_eq!(
            huitzil_subtitles_open(&t, ptr::null(), ptr::null(), &mut h),
            0
        );
        assert_eq!(call(h, |_| panic!("test panic")), -9);
        assert_eq!(huitzil_subtitles_reset(h), -9);
        let mut p = Picture {
            struct_size: size_of::<Picture>() as _,
            image_count: 1,
            images: ptr::dangling(),
            ..Default::default()
        };
        assert_eq!(huitzil_subtitles_draw(h, 0, 1, 1, &mut p), -9);
        assert!(p.images.is_null() && p.image_count == 0);
        assert_eq!(huitzil_subtitles_destroy(h), 0);
    }
}
