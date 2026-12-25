/* SPDX-License-Identifier: MPL-2.0
 * Opens a local file, skips to a time and prints the next packets.
 *   cargo build --release -p huitzil-capi
 *   cc -Icrates/huitzil-capi/include crates/huitzil-capi/examples/packets.c \
 *      target/release/libhuitzil.a -lm -ldl -lpthread -o packets
 *   ./packets film.mkv 600 */
#define _FILE_OFFSET_BITS 64
#define _POSIX_C_SOURCE 200809L
#include "huitzil.h"
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>

/* The engine asks for bytes at a position. Behind this could be a file or an HTTP client. */
static int64_t read_at(void *file, uint64_t offset, uint8_t *buf, uint64_t len) {
    if (fseeko(file, (off_t)offset, SEEK_SET)) return -1;
    size_t n = fread(buf, 1, (size_t)len, file);
    return n || !ferror((FILE *)file) ? (int64_t)n : -1;
}

int main(int argc, char **argv) {
    FILE *file = argc > 1 ? fopen(argv[1], "rb") : NULL;
    if (!file || fseeko(file, 0, SEEK_END)) return fputs("usage: packets <file> [seconds]\n", stderr), 1;
    huitzil_io io = {.struct_size = sizeof io, .flags = HUITZIL_IO_SEEKABLE, .size = (uint64_t)ftello(file),
                     .opaque = file, .read_at = read_at};
    huitzil_handle *film = NULL;
    int32_t status = huitzil_open(&io, NULL, NULL, &film); /* NULL: the engine's own memory, usual settings */
    if (status != HUITZIL_OK) return fprintf(stderr, "open failed: %d\n", status), 1;

    int64_t landed_us = 0;
    if (argc > 2) status = huitzil_seek(film, atoll(argv[2]) * 1000000, 0, &landed_us);
    printf("starts at %" PRId64 " us\n", landed_us);

    for (int i = 0; i < 10 && status == HUITZIL_OK; i++) {
        huitzil_packet p = {.struct_size = sizeof p};
        status = huitzil_read_packet(film, &p);
        if (status != HUITZIL_OK) break; /* HUITZIL_END or an error */
        /* Hand p.data and p.size to the platform's decoder here. */
        printf("track %u pts %" PRId64 " %" PRIu64 " bytes%s\n", p.track, p.pts, p.size, p.flags & HUITZIL_KEY ? " key" : "");
        huitzil_packet_free(film, &p);
    }
    huitzil_destroy(film);
    fclose(file);
    return status < 0;
}
