/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil.h"
#undef NDEBUG
#include <assert.h>
#include <stddef.h>
#include <string.h>

#if UINTPTR_MAX == UINT64_MAX
#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
LAYOUT(huitzil_audio_format,56,codec,16,24);
LAYOUT(huitzil_samples,72,data,16,48);
LAYOUT(huitzil_audio_codec,80,open,24,56);
#endif

static huitzil_track pcm_track(void) {
    huitzil_track t = {.struct_size=sizeof t,.kind=HUITZIL_AUDIO,.codec=HUITZIL_CODEC_PCM,.tb_num=1,.tb_den=8000,
                       .sample_rate=8000,.channels=2,.bits_per_sample=16};
    return t;
}

#if !EXPECT_AUDIO
int main(void) {
    huitzil_audio *a = NULL;
    huitzil_track t = pcm_track();
    assert(!huitzil_has_capability("audio"));
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_E_UNSUPPORTED && !a);
    assert(huitzil_audio_info(a,NULL)==HUITZIL_E_UNSUPPORTED && huitzil_audio_decode(a,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_audio_reset(a)==HUITZIL_E_UNSUPPORTED && huitzil_audio_destroy(a)==HUITZIL_E_UNSUPPORTED);
}
#else
static const int16_t pcm[] = {16384, -32768, 0, 8192};
static huitzil_packet packet(const void *data, uint64_t size) {
    huitzil_packet p = {.struct_size=sizeof p,.duration=INT64_MIN,.data=(void *)data,.size=size};
    return p;
}
static void built_in(void) {
    huitzil_audio *a = NULL;
    huitzil_track t = pcm_track();
    assert(huitzil_audio_open(NULL,NULL,&a)==HUITZIL_E_ARG && huitzil_audio_open(&t,NULL,NULL)==HUITZIL_E_ARG);
    t.struct_size = 8;
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_E_ARG);
    t = pcm_track(); t.codec = HUITZIL_CODEC_H264;
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_E_UNSUPPORTED);
    t.codec = HUITZIL_CODEC_AAC;
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_E_UNSUPPORTED);
    t = pcm_track(); t.extradata_size = 4; /* without a pointer */
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_E_ARG && !a);
    t = pcm_track();
    assert(huitzil_audio_open(&t,NULL,&a)==HUITZIL_OK);

    huitzil_audio_format f = {.struct_size=sizeof f};
    assert(huitzil_audio_info(a,&f)==HUITZIL_OK);
    assert(f.sample_rate==8000 && f.channels==2 && f.layout==3 && !strcmp(f.codec,"pcm"));
    huitzil_samples s = {.struct_size=sizeof s,.frames=77};
    huitzil_packet p = packet(pcm,sizeof pcm);
    assert(huitzil_audio_decode(a,NULL,&s)==HUITZIL_E_ARG && huitzil_audio_decode(a,&p,NULL)==HUITZIL_E_ARG);
    assert(!s.frames && !s.data);
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK);
    assert(s.frames==2 && s.channels==2 && s.sample_rate==8000 && s.layout==3 && !s.cut_start && !s.format_changed);
    assert(s.data[0]==0.5f && s.data[1]==-1.0f && s.data[2]==0.0f && s.data[3]==0.25f);

    p.trim_start = 1;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && s.frames==1 && s.cut_start==1 && s.data[1]==0.25f);
    p.trim_start = 3; /* more than the packet has: the rest comes off the next one, unless a seek is in between */
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && s.frames==0 && s.cut_start==2 && !s.data);
    p.trim_start = 0;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && s.frames==1 && s.cut_start==1);
    p.trim_start = 3;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && huitzil_audio_reset(a)==HUITZIL_OK);
    p.trim_start = 0; p.trim_end = 1;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && s.frames==1 && !s.cut_start && s.data[0]==0.5f);
    p.data = NULL;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_E_ARG && !s.frames && !s.data);
    assert(huitzil_audio_reset(NULL)==HUITZIL_E_ARG && huitzil_audio_info(NULL,&f)==HUITZIL_E_ARG);
    assert(huitzil_audio_destroy(a)==HUITZIL_OK && huitzil_audio_destroy(NULL)==HUITZIL_OK);
}

/* A decoder of the host's own. Each packet is a command for it. */
static struct own { int open, closed, resets, short_of_memory; uint8_t settings; float out[6]; } own;
static int32_t own_open(void *opaque, const huitzil_track *t, void **decoder) {
    struct own *o = opaque;
    assert(o==&own && t->struct_size==sizeof *t && t->sample_rate==8000 && t->tb_den==8000 && !t->language && !t->side_data);
    if (t->codec!=HUITZIL_CODEC_AAC) return HUITZIL_E_UNSUPPORTED;
    assert(t->extradata_size==1);
    o->settings = t->extradata[0];
    if (o->settings==0xff || o->short_of_memory) { o->short_of_memory = 0; return HUITZIL_E_NOMEM; }
    o->open++;
    *decoder = o;
    return HUITZIL_OK;
}
static int32_t own_decode(void *decoder, const huitzil_packet *p, huitzil_samples *out) {
    struct own *o = decoder;
    assert(p->struct_size==sizeof *p && p->pts==INT64_MIN && p->duration==INT64_MIN && out->struct_size==sizeof *out);
    if (!p->size) { assert(!p->data); return HUITZIL_E_DATA; }
    const uint8_t *data = p->data;
    for (int i=0; i<6; i++) o->out[i] = (float)(i + o->settings);
    out->sample_rate = 48000; out->channels = 3; out->layout = 7; out->data = o->out; out->frames = 2;
    switch (*data) {
    case 1: return HUITZIL_E_DATA;
    case 2: out->data = NULL; break;
    case 3: out->data = (const float *)(const void *)((const char *)o->out + 1); break;
    case 4: out->frames = UINT64_MAX; break;
    case 5: out->channels = 0; break;
    case 6: out->channels = 65537; break;
    case 7: return HUITZIL_E_NOMEM;
    case 8: out->frames = 0; out->data = NULL; break;
    }
    return HUITZIL_OK;
}
static void own_reset(void *decoder) { ((struct own *)decoder)->resets++; }
static void own_close(void *decoder) { ((struct own *)decoder)->closed++; }

static void host_decoder(void) {
    static const uint8_t first = 10, second = 20, refused = 0xff;
    huitzil_audio_codec c = {.struct_size=sizeof c,.name="own",.opaque=&own,.open=own_open,.decode=own_decode,.close=own_close};
    huitzil_audio *a = NULL;
    huitzil_track t = pcm_track();
    huitzil_audio_format f = {.struct_size=sizeof f};
    huitzil_samples s = {.struct_size=sizeof s};

    /* What it does not take goes to the built-in decoders. */
    assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_OK && huitzil_audio_info(a,&f)==HUITZIL_OK && !strcmp(f.codec,"pcm"));
    assert(huitzil_audio_destroy(a)==HUITZIL_OK && !own.open);
    a = NULL;
    c.flags = 2; assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_E_ARG);
    c.flags = 0; c.close = NULL; assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_E_ARG);
    c.close = own_close; c.name = NULL; assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_E_ARG && !a);
    c.name = "own"; c.reset = own_reset;

    t.codec = HUITZIL_CODEC_AAC; t.extradata = &refused; t.extradata_size = 1;
    assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_E_NOMEM && !a);
    t.extradata = &first;
    c.flags = HUITZIL_BUILTIN_FIRST; /* none of them takes AAC */
    assert(huitzil_audio_open(&t,&c,&a)==HUITZIL_OK && own.open==1);
    memset(&c,0,sizeof c); /* copied */
    assert(huitzil_audio_info(a,&f)==HUITZIL_OK && !strcmp(f.codec,"own") && f.sample_rate==8000 && f.channels==2);

    uint8_t command = 0;
    huitzil_packet p = packet(&command,1);
    p.trim_start = 1;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK);
    assert(s.frames==1 && s.cut_start==1 && s.channels==3 && s.sample_rate==48000 && s.layout==7 && s.format_changed);
    assert(s.data!=own.out && s.data[0]==13 && s.data[2]==15);
    p.trim_start = 0;
    for (command=1; command<8; command++) {
        assert(huitzil_audio_decode(a,&p,&s)==(command==7 ? HUITZIL_E_NOMEM : HUITZIL_E_DATA) && !s.frames && !s.data);
    }
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && !s.frames && !s.data && !s.format_changed);

    p.size = 0;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_E_DATA);
    p.size = 1;

    /* New settings in the middle: the old decoder is closed and a new one opened. */
    huitzil_side_data side[2] = {{.struct_size=sizeof *side,.kind=HUITZIL_BLOCK_ADDITIONAL},
                                 {.struct_size=sizeof *side,.kind=HUITZIL_NEW_EXTRADATA,.data=&second,.size=1}};
    p.side_data = side; p.side_data_count = 2; command = 0; own.short_of_memory = 1;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_E_NOMEM && own.closed==1);
    p.side_data = NULL; p.side_data_count = 0; /* the next packet tries again */
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_OK && s.frames==2 && s.data[0]==20 && own.open==2 && own.closed==1);
    p.side_data_count = 2;
    assert(huitzil_audio_decode(a,&p,&s)==HUITZIL_E_ARG);
    assert(huitzil_audio_reset(a)==HUITZIL_OK && own.resets==1);
    assert(huitzil_audio_destroy(a)==HUITZIL_OK && own.closed==2);
}

int main(void) {
    assert(huitzil_has_capability("audio"));
    built_in();
    host_decoder();
}
#endif
