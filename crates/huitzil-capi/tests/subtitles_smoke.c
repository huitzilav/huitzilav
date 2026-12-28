/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil.h"
#undef NDEBUG
#include <assert.h>
#include <math.h>
#include <stddef.h>
#include <string.h>

#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
LAYOUT(huitzil_image,72,pixels,32,56);
LAYOUT(huitzil_picture,96,images,48,72);
LAYOUT(huitzil_text_style,72,font,8,48);
LAYOUT(huitzil_text_renderer,56,draw,16,32);

#if !EXPECT_SUBTITLES
int main(void) {
    assert(!huitzil_has_capability("subtitles"));
    assert(huitzil_text_style_default(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_subtitles_open(NULL,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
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

int main(void) {
    assert(huitzil_has_capability("subtitles"));
    pgs();
    text();
    full_queue();
}
#endif
