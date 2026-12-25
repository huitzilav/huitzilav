# HTTP/2 in the file reader (HTTP-D64)

Status: built in as an opt-in setting, off by default. The measurements below are from the trial before it. Since then it shares the speed rules with HTTP/1.1 and asks for one long
answer, see [line-speed.md](line-speed.md) (HTTP-D69), which also has the newer results. [HTTP/3](http3.md) uses the same planner.

**Goal:** faster skips and steadier playback wherever a server offers HTTP/2, on every kind of line. No setup may get slower than with
[our own HTTP/1.1 connections](own-connections.md) (HTTP-D62), which stay as the fallback.

## What the trial showed

Caddy 2.11 over a simulated line with real TCP, two-hour MKV, one HTTP/2 connection plus one in reserve, against HTTP-D62 over HTTPS. Eight skips per run, each while the
reader is still filling its buffer. Medians in ms, HTTP/1.1 / HTTP/2. Lines are given as round trip and speed.

| Line | First byte | 256 KiB | 1 MiB | 4 MiB | 4 MiB, slowest |
|---|---|---|---|---|---|
| 10 ms, 100 Mbit/s | 22 / **16** | 44 / **38** | 111 / **104** | 376 / **370** | 383 / **373** |
| 50 ms, 20 Mbit/s | 104 / **88** | 245 / **198** | 577 / **530** | 1904 / **1859** | 1960 / **1874** |
| 50 ms, 100 Mbit/s | 74 / **70** | 128 / **92** | 194 / **158** | 458 / **423** | 462 / **432** |
| the same, 0.02 % of packets lost | **51** / 79 | 166 / **114** | 309 / **208** | 950 / **507** | 2873 / **746** |
| the same, 0.1 % lost | **52** / 151 | 353 / **258** | 1023 / **556** | 3832 / **1731** | 5829 / **5241** |
| the same, server slows down after a pause | 68 / **53** | 206 / **115** | 298 / **244** | 565 / **511** | 581 / **514** |
| 130 ms, 300 Mbit/s | **136** / 146 | 164 / **153** | 199 / **194** | **441** / 447 | **551** / 563 |

- Opening takes the same time with both. With other tests running, the far line came out 2 to 10 % slower than HTTP/1.1.
- The slow line and the one with pauses were measured with one connection, before the reserve existed. It is not used there.
- Every byte was compared with the file, with and without loss.

**What mattered:**

1. **One piece after a skip.** Servers send all open answers in turn. Asking for four pieces at once made the first one finish last.
2. **Little under way.** Whatever was asked for before a skip is already in the server's send buffer and arrives first. Pieces that grow with the buffer cost 70 ms per skip.
3. **A second connection only when the first one suffers.** With loss it makes 4 MiB arrive more than twice as fast. Without loss, using both makes skips up to 60 ms slower.
4. **One long answer, limited by flow control,** is as good at best but has worse outliers, because its limit has to be guessed before the speed is known. Not used in the
   trial. The speed rules now know it soon enough, so the reader asks this way.
5. Priority hints made no difference with Caddy. They are sent anyway, because servers that follow them send one answer after the other instead of all in turn.

## Parts

- **`src/h2/`: the HTTP/2 client.** Knows nothing about files, ranges or buffers, so that small requests (pictures, API calls) can use it later. One connection is one `Session`:
  send a request with method, headers and an optional body, receive status, headers and data through callbacks, cancel, ask whether it still takes requests.
- **It runs on the `h2` crate over our own blocking sockets.** One thread only receives, one runs the connection. No async runtime and no `tokio::net`: its Windows part talks to a
  system device directly, and nobody knows whether the Xbox allows an app to do that.
- **`src/own/`: the reader.** Cells, cursors, login, retries, checks and statistics are shared with HTTP/1.1. Only the planning differs, in a file of its own without any I/O.

## Rules

**Choosing the protocol**

- Setting `HttpConfig::http2`, off by default. Needs `own_connections`. Only over https. Never through a proxy, never because of an `Alt-Svc` header.
- Share the address race (HTTP-D66) and optional host certificate check (HTTP-D67) with direct HTTP/1.1 connections.
- Every new connection offers `h2` and `http/1.1` in the TLS handshake, and the server picks. No extra round trip.
- Unknown server: dial three connections, as for HTTP/1.1. If the first one ready speaks HTTP/2, start on it, keep the next as the reserve and drop the third. If it speaks HTTP/1.1, the
  reader goes on with that.
- The client remembers the protocol per server. Next time it uses a kept session, or dials one, and the reserve only after the first answer is complete.
- Back to HTTP/1.1 for this server, unnoticed: the server demands it (`HTTP_1_1_REQUIRED`), refuses three requests in a row, ends two connections in a row before answering anything, or redirects.
  An answer without ranges goes to the default reader, the one without `own_connections`.

**Asking**

- How much may be under way, over how many connections, and in what pieces: [line-speed.md](line-speed.md), the same as for HTTP/1.1.
- At the start, ask for the beginning and the end of the file at once on the same connection.
- With one connection and one place being read, ask for one long answer of up to 16 MiB. The connection's window starts at 1 MiB. Then allow
  five quarters of the D69 window, or one round trip's worth with 4 MiB and half the read-ahead in hand. A smaller window takes effect as the server uses its remaining credit.
  While plenty is in hand, a ping on the same connection sets the window, so that a skip doesn't wait behind old data (HTTP-D74).
  A read more than a window ahead inside the answer cancels it and starts again there. A nearer read waits for the same answer.
- When more connections take over, finish up to a window of the long answer, rounded to the next cell, and give the rest to the other requests.
- If the last five round trips brought less than three quarters of the best speed, send a ping. Keep the window based on the best speed and defer trials until the answer or timeout.
  A ping taking over twice the known round trip with a long enough pause raises the estimate immediately. A second ping checks it ([HTTP-D69](line-speed.md)).
- Pings go over the idle connection in reserve if there is one. They also check a first late answer, and whether the line is full before more connections are tried.
- With two places, ask for pieces of a quarter of the window (64 KiB to 1 MiB). With enough in hand (4 MiB and half the read-ahead), keep only half a round trip's worth under way.
- After a skip: cancel everything no cursor wants and remainders over 1 MiB, then ask for **one** answer, and for nothing else until it begins. It is a long one, or with two places
  one as large as the window (64 KiB to 4 MiB). With several connections in use it is a piece of the usual size, and the others go on at once.
- Requests carry a priority (RFC 9218): `u=1` after a skip, else `u=4`, one after the other.
- At most 32 requests at once, fewer if the server allows fewer.

**The reserve**

- One connection is in use and one more is kept open. A skip goes to the other one if the present one would take more than 1.3 times as long, for example because old data is still coming.
  If it stays, it asks the other one for its first 64 KiB as well (HTTP-D74).
- When more are needed, up to eight, all missing ones are opened at the same time ([line-speed.md](line-speed.md)).

Failed dials and extra connections that fail before completing an answer wait one second, doubling to a minute. A complete answer on a new connection ends that. One on a connection from before the failure does not. After the server closes an idle connection, wait a minute to refill it. A lost primary bypasses that delay. After ten seconds idle the first request uses the kept-session silence limit.

**When things go wrong**

- While using or trying several connections, or when a connection has never delivered anything (a new reserve), a lost or silent connection, a reset, a refusal, a `GOAWAY` or an error status other than 401 gives the unfinished work to another connection that has delivered data and still works. This costs no retry and does not count towards fallback. Keep promised answers on a draining connection. A 401 still goes through login refresh and a changed source always stops the reader.
- `GOAWAY`: answers the server still promises are taken, all others are asked again at once on another connection. After any answer this costs no retry. Two fresh connections ending before any answer trigger HTTP/1.1 fallback. nginx does this every 1,000 requests.
- Refused requests (`REFUSED_STREAM`) are asked again at once, up to three in a row.
- Lost connection or silence after an answer moves missing work immediately to the reserve or a new connection. Fresh links that fail before answering share one retry window for the file. Reads that the buffer can serve go on.
- None of this can go on for ever. If requests for the same bytes keep failing without bringing a single new one, reading fails when the retry window (two minutes) is over, counted from their first failure. Other parts of the file may well arrive meanwhile. Without this limit the reader searched for ever for a part the server never sends, such as one on a damaged disk.
- Silence while answers are due: same limits as HTTP-D62. A kept session that stays silent is replaced after the longer of 1 s and four round trips, without counting a retry.
- Every answer is checked as in HTTP-D62 before a byte is used: status, range, total length, validators. More data than promised is an error. A 206 can promise a shorter range than requested. Keep its bytes and ask for the rest from the first missing byte, as on HTTP/1.1. Only answers of less than 64 KiB are counted, and a request may get 64 of them. A server that sends 128 KiB each time needs 128 answers for 16 MiB, and that is fine.
- The request for the end of the file is an attempt, as on HTTP/1.1: if the server answers it with an error or another range, those bytes are asked for in the normal way. Not after a 401 or a changed source.

**Closing:** cancel what is open and keep the session for the next file of the same client, within the limits for idle connections. No waiting for old data, unlike HTTP/1.1.

## Implementation notes

- With `warm_open_connection` off, the suffix waits for the first response headers to preserve the host's opening policy.
- A 200 goes through a fresh Auto request. The progressive reader owns a blocking body, so handing it a live HTTP/2 stream would require a separate buffering and flow control path.
- The client applies D29 limits to a separate HTTP/2 store because idle sessions have running threads. It keeps only the primary session per closed file. Cancellation is asynchronous to avoid waiting on callbacks. Each attempt has its own inbox, which the dispatcher discards on cancellation.
- Round samples count bytes since the previous round boundary. This avoids retaining a timestamp for every DATA frame. The dispatcher also checks for silence when no frames arrive.

## Open

- Small requests: limit how many run at once. On the Xbox 48 to 64 pictures at once were best, and 100 were six times slower.
