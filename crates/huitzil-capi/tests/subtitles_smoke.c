/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil.h"
#undef NDEBUG
#include <assert.h>
#include <math.h>
#include <stddef.h>
#include <string.h>

#if UINTPTR_MAX == UINT64_MAX
#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
LAYOUT(huitzil_image,72,pixels,32,56);
LAYOUT(huitzil_picture,96,images,48,72);
LAYOUT(huitzil_text_style,72,font,8,48);
LAYOUT(huitzil_text_renderer,56,draw,16,32);
#endif

#if !EXPECT_SUBTITLES
int main(void) {
    assert(!huitzil_has_capability("subtitles") && !huitzil_has_capability("captions"));
    assert(huitzil_captions_open(NULL,0,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_captions_708_open(NULL,0,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_caption_channels(NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_end(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_text_style_default(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_open(NULL,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_from_sup(NULL,0,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_from_vobsub(NULL,0,NULL,0,-1,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_set_pq_palette(NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_push(NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_draw(NULL,0,0,0,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_reset(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_destroy(NULL)==HUITZIL_E_UNSUPPORTED);
}
#else
static huitzil_track track(uint32_t codec) {
    return (huitzil_track){.struct_size=sizeof(huitzil_track),.codec=codec,.tb_num=1,.tb_den=1000};
}

static void pgs(void) {
    uint8_t set[] = {
        0x16,0,19, 7,128,4,56,16,0,1,128,0,0,1, 0,0,0,64,0,100,3,132,
        0x14,0,12, 0,0,1,235,128,128,128,2,16,128,128,255,
        0x15,0,15, 0,0,0,192,0,0,8,0,2,0,1,1,2,0,0,
        0x80,0,0
    };
    huitzil_subtitles *h = NULL;
    huitzil_track t = track(HUITZIL_CODEC_HDMVPGS);
    assert(huitzil_subtitles_open(NULL,NULL,NULL,&h)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_open(&t,NULL,NULL,NULL)==HUITZIL_E_ARG);
    t.struct_size=4;
    assert(huitzil_subtitles_open(&t,NULL,NULL,&h)==HUITZIL_E_ARG);
    t=track(HUITZIL_CODEC_HDMVPGS);
    t.extradata_size=1;
    assert(huitzil_subtitles_open(&t,NULL,NULL,&h)==HUITZIL_E_ARG);
    t.extradata_size=0;
    assert(huitzil_subtitles_open(&t,NULL,NULL,&h)==0);
    huitzil_picture pic = {.struct_size=sizeof pic,.image_count=1};
    huitzil_packet p = {.struct_size=sizeof p,.pts=INT64_MIN};
    assert(huitzil_subtitles_push(NULL,&p)==HUITZIL_E_ARG && huitzil_subtitles_push(h,NULL)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_DATA);
    assert(huitzil_subtitles_draw(NULL,0,0,0,&pic)==HUITZIL_E_ARG && !pic.image_count);
    assert(huitzil_subtitles_draw(h,0,0,0,NULL)==HUITZIL_E_ARG);
    pic.struct_size=4;
    assert(huitzil_subtitles_draw(h,0,0,0,&pic)==HUITZIL_E_ARG);
    pic.struct_size=sizeof pic;
    p.pts=100; p.size=sizeof set;
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_ARG);
    p.data=set; p.struct_size=4;
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_ARG);
    p.struct_size=sizeof p;
    assert(huitzil_subtitles_push(h,&p)==0);
    p.pts=200;
    assert(huitzil_subtitles_push(h,&p)==0);
    assert(huitzil_subtitles_draw(h,0,960,500,&pic)==0 && !pic.images && !pic.image_count && pic.next_change_us==100000);
    assert(huitzil_subtitles_draw(h,100000,960,500,&pic)==0 && pic.changed && pic.next_change_us==200000);
    assert(pic.canvas_width==1920 && pic.canvas_height==1080 && pic.image_count==1);
    assert(pic.place[0]==0 && pic.place[1]==-20 && pic.place[2]==960 && pic.place[3]==540);
    const huitzil_image *i=pic.images;
    const uint8_t pixels[]={128,128,128,128,0,0,0,255};
    assert(i->struct_size==sizeof *i && i->kind==HUITZIL_RGBA && i->id==1 && i->flags==HUITZIL_IMAGE_FORCED);
    assert(i->x==100 && i->y==900 && i->width==2 && i->height==1 && i->size==8 && !memcmp(i->pixels,pixels,8));
    assert(huitzil_subtitles_draw(h,150000,960,500,&pic)==0 && !pic.changed && pic.images==i && pic.images->id==1);
    assert(huitzil_subtitles_draw(h,160000,1920,1080,&pic)==0 && pic.changed && pic.images->id==1 && pic.place[1]==0);
    assert(huitzil_subtitles_draw(h,170000,1920,1080,&pic)==0 && !pic.changed && pic.images->id==1);
    assert(huitzil_subtitles_draw(h,200000,960,500,&pic)==0 && pic.changed && pic.images->id==2 && pic.next_change_us==INT64_MIN);
    assert(huitzil_subtitles_reset(h)==0 && huitzil_subtitles_draw(h,0,960,500,&pic)==0 && pic.changed && !pic.images);
    assert(huitzil_subtitles_push(h,&p)==0 && huitzil_subtitles_draw(h,200000,960,500,&pic)==0 && pic.images->id==3);
    assert(huitzil_subtitles_reset(NULL)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_destroy(h)==0 && huitzil_subtitles_destroy(NULL)==0);
}

static struct host { int calls, closed, bad, vtt; huitzil_image images[3]; } host;
static const uint8_t ink[]={20,30,40,50};

static int32_t draw(void *opaque, const char *script, uint64_t len, uint32_t w, uint32_t h,
                    const huitzil_image **images, uint64_t *count) {
    struct host *r=opaque;
    assert(r==&host && w==1000 && h==1000 && strlen(script)==len);
    assert(strstr(script,"[Script Info]\nScriptType: v4.00+\nPlayResX: 1000\nPlayResY: 1000\n")==script);
    assert(strstr(script,"[Events]") && strstr(script,"Dialogue: 0,0:00:00.00,9:59:59.99,Default,,"));
    if (r->vtt) assert(strstr(script,"{\\an5\\pos(500,500)}Hello"));
    else {
        assert(strstr(script,"Style: Default,Example,53,&H00FFFFFF,&H00FFFFFF,&HFF030201,&HFF030201,-1,"));
        assert(strstr(script,",3,2.80,0.00,2,50,50,50,1\n") && strstr(script,",,Hello\n"));
    }
    r->calls++;
    huitzil_image *i=r->images;
    i[0]=(huitzil_image){.struct_size=sizeof *i,.kind=HUITZIL_MASK,.id=8,.x=-2,.width=2,.height=2,
                         .pixels=ink,.size=4,.color={1,2,3,4}};
    i[1]=(huitzil_image){.struct_size=sizeof *i,.kind=HUITZIL_RGBA,.height=1};
    i[2]=(huitzil_image){.struct_size=sizeof *i,.kind=HUITZIL_RGBA,.width=1,.height=1,.pixels=ink,.size=4};
    *images=i; *count=3;
    switch (r->bad) {
    case 1: return HUITZIL_E_NOMEM;
    case 2: *images=NULL; break;
    case 3: *count=4097; break;
    case 4: i[2].struct_size=4; break;
    case 5: i->kind=3; break;
    case 6: i->pixels=NULL; break;
    case 7: i->size=3; break;
    case 8: i->kind=HUITZIL_RGBA; i->width=i->height=UINT32_MAX; break;
    case 9: i->width=1; i->height=i->size=(256u<<20)+1; break;
    case 10: *images=(const void *)((const char *)i+1); break;
    case 11: i->pixels=(const void *)(UINTPTR_MAX-2); break;
    }
    return 0;
}
static void close_renderer(void *opaque) { ((struct host *)opaque)->closed++; }

static void text(void) {
    huitzil_track t=track(HUITZIL_CODEC_SUBRIP);
    huitzil_subtitles *h=NULL;
    huitzil_text_style s={0};
    huitzil_text_renderer r={.opaque=&host,.close=close_renderer};
    assert(huitzil_text_style_default(NULL)==HUITZIL_E_ARG && huitzil_text_style_default(&s)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_open(&t,NULL,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_open(&t,&r,NULL,&h)==HUITZIL_E_ARG);
    r.struct_size=sizeof r;
    assert(huitzil_subtitles_open(&t,&r,NULL,&h)==HUITZIL_E_ARG);
    r.draw=draw; r.flags=1;
    assert(huitzil_subtitles_open(&t,&r,NULL,&h)==HUITZIL_E_ARG);
    r.flags=0;
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_ARG);
    s.struct_size=sizeof s;
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_ARG);
    assert(huitzil_text_style_default(&s)==0 && !strcmp(s.font,"sans-serif") && s.size==0.053f && !s.flags);
    s.flags=4;
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_ARG);
    s.flags=0;
    float *lengths[]={&s.margin,&s.size,&s.outline,&s.shadow};
    float bad[]={NAN,INFINITY,-0.1f,1.1f};
    for (int n=0;n<4;n++) {
        *lengths[n]=bad[n];
        assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_ARG);
        assert(huitzil_text_style_default(&s)==0);
    }
    t.tb_num=0;
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_UNSUPPORTED);
    t=track(HUITZIL_CODEC_H264);
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==HUITZIL_E_UNSUPPORTED && !host.closed);
    t=track(HUITZIL_CODEC_DVDSUBTITLE);
    assert(huitzil_subtitles_open(&t,&r,NULL,&h)==0 && huitzil_subtitles_destroy(h)==0 && host.closed==1);
    t=track(HUITZIL_CODEC_SUBRIP);
    char font[]="Example", line[]="Hello";
    s.font=font; s.flags=HUITZIL_TEXT_BOLD|HUITZIL_TEXT_BOX;
    memcpy(s.background,(uint8_t[]){1,2,3,0},4);
    assert(huitzil_subtitles_open(&t,&r,&s,&h)==0);
    font[0]='X'; r.draw=NULL;
    huitzil_packet p={.struct_size=sizeof p,.data=line,.size=5,.duration=INT64_MIN};
    huitzil_picture pic={.struct_size=sizeof pic};
    assert(huitzil_subtitles_push(h,&p)==0);
    line[0]='X';
    assert(huitzil_subtitles_draw(h,0,1000,1000,&pic)==0 && pic.changed && pic.image_count==2 && pic.next_change_us==5000000);
    const huitzil_image *i=pic.images;
    assert(i->id==1 && i->kind==HUITZIL_MASK && i->x==-2 && i->pixels!=ink && !memcmp(i->pixels,ink,4));
    assert(!memcmp(i->color,(uint8_t[]){1,2,3,4},4) && i[1].id==2 && i[1].kind==HUITZIL_RGBA);
    assert(huitzil_subtitles_draw(h,1,1000,1000,&pic)==0 && !pic.changed && pic.image_count==2 && host.calls==1);
    line[0]='H';
    for (host.bad=1;host.bad<=11;host.bad++) {
        assert(huitzil_subtitles_reset(h)==0 && huitzil_subtitles_push(h,&p)==0);
        pic.images=host.images; pic.image_count=3;
        assert(huitzil_subtitles_draw(h,0,1000,1000,&pic)==HUITZIL_E_DATA && !pic.images && !pic.image_count);
    }
    host.bad=0;
    assert(huitzil_subtitles_reset(h)==0 && huitzil_subtitles_push(h,&p)==0);
    assert(huitzil_subtitles_draw(h,0,1000,1000,&pic)==0 && pic.images->id==3);
    assert(huitzil_subtitles_destroy(h)==0 && host.closed==2);
    host.vtt=1; r.draw=draw;
    t=track(HUITZIL_CODEC_WEBVTT);
    assert(huitzil_subtitles_open(&t,&r,NULL,&h)==0);
    p.side_data_count=1;
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_ARG);
    const uint8_t settings[]="line:50%,center align:center\nid\n";
    huitzil_side_data side={.kind=HUITZIL_BLOCK_ADDITIONAL,.id=1,.size=sizeof settings-1};
    p.side_data=&side;
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_ARG);
    side.struct_size=sizeof side;
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_ARG);
    side.data=settings;
    assert(huitzil_subtitles_push(h,&p)==0 && huitzil_subtitles_draw(h,0,1000,1000,&pic)==0 && pic.image_count==2);
    assert(huitzil_subtitles_destroy(h)==0 && host.closed==3);
}

static void full_queue(void) {
    huitzil_track t=track(HUITZIL_CODEC_DVBSUBTITLE);
    huitzil_subtitles *h=NULL;
    huitzil_packet p={.struct_size=sizeof p};
    assert(huitzil_subtitles_open(&t,NULL,NULL,&h)==0);
    for (int n=0;n<65536;n++) assert(huitzil_subtitles_push(h,&p)==0);
    assert(huitzil_subtitles_push(h,&p)==HUITZIL_E_LIMIT);
    assert(huitzil_subtitles_reset(h)==0 && huitzil_subtitles_push(h,&p)==0);
    assert(huitzil_subtitles_destroy(h)==0);
}

static uint8_t odd(uint8_t b) {
    int ones=0;
    for (int i=0;i<7;i++) ones+=b>>i&1;
    return ones%2 ? b : b|128;
}
/* A picture with one pair of caption bytes, as MPEG-2 or as H.264 behind its length. */
static huitzil_packet picture(uint8_t *buf, int avc, int field, uint8_t a, uint8_t b) {
    const uint8_t mpeg[]={0,0,1,0xb2}, sei[]={0,0,0,18,6,4,14,0xb5,0,0x31};
    const uint8_t cc[]={'G','A','9','4',3,0xc1,255,(uint8_t)(0xfc|field),odd(a),odd(b),255,0x80};
    size_t head=avc ? sizeof sei : sizeof mpeg;
    memcpy(buf,avc ? sei : mpeg,head);
    memcpy(buf+head,cc,sizeof cc);
    return (huitzil_packet){.struct_size=sizeof(huitzil_packet),.data=buf,.size=head+sizeof cc-!avc,.dts=INT64_MIN};
}

static int32_t draw_caption(void *opaque, const char *script, uint64_t len, uint32_t w, uint32_t h,
                            const huitzil_image **images, uint64_t *count) {
    static huitzil_image i;
    i=(huitzil_image){.struct_size=sizeof i,.kind=HUITZIL_MASK,.width=2,.height=2,.pixels=ink,.size=4};
    assert(w==640 && h==360 && strlen(script)==len && strstr(script,"}Hi\n"));
    ++*(int *)opaque;
    *images=&i; *count=1;
    return 0;
}
static void close_caption(void *opaque) { *(int *)opaque+=100; }

static void captions(void) {
    uint8_t buf[64];
    uint32_t found=9;
    int calls=0;
    huitzil_subtitles *h=NULL;
    huitzil_picture pic={.struct_size=sizeof pic};
    huitzil_text_renderer r={.struct_size=sizeof r,.opaque=&calls,.draw=draw_caption,.close=close_caption};
    huitzil_track t=track(HUITZIL_CODEC_MPEG2VIDEO), signs=track(HUITZIL_CODEC_HDMVPGS), avc=track(HUITZIL_CODEC_H264);

    /* 0x29 turns on painting directly to the screen. Bit 3 of the byte before is the second channel of a field. */
    huitzil_packet p=picture(buf,0,0,0x14,0x29);
    assert(huitzil_caption_channels(&t,&p,&found)==0 && found==HUITZIL_CC1);
    p=picture(buf,0,1,0x1d,0x29);
    assert(huitzil_caption_channels(&t,&p,&found)==0 && found==HUITZIL_CC4);
    p=picture(buf,0,0,'H','i');
    assert(huitzil_caption_channels(&t,&p,&found)==0 && found==0);
    huitzil_track own=track(HUITZIL_CODEC_CEA608);
    uint8_t sample[]={0,0,0,10,'c','d','t','2',odd(0x15),odd(0x29)};
    p=(huitzil_packet){.struct_size=sizeof p,.data=sample,.size=sizeof sample};
    assert(huitzil_caption_channels(&own,&p,&found)==0 && found==HUITZIL_CC3);
    assert(huitzil_captions_open(&own,HUITZIL_CC3,&r,NULL,&h)==0 && huitzil_subtitles_destroy(h)==0 && calls==100);
    assert(huitzil_subtitles_open(&own,&r,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    calls=0;
    p=picture(buf,1,1,0x15,0x29);
    avc.bitstream=HUITZIL_LENGTH_PREFIXED_4;
    assert(huitzil_caption_channels(&avc,&p,&found)==0 && found==HUITZIL_CC3);
    avc.bitstream=HUITZIL_ANNEX_B;
    assert(huitzil_caption_channels(&avc,&p,&found)==0 && found==0);
    avc.bitstream=9; found=9;
    assert(huitzil_caption_channels(&avc,&p,&found)==HUITZIL_E_ARG && found==0);
    assert(huitzil_caption_channels(&signs,&p,&found)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_caption_channels(NULL,&p,&found)==HUITZIL_E_ARG && huitzil_caption_channels(&t,NULL,&found)==HUITZIL_E_ARG);
    assert(huitzil_caption_channels(&t,&p,NULL)==HUITZIL_E_ARG);
    p.data=NULL;
    assert(huitzil_caption_channels(&t,&p,&found)==HUITZIL_E_ARG);

    assert(huitzil_captions_open(&t,0,&r,NULL,&h)==HUITZIL_E_ARG && huitzil_captions_open(&t,3,&r,NULL,&h)==HUITZIL_E_ARG);
    assert(huitzil_captions_open(&t,HUITZIL_CC1,&r,NULL,NULL)==HUITZIL_E_ARG);
    assert(huitzil_captions_open(&t,HUITZIL_CC1,NULL,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_captions_open(&signs,HUITZIL_CC1,&r,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_captions_open(&t,HUITZIL_CC1,&r,NULL,&h)==0 && !calls);
    for (int again=0;again<2;again++) {
        p=picture(buf,0,0,0x14,0x29); p.pts=40; p.dts=-40;
        assert(huitzil_subtitles_push(h,&p)==0);
        p=picture(buf,0,0,'H','i'); p.pts=INT64_MIN; p.dts=0;
        assert(huitzil_subtitles_push(h,&p)==0);
        memset(buf,0,sizeof buf);
        /* A picture before 40 ms could still come. */
        assert(huitzil_subtitles_draw(h,0,640,360,&pic)==0 && !pic.images && pic.next_change_us==INT64_MIN);
        assert(huitzil_subtitles_end(h)==0);
        assert(huitzil_subtitles_draw(h,0,640,360,&pic)==0 && !pic.images && pic.next_change_us==40000);
        assert(huitzil_subtitles_draw(h,40000,640,360,&pic)==0 && pic.changed && pic.image_count==1 && calls==again+1);
        assert(huitzil_subtitles_reset(h)==0);
    }
    assert(huitzil_subtitles_end(NULL)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_destroy(h)==0 && calls==102);

    /* CEA-708 handle argument checks and lifecycle. */
    assert(huitzil_captions_708_open(&t,0,&r,NULL,&h)==HUITZIL_E_ARG);
    assert(huitzil_captions_708_open(&t,64,&r,NULL,&h)==HUITZIL_E_ARG);
    assert(huitzil_captions_708_open(&t,1,&r,NULL,NULL)==HUITZIL_E_ARG);
    assert(huitzil_captions_708_open(&t,1,NULL,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_captions_708_open(&own,1,&r,NULL,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_captions_708_open(&t,1,&r,NULL,&h)==0 && huitzil_subtitles_destroy(h)==0);

    /* .sup sidecar loader and PQ palette toggle. */
    assert(huitzil_subtitles_from_sup(NULL,1,&h)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_from_sup(NULL,0,NULL)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_from_sup(NULL,0,&h)==0);
    assert(huitzil_subtitles_set_pq_palette(NULL,1)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_set_pq_palette(h,1)==0);
    assert(huitzil_subtitles_set_pq_palette(h,0)==0);
    assert(huitzil_subtitles_destroy(h)==0);

    /* VobSub (.idx + .sub) sidecar pair loader. */
    static const char idx[] = "size: 720x480\nid: en, index: 0\n";
    assert(huitzil_subtitles_from_vobsub(NULL,1,NULL,0,-1,&h)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_from_vobsub((const uint8_t *)idx,sizeof(idx)-1,NULL,0,-1,NULL)==HUITZIL_E_ARG);
    assert(huitzil_subtitles_from_vobsub((const uint8_t *)idx,sizeof(idx)-1,NULL,0,5,&h)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_from_vobsub((const uint8_t *)idx,sizeof(idx)-1,NULL,0,-1,&h)==0);
    assert(huitzil_subtitles_destroy(h)==0);
}

int main(void) {
    assert(huitzil_has_capability("subtitles") && huitzil_has_capability("captions"));
    captions();
    pgs();
    text();
    full_queue();
}
#endif
