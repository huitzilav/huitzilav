// SPDX-License-Identifier: MPL-2.0
use super::*;
use std::ffi::CString;
impl State {
    pub(super) fn deliver(
        &mut self,
        data: PacketBuf,
        mut p: Packet,
        out: *mut Packet,
    ) -> Result<(), Status> {
        p.size = data.len() as _;
        let mut b = self.pool.recover(data)?;
        p.data = b.data.cast();
        if self.pool.host.is_some() {
            p.token = b.token;
            b.delivered = true;
        } else {
            self.heap.try_reserve(1).map_err(|_| Status::Memory)?;
            p.token = p.data;
            self.heap.push(*b);
        }
        write(out, p);
        Ok(())
    }
    // CAPI-D09. Drain even on errors, retaining damage until a packet arrives.
    pub(super) fn collect_events(&mut self) {
        let mut stats = self.stats.get();
        for e in self.demux.take_diagnostics() {
            let resync = matches!(
                e.rule,
                "SUB-D22" | "MKV-D36" | "TS-D03" | "MP4-D10" | "FLAC-D02" | "RAW-D03" | "OGG-D01"
            );
            if resync {
                stats.resyncs = stats.resyncs.saturating_add(1);
            }
            if resync || e.rule == "TS-D06" {
                if let Some(t) = self.tracks.iter_mut().find(|t| Some(t.id) == e.track) {
                    t.corrupt = true;
                } else {
                    self.corrupt = true;
                }
            }
            if self.events.len() < 1024 {
                self.events.push_back(e);
            }
        }
        self.stats.set(stats);
    }
}
fn intern(strings: &mut Vec<CString>, s: &str) -> *const c_char {
    if let Some(c) = strings.iter().find(|c| c.as_bytes() == s.as_bytes()) {
        return c.as_ptr();
    }
    let Ok(c) = CString::new(s) else {
        return ptr::null();
    };
    let p = c.as_ptr();
    strings.push(c);
    p
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_chapter_info(
    h: *mut Handle,
    index: u32,
    out: *mut Chapter,
) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        let AnyDemuxer::Mkv(d) = h.demux.file().map_err(|_| Status::Arg)?.0 else {
            return Err(Status::Arg);
        };
        let c = d.chapters().get(index as usize).ok_or(Status::Arg)?;
        write(
            out,
            Chapter {
                struct_size: size_of::<Chapter>() as _,
                uid: c.uid,
                start_us: (c.start_ns / 1000) as _,
                end_us: c.end_ns.map_or(i64::MIN, |n| (n / 1000) as _),
                title: c
                    .title
                    .as_deref()
                    .map_or(ptr::null(), |s| intern(&mut h.strings, s)),
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_attachment_info(
    h: *mut Handle,
    index: u32,
    out: *mut Attachment,
) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        let d = h.demux.file().map_err(|_| Status::Arg)?.0;
        let a = d.attachments().get(index as usize).ok_or(Status::Arg)?;
        write(
            out,
            Attachment {
                struct_size: size_of::<Attachment>() as _,
                name: intern(&mut h.strings, &a.name),
                media_type: intern(&mut h.strings, &a.media_type),
                size: a.length,
                ..Default::default()
            },
        );
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_read_attachment(
    h: *mut Handle,
    index: u32,
    out: *mut Packet,
) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        if index >= h.format.attachment_count {
            return Err(Status::Arg);
        }
        h.poll_abort()?;
        let d = h.demux.file().map_err(|_| Status::Arg)?.0;
        if h.format.seekable == 0 {
            return Err(Status::Unsupported);
        }
        let pos = d.attachments()[index as usize].offset;
        let data = d.read_attachment(index as usize)?;
        h.deliver(
            data,
            Packet {
                struct_size: size_of::<Packet>() as _,
                track: u32::MAX,
                pos,
                pts: i64::MIN,
                dts: i64::MIN,
                duration: i64::MIN,
                ..Default::default()
            },
            out,
        )?;
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_counters(h: *mut Handle, out: *mut Counters) -> i32 {
    call(h, |h| {
        descriptor(out)?;
        h.collect_events();
        write(out, h.stats.get());
        Ok(Status::Ok)
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_take_diagnostics(
    h: *mut Handle,
    buf: *mut Event,
    cap: u64,
    count: *mut u64,
) -> i32 {
    call(h, |h| {
        check(count)?;
        if cap > 0 {
            check(buf)?;
            if cap > isize::MAX as u64 / size_of::<Event>() as u64
                || buf
                    .addr()
                    .checked_add(cap as usize * size_of::<Event>())
                    .is_none()
            {
                return Err(Status::Arg);
            }
        }
        h.collect_events();
        let n = h.events.len().min(cap as usize);
        for i in 0..n {
            descriptor(buf.wrapping_add(i))?;
        }
        for (i, e) in h.events.drain(..n).enumerate() {
            let track = h
                .tracks
                .iter()
                .position(|t| Some(t.id) == e.track)
                .map_or(u32::MAX, |i| i as u32);
            write(
                buf.wrapping_add(i),
                Event {
                    struct_size: size_of::<Event>() as _,
                    track,
                    offset: e.offset,
                    rule: rule(e.rule),
                    ..Default::default()
                },
            );
        }
        write(count, n as _);
        Ok(Status::Ok)
    })
}
fn rule(id: &str) -> *const c_char {
    macro_rules! ids {($($id:literal),*)=>{match id {$($id=>concat!($id,"\0").as_ptr().cast(),)* _=>c"UNKNOWN".as_ptr()}}}
    ids!(
        "HLS-D02",
        "HLS-D10",
        "HLS-D12",
        "HLS-D13",
        "HLS-D16",
        "HLS-D19",
        "HLS-D25",
        "AVI-D05",
        "AVI-D06",
        "AVI-D07",
        "FLAC-D02",
        "MKV-D10",
        "MKV-D11",
        "MKV-D14",
        "MKV-D17",
        "MKV-D36",
        "MKV-D37",
        "MKV-D43",
        "MP4-D01",
        "MP4-D02",
        "MP4-D03",
        "MP4-D05",
        "MP4-D10",
        "MP4-D11",
        "MP4-D14",
        "MP4-D16",
        "MP4-D17",
        "MP4-D18",
        "MP4-D19",
        "MP4-D20",
        "OGG-D01",
        "OGG-D04",
        "RAW-D03",
        "RAW-D09",
        "TS-D03",
        "TS-D04",
        "TS-D06",
        "TS-D09",
        "TS-D35",
        "WAV-D03",
        "SUB-D03",
        "SUB-D04",
        "SUB-D05",
        "SUB-D13",
        "SUB-D15",
        "SUB-D22",
        "SUB-D23",
        "SUB-D24",
        "SUB-D06 windows-1252",
        "SUB-D06 windows-1251",
        "SUB-D06 Shift_JIS",
        "SUB-D06 GBK",
        "SUB-D06 EUC-KR",
        "SUB-D06 Big5",
        "SUB-D06 UTF-8"
    )
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_ass_font_names(
    data: *const u8,
    len: u64,
    kind: u32,
    out: *mut c_char,
    cap: u64,
    needed: *mut u64,
) -> i32 {
    guard(|| {
        check(needed)?;
        write(needed, 0);
        if !cfg!(feature = "ass") {
            return Err(Status::Unsupported);
        }
        if kind > 1
            || len > isize::MAX as u64
            || cap > isize::MAX as u64
            || (len != 0 && data.is_null())
            || (cap != 0 && out.is_null())
            || data.addr().checked_add(len as usize).is_none()
            || out.addr().checked_add(cap as usize).is_none()
        {
            return Err(Status::Arg);
        }
        #[cfg(feature = "ass")]
        {
            let input = if len == 0 {
                &[]
            } else {
                // SAFETY: The caller supplies len readable bytes, checked for null and range above.
                unsafe { std::slice::from_raw_parts(data, len as usize) }
            };
            let names = if kind == 0 {
                huitzil_container::ass::header_font_names(input)
            } else {
                huitzil_container::ass::event_font_names(input)
            };
            let size = names.iter().map(|n| n.len() as u64 + 1).sum();
            write(needed, size);
            if cap < size {
                return Err(Status::Limit);
            }
            let mut offset = 0;
            for name in names {
                // SAFETY: The caller supplies cap writable bytes. The total includes each terminator.
                unsafe {
                    ptr::copy_nonoverlapping(
                        name.as_ptr(),
                        out.cast::<u8>().add(offset),
                        name.len(),
                    );
                    offset += name.len();
                    out.add(offset).write(0);
                    offset += 1;
                }
            }
        }
        Ok(Status::Ok)
    })
}

// CAPI-D31. Translate the whole list before changing the next seek.
#[unsafe(no_mangle)]
pub(super) extern "C" fn huitzil_deliver_earlier_subtitles(
    h: *mut Handle,
    tracks: *const u32,
    count: u32,
) -> i32 {
    call(h, |h| {
        let mut ids = Vec::new();
        if count != 0 {
            check(tracks)?;
            if !fits_slice(tracks.addr(), u64::from(count) * 4) {
                return Err(Status::Arg);
            }
            // SAFETY: the host supplies count readable indices for this call.
            for &index in unsafe { std::slice::from_raw_parts(tracks, count as usize) } {
                ids.push(h.tracks.get(index as usize).ok_or(Status::Arg)?.id);
            }
        }
        if let Ok((file, _)) = h.demux.file() {
            file.deliver_earlier_subtitles(ids);
        }
        Ok(Status::Ok)
    })
}
