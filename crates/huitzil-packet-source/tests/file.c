/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil_packet_source.h"
#include <assert.h>

void file_contract(const huitzil_pks_api *a, huitzil_pks_source *s) {
    assert(a->version == 2);
    huitzil_pks_info info = {.struct_size = sizeof(info)};
    assert(a->wait_open(s, &info) == HUITZIL_PKS_OK);
    assert(info.container == HUITZIL_PKS_MKV && info.track_count == 4);
    assert(info.landed_us == info.zero_us && !info.list_position_us);
    huitzil_pks_track t = {.struct_size = sizeof(t)};
    assert(a->track(s, 2, &t) == HUITZIL_PKS_OK);
    assert(t.codec == HUITZIL_PKS_FLAC && !t.flags && t.extradata_size == 34);
    huitzil_pks_packet p = {.struct_size = sizeof(p)};
    a->interrupt_read(s, 1);
    assert(a->read(s, &p) == HUITZIL_PKS_E_INTERRUPTED);
    a->interrupt_read(s, 0);
    assert(a->read(s, &p) == HUITZIL_PKS_OK && p.size && p.token);
    a->free_packet(p.token);
    int64_t landing;
    assert(a->seek(s, 500000, 0, &landing) == HUITZIL_PKS_OK && landing <= 500000);
    huitzil_pks_state state = {.struct_size = sizeof(state)};
    a->state(s, &state);
    assert(!state.status && !state.queued_bytes && !state.queued_us);
}
