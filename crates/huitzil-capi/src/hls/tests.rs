// SPDX-License-Identifier: MPL-2.0
use super::*;

#[derive(Default)]
struct Probe {
    closes: Cell<u32>,
    reads: Cell<u32>,
    abort: Cell<bool>,
    interrupt: Arc<AtomicBool>,
    mode: Cell<i32>,
}

impl Probe {
    fn host(&self) -> Rc<Host> {
        extern "C" fn open(p: Ptr, _: *const HlsRequest, out: *mut HlsStream) -> i32 {
            // SAFETY: The test keeps Probe live, and open grants a writable stream.
            let (probe, desc) = unsafe { (&*p.cast::<Probe>(), &mut *out) };
            desc.size = 1;
            match probe.mode.get() {
                1 => return 1,
                2 => return -1,
                3 => desc.struct_size = 4,
                4 => desc.flags = 2,
                5 => probe.interrupt.store(true, Ordering::Relaxed),
                6 => probe.abort.set(true),
                7 => desc.uri = c"\xff".as_ptr(),
                _ => {}
            }
            0
        }
        extern "C" fn read(p: Ptr, _: Ptr, off: u64, _: *mut u8, len: u64) -> i64 {
            // SAFETY: The test keeps Probe live through the last close.
            let probe = unsafe { &*p.cast::<Probe>() };
            probe.reads.set(probe.reads.get() + 1);
            match probe.mode.get() {
                8 => probe.interrupt.store(true, Ordering::Relaxed),
                9 => probe.abort.set(true),
                10 => return -1,
                11 => return len as i64 + 1,
                _ => {}
            }
            len.min(3 - off) as i64
        }
        extern "C" fn close(p: Ptr, _: Ptr) {
            // SAFETY: Probe outlives all streams in the test.
            let probe = unsafe { &*p.cast::<Probe>() };
            probe.closes.set(probe.closes.get() + 1);
        }
        extern "C" fn abort(p: Ptr) -> i32 {
            // SAFETY: Probe outlives all callbacks.
            unsafe { &*p.cast::<Probe>() }.abort.get().into()
        }
        Rc::new(Host {
            io: HlsIo {
                struct_size: size_of::<HlsIo>() as _,
                opaque: ptr::from_ref(self).cast_mut().cast(),
                open: Some(open),
                read_at: Some(read),
                close: Some(close),
                abort: Some(abort),
                ..Default::default()
            },
            flag: self.interrupt.clone(),
            stats: Default::default(),
            list: 0,
            failure: Default::default(),
        })
    }
}

#[test]
fn close_on_callback_errors() {
    for mode in 1..=11 {
        let probe = Probe::default();
        probe.mode.set(mode);
        let host = probe.host();
        let result = host.playlist("list", false, &Limits::default());
        match mode {
            5 | 8 => assert!(matches!(result, Err(IoError::Interrupted))),
            6 | 9 => assert!(matches!(result, Err(IoError::Aborted))),
            _ => assert!(result.is_err()),
        }
        assert_eq!(probe.closes.get(), u32::from(mode > 2));
        assert_eq!(probe.reads.get(), u32::from(mode >= 8));
    }
}
#[test]
fn bound_actual_playlist_and_reject_nul() {
    let probe = Probe::default();
    let host = probe.host();
    let mut limits = Limits {
        max_hls_playlist_bytes: 3,
        ..Default::default()
    };
    assert_eq!(
        host.playlist("list", false, &limits)
            .unwrap()
            .unwrap()
            .bytes
            .len(),
        3
    );
    limits.max_hls_playlist_bytes = 2;
    assert!(host.playlist("list", true, &limits).is_err());
    assert!(matches!(host.failure.take(), Some(Status::Limit)));
    assert!(host.playlist("a\0b", false, &limits).is_err());
    assert!(matches!(host.failure.take(), Some(Status::Data)));
    assert_eq!(probe.closes.get(), 2);
}
#[test]
fn forward_offsets_and_unwind() {
    let probe = Probe::default();
    let host = probe.host();
    let result = guard(|| {
        let mut stream = host.open("media", HlsRequest::default(), false)?.unwrap();
        let mut b = [0];
        assert!(stream.read_at(1, &mut b).is_err());
        assert_eq!(stream.read_at(0, &mut b).unwrap(), 1);
        assert!(stream.read_at(0, &mut b).is_err());
        panic!("unwind with a live stream")
    });
    assert_eq!(result, -9);
    assert_eq!(probe.reads.get(), 1);
    assert_eq!(probe.closes.get(), 1);
}
