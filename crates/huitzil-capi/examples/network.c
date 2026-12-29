/* SPDX-License-Identifier: MPL-2.0
 *   cargo build --release -p huitzil-capi
 *   cc -Icrates/huitzil-capi/include crates/huitzil-capi/examples/network.c \
 *      target/release/libhuitzil.a -lm -ldl -lpthread -o network
 *   ./network [-H "Name: value"] URL [SECONDS] */
#define _POSIX_C_SOURCE 200809L
#include "huitzil.h"
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static int64_t now_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (int64_t)t.tv_sec * 1000000 + t.tv_nsec / 1000;
}

static const char *reason(int status, uint32_t error) {
    switch (error) {
    case HUITZIL_HTTP_STATUS: return "server refused the request";
    case HUITZIL_HTTP_TLS: return "TLS handshake or certificate check failed";
    case HUITZIL_HTTP_UNREACHABLE: return "could not reach the server";
    case HUITZIL_HTTP_CHANGED: return "the file changed";
    case HUITZIL_HTTP_NO_LENGTH: return "the server gave no file size";
    case HUITZIL_HTTP_BAD_ANSWER: return "incomplete or unexpected reply";
    case HUITZIL_HTTP_BAD_REQUEST: return "invalid request";
    }
    switch (status) {
    case HUITZIL_E_ARG: return "invalid argument";
    case HUITZIL_E_DATA: return "damaged file";
    case HUITZIL_E_UNSUPPORTED: return "unsupported format or build";
    case HUITZIL_E_IO: return "read failed";
    case HUITZIL_E_LIMIT: return "file exceeds a limit";
    case HUITZIL_E_NOMEM: return "out of memory";
    case HUITZIL_E_ABORTED: return "interrupted";
    case HUITZIL_NEEDS_REOPEN: return "cannot seek on this server";
    default: return "internal error";
    }
}

static int play(huitzil_handle *film, int64_t start, int64_t began) {
    huitzil_format fmt = {.struct_size=sizeof fmt};
    int status = huitzil_format_info(film, &fmt);
    if (status) return status;
    for (uint32_t i=0; i<fmt.track_count; i++) {
        huitzil_track t = {.struct_size=sizeof t};
        status = huitzil_track_info(film, i, &t);
        if (status) return status;
        printf("track %u kind %u codec %u\n", i, t.kind, t.codec);
    }
    int64_t landed=0;
    if (start) {
        status = huitzil_seek(film, start, 0, &landed);
        if (status) return status;
    }
    for (unsigned count=0; count<10000; count++) {
        huitzil_packet p = {.struct_size=sizeof p};
        status = huitzil_read_packet(film, &p);
        if (status) return status;
        if (!count) printf("first packet after %" PRId64 " us\n", now_us()-began);
        huitzil_track t = {.struct_size=sizeof t};
        status = huitzil_track_info(film, p.track, &t);
        double seconds = p.pts==INT64_MIN || !t.tb_den ? 0 : (double)p.pts*t.tb_num/t.tb_den;
        huitzil_packet_free(film, &p);
        if (status || seconds >= landed/1e6 + 3) return status;
    }
    return HUITZIL_OK;
}

static int run(huitzil_http_request *request, int64_t start) {
    huitzil_client *client=NULL;
    huitzil_http *file=NULL;
    huitzil_handle *film=NULL;
    huitzil_config cfg = {.struct_size=sizeof cfg,.flags=HUITZIL_START_HINT,.start_time_us=start};
    int64_t began=now_us();
    int status=huitzil_client_open(NULL, &client);
    if (!status) status=huitzil_http_start(client, request, &file);
    if (!status) status=huitzil_open_http(file, NULL, &cfg, &film);
    if (!status) status=play(film, start, began);
    huitzil_http_info i = {.struct_size=sizeof i};
    if (file && !huitzil_http_get_info(file, &i)) {
        printf("state %u error %u HTTP %u size %" PRIu64 " received %" PRIu64 " buffered %" PRIu64 "\n"
               "requests %" PRIu64 " reconnects %" PRIu64 " retries %" PRIu64 " waits %" PRIu64 "\n"
               "wait %" PRIu64 " us longest %" PRIu64 " us download %" PRIu64 " us\n",
               i.state,i.error,i.http_status,i.size,i.bytes_received,i.buffered_bytes,
               i.requests,i.reconnects,i.retries,i.waits,i.wait_us,i.longest_wait_us,i.download_us);
    }
    int failed=status!=HUITZIL_OK && status!=HUITZIL_END;
    if (failed) fprintf(stderr, "%s\n", reason(status,i.error));
    huitzil_destroy(film);
    huitzil_http_destroy(file);
    huitzil_client_destroy(client);
    return failed;
}

int main(int argc, char **argv) {
    huitzil_header *headers=calloc((size_t)argc,sizeof *headers);
    if (!headers) return fputs("out of memory\n",stderr),1;
    huitzil_http_request request={.struct_size=sizeof request,.headers=headers};
    int i=1;
    while (i<argc && !strcmp(argv[i],"-H")) {
        if (++i==argc) goto usage;
        char *name=argv[i++], *value=strchr(name,':');
        if (!value) goto usage;
        *value++=0;
        value+=strspn(value," \t");
        headers[request.header_count++]=(huitzil_header){name,value};
    }
    if (i==argc || argc-i>2) goto usage;
    request.url=argv[i++];
    double seconds=0;
    if (i<argc) {
        char *end;
        seconds=strtod(argv[i],&end);
        if (end==argv[i] || *end || !(seconds>=0 && seconds<(double)(INT64_MAX/1000000))) goto usage;
        if (seconds>0) request.flags=HUITZIL_HTTP_RESUMES;
    }
    int result=run(&request,(int64_t)(seconds*1e6));
    free(headers);
    return result;
usage:
    free(headers);
    return fputs("usage: network [-H \"Name: value\"] URL [SECONDS]\n",stderr),1;
}
