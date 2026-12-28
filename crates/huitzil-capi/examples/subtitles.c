/* SPDX-License-Identifier: MPL-2.0
 * Save the subtitles alone on a transparent background. Track indices start at zero.
 *   cargo build --release -p huitzil-capi
 *   cc -Icrates/huitzil-capi/include crates/huitzil-capi/examples/subtitles.c \
 *      target/release/libhuitzil.a -lm -ldl -lpthread -o subtitles
 *   ./subtitles signs.sup 0 14.5 1920 1080 signs.pam */
#define _FILE_OFFSET_BITS 64
#define _POSIX_C_SOURCE 200809L
#include "huitzil.h"
#include <stdio.h>
#include <stdlib.h>

static int64_t read_at(void *file, uint64_t offset, uint8_t *buf, uint64_t len) {
    if (fseeko(file, (off_t)offset, SEEK_SET)) return -1;
    size_t n = fread(buf, 1, (size_t)len, file);
    return n || !ferror((FILE *)file) ? (int64_t)n : -1;
}

/* Sample the canvas at screen pixel centres. PGS, DVB and DVD give premultiplied RGBA. */
static void blend(uint8_t *out, const huitzil_picture *pic, uint32_t w, uint32_t h) {
    for (uint64_t n = 0; n < pic->image_count; n++) {
        const huitzil_image *i = &pic->images[n];
        for (uint32_t y = 0; y < h; y++) {
            double row = (y + 0.5 - pic->place[1]) * pic->canvas_height / pic->place[3] - i->y;
            if (row < 0 || row >= i->height) continue;
            for (uint32_t x = 0; x < w; x++) {
                double col = (x + 0.5 - pic->place[0]) * pic->canvas_width / pic->place[2] - i->x;
                if (col < 0 || col >= i->width) continue;
                const uint8_t *src = i->pixels + 4 * ((size_t)row * i->width + (size_t)col);
                uint8_t *dst = out + 4 * ((size_t)y * w + x);
                for (int c = 0; c < 4; c++)
                    dst[c] = src[c] + (dst[c] * (255 - src[3]) + 127) / 255;
            }
        }
    }
}

static int save(const char *path, const huitzil_picture *pic, uint32_t w, uint32_t h) {
    size_t count = (size_t)w * h;
    uint8_t *rgba = calloc(count, 4);
    if (!rgba) return HUITZIL_E_NOMEM;
    blend(rgba, pic, w, h);
    /* PAM stores straight colour. */
    for (size_t i = 0; i < count; i++) {
        uint8_t *p = rgba + 4 * i;
        if (p[3]) for (int c = 0; c < 3; c++) p[c] = (255 * p[c] + p[3] / 2) / p[3];
    }
    FILE *file = fopen(path, "wb");
    int ok = file && fprintf(file, "P7\nWIDTH %u\nHEIGHT %u\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n", w, h) > 0
                  && fwrite(rgba, 4, count, file) == count;
    if (file && fclose(file)) ok = 0;
    free(rgba);
    return ok ? HUITZIL_OK : HUITZIL_E_IO;
}

static int collect(huitzil_handle *film, huitzil_subtitles *sub, uint32_t index, const huitzil_track *t, int64_t time) {
    int64_t landed;
    int status = huitzil_deliver_earlier_subtitles(film, &index, 1);
    if (!status) status = huitzil_seek(film, time, 0, &landed);
    huitzil_packet p = {.struct_size = sizeof p};
    while (!status) {
        status = huitzil_read_packet(film, &p);
        if (status == HUITZIL_END) return HUITZIL_OK;
        if (status) break;
        /* Video can come before an earlier subtitle after a seek. Only this track tells us when to stop. */
        int later = p.track == index && (long double)p.pts * t->tb_num * 1000000 / t->tb_den > time;
        if (p.track == index && !later) status = huitzil_subtitles_push(sub, &p);
        huitzil_packet_free(film, &p);
        if (later) break;
    }
    return status;
}

static uint32_t number(const char *text) {
    char *end;
    unsigned long n = strtoul(text, &end, 10);
    return *text && !*end && n < UINT32_MAX ? (uint32_t)n : UINT32_MAX;
}

int main(int argc, char **argv) {
    if (argc != 7) return fputs("usage: subtitles FILE TRACK SECONDS WIDTH HEIGHT OUT.pam\n", stderr), 1;
    uint32_t index = number(argv[2]), w = number(argv[4]), h = number(argv[5]);
    char *end;
    double us = strtod(argv[3], &end) * 1000000;
    if (w == UINT32_MAX || h == UINT32_MAX || index == UINT32_MAX || !*argv[3] || *end || !(us >= 0 && us < 0x1p63) ||
        !w || !h || (uint64_t)w * h > SIZE_MAX / 4) return 1;
    FILE *file = fopen(argv[1], "rb");
    if (!file || fseeko(file, 0, SEEK_END)) return 1;
    huitzil_io io = {.struct_size = sizeof io, .flags = HUITZIL_IO_SEEKABLE, .size = (uint64_t)ftello(file),
                     .opaque = file, .read_at = read_at};
    huitzil_handle *film = NULL;
    huitzil_subtitles *sub = NULL;
    huitzil_track t = {.struct_size = sizeof t};
    huitzil_picture pic = {.struct_size = sizeof pic};
    int status = huitzil_open(&io, NULL, NULL, &film);
    if (!status) status = huitzil_track_info(film, index, &t);
    if (!status && (t.codec == HUITZIL_CODEC_SUBRIP || t.codec == HUITZIL_CODEC_WEBVTT || t.codec == HUITZIL_CODEC_ASS))
        fputs("text subtitles need a renderer\n", stderr);
    if (!status) status = huitzil_subtitles_open(&t, NULL, NULL, &sub);
    if (!status) status = collect(film, sub, index, &t, (int64_t)us);
    if (!status) status = huitzil_subtitles_draw(sub, (int64_t)us, w, h, &pic);
    if (!status) status = save(argv[6], &pic, w, h);
    if (status) fprintf(stderr, "stopped: %d\n", status);
    huitzil_subtitles_destroy(sub);
    huitzil_destroy(film);
    fclose(file);
    return status != HUITZIL_OK;
}
