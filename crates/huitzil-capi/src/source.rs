// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{HintPriority, TransportHint};
#[derive(Clone)]
pub(super) enum Input {
    Host(Io),
    #[cfg(feature = "http")]
    Network(huitzil_transport_http::ReaderView),
}
pub(super) struct Source {
    pub flag: Arc<AtomicBool>,
    pub stats: Rc<Cell<Counters>>,
    pub io: Input,
    pub prefix: Vec<u8>,
    pub end: u64,
}
#[cfg(test)]
thread_local! { static CHECKS: Cell<usize> = const { Cell::new(0) }; }

impl Source {
    // CAPI-D02. Cache the prefix for forward-only sources.
    pub fn probe(&mut self) -> Result<u32, Status> {
        let mut buf = [0; 4096];
        let mut n = 0;
        let mut check_at = 512;
        while n < buf.len() {
            let got = self
                .read_at(n as u64, &mut buf[n..])
                .map_err(Status::from)?;
            if got == 0 {
                break;
            }
            n += got;
            if n >= check_at {
                #[cfg(test)]
                CHECKS.set(CHECKS.get() + 1);
                if detect_format(&buf[..n]).is_some() {
                    break;
                }
                check_at = n + n.div_ceil(4);
            }
        }
        self.prefix = buf[..n].to_vec();
        detect(&self.prefix)
    }
}
impl ByteSource for Source {
    fn size(&self) -> Option<u64> {
        self.io.size()
    }
    fn seekable(&self) -> bool {
        self.io.seekable()
    }
    fn resident(&self, offset: u64, len: u64) -> bool {
        self.io.resident(offset, len)
    }
    fn aborted(&self) -> bool {
        self.flag.load(Ordering::Relaxed) || self.io.aborted()
    }
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        if self.flag.load(Ordering::Relaxed) {
            return Err(IoError::Interrupted);
        }
        if self.io.aborted() {
            return Err(IoError::Aborted);
        }
        if off < self.prefix.len() as u64 {
            let p = &self.prefix[off as usize..];
            let n = b.len().min(p.len());
            b[..n].copy_from_slice(&p[..n]);
            return Ok(n);
        }
        if !self.seekable() && off < self.end {
            return Err(IoError::Other("backward read".into()));
        }
        let result = self.io.read_at(off, b);
        let mut stats = self.stats.get();
        stats.reads = stats.reads.saturating_add(1);
        if let Ok(n @ 1..) = result {
            self.end = off.checked_add(n as u64).ok_or(IoError::UnexpectedEof)?;
            stats.bytes_read = stats.bytes_read.saturating_add(n as u64);
        }
        self.stats.set(stats);
        if self.flag.load(Ordering::Relaxed) {
            return Err(IoError::Interrupted);
        }
        result
    }
    fn hint(&mut self, h: TransportHint) {
        self.io.hint(h)
    }
}

impl ByteSource for Input {
    fn size(&self) -> Option<u64> {
        match self {
            Self::Host(io) => (io.size != u64::MAX).then_some(io.size),
            #[cfg(feature = "http")]
            Self::Network(view) => view.size(),
        }
    }
    fn seekable(&self) -> bool {
        match self {
            Self::Host(io) => io.flags & 1 != 0,
            #[cfg(feature = "http")]
            Self::Network(view) => view.seekable(),
        }
    }
    // CAPI-D26. Older hosts leave the callback word zero.
    fn resident(&self, offset: u64, len: u64) -> bool {
        match self {
            Self::Host(io) => io.resident.is_none_or(|f| f(io.opaque, offset, len) != 0),
            #[cfg(feature = "http")]
            Self::Network(view) => view.resident(offset, len),
        }
    }
    fn aborted(&self) -> bool {
        match self {
            Self::Host(io) => io.abort.is_some_and(|f| f(io.opaque) != 0),
            #[cfg(feature = "http")]
            Self::Network(view) => view.aborted(),
        }
    }
    fn read_at(&mut self, off: u64, b: &mut [u8]) -> Result<usize, IoError> {
        match self {
            Self::Host(io) => {
                let f = io.read_at.ok_or(IoError::UnexpectedEof)?;
                let n = f(io.opaque, off, b.as_mut_ptr(), b.len() as u64);
                if n < 0 || n as u64 > b.len() as u64 {
                    return Err(IoError::Other("read callback failed".into()));
                }
                Ok(n as usize)
            }
            #[cfg(feature = "http")]
            Self::Network(view) => view.read_at(off, b),
        }
    }
    fn hint(&mut self, h: TransportHint) {
        match self {
            Self::Host(io) => {
                let Some(f) = io.hint else { return };
                let (kind, offset, len, priority) = match h {
                    TransportHint::WillRead {
                        offset,
                        len,
                        priority,
                    } => (
                        1,
                        offset,
                        len,
                        if priority == HintPriority::Now { 1 } else { 2 },
                    ),
                    TransportHint::IndexAt { offset, len } => (2, offset, len, 0),
                    TransportHint::SeekTarget { offset, len } => (3, offset, len, 0),
                    TransportHint::Landing { offset, len } => (6, offset, len, 0),
                    TransportHint::Keep { offset, len } => (5, offset, len, 0),
                    TransportHint::Sequential => (4, 0, 0, 0),
                };
                f(
                    io.opaque,
                    &Hint {
                        struct_size: size_of::<Hint>() as _,
                        kind,
                        offset,
                        len,
                        priority,
                        ..Default::default()
                    },
                )
            }
            #[cfg(feature = "http")]
            Self::Network(view) => view.hint(h),
        }
    }
}

#[test]
fn probe_one_byte_reads() {
    // Leave each byte of the zero-initialized probe buffer at zero.
    extern "C" fn read(_: Ptr, _: u64, _: *mut u8, _: u64) -> i64 {
        1
    }
    let mut source = Source {
        flag: Default::default(),
        stats: Default::default(),
        io: Input::Host(Io {
            size: 4096,
            read_at: Some(read),
            ..Default::default()
        }),
        prefix: Vec::new(),
        end: 0,
    };
    CHECKS.set(0);
    assert!(matches!(source.probe(), Err(Status::Unsupported)));
    assert_eq!(source.end, 4096);
    assert!(CHECKS.get() <= 11, "{} checks", CHECKS.get());
}

#[test]
fn resident_and_keep() {
    thread_local! {
        static KEEP: Cell<Option<Hint>> = const { Cell::new(None) };
    }
    extern "C" fn hint(_: Ptr, h: *const Hint) {
        // SAFETY: Source::hint supplies a live descriptor during the callback.
        KEEP.set(Some(unsafe { *h }));
    }
    extern "C" fn resident(_: Ptr, offset: u64, len: u64) -> i32 {
        if (offset, len) == (123, 456) { -1 } else { 0 }
    }
    let mut source = Source {
        flag: Default::default(),
        stats: Default::default(),
        io: Input::Host(Io {
            hint: Some(hint),
            ..Default::default()
        }),
        prefix: Vec::new(),
        end: 0,
    };
    assert!(source.resident(123, 457));
    source.io = Input::Host(Io {
        hint: Some(hint),
        resident: Some(resident),
        ..Default::default()
    });
    assert!(source.resident(123, 456));
    assert!(!source.resident(123, 457));
    source.hint(TransportHint::Keep {
        offset: 123,
        len: 456,
    });
    let h = KEEP.get().unwrap();
    assert_eq!((h.kind, h.offset, h.len, h.priority), (5, 123, 456, 0));
    source.hint(TransportHint::Landing {
        offset: 789,
        len: 10,
    });
    let h = KEEP.get().unwrap();
    assert_eq!((h.kind, h.offset, h.len, h.priority), (6, 789, 10, 0));
}
