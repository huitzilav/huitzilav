# How the reader uses a line (HTTP-D69)

Shared by both planners of the file reader: our own HTTP/1.1 connections ([HTTP-D62](own-connections.md)) and HTTP/2 ([HTTP-D64](http2.md)). Status: built in, off by
default like both protocols. No rule may be tuned for one server or one kind of line.

**What it decides:** how much may be under way, over how many connections, and how large a piece each of them gets. It does no I/O and gets the time from the caller.

## Why

Two flaws of the first version, both the same on HTTP/1.1 and HTTP/2:

- **Lost packets.** A server halves the speed of a connection with every lost packet. With 0.1 % lost and a round trip of 80 ms, one connection carries about 6 Mbit/s, on any line.
  A 30 Mbit/s film then stood still for most of the time. Only more connections help.
- **A round trip that gets longer during the film.** The reader took the shortest one it had ever seen, asked for too little from then on, and stood still for seconds.

## What it measures

- **Round trip**, with the server's own time in it: how long a request takes that meets an idle line. The smallest of the last six such answers.
  - An answer counts as idle if its connection was silent before it, for half its time or for two known round trips, and if all connections together carried less than half of what the line
    brings lately. Everything else waited behind other data. Lately, not at best: on a line that got slower, the reader otherwise takes its own queue for a longer way, asks for more, and
    makes the queue longer still. From 100 down to 20 Mbit/s, the first byte after a skip then took 0.5 to 1.5 s instead of 0.1 s.
  - A faster answer always counts, at once.
  - It rises only when nothing is as fast as before any more: three idle answers took more than 1.5 times as long, no answer in between was faster than that, and two of the new round trips
    have passed. With lost packets some answers are late too, but not all. The quicker one of the last two is the new value. The first may have been on its way while the line changed.
  - The first answers show how much longer than a connect a request takes. That is **the server's own time**. A lost packet costs at least 200 ms, so a first answer that took over 200 ms
    longer than the connect needs a second one that confirms it.
  - **Slow every time, or only at first?** Many servers need longer only at the beginning, to open the file or to check a login. Once a slow line is full, no answer is quicker than the first
    ones, so the reader never noticed the difference. On 20 Mbit/s with 50 ms, a first answer that took 10 to 40 ms longer was enough: the reader kept too much under way, took a fast server
    for a slow one and a full line for one that loses packets, and one skip in twenty needed up to 4.0 instead of 1.9 s for 4 MiB. On HTTP/1.1 the third connection only gets a single byte
    at opening, to warm it up. It is asked for one round trip after the first request and shows the difference for free: a quick answer says that the server is fast.
  - If that answer comes together with the first one, both waited for the same thing. Then one more byte is asked for at once, on a connection that rests, before the line is full. It is the
    next one that will be needed, because a cache on the way may already have what came before it. Doing that after every slow first answer made 4 MiB after a skip about 10 % slower on
    servers that really need the time, because that connection was not free when the film needed it.
  - **On HTTP/2 that one byte is asked for on the connection in reserve** (HTTP-D81), right after a slow first answer. It costs the film nothing, since both answers can come at the same time. Before,
    such a server counted as slow until the first pause in loading: on 20 Mbit/s with 50 ms, 4 MiB after a skip took 2.2 instead of 1.9 s.
- **Speed**: bytes per round trip, for each connection and for all together. The best average of three round trips in a row among the last ten. After a lost packet nothing arrives for a
  while and then everything at once, so a single round trip says little.
  - While each of the last two brought 1.2 times as much as the one before, the latest counts, and more may be under way (see below). But not if it was as fast within the last ten already.
    After lost packets the speed climbs back to what it was. On a 20 Mbit/s line that counted as growth: 504 instead of 252 KiB went out, the router's buffer overflowed a second time, and
    this loss was the expensive one. 4 MiB after the skip took 3.5 instead of 1.9 s.
- **On HTTP/2 a ping asks why less arrives.** If the last five round trips brought less than three quarters of the best, the line is slower or the way is longer, and only in the second case
  should more be under way. New requests are rare there, so one ping goes out, and until it is back the reader changes nothing: it keeps the old window and tries no more connections.
  - The way is longer if the ping took more than twice the known round trip and nothing arrived for a third of the difference, at least one known round trip. A queue delivers all the time.
  - Another ping follows at once. If that one is quick, only a packet was lost, and the old round trip is back.
  - It doesn't wait for the server's own time. So it is compared with the round trip of the network alone, and that time is added again. With a server that needs 100 ms, a way that went
    from 20 to 200 ms otherwise looked hardly longer at all: every skip came about 2.4 s late, now 12 ms at most (real time, 5 runs with 6 skips each).
  - It goes over the connection in reserve, where nothing else waits. On the film's own connection it stands behind a lost packet like everything else.
  - The first late answer is a reason to ask as well. On one connection all answers after a lost packet are late together, which looks like a longer way: the estimate went from 80 to
    over 300 ms, the window grew with it, and the queue in it confirmed the wrong value. If the ping is as quick as ever, the answers alone have to be late eight times and for six round
    trips. Then the server takes longer, not the line.
- Round trips in which nothing more was wanted don't count, unless they were faster.
- When the round trip changes, all stored speeds are converted.

## How much is under way

Speed times a margin, plus 5 ms' worth, at least 128 KiB per connection and at most 16 MiB in all:

| | Margin |
|---|---|
| The speed is still rising: the last three round trips brought over 1.2 times as much as any three up to then | 3 |
| Enough is in hand (4 MiB or half the read-ahead) and the last six round trips were as fast as the best | 1.2 |
| Otherwise | 2 |

- An answer can take much longer than the shortest round trip. On a real server it is 136 ms when idle and about 200 ms when busy. A margin of 1.2 then holds the server back for good:
  it delivers less than was asked, so the measured speed falls, so less is asked.
- On a line that is full, everything above 1 waits in a queue, and a skip has to wait for that. With 100 Mbit/s and 50 ms, margin 2 costs an HTTP/2 skip 40 ms. That is why there is none
  once the speed is steady and there is no hurry.
- **On HTTP/1.1 half of the last piece may stick out**, and with one connection a piece is no more than half the window. A whole piece on top was a second window on a slow line. After a
  skip that queue has to run out first, or it overflows, a packet gets lost, and nothing moves for a while: on 20 Mbit/s with 50 ms the first byte took 230 instead of 120 ms.
  Pieces come in whole 64 KiB, and on such a line the window is close to 256 KiB, so the rounding matters:
  - A piece counts with the size it really has. Checked before rounding, three quarters of it could stick out.
  - Half the window is the limit after rounding. It is reached when much is in hand, since a piece is also a quarter of that.
  - The first request after a skip is a quarter of the window, rounded to the nearest 64 KiB instead of up. It comes on top of what the last place still has under way.
  - Without these three, a slightly larger estimate doubled the pieces and the router's buffer overflowed. In the simulator 33 % of the runs had a skip over 2.15 s for 4 MiB, with them 3 %
    (usual: 1.9 s).
- **The first request after a skip starts at the wanted byte** (HTTP-D71), not at its 64 KiB piece. On average 32 KiB came first that nobody needed. A connection that is new or has rested
  brings about 14 KB in its first round trip and twice as much in each following one, so they could cost a whole one. The request ends where it did before. Everything else is asked for in
  whole pieces, and so are the first 512 KiB of a file, which are read back and forth when a film opens.
  In the simulator the first byte after a skip comes 11 to 29 ms sooner on the lossy and the 20 Mbit/s line. At a resumed place, with 100 Mbit/s and a round trip of 26 or 130 ms, the first
  picture comes 1 to 36 ms sooner on average. No whole round trip was saved there: the connections had already carried enough while the film opened.
- Each connection may have its own speed times the same margin under way, at least 32 KiB. A new one starts small and gets more as it proves itself.
- **After a skip the rest of an old request may run out** if its connection brings that in 0.6 s or four round trips, whichever is more, or if it is less than 256 KB. Otherwise the connection
  is closed, which is a loss: a new one needs three round trips until it brings anything and starts slowly, and the other two that are open have hardly carried anything yet. With 0.6 s alone
  the distance decided. While the speed rises, three round trips' worth is asked for, so with 300 ms the first skip always closed the only warm connection, and with 200 ms every second time.
  The next 4 MiB then took 4.0 instead of 1.3 s and 2.4 instead of 0.75 s.
- **On HTTP/2 the connection's window sets the limit.** With one connection and one place being read, the reader asks for up to 16 MiB at once. The window is 1.25 times the amount above,
  because a server hears of free room late and has between two thirds and all of it. With 4 MiB and half the read-ahead in hand it is one round trip's worth.
  - Over HTTP/3 the server hears of it after an eighth, so there the window is just the amount above. The extra quarter only made a queue: with it, a skip while the film still loads at full speed
    waited longer for its first byte than over HTTP/2.
  - Several pieces share the line, whatever we wanted first: Caddy and Go's older server send all open answers in turns. On a far, fast line 4 MiB after a skip took 590 ms in pieces and
    340 ms in one answer, as on HTTP/1.1.
  - What a server was allowed once can't be taken back. A new connection starts with 1 MiB, and gets more when its speed is known.
  - A skip cancels the rest of a long answer. A read further ahead than the window reaches does the same.
  - When more connections are tried, they take over what comes after the next window's worth. Its own connection may only bring what is still wanted from it.
- **While plenty is in hand, an HTTP/2 skip must not wait** (HTTP-D74). That is 4 MiB or what four round trips bring, whichever is more, or half the read-ahead.
  - What the server was allowed to send arrives before the new place, even though its request was cancelled. On HTTP/1.1 closing the connection throws it away. On a real server, 130 ms away
    with a buffer of 180 MiB, 5 to 14 MiB were on their way at each skip, and the first byte took 400 to 460 instead of 150 ms.
  - A ping on the film's own connection waits behind the same data, so it shows how long the answer to a skip would wait. One goes out ten times a second at most. If it takes over 1.25
    round trips and 5 ms, the window shrinks by as much, down to half at once and to 256 KiB in all. If it is quicker, the window grows by a tenth. It begins with one round trip's worth.
  - The first ping after a smaller window still waited behind what came before, so it doesn't count.
  - A ping is late after a lost packet as well, and with less under way it would not be any quicker. Then the connection was silent for most of the delay. Behind other data it never is.
  - A skip also asks for its first 64 KiB on the connection that rests, if the other one had more than that to bring. That one brings the rest, which is why both get a request. It helps most
    when a packet was lost, because then everything on the film's connection waits. Not below 512 KiB per round trip, where 64 KiB would take the line for too long.
- **Refilling a full buffer:** when 2 MiB or half the read-ahead are missing, or at least one piece and 200 ms have passed. After longer pauses many servers slow a connection down.

## How many connections

One, and a second in reserve. One keeps everything in order, and on a clean line several only compete with each other. Three and then eight are **tried** when

- the speed fell below 65 % of the best for two stretches in a row (one connection only), or
- less than 1 MiB or a quarter of the read-ahead was in hand for one second and at least eight round trips, and it didn't grow. A skip starts this time again, or
- what is in hand has been falling for two stretches and will be gone within ten seconds.

On HTTP/1.1 three connections are open anyway: one for the film, one for the end of the file, one for the next skip. So the first step costs nothing.

**First the line is asked whether it is full.** After a skip a player reads as fast as it can, so nothing is in hand for a while on any line that is not much faster than the film. If the
line is simply full, more connections only compete with each other and with the first one: on a clean line with 20 Mbit/s the first 256 KiB after a skip took 0.8 instead of 0.25 s. The
speed alone doesn't show the difference, since a server that limits each connection is just as steady. The time of a small request on a connection that rests does:

- On HTTP/1.1 one byte, the last one the reader got, because the server has just read that. On HTTP/2 a ping.
- It takes over 1.25 times as long as when nothing is under way, and at least 5 ms longer (on a round trip below 10 ms, 1.5 times as long): it waits in the same queue as the film. The line is
  full, no trial. Ask again after 2 s, then 4, up to 15 s.
  - The limit was 1.5 times until 2026-12-27. But the queue can be short on a full line, see [the numbers](#a-line-that-is-hardly-faster-than-the-film).
- It is as quick as ever: packets get lost, or each connection is limited. The trial starts.
- No answer for a second and eight round trips, or no connection that rests: the trial starts without knowing. With three in use nothing rests, so before eight are tried it is one second as
  above, or two if the last six round trips or two stretches brought about the same, and five after a trial has failed.
- Routers that keep a queue for each connection hide a full line. Then the trial finds out, as before.

**In hand** is what can be read without waiting: up to the first gap, at the place that has the least. What is under way doesn't count, nor does what lies behind a gap.

A stretch is at least four round trips and 100 ms. Stretches in the three round trips after a skip or a change don't count, nor do those in which nothing more was wanted. No trial starts
while the speed rises quickly, that is, while a stretch brings over 1.5 times as much as the one before. The comparison would only show that. It has to be quick, because a server that takes
a longer round trip for a full line leaves its quick start and then sends only 5 % more per round trip, which is 22 % per stretch. With 200 ms and 100 Mbit/s that takes ten seconds, and with
a limit of 1.2 times the reader waited for all of it.

- **More are kept** if they carry over 1.5 times as much after two stretches, or 1.2 times after four. If the reader still lives from hand to mouth and what it has didn't grow, eight follow at
  once. Fewer are tried again after a minute.
- **A full line is remembered for one comparison.** When the answer to the question above came late, the reader notes the speed. If several connections are tried later, they are compared
  with that, unless one connection brings more right now. When a skip makes a router's buffer overflow, the connection needs up to two seconds to recover. The line is empty when it is asked
  then, and any number of connections looks better than one. On a real 20 Mbit/s line 2 of 32 runs ended with eight connections that way, and all later skips were slow. It counts only once,
  because the line may have changed.
- **They are given up** if they carry less than 0.8 times as much after two stretches. Otherwise the trial goes on until plenty is in hand: three seconds of what the line brings, or half the
  read-ahead. Going back costs time, because a connection that shared the line needs a second or more to take all of it. Then the few are looked at again for two stretches, since they may
  just have been lucky before. If they reach 1/1.3 of the speed of the many, they stay. If not, the many stay for now, and fewer are tried again soon.
- **A skip** ends a trial if two stretches are over or enough was in hand at some time since it began, unless it carried over 1.2 times as much. The few connections in use before are warm,
  and there is no hurry to find out. Ending it at once when enough is in hand was worse: with lost packets the film then stood still for up to 9.6 s, because the reason for the trial was
  still there.
- **Fewer are tried** when plenty is in hand, and may take their time as long as that lasts. A skip in the middle returns to the number that is known to be good.
- After a trial that changed nothing the next one waits 2 s, then 4, up to 15 s. If the line is as fast as ever, it is at least 40 round trips, and up to a minute.
- When the round trip turns out to be 1.5 times longer than thought, a running trial ends. Too little was asked until then, so what came says nothing about the connections.

**A trial only tells something if the new connections get work.** At first they hardly did. What the first connection had been asked for before filled the window, so the others waited, the
comparison showed no gain, and the film stood still on lines where more connections would have helped. So:

- Each connection counts with no more than it should have under way (see above). One that has nothing to do always gets a piece.
- If the connection that has to bring the next bytes needs more than eight round trips for what it was asked, and another one is at least as fast, it keeps three round trips' worth. The
  others get the rest. On HTTP/2 the answer is cancelled. HTTP/1.1 can't take a request back, so the connection closes after its part and a new one takes its place. It also closes if its
  part had already come, because the answers behind it still arrive there. That is only worth it for the next bytes: shortening every long answer closed up to 88 connections in 25 seconds.

New connections are opened at the same time, without holding anything up. If they fail, the film goes on with those that work.

## The first requests

**On new connections to a server that is known to answer at once, the opening asks for the first and the last 64 KiB of the file, and for the rest when the demuxer says where that is**
(HTTP-D77, 2026-12-24). A new connection brings about 14 KiB in its first round trip and twice as much in each one after that, and everything asked before comes first. HTTP/1.1 can't take a request
back. So a film that was resumed waited for up to 1.25 MiB that nobody needed.

- After the first answer begins, the reader waits a quarter of a round trip, from 10 to 50 ms, for the demuxer to say where it goes on. It costs nothing on a distant line, because the first
  64 KiB need two more round trips. A read that waits for something is asked for at once.
- Then as much may be under way as comes in 100 ms and the server's own time, from 128 KiB to 1 MiB, at the start of the film or at the place it goes on. This ends when so much has come, or
  when a round trip brings no more than the one before. Without it, only twice what had come before was asked for, and the first MiB of a normal start took 1.8 instead of 1.3 s.
- In all other cases the first requests stay large:
  - **Connections are left from the last film.** They still bring much at a time, so a small request only costs another round trip: a resume took 468 instead of 330 ms, and after 8 s of
    rest 610 instead of 486 ms.
  - **Each request takes long**, as with some CDNs. There one long answer is better than several short ones, and the way to the origin gets fast only during a long one.
  - **Nobody knows the server yet.** With small requests the first film would start sooner from most servers, but later through a CDN: 1.25 instead of 1.03 s for its first MiB.
  - **The app says that an MP4 plays from the middle**, see [below](#an-mp4-from-the-middle).
  - **The last film from this server came without announcements**, because the host has its own demuxer. Then nobody says where the index is, and more of the end is the better guess. The
    Xbox showed it: with small requests a film whose index begins between 64 and 256 KiB before the end started 0.1 s later. See the second table.

On a real server 130 ms away, until the first picture / the first MiB, in ms. New connections, a server used before, medians of 9 openings and of 3 runs:

| | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| Resuming an MKV | 1262 / 1617 | **1067 / 1449** | 1166 / 1547 | **1069 / 1397** |
| Starting an MKV | 547 / 1507 | 574 / **1349** | 505 / 1333 | 509 / 1337 |
| Resuming an MP4 | 1267 / 1429 | **1182** / 1417 | 1357 / 1666 | **1252** / 1635 |
| Starting an MP4 | 984 / 1411 | **801 / 1275** | 1011 / 1353 | **950** / 1422 |

A host without announcements that reads 110 KiB of header, the whole index at the end and then the place to go on, on the same server and new connections. Until the index is complete / the
first picture, medians of 9 openings (2026-12-24):

| | HTTP/1.1, small | large | HTTP/2, small | large |
|---|---|---|---|---|
| Index of 177 KiB | 1225 / 1438 | **1023 / 1200** | 1308 / 1538 | **1057 / 1295** |
| Index of 400 KiB | 1226 / 1418 | 1206 / 1389 | 1584 / 1871 | **1136 / 1319** |

**On the Xbox** (Series X, Bale with FFmpeg, no connection used for over 45 s, resumed at 25 minutes, 4 rounds per film, the versions in turn, 2026-12-24). Opening in ms, median (range), before
HTTP-D77 and with all changes up to this measurement:

| | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| Film 1 | 2326 (2137 to 2338) | **1899** (1816 to 1960) | 1975 (1922 to 2126) | 1821 (1791 to 1937) |
| Film 2 | 1882 (1875 to 1975) | **1820** (1806 to 1870) | 1882 (1830 to 1896) | **1762** (1716 to 1802) |

Bold where the ranges don't overlap. All 32 openings played. With small first requests in every case, one of them had been 0.1 s later than before. Openings on kept connections, skips and
poor lines were not measured in this round.

An earlier round with 6 openings gave the same picture for HTTP/1.1, apart from resuming the MP4, which was level.
With kept connections 24 resumes per version took 458 and 466 ms. Through a CDN in front of the real server the reader found the server slow in all 16 cases, so there its requests are the
same as before.

### The index at the end

**A resumed MKV needs little of its start, but the whole index at its end before it knows where to go on** (HTTP-D100, 2026-12-28). With connections left from the last film, the fastest one was
busy with up to 1 MiB of the start that nobody needed. The end came over the next one, which often had to gain speed first. On a line with a round trip of 130 ms the index took 400 to 650 ms
that way. With `PlaysFrom::MiddleIndexAtEnd` the end gets the fastest connection.

Until the first picture when resuming a film of 6.6 GB with 78 KiB of index, in ms. Simulated lines, nginx, medians of two rounds with 3 or 4 openings each, the second at other places in the film:

| Round trip, speed | HTTP/1.1, kept, without | with | HTTP/2, kept, without | with | HTTP/2, new server, without | with |
|---|---|---|---|---|---|---|
| 26 ms, 100 Mbit/s | 180, 184 | **144, 145** | 200, 197 | **150, 148** | 199, 211 | **174, 178** |
| 60 ms, 25 Mbit/s | 354, 432 | **304, 305** | 416, 374 | **326, 339** | 467, 478 | **403, 418** |
| 90 ms, 200 Mbit/s | 548, 551 | **279, 247** | 388, 392 | **278, 282** | 646, 659 | 574, 657 |
| 130 ms, 100 Mbit/s | 535, 790 | **291, 292** | 557, 544 | **402, 405** | 1030, 938 | **814, 813** |

- Over HTTP/1.1 a new server makes no difference (within 18 ms), because new connections are all equally slow. A server that was used before gets small requests either way.
- It is the wrong choice for everything else. From its start the same film came 280 ms later, and an MP4 with its index at the front 300 ms later (130 ms, 100 Mbit/s,
  kept connections). So the host has to say it.
- **A real server didn't confirm it.** On the Xbox, over HTTP/1.1 through a content delivery network and right after the same film (2026-12-28, 8 starts each, both films with their index at the
  end): one film resumed after 1317 ms instead of 921, the other after 1010 instead of 1052, which is within the noise. In the slower one a single read waited 0.14 to 0.46 s, mostly as long as
  the whole opening. Why is not known yet. So the C interface doesn't use this setting, and the [host guide](host-guide.md) only advises it after a measurement.

### An MP4 from the middle

**A resumed MP4 needs its index, which can be large, and then another place. With 64 KiB of the start it goes through that index on connections that are still slow** (HTTP-D101,
2026-12-28). `PlaysFrom::Middle` keeps the first requests large on a server that was used before: up to 1 MiB of the start and 256 KiB of the end, as on every other server.

First picture in ms with 64 KiB and with the large request, medians of 6 (two hours) and 12 openings (ten minutes) at different places. The server was used before, and its connections are
gone. HTTP/1.1 is nginx, HTTP/2 is Caddy:

| Film | Line | HTTP/1.1 | HTTP/2 |
|---|---|---|---|
| Two hours, index of 2.7 MB | 90 ms, 200 Mbit/s | 854 → 815 | 1032 → 855 |
| | 130 ms, 100 Mbit/s | 1223 → 1109 | 1370 → 1250 |
| Ten minutes, index of 0.5 MB | 90 ms, 200 Mbit/s | 890 → 851 | 1117 → 942 |
| | 130 ms, 100 Mbit/s | 1266 → 1252 | 1521 → 1356 |

- The long film gained in two earlier rounds as well. The short one over HTTP/1.1 is uncertain: its first round showed no difference.
- **From its start the long film came 84 and 156 ms later** with the large request, so this is only for the middle. There the film itself is what is needed next, and the demuxer says early where
  it is.
- A resumed MKV needs little of its start. For it the small requests stay right.
- On the Xbox with the real server, the two-hour film showed no difference beyond the noise of about 0.1 s: 1286 ms instead of 1224 with kept connections, 2691 instead of 2721 with new ones
  (8 to 10 starts each).

## Which connection, how large a piece

- **With one connection in use, round trips are counted** (HTTP-D73). A server starts with about 14 KiB and sends twice as much in each round trip that follows. So what a connection has
  carried since it last rested tells what its next round trip can bring: 14 KiB more than that, up to what the line brings. The request goes where it needs the fewest round trips, with
  what is still to come there in front of it. On HTTP/2 only part of that is in front, because the server takes turns: what is under way, as much again, and a frame or two.
  - An index page counts with its first 16 KiB, because these say where the next page is. A film request on HTTP/2 counts with 1 MiB, about what a player needs to go on. Counted with only
    64 KiB, a skip went to the resting connection too often, and the slowest tenth took a quarter longer.
  - Data of the last place that still comes shares the line with the new place, whatever connection that takes. So on a full line a skip on HTTP/2 stays where it is.
- With several connections in use, the next piece goes to the one that would finish it first: what is still to come on it, a round trip, the server's time per request, and 1.5 round trips
  more for one that has carried less than 256 KiB or nothing for a second.
- **Long parts of an index go out in pieces** of three times what the connection brings in its next round trip, from 64 KiB to 1 MiB. In one request, 1 MiB for later held up a page that
  was needed at once. They wait while as much as should be is under way. Neither holds when a read waits for the part, or on a server that needs time for every request.
  - A skip can go on only when all of the part is there. So it goes out in one piece, up to 1 MiB each, and counts in full when a connection is chosen.
  - Once enough of the film is in hand (4 MiB or half the read-ahead), only the index counts for this. On HTTP/2 the film's long answer always has more to come than the window, so the parts
    would wait until a read needs them.
- A piece is a quarter of a connection's share of the window, from 64 KiB to 2 MiB (HTTP/2: 1 MiB), and no more than the connection brings in two round trips. Otherwise the reader waits for
  a large piece on a slow connection.
- On HTTP/1.1 a server that needs time for every request gets pieces of at least four times what it could send in that time.

## A connection that gets stuck

A connection can lose its speed right after it was asked for a lot. The reader then waits for exactly those pieces, and the other connections get nothing to do, because all together
may only have so much under way. That made the first try with four connections look useless in one run out of four, and the film stood still for 3 to 4 seconds.

- With several in use, the one that has to bring the next bytes is suspicious if it has said nothing for five round trips and at least 300 ms while another one brings data.
- **It is not closed at once, though** (HTTP-D80). The server may just need seconds for this part of the file, for example when it has to fetch it from cloud storage, and a new request starts
  from the beginning. So another connection is asked for the same 64 KiB, and the first request stays in place. If the other one brings them, the silent connection is replaced. If both stay
  silent, it is the file, and the wait is four times as long as usual before anything is given up. If no other connection has room for the question, the silent one is replaced after 1.5
  times the usual wait. A new connection that never brought anything gets no such patience: the server may not want that many.
- With only one in use, that holds just for one that never brought anything, such as a new reserve: a server can accept a connection and leave it at that.
- It is also replaced if it owes more than it brings in eight round trips (at least 300 ms' worth and 256 KiB), another one has room for its work and is over three times as fast.
- Not while enough is in hand, and not before five round trips and 300 ms have passed since its oldest request. Without that, a new connection to a slow server was replaced before its first
  answer could come. If the same place was given up before, it gets twice the time, because a server can need longer for one place than for others.
- Any other connection may take its time. Closing it would only throw away what is on its way.
- What it brought most recently counts, whichever is more: the last round trip, the running one, or the mean of the last five and at least 300 ms. The mean alone closed new connections
  that were still speeding up, over and over. And with five round trips of 20 ms, a way that suddenly got longer made the only fast connection look stuck.

## When nothing arrives any more

A router can forget all open connections without either end noticing. And after a break in the line, the next attempt to send a lost packet can still be seconds away.

- **When it counts as silence:** after a second or eight round trips, whichever is more. The server's own time comes on top once, and not at all for an answer that has begun. It was in every
  one of the eight round trips before, and a dead connection to a server with 50 ms and 0.3 s per request was noticed after 2.8 s instead of 1.
- When bytes are due and nothing comes on any connection for that long, a connection that rests is asked for the next 64 KiB too. The first request stays in place.
  The server may just need time to read the file.
- If the second connection stays silent too, a new one takes its place and gets the same question. Each time the reader waits twice as long, up to four doublings. If none rests,
  the connection that owes the next bytes is replaced instead.
- **A connection that is replaced takes the old ones with it:** all that have rested since before it fell silent. Whatever cut it off has most likely cut them off too. Trying them one after
  the other took a second or more each time.
- As soon as data comes, the wait starts over. A connection that still owes the next bytes and has been silent for that long while another delivered is replaced,
  even with plenty in hand.
- **Every further try for the same place gets twice as long.** The server may need seconds for one part of a file, for example when it has to fetch it from cloud storage first, and every new
  request starts from the beginning. With several connections in use, such a part was asked for again every second as long as the others delivered, so it never came.
- **A question can be taken back,** by a skip for example. Then the reader no longer waits for its answer and goes on to the next step. Before, it could wait forever when all connections
  were busy (found by the simulator).
- After a skip, any connection that has been silent for so long is replaced, even if nobody needs its bytes any more. Otherwise the request for the new place could go there and wait too.
- While a connect goes unanswered, another attempt starts every second. The first to connect wins.

## Servers that need time for every request

A content delivery network (CDN) may ask the server behind it for every range. Then each request costs a round trip to that server, 100 to 300 ms, before the first byte. Several requests on
one HTTP/1.1 connection don't help, since the answers are made strictly one after another. Small pieces are mostly pauses then. This is how it works on HTTP/1.1, the differences on HTTP/2
follow below.

- A server counts as slow if its own time is at least 8 ms and a quarter of the network's round trip. A request that waits its turn can be ready before the last answer has arrived, so it
  hides that time. That is why the time from the first answers holds until a faster answer comes.
- **A way that got longer looks the same at first.** Too little is under way then, so there are pauses between the answers as well. When the last six answers all came late and each began
  after a pause, the reader first believes in a longer way and asks for more. That ends such pauses. If six more are still at least a quarter as long, it is the server, and its own time is
  what a whole answer takes now, without the round trip from before. The pauses themselves would say too little. Without this step the reader took the server for slow, and in one of six
  runs a skip came 2 s late.
- Two connections take turns, and one stays free for the next skip. The next request goes out as soon as what is still to come fits into one round trip, so its answer follows without a pause.
  An answer can be so short that this moment comes before its first byte. Then it is worked out from when the request was sent, and a timer wakes the planner.
- **With 4 MiB in hand there is time.** Then a request asks for what comes in 150 ms, from 1 to 8 MiB, and gets to the CDN about 15 ms before the last answer ends there. So a skip has little
  old data in its way, and it meets a CDN that is ready for it. A CDN keeps a few connections to the server behind it, and always takes the one that came free last. With one request after
  the other that is always the same one. The second connection rests, slows down, and is the one a skip gets: the first 256 KiB then took 370 to 550 instead of 140 ms. Two that overlap a
  little keep both of them fast and one of them free. With two long answers side by side neither is free, and a skip has to wait for a third one. Even the last refill takes two requests.
- That calm ends when over 3 MiB of what was in hand are gone, until it has grown by as much again. One connection at a time can be too little when packets get lost, and the reader would
  only have noticed with 4 MiB left.
- **Speed for this is what comes between the pauses**: the most within each of the last network round trips, without the best three tenths of them. An average contains the pauses. Requests
  sized by it are too short, which makes more pauses, and so on. The very best says too much: what a CDN could not pass on because of a lost packet comes all at once later, much faster
  than the server behind it sends. With 40 Mbit/s behind the CDN that gave three times the real speed, so two answers ran side by side most of the time, and a skip had to compete with
  up to 2.6 MB of old data.
- **After a skip, one request of 4 MiB.** With less, a second one has to wait for the server while the reader still needs everything.
  - If less than 1 MiB was read at the last place, only one round trip's worth, from 1 to 4 MiB. After several skips in quick succession the 4 MiB of each place were in the way of the next:
    the first 256 KiB took 980 instead of 430 ms behind a slow upload, and 470 instead of 190 ms on a server that needs 100 ms per request.
  - Asking for so little every time makes single skips slower: 4 MiB behind the slow upload in 1.9 instead of 1.5 s, because one warm connection gains speed sooner than two that share the
    work.
  - Later requests ask for twice a round trip's worth, or as much as was read since the skip, from 1 to 2 MiB. After 2 MiB without a skip up to 16 MiB, but no more than comes in a second,
    pauses included. All that until enough is in hand.
- A skip leaves the old requests to run out if they need less than 0.6 s or four round trips, pauses included, or are smaller than 2 MiB. Otherwise their connection is closed. That is
  expensive: a CDN then closes its connection to the server behind it as well, and the next request needs a new one, which costs a round trip to that server and starts slowly. But 8 MiB of
  old data on a slow line hold up the new place for seconds.
- **More connections are tried later here.** Most often such a server simply has a slow upload, and the question whether the line is full can miss that, because the queue is behind the CDN.
  But a full line delivers all the time, while a connection held back by lost packets brings one burst per round trip and is silent in between. So the pauses are counted (longer than a
  quarter of the network's round trip and than two packets need). If they took less than 60 % of one of the last two stretches, something on the way was full: then hardly anything has to be in
  hand for twenty round trips instead of eight, and a lower speed alone is no reason to try. In the simulator the better of two stretches had at least 65 % pauses in films that lost
  packets held back, and at most 61 % behind a slow upload. One stretch is enough, because where one long answer ends and the next begins there is always a pause.

**On HTTP/2 the same rules hold, with answers in place of connections.** A CDN needs a connection to the server behind it for each open answer, so two follow each other there as well, and
the first one after a skip is as long as on HTTP/1.1. What differs:

- A cancelled answer costs the CDN its connection to the server behind it, like a closed one on HTTP/1.1. So old answers may run out within the same limits.
- **The window only counts the round trip of the network**, 1.5 times what comes in it, plus 5 ms' worth. While the server works, nothing is on the line. With its time counted in, all of that
  was old data in the server's send buffer that a skip had to wait for: with 300 ms per request the first 256 KiB took 680 instead of 450 ms. Twice the round trip made the first byte up to
  30 ms slower than 1.5 times. With 1.2 times more skips behind a CDN were slow.
- The server's time comes from the first answers, and only a quicker one changes it. On HTTP/1.1 the pause between two answers shows it again and again, but here they don't wait for each
  other.

## Results

Measured on 2026-12-22 and 23 in real time: a local server with the kernel's own TCP over a shaped line, six skips per run. "Before" is the reader without these rules: three connections on
HTTP/1.1, a fixed window on HTTP/2. The numbers are milliseconds after a skip until the first byte, 256 KiB, 1 MiB and 4 MiB (medians, three to eight runs).

| Line | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| 10 ms, 100 Mbit/s | 22/44/111/381 | 22/42/108/374 | 88/112/212/465 | 35/56/123/384 |
| 50 ms, 100 Mbit/s | 72/130/196/460 | 72/98/164/427 | 172/193/262/605 | 92/114/180/444 |
| 50 ms, 20 Mbit/s | 104/246/578/1905 | 106/256/590/1915 | 280/389/830/2124 | 150/260/590/1911 |
| 130 ms, 300 Mbit/s | 136/190/245/438 | 145/222/268/498 | 146/154/257/598 | 164/172/248/430 |
| the same, starts slowly after a pause | 148/273/334/465 | 152/392/392/514 | 151/160/258/612 | 198/208/256/446 |
| 200 ms, 50 Mbit/s | 300/350/504/1042 | 226/304/490/1034 | 274/319/477/1327 | 256/297/436/976 |
| 136 ms, 500 Mbit/s, in bursts | 162/190/314/577 | 168/178/226/906 | 178/185/218/692 | 164/220/380/658 |
| the same, 0.01 % lost | 174/466/641/1814 | 182/338/668/1216 | 587/686/1170/2968 | 224/370/534/981 |
| 50 ms, 100 Mbit/s, 0.02 % lost | 52/144/241/664 | 72/135/208/482 | 205/268/584/1290 | 96/177/247/514 |
| 0.2 % lost | 53/466/1548/5366 | 140/240/364/859 | 416/808/1725/4404 | 193/366/498/994 |
| 1 % lost | 79/1110/3551/13568 | 263/583/878/2104 | 765/1870/3170/9633 | 371/718/1060/2066 |

| Slow server | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| CDN 26 ms away, server 104 ms behind it | 135/257/419/610 | 139/163/192/448 | 139/146/212/529 | 144/158/223/486 |
| the same, 100 Mbit/s | 139/176/281/734 | 140/168/274/578 | 157/187/268/730 | 180/226/350/618 |
| the same, 0.02 % lost | 138/224/370/780 | 137/173/276/532 | 208/253/441/1385 | 146/250/500/806 |
| 50 ms, 100 ms per request | 158/182/307/663 | 157/181/287/641 | 204/226/291/730 | 197/224/290/558 |
| 50 ms, 300 ms per request | 356/380/464/1047 | 357/382/488/989 | 358/380/447/1092 | 401/443/514/802 |
| CDN 60 ms away, 40 Mbit/s behind it | 270/384/724/1942 | 256/406/622/1425 | 256/524/1382/3056 | 279/388/628/1316 |
| the same with 100 Mbit/s and 0.05 % lost | 218/524/1132/2729 | 230/388/684/1690 | 231/382/857/2594 | 444/862/1229/1700 |

**Films.** Seconds without a picture in 25 s of film, two runs each:

| Line | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| 80 ms, 0.1 % lost, 30 Mbit/s of 100 | 16.9, 13.4 | 0, 0 | 20.6, 10.5 | 0.2, 0.4 |
| 80 ms, 0.5 % lost, 15 Mbit/s of 100 | 19.7, 16.3 | 1.2, 0 | 17.7, 20.0 | 0, 0.2 |
| the same, 100 ms per request | 17.0, 17.8 | 2.7, 2.2 | 18.5, 15.8 | 1.9, 2.2 |
| CDN, 0.1 % lost, 30 Mbit/s | 5.9, 6.9 | 1.2, 0 | 0.5, 3.7 | 0, 0 |

**Against three connections with pieces of a fixed size,** as a simpler reader does it. "Late" is how much later than planned the picture came in 45 s of film, "skip" the time until the first
picture and until half a second of film is there (medians of six skips). HTTP/1.1, two runs each:

| Line | Film | What | three connections | before | now |
|---|---|---|---|---|---|
| 100 Mbit/s, the round trip rises from 20 to 200 ms | 40 Mbit/s | late | 0.6, 0.6 s | 0, 0 | 0, 0 |
| 100 Mbit/s, 80 ms, 0.1 % lost | 30 Mbit/s | late | 18.1, 17.4 s | 32.7, 34.7 s | 0, 0 |
| the same | 15 Mbit/s | late | 5.5, 1.7 s | 22.3, 17.7 s | 0, 0 |
| the same with 0.02 % lost | 30 Mbit/s | late | 0.1, 0 s | 8.5, 12.3 s | 0, 0 |
| 100 Mbit/s, 130 ms | 60 Mbit/s | late | 3.6, 0 s | 0, 0 | 0, 0 |
| the same | 60 Mbit/s | skip | 484/819, 417/766 ms | 208/461, 203/457 | 264/517, 260/515 |
| 25 Mbit/s, 60 ms | 15 Mbit/s | skip | 1430/1430, 1282/1282 ms | 217/477, 215/475 | 205/473, 203/472 |
| 200 Mbit/s, 130 ms | 40 Mbit/s | skip | 283/284, 301/370 ms | 205/349, 217/362 | 211/355, 260/405 |
| 100 Mbit/s, 20 ms | 40 Mbit/s | skip | 281/546, 257/463 ms | 88/263, 76/242 | 87/273, 76/248 |
| 100 Mbit/s, 80 ms, 0.1 % lost | 15 Mbit/s | skip | 747/968, 1369/2321 ms | 563/1728, 460/1423 | 340/481, 328/402 |

Only on the fast, distant line do three connections bring the first half second of film sooner.

**Far away.** The first skip comes right after opening, the next ones every 1.5 s, with a 40 Mbit/s film:

| Line | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| 200 ms, 100 Mbit/s | 218/326/402/776 | 222/288/393/770 | 251/274/376/966 | 253/284/367/737 |
| 300 ms, 50 Mbit/s | 370/500/647/1207 | 344/712/858/1433 | 403/448/610/1484 | 370/412/567/1133 |

**Lines that change** in the middle of such a film. Two runs per protocol, six on the first line, each with six skips after the change:

| Change | What | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|---|
| 20 to 200 ms, 100 Mbit/s | the picture comes late | 3.2 s every time | 0.01 to 0.06 s, once 0.2 | up to 0.35 s | the same, right after the change up to 0.35 s |
| 20 to 100 ms, 100 Mbit/s | the picture comes late | 1.3 to 2.5 s | 0.04 s at most | 0.01 s | 0.04 s at most |
| | 4 MiB after a skip | 1.24 to 1.60 s | 0.46 to 0.54 s | 0.57 to 0.82 s | 0.46 to 0.49 s |
| 100 to 50 Mbit/s, 50 ms | the picture comes late | 0.02 s at most | the same | up to 0.65 s | 0.02 s at most |
| | 4 MiB after a skip | 0.78 to 0.83 s | the same | 1.05 to 1.28 s | 0.77 to 0.84 s |
| 200 to 20 ms, 100 Mbit/s | 4 MiB after a skip | 0.38 to 0.41 s | the same | 0.41 to 0.58 s | 0.38 to 0.42 s |

With 200 ms, 4 MiB after a skip take 0.7 s, and the worst of 72 skips took 1.3 s. At the very moment of that change the film can stand still for up to 0.5 s.

**A line that goes dead** for 4 or 12 s: playback stops for 2.4 to 5.1 and 10.2 to 12 s, once for 18 s. Before, it was up to 21 and 31 s. About 1.8 and 9.8 s can't be avoided.

**Dead connections and slow parts** (2026-12-24, simulator, 6 to 40 runs per case, time until 4 MiB are there after a skip or without a picture):

| Case | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| D2, a router forgets the connections, 300 ms per request: 4 MiB, slowest tenth | 6.2 s | 1.4 s | 5.8 s | 1.8 s |
| D3, the same in the middle of a film: average time without a picture | 2.9 s | 0 s | 1.8 s | 0.6 s |
| C1, cloud storage, 1 to 3 s for each new part: 4 MiB, median | 2.67 s | 2.54 s | 2.67 s | 2.54 s |
| the same, the worst run | 6.0 s | 4.4 s | 5.6 s | 4.5 s |
| I2, only the first answer is slow, 20 Mbit/s: 4 MiB, median | not affected | | 2.2 s | 1.9 s |

All other cases stayed the same within their usual variation. What is left in the worst runs of C1 to C3 comes from lost packets, not from starting over.

**A real server** 136 ms away, five runs with six skips each: directly on HTTP/1.1 170/386/448/756 before and 174/328/370/615 now, on HTTP/2 470/494/568/1132 before and 334/342/405/608 now. Through
a CDN in front of it, which only speaks HTTP/1.1, 175/186/219/412 and 181/191/224/480, and the film opens in 0.29 instead of 0.65 s.

**A film that is still loading** (HTTP-D71, D73, D74; 2026-12-24). The tables above are from before these rules, and in them the film was completely loaded at every skip. With a buffer of
180 MiB, as on the Xbox, it is not. First byte, 256 KiB, 1 MiB and 4 MiB in ms, medians of twelve skips:

| Line | HTTP/1.1 before | now | HTTP/2 before | now |
|---|---|---|---|---|
| 130 ms, 200 Mbit/s, still loading | 132/147/180/431 | 131/143/176/430 | 166/178/254/472 | 147/160/237/476 |
| 50 ms, 100 Mbit/s, still loading | | | 76/98/164/429 | 70/97/162/432 |
| 10 ms, 100 Mbit/s | | | 31/63/132/395 | 24/42/108/372 |
| 50 ms, 100 Mbit/s | | | 85/107/173/437 | 55/82/148/412 |
| 50 ms, 20 Mbit/s | 106/255/584/1911 | 108/225/557/1884 | 150/260/591/1913 | 140/236/566/1886 |
| 130 ms, 300 Mbit/s | 136/216/256/486 | 132/202/239/473 | 197/204/243/481 | 132/150/222/429 |

Lines with lost packets are the same within the spread. HTTP/2 needs 30 to 40 % less processor time in these runs.

On a real server, 130 ms away, with the film still loading (24 skips each, HTTP/1.1 and HTTP/2): 152/183/254/394 and 155/200/287/366 for the first byte, 64 KiB, 256 KiB and 1 MiB. Two
hours of that line vary by more than these rules change: five versions in turn, 32 skips each, had 256 KiB after 292 to 350 ms. In 2 of 100 skips on HTTP/1.1, with every version, something gets stuck
for one or two seconds.

**What got slower**, and is accepted:

- 4 MiB after a skip on a fast, clean and distant line (0.5 instead of 0.44 s at 300 Mbit/s, 0.9 instead of 0.6 s at 500 Mbit/s). Three connections start with three times as much.
- A skip in a film that needs more than half of a distant line, by 0.05 s (60 of 100 Mbit/s with 130 ms).
- The first byte after a skip on lines that lose packets (0.14 instead of 0.05 s): it often shares the line with more old data. From 256 KiB on it is much faster.
- The first byte on HTTP/2 comes later than on HTTP/1.1 when the film is still loading at that moment, because old data on the same connection arrives first. From 256 KiB on both take the same.
- Several skips in a row with 300 ms on HTTP/1.1, 1.4 instead of 1.2 s for 4 MiB. The two connections that take turns have only a few round trips each to gain speed. With 200 ms and four
  seconds between skips there is no difference.

**Processor time over HTTP/1.1** (HTTP-D65, 2026-12-24). A film with 40 Mbit/s loads ahead into 180 MiB, on the line without a limit one with 2 Gbit/s. Per GiB, medians of five runs in turn (four in the
last row), on a PC that other jobs used as well. The spread is up to a factor of two, less than the difference on every line with a limit. A wake-up is a voluntary switch of any thread.

| Line, 26 ms | Processor time before | now | Wake-ups before | now |
|---|---|---|---|---|
| HTTPS, 100 Mbit/s | 14.0 s | 8.2 s | 1,016,000 | 279,000 |
| HTTPS, 300 Mbit/s | 8.8 s | 3.7 s | 715,000 | 175,000 |
| HTTPS, no limit or delay | 4.2 s | 2.5 s | 270,000 | 41,000 |
| HTTP, 100 Mbit/s | 33.2 s | 8.4 s | 3,153,000 | 446,000 |
| HTTP, 300 Mbit/s | 19.5 s | 4.0 s | 2,679,000 | 132,000 |
| HTTP, no limit or delay | 1.9 s | 1.5 s | 99,000 | 32,000 |

- Most of it was not reading. Every packet woke the dispatcher, the reader and all resting connections, and they then waited for the same lock.
- Openings, resumes and skips take as long as before: 10 openings, 10 to 35 resumes and at least 160 skips each at 130 and 26 ms with 100 Mbit/s, and 10, 5 and 8 at 60 ms with 10 Mbit/s.
- A pause of 1 ms works the same way everywhere. `SO_RCVLOWAT` would need `unsafe` or another crate, and Windows and the Xbox do not have it. These numbers are from Linux. Where a system wakes threads
  too late for such a pause, the reader notices and stops.
- **Decrypting in place is not worth it.** rustls's unbuffered interface saves about 70 ms per GiB (590 to 520 ms in a program that only decrypts and stores), 1 to 3 % of the reader's time.

**Processor time while watching** (HTTP-D90, 2026-12-25). Opening a two-hour film with 7.4 Mbit/s and playing its first minute, on a line with 50 ms round trip and 100 Mbit/s. Medians of five runs,
the old and the new version at the same time. The processor runs faster when several programs are at work, so these numbers are lower than in the [benchmarks](benchmarks.md#ffmpeg). The last two rows
load 460 MB as fast as the line allows, three runs each.

| Film | Processor time before | now | Wake-ups before | now |
|---|---|---|---|---|
| MKV, HTTP/1.1 | 475 ms | 266 ms | 27,300 | 7,800 |
| MKV, HTTP/2 | 891 ms | 546 ms | 54,500 | 11,100 |
| MP4, HTTP/1.1 | 621 ms | 346 ms | 32,000 | 8,800 |
| MP4, HTTP/2 | 1,097 ms | 667 ms | 62,700 | 12,900 |
| MKV at full speed, HTTP/1.1 | 8.3 s | 6.0 s | 862,000 | 503,000 |
| MP4 at full speed, HTTP/1.1 | 8.8 s | 3.5 s | 896,000 | 272,000 |

- While a film plays, the reader asks for a little more several times a second. These answers were too short for HTTP-D65, so every packet still woke up to three threads. With plenty in hand nobody
  needs the bytes at once, and they gather for 1 to 4 ms.
- The planner went through everything after each small step, although hardly any of them changed something for it.
- At full speed the result depends on how many connections the reader settles on: 2.7 to 3.5 s with one, 6.0 to 7.4 s with several.
- Starts, resumes and skips take as long as before: 8, 8 and 96 of each on five lines (20 to 130 ms, HTTP/1.1 and HTTP/2, MKV and MP4). Resumes vary by a round trip from place to place, so they
  were repeated up to 110 times on some of these lines, with the same result for both versions.

**On the Xbox HTTP-D90 saves no processor time** (Series X, real films from a server 136 ms away, HTTP/2, 2026-12-25). The mark was a quarter less.

| | Before | Now |
|---|---|---|
| Playing at 10.7 Mbit/s, two runs of 101 s | 0.0201 cores | 0.0204 cores |
| Playing at 9.1 Mbit/s, two runs of 42 s | 0.0171 cores | 0.0184 cores |
| Playing at 5.0 Mbit/s, two runs of 42 s | 0.0142 cores | 0.0137 cores |
| Bytes per read | 26 to 28 KiB | 31 to 32 KiB |
| Reads and pauses per second | 75 to 80 | 91 to 95 |
| Until a film plays, median of 12 | 1,768 ms | 1,779 ms |
| First byte after a skip, median of 24 | 144 ms | 139 ms |
| 1 MiB after a skip, median of 24 | 214 ms | 180 ms |

- Windows lets data gather by itself, so a pause seldom joins two reads there and is one more wake-up. The planner does run less often: 65 instead of 80 times per second.
- The difference between two runs of the same version is as large as the one between the versions. A rule that leaves out the pauses where reads are already large would save
  0.001 to 0.002 cores by the time of the reading thread. That is too little to see in a test, so there is none.
- The skips came after a minute of quiet playback. 1 MiB came sooner in each of the three runs: 174 instead of 205 ms, 188 instead of 201 and 189 instead of 236. The slowest took 0.5 s with both.
- No stalls, retries or new connections with either version. Over HTTP/3 other rules apply to pauses: 0.0310 cores before and 0.0329 now.

### A line that is hardly faster than the film

2026-12-27, a film with 7.2 Mbit/s over 50 ms and 14 Mbit/s, nginx, HTTP/1.1. Nine of twelve MP4 runs ended with 12 to 27 connections, and their skips took up to 2.5 instead of 1.1 s.

- About one second after the start the reader asks whether the line is full. The connection has left its quick start early by then and gains one packet per round trip, so its queue is still short. The
  answer took 72 instead of 51 ms, 1.43 times as long, and that counted as "not full".
- Three connections then brought 1.3 times as much, because three windows of the server grow faster than one. The film still lived from hand to mouth, so eight followed.
- How long the answer took on this full line, compared with an idle one, in 48 runs: at least 1.5 times for 138 questions, 1.44 to 1.5 times for five and 1.23 times for one. The five were the first
  question of their run, so with the old limit one run in ten would have started its trial for nothing. With 1 % loss or a limit for each connection, where more connections do help, it was 1.00 to
  1.03 times (9 questions).
- **The new limit of 1.25 is wrong a little more often on a line that is not full.** Ten real servers, 38 to 193 ms away, were asked for one byte 109 times each with nothing else under way. An answer
  above the old limit came in 0 to 18 % of cases, above the new one in 0 to 27 %, on average 2.9 points more. That costs two seconds until the next question. The other mistake costs up to 24
  connections too many.
- With the new limit the reader reaches 98 to 100 % of `curl` with 11, 14 and 20 Mbit/s and 10, 50 and 130 ms, always with three connections. With the old one it was 97 to 100 %, once with seven.
- **It still happens, but seldom:** in 64 runs one ended with six connections, after the answer with 1.23 times, and one with 27, for a reason that is not known. Skips took 1.2 to 1.6 s in that one
  and 0.8 to 1.1 s in all others. The sound never ran dry.
- A smallest window of 256 instead of 128 KiB was tried on the test line of that day and dropped: no gain for skips, and one of four runs opened 26 connections.

**The test line made it look worse at first.** Over plain HTTP the requests waited in the same queue as the film, and the sound ran dry in seven of those twelve runs. On a real line
each direction has a queue of its own, and so it has in `testing/servers` now. There even the old limit went wrong in only one of 16 runs, with five connections. The loss that a test asks for now
applies to plain HTTP too. The [comparison with FFmpeg](benchmarks.md#ffmpeg) uses that line, and its numbers hold: with 50 ms and 100 Mbit/s, resumes and skips of an MKV take as long on the
corrected line, for both programs.

## What the real line taught

- **The simulated lines were too even.** They won on all of them and lost on a real server. Its answers come in bursts, and a turn takes half as long again under load. A line with
  bursts is part of the set now.
- A server's own speed grows slowly there: it takes a delayed burst for a full line and stops doubling early. Time with enough in hand is well spent on letting it grow, so asking for less
  has to wait until the speed is steady.
- Packets are lost there too, a few in ten thousand.
- **The simulated films were always loaded completely when a skip came.** With the Xbox's buffer of 180 MiB a film nearly always still loads, and then the connection is full. The rule that
  leaves less under way with half the read-ahead in hand never applied there. The set has lines with a large buffer now.
- **Two identical programs can be 15 % apart in the middle of 48 skips.** After HTTP-D80 to D82 the first 256 KiB of a skip on a real server looked 30 to 80 ms later in four comparisons.
  In a fifth, an identical copy of the old version took part. Medians of 1 MiB in ms, six runs of eight skips each:

  | | Old | Its copy | New |
  |---|---|---|---|
  | HTTP/1.1 | 290 | 334 | 366 |
  | HTTP/2 | 346 | 364 | 306 |

  A build that reports each decision of these rules made one in 48 skips. They act after 300 ms without data at the earliest, or after a refusal, so they can't move the middle of such times.
  The rules stay. A difference below about 50 ms needs an identical copy next to it, or far more skips.

## Tried and dropped

- One long answer without looking after a sudden drop: when the way got longer right after a skip, the film came up to 4.7 s late. In pieces it was 1.2 s, with the ping it is 0.1 to 0.4 s.
- Waiting for three late pings before believing them: 0.6 s later.
- Half a round trip's worth while enough is in hand: 4 MiB after a skip took 440 instead of 408 ms.
- A window of 1.5 times the amount above made a queue, and one of 1.0 times slowed the line down.
- Judging by the best single round trip: a burst after a lost packet looked three times too fast, and skips waited 750 ms for what was asked too much.
- Always margin 1.2, 1.3 or 2 (see above).
- Trying margin 1.2 whenever the speed is level, and staying with it as long as that is as fast: no gain on top of the limit for the last piece, and without a queue nobody can tell any
  more whether the line is full (see below).
- Several connections from the start: up to 60 ms slower skips on clean lines with four. With three (they are open anyway) films hardly ever stopped on lossy lines, but the first MiB after a
  skip took 353 instead of 157 ms with 20 ms and 100 Mbit/s, because a part of it goes to connections that have rested and start slowly. Letting those fetch what is needed later left gaps
  that nobody filled in time: over 5 s without a picture.
- Two connections that change roles, one for the film and one that has carried enough to be quick after a skip: 1 MiB after a skip took 216 instead of 172 ms with 50 ms, 229 instead of 189
  with 130 ms, and the slowest tenth of 4 MiB 832 instead of 457 ms.
- Four as the first step: a film that just fits the line (30 of 35 Mbit/s, 0.1 s per request) stood still for 3.4 s, with three for 2.0 s. No clear difference elsewhere.
- Taking a gap in the data for a lost packet and starting a trial right then: no gain.
- Asking whether the line is full after half a second and four round trips already: films no better, but on a far line (200 ms) the trial then started while the first connection was still
  getting faster, and 1 MiB after the next skip took 0.7 instead of 0.46 s.
- Slow servers: asking on until three seconds are in hand instead of 4 MiB. Films stood still a third less on lines that hardly suffice, but the first byte after a skip took up to twice as
  long.
- Slow servers: closing what is left from before a skip at one round trip's worth already. The first byte came sooner on one line and much later on two others (4 MiB after a skip 1.4 instead of
  0.8 s), because the CDN had to open new connections to the server behind it.
- Slow servers: giving a line that is nearly as fast as ever more time before a trial, or one whose answers were late. Both missed most of the lines that were simply full, and films with lost
  packets reached 80 % of the best speed just as often. The pauses tell them apart.
- Slow servers: not counting what is left from before a skip as work, starting the next request sooner or later than one round trip before the end, or larger pieces during a trial: no gain,
  or the work spread over more connections behind the CDN and all of them stayed slow.
- Slow servers with several connections in use: keeping one of them free for a skip, or limiting what each has under way. No clear gain on real lines. Letting all of them work until half the
  buffer is full made films with lost packets a little better in the simulator, but skips on such a line up to a quarter slower.
- Judging each connection's own losses. The program can't see them. The operating system can, on every platform in another way.
- Replacing slow connections with new ones, to escape slow growth. Unfriendly to everyone else on the line. Only those that hold up the film are replaced.
- Always waiting two seconds before more connections are tried. With 0.1 % of the packets lost, 14 of 24 films then stopped for up to a second, most of them within the first
  two seconds. With one second it was 1 of 24, for 0.3 s. Always waiting only one made skips 5 to 15 % slower on a clean line that is too slow for the film, until the line was asked first.

## Simulator

A discrete-event simulator in `crates/huitzil-transport-http/src/own/sim/` drives these rules in virtual time over modelled TCP lines, servers, CDNs, and HTTP/2 connections. It runs a fast
table-driven regression check in `cargo test` and an ignored `sim_table` test for comparing rule changes across all cases before checking them on real lines.

- **A CDN** shares few connections to the server behind it among its clients, and closes one of them whenever a client gives up an answer. A request that waits for a new one gets whichever
  comes free first. Without that, the simulator judged slow servers wrongly.
- **TCP** follows Linux where it matters here: slow start ends early (HyStart), then a window grows by at least 5 % per round trip until the first loss, and only while it is in use. Lost
  packets are sent again at the pace at which others arrive (RFC 9937), and the timeout starts again with every confirmation and after a probe for a lost tail (RFC 6298, RFC 8985). Before
  that, a connection crawled for seconds once a queue was full, and the table showed skips of 3 to 7 s that don't exist with real TCP. It is still a little stricter: on a line that goes from
  20 to 200 ms, with 1,700 packets of queue, the worst of 288 skips took 2.0 s, and 1.3 s of 72 in real time.
- **It doesn't show everything.** That a skip closed the only warm connection on distant lines came out in real time only. So a rule counts only after it has shown its gain there as well.
