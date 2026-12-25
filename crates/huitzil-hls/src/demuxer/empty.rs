// SPDX-License-Identifier: MPL-2.0
use super::*;

// HLS-D31: during a growing seek, sniffing can reach the listed end before
// seeing a byte. Keep the old reader's cursor until we know the format.
// HLS-D17 reopens its source at seg_pos, so two media streams never coexist.
pub(super) fn detect_run<F: SegmentFetcher>(
    shared: &Rc<RefCell<SharedChain<F>>>,
    start: usize,
    seeking: bool,
) -> Result<RunFormat, Error> {
    let mut st = shared.borrow_mut();
    if st.playlist.segments[start].map.is_some() {
        st.reset_for_run(start);
        return Ok(RunFormat::Fmp4);
    }
    let restore = (seeking && !st.playlist.end_list).then(|| {
        let map = st.run_map.clone();
        let init = (st.init_pending, st.init_pos);
        let cursor = (st.seg_idx, st.active_seg_idx, st.seg_pos, st.run_ended);
        let peek = (
            std::mem::take(&mut st.peek_buf),
            st.peek_pos,
            st.virtual_pos,
        );
        let sequence = st.current_sequence;
        move |st: &mut SharedChain<F>| {
            st.run_map = map;
            (st.init_pending, st.init_pos) = init;
            (st.seg_idx, st.active_seg_idx, st.seg_pos, st.run_ended) = cursor;
            (st.peek_buf, st.peek_pos, st.virtual_pos) = peek;
            st.current_sequence = sequence;
            st.seg_source = None;
        }
    });
    st.reset_for_run(start);
    drop(st);
    let result = sniff_first_segment(shared);
    if result.is_err()
        && let Some(restore) = restore
    {
        restore(&mut shared.borrow_mut())
    }
    result
}

// HLS-D31: only a completed run can be skipped. Growing tails and I/O
// failures propagate from the chain before it can report EOF.
pub(super) fn discover_media<F: SegmentFetcher, A: Allocator>(
    shared: &Rc<RefCell<SharedChain<F>>>,
    allocator: &SharedAllocator<A>,
    limits: Limits,
    mut start: usize,
    hinted: bool,
) -> Result<(usize, InnerDemuxer<F, A>), Error> {
    loop {
        let inner = open_run(shared, allocator, limits, start, hinted)?;
        if !matches!(inner, InnerDemuxer::Empty) {
            return Ok((start, inner));
        }
        if hinted {
            return Err(Error::NoMedia);
        }
        let next = shared.borrow().seg_idx;
        start = find_next_non_gap(shared, next).map_err(|_| {
            if shared.borrow().playlist.end_list {
                Error::NoMedia
            } else {
                Error::NotReady
            }
        })?;
    }
}
