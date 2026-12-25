// SPDX-License-Identifier: MPL-2.0
// Local measurement only: the engine's C interface for the test app. Same contract as Android's MediaExtractor:
// one packet per call, copied into the caller's buffer, H.264 and HEVC with start codes.
#include <jni.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <cstdio>
#include <cstring>
#include <vector>
#include "huitzil.h"

struct Reader;
extern "C" {
Reader *mb_http_open(const char *, int32_t own, uint32_t buffer_mib, uint64_t *size);
int64_t mb_http_read(Reader *, uint64_t, uint8_t *, uint64_t);
void mb_http_hint(Reader *, uint32_t, uint64_t, uint64_t, uint32_t);
void mb_http_close(Reader *);
}
struct Film {
    int fd = -1;
    Reader *http = nullptr;
    huitzil_handle *h = nullptr;
    std::vector<huitzil_track> tracks;
    ~Film() {
        if (h) huitzil_destroy(h);
        if (http) mb_http_close(http);
        if (fd >= 0) close(fd);
    }
};
static int64_t file_read(void *p, uint64_t at, uint8_t *b, uint64_t n) { return pread(static_cast<Film *>(p)->fd, b, n, (off_t)at); }
static int64_t http_read(void *p, uint64_t at, uint8_t *b, uint64_t n) { return mb_http_read(static_cast<Film *>(p)->http, at, b, n); }
static void http_hint(void *p, const huitzil_hint *h) { mb_http_hint(static_cast<Film *>(p)->http, h->kind, h->offset, h->len, h->priority); }

// Replaces 4-byte lengths by start codes in place, as MediaCodec wants them.
static void start_codes(uint8_t *b, size_t n) {
    for (size_t at = 0; at + 4 <= n;) {
        size_t len = (size_t)b[at] << 24 | (size_t)b[at + 1] << 16 | (size_t)b[at + 2] << 8 | b[at + 3];
        b[at] = b[at + 1] = b[at + 2] = 0; b[at + 3] = 1;
        if (len > n - at - 4) return;
        at += 4 + len;
    }
}
#define FN(ret, name) extern "C" JNIEXPORT ret JNICALL Java_dev_mediabench_Native_##name
FN(jlong, open)(JNIEnv *e, jclass, jstring where, jint mode, jint buffer_mib) {
    const char *w = e->GetStringUTFChars(where, nullptr);
    auto *f = new Film;
    huitzil_io io{}; io.struct_size = sizeof io; io.flags = HUITZIL_IO_SEEKABLE; io.opaque = f;
    if (mode == 0) {
        f->fd = open(w, O_RDONLY | O_CLOEXEC);
        struct stat s{}; if (f->fd >= 0) fstat(f->fd, &s);
        io.size = (uint64_t)s.st_size; io.read_at = file_read;
    } else {
        f->http = mb_http_open(w, mode == 1, (uint32_t)buffer_mib, &io.size);
        io.read_at = http_read; if (mode == 2) io.hint = http_hint;
    }
    e->ReleaseStringUTFChars(where, w);
    if ((f->fd < 0 && !f->http) || huitzil_open(&io, nullptr, nullptr, &f->h) != HUITZIL_OK) { delete f; return 0; }
    huitzil_format i{}; i.struct_size = sizeof i; huitzil_format_info(f->h, &i);
    for (uint32_t t = 0; t < i.track_count; t++) { huitzil_track k{}; k.struct_size = sizeof k; huitzil_track_info(f->h, t, &k); f->tracks.push_back(k); }
    return (jlong)f;
}
FN(jint, trackCount)(JNIEnv *, jclass, jlong h) { return (jint)reinterpret_cast<Film *>(h)->tracks.size(); }
FN(jint, trackKind)(JNIEnv *, jclass, jlong h, jint t) { return (jint)reinterpret_cast<Film *>(h)->tracks[t].kind; }
FN(jint, trackCodec)(JNIEnv *, jclass, jlong h, jint t) { return (jint)reinterpret_cast<Film *>(h)->tracks[t].codec; }
FN(void, enable)(JNIEnv *, jclass, jlong h, jint t, jboolean on) { huitzil_set_track_enabled(reinterpret_cast<Film *>(h)->h, (uint32_t)t, on); }
FN(jint, seek)(JNIEnv *, jclass, jlong h, jlong us) { int64_t out = 0; return huitzil_seek(reinterpret_cast<Film *>(h)->h, us, 0, &out); }
// The size, -1 at the end, below that an error. meta: time in us, track, keyframe.
FN(jint, read)(JNIEnv *e, jclass, jlong h, jobject buffer, jlongArray meta) {
    auto *f = reinterpret_cast<Film *>(h);
    huitzil_packet p{}; p.struct_size = sizeof p;
    int32_t r = huitzil_read_packet(f->h, &p);
    if (r == HUITZIL_END) return -1;
    if (r != HUITZIL_OK) return r - 100;
    auto *to = static_cast<uint8_t *>(e->GetDirectBufferAddress(buffer));
    jint n = -99;
    if ((jlong)p.size <= e->GetDirectBufferCapacity(buffer)) {
        const huitzil_track &t = f->tracks[p.track];
        memcpy(to, p.data, p.size);
        if (t.bitstream == HUITZIL_LENGTH_PREFIXED_4) start_codes(to, p.size);
        jlong m[3] = {(jlong)((__int128)p.pts * 1000000 * t.tb_num / t.tb_den), p.track, p.flags & HUITZIL_KEY};
        e->SetLongArrayRegion(meta, 0, 3, m);
        n = (jint)p.size;
    }
    huitzil_packet_free(f->h, &p);
    return n;
}
FN(void, close)(JNIEnv *, jclass, jlong h) { delete reinterpret_cast<Film *>(h); }
FN(jlong, cpuNs)(JNIEnv *, jclass) { timespec t{}; clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t); return (jlong)t.tv_sec * 1000000000 + t.tv_nsec; }
// Drops the file from the page cache (clean pages only), so that the next read comes from storage.
FN(void, dropCache)(JNIEnv *e, jclass, jstring where) {
    const char *w = e->GetStringUTFChars(where, nullptr); int fd = open(w, O_RDONLY | O_CLOEXEC);
    if (fd >= 0) { posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED); close(fd); }
    e->ReleaseStringUTFChars(where, w);
}
FN(jlong, hash)(JNIEnv *e, jclass, jobject buffer, jint n, jlong h) {
    auto *b = static_cast<const uint8_t *>(e->GetDirectBufferAddress(buffer)); auto x = (uint64_t)h;
    for (jint i = 0; i < n; i++) x = (x ^ b[i]) * 1099511628211u;
    return (jlong)x;
}
// Starts a new measurement of the highest memory use (VmHWM).
FN(void, resetPeak)(JNIEnv *, jclass) { if (FILE *f = fopen("/proc/self/clear_refs", "w")) { fputs("5", f); fclose(f); } }
