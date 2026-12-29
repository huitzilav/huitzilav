// SPDX-License-Identifier: MPL-2.0
use super::*;
extern "C" fn memory(p: Ptr, off: u64, dst: *mut u8, len: u64) -> i64 {
    // SAFETY: The host keeps a slice descriptor in opaque until film destroy.
    let data = unsafe { &*p.cast::<&[u8]>() };
    let rest = data.get(off as usize..).unwrap_or_default();
    let n = rest.len().min(len as usize);
    // SAFETY: The callback destination has room for len bytes.
    unsafe { ptr::copy_nonoverlapping(rest.as_ptr(), dst, n) }
    n as i64
}
extern "C" fn read(p: Ptr, off: u64, dst: *mut u8, len: u64) -> i64 {
    // SAFETY: The descriptor uses a live download and a writable buffer.
    unsafe { huitzil_http_read_at(p, off, dst, len) }
}
extern "C" fn resident(p: Ptr, off: u64, len: u64) -> i32 {
    // SAFETY: The descriptor uses a live download.
    unsafe { huitzil_http_resident(p, off, len) }
}
extern "C" fn hint(p: Ptr, h: *const Hint) {
    // SAFETY: The descriptor uses a live download and a borrowed hint.
    unsafe { huitzil_http_hint(p, h) }
}

pub(super) fn compare(handles: &[*mut Handle]) {
    compare_retry(handles, |n| panic!("read returned {n}"));
}

pub(super) fn compare_retry(handles: &[*mut Handle], mut retry: impl FnMut(i32)) {
    let mut count = 0;
    // SAFETY: Each film has one owner. Copy packet bytes before freeing.
    unsafe {
        loop {
            let mut packets = Vec::new();
            for &f in handles {
                let mut p = packet();
                let status = loop {
                    let n = huitzil_read_packet(f, &mut p);
                    if n >= 0 {
                        break n;
                    }
                    retry(n);
                };
                match status {
                    HUITZIL_END => packets.push(None),
                    HUITZIL_OK => {
                        let data = std::slice::from_raw_parts(p.data.cast::<u8>(), p.size as usize)
                            .to_vec();
                        let mut sides = Vec::new();
                        for i in 0..p.side_data_count as usize {
                            let side = *p.side_data.add(i);
                            let bytes = if side.size == 0 {
                                Vec::new()
                            } else {
                                std::slice::from_raw_parts(side.data, side.size as usize).to_vec()
                            };
                            sides.push((
                                side.kind,
                                side.id,
                                side.profile,
                                side.level,
                                side.flags,
                                side.compatibility,
                                side.mapping_type,
                                bytes,
                            ));
                        }
                        packets.push(Some((
                            p.track,
                            p.pts,
                            p.dts,
                            p.duration,
                            p.pos,
                            p.flags,
                            p.trim_start,
                            p.trim_end,
                            data,
                            sides,
                        )));
                        assert_eq!(huitzil_packet_free(f, &mut p), 0);
                    }
                    n => panic!("read returned {n}"),
                }
            }
            assert!(packets.iter().all(|p| p == &packets[0]));
            if packets[0].is_none() {
                break;
            }
            count += 1;
        }
    }
    assert!(count > 0);
}

#[test]
fn films_and_callbacks() {
    for (data, format) in [
        (MKV, HUITZIL_FORMAT_MKV),
        (
            include_bytes!("../../../../test-media/open/avc.mp4").as_slice(),
            HUITZIL_FORMAT_MP4,
        ),
    ] {
        let server = Server::new(None, move |req, out| range(req, data, out));
        let h = download(
            &server.url,
            HttpRequest {
                flags: HUITZIL_HTTP_RESUMES,
                format,
                ..Default::default()
            },
        );
        let direct = film(h);
        let mut io = Io {
            struct_size: size_of::<Io>() as _,
            size: data.len() as _,
            flags: HUITZIL_IO_SEEKABLE,
            read_at: Some(memory),
            opaque: ptr::from_ref(&data).cast_mut().cast(),
            ..Default::default()
        };
        let (mut local, mut callbacks) = (null_mut(), null_mut());
        // SAFETY: All callback data and the download outlive their film handles.
        unsafe {
            assert_eq!(huitzil_open(&io, null(), null(), &mut local), 0);
            io.opaque = h.cast();
            io.read_at = Some(read);
            io.hint = Some(hint);
            io.resident = Some(resident);
            assert_eq!(huitzil_open(&io, null(), null(), &mut callbacks), 0);
            let handles = [local, direct, callbacks];
            compare(&handles);
            let mut times = [0; 3];
            for (f, t) in handles.into_iter().zip(&mut times) {
                assert_eq!(huitzil_seek(f, 500_000, 0, t), 0)
            }
            assert!(times.iter().all(|t| *t == times[0]));
            compare(&handles);
            assert_eq!(huitzil_destroy(callbacks), 0);
            let second = film(h);
            assert_eq!(huitzil_http_destroy(h), 0);
            assert_eq!(huitzil_interrupt(direct), 0);
            let mut p = packet();
            assert_eq!(huitzil_read_packet(direct, &mut p), HUITZIL_E_ABORTED);
            assert_eq!(huitzil_read_packet(second, &mut p), 0);
            assert_eq!(huitzil_packet_free(second, &mut p), 0);
            assert_eq!(huitzil_clear_interrupt(direct), 0);
            io.opaque = ptr::from_ref(&data).cast_mut().cast();
            io.read_at = Some(memory);
            io.hint = None;
            io.resident = None;
            assert_eq!(huitzil_resume(direct, &io, 0, 0), 0);
            assert_eq!(huitzil_read_packet(direct, &mut p), 0);
            assert_eq!(huitzil_packet_free(direct, &mut p), 0);
            for f in [local, direct, second] {
                assert_eq!(huitzil_destroy(f), 0)
            }
        }
    }
}
