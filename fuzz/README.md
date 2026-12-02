# Fuzzing

This directory contains `cargo-fuzz` targets for untrusted input parsers:

- `hls_playlist` — HLS master/media playlist parsing
- `dash_mpd` — DASH MPD parsing and selection
- `sidecar_json` — task sidecar deserialization

Run them with a nightly toolchain:

```console
$ cargo install cargo-fuzz
$ cd fuzz
$ cargo fuzz run hls_playlist
```

The `Fuzz` workflow runs each target for 60 seconds weekly and on demand.
Corpus and artifacts stay untracked under `fuzz/corpus` and `fuzz/artifacts`.
