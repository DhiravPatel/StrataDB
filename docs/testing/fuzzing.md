# Fuzzing (spec §26.3)

Entry points: `crates/stratadb-fuzz/src/lib.rs` — one function per untrusted
input surface. Contract: no panic and no unbounded allocation for any input.

| Target | Covers |
|--------|--------|
| `wal_frames` | WAL header/frame parsing, valid-frame scanning |
| `wal_recovery` | full WAL recovery over an arbitrary final segment file |
| `segment` | segment open (header/trailer/footer), verify, row decode, Bloom decode |
| `segment_internals` | footer decoder (v1/v2), column decoders and LZ4 decompression **bypassing CRCs** |
| `manifest` | MANIFEST envelope + JSON, BACKUP envelope + path validation |
| `event_codec` | event/batch codec, idempotency record/extension, Bloom extension |
| `query` | lexer, parser, planner and **executor** (tight budgets) on a fixed dataset; error messages stay short and name a place inside the query |
| `json_event` | JSON ingestion mapping (from text and from a parsed value; both must agree) and OTLP/JSON mapping |
| `config` | TOML config parsing and resolution |
| `security_files` | token store loading/verification, audit-log verification |
| `cursor` | pagination cursor decoding (raw text and bodies **bypassing base64/CRC**) and cursors wrapped with a valid version/fingerprint/CRC so fuzzed key values reach the executor's cursor comparisons |
| `sealed` | encryption at rest: sealed-container header and length arithmetic, block authentication, random-access reads, KEYRING framing, full recovery of an encrypted WAL segment (keys of the golden fixture `tests/fixtures/encrypted-v1`) |
| `map_projection` | attribute key projection over a map chunk and `skip_value` (validated like `decode_value`) |

## 1. Stable mutation fuzzing (every test run)
`cargo test -p stratadb-fuzz` mutates real artifacts written by the current
code (WAL segments, segments with Bloom + idempotency extensions, MANIFEST,
BACKUP, token store, audit log, queries, JSON/OTLP, config) with seeded bit
flips, overwrites, insertions, deletions, duplications, truncations, splices
and byte repetition. Default 1 500 iterations per target (a few seconds);
deeper: `STRATADB_FUZZ_ITERS=30000 cargo test -p stratadb-fuzz`.

## 2. Coverage-guided fuzzing (nightly, libFuzzer)
```bash
rustup toolchain install nightly --profile minimal
cargo +nightly install cargo-fuzz --locked
cd fuzz && cargo +nightly fuzz run query -- -max_total_time=300 -rss_limit_mb=2048
```
Seed the corpus with real artifacts first — checksums otherwise reject almost
every mutation before it reaches the decoders (measured: `segment` coverage
140 unseeded vs 1 043 seeded):
`cargo test -p stratadb-fuzz -- --ignored export_corpus` then
`cargo +nightly fuzz run segment corpus/segment -- -max_total_time=300`.
Crashes land in `fuzz/artifacts/<target>/`; every crash must become a
regression test before it is fixed. Add the input to `FOUND` in
`crates/stratadb-fuzz/tests/mutation.rs`, which every test run replays, and a
test of the behaviour next to the fixed code.

CI (`fuzz-smoke` in `.github/workflows/ci.yml`) exports the seeds, then runs
every target for 30 s. `+nightly` is required in this repository:
`rust-toolchain.toml` pins a stable compiler, and a plain `cargo fuzz` uses it
and stops with "the option `Z` is only accepted on the nightly compiler".

`fuzz/` is not a workspace member and has its own `Cargo.lock`. Update it
together with the workspace's (`cd fuzz && cargo update -p <crate> --precise
<version>`), so that both resolve a crate to the same version.

## Campaign log
| Date | Mode | Targets | Result |
|------|------|---------|--------|
| 2026-11-21 | stable mutation, 1 500 iters/target | all 9 | no panics |
| 2026-11-21 | stable mutation, 30 000 iters/target (10 000 for fs-heavy) | all 9 | no panics (≈ 210 k inputs, 109 s) |
| 2026-11-21 | libFuzzer (nightly, cargo-fuzz 0.13.2), 60 s/target, unseeded, rss ≤ 2 GiB | all 9 | **no crashes**: wal_frames 1 058 223 runs, wal_recovery 53 571, segment 39 692, manifest 598 081, event_codec 574 579, query 1 463 325, json_event 1 396 387, config 650 167, security_files 29 769 |
| 2026-11-21 | libFuzzer 120 s, segment format v2, seeded corpus | segment, segment_internals | no crashes: 231 445 runs (cov 1 043), 2 548 570 runs (cov 1 370) |
| 2026-11-25 | stable mutation, 1 500 iters/target (500 for fs-heavy) | all 14 (new: cursor, sealed, map_projection) | no panics |
| 2026-11-25 | libFuzzer (nightly, cargo-fuzz 0.13.2), 300 s/target, 4 in parallel, existing corpora, rss ≤ 2 GiB, max_len 64 KiB (build of `ac11fa6` + doctor changes; ran before the raw-value differential check was added to `map_projection`) | all 14 | **no crashes**: 40 877 057 runs total — wal_frames 4 317 423, wal_recovery 43 206, segment 124 132, segment_internals 5 878 043, manifest 7 513 870, event_codec 1 319 076, query 1 181 595, json_event 6 030 255, otlp_proto 3 147 121, config 3 516 099, security_files 194 562, cursor 2 000 477, sealed 87 168, map_projection 5 524 030 |
| 2026-11-25 | libFuzzer (nightly, cargo-fuzz 0.13.2), 600 s/target in parallel, seeded from real cursors / the encrypted golden fixture / encoded map chunks, rss ≤ 2 GiB, max_len 64 KiB | cursor, sealed, map_projection | **no crashes**: cursor 3 809 397 runs (cov 5 916), sealed 84 416 runs (cov 1 262; each input writes temp files and runs WAL recovery), map_projection 4 307 900 runs (cov 618) |
| 2026-12-26 | libFuzzer in CI (`fuzz-smoke`, run 51984137015), 30 s/target, seeded | the first 12 of 14, up to the crash | **1 crash**: `cursor`, after about 32 000 runs. A cursor claiming 2^64 - 1 returned rows overflowed the count of the next one. That is a panic in builds with overflow checks; in a release build it had no effect, because the count only matters for a `LIMIT`, which such a cursor has used up. Fixed (`FOUND`, `forged_cursor_positions_are_harmless`). `sealed` and `map_projection` did not run |
| 2026-12-27 | libFuzzer (nightly, macOS arm64), 180 s/target, seeded, rss ≤ 2 GiB, on the fix | cursor, sealed, map_projection | **no crashes**: cursor 57 073 and 41 330 runs, sealed 2 987, map_projection 110 597; the crashing input of the run above passes |
