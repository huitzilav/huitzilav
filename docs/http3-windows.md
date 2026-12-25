# HTTP/3 on Windows and Xbox

The first part was checked on 2026-12-24 from Linux, before the [test on a console](#measured-on-the-console). The rest about HTTP/3 is in [http3.md](http3.md).

## Checked from Linux

**What works.** The crate and its tests build for `x86_64-pc-windows-msvc` with `http3`, and `cargo check` passes for `x86_64-uwp-windows-msvc`. All HTTP/3 tests pass under Wine 11.0 when
they run alone. With other jobs next to them, those with a time limit fail now and then, with and without the changes below. Wine has neither the clock nor the network of Windows, so this says
nothing about speed.

**Nothing forbidden is called.** All functions of `ws2_32.dll` that the test program imports are in the list of functions for apps in SDK 10.0.26100 (`SupportedAPIs.xml`), and so are the timers.
What is not in the list is the same in a build without `http3` and comes from Rust's standard library (files, pipes, random numbers, the home directory) and the C runtime, and doesn't belong to HTTP/3. `quinn-udp` isn't part of the Windows
build.

### Timers

| Call | What it does on Windows |
|---|---|
| `thread::sleep` | Uses a [high-resolution timer](https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-createwaitabletimerexw) from Windows 10, version 1803. Apps may use it. Without it, `Sleep`, which ends at a tick |
| `thread::park_timeout` | `WaitOnAddress` with whole milliseconds, rounded up. It ends at a tick of the clock, by default [every 15.6 ms](https://learn.microsoft.com/en-us/windows-hardware/test/assessments/results-for-the-idle-energy-efficiency-assessment) |
| `timeBeginPeriod` | Would make the ticks shorter, but its page says desktop apps only |

- **Gathering datagrams** (`datagrams.rs`) uses `thread::sleep`, so it should work as on Linux. If the timer is missing, it stops after three late sleeps, as planned.
- **Holding back what we send** (HTTP-D87) used `park_timeout`: 16 ms could become 31. The timer for a late acknowledgement had the same problem, 25 ms could become 40. RFC 9000 allows 25.
- **Changed:** on Windows the driver parks until 16 ms before a timer ends and then sleeps 1 ms at a time (`nap.rs`). While data flows it never gets that far. When something comes during such
  a sleep, it waits up to about 1 ms. If a sleep takes over 5 ms while something is held back, the hold ends at once. Linux still parks for the whole time.

### Several datagrams per call: not built

- `quinn-udp` takes one datagram per call on Windows. Several come only if Windows joins them (`UDP_RECV_MAX_COALESCED_SIZE`, from Windows 10, version 2004), and it has that off by default
  because of [an open bug](https://github.com/quinn-rs/quinn/issues/2041): on some computers joined datagrams came without their size, and then they can't be taken apart.
- [Network cards join them from Windows 11 24H2](https://learn.microsoft.com/en-us/windows-hardware/drivers/network/udp-rsc-offload), if the driver can do it. Whether that holds for the console isn't
  known.
- `WSARecvMsg` can't be imported, a program asks for it with `WSAIoctl`, which apps may call. Its page doesn't say whether apps get it. On the console they do.
- Registered I/O could take many datagrams with one call, but is for desktop apps only.
- **What it would take:** `quinn-udp` as a second kind of `Socket`, with the plain one as the way back, is about 60 lines. It brings nothing without joining. Joining needs a
  setting that `quinn-udp` doesn't document, or our own `unsafe` code in a crate that forbids it, and a check of the sizes for the bug above. Wine can't test it. So it depends on
  what the console shows, see [below](#measured-on-the-console).
- 100 Mbit/s are about 10,000 calls a second, plus one for each wake-up that finds nothing more.

### Socket buffer

Windows gives 64 KiB. `connect.rs` asks for 2 MiB on every system before the socket is bound, and doesn't notice a refusal. A test now checks that at least 200 KB are granted. Under Wine it is
Linux that grants them.

## What only the console can tell

Use a release build and the same film from the same server, HTTP/2 and HTTP/3 in turns, at least 6 times each. Open the film once before, so that HTTP/3 is known.

**Before the films**, in a small test inside the app:

| What | How | Good |
|---|---|---|
| Is `thread::sleep` exact? | 200 times 1 ms, median and slowest tenth | Under 2 ms. At 15 ms neither gathering nor holding back works |
| How late is `park_timeout`? | The same | Up to 16 ms is expected |
| Receive buffer | `set_recv_buffer_size(2 MiB)`, then read it back with `socket2` | 2 MiB |
| How exact is a read timeout on UDP? | `set_read_timeout` of 20 ms on a silent socket, 20 times | Up to 36 ms. Old versions of Windows are said to add 500 ms, which would delay the repeat of a lost first packet |
| Joined datagrams | Ask for `WSARecvMsg` with `WSAIoctl`, set `UDP_RECV_MAX_COALESCED_SIZE`, note both results | Only for the decision above |

**With films**, from `TransportStats` before and after each step:

| What | How | Good |
|---|---|---|
| Was it HTTP/3? | `http3_bytes` / `bytes_received` | Over 0.9. Otherwise the run doesn't count |
| Datagrams for each acknowledgement | `udp_packets_received` / `udp_packets_sent` over 20 s at full speed | Far above 2. Near 2, gathering doesn't work |
| Size | `http3_bytes` / `udp_packets_received` | About 1200 to 1450. Clearly less means datagrams that came twice or carried no data |
| Processor time | Time of the threads `hz-h3` and `hz-h3-read`, and of the whole app, while playing and at full speed | Below 0.05 cores while playing, as in [the marks](http3.md#rules) |
| Waiting | `longest_read_wait`, `waited_reads`, `reconnects`, `retries` | Not more than HTTP/2 |
| Opening and skips | First picture, first MiB | No first MiB over 2 s if HTTP/2 has none |

Measure at full speed once with the controller untouched for a few minutes as well, because the console is slower then. If the processor time is too high and nearly all of it is in `hz-h3-read`, one call for
each datagram is the reason, and joining is worth a try. If it is in `hz-h3`, it is decryption, and joining wouldn't help.

## Measured on the console

On 2026-12-24 on an Xbox Series X in Bale, a client for the Silo media server, with a release build. Films from a real server 136 ms away, HTTP/2 and HTTP/3 in turns. **All marks
are met, `thread::sleep` only just.**

| | HTTP/2 | HTTP/3 |
|---|---|---|
| Start of a film, 12 each: playing | 1818 ms | **1486 ms** |
| First MiB (slowest) | 1473 (1586) ms | **1166 (1208) ms** |
| 8 MiB | 2165 ms | **1712 ms** |
| First MiB after a skip to 10, 60, 30, 80 %, 6 each | 303, 587, 438, 210 ms | **190, 184, 184, 184 ms** |
| First byte after a skip | 147 ms | 147 ms |
| The next film on kept connections | 290 ms | 147 ms (one of 584) |
| 10 s at full speed, two runs | 291, 331 MB | 405, 349 MB |
| Stalls, retries, new connections in 5 films each | 0 | 0 |
| Processor while playing 10 to 13.5 Mbit/s: whole reader | 0.025 to 0.030 cores | 0.035 to 0.040 cores, of which QUIC 0.026 to 0.030 |
| Processor for 100 MB at full speed | 0.69 to 0.81 s | 1.11 to 1.22 s |

- **HTTP/3 was quicker in all 12 pairs of starts.**
- **A film of 80 Mbit/s** would need about 0.12 cores over HTTP/3 and 0.08 over HTTP/2, calculated from the last line. So films with a high bitrate go over the mark of 0.05 cores with
  either.
- **Timers:** `sleep(1 ms)` takes 2.0 ms (longest 2.3), `park_timeout(1 ms)` 1.9 to 2.0. A read timeout of 20 ms on UDP takes 21. The same at rest and without a key for two minutes.
- **Gathering works:** 15 datagrams for each one sent while a film opens, 29 to 36 over a whole film.
- **Receive buffer:** 2 MiB asked, 2 MiB granted.
- **Joined datagrams:** `WSARecvMsg` is there and the option is accepted. Whether they really arrive joined wasn't tested. About 60 % of the QUIC threads' time is in `hz-h3`, which joining wouldn't
  change.
- **Once, in an earlier test,** a film got only 102 KB over HTTP/3, went on over HTTP/2 and had two slow skips (first MiB after 1.4 and 1.8 s). It didn't come back in 26 films, and the cause is
  unknown.
