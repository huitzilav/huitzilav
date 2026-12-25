# Test media

- `open/`: small synthetic fixtures committed to the repo (see `open/MANIFEST.md`).
- `local/`: gitignored. Holds a manifest of media that exists only on one machine
  and must never be committed (Atmos, DTS-HD MA, DTS:X, PGS, DVB/DVD subtitles,
  Dolby Vision).

## Local sample tests

`crates/huitzil-container/tests/local_samples_tests.rs` reads the manifest at
`$HUITZIL_LOCAL_SAMPLES`, else `test-media/local/samples.txt`. Format: see
`local.example.txt`. Without a manifest, or for a missing file, each test prints
one "skipped" line and passes.

    HUITZIL_LOCAL_SAMPLES=/path/to/samples.txt cargo nextest run -p huitzil-container --test local_samples_tests --no-capture
