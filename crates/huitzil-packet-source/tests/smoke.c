// SPDX-License-Identifier: MPL-2.0
#include "huitzil_packet_source.h"
#include <assert.h>
#include <stdio.h>
#include <threads.h>

#if UINTPTR_MAX == UINT64_MAX
_Static_assert(sizeof(huitzil_pks_request)==56 && sizeof(huitzil_pks_net)==80 && sizeof(huitzil_pks_config)==48, "inputs");
_Static_assert(sizeof(huitzil_pks_info)==64 && sizeof(huitzil_pks_state)==56 && sizeof(huitzil_pks_api)==120 && sizeof(huitzil_pks_window)==48, "table");
_Static_assert(sizeof(huitzil_pks_track)==192 && sizeof(huitzil_pks_packet)==104, "output");
#endif

typedef struct host { mtx_t lock; cnd_t done; int released, streams; } host;
static int32_t start(void *ctx, const huitzil_pks_request *r, void **out) {
    assert(r->struct_size == sizeof(*r));
    *out = fopen(r->uri, "rb");
    if (!*out) return -2;
    ((host *)ctx)->streams++;
    return 0;
}
static int64_t get(void *ctx, void *stream, uint8_t *dst, uint64_t len) {
    (void)ctx;
    return (int64_t)fread(dst, 1, len, stream);
}
static const char *redirect(void *ctx, void *stream) {
    (void)ctx;
    (void)stream;
    return NULL;
}
static void finish(void *ctx, void *stream) {
    ((host *)ctx)->streams--;
    fclose(stream);
}
static void interrupt(void *ctx, int32_t on) {
    (void)ctx;
    (void)on;
}
static void released(void *ctx) {
    host *h = ctx;
    mtx_lock(&h->lock);
    assert(!h->streams && !h->released);
    h->released++;
    cnd_signal(&h->done);
    mtx_unlock(&h->lock);
}
int main(void) {
    host h = {0};
    assert(mtx_init(&h.lock, mtx_plain)==thrd_success);
    assert(cnd_init(&h.done)==thrd_success);
    const huitzil_pks_api *a = huitzil_packet_source_get_api(2);
    assert(a && a->struct_size==sizeof(*a) && a->version==2 && !huitzil_packet_source_get_api(1));
    huitzil_pks_net net = {sizeof(net), &h, start, get, redirect, finish, interrupt, released, {0}};
    huitzil_pks_config config = {0};
    huitzil_pks_source *s = NULL;
    assert(a->create("index.m3u8", &net, &config, &s)==HUITZIL_PKS_E_ARG && !s && !h.released);
    config.struct_size = sizeof(config);
    config.flags = 4;
    assert(a->create("index.m3u8", &net, &config, &s)==HUITZIL_PKS_E_ARG && !s && !h.released);
    config.flags = 0;
    assert(a->create("index.m3u8", &net, &config, &s)==HUITZIL_PKS_OK);
    huitzil_pks_info info = {.struct_size=sizeof(info)};
    assert(a->wait_open(s, &info)==HUITZIL_PKS_OK && info.track_count==2 && info.container==HUITZIL_PKS_HLS && info.zero_us==INT64_MIN);
    huitzil_pks_window w = {.struct_size=sizeof(w)};
    assert(a->window(s, &w)==HUITZIL_PKS_OK && w.flags==HUITZIL_PKS_ENDED);
    huitzil_pks_track t = {.struct_size=sizeof(t)};
    assert(a->track(s, 0, &t)==HUITZIL_PKS_OK && t.codec==HUITZIL_PKS_H264 && t.extradata_size);
    huitzil_pks_packet p = {.struct_size=sizeof(p), .size=123};
    p.struct_size--;
    assert(a->read(s, &p)==HUITZIL_PKS_E_ARG && p.size==123);
    p.struct_size++;
    assert(a->read(s, &p)==HUITZIL_PKS_OK && p.size && p.data && p.token);
    a->release(s);
    mtx_lock(&h.lock);
    while (!h.released) cnd_wait(&h.done, &h.lock);
    mtx_unlock(&h.lock);
    assert(p.data[p.size+63]==0);
    p.data[0] ^= 1;
    a->free_packet(p.token);
    cnd_destroy(&h.done);
    mtx_destroy(&h.lock);
}
