# The file reader against real web servers

`run.sh` starts a web server and a command in a network of their own (`unshare`, no root needed), with the kernel's own TCP over a shaped line. Afterwards it counts connections and
requests from the server's log. `check` reads files through the shared reader and compares every byte with the local copy. The results are in [docs/servers.md](../../docs/servers.md).

```sh
export WWW=... WORK=... CERT=... CA=...   # see below
(cd goserver && go build -o "$WORK/goserver" main.go) && export GOSERVER=$WORK/goserver
cargo build --release --manifest-path check/Cargo.toml     # set CARGO_TARGET_DIR first
./run.sh nginx 25 100 1700 0 server-check https://localhost:8443 "$WWW" h2 skips film.mkv 200
AT=5 DO='eval "$RELOAD"' SKIP=1 ./run.sh haproxy 25 100 1700 0 server-check https://localhost:8443 "$WWW" h1 play film.mkv 25 13
```

The protocol is `h1`, `h2` or `h3`. For `h3` the check first opens a small file and learns from `Alt-Svc` that the server has HTTP/3, then runs the test with that knowledge. `http3=` in
its report has to be as large as `mib=`, otherwise a part came over TCP. nginx, HAProxy, Caddy and Kestrel have HTTP/3 here, on the same port over UDP.

nginx also serves the same files over plain HTTP on `http://localhost:8080`, with the same options. [compare/ffmpeg](../../compare/ffmpeg/README.md) uses this.

The numbers are the one-way time in ms, Mbit/s, the queue in packets and the loss in percent.
Requests and answers have a queue each, like on a real line. The queue size and the loss apply to what the server sends.

| Variable | |
|---|---|
| `WWW` | Folder with the films. `small`, `changed` and `young` write files there, so don't run two of these in one folder at once. |
| `WORK` | Folder for logs. `KEEP=1` leaves them there. |
| `BURST` | `'20ms 40ms'`: the line only sends every 20 to 40 ms, and then everything at once, like Wi-Fi |
| `CERT`, `CA` | Folder with `chain.pem` and `leaf.key` for `localhost`, and the root certificate as DER |
| `NGINX`, `NGINX_MAINLINE`, `HTTPD`, `HTTPD_MODULES`, `MOD_SSL`, `HAPROXY`, `LIGHTTPD`, `LIGHTTPD_MODULES`, `CADDY`, `GOSERVER`, `KESTREL`, `TC` | Programs and module folders, if they are not installed |
| `KESTREL_LIBS`, `DOTNET_ROOT` | Folder with Kestrel's native libraries, and the .NET runtime, see below |

| Server | Options |
|---|---|
| `nginx`, `nginx-mainline` | `requests=10` `idle=3s` `connections=2` `status=429` `rate=1m` `record=4k` `sendfile=off` `grace=2s` `proxy` `h1` (neither HTTP/2 nor HTTP/3) `first=370` (the first answer on each connection comes that many ms late, needs `GOSERVER`) `workers=1` `stream=1m` (`http3_stream_buffer_size`), several in one argument: `"nginx connections=1 status=429"` |
| `go`, `haproxy` (in front of the Go server) | How long each answer is held back in ms: `"go 300"`, `"go 1000-3000"` |
| `apache` | One more line for its configuration |
| `lighttpd`, `caddy` | |
| `kestrel` | No reload: `$RELOAD` ends it and it starts again |

| Test | |
|---|---|
| `small` | Files from 0 bytes to 8 MiB, one byte more and less than every likely size of a request |
| `whole <file>`, `skips <file> [count] [seed]`, `resumes <file> [count]` | |
| `play <file> <Mbit/s> <seconds>` | `AT=5 DO=<command>` runs a command after 5 s, `PAUSE=10` stops reading then, `SKIP=1` skips. `$RELOAD` reloads the server. |
| `changed`, `changed x gone` | The file changes while it is open, or goes away |
| `young` | Files that were written about a second ago, which Apache treats differently |

## Kestrel

`kestrel` is a small program that sends files the way ASP.NET Core does, with ranges, an ETag and `Alt-Svc`. It needs .NET 10. For HTTP/3 it needs Microsoft's `libmsquic` (MIT) as well, which
in turn needs `libcrypto.so.3`. Nothing has to be installed: unpack the package `libmsquic` from packages.microsoft.com, put `libmsquic.so.2` in one folder with OpenSSL 3, and name that folder in
`KESTREL_LIBS`.

```sh
dotnet publish kestrel -c Release -o "$WORK/kestrel" && export KESTREL=$WORK/kestrel/kestrel KESTREL_LIBS=...
```

Build it outside of the repository, or remove `bin` and `obj` afterwards.
