# The shared file reader on our own connections

Status: built in as an opt-in mode for `SharedReader` (`HttpConfig::own_connections`), off by default. The default reader uses the HTTP library ureq.

## In short

- ureq sends one request per connection and waits. Every jump then closes a long answer together with its fast connection.
- With our own HTTP/1.1 connections the reader adapts to the server:
  - **Quick servers:** small requests, sent before the earlier answers are finished, on one connection that stays fast.
  - **Servers that need long for every request:** larger requests on three warm connections in turn, one always free for the next jump.
- On a real server, resumes take 0.9 to 1.6 s (default reader 1.0 to 3.9) and skips 0.15 to 0.22 s (0.16 to 0.33).

## What a real server taught us

| Measured from a PC through a CDN (HTTPS, two MKV films) | |
|---|---|
| Connecting (one round trip) | 25 to 60 ms |
| Time added to **every** request, even for one byte or a missing page | 110 to 160 ms more |
| First request on a fresh connection | 370 ms more in 20 to 60 % of cases (14 of 36). Later requests on the same connection: never (0 of 72) |
| Requests sent ahead on one connection | Answered correctly and in order, but one after another, each with its own 110 to 160 ms |
| HTTP/2 | Not offered by the CDN |

- The added time is distance, not a slow server. The nearest machine of the CDN is 25 to 60 ms away. The server itself is another 100 ms behind it and needs about 10 ms. The CDN passes
  requests on one at a time, so for the reader it looks like a server that thinks for 110 ms or more.
- At the server's direct address, one round trip is about 132 ms, requests sent ahead work fully, and HTTP/2 is offered. The reader has to handle both.
- A trial tuned for distance alone was almost twice as slow through the CDN as a simpler reader that fetches 1 MiB blocks. **Test both kinds.**
- The first simulator sent both directions through one queue, so requests waited behind data. It made asking ahead look up to 17 % slower on long reads than it is. Directions are now apart.

## Results

Measured on 2026-12-22, before the shared [speed rules](line-speed.md), which have newer results. Open plus resume / skip, in ms, medians. FFmpeg reads the packets, nothing is decoded. Both
readers land on the same pictures.

**Real server** (4 rounds, one at a time, order rotated):

| Route | Film | Default reader | Own connections |
|---|---|---|---|
| Direct | MKV, 4.4 GB | 3906 / **162** | **1614** / 174 |
| Direct | MKV, 1.5 GB | 2102 / 333 | **1421 / 215** |
| CDN | MKV, 4.4 GB | 2489 / 157 | **1274 / 151** |
| CDN | MKV, 1.5 GB | 1017 / 156 | **907 / 155** |

**Skips one after another on the direct route** (45 each): median 145 ms, slowest tenth from 268 ms, worst 323 ms. Default reader 159, 173 and 422. The first 4 MiB of the new place take at
most 0.7 s in nine of ten cases, 1.3 s with the default reader.

**Simulated** (4 rounds, six lines): resumes beat the default reader everywhere except on 10 Mbit/s, where it resumes a 4K MKV 0.15 to 0.2 s sooner. Skips do too, apart from one small film on
two lines. Random jumps and odd servers give correct data. A film close to the line speed is at most 13 ms late. Data comes 0.2 to 1.0 s after a lost line is back. Reads far away during
playback wait 0.27 s at worst.

**Opening one film after another** (through the CDN, connections kept between files, 24 later openings per row, median ms from the start of opening):

| | First answer | First MiB | First MiB and the end | 4 MiB after a jump |
|---|---|---|---|---|
| New connections for each file | 240 to 544 | 465 to 1132 | 968 to 1132 | 1915 to 2030 |
| Kept connections | **144 to 148** | **188 to 192** | **191 to 201** | **726 to 924** |

The first film after a pause gets no gain from this: 0.23 to 0.61 s until the first answer.

**Xbox**, in Bale (4 rounds, ms, a film every 15 s):

| Film | Opening and resume | Skip far | Skip back | Skip 60 s |
|---|---|---|---|---|
| 4K AV1 MKV, set 1 | 1055 | 330 | 291 | 357 |
| 4K AV1 MKV, set 2 | 1041 | 348 | 354 | 447 |
| HD MKV | 1128 | 622 | 510 | 200 |
| MP4, 4 GB | 1071 | 581 | 421 | 290 |

- Longest wait of a read in a round: 143 to 211 ms, once 447. Two stalls of 19 and 47 ms in 16 rounds.
- Skip during a 4 s outage: picture 1.8 to 1.9 s after the line is back.
- Memory: 196 to 198 MiB with the 180 MiB buffer full.
- Six quick reopenings: playing after 1.1 to 1.2 s, no thread left 1 s after closing.
- **A whole film** (4K AV1 MKV from the real server, 90 minutes, sampled every 30 s): no stall, no missed frame. The reader's heap stayed at 197 to 201 MiB with the 180 MiB buffer and fell to
  4 MiB after closing. The app grew from 1.1 to 1.3 GiB in the first 45 minutes and then stayed there. That growth was not in the reader's heap.

## Weak spots

1. **Large index at the front of a file on a server slow per request:** behind the default reader, by 0.3 to 0.4 s (30 ms away, 100 ms per request: 2.5 against 2.1 s).
2. **Slow lines (10 Mbit/s):** the larger first opening costs 0.15 to 0.2 s. Later films from the same server open with a size meant to fit the speed (not measured).
3. **Skips on the direct route** that arrive late (0.27 to 0.32 s) wait for old data still under way, or for a lost packet. Only fewer unwanted bytes under way would help, for example with
   [HTTP/2](http2.md), where an answer can be cancelled.

## Rules (HTTP-D62)

**Measuring**

- Round trip, speed, how much may be under way and over how many connections: [line-speed.md](line-speed.md) (HTTP-D69), the same for HTTP/2.
- Server time: for an answer that was asked for at least one round trip before the one ahead of it ended, the time from that end to its first byte. The smallest of the last 6. Until
  there is one: what a request takes beyond the time to connect.
- A server counts as **slow** when its time is at least 8 ms plus a quarter of the round trip, or when requests cannot be sent ahead.

**Storage**

- 64 KiB cells, requested in runs. A cell is readable as soon as its first bytes are there. Limit: read-ahead target plus 16 MiB, or less if the host wants that (HTTP-D115).
- A request for a new place starts at the wanted byte (HTTP-D71, [line-speed.md](line-speed.md)), so its first cell can have a gap at the beginning. For a read in the gap that cell is
  missing. It is asked for again as a whole, also while the first request still brings it. Both may fill it then: bytes it already has are skipped, and if the older request is lost, the
  cell stays with the newer one.
- Never discard cells ahead of an active cursor, or the first 512 KiB of the file.
- Up to 4 cursors (sound and picture may be far apart). A read more than 2 MiB ahead of all cursors or 256 KiB behind them makes a new one and puts the others to rest.
- The cursor in use keeps everything it has ahead. The others keep only their share of the read-ahead, and one goes to rest once half of it (at least 8 MiB) was read elsewhere.
  Otherwise a cursor left behind holds on to everything after it until the storage is full, and nothing is read ahead any more. That happened when a player read the start of a
  file, then its end, then played from the start.

**Asking**

- Take up to three idle connections from this client for the same scheme, host and port. Check them without waiting. Dial the rest in parallel.
  Use the one that carried the most data for the start of the file, the next for its end (a suffix range), the last for a one-byte warmup. That one goes out one round trip after the first
  request, because the difference between the two answers shows whether the server is slow every time or only at first ([line-speed.md](line-speed.md)).
  New connections fill the remaining places in the order they are ready. Nobody waits for
  the first answer, which saves one round trip. If the server turns out not to serve ranges or wants a login, the two extra connections are dropped. With
  `warm_open_connection` off, the other two wait for the first answer. When a film
  plays from the middle and has its index at the end (`plays_from`), the end of the file gets the connection that carried the most ([line-speed.md](line-speed.md#the-index-at-the-end)).
- A reused connection can be dead without a sign. If it fails before the first byte or that byte takes more than 1 s or four round trips, whichever is longer,
  ask once on a new connection at once. Count no retry and leave the server history alone.
- A waiting read always goes first, on the connection where it is expected soonest: bytes still to come, server time and warmth all count.
- A connection is warm once it has carried 256 KiB, unless nothing arrived on it for 1 s (or 4 round trips). Servers slow a connection down again after a pause.
- What follows a request goes to the same connection, so planning waits until that request is sent.
- When a jump has to wait behind more than half a round trip of old data, ask for its first 64 KiB a second time on a rested connection, from the wanted byte on. The first to
  arrive is used. Without this, one skip in ten took more than 0.4 s on the real server and the worst 2.7 s, because a line can suddenly be slower than its best speed.
- Quick server: as much as [line-speed.md](line-speed.md) allows, in pieces of a quarter of it, in whole cells. Half of the last piece may stick out, since otherwise slow lines are partly idle.
  Less once 4 MiB are in hand.
- Slow server: 1 to 2 MiB per request, more in long runs. The connections take turns, at most two at work, the last free one is kept for jumps.
- Both only as long as one connection at a time is enough. When several share the work, each gets its own part, see [line-speed.md](line-speed.md).
- After a jump, let small leftovers finish. Give up a connection only when more than 0.6 s of unwanted data is still coming, and replace it at once.

**Connections a server doesn't want**

- A server can allow fewer connections than the reader opens. It refuses the others, closes them, answers them with an error, or takes them and never says anything.
- As long as another connection has brought data and still works, that one gets the work, and the read goes on. It costs no retry. Before, the refused connection repeated its own request
  until the read failed.
- The refused one is tried again after one second, then ever later, up to a minute. A complete answer ends that.
- One that never said anything is given up as soon as the reader waits for its bytes, after five round trips and at least 300 ms. Otherwise a film stood still until the timeout for
  silence, 20 s, and after two of those the read failed.

**Trust**

- Check status, `Content-Range` and total length of **every** answer before using a byte. The range tells which request an answer belongs to.
- Wait at most 2 s for the first answer to a request sent ahead. No answer, a wrong range, or two early closes switch this server to one request at a time.
- `Connection: close` after several answers is normal and only costs a new connection.

## Implementation choices

- HTTP-D67 lets the host check a rejected certificate chain on direct connections. The two ALPN configurations share the last accepted host and chain. Handshake signature verification stays with rustls.
- HTTP-D66 races up to eight resolved addresses within the connect and TLS budget. The last successful address for a host and port goes first if still present. Alternate families, starting another attempt after 250 ms or as soon as one fails. Only the winner’s connect time enters the planner.
- HTTP-D65 collects a whole TLS record before taking the TLS lock again or waking the HTTP/2 driver. Partial records cannot yield plaintext.

- Set `HttpConfig::own_connections` before construction. Proxies go straight to the default reader.
  A 200 with a length goes directly into the progressive reader. Other unusable opening answers, including unknown totals and capped probes, need a fresh Auto
  request because the default reader owns its probe and cache handoff.
- At close the client remembers up to 64 origins in memory, keyed by scheme, host and effective port.
  Unknown origins start with 640 KiB and a 256 KiB suffix. For known speeds the opening covers 100 ms
  plus the measured server time, rounded up to cells and clamped to 128 KiB through 1 MiB. The suffix
  covers half that time, clamped to 64 through 256 KiB. The sizes are estimates for the slow-line case.
- New connections to a server that is known to answer at once ask only for the first and the last 64 KiB
  (HTTP-D77). The rest waits for up to 50 ms until the demuxer has said where it goes on. See
  [the first requests](line-speed.md#the-first-requests).
- To cover long front indexes sooner, slow-server requests can grow with bytes consumed from 2 MiB
  onward, up to 16 MiB while less than 4 MiB is buffered. Active cursors split the target. On shrink,
  protected and outstanding cells can temporarily exceed the new budget. Let them drain before further
  speculation. A demand can still request its missing range.
- The reader owns three receivers and one dispatcher, and up to five more receivers when more connections help. The dispatcher sends ahead while a receiver
  waits for data. Limit each queue to 16 requests so a series of tiny requests stays bounded.
  Redirected responses retire the connection because each new GET must start at the original URL.
  Close frees the cells and wakes readers at once. Each receiver may discard up to 4 MiB of outstanding answers for up to 1 s.
  The dispatcher shuts down any socket still draining after that second. On Windows a timed-out receive can leave the socket in an indeterminate state.
  Keep only clean, complete HTTP/1.1 connections with no unread data. They need no thread while idle.
  The client keeps them apart from ureq, with the same idle limits. Evict the least used by bytes, oldest first on ties.
- Every line counts the connections it had. A receiver drops the one it holds as soon as the planner has moved on, even if its thread only starts then. Otherwise the first answer of the
  file was once taken for the answer to a later request, and the read failed.
- Read through the empty line with CRLF required, then call `httparse` once. No bare LF or leading
  empty lines. Allow 64 KiB including skipped 1xx replies and 128 fields per head or trailer block.
  Reject control characters other than tabs in reason phrases and field values, including at the
  edges. Check length and transfer coding even on skipped replies.
- For chunked ranges, hold back the last byte until the zero chunk
  and trailers arrive so a lost terminator can be retried. A server advertising close on its first
  answer immediately disables pipelining. A close after several answers replaces only that socket.
- Tried and dropped: always sharing the read-ahead between two connections (slow skips got slower) and remembering the best speed for 4 round trips instead of 10 (no clear gain).

## Limits

- HTTP-D01 to D61 keep working for `HttpSource` and as the way back.
- Files without ranges or length, and connections through a proxy, stay with the default reader.
- The planning does no I/O and has unit tests of its own.

## One round trip less when connecting (HTTP-D63)

Both HTTPS readers sent a P-384 key share first.
Servers that wanted X25519 had to ask for it in an extra round trip.
Both readers now offer X25519 first, followed by P-256 and P-384.
Own connections used to build a fresh TLS configuration for every connection.
Each client now builds it on first use and keeps session tickets for later files.

Measured on 2026-12-22, median of three TLS handshakes (without the TCP connect):

| Server | Before | After |
|---|---|---|
| A real server, direct (about 150 ms away) | 374 ms | **153 ms** |
| caddyserver.com | 140 ms | **67 ms** |
| plex.tv | 77 ms | **39 ms** |
| www.cloudflare.com | 47 ms | **21 ms** |
| The CDN in front of it, nginx.org | no retry | the same |

Opening a film through Caddy with a round trip of 50 ms: 207 ms before, 156 ms after.
