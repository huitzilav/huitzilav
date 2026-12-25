# Contributing

Thank you for looking at HuitzilAV. It is at an early stage and changes quickly.

## Bug reports are welcome

Please open an issue. These help most:

- What you did, what you expected, and what happened instead.
- The version (commit), your system, and whether you use Rust or C.
- **For a file that doesn't play:** the output of `cargo run --release -p huitzil-probe -- --json --packets 20 <file>`, and of `ffprobe` or `mediainfo` for comparison. A small part of
  the file that shows the problem is best, if you are allowed to share it.
- **For a network problem:** the server and its version, how far away it is (ping), whether the app used HTTP/1.1, HTTP/2 or HTTP/3, and what `SharedReader::stats()` or `huitzil-probe --stats`
  says. The probe only uses the default reader over HTTP/1.1.

Please don't post addresses with a login in them, access tokens or the names of private files. `huitzil-probe` leaves out headers, and
addresses too unless you use `--reopen-url`.

Look at the [known issues](docs/known-issues.md) first. Security problems go [another way](SECURITY.md).

## Code isn't accepted yet

Pull requests are closed without a review for now, and that isn't meant unkindly. The interfaces still change a lot, and the project has strict [rules](docs/clean-room.md) about
what its authors may read. How contributions can fit in with that is still open.

If you have an idea or found the cause of a bug, describe it in an issue in your own words. Please don't paste code from other projects.
