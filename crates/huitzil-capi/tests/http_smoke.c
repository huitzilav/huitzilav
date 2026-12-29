/* SPDX-License-Identifier: MPL-2.0 */
#include "huitzil.h"
#undef NDEBUG
#include <assert.h>
#include <stddef.h>

#if UINTPTR_MAX == UINT64_MAX
#define LAYOUT(T,S,F,O,R) _Static_assert(sizeof(T)==S && offsetof(T,struct_size)==0 && offsetof(T,F)==O && offsetof(T,reserved)==R, #T)
_Static_assert(sizeof(huitzil_header)==16 && offsetof(huitzil_header,value)==8,"header");
_Static_assert(sizeof(huitzil_bytes)==16 && offsetof(huitzil_bytes,size)==8,"bytes");
LAYOUT(huitzil_client_config,80,accept_certificate,32,48);
LAYOUT(huitzil_http_request,112,login,72,80);
LAYOUT(huitzil_http_info,144,download_us,88,96);
#endif

#if !EXPECT_HTTP
int main(void) {
    assert(!huitzil_has_capability("http") && !huitzil_has_capability("http2") && !huitzil_has_capability("http3"));
    assert(huitzil_client_open(NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_client_network_changed(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_client_destroy(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_start(NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_wait(NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_set_headers(NULL,NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_set_buffer(NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_get_info(NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_close(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_destroy(NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_open_http(NULL,NULL,NULL,NULL)==HUITZIL_E_UNSUPPORTED);
    assert(huitzil_http_read_at(NULL,0,NULL,0)==HUITZIL_E_UNSUPPORTED);
    assert(!huitzil_http_resident(NULL,0,1));
    huitzil_http_hint(NULL,NULL);
}
#else
static huitzil_client *client(void) {
    huitzil_client *c=NULL;
    huitzil_client_config cfg={.struct_size=4};
    assert(huitzil_client_open(NULL,NULL)==HUITZIL_E_ARG);
    assert(huitzil_client_open(&cfg,&c)==HUITZIL_E_ARG);
    cfg.struct_size=sizeof cfg;
    cfg.flags=4;
    assert(huitzil_client_open(&cfg,&c)==HUITZIL_E_ARG);
    cfg.flags=HUITZIL_NO_HTTP2|HUITZIL_NO_HTTP3;
    cfg.root_count=1;
    assert(huitzil_client_open(&cfg,&c)==HUITZIL_E_ARG);
    huitzil_bytes b={NULL,1};
    cfg.roots=&b;
    assert(huitzil_client_open(&cfg,&c)==HUITZIL_E_ARG);
    cfg.root_count=UINT64_MAX;
    assert(huitzil_client_open(&cfg,&c)==HUITZIL_E_ARG && !c);
    cfg.roots=NULL;
    cfg.root_count=0;
    assert(huitzil_client_open(&cfg,&c)==0);
    assert(huitzil_client_network_changed(NULL)==HUITZIL_E_ARG);
    assert(huitzil_client_network_changed(c)==0);
    assert(huitzil_client_destroy(c)==0 && huitzil_client_destroy(NULL)==0);
    assert(huitzil_client_open(NULL,&c)==0);
    return c;
}

static huitzil_http *start(huitzil_client *c, const char *url) {
    huitzil_http *h=NULL;
    huitzil_http_request req={.struct_size=4,.url=url};
    assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    req.struct_size=sizeof req;
    assert(huitzil_http_start(NULL,&req,&h)==HUITZIL_E_ARG);
    assert(huitzil_http_start(c,NULL,&h)==HUITZIL_E_ARG);
    assert(huitzil_http_start(c,&req,NULL)==HUITZIL_E_ARG);
    req.flags=2;
    assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    req.flags=0;
    const char *urls[]={NULL,"","ftp://invalid/","http:///file","https://","\xff"};
    for (size_t i=0;i<sizeof urls/sizeof *urls;i++) {
        req.url=urls[i];
        assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    }
    req.url=url;
    req.proxy="\xff";
    assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    req.proxy=NULL;
    req.header_count=1;
    assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    huitzil_header invalid[]={{NULL,"a"},{"A",NULL},{"a b","c"},{"x","a\nb"},{"x","\xff"},{"\xff","x"}};
    for (size_t i=0;i<sizeof invalid/sizeof *invalid;i++) {
        req.headers=&invalid[i];
        assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG);
    }
    req.header_count=UINT64_MAX;
    assert(huitzil_http_start(c,&req,&h)==HUITZIL_E_ARG && !h);
    req.headers=NULL;
    req.header_count=0;
    assert(huitzil_http_start(c,&req,&h)==0);
    return h;
}

int main(int argc,char **argv) {
    assert(argc==2 && huitzil_has_capability("http") && huitzil_has_capability("http2"));
    assert(huitzil_has_capability("http3")==EXPECT_HTTP3);
    huitzil_client *c=client();
    huitzil_http *h=start(c,argv[1]);
    huitzil_http_info i={.struct_size=4};
    assert(huitzil_http_wait(NULL,0)==HUITZIL_E_ARG);
    assert(huitzil_http_get_info(h,&i)==HUITZIL_E_ARG);
    i.struct_size=sizeof i;
    assert(huitzil_http_get_info(NULL,&i)==HUITZIL_E_ARG);
    assert(huitzil_http_get_info(h,NULL)==HUITZIL_E_ARG);
    assert(huitzil_http_set_buffer(NULL,1)==HUITZIL_E_ARG);
    assert(huitzil_http_set_buffer(h,UINT64_MAX)==0 && huitzil_http_set_buffer(h,0)==0);
    assert(huitzil_http_set_headers(NULL,NULL,0)==HUITZIL_E_ARG);
    assert(huitzil_http_set_headers(h,NULL,1)==HUITZIL_E_ARG);
    assert(huitzil_http_set_headers(h,&(huitzil_header){"bad name","x"},1)==HUITZIL_E_ARG);
    assert(huitzil_http_set_headers(h,NULL,0)==0);
    assert(huitzil_http_wait(h,15000)==0 && huitzil_http_get_info(h,&i)==0);
    assert(i.state==HUITZIL_HTTP_READY && !i.error && i.size && i.size!=UINT64_MAX && i.requests);
    uint8_t b;
    huitzil_io io={.struct_size=sizeof io,.opaque=h,.read_at=huitzil_http_read_at,
                   .resident=huitzil_http_resident,.hint=huitzil_http_hint};
    assert(io.read_at(NULL,0,&b,1)==HUITZIL_E_ARG);
    assert(io.read_at(h,0,NULL,1)==HUITZIL_E_ARG);
    assert(io.read_at(h,0,&b,UINT64_MAX)==HUITZIL_E_ARG);
    assert(io.read_at(h,0,&b,0)==HUITZIL_E_ARG);
    assert(huitzil_http_get_info(h,&i)==0 && i.state==HUITZIL_HTTP_READY);
    assert(i.error==HUITZIL_HTTP_BAD_REQUEST && !i.http_status);
    assert(io.read_at(h,i.size,&b,1)==0);
    assert(huitzil_http_get_info(h,&i)==0 && !i.error);
    assert(io.read_at(h,0,&b,1)==1 && b==0x1a && io.resident(h,0,1));
    io.hint(h,NULL);
    io.hint(h,&(huitzil_hint){.struct_size=sizeof(huitzil_hint),.kind=99});
    huitzil_handle *film=NULL;
    assert(huitzil_open_http(NULL,NULL,NULL,&film)==HUITZIL_E_ARG);
    assert(huitzil_open_http(h,NULL,NULL,NULL)==HUITZIL_E_ARG);
    assert(huitzil_open_http(h,&(huitzil_allocator){0},NULL,&film)==HUITZIL_E_ARG);
    assert(huitzil_open_http(h,NULL,&(huitzil_config){0},&film)==HUITZIL_E_ARG);
    huitzil_config config={.struct_size=sizeof config,.flags=HUITZIL_START_HINT};
    assert(huitzil_open_http(h,NULL,&config,&film)==0);
    huitzil_packet p={.struct_size=sizeof p};
    int status, count=0;
    while ((status=huitzil_read_packet(film,&p))==0) {
        count++;
        assert(huitzil_packet_free(film,&p)==0);
    }
    assert(status==HUITZIL_END && count>0);
    assert(huitzil_destroy(film)==0);
    assert(huitzil_http_close(NULL)==HUITZIL_E_ARG);
    assert(huitzil_http_close(h)==0 && huitzil_http_wait(h,0)==HUITZIL_E_ABORTED);
    assert(huitzil_http_destroy(h)==0 && huitzil_http_destroy(NULL)==0);
    assert(huitzil_client_destroy(c)==0);
}
#endif
