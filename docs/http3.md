# HTTP/3 in the file reader (HTTP-D72)

Status: built in, off by default. The cargo feature `http3` has to be built in and `HttpConfig::http3` has to be set. It uses the planner of [HTTP/2](http2.md). It was measured on
[simulated lines](#results-on-simulated-lines), on [a real server](#finished-version-against-http2), with [five web servers](servers.md#http3-on-five-servers) and on
[an Xbox](http3-windows.md#measured-on-the-console). What is not covered is under [Open](#open).

## What it brings

HTTP/3 runs over QUIC, which uses UDP packets instead of TCP. The requests stay the same.

- **A lost packet only holds up its own answer.** On HTTP/2 everything behind it on the same connection waits, also the first bytes after a skip. That is why the reader needs a second
  connection in reserve there.
- **Connecting takes one round trip less**, because QUIC does the TLS handshake at the same time.
- **A skip gets rid of old data sooner.** On TCP, up to a few hundred KB wait in the server's system and can't be taken back. A QUIC server keeps them in its own hands and stops at once.
- **The reader sees more.** The library knows the round trip all the time. A full line may show without asking another connection.

What it does not bring: the server decides how fast it sends, and after a lost packet it slows down as on TCP. So several connections can still be faster than one, and the
[speed rules](line-speed.md) stay as they are.

## Which servers have it

Caddy [offers it by default](https://caddyserver.com/docs/caddyfile/options#protocols). Cloudflare has [a switch for it](https://developers.cloudflare.com/speed/optimization/protocol/http3/) on
every plan. nginx needs [a build with that module](https://nginx.org/en/docs/http/ngx_http_v3_module.html) and a setting. For a server in a container the UDP port has to be opened as well,
which many will not have done.

## Parts

| Part | Choice | Why |
|---|---|---|
| QUIC | `quinn-proto` (MIT or Apache-2.0) with `rustls` and `ring` | It does no I/O and has no clock, so it fits our own threads and sockets. We use the same TLS already. The amount under way can be changed while the connection is open, which the speed rules need. |
| not `quinn` | | It wants to start tasks in an async runtime. We have none. |
| HTTP/3 on top | `h3` (MIT, from the makers of `h2`), with our own connection to `quinn-proto`, about 14 small functions | It starts no tasks. But it calls itself very experimental, and there were three releases in two years. So it stays behind our own interface and can be replaced. |
| or our own, not built | About 500 lines: requests without header compression, reading compressed answers | Only if `h3` gets in the way. |
| UDP | `quinn-udp` (MIT or Apache-2.0) on Linux and Android, the plain socket from the standard library on Windows | `quinn-udp` takes many packets per call, but on Windows it needs a function (`WSARecvMsg`) that could have been missing in an Xbox app (it is there), and it has no way around that. |

The session interface of `src/h2/` (send a request, receive through callbacks, cancel, ping, set the window) has a second implementation. Planner, checks, login, retries and statistics
don't notice the difference.

## Rules

- **Setting `HttpConfig::http3`**, off by default. Needs `http2`. Only over https, never through a proxy.
- **Finding out:** a server says so in the `Alt-Svc` header of a normal answer. Only the same host name counts, on the port it names, and its certificate is checked as usual. The
  client remembers this for as long as the server allows, but no longer than 30 days, for up to 64 servers. The app can save it (HTTP-D84).
- **The first film** runs over HTTP/2 or HTTP/1.1. If the server offers HTTP/3, a quiet handshake next to it shows whether UDP gets through at all. Nobody waits for that.
- **Later films** start with HTTP/3, and with TCP a little later. Whoever is ready first gets the film. The same race replaces a connection that dies during a film (HTTP-D85).
- **Each connection has its own protocol**, and a film can use both kinds (HTTP-D83).
- **UDP that doesn't get through** is common, in offices and hotels for example. After a failure the server gets no more attempts for an hour, then a day (HTTP-D84).
- **Slower than before?** Some networks slow UDP down. The client remembers the speed for each server and protocol, and goes back to HTTP/2 where HTTP/3 brings clearly less
  (HTTP-D86).
- **Another network:** the app can say that the network has changed (HTTP-D84). A film under way isn't told, it notices after about a second (HTTP-D70).
- No data before the handshake is complete (0-RTT). It would save another round trip on known servers, but the login would be sent in a form that can be replayed.

The marks, written down before the work:

- **Nothing gets worse without HTTP/3.** Tests of HTTP/1.1 and HTTP/2 run unchanged in the same build. With the setting off, not one UDP packet leaves.
- **Where UDP is blocked,** the first film after that costs at most the head start (250 ms), and the following ones nothing.
- **Where UDP dies during a film,** the film goes on over TCP as fast as after a dead TCP connection.
- **On a real server** opening and resuming are not slower than HTTP/2 in any median, and quicker in at least one of them. No opening takes over 2 s for the first MiB if HTTP/2 has none.
- **On the Xbox** no stall that HTTP/2 doesn't have, and the processor time while playing stays below 0.05 cores.

## Results of the trial

Measured on 2026-12-23 with a trial version: `quinn-proto` 0.11.19 and `h3` 0.0.9 behind the session interface of HTTP/2, with the speed rules of that day. The server was Caddy 2.11.9
behind simulated lines with real sockets, three runs each. The lines are those of [line-speed.md](line-speed.md).

Median times after a skip in ms, for the first byte / 256 KiB / 1 MiB / 4 MiB. In brackets: opening the film.

| Line | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| E: 10 ms, 100 Mbit/s | 22/38/106/370 [49] | 36/75/179/446 [61] | 29/54/122/399 [43] |
| A: 50 ms, 100 Mbit/s | 72/101/166/430 [164] | 96/118/182/446 [264] | 79/102/171/453 [113] |
| I: 50 ms, 20 Mbit/s | 112/249/585/1913 [167] | 146/256/587/1907 [269] | 134/244/580/1918 [116] |
| C: 130 ms, 300 Mbit/s | 137/201/268/460 [401] | 173/180/259/440 [668] | 139/154/189/356 [282] |
| J: like C, the server slows down after a pause | 262/393/393/490 [401] | 150/156/214/439 [402] | 138/150/184/316 [275] |
| F: like A, 0.02 % of the packets lost | 74/120/198/479 [162] | 126/231/275/538 [172] | 69/108/192/462 [123] |
| G: 0.2 % | 146/264/388/916 [166] | 140/304/421/874 [175] | 84/150/259/670 [119] |
| H: 1 % | 250/497/864/2192 [166] | 321/752/1144/2192 [234] | 115/268/539/1396 [120] |

- **With 0.2 and 1 % lost packets, skips take a quarter to two thirds less time.** With 0.02 % they are as quick as on HTTP/1.1, and on clean lines about as quick as the better of the two.
- **Opening is quicker on every line**, by up to 0.4 s against HTTP/2.
- **Films** of 25 s on lines with lost packets (0.02 to 0.5 %) and with a rising delay stood still for 0.5 s at most. That is no better than the other two, which stand still for just as little by now.
- **The price is processor time**: 2.7 to 3.8 s for a run of skips, against 0.8 to 1.3 s (HTTP/1.1) and 0.6 to 1.0 s (HTTP/2). Films 4.7 to 7.4 s against 1.0 to 2.7 s. The trial makes one system call for
  each packet, and every packet is decrypted on its own.
- The test program got 352 KiB larger.

**On a real line** the gain after a skip is larger. A real server 136 ms away speaks HTTP/3 when it is addressed directly (the CDN in front of it only speaks HTTP/1.1). Four runs with six
skips each, in turns with HTTP/2 from the same source:

| | HTTP/2 | HTTP/3 |
|---|---|---|
| Opening the film | 427 | 456 |
| After a skip | 358/366/410/590 | 156/176/222/364 |
| The slowest tenth of the skips, 256 KiB and 4 MiB | 553, 912 | 194, 746 |

After a skip the first byte takes hardly longer than one round trip. On HTTP/2 most of a window of old data still comes first, because it already waits in the server's system. No connection failed.

## Results on simulated lines

Measured on 2026-12-24 with everything up to HTTP-D88. The server was Caddy 2.11.9 behind simulated lines with real sockets, 100 Mbit/s unless the table says otherwise. The delay is one way, so a
round trip takes twice as long. Every opening uses new connections, and HTTP/3 is known from before. The runs with 65 and 100 ms shared the computer with other jobs, those with 13 ms had it
to themselves.

**Opening and resuming**, in ms, HTTP/1.1 / HTTP/2 / HTTP/3, until the first 164 KB and the first MiB are there. Medians of 6:

| Line | Start | Start, first MiB | Resume | Resume, first MiB |
|---|---|---|---|---|
| 13 ms | 171 / 172 / **122** | 268 / 273 / **216** | 238 / 221 / **134** | 322 / 300 / **222** |
| 13 ms, 0.1 % | 174 / 174 / **129** | 274 / 284 / **224** | 238 / 223 / **142** | 337 / 309 / **234** |
| 13 ms, 1 % | 198 / 211 / **134** | 872 / 949 / **316** | 291 / 298 / **142** | 1122 / 1188 / **288** |
| 65 ms | 830 / 820 / **590** | 1218 / 1218 / **934** | 1082 / 1066 / **653** | 1313 / 1278 / **942** |
| 65 ms, 0.1 % | 833 / 816 / **585** | 1290 / 1286 / **972** | 1004 / 1026 / **656** | 1338 / 1285 / **946** |
| 65 ms, 1 % | 807 / 922 / **708** | 1669 / 2914 / 2458 | 1386 / 1378 / **749** | 4126 / 3204 / **1650** |
| 65 ms, 25 Mbit/s | 816 / 826 / **580** | 1276 / 1276 / **986** | 998 / 1061 / **650** | 1358 / 1374 / **1020** |
| 100 ms | 1254 / 1256 / **874** | 1852 / 1861 / **1402** | 1443 / 1626 / **982** | 1868 / 1868 / **1423** |
| 100 ms, 0.1 % | 1238 / 1225 / **874** | 1838 / 1849 / **1496** | 1529 / 1632 / **982** | 1866 / 2037 / **1424** |
| 100 ms, 1 % | 1409 / 1410 / **1012** | 4314 / 4136 / **3961** | 1814 / 1814 / **1170** | 4416 / 5334 / **2573** |

**After a skip**, first byte / 256 KiB / 1 MiB / 4 MiB in ms, medians of 10 skips:

| Line | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| 13 ms | 28/55/122/386 | 38/58/124/388 | 44/64/132/400 |
| 13 ms, 0.1 % | 29/123/208/498 | 76/167/250/482 | 40/64/134/408 |
| 13 ms, 1 % | 28/252/480/1152 | 158/353/478/1277 | 34/106/204/501 |
| 65 ms | 143/171/238/502 | 156/184/250/514 | 135/166/236/531 |
| 65 ms, 0.1 % | 262/387/627/1412 | 215/518/748/1200 | 135/196/350/654 |
| 65 ms, 1 % | 403/1204/2066/5160 | 828/1494/2343/5217 | 140/492/806/2307 |
| 65 ms, 25 Mbit/s | 218/360/626/1685 | 311/388/652/1712 | 312/398/665/1731 |
| 100 ms | 212/273/363/752 | 204/230/304/698 | 217/280/348/616 |
| 100 ms, 0.1 % | 377/712/1070/1830 | 592/898/1246/1833 | 208/322/472/931 |
| 100 ms, 1 % | 884/1774/3118/7010 | 1449/2457/3498/7794 | 212/727/1425/3591 |

**Playing 32 Mbit/s for 20 s** (16 at 25 Mbit/s): how long the picture stood still in all, in s, and the processor time of the whole test program in ms per second of playing. One run each:

| Line | HTTP/1.1 | HTTP/2 | HTTP/3 |
|---|---|---|---|
| 13 ms | 0.0, 97 | 0.0, 100 | 0.0, 122 |
| 13 ms, 0.1 % | 0.0, 124 | 0.0, 88 | 0.0, 120 |
| 13 ms, 1 % | 0.0, 108 | 0.0, 166 | 0.0, 296 |
| 65 ms | 0.0, 36 | 0.0, 50 | 0.0, 60 |
| 65 ms, 0.1 % | 0.0, 51 | 0.8, 63 | 0.5, 72 |
| 65 ms, 1 % | 15.0, 16 | 12.6, 28 | 9.9, 84 |
| 65 ms, 25 Mbit/s | 0.0, 39 | 0.0, 38 | 0.0, 36 |
| 100 ms | 0.0, 32 | 0.0, 46 | 0.0, 52 |
| 100 ms, 0.1 % | 1.0, 36 | 1.3, 56 | 0.0, 50 |
| 100 ms, 1 % | 16.6, 10 | 15.3, 16 | 12.1, 78 |

- **Opening is 23 to 36 % quicker than on HTTP/2, and resuming 36 to 52 %**, on every line. It is the round trip that connecting saves, and it stays when packets get lost.
- **After a skip on a line with lost packets the first byte takes one round trip.** HTTP/2 needs 1.6 to 7 times as long, and 4 MiB take 15 to 61 % less time than there.
- **On clean lines skips are level.** With 13 ms the first byte comes 6 ms later than on HTTP/2 and 16 ms later than on HTTP/1.1, and 4 MiB take 3 % longer.
- **One value is worse than on HTTP/1.1**, the first MiB from the start with 65 ms and 1 %. All six took 2.1 to 2.6 s, on HTTP/1.1 four of six about 1.5 s and the slowest 3.5 s. Why isn't known.
- **1 % lost packets on a distant line are too much for this film on every protocol.** How fast data comes is up to the server, which slows down after a lost packet as on TCP. HTTP/3 stands still
  a fifth less.
- **Processor time** is about that of HTTP/2 on clean lines, up to 22 % more. With 1 % lost packets it is two to five times as much
  ([why](#where-the-processor-time-goes-with-lost-packets)).
- **The bytes are right**: 15 runs with skips, films and quick skips over lines with 0, 0.1 and 2 % lost packets, every byte compared with the file.

### What was changed

- **Several packets per system call** on Linux and Android (`recvmmsg`, and packets that the system has joined). At 170 Mbit/s wake-ups fell from 185,000 to 59,000 in 8 s and processor time from 4.4
  to 2.1 s. Packets gather for 1 ms, up to 4 ms on distant lines, but never while the reader waits for the first 256 KiB of an answer.
- **A connection at rest stays for 5 minutes**, as on HTTP/2, with a sign of life every 20 s. Before, it was forgotten after 30 s, and the first byte of a skip after 33 s of rest took 277 instead of
  134 ms.
- Three mistakes that tests brought up: requests went out after the server had said goodbye, timers of the connection counted as a sign of life, and the acknowledgement of an older packet passed as
  the answer to a ping.
- The tests that describe the session and the reader, not HTTP/2 frames, now run against a small HTTP/3 server made from the same crates.

### Why a connection sometimes stays slow

Found on the real server on 2026-12-24: 2 of 12 runs got the first MiB in 3 s instead of 1. The server sent about 25 KB per round trip and only a packet or two more each time. On a simulated line of
65 ms each way the same happens when **one early packet is lost or overtaken**. One answer from Caddy, without the reader, KiB per round trip:

| What happens on the way | KiB in each round trip | First MiB |
|---|---|---|
| Nothing | 36, 76, 153, 286, 486 | 0.8 s |
| The 5th packet is lost | 2, 62, 29, 30, 30, 30, 34, 36 | 3.2 s |
| The 40th is lost | 36, 4, 129, 59, 59, 60, 63, 64 | 2.2 s |
| The 5th comes behind the next 4 | 36, 28, 29, 30, 30, 32, 36, 37 | 3.2 s |
| The 5th comes behind the next 2 | 36, 76, 155, 290, 550 | 0.8 s |
| Each packet takes 0 to 5 ms longer | 36, 76, 149, 260, 500 | 0.8 s |
| All take 15 ms longer after a while | 36, 76, 134, 206, 400 | 0.8 s |
| All take 17 ms longer after a while | 36, 75, 128, 156, 154, 154, 154 | 1.2 s |

- **A lost packet ends the quick start for good** ([RFC 9002, section 7.3](https://www.rfc-editor.org/rfc/rfc9002.html#section-7.3)). The server halves what it sends and adds about a packet per
  round trip. With 100 ms each way it gets from 42 to 55 KiB in ten round trips, which would explain films
  that stay slow for ten seconds.
- **A longer round trip ends it as well**, from about 16 ms on. That is the highest threshold in [RFC 9406](https://www.rfc-editor.org/rfc/rfc9406.html). But the server then stays at 80 to 160 KiB,
  so it doesn't explain 25.
- **Three packets that pass another one look like a loss** (RFC 9002, section 6.1.1), if they are acknowledged first. There our side did contribute: at the start every packet was acknowledged at
  once.
- The time packets gather at the reader (1 to 10 ms) and a window of 1 MiB made next to no difference with 130 ms.

**Changed:** until a connection has brought 1 MiB, a burst of packets is taken and acknowledged together, up to 1/32 of a round trip and between 1 and 4 ms. With one early packet that comes 0.8 ms
late, the first MiB takes 0.9 to 1.0 instead of 1.7 to 2.9 s (medians of 4, three places). The first picture comes 3 to 13 ms later. Skips are the same.

**It was the overtaking.** The same server, 2026-12-24, 136 ms round trip, every opening on new connections, the versions in changing order. The mark, written down before the run, was slow openings
in at most a third as many processes and a median at most 3 % later. Medians in ms, slow is a first MiB after more than 2 s:

| | HTTP/2 | HTTP/3 before | HTTP/3 with the change |
|---|---|---|---|
| MKV, start: slow openings | 0 of 48 | 25 of 48 | **0 of 48** |
| First picture | 446 | 429 | 434 |
| First MiB (slowest) | 1226 (1403) | 2678 (3326) | **1072 (1185)** |
| MP4, resume, repeat: slow openings | 0 of 14 | 3 of 14 | **0 of 14** |
| First picture | 1332 | 1314 | 1027 |
| First MiB (slowest) | 1620 (1758) | 1428 (4429) | **1296 (1463)** |

**What was left of it** (2026-12-24, packet log of 96 openings on the same server): 4 of 96 were still slow, 3 of them in the very first burst. The server sends its first ten full packets at once,
and the last three regularly arrive before the first ones. In most openings the others follow within a millisecond. In the slow ones they came 4 to 10 ms later, when the first three had just been
acknowledged. The fourth was a real loss: a request and its two repeats, on two connections at the same time.

**Changed (HTTP-D87):** nothing is sent until the first burst is complete, or an eighth of a round trip has passed. The data itself goes on at once.

Both versions in turn, 96 openings each, MP4 from the start, the mark written down before the run (no gap in any first burst, at most one opening over 2 s, medians at most 3 % later):

| | Before | With HTTP-D87 |
|---|---|---|
| First bursts acknowledged with a gap | 4 of 238 connections | **0 of 241** |
| First MiB after more than 2 s | 3 of 96 | **0 of 96** |
| First picture, first MiB (medians, ms) | 584, 1108 | 590, 1107 |
| Slowest first MiB | 3002 | **1363** |

**Tried and dropped: more connections at once.** When the speed stopped doubling before the first MiB was here, the reader asked right away whether the line was full, and if not used three
connections. The mark was a first MiB a third sooner after a loss. It came 13 % sooner (2.1 instead of 2.4 s, 6 openings each). Finding out takes a round trip or two and the ping another one, and
new connections start slowly too. Clean lines and skips were not worse.

### Finished version against HTTP/2

The real server, 136 ms round trip, 24 openings of each kind, each on new connections and with HTTP/3 known from before, in turn, 2026-12-24 with HTTP-D87 and D88. The mark was written down before
the run: not slower in any median, quicker in at least one, and no opening over 2 s if HTTP/2 has none. Milliseconds: first picture, first MiB, slowest first MiB.

| | HTTP/2 | HTTP/3 |
|---|---|---|
| MKV, start | 443, 1223, 1462 | **425, 1063**, 1155 |
| MKV, resume | 1089, 1386, 1976 | **950, 1202**, 1267 |
| MP4, start | 960, 1306, 1449 | **580, 1094**, 2377 |
| MP4, resume | 1372, 1646, 2105 | **1071, 1351**, 1462 |
| MP4, start, 96 openings each | 1010, 1356, 1774 | **590, 1106**, 1731 |

HTTP/3 is quicker in all medians. One opening took 2.4 s, where HTTP/2 had none over 2 s. So the last row was added, with a packet log to find the reason. It didn't happen again: none of 96 on
either side took over 2 s, and none of 245 first bursts was acknowledged with a gap.

The version before HTTP-D87 had one opening of about 3 s in each of the two starts.

### What `h3` 0.0.9 gets wrong

Found on 2026-12-24 with the fuzz target `http3_answer`, which plays a server that may send anything. All five are worked around (HTTP-D88), and each part can go when `h3` does it
itself. The last two came up in a review of the code and in a test with Kestrel, the web server of Jellyfin:

| | What happened | Who sends that | Upstream |
|---|---|---|---|
| Empty DATA frame | The answer ended there. When more followed, the whole connection was closed | Allowed at any place. A server or proxy that passes on what it gets can do it | [Issue 372](https://github.com/hyperium/h3/issues/372), open |
| Early answers, such as 103 | Taken for the answer itself, without a body | CDNs that send hints ahead | [Pull request 385](https://github.com/hyperium/h3/pull/385), open |
| A reserved frame after the first request | Cloudflare Workers saw a GET with a body and answered 500 | `h3` sends it unless told not to | [Issue 206](https://github.com/hyperium/h3/issues/206), open |
| The number in a GOAWAY | Not passed on, so requests that the server leaves out waited for their timeout | Any restart of a server | No report found |
| 2^62-1 in a GOAWAY, which is no request's number. The RFC has 2^62-4 there | The connection was closed with the answers on it | Kestrel, each time it is stopped | No report found |

Not worked around: a server that ends an answer without any head makes `h3` close the connection, and with it the other answers. They are asked for again on a new one.

### Where the processor time goes with lost packets

There is no single hot spot. The reader then has eight connections and more, each with two threads, and each brings a packet or two at a time, so there is nothing to gather: about 2.5 wake-ups for
each packet. Passing on only the first 16 KiB without delay instead of 256 made no difference. What could help is one thread and one socket for all connections, about 300 lines. That would also need
a way to wake a thread that waits for a socket, which the standard library doesn't have.

## nginx as it comes

nginx keeps at most 64 KiB of each answer under way (`http3_stream_buffer_size`), so one answer brings 64 KiB per round trip: 10 Mbit/s at 50 ms and 4 at 130. The reader makes up for it with
several answers at a time, but the first MiB after a resume takes twice as long as over HTTP/2, and with a limit on requests a film can stand still ([servers.md](servers.md#http3-on-five-servers)).
Many servers at home stand behind nginx, though HTTP/3 has to be switched on there.

**Solved by going back to HTTP/2 there** (HTTP-D86, 2026-12-24). The rule compared what all connections together brought, and several make up for the limit, so it didn't notice. Now one connection
counts if it was steady before several were tried. On lines with 100 Mbit/s, in Mbit/s:

| Over HTTP/3 | 50 ms | 130 ms | 130 ms, 0.1 % lost |
|---|---|---|---|
| nginx, one connection | 10 | 4 | 2 to 6 |
| HAProxy, one connection (it has at most about 460 KiB of each under way) | 65 to 73 | 24 | 20 to 27 |
| Kestrel | not held back | not held back | not held back in 8 of 10 films, 2 and 14 in the others |
| Over TCP, all of them | 97 | 95 | |

So two films over HTTP/3 are slower than they could be, then a day goes over HTTP/2. A film from a playlist finds it out while it plays ([below](#playlists)). An app that stores what the reader found out keeps that over a restart. HAProxy goes back at 130 ms, where a skip
took 430 instead of 170 ms, and stays at 50 ms. Caddy, Kestrel and the real server stay on HTTP/3. One film is not enough: with lost packets Kestrel looks just as slow now and then.

What else was tried, on 65 ms one way without loss, first MiB from the start / after a resume, and 256 KiB after a skip:

| nginx | Start | Resume | Skip |
|---|---|---|---|
| HTTP/2 | 1.19 s | 1.25 s | 0.19 s |
| HTTP/3 as it was | 2.17 s | 2.82 s | 0.44 s |
| HTTP/3, 64 KiB per request, up to 96 at a time | 1.92 s | 1.32 s | 0.50 s |
| HTTP/3, nginx with `http3_stream_buffer_size 1m` | 1.11 s | 1.25 s | 0.16 s |

- **Many small requests** only help a resume. The start would need more work in the reader, and why skips stay slow wasn't found out.
- **What HTTP/2 costs there:** with 0.1 % lost packets a film of 32 Mbit/s stood still in 3 of 6 runs of 20 s over HTTP/2 and in 1 of 6 over HTTP/3. That missed a mark (no more stops than over HTTP/3).
  The first byte after a skip comes sooner over HTTP/3 (232 against 382 ms), 256 KiB and openings are quicker over HTTP/2, even with 1 %.
- **The better way is up to the server:** `http3_stream_buffer_size 1m`.

### Playlists

There each segment is one answer, so nothing makes up for the limit. A film of 19 Mbit/s in segments of 6 s stood still over HTTP/3, and a comparison after two whole films comes too late. So the parts of a list
measure the line while they load, and go back to HTTP/2 during the film (HTTP-D119, 2026-12-31). nginx as it comes, all pauses in 80 s of film and two skips, medians of 3 runs:

| Line | HTTP/3 before | HTTP/3 allowed now | HTTP/2 |
|---|---|---|---|
| 26 ms, 40 Mbit/s | 0.15 s | 0 | 0 |
| 40 ms, 100 Mbit/s | 3.5 s | 0 | 0 |
| 130 ms, 100 Mbit/s | 10.2 s | 0 | 0 |
| 130 ms, 100 Mbit/s, segments of 2 s at 6 Mbit/s | 1.7 s | 0 | 0 |

- **What it costs:** on a server that isn't known yet, a list begins over HTTP/2. Its first picture with sound then comes as late as over HTTP/2, 80 to 145 ms later than over HTTP/3 on lines with 26 and 40 ms. After
  that the client knows.
- **A skip during the second try**, a minute later, took 1.1 instead of 0.5 s on the line with 130 ms: the connection over HTTP/2 had rested and began slowly.
- **Servers that hold nothing back stay on HTTP/3:** nginx with 1m, Caddy, HAProxy and Kestrel at 26 and 40 ms, in all 48 runs of 80 s (Kestrel has other problems, see below). Caddy at 40 ms left it at the first try in four of six and came back after the minute.
- **Kestrel** sends a list badly over HTTP/3 although each answer alone is fast: the sound beside a segment waits for megabytes of pictures, and a segment that is needed nearly stops while there is no room for the next
  one. The reader notices both and goes on over HTTP/2 (HTTP-D120, HTTP-D121, 2027-01-01). Films in one file stay on HTTP/3, and so do lists with the sound in a playlist of its own, unless the second thing happens.
- **With 0.1 % lost packets** (40 ms, 100 Mbit/s) the film stands still over both, 7 to 14 s in 48 with HTTP/3 allowed and 12 to 19 s over HTTP/2 (medians of 4 runs for each of those servers).

## Skips while the film still loads

What is under way when a skip comes arrives first. The reader let a server have a quarter more under way than needed, because over HTTP/2 it hears of free room late. Over HTTP/3 it hears of it at
once, so the quarter only made a queue. Without it (HTTP-D74, 2026-12-24), skips 100 ms apart, medians of 20 in ms, Caddy:

| Line | First byte before | now |
|---|---|---|
| 26 ms, 100 Mbit/s | 68 | **56** |
| 130 ms, 100 Mbit/s | 313 | **251** |
| 130 ms, 25 Mbit/s | 292 | **254** |
| 130 ms, 0.1 % / 1 % lost | 148 / 144 | 133 / 144 |

In a second run the first line gained as much (70 to 58) and the third a little more (302 to 257). On the second the old version took 186 ms in one process and 303 in the other, the new one about 240 in
both. Openings are the same on clean lines. With lost packets the differences are within chance (36 openings each). The mark of 20 % was missed on the slow line (13 %). HTTP/2 is still quicker at
130 ms (176). Once the buffer is full, both take about one round trip.

## Why it works this way

Sizes are estimates of code without tests.

### 1. How the reader learns that a server has it

| Way | What it takes | Verdict |
|---|---|---|
| **`Alt-Svc`** in an answer ([RFC 7838](https://www.rfc-editor.org/rfc/rfc7838.html)), such as `h3=":443"; ma=2592000` | Reading a header we get anyway, and a memory for each server | **Built.** The first film on a server still opens without HTTP/3 |
| **HTTPS records** in DNS ([RFC 9460](https://www.rfc-editor.org/rfc/rfc9460.html)) | They come before the first connection. But the standard library can't ask for them. So another call on each platform, or our own DNS client, which goes around the system's settings | Not built. Servers at home rarely have such a record |
| Stored by the app | The app can store what the engine found out and hand it back at the next start | **Built**, together with `Alt-Svc` |

The memory holds host, port, until when, and the last handshake time. `ma` counts, but 30 days at most (without it a day, as the RFC says), and `Alt-Svc: clear` deletes the entry. Only the same host name is accepted, with the usual
check of the certificate. When the network changes, entries without `persist=1` go, as the RFC asks.

**A forgotten server costs a whole evening.** The first film then opens over HTTP/2, and those that follow it take over its connections. Until 2026-12-25 every server was forgotten after a day. Two films in
a row on the real server (136 ms), the second with five skips, five runs each in turn:

| | Server not known, HTTP/2 | Known, HTTP/3 |
|---|---|---|
| First film, first MiB from the middle | 1567 ms | **1085 ms** |
| The next film, the same | 347 (up to 994) ms | 356 (up to 369) ms |
| First MiB after a skip in it, median (slowest) | 261 (860) ms | **228 (293) ms** |
| Skips over 400 ms | 9 of 25 | **0 of 25** |

A trial let a film that runs over HTTP/2 change to HTTP/3 while it plays. It was put aside: in a comparison during quiet playback nginx looks quick, because it only holds back larger pieces, and then
some skips took up to eight times as long as over HTTP/2. With the longer memory the case is rare.

### 2. UDP that is blocked or slow

- **A race with a head start.** On a server known for HTTP/3, QUIC starts at once and TCP after one and a half of the last handshake time, at most 250 ms. Whoever is ready first gets the film.
  Compared with a start at the same time, it spares the server a TLS handshake for nearly every film. IPv6 and IPv4 race as with TCP (HTTP-D66).
- **Cost where UDP is blocked:** the head start, once. Then no attempt for an hour, and a day after the next failure. A new network clears that.
- **A CDN can pass on its server's offer without having HTTP/3 itself.** The first film then finds that out beside itself, with one handshake, and costs nothing. Measured on a real CDN that only
  speaks HTTP/1.1 and refuses UDP, 12 rounds of two films, HTTP/3 off and allowed in turn, medians: first film 1,497 and 1,508 ms, second film 336 and 350 ms, 1 MiB after a skip 197 and 206 ms (60 skips
  each). These gaps are within the spread. For the skips the order changed from one half of the rounds to the other.
- **UDP that dies during a film** looks like any lost connection. The rule for silence (HTTP-D70) replaces it after a second and eight round trips, with the same race (HTTP-D85),
  so TCP can take over.
- **UDP that dies while a connection rests between two films** looks like a server that takes its time. So a ping goes along with the next film's first request. Without any answer after four round
  trips, new connections are dialed, over TCP almost at once (HTTP-D93, HTTP-D85). With a round trip of 40 ms the film opened after 323 ms instead of 1,196. Until a player had also looked at the end
  and at one place further on it took 618 ms, against 442 with HTTP/3 off, where the system tells that the connections are closed (medians of 20 and 50 films).
- **UDP that is slowed down** only shows in comparison. The reader remembers the speed over TCP for each server. After two films in a row with less than two thirds of it, HTTP/3 rests for a day
  there (HTTP-D86). A film from a playlist goes back to HTTP/2 within a segment (HTTP-D119 to D121). A new network clears that.

### 3. Moving between networks

From Wi-Fi to mobile data, for example. QUIC can take a connection along ([RFC 9000, section 9](https://www.rfc-editor.org/rfc/rfc9000.html#section-9)), but the server may forbid it, and its speed
starts from the beginning again. What it saves are the round trip for connecting and the login.

- **Without a call from the app:** the old socket goes silent, HTTP-D70 opens fresh connections. With the buffer full nobody notices.
- **With a call from the app** ("the network has changed"): built (HTTP-D84). It closes the connections kept for the next film. A film under way goes on as in the point above.
- **Taking the connection along:** not built. It takes a new socket under the old connection, about 100 lines, and tests with real devices.

### 4. What is open on each platform

| Platform | Several packets per call | Open |
|---|---|---|
| Linux, Android | Yes, built | Android: not run on a device. Whether the network card's joining works there, and what the radio costs with a sign of life every 20 s |
| Windows | Not yet. The system can join packets (`UDP_RECV_MAX_COALESCED_SIZE`), but tells their sizes only through `WSARecvMsg`. [Network cards do it from Windows 11 24H2](https://learn.microsoft.com/en-us/windows-hardware/drivers/network/udp-rsc-offload) | One system call per packet until then. `quinn-udp` could be used outside of Xbox apps |
| Xbox | As on Windows. An app does get `WSARecvMsg` | Whether joined packets arrive. [Measured with real films](http3-windows.md#measured-on-the-console) |
| Apple | Only one packet per call through public functions | Not tried there. Alternatively the app's own HTTP stack, which speaks HTTP/3, through the engine's transport interface. Sockets of an app in the background are closed |

### 5. 0-RTT

Left out on purpose. On a known server it would save one more round trip, about 130 of the 264 ms until the film is known with 65 ms one way. But whoever records these packets can send them again,
with the login in them. A server has to protect itself against that, and we can't see whether it does.

### Upkeep

`quinn-proto`, `quinn-udp` and `h3` cost upkeep more than size, since `h3` calls itself very experimental. The test program got 352 KiB larger in the trial.

## Open

- Whether several packets per system call are possible on the Xbox ([what was found](http3-windows.md#measured-on-the-console)).
- An early packet that is really lost still ends the quick start (one opening in 96 on the real server).
- Processor time on lines with lost packets.
- Whether routers at home delay or drop long UDP streams. The one real line tested doesn't, others may.
- On the Xbox: films with a high bitrate (by calculation they need more processor time than the mark), lines with lost packets, and servers other than the one tested.
