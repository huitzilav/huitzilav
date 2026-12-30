// SPDX-License-Identifier: MPL-2.0
#define _POSIX_C_SOURCE 200809L
#include <pthread.h>
#include "huitzil.h"
#include <assert.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#if UINTPTR_MAX == UINT64_MAX
#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
LAYOUT(huitzil_hint,64,len,16,32);
LAYOUT(huitzil_hls_request,72,sequence,32,48);
_Static_assert(offsetof(huitzil_hls_request,list)==40, "ABI 1.18");
LAYOUT(huitzil_hls_stream,64,uri,24,32);
LAYOUT(huitzil_hls_io,88,open,16,56);
LAYOUT(huitzil_hls_window,64,dropped,32,40);
_Static_assert(sizeof(huitzil_hls_info)==64 && offsetof(huitzil_hls_info,target_duration_us)==32 &&
    offsetof(huitzil_hls_info,open_playlist_ms)==40 && offsetof(huitzil_hls_info,packets_sanitized)==56, "huitzil_hls_info");
LAYOUT(huitzil_io,80,read_at,24,56);
_Static_assert(offsetof(huitzil_io,resident)==48 && HUITZIL_KEEP==5, "ABI 1.11");
LAYOUT(huitzil_allocator,64,alloc,16,32);
_Static_assert(sizeof(huitzil_config)==56 && offsetof(huitzil_config,struct_size)==0 && offsetof(huitzil_config,padding)==8
               && offsetof(huitzil_config,seek_tolerance_us)==48,"huitzil_config");
_Static_assert(offsetof(huitzil_config,start_time_us)==40,"start_time_us");
_Static_assert(offsetof(huitzil_config,text_code_page)==32, "text_code_page");
LAYOUT(huitzil_format,64,track_count,16,32);
LAYOUT(huitzil_track,232,extradata,72,208);
LAYOUT(huitzil_packet,112,data,56,88);
LAYOUT(huitzil_chapter,72,title,32,40);
LAYOUT(huitzil_attachment,64,size,24,32);
LAYOUT(huitzil_diagnostic,56,offset,16,24);
LAYOUT(huitzil_stats,88,bytes_direct,24,56);
LAYOUT(huitzil_side_data,64,data,8,48);
_Static_assert(offsetof(huitzil_side_data,mapping_type)==40,"mapping_type");
#endif

// Not a pthread_barrier_t, which macOS doesn't have.
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
static int step;
static void reach(int next) {
    assert(!pthread_mutex_lock(&lock));
    step=next;
    assert(!pthread_cond_broadcast(&changed));
    assert(!pthread_mutex_unlock(&lock));
}
static void wait_for(int wanted) {
    assert(!pthread_mutex_lock(&lock));
    while (step!=wanted) assert(!pthread_cond_wait(&changed,&lock));
    assert(!pthread_mutex_unlock(&lock));
}
static int slow, damage;
static void *interrupt(void *h) {
    wait_for(1);
    assert(huitzil_interrupt(h)==HUITZIL_OK);
    reach(2);
    return NULL;
}
static int live, stopped, failed, reject, forward;
static uint64_t end;
static int64_t read_at(void *opaque, uint64_t off, uint8_t *buf, uint64_t len) {
    FILE *file = opaque;
    if (slow) {
        slow=0;
        reach(1);
        wait_for(2);
    }
    if (failed) return -1;
    assert(!forward || off >= end);
    assert(!fseek(file, off, SEEK_SET));
    size_t n = fread(buf, 1, len > 97 ? 97 : len, file);
    if (damage && off <= 188*150 && off+n > 188*150) buf[188*150-off]=0;
    end = off + n;
    return n;
}
static int32_t aborted(void *opaque) {
    (void)opaque;
    return stopped;
}
static void *allocate(void *opaque, uint64_t size, uint64_t align, void **token) {
    (void)opaque;
    if (reject) return NULL;
    assert(align == 64);
    *token = aligned_alloc(align, (size + 127) & ~UINT64_C(63));
    assert(*token);
    memset(*token, 0xff, size + 64);
    ++live;
    return *token;
}
static void release(void *opaque, void *token) {
    (void)opaque;
    assert(live > 0);
    --live;
    free(token);
}
static void consume(huitzil_handle *h, huitzil_packet *p, int host) {
    assert(p->data && !p->side_data_count && !((uintptr_t)p->data % 64));
    for (int i = 0; i < 64; ++i) assert(!((uint8_t *)p->data)[p->size+i]);
    if (host) {
        assert(p->token == p->data);
        release(NULL, p->token);
    } else {
        assert(huitzil_packet_free(h,p) == HUITZIL_OK);
        assert(huitzil_packet_free(h,p) == HUITZIL_E_ARG);
    }
}
static void ass_subtitle(void) {
    uint64_t needed = 99;
    if (!huitzil_has_capability("ass")) {
        assert(huitzil_ass_font_names(NULL,0,0,NULL,0,&needed)==HUITZIL_E_UNSUPPORTED && needed==0);
        return;
    }
    static const char text[] = "[Script Info]\n[V4+ Styles]\nStyle: D,Demo\n"
        "[Fonts]\nfontname: a.ttf\n!!!!\nfontname: bad\n!\n[Events]\nDialogue: broken\n"
        "Dialogue: 0,0:00:01.00,0:00:02.00,D,,0,0,0,,{\\fnA\\fnB}hi";
    FILE *file = tmpfile();
    assert(file && fwrite(text,1,sizeof text-1,file)==sizeof text-1);
    huitzil_io io = {.struct_size=sizeof io,.size=sizeof text-1,.opaque=file,.read_at=read_at};
    huitzil_config config = {.struct_size=sizeof config};
    huitzil_handle *h = NULL;
    forward=1;
    assert(huitzil_open(&io,NULL,&config,&h)==HUITZIL_OK);
    huitzil_format f = {.struct_size=sizeof f};
    assert(huitzil_format_info(h,&f)==HUITZIL_OK && f.format==HUITZIL_FORMAT_ASS && f.seekable && f.attachment_count==1);
    huitzil_diagnostic errors[2]={{.struct_size=sizeof *errors},{.struct_size=sizeof *errors}};
    uint64_t n;
    assert(huitzil_take_diagnostics(h,errors,2,&n)==HUITZIL_OK && n==2);
    assert(!strcmp(errors[0].rule,"SUB-D15") && !strcmp(errors[1].rule,"SUB-D13"));
    huitzil_track t = {.struct_size=sizeof t};
    assert(huitzil_track_info(h,0,&t)==HUITZIL_OK);
    char names[5]="keep";
    assert(huitzil_ass_font_names(t.extradata,t.extradata_size,0,NULL,0,&needed)==HUITZIL_E_LIMIT && needed==5);
    assert(huitzil_ass_font_names(t.extradata,t.extradata_size,0,names,4,&needed)==HUITZIL_E_LIMIT && !strcmp(names,"keep"));
    assert(huitzil_ass_font_names(t.extradata,t.extradata_size,0,names,5,&needed)==HUITZIL_OK && !strcmp(names,"Demo"));
    huitzil_attachment a = {.struct_size=sizeof a};
    assert(huitzil_attachment_info(h,0,&a)==HUITZIL_OK && !strcmp(a.name,"a.ttf"));
    huitzil_packet p = {.struct_size=sizeof p};
    assert(huitzil_read_attachment(h,0,&p)==HUITZIL_OK && p.size==3 && !memcmp(p.data,"\0\0\0",3));
    consume(h,&p,0);
    int64_t landed;
    assert(huitzil_seek(h,1500000,0,&landed)==HUITZIL_OK && landed==1500000);
    assert(huitzil_read_packet(h,&p)==HUITZIL_OK && p.pts==1000);
    assert(huitzil_ass_font_names(p.data,p.size,1,names,5,&needed)==HUITZIL_OK && needed==4 && !memcmp(names,"A\0B\0",4));
    consume(h,&p,0);
    assert(huitzil_destroy(h)==HUITZIL_OK);
    fclose(file);
    forward=0;
    end=0;
}
static void cue_data(void) {
    static const char text[] = "WEBVTT\n\nid\n00:01.000 --> 00:02.000 align:end\nA\n\n"
        "b\n00:02.000 --> 00:03.000\nB\n\n00:03.000 --> 00:04.000\nC\n";
    FILE *file = tmpfile();
    assert(file && fwrite(text,1,sizeof text-1,file)==sizeof text-1);
    huitzil_io io = {.struct_size=sizeof io,.size=sizeof text-1,.opaque=file,.read_at=read_at};
    huitzil_handle *h = NULL;
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_OK);
    huitzil_packet p = {.struct_size=sizeof p};
    assert(huitzil_read_packet(h,&p)==HUITZIL_OK && p.side_data_count==1);
    const huitzil_side_data *s=p.side_data;
    assert(huitzil_packet_free(h,&p)==HUITZIL_OK);
    assert(s->kind==HUITZIL_BLOCK_ADDITIONAL && s->id==1 && !s->mapping_type);
    assert(s->profile==255 && s->level==255 && s->compatibility==255);
    assert(s->size==13 && !memcmp(s->data,"align:end\nid\n",13));
    assert(huitzil_read_packet(h,&p)==HUITZIL_OK && p.side_data_count==1);
    assert(p.side_data->size==3 && !memcmp(p.side_data->data,"\nb\n",3));
    assert(huitzil_packet_free(h,&p)==HUITZIL_OK);
    assert(huitzil_read_packet(h,&p)==HUITZIL_OK && !p.side_data_count && !p.side_data);
    assert(huitzil_packet_free(h,&p)==HUITZIL_OK);
    assert(huitzil_destroy(h)==HUITZIL_OK);
    fclose(file);
    end=0;
}
static void subtitle(void) {
    static const char text[] = "1\r\n0:00:01,0 --> 0:00:02,0\r\n\xc0";
    FILE *file = tmpfile();
    assert(file && fwrite(text,1,sizeof text-1,file)==sizeof text-1);
    huitzil_io io = {.struct_size=sizeof io,.size=sizeof text-1,.opaque=file,.read_at=read_at};
    huitzil_config config = {.struct_size=sizeof config,.text_code_page=1251};
    huitzil_handle *h = NULL;
    forward=1;
    assert(huitzil_open(&io,NULL,&config,&h)==HUITZIL_OK);
    huitzil_format format = {.struct_size=sizeof format};
    assert(huitzil_format_info(h,&format)==HUITZIL_OK && format.format==HUITZIL_FORMAT_SRT && format.seekable);
    huitzil_packet p = {.struct_size=sizeof p};
    int64_t landed;
    for (int i=0;i<2;i++) {
        assert(huitzil_read_packet(h,&p)==HUITZIL_OK && p.pts==1000 && p.duration==1000);
        assert(p.size==2 && !memcmp(p.data,"\xd0\x90",2));
        consume(h,&p,0);
        assert(huitzil_seek(h,1500000,0,&landed)==HUITZIL_OK && landed==1500000);
    }
    assert(huitzil_destroy(h)==HUITZIL_OK);
    fclose(file);
    forward=0;
    end=0;
}
static void sup_subtitle(void) {
    if (!huitzil_has_capability("sup")) return;
    const uint8_t data[] = {'P','G',0,1,95,144,0,0,0,0,22,0,8,7,128,4,56,0,0,0,128,
                            'P','G',0,0,0,0,0,0,0,0,128,0,0};
    FILE *file = tmpfile();
    assert(file && fwrite(data,1,sizeof data,file)==sizeof data);
    huitzil_io io = {.struct_size=sizeof io,.flags=HUITZIL_IO_SEEKABLE,.size=sizeof data,.opaque=file,.read_at=read_at};
    huitzil_handle *h = NULL;
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_OK);
    huitzil_format f = {.struct_size=sizeof f};
    assert(huitzil_format_info(h,&f)==HUITZIL_OK && f.format==HUITZIL_FORMAT_SUP && f.format==12 && f.seekable);
    huitzil_packet p = {.struct_size=sizeof p};
    for (int i=0;i<2;i++) {
        assert(huitzil_read_packet(h,&p)==HUITZIL_OK && p.pts==90000 && p.size==14);
        consume(h,&p,0);
        int64_t landed;
        assert(huitzil_seek(h,1500000,0,&landed)==HUITZIL_OK && landed==1000000);
    }
    assert(huitzil_destroy(h)==HUITZIL_OK);
    io.size=UINT64_MAX;
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_OK);
    assert(huitzil_format_info(h,&f)==HUITZIL_OK && !f.seekable);
    assert(huitzil_destroy(h)==HUITZIL_OK);
    fclose(file);
    end=0;
}
void hls_smoke(huitzil_allocator *a);
static void earlier_subtitles(void) {
    FILE *file = fopen("../../test-media/open/lines.mkv","rb");
    assert(file && !fseek(file,0,SEEK_END));
    huitzil_io io = {.struct_size=sizeof io,.flags=HUITZIL_IO_SEEKABLE,.size=ftell(file),.opaque=file,.read_at=read_at};
    huitzil_handle *h = NULL;
    assert(huitzil_has_capability("earlier_subtitles"));
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_OK);
    uint32_t tracks[] = {1,2};
    assert(huitzil_deliver_earlier_subtitles(NULL,NULL,0)==HUITZIL_E_ARG);
    assert(huitzil_deliver_earlier_subtitles(h,NULL,1)==HUITZIL_E_ARG);
    for (int pass=0; pass<3; pass++) {
        if (pass==1) {
            assert(huitzil_deliver_earlier_subtitles(h,tracks,1)==HUITZIL_OK);
            tracks[0]=0;
            assert(huitzil_deliver_earlier_subtitles(h,tracks,2)==HUITZIL_E_ARG);
        }
        if (pass==2) assert(huitzil_deliver_earlier_subtitles(h,NULL,0)==HUITZIL_OK);
        int64_t landed;
        assert(huitzil_seek(h,1800000,0,&landed)==HUITZIL_OK);
        huitzil_packet p = {.struct_size=sizeof p};
        int status, earlier=0, video=0;
        while ((status=huitzil_read_packet(h,&p))==HUITZIL_OK) {
            if (!p.track) video++;
            if (p.track==1 && p.pts*1000<landed) {
                assert(video==1 && (p.pts+p.duration)*1000>1800000);
                earlier++;
            }
            assert(huitzil_packet_free(h,&p)==HUITZIL_OK);
        }
        assert(status==HUITZIL_END && video && earlier==(pass==1));
    }
    assert(huitzil_destroy(h)==HUITZIL_OK);
    fclose(file);
    end=0;
}
int main(int argc, char **argv) {
    if (argc==1) {
        huitzil_allocator a={.struct_size=sizeof a,.alloc=allocate,.release=release};
        hls_smoke(&a);
        earlier_subtitles();
        assert(!live);
        return 0;
    }
    cue_data();
    subtitle();
    ass_subtitle();
    sup_subtitle();
    assert(argc == 4);
    assert(HUITZIL_FORMAT_HLS==13 && HUITZIL_E_NOT_READY==-10);
    if (!huitzil_has_capability("hls")) {
        assert(huitzil_open_hls(NULL,NULL,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
        assert(!huitzil_has_capability("hls_live"));
        assert(huitzil_hls_get_window(NULL,NULL)==HUITZIL_E_UNSUPPORTED);
        assert(huitzil_hls_refresh(NULL)==HUITZIL_E_UNSUPPORTED);
        assert(huitzil_hls_get_info(NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    }
    assert(huitzil_has_capability("resident"));
    assert(HUITZIL_LANDING == 6 && huitzil_has_capability("landing"));
    assert(huitzil_abi_version() == 65554 && huitzil_has_capability("start_hint") && huitzil_has_capability("mkv"));
    assert(huitzil_destroy(NULL) == HUITZIL_OK);
    FILE *f = fopen(argv[1],"rb");
    assert(f && !fseek(f,0,SEEK_END));
    huitzil_io io = {.struct_size=sizeof io,.flags=HUITZIL_IO_SEEKABLE,.size=ftell(f),
                .opaque=f,.read_at=read_at,.abort=aborted};
    rewind(f);
    uint8_t buf[4096];
    uint32_t format;
    assert(huitzil_probe(buf,fread(buf,1,sizeof buf,f),io.size,&format)==HUITZIL_OK);
    huitzil_allocator a = {.struct_size=sizeof a,.alloc=allocate,.release=release};
    huitzil_config config = {.struct_size=sizeof config,.format=format};
    huitzil_handle *h = NULL;
    stopped=1;
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_E_ABORTED && !h);
    stopped=0;
    failed=1;
    assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_E_IO && !h);
    failed=0;
    if (format==HUITZIL_FORMAT_MP4) {
        huitzil_config hint=config;
        hint.start_time_us=1000000;
        for (unsigned size=24; size<=sizeof hint; size+=8) {
            hint.struct_size=size;
            assert(huitzil_open(&io,NULL,&hint,&h)==HUITZIL_OK);
            assert(huitzil_destroy(h)==HUITZIL_OK);
        }
        hint.flags=HUITZIL_START_HINT|HUITZIL_NO_PADDING;
        for (int i=0; i<2; ++i) {
            hint.start_time_us=i*1000000;
            assert(huitzil_open(&io,NULL,&hint,&h)==HUITZIL_OK);
            assert(huitzil_destroy(h)==HUITZIL_OK);
        }
        hint.flags=HUITZIL_SEEK_TOLERANCE;
        hint.seek_tolerance_us=UINT64_MAX;
        assert(huitzil_open(&io,NULL,&hint,&h)==HUITZIL_OK);
        assert(huitzil_destroy(h)==HUITZIL_OK);
        hint.flags=8;
        assert(huitzil_open(&io,NULL,&hint,&h)==HUITZIL_E_ARG);
    }
    for (int host=0; host<2; ++host) {
        assert(huitzil_open(&io,host ? &a : NULL,host ? &config : NULL,&h)==HUITZIL_OK);
        assert(huitzil_hls_set_seek_tolerance(h,0)==HUITZIL_E_UNSUPPORTED);
        assert(huitzil_state(h)==HUITZIL_OK);
        huitzil_format info={.struct_size=sizeof info};
        assert(huitzil_format_info(h,&info)==HUITZIL_OK && info.format==format && info.track_count);
        huitzil_track t={.struct_size=sizeof t};
        for (unsigned i=0; i<info.track_count; ++i) {
            assert(huitzil_track_info(h,i,&t)==HUITZIL_OK && t.tb_den && !t.side_data_count);
            if (strstr(argv[1],"hdr.mp4")) {
                const uint16_t rgbw[]={34000,16000,13250,34500,7500,3000,15635,16450};
                assert((t.valid & HUITZIL_MASTERING) && !memcmp(t.mastering_xy,rgbw,sizeof rgbw));
            }
        }
        assert(huitzil_track_info(h,info.track_count,&t)==HUITZIL_E_ARG);
        huitzil_packet p={.struct_size=4,.size=42};
        assert(huitzil_read_packet(h,&p)==HUITZIL_E_ARG && p.size==42);
        p.struct_size=sizeof p;
        huitzil_side_data sentinel={0};
        p.side_data=&sentinel;
        p.side_data_count=1;
        stopped=1;
        assert(huitzil_read_packet(h,&p)==HUITZIL_E_ABORTED && p.size==42);
        assert(!p.side_data && !p.side_data_count);
        stopped=0;
        unsigned count=0;
        int status;
        while ((status=huitzil_read_packet(h,&p))==HUITZIL_OK) {
            assert(p.track<info.track_count);
            consume(h,&p,host);
            ++count;
        }
        assert(status==HUITZIL_END && count && count==strtoul(argv[2],NULL,10));
        huitzil_stats stats={.struct_size=sizeof stats};
        assert(huitzil_counters(h,&stats)==HUITZIL_OK && stats.reads && stats.bytes_read);
        assert(stats.bytes_direct && stats.bytes_copied==0);
        huitzil_diagnostic event={.struct_size=sizeof event};
        uint64_t n;
        do {
            assert(huitzil_take_diagnostics(h,&event,1,&n)==HUITZIL_OK && n<=1);
            if (n) assert(event.rule && *event.rule);
        } while (n);
        if (strstr(argv[1],"styled.mkv")) {
            assert(info.attachment_count==1);
            huitzil_attachment ainfo={.struct_size=sizeof ainfo};
            assert(huitzil_attachment_info(h,0,&ainfo)==HUITZIL_OK && ainfo.name && ainfo.media_type);
            assert(huitzil_read_attachment(h,0,&p)==HUITZIL_OK && p.size==ainfo.size && p.size);
            consume(h,&p,host);
        }
        if (strstr(argv[1],"mkv_h264_aac")) {
            assert(info.chapter_count==2);
            huitzil_chapter chapter={.struct_size=sizeof chapter};
            assert(huitzil_chapter_info(h,1,&chapter)==HUITZIL_OK && chapter.title && chapter.start_us==1000000);
        }
        int64_t time;
        assert(huitzil_seek(h,0,0,&time)==HUITZIL_OK);
        assert(huitzil_read_packet(h,&p)==HUITZIL_OK);
        consume(h,&p,host);
        for (unsigned i=0; i<info.track_count; ++i)
            assert(huitzil_set_track_enabled(h,i,0)==HUITZIL_OK);
        assert(huitzil_read_packet(h,&p)==HUITZIL_END);
        assert(huitzil_destroy(h)==HUITZIL_OK && !live);
    }
    if (strstr(argv[1],"avc.mkv")) {
        config.flags=HUITZIL_NO_PADDING;
        assert(huitzil_open(&io,NULL,&config,&h)==HUITZIL_OK);
        pthread_t thread;
        assert(!pthread_create(&thread,NULL,interrupt,h));
        slow=1;
        huitzil_packet interrupted={.struct_size=sizeof interrupted};
        int rc;
        while ((rc=huitzil_read_packet(h,&interrupted))==HUITZIL_OK)
            assert(huitzil_packet_free(h,&interrupted)==HUITZIL_OK);
        assert(rc==HUITZIL_E_ABORTED && !slow);
        assert(!pthread_join(thread,NULL));
        assert(huitzil_clear_interrupt(h)==HUITZIL_OK);
        assert(huitzil_seek(h,0,0,&interrupted.pts)==HUITZIL_OK);
        assert(huitzil_destroy(h)==HUITZIL_OK);
        forward=1;
        end=0;
        io.flags=0;
        io.size=UINT64_MAX;
        assert(huitzil_open(&io,&a,NULL,&h)==HUITZIL_OK);
        int64_t time;
        assert(huitzil_seek(h,123,0,&time)==HUITZIL_NEEDS_REOPEN && time==123);
        end=0;
        huitzil_io other=io;
        FILE *different=fopen(argv[3],"rb");
        assert(different);
        other.opaque=different;
        assert(huitzil_resume(h,&other,HUITZIL_CONTINUES,0)==HUITZIL_E_NOT_CONTINUATION);
        fclose(different);
        end=0;
        assert(huitzil_resume(h,&io,HUITZIL_STARTS_AT,time)==HUITZIL_OK);
        huitzil_packet resumed={.struct_size=sizeof resumed};
        assert(huitzil_read_packet(h,&resumed)==HUITZIL_OK);
        consume(h,&resumed,1);
        reject=1;
        huitzil_packet p={.struct_size=sizeof p};
        assert(huitzil_read_packet(h,&p)==HUITZIL_E_NOMEM);
        assert(huitzil_destroy(h)==HUITZIL_OK && !live);
    }
    if (format==HUITZIL_FORMAT_TS) {
        damage=1;
        io.size=UINT64_MAX;
        assert(huitzil_open(&io,NULL,NULL,&h)==HUITZIL_OK);
        huitzil_format info={.struct_size=sizeof info};
        assert(huitzil_format_info(h,&info)==HUITZIL_OK && !info.seekable);
        huitzil_packet p={.struct_size=sizeof p};
        unsigned corrupt=0;
        while (huitzil_read_packet(h,&p)==HUITZIL_OK) {
            corrupt |= p.flags & HUITZIL_CORRUPT;
            consume(h,&p,0);
        }
        huitzil_stats stats={.struct_size=sizeof stats};
        assert(huitzil_counters(h,&stats)==HUITZIL_OK && stats.resyncs && corrupt);
        huitzil_diagnostic e={.struct_size=sizeof e};
        uint64_t n;
        int found=0;
        do {
            assert(huitzil_take_diagnostics(h,&e,1,&n)==HUITZIL_OK);
            if (n && !strcmp(e.rule,"TS-D03")) found=1;
        } while (n);
        assert(found && huitzil_destroy(h)==HUITZIL_OK);
    }
    fclose(f);
}
