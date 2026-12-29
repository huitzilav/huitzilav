// SPDX-License-Identifier: MPL-2.0
#include "huitzil.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum callback { OPEN=1, READ, CLOSE, HINT, ABORT };
struct stream {
    FILE *file;
    uint64_t start, len, end;
};
struct host {
    struct stream streams[4];
    huitzil_handle *handle;
    int zero, target;
    int opens, closes, hints, ranges, init, destroyed;
    int interrupt, fail, growing, reloads, damage;
    uint64_t reads, bytes;
    char redirect[64];
};
static void enter(struct host *h, int callback) {
    assert(!h->destroyed);
    if (h->interrupt==callback) {
        h->interrupt=0;
        assert(huitzil_interrupt(h->handle)==HUITZIL_OK);
    }
}
static FILE *playlist(const char *text) {
    FILE *f=tmpfile();
    assert(f && fwrite(text,1,strlen(text),f)==strlen(text));
    return f;
}
static FILE *resource(struct host *h, const huitzil_hls_request *r, huitzil_hls_stream *out) {
    const char *uri=r->uri;
    if (!strcmp(uri,"change"))
        return playlist("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"fmp4_vod/init.mp4\"\n"
                        "#EXTINF:2,\nfmp4_vod/seg0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"changed.mp4\"\n"
                        "#EXTINF:2,\nfmp4_vod/seg1.m4s\n#EXT-X-ENDLIST\n");
    if (!strcmp(uri,"changed.mp4")) {
        FILE *in=fopen("../huitzil-hls/tests/fixtures/fmp4_vod/init.mp4","rb"), *copy=tmpfile();
        unsigned char bytes[4096];
        assert(in && copy);
        size_t n=fread(bytes,1,sizeof bytes,in), i=0;
        assert(feof(in) && !fclose(in));
        while (i+8<=n && memcmp(bytes+i,"avcC",4)) ++i;
        assert(i+8<=n);
        bytes[i+7]^=1;
        assert(fwrite(bytes,1,n,copy)==n);
        return copy;
    }
    if (!strcmp(uri,"empty")) return playlist("#EXTM3U\n#EXTINF:2,\nempty.ts\n#EXT-X-ENDLIST\n");
    if (!strcmp(uri,"empty.ts")) return tmpfile();
    if (!strcmp(uri,"master")) {
        strcpy(h->redirect,"ts_vod/master");
        out->uri=h->redirect;
        return playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nindex.m3u8\n");
    }
    if (!strcmp(uri,"multiple"))
        return playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na\n#EXT-X-STREAM-INF:BANDWIDTH=2\nb\n");
    if (!strcmp(uri,"live")) {
        ++h->reloads;
        return playlist(h->reloads==1 ?
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"fmp4_vod/init.mp4\"\n"
            "#EXTINF:2,\nfmp4_vod/seg0.m4s\n#EXTINF:2,\nfmp4_vod/seg1.m4s\n" :
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"
            "#EXT-X-MAP:URI=\"fmp4_vod/init.mp4\"\n#EXTINF:2,\nfmp4_vod/seg2.m4s\n");
    }
    if (!strcmp(uri,"event")) {
        strcpy(h->redirect,"ts_vod/index.m3u8");
        out->uri=h->redirect;
        return playlist("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:EVENT\n"
                        "#EXTINF:2,\nseg0.ts\n#EXTINF:2,\nseg1.ts\n");
    }
    if (!strcmp(uri,"combined"))
        return playlist("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nboth.ts\n#EXT-X-ENDLIST\n");
    if (!strcmp(uri,"both.ts")) {
        FILE *out_file=tmpfile();
        assert(out_file);
        for (int i=0;i<2;++i) {
            FILE *part=fopen(i ? "../huitzil-hls/tests/fixtures/ts_vod/seg1.ts" : "../huitzil-hls/tests/fixtures/ts_vod/seg0.ts","rb");
            assert(part);
            int c;
            while ((c=fgetc(part))!=EOF) assert(fputc(c,out_file)!=EOF);
            assert(!ferror(part) && !fclose(part));
        }
        return out_file;
    }
    char path[128];
    assert(snprintf(path,sizeof path,"../huitzil-hls/tests/fixtures/%s",uri)<(int)sizeof path);
    return fopen(path,"rb");
}
static int32_t start(void *opaque,const huitzil_hls_request *r,huitzil_hls_stream *out) {
    struct host *h=opaque;
    enter(h,OPEN);
    assert(r->struct_size==sizeof *r && out->struct_size==sizeof *out);
    assert(r->kind>=HUITZIL_HLS_PLAYLIST && r->kind<=HUITZIL_HLS_MEDIA);
    if (h->fail==OPEN) return -1;
    if (h->growing && r->kind==HUITZIL_HLS_PLAYLIST && h->opens) {
        assert(!strcmp(r->uri,"ts_vod/index.m3u8"));
        ++h->reloads;
        if (h->growing==1) return HUITZIL_HLS_UNCHANGED;
    }
    struct stream *s=&h->streams[r->kind];
    assert(!s->file);
    s->file=resource(h,r,out);
    assert(s->file && !fseek(s->file,0,SEEK_END));
    s->start=r->offset;
    s->end=0;
    s->len=ftell(s->file);
    if (r->len!=UINT64_MAX) {
        assert(r->offset+r->len<=s->len && r->sequence==(unsigned)h->ranges);
        ++h->ranges;
        s->len=r->len;
    } else assert(!r->offset);
    if (r->kind==HUITZIL_HLS_INIT) ++h->init;
    if (r->kind==HUITZIL_HLS_MEDIA && r->sequence==0) ++h->zero;
    if (r->kind==HUITZIL_HLS_MEDIA && r->sequence==1) ++h->target;
    ++h->opens;
    out->opaque=s;
    out->size=r->kind==HUITZIL_HLS_PLAYLIST ? 1 : UINT64_MAX;
    return 0;
}
static int64_t read_stream(void *opaque,void *token,uint64_t off,uint8_t *buf,uint64_t len) {
    struct host *h=opaque;
    struct stream *s=token;
    enter(h,READ);
    assert(s->file && off==s->end && off<=s->len);
    ++h->reads;
    if (h->fail==READ) { h->fail=0; return -1; }
    if (len>s->len-off) len=s->len-off;
    assert(!fseek(s->file,s->start+off,SEEK_SET));
    size_t n=fread(buf,1,len>997 ? 997 : len,s->file);
    if (h->damage && off<=188*150 && off+n>188*150) buf[188*150-off]=0;
    s->end+=n;
    h->bytes+=n;
    return n;
}
static void finish(void *opaque,void *token) {
    struct host *h=opaque;
    struct stream *s=token;
    enter(h,CLOSE);
    assert(s->file && !fclose(s->file));
    s->file=NULL;
    memset(h->redirect,0,sizeof h->redirect);
    ++h->closes;
}
static void upcoming(void *opaque,const huitzil_hls_request *r) {
    struct host *h=opaque;
    enter(h,HINT);
    assert(r->kind==HUITZIL_HLS_MEDIA && r->uri && *r->uri);
    ++h->hints;
}
static int32_t stop(void *opaque) {
    struct host *h=opaque;
    enter(h,ABORT);
    return h->fail==ABORT;
}
static huitzil_hls_io callbacks(struct host *h) {
    return (huitzil_hls_io){.struct_size=sizeof(huitzil_hls_io),.opaque=h,.open=start,
        .read_at=read_stream,.close=finish,.upcoming=upcoming,.abort=stop};
}
static void destroy(struct host *h) {
    assert(huitzil_destroy(h->handle)==HUITZIL_OK);
    h->destroyed=1;
    assert(h->closes==h->opens);
    for (int i=1;i<=3;i++) assert(!h->streams[i].file);
}
static void emit(uint64_t value) {
    assert(fwrite(&value,sizeof value,1,stdout)==1);
}
static int drain(struct host *h,huitzil_allocator *a,int compare) {
    huitzil_packet p={.struct_size=sizeof p};
    int rc;
    while ((rc=huitzil_read_packet(h->handle,&p))==HUITZIL_OK) {
        assert(p.pos==UINT64_MAX);
        if (compare) {
            emit(p.track); emit(p.pts); emit(p.dts); emit(p.duration); emit(p.flags & HUITZIL_KEY);
            emit(p.size);
            assert(fwrite(p.data,1,p.size,stdout)==p.size);
        }
        if (a) a->release(a->opaque,p.token);
        else assert(huitzil_packet_free(h->handle,&p)==HUITZIL_OK);
    }
    return rc;
}
static void playback(const char *name,huitzil_allocator *a,int compare) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    huitzil_config config={.struct_size=sizeof config,.format=HUITZIL_FORMAT_HLS};
    assert(huitzil_open_hls(name,&io,a,&config,&h.handle)==HUITZIL_OK);
    huitzil_format f={.struct_size=sizeof f};
    huitzil_hls_info info={.struct_size=4,.flags=42};
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_E_ARG && info.flags==42);
    info.struct_size=sizeof info;
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_OK && info.flags==HUITZIL_HLS_ENDED);
    assert(huitzil_format_info(h.handle,&f)==HUITZIL_OK && f.format==13 && f.seekable);
    assert(f.duration_us==info.listed_us && f.track_count && !f.chapter_count && !f.attachment_count);
    assert(huitzil_resume(h.handle,NULL,0,0)==HUITZIL_E_UNSUPPORTED);
    assert(drain(&h,a,compare)==HUITZIL_END);
    huitzil_stats stats={.struct_size=sizeof stats};
    assert(huitzil_counters(h.handle,&stats)==HUITZIL_OK && stats.reads==h.reads && stats.bytes_read==h.bytes);
    assert(stats.bytes_direct && !stats.bytes_copied);
    if (strstr(name,"byterange")) assert(h.ranges==3);
    if (strstr(name,"fmp4")) assert(h.init==1 && h.hints);
    if (strstr(name,"gap")) {
        huitzil_diagnostic d={.struct_size=sizeof d};
        uint64_t n;
        int found=0;
        do {
            assert(huitzil_take_diagnostics(h.handle,&d,1,&n)==HUITZIL_OK);
            if (n && !strcmp(d.rule,"HLS-D16") && d.offset==1) found=1;
        } while(n);
        assert(found);
    }
    if (compare) {
        fprintf(stderr,"%s direct=%llu copied=%llu\n",name,
            (unsigned long long)stats.bytes_direct,(unsigned long long)stats.bytes_copied);
        for (int i=0;i<2;i++) {
            int64_t landed;
            assert(huitzil_seek(h.handle,info.start_us+(i ? 1500000 : 4100000),0,&landed)==HUITZIL_OK);
            emit(landed);
            assert(drain(&h,a,1)==HUITZIL_END);
        }
    }
    destroy(&h);
}
static void resume_at_hint(const char *name, int64_t hint) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    huitzil_config c={.struct_size=sizeof c,.flags=HUITZIL_START_HINT,.start_time_us=hint};
    assert(huitzil_open_hls(name,&io,NULL,&c,&h.handle)==HUITZIL_OK);
    huitzil_hls_info info={.struct_size=sizeof info};
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_OK);
    int opens=h.opens;
    int64_t landed=-1, target=info.start_us+c.start_time_us;
    assert(huitzil_interrupt(h.handle)==HUITZIL_OK);
    assert(huitzil_hls_set_seek_tolerance(h.handle,6000000)==HUITZIL_OK);
    assert(huitzil_seek(h.handle,target,0,&landed)==HUITZIL_E_ABORTED && landed==-1);
    assert(huitzil_clear_interrupt(h.handle)==HUITZIL_OK);
    assert(huitzil_seek(h.handle,target,0,&landed)==HUITZIL_OK && landed==info.start_us+(hint/2000000)*2000000);
    assert(h.opens==opens);
    if (hint<2000000) assert(h.zero==1);
    else assert(!h.zero && h.target==1);
    assert(h.init==(strstr(name,"fmp4")!=NULL));
    assert(drain(&h,NULL,0)==HUITZIL_END);
    destroy(&h);
}
static void tolerance(unsigned size, unsigned flags, int64_t expected) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    huitzil_config c={.struct_size=size,.flags=flags,.start_time_us=3000000,.seek_tolerance_us=UINT64_MAX};
    assert(huitzil_open_hls("combined",&io,NULL,&c,&h.handle)==HUITZIL_OK);
    huitzil_hls_info info={.struct_size=sizeof info};
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_OK);
    int64_t landed=-1;
    assert(huitzil_seek(h.handle,info.start_us+3000000,0,&landed)==HUITZIL_OK);
    assert(landed==info.start_us+expected);
    assert(huitzil_hls_set_seek_tolerance(h.handle,0)==HUITZIL_OK);
    assert(huitzil_seek(h.handle,info.start_us+3500000,0,&landed)==HUITZIL_OK);
    assert(landed==info.start_us+2000000);
    destroy(&h);
}
static void live(void) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    assert(huitzil_has_capability("hls_live"));
    assert(huitzil_open_hls("live",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
    huitzil_hls_window w={.struct_size=4};
    assert(huitzil_hls_get_window(h.handle,&w)==HUITZIL_E_ARG);
    w.struct_size=sizeof w;
    assert(huitzil_interrupt(h.handle)==HUITZIL_OK);
    assert(huitzil_hls_get_window(h.handle,&w)==HUITZIL_OK && w.flags==HUITZIL_HLS_ROLLING);
    assert(huitzil_hls_refresh(h.handle)==HUITZIL_E_ABORTED && h.reloads==1);
    assert(huitzil_clear_interrupt(h.handle)==HUITZIL_OK);
    huitzil_packet p={.struct_size=sizeof p};
    assert(huitzil_read_packet(h.handle,&p)==HUITZIL_OK);
    assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    assert(huitzil_hls_refresh(h.handle)==HUITZIL_OK && h.reloads==2);
    assert(drain(&h,NULL,0)==HUITZIL_E_BEHIND_WINDOW);
    assert(drain(&h,NULL,0)==HUITZIL_E_BEHIND_WINDOW && h.reloads==2);
    assert(huitzil_hls_get_window(h.handle,&w)==HUITZIL_OK && w.live_us==w.oldest_us);
    int64_t t;
    assert(huitzil_seek(h.handle,w.live_us,0,&t)==HUITZIL_OK && h.reloads==3);
    assert(huitzil_read_packet(h.handle,&p)==HUITZIL_OK);
    assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    destroy(&h);
}
static void growing(void) {
    struct host h={.growing=1};
    huitzil_hls_io io=callbacks(&h);
    io.upcoming=NULL;
    assert(huitzil_open_hls("event",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
    huitzil_format f={.struct_size=sizeof f};
    huitzil_hls_info info={.struct_size=sizeof info};
    assert(huitzil_format_info(h.handle,&f)==HUITZIL_OK && f.duration_us==INT64_MIN);
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_OK && !info.flags && info.segment_count==2);
    assert(info.target_duration_us==2000000);
    int64_t landed=42;
    assert(huitzil_seek(h.handle,info.start_us+5000000,0,&landed)==HUITZIL_E_NOT_READY && landed==42);
    assert(h.reloads==1);
    huitzil_packet p={.struct_size=sizeof p};
    assert(huitzil_read_packet(h.handle,&p)==HUITZIL_OK);
    huitzil_track t={.struct_size=sizeof t};
    assert(huitzil_track_info(h.handle,p.track,&t)==HUITZIL_OK);
    assert(p.pts*1000000*t.tb_num/t.tb_den<info.start_us+1000000);
    assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    assert(drain(&h,NULL,0)==HUITZIL_E_NOT_READY);
    assert(drain(&h,NULL,0)==HUITZIL_E_NOT_READY);
    h.growing=2;
    assert(drain(&h,NULL,0)==HUITZIL_END);
    int opens=h.opens;
    assert(huitzil_hls_get_info(h.handle,&info)==HUITZIL_OK && info.flags==HUITZIL_HLS_ENDED);
    assert(info.segment_count==3 && info.listed_us==6000000);
    assert(huitzil_format_info(h.handle,&f)==HUITZIL_OK && f.duration_us==6000000 && opens==h.opens);
    destroy(&h);
}
static void failures(void) {
    for (int i=OPEN;i<=ABORT;i++) {
        struct host h={0};
        huitzil_hls_io io=callbacks(&h);
        assert(huitzil_open_hls("fmp4_vod/index.m3u8",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
        h.interrupt=i;
        assert(drain(&h,NULL,0)==HUITZIL_E_ABORTED && !h.interrupt);
        destroy(&h);
    }
    for (int i=OPEN;i<=ABORT;i++) {
        if (i==CLOSE || i==HINT) continue;
        struct host h={0};
        huitzil_hls_io io=callbacks(&h);
        assert(huitzil_open_hls("fmp4_vod/index.m3u8",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
        h.fail=i;
        assert(drain(&h,NULL,0)==(i==ABORT ? HUITZIL_E_ABORTED : HUITZIL_E_IO));
        h.fail=0;
        assert(drain(&h,NULL,0)==HUITZIL_END);
        destroy(&h);
    }
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    assert(huitzil_open_hls("fmp4_vod/index.m3u8",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
    h.interrupt=CLOSE;
    destroy(&h);
    assert(!h.interrupt);
}
static int64_t read_list(void *opaque,uint64_t off,uint8_t *buf,uint64_t len) {
    const char *text=opaque;
    size_t n=strlen(text)-off;
    if (n>len) n=len;
    memcpy(buf,text+off,n);
    return n;
}
static void validation(void) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    huitzil_handle *out=NULL;
    huitzil_config c={.struct_size=sizeof c,.format=HUITZIL_FORMAT_TS};
    assert(huitzil_open_hls("list",&io,NULL,&c,&out)==HUITZIL_E_ARG);
    assert(huitzil_open_hls("\xff",&io,NULL,NULL,&out)==HUITZIL_E_ARG);
    assert(huitzil_open_hls(NULL,&io,NULL,NULL,&out)==HUITZIL_E_ARG);
    for (int i=0;i<5;i++) {
        huitzil_hls_io bad=io;
        if (i==0) bad.flags=2;
        if (i==1) bad.struct_size=4;
        if (i==2) bad.open=NULL;
        if (i==3) bad.read_at=NULL;
        if (i==4) bad.close=NULL;
        assert(huitzil_open_hls("list",&bad,NULL,NULL,&out)==HUITZIL_E_ARG);
    }
    char list[]="#EXTM3U\n#EXT-X-TARGETDURATION:2\n";
    huitzil_io file={.struct_size=sizeof file,.opaque=list,.size=strlen(list),.read_at=read_list};
    uint32_t format=0;
    assert(huitzil_probe((uint8_t *)list,strlen(list),file.size,&format)==HUITZIL_OK && format==13);
    assert(huitzil_open(&file,NULL,NULL,&out)==HUITZIL_E_UNSUPPORTED);
    c.format=13;
    assert(huitzil_open(&file,NULL,&c,&out)==HUITZIL_E_UNSUPPORTED);
    assert(!out && !h.opens);
}
static void damaged(void) {
    struct host h={.damage=1};
    huitzil_hls_io io=callbacks(&h);
    assert(huitzil_open_hls("ts_vod/index.m3u8",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
    huitzil_packet p={.struct_size=sizeof p};
    int corrupt=0;
    while (huitzil_read_packet(h.handle,&p)==HUITZIL_OK) {
        corrupt|=p.flags & HUITZIL_CORRUPT;
        assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    }
    huitzil_stats stats={.struct_size=sizeof stats};
    assert(huitzil_counters(h.handle,&stats)==HUITZIL_OK && stats.resyncs && corrupt);
    destroy(&h);
}
static void config_after_disabled(int back) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    assert(huitzil_open_hls("change",&io,NULL,NULL,&h.handle)==HUITZIL_OK);
    huitzil_track t={.struct_size=sizeof t};
    assert(huitzil_track_info(h.handle,0,&t)==HUITZIL_OK && t.kind==HUITZIL_VIDEO && t.extradata_size>3);
    assert(huitzil_set_track_enabled(h.handle,0,0)==HUITZIL_OK);
    assert(drain(&h,NULL,0)==HUITZIL_END);
    assert(huitzil_set_track_enabled(h.handle,0,1)==HUITZIL_OK);
    int64_t landed;
    assert(huitzil_seek(h.handle,back ? 0 : 2500000,0,&landed)==HUITZIL_OK);
    huitzil_packet p={.struct_size=sizeof p};
    for (;;) {
        assert(huitzil_read_packet(h.handle,&p)==HUITZIL_OK);
        if (!p.track) break;
        assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    }
    assert(p.side_data_count==(back ? 0u : 1u));
    if (!back) {
        const huitzil_side_data *s=p.side_data;
        assert(s->kind==HUITZIL_NEW_EXTRADATA && !s->id && !s->mapping_type);
        assert(s->size==t.extradata_size && s->data[3]==(t.extradata[3]^1));
    }
    assert(huitzil_packet_free(h.handle,&p)==HUITZIL_OK);
    destroy(&h);
}
void hls_smoke(huitzil_allocator *a) {
    struct host h={0};
    huitzil_hls_io io=callbacks(&h);
    assert(huitzil_has_capability("hls")==EXPECT_HLS);
    assert(huitzil_has_capability("hls_start_hint")==EXPECT_HLS);
    assert(huitzil_has_capability("hls_seek_tolerance")==EXPECT_HLS);
    assert(huitzil_has_capability("hls_set_seek_tolerance")==EXPECT_HLS);
    assert(huitzil_hls_set_seek_tolerance(NULL,0)==(EXPECT_HLS ? HUITZIL_E_ARG : HUITZIL_E_UNSUPPORTED));
    if (!EXPECT_HLS) return;
    config_after_disabled(0);
    config_after_disabled(1);
    assert(huitzil_open_hls("empty",&io,NULL,NULL,&h.handle)==HUITZIL_E_NO_MEDIA);
    assert(!h.handle && h.opens==h.closes);
    tolerance(56,HUITZIL_SEEK_TOLERANCE|HUITZIL_START_HINT,0);
    tolerance(55,HUITZIL_SEEK_TOLERANCE,2000000);
    tolerance(56,0,2000000);
    resume_at_hint("ts_vod/index.m3u8",3000000);
    resume_at_hint("ts_vod/index.m3u8",0);
    resume_at_hint("fmp4_vod/index.m3u8",3000000);
    resume_at_hint("fmp4_vod/index.m3u8",0);
    assert(huitzil_open_hls("encrypted/index.m3u8",&io,NULL,NULL,&h.handle)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_open_hls("multiple",&io,NULL,NULL,&h.handle)==HUITZIL_E_UNSUPPORTED);
    assert(!h.handle && h.opens==h.closes);
    playback("ts_vod/index.m3u8",a,1);
    playback("fmp4_vod/index.m3u8",a,1);
    playback("byterange/index.m3u8",a,0);
    playback("master",a,0);
    playback("discontinuity/index.m3u8",a,0);
    playback("gap/index.m3u8",a,0);
    validation();
    damaged();
    live();
    growing();
    failures();
}
