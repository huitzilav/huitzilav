# How servers treat our requests

Collected on 2026-12-22 from public documentation and from our own measurements, and on 2026-12-23 by [testing seven servers](#seven-servers-tested). Silo, a media
server written in Go, is the main target, but the library must work just as well with Jellyfin, Plex or any other server. So nothing here is a reason for a special case. It says what a reader
has to be ready for.

| | Several answers on one HTTP/2 connection | Ends a connection | Also good to know |
|---|---|---|---|
| **Go's own server** (Silo is built with Go 1.27.5) | In turns. Since [1.27](https://go.dev/doc/go1.27) by the priorities of RFC 9218, if the client sends any. The app can switch that off ([proposal](https://github.com/golang/go/issues/75500)). | No limit on requests is [documented](https://pkg.go.dev/net/http). Idle time is up to the app, Silo allows 2 minutes. | At least 100 answers at once. A Silo film is cut off after 3 minutes without progress. HTTP/2 is far slower than HTTP/1.1 at several Gbit/s ([open issue](https://github.com/golang/go/issues/47840)), which films never need. |
| **Caddy** 2.11.9, often in front of Silo and others | In turns of 32 KB, whatever the priority (measured) | [Idle for 5 minutes](https://caddyserver.com/docs/caddyfile/options) | Offers HTTP/3 by default |
| **nginx** | By priority since [1.31.7](https://blog.nginx.org/blog/nginx-1-31-7-native-geoip2-support-http-2-priorities-and-quic-improvements) | After [1,000 requests, an hour, or 75 s idle](https://nginx.org/en/docs/http/ngx_http_core_module.html) | [128 answers at once](https://nginx.org/en/docs/http/ngx_http_v2_module.html). Speed limits count per request. An answer that nobody reads for 60 s is cut off. |
| **Kestrel**, in Jellyfin | Not documented. [HTTP/3 tested](#http3-on-five-servers) | [Idle for 130 s](https://learn.microsoft.com/dotnet/api/microsoft.aspnetcore.server.kestrel.core.kestrelserverlimits) | Cuts off clients that read [too slowly](https://learn.microsoft.com/en-us/aspnet/core/fundamentals/servers/kestrel/options), on HTTP/2 as well |
| **Plex** | Nothing found | Nothing found | Not measured |

On HTTP/1.1 every server answers strictly in order.

## What follows for the reader

- **Don't rely on priorities.** We send them, but what is urgent must also arrive soon from a server that ignores them. In small pieces, 4 MiB after a skip on a far, fast line took 590 ms on
  HTTP/2 and 340 ms on HTTP/1.1, because pieces for later shared the line with the wanted ones. So the reader asks for one long answer ([line-speed.md](line-speed.md)).
- **Few long requests rather than many small ones.** With 1 MiB each, nginx closes the connection after a gigabyte, and every request costs the server work.
- **Never leave an answer unread.** Read it to the end or cancel it.
- **A connection can close between any two requests.** Nobody may notice, and it says nothing about the file.
- **A server may allow only a few connections per client**, and may say so with 403, 429 or 503, or not at all. More connections may only ever be an attempt.

## Seven servers, tested

On 2026-12-23, with own connections, HTTP/1.1 and HTTP/2, everything over HTTPS. The servers ran with their default settings unless it says otherwise.
[testing/servers](../testing/servers/README.md) has the configurations and the programs to run it again.

**Bytes.** Every byte was compared with the file: a film of 92 MB read through, 200 random skips, 10 resumes, and 48 files from 0 bytes to 8 MiB, each with new and with kept
connections. No wrong byte and no failed read on any server.

| Server | What it does | What the reader makes of it |
|---|---|---|
| **nginx** 1.30.9 and 1.31.11 | Sends the first bytes in one TLS record of 16 KB, which is more than a new connection may carry in its first round trip. The ETag is the size and the time in whole seconds. | The file is known one round trip later than with Caddy on HTTP/1.1 (205 instead of 157 ms at 50 ms). With `ssl_buffer_size 4k` it is 155. HAProxy and lighttpd are as late. An MKV shows its first picture at the same time either way, an MP4 with the index at the front about a round trip later. |
| nginx, `keepalive_requests` 10 and 100 | Closes after so many requests | 19 connections for 182 requests with 10. Nothing stops. A skip right then takes 0.4 s instead of 0.1. |
| nginx, `limit_conn` 1, 2, 3 | Counts requests in progress, not connections. On HTTP/2 each stream counts. The rest gets 503 or 429 at once. | Plays without a stop, at most 4 refusals in 14 s. With 1, opening and resuming cost about 0.1 s more, 0.3 before, see below. |
| nginx, `limit_rate` 1 MB/s | Limits each answer | A 25 Mbit/s film plays without a stop, on several connections. Many small requests: 1,175 in 14 s on HTTP/1.1, 661 on HTTP/2. |
| nginx, `proxy_pass` to HTTP/1.1, `sendfile` off | | No difference |
| **Go** 1.27.5, `http.ServeContent` | Sends no ETag, only the time in whole seconds | |
| the same, every answer held back by 0.3 s | | Resume 1.1 s on HTTP/2 and 1.3 s on HTTP/1.1, a skip 0.4 to 0.5 s |
| the same with 1 to 3 s | | Plays on, the longest wait was 1.4 s. Kept connections opened a film 1 s later than new ones, see below. |
| **Apache** 2.4.71 | Ends a connection after 100 requests or 5 s without one. Announces HTTP/2 with `Upgrade` on HTTP/1.1. On HTTP/2 it handled the next request of a connection only when the answer before it was sent. For the first second after a file was written its ETag is weak. For the first minute it takes no date in `If-Range` and sends the whole file with 200. | An MKV resumes 0.12 s later than with Caddy on HTTP/2, an MP4 0.14 s, because the end of the file has to wait for the start. No difference on HTTP/1.1. New files couldn't be read without a strong ETag, see below. |
| **HAProxy** 3.4.9 before the Go server | Ends the old process's connections at a reload | A skip during a reload took 0.3 to 0.9 s, three times of 33 from 1.3 to 2.2 s. That was the server, see below. |
| **lighttpd** 1.4.85 | Ends a connection after 5 s without a request. Remembers size, time and ETag of a file for a second or two, also when the file has changed already. | Within that time a changed file can go unnoticed |
| **Caddy** 2.11.9 | The ETag has the exact time | |

**Speed.** Time in ms on a simulated line with 100 Mbit/s, with new connections: until the first picture when resuming an MKV and an MP4 with the index at the front (medians of three), and
until the first 256 KiB after a skip (median of eight). Without resuming, the first picture of the MKV came after 259 to 267 and 657 to 663 ms everywhere.

| | 50 ms, HTTP/1.1 | 50 ms, HTTP/2 | 130 ms, HTTP/1.1 | 130 ms, HTTP/2 |
|---|---|---|---|---|
| Caddy | 450 / 566 / 128 | 378 / 574 / 136 | 1076 / 1357 / 309 | 938 / 1361 / 206 |
| Go | 457 / 561 / 135 | 378 / 566 / 179 | 1086 / 1352 / 308 | 933 / 1362 / 184 |
| nginx 1.30.9 | 441 / 619 / 131 | 426 / 607 / 129 | 1076 / 1513 / 306 | 1077 / 1491 / 188 |
| nginx 1.31.11 | 442 / 629 / 140 | 427 / 618 / 149 | 1080 / 1498 / 310 | not measured |
| nginx, `proxy_pass` | 434 / 635 / 134 | 377 / 563 / 163 | 1101 / 1502 / 310 | not measured |
| HAProxy | 449 / 635 / 128 | 443 / 612 / 136 | 1079 / 1512 / 306 | not measured |
| lighttpd | 439 / 615 / 139 | 473 / 609 / 161 | 1079 / 1496 / 310 | not measured |
| Apache | 448 / 561 / 139 | 497 / 717 / 159 | 1090 / 1360 / 310 | 1212 / 1616 / 236 |

The three openings of one kind were mostly within 20 ms, for MP4 one of them often 100 ms or more later. Once lighttpd needed 1.5 s instead of 0.47. That didn't come back in 30 resumes on each protocol
(2026-12-24: 0.52 to 0.62 s with new connections, HTTP/1.1 and HTTP/2). Only Apache on HTTP/2 is clearly more than one
round trip behind Caddy. With `ssl_buffer_size 4k` nginx resumes the MP4 as fast as Caddy (1365 and 1362 ms).

**A reload in the middle of a film** (`nginx -s reload` and what the others have for it, once and twice within 0.3 s): no error and no stop on any server, at most two retries. The longest
wait of a read was 82 ms. A skip at that moment needs a new connection and took 0.3 to 0.5 s on most servers, up to 1 s with Go, whose port was closed for a moment.

**HAProxy, reloaded twice within 0.05 s** (looked at again on 2026-12-24). When the second reload comes before the first is done, the new process can't take over the open ports ("Failed to get
the sockets from the old process!" in its log). For 1.2 to 1.3 s it then accepts connections, answers none of them and resets them all at the end. A small test program without the reader, with
a new connection every 50 ms, saw this in 12 of 14 double reloads, and no connection from that time did better. So the reader can't avoid it. Its skips took 1.3 to 1.7 s then, and 0.27 to
0.74 s after a single reload or two with at least 0.15 s between them: the old process closes all connections at once, a new one takes three round trips, and it starts slowly. A skip right at
the reload still gets its answer from the old process, in 0.1 s.

**Closed after a rest.** Twelve seconds without a read on Apache, lighttpd and nginx with 3 s, 80 s on nginx and 55 s on HAProxy with their defaults: no retry. The skip after it took 0.26 to
0.43 s on HTTP/2 and 0.32 to 0.58 s on HTTP/1.1.

**A file that changes while it is open.** Another file in its place, a longer or shorter one, or new content in the same file: the next request notices it and reading fails with
`SourceChanged`. Opened again, the new file comes, all of it. Two exceptions, both not visible to a client:

- nginx and Go can't tell two versions apart if both have the same size and were written in the same second. The reader then mixes them.
- lighttpd can send new content with the old ETag for a second or two.

### What did not work well

All are fixed since, each with a test that failed before.

1. **A file that goes away was asked for all the time on HTTP/1.1.** While the reader waits for it to come back, 30 s, it opened 2,700 connections with 2 ms round trip, and 190 with 50 ms. The
   same happened when the server behind a proxy was gone: HAProxy answered 503 344 times in 11 s. On HTTP/2 it was 15 to 70 requests in 30 s, and 7 in 11 s. A resting connection that asked for
   the missing piece again and was refused asked at once on a new one. Now it waits a second, then twice as long each time (`own::a_missing_file_is_not_asked_for_all_the_time`).
2. **Servers that need over a second for every request** made a kept connection look dead. The reader gave it up after a second and started again on a new one. With 1.5 s, resuming took
   4.6 s with kept connections and 3.7 s with new ones, on HTTP/2 4.5 and 3.5 s. Now the server's own time, known from the last film, comes on top twice
   (`own::a_kept_connection_may_take_as_long_as_a_new_one`).
3. **A file less than a minute old behind Apache.** Apache refuses a date in `If-Range` that long and sends the whole file. The reader took that for another file and failed with
   `SourceChanged`, again and again. This happened when the file was opened in the first second, or when the server has ETags switched off. nginx, Go, Caddy and lighttpd accept the date at
   once. Now a date that young is not sent. Every answer's date is still compared with the first one, so a changed file is noticed all the same (`own::a_new_file_has_not_changed`).
4. **A server that allows one request at a time** refuses the request for the start or for a skip while another one of ours is running, for example the one for the end of the file. The reader
   then waited 0.25 s or more, though its own answer ends much sooner. Opening and resuming took 0.83 instead of 0.55 s on HTTP/2, and up to 1.4 s on HTTP/1.1. Now the next try goes out when
   our own answer has ended, or after a quarter of the pause if we cancelled it (HTTP-D82, `h2::tests::reader::single`). A server that refuses everything gets no more tries than before.
   With 50 ms, 100 Mbit/s and `limit_conn` 1, in ms (32 resumes each on HTTP/2, 72 on HTTP/1.1, about as many refusals as before):

   | | median before | now | slowest tenth before | now | slowest before | now |
   |---|---|---|---|---|---|---|
   | HTTP/2, new connections | 831 | 639 | 892 | 676 | 1060 | 821 |
   | HTTP/2, kept connections | 262 | 273 | 388 | 344 | 520 | 380 |
   | HTTP/1.1, new connections | 525 | 526 | 1441 | 740 | 1505 | 1103 |
   | HTTP/1.1, kept connections | 440 | 446 | 1178 | 1145 | 1868 | 1522 |

## HTTP/3 on five servers

On 2026-12-24, with the cargo feature `http3` and the server known to have HTTP/3 from before. Lines of 5, 25 and 65 ms one way with 100 Mbit/s, without loss and with 0.5 % of the packets lost.
On each: files from 0 bytes to 8 MiB, 60 skips, 16 resumes, films of 25 Mbit/s with a pause, a skip and a reload, and files that change. Files written a second ago on one line.

**No wrong byte, no failed read and no film that stayed on HTTP/2 without a reason.** The one exception is an empty file on Kestrel, see the table. Retries only came from refusals (503) and once from
a restart. The number of connections is about that of HTTP/2 or up to five more (5 instead of 3 for a film, 10 to 31 instead of 8 to 21 while skipping with lost packets).

| Server | What it does over HTTP/3 | What the reader makes of it |
|---|---|---|
| **nginx** 1.30.9 and 1.31.11 | Has at most 64 KiB of each answer under way ([`http3_stream_buffer_size`](https://nginx.org/en/docs/http/ngx_http_v3_module.html)), so one answer brings 64 KiB per round trip: 10 Mbit/s at 50 ms, 4 at 130 | The first picture is there sooner than over HTTP/2, the first MiB takes twice as long, see below. Films play, with 240 to 850 small requests in 10 s instead of about 30. |
| nginx, `http3_stream_buffer_size 1m` | | As good as the others. **Worth telling users of nginx.** Without it the reader goes back to HTTP/2 after two films, and in a playlist within a segment ([http3.md](http3.md#nginx-as-it-comes)). |
| nginx, a reload | New connections, and some that were made just then, get no answer for a while, with one worker process as well. Others have [reported](https://mailman.nginx.org/pipermail/nginx-devel/2024-February/5OKY5MGWZPL6F4WAAPC77NTMNEV6I3YI.html) lost QUIC connections at a reload. | A film goes on, often with some connections over HTTP/2. A skip right then takes 0.7 to 1.9 s, over HTTP/2 less than 0.1 s (6 each, 25 ms). |
| nginx, `keepalive_requests 10` | Says goodbye after ten requests and doesn't answer the rest | A film of 25 Mbit/s doesn't play: 18 MiB in 10 s, since ten small answers are soon used up. With a buffer of 1m it does. 61 MiB over HTTP/2. |
| nginx, `limit_conn` 1 | Counts each request, as over HTTP/2 | The same: 13 MiB in 10 s, because one answer is too slow. With 1m or over HTTP/2 61 MiB. |
| nginx, `limit_rate` 1 MB/s, `keepalive_timeout` 3 s, `proxy_pass` | | No difference to HTTP/2 or to nginx without them |
| **HAProxy** 3.4.9 before the Go server | Finishes what it has begun at a reload, then closes | A skip at a reload takes 0.08 s (25 ms) |
| **Caddy** 2.11.9 | At a reload it refuses new requests and names the first one it leaves out. When it ends, it waits up to 30 s for clients that are gone. | A skip at a reload takes 0.3 to 0.4 s, as over HTTP/2 |
| **Kestrel** in .NET 10 with `libmsquic` 2.6.5 | Answers an empty file with 416, on every protocol. Announces its end with a GOAWAY whose number belongs to no request. | An empty file fails with `RangeNotSatisfiable`. The GOAWAY ended the connection with the answers on it, fixed (HTTP-D88). After a restart a skip takes 0.8 to 2.4 s, over HTTP/2 up to 1.7. |

Jellyfin uses Kestrel, but wasn't tested itself.

**Speed.** Times in ms as in the [table above](#seven-servers-tested), HTTP/2 / HTTP/3, in turns, new connections. Medians of six, 16 for skips.

| 50 ms round trip | First picture, MKV | Resume, MKV | the same, 1 MiB | Resume, MP4 | 256 KiB after a skip |
|---|---|---|---|---|---|
| Caddy | 266 / **180** | 368 / **244** | 514 / **408** | 568 / **456** | **116** / 154 |
| HAProxy | 263 / 270 | 440 / **306** | 544 / 520 | 614 / **517** | 160 / **82** |
| Kestrel | 263 / **234** | 366 / **278** | 510 / **456** | 542 / **496** | 138 / 156 |
| nginx 1.30.9 | 262 / **228** | 380 / **334** | **522** / 1132 | **616** / 730 | **172** / 256 |
| nginx 1.31.11 | 265 / **226** | 382 / **333** | **524** / 1131 | **611** / 734 | **130** / 232 |
| nginx 1.30.9 with 1m | 264 / **227** | **380** / 418 | 510 / 552 | 613 / **532** | 138 / 124 |

| 130 ms round trip | First picture, MKV | Resume, MKV | the same, 1 MiB | Resume, MP4 | 256 KiB after a skip |
|---|---|---|---|---|---|
| Caddy | 662 / **444** | 925 / **602** | 1222 / **968** | 1365 / **1154** | **204** / 330 |
| HAProxy | 664 / 644 | 1080 / **735** | 1265 / 1248 | 1494 / **1286** | **197** / 376 |
| Kestrel | 663 / **574** | 931 / **701** | 1292 / **1126** | 1336 / **1139** | **202** / 246 |
| nginx 1.30.9 | 666 / **560** | 937 / **829** | **1240** / 2876 | **1486** / 1792 | **185** / 442 |
| nginx 1.31.11 | 665 / **558** | 936 / **828** | **1234** / 2862 | **1498** / 1794 | **180** / 475 |
| nginx 1.30.9 with 1m | 664 / **561** | 940 / 982 | 1243 / 1280 | 1490 / **1215** | 180 / **159** |

"The same, 1 MiB" has two medians of three openings each. In bold: more than 5 % and 20 ms better.

- **Opening and resuming are quicker over HTTP/3**, a resume by 10 to 35 % until the first picture, on every server but nginx with 1m.
- **In a playlist Kestrel keeps one answer waiting for another over HTTP/3.** Megabytes of a segment go before the sound that is asked for beside it (HLS-D52), and when there is no more room for the next segment, the
  one that is needed nearly stops. With a film of 19 Mbit/s the first skip took 2.5 to 3.1 s until picture and sound were there, or the picture then stood still for 2.6 to 5.4 s. Since 2027-01-01 the reader notices
  both and goes on over HTTP/2 there (HTTP-D120, HTTP-D121). The first skip then takes 0.6 s and later ones 0.3 s, and nothing stands still (40 ms, 100 Mbit/s). Caddy, HAProxy and nginx have neither problem.
- **After a skip on a clean line HTTP/3 is often slower.** With Caddy and 130 ms the first byte took 310 ms instead of 170. The cause was not looked for.
- **With lost packets, a resume on kept connections is often slower than on new ones**, over HTTP/2 as well (Caddy, 25 ms, 0.5 %, median: 1.2 s against 0.4 over HTTP/3, 2.5 against 0.8 over
  HTTP/2). That fits a server that slows down after a loss and stays slow on that connection.
- **With lost packets a few connections of a film came over TCP** (up to a sixth of the bytes while skipping). That is the race of HTTP-D85: when a packet of the QUIC handshake is lost, TCP is there
  first.
