/* SPDX-License-Identifier: MPL-2.0
 * Decodes the first sound track of a local file that the library has a decoder for. The samples go to standard output
 * as 32-bit floats, and what they are to standard error.
 *   cargo build --release -p huitzil-capi
 *   cc -Icrates/huitzil-capi/include crates/huitzil-capi/examples/sound.c \
 *      target/release/libhuitzil.a -lm -ldl -lpthread -o sound
 *   ./sound film.mkv > sound.raw
 *   ffplay -f f32le -ar 48000 -ch_layout stereo sound.raw */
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

/* A damaged packet: silence for as long as it lasts keeps the sound in step with the picture. */
static void silence(const huitzil_packet *p, const huitzil_track *t, const huitzil_audio_format *f) {
    if (p->duration <= 0 || !t->tb_den) return; /* unknown */
    double seconds = (double)p->duration * t->tb_num / t->tb_den;
    if (seconds > 10) seconds = 10; /* the duration can be damaged too */
    int64_t frames = (int64_t)(seconds * f->sample_rate + 0.5) - p->trim_start;
    const float zero = 0;
    for (int64_t n = frames * f->channels; n > 0; n--) fwrite(&zero, sizeof zero, 1, stdout);
}

int main(int argc, char **argv) {
    FILE *file = argc > 1 ? fopen(argv[1], "rb") : NULL;
    if (!file || fseeko(file, 0, SEEK_END)) return fputs("usage: sound <file>\n", stderr), 1;
    huitzil_io io = {.struct_size = sizeof io, .flags = HUITZIL_IO_SEEKABLE, .size = (uint64_t)ftello(file),
                     .opaque = file, .read_at = read_at};
    huitzil_handle *film = NULL;
    int32_t status = huitzil_open(&io, NULL, NULL, &film);
    if (status != HUITZIL_OK) return fprintf(stderr, "open failed: %d\n", status), 1;

    huitzil_track track = {.struct_size = sizeof track};
    huitzil_audio *sound = NULL;
    uint32_t index = 0;
    for (; !sound && huitzil_track_info(film, index, &track) == HUITZIL_OK; index++)
        if (track.kind == HUITZIL_AUDIO) huitzil_audio_open(&track, NULL, &sound); /* NULL: only the built-in decoders */
    if (!sound) return fputs("no sound that can be decoded\n", stderr), 1;
    index--;

    huitzil_packet p = {.struct_size = sizeof p};
    huitzil_samples s = {.struct_size = sizeof s};
    huitzil_audio_format format = {.struct_size = sizeof format};
    int started = 0;
    while (status >= 0 && (status = huitzil_read_packet(film, &p)) != HUITZIL_END) {
        if (status == HUITZIL_E_DATA) { /* damage in the file: the next read goes on behind it */
            status = HUITZIL_OK;
            continue;
        }
        if (status != HUITZIL_OK) break;
        if (p.track == index) {
            status = huitzil_audio_decode(sound, &p, &s);
            huitzil_audio_info(sound, &format);
            if (status == HUITZIL_E_DATA) {
                silence(&p, &track, &format);
                status = HUITZIL_OK;
            } else if (s.format_changed && started) {
                fputs("the format changes in the middle, which a raw file can't show\n", stderr);
                status = HUITZIL_E_UNSUPPORTED;
            } else if (s.frames) {
                fwrite(s.data, sizeof *s.data * s.channels, (size_t)s.frames, stdout);
                started = 1;
            }
        }
        huitzil_packet_free(film, &p);
    }
    if (status < 0) fprintf(stderr, "stopped: %d\n", status);
    else fprintf(stderr, "%s, %u Hz, %u channels\n", format.codec, format.sample_rate, format.channels);
    huitzil_audio_destroy(sound);
    huitzil_destroy(film);
    fclose(file);
    return status < 0;
}
