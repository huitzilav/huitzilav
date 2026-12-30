/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil.h"
#undef NDEBUG
#include <assert.h>
#include <math.h>
#include <stddef.h>
#include <string.h>

#if UINTPTR_MAX == UINT64_MAX
#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
LAYOUT(huitzil_convert_config,56,bass,16,24);
LAYOUT(huitzil_raw_samples,72,data,24,48);
LAYOUT(huitzil_converted,56,data,8,32);
_Static_assert(offsetof(huitzil_raw_samples,planes)==32 && offsetof(huitzil_raw_samples,frames)==40, "raw samples");
_Static_assert(offsetof(huitzil_converted,frames)==16 && offsetof(huitzil_converted,early_ns)==24, "converted");
#endif

#if !EXPECT_CONVERT
int main(void) {
    huitzil_converter *c = NULL;
    huitzil_convert_config config = {.struct_size=sizeof config,.sample_rate=48000,.channels=2};
    assert(!huitzil_has_capability("convert"));
    assert(huitzil_converter_open(&config,&c)==HUITZIL_E_UNSUPPORTED && !c);
    assert(huitzil_converter_run(c,NULL,NULL)==HUITZIL_E_UNSUPPORTED && huitzil_converter_finish(c,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_converter_set_matrix(c,NULL,NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_converter_reset(c)==HUITZIL_E_UNSUPPORTED && huitzil_converter_destroy(c)==HUITZIL_E_UNSUPPORTED);
}
#else
static int near(double a, double b) { return fabs(a-b) < 1e-6; }

static void refused(void) {
    huitzil_converter *c = NULL;
    huitzil_convert_config config = {.struct_size=sizeof config,.sample_rate=48000,.channels=2};
    assert(huitzil_converter_open(NULL,&c)==HUITZIL_E_ARG && huitzil_converter_open(&config,NULL)==HUITZIL_E_ARG);
    config.flags = 2; assert(huitzil_converter_open(&config,&c)==HUITZIL_E_ARG);
    config.flags = 0; config.struct_size--; assert(huitzil_converter_open(&config,&c)==HUITZIL_E_ARG);
    config.struct_size++; config.channels = 65538; assert(huitzil_converter_open(&config,&c)==HUITZIL_E_UNSUPPORTED);
    config.channels = 2; config.sample_rate = 0; assert(huitzil_converter_open(&config,&c)==HUITZIL_E_UNSUPPORTED);
    config.sample_rate = 48000; config.bass = NAN; assert(huitzil_converter_open(&config,&c)==HUITZIL_E_UNSUPPORTED && !c);
    assert(huitzil_converter_reset(NULL)==HUITZIL_E_ARG && huitzil_converter_destroy(NULL)==HUITZIL_OK);

    config.bass = 0;
    assert(huitzil_converter_open(&config,&c)==HUITZIL_OK && c);
    const float one[2] = {0.5f,-0.5f};
    huitzil_raw_samples in = {.struct_size=sizeof in,.sample_rate=48000,.channels=2,.form=HUITZIL_F32,.data=one,.frames=1};
    huitzil_converted out = {.struct_size=sizeof out};
    assert(huitzil_converter_run(c,&in,NULL)==HUITZIL_E_ARG && huitzil_converter_run(NULL,&in,&out)==HUITZIL_E_ARG);
    assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && out.frames==1 && out.data && out.channels==2);
    /* After every error the samples of the call before are gone. */
#define REFUSED(field,value,status) do { huitzil_raw_samples bad = in; bad.field = value; \
        assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && out.frames==1); \
        assert(huitzil_converter_run(c,&bad,&out)==status && !out.frames && !out.data); } while (0)
    REFUSED(form,0,HUITZIL_E_UNSUPPORTED);
    REFUSED(form,6,HUITZIL_E_UNSUPPORTED);
    REFUSED(channels,0,HUITZIL_E_UNSUPPORTED);
    REFUSED(channels,9,HUITZIL_E_UNSUPPORTED);
    REFUSED(channels,65538,HUITZIL_E_UNSUPPORTED);
    REFUSED(sample_rate,0,HUITZIL_E_UNSUPPORTED);
    REFUSED(data,NULL,HUITZIL_E_ARG);
    REFUSED(data,(const char *)one+1,HUITZIL_E_ARG);
    REFUSED(frames,UINT64_MAX,HUITZIL_E_ARG);
    REFUSED(frames,UINT64_MAX/8,HUITZIL_E_ARG);
    REFUSED(struct_size,8,HUITZIL_E_ARG);
    const void *planes[9] = {one,NULL};
    REFUSED(planes,planes,HUITZIL_E_ARG);
    huitzil_raw_samples many = in; many.planes = planes; many.channels = 9;
    assert(huitzil_converter_run(c,&many,&out)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_converter_set_matrix(c,&in,one,2)==HUITZIL_E_ARG && huitzil_converter_set_matrix(c,&in,NULL,4)==HUITZIL_E_ARG);
    assert(huitzil_converter_destroy(c)==HUITZIL_OK);
}

/* One frame of 5.1 in every form, both ways, to stereo at full level. */
static void forms(void) {
    huitzil_convert_config config = {.struct_size=sizeof config,.sample_rate=48000,.channels=2,.bass=0.5f,.flags=HUITZIL_MAY_EXCEED};
    huitzil_converter *c = NULL;
    assert(huitzil_converter_open(&config,&c)==HUITZIL_OK);
    static const uint8_t u8[6] = {192,64,128,160,128,128};
    static const int16_t s16[6] = {16384,-16384,0,8192,0,0};
    static const int32_t s32[6] = {1<<30,-(1<<30),0,1<<29,0,0};
    static const float f32[6] = {0.5f,-0.5f,0,0.25f,0,0};
    static const double f64[6] = {0.5,-0.5,0,0.25,0,0};
    const void *all[5] = {u8,s16,s32,f32,f64};
    const size_t size[5] = {1,2,4,4,8};
    for (uint32_t form = HUITZIL_U8; form <= HUITZIL_F64; form++) {
        const char *samples = all[form-1];
        const void *planes[6];
        for (int i = 0; i < 6; i++) planes[i] = samples+i*size[form-1];
        for (int separate = 0; separate < 2; separate++) {
            huitzil_raw_samples in = {.struct_size=sizeof in,.sample_rate=48000,.channels=6,.form=form,.frames=1};
            if (separate) in.planes = planes; else in.data = samples;
            huitzil_converted out = {.struct_size=sizeof out};
            assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && out.frames==1 && !out.early_ns);
            assert(near(out.data[0],0.625) && near(out.data[1],-0.375));
        }
    }
    /* The app's own factors: left and right the other way round. */
    huitzil_raw_samples from = {.struct_size=sizeof from,.sample_rate=48000,.channels=6};
    const float swap[12] = {0,1,0,0,0,0, 1,0,0,0,0,0};
    assert(huitzil_converter_set_matrix(c,&from,swap,12)==HUITZIL_OK && huitzil_converter_reset(c)==HUITZIL_OK);
    from.form = HUITZIL_F32; from.data = f32; from.frames = 1;
    huitzil_converted out = {.struct_size=sizeof out};
    assert(huitzil_converter_run(c,&from,&out)==HUITZIL_OK && out.data[0]==-0.5f && out.data[1]==0.5f);
    assert(huitzil_converter_destroy(c)==HUITZIL_OK);
}

/* The mask counts, on both sides: the third channel out of 4.0 with a back centre is the centre, the fourth the back. */
static void speakers(void) {
    huitzil_convert_config config = {.struct_size=sizeof config,.sample_rate=48000,.channels=4,.layout=0x107,.flags=HUITZIL_MAY_EXCEED};
    huitzil_converter *c = NULL;
    assert(huitzil_converter_open(&config,&c)==HUITZIL_OK);
    static const float back[4] = {0,0,0,0.5f};
    huitzil_raw_samples in = {.struct_size=sizeof in,.sample_rate=48000,.channels=4,.layout=0x107,.form=HUITZIL_F32,.data=back,.frames=1};
    huitzil_converted out = {.struct_size=sizeof out};
    assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && out.data[2]==0 && out.data[3]==0.5f);
    in.layout = 0; /* a pair at the back */
    assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && out.data[2]==0 && near(out.data[3],0.35355339));
    assert(huitzil_converter_destroy(c)==HUITZIL_OK);
}

/* A second of a tone at 44.1 kHz in packets: as long at 48 kHz, and every packet knows its time. */
static void rate(void) {
    huitzil_convert_config config = {.struct_size=sizeof config,.sample_rate=48000,.channels=1};
    huitzil_converter *c = NULL;
    assert(huitzil_converter_open(&config,&c)==HUITZIL_OK);
    const double turn = 2*3.14159265358979323846*1000;
    uint64_t given = 0;
    for (int at = 0; ; at += 441) {
        float packet[441];
        for (int i = 0; i < 441; i++) packet[i] = (float)(0.5*sin(turn*(at+i)/44100));
        huitzil_raw_samples in = {.struct_size=sizeof in,.sample_rate=44100,.channels=1,.form=HUITZIL_F32,.data=packet,.frames=441};
        huitzil_converted out = {.struct_size=sizeof out};
        int last = at == 44100;
        assert((last ? huitzil_converter_finish(c,&out) : huitzil_converter_run(c,&in,&out))==HUITZIL_OK);
        if (out.frames) assert(fabs(at/44100. - out.early_ns*1e-9 - given/48000.) < 1e-8);
        for (uint64_t i = 0; i < out.frames; i++, given++)
            if (given > 1000 && given < 47000) assert(fabs(out.data[i]-0.5*sin(turn*given/48000)) < 1e-5);
        if (last) break;
    }
    assert(given==48000);
    huitzil_converted out = {.struct_size=sizeof out};
    assert(huitzil_converter_finish(c,&out)==HUITZIL_OK && !out.frames && !out.data);
    /* After a seek nothing of the old sound is left. */
    static const float some[2000];
    huitzil_raw_samples in = {.struct_size=sizeof in,.sample_rate=44100,.channels=1,.form=HUITZIL_F32,.data=some,.frames=2000};
    assert(huitzil_converter_run(c,&in,&out)==HUITZIL_OK && huitzil_converter_reset(c)==HUITZIL_OK);
    assert(huitzil_converter_finish(c,&out)==HUITZIL_OK && !out.frames);
    assert(huitzil_converter_destroy(c)==HUITZIL_OK);
}

int main(void) {
    assert(huitzil_has_capability("convert"));
    refused();
    forms();
    speakers();
    rate();
}
#endif
