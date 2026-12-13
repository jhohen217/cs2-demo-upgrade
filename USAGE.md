# VersionUpgrade 2.0 command guide

[Back to fork changes](README.md)

| Source protocol | Ordinary conversion |
| --- | --- |
| 13948 through 14141 | Upgrade to 14155 |
| 14155 and newer, including 14201 | Preserve the existing format and bytes |
| Other versions | Reject conversion. Plain trimming remains independent of the conversion range. |

## Quick start

Build with stable Rust and Cargo. The Windows executable goes into target/release. Use separate output paths to preserve source recordings.

~~~powershell
cargo build --release --locked -p cs2-demo-upgrade
VersionUpgrade match.dem -o converted.dem --verify
VersionUpgrade matches -o converted --threads 16 --verify --json
VersionUpgrade trim match.dem --round 12 -o round.dem
VersionUpgrade trim match.dem --round 12 --upgrade -o converted-round.dem --json-report round.json
VersionUpgrade trim match.dem --rounds 12-14 -o range.dem
VersionUpgrade trim match.dem --round-list 12,13,14 --output-directory clips --upgrade
VersionUpgrade trim match.dem --ticks 67315-69747 -o window.dem
VersionUpgrade match.dem --out checked
VersionUpgrade verify converted-round.dem --roundtrip-limit 2000
~~~

Round numbers follow the live match after restarts. Earlier labels may include a discarded knife round. Use --dry-run to check ticks before migrating saved selections. Trims can include earlier state from the nearest checkpoint. For highlights, trim first to avoid converting the entire match. Use --round-list to share a source parse.

## Verification and compatibility

- --verify checks the output layout, schema, entities, tables and reconstructed animation recipes. With six or more threads per file the verifier reads completed writes concurrently, then checks the finalized header and frame sequence. The reported final verification time excludes work performed during conversion.
- --out produces candidate.dem and upgrade-receipt.json. --audit-only leaves the candidate unwritten. Batch --skip-existing checks saved hashes against the input and output. Hashless receipts cannot provide cache hits. Offline checks do not establish in-game playback.
- --map-compat requests a historical map in a converted playback copy. For an existing conversion use VersionUpgrade map-version converted.dem --source match.dem -o playback.dem, then VersionUpgrade verify playback.dem --map-compat. Workshop availability and local game support are required. Keep a normal conversion for further processing.
- VersionUpgrade repair-inspects earlier-14201.dem -o repaired.dem recovers inspection starts from retained input history before map rewriting. Missing inputs and exact original poses cannot be inferred reliably. Conversion and trimming order can affect reconstructed poses.
- The 14201 conversion target and external profile overrides are retired. DemoWriter consumers discover VersionUpgrade beside their executable or via an absolute S2DVR_VERSION_UPGRADE path. Plain trimming needs no helper.

## Performance

See [release timings and replay validation](PERFORMANCE.md) for the full match, compact batch, raw trims and combined mode.

## Regression checks

~~~powershell
cargo test --workspace --locked
cargo test --manifest-path native/DemoWriter/Cargo.toml --lib --locked
$env:CS2_LEGACY_DEMO = (Resolve-Path match.dem).Path
$env:CS2_LEGACY_ROUND = "12"
cargo test --release --locked -p cs2-demo-upgrade --test upgrade -- --include-ignored
~~~

The optional recording test checks byte parity between one-step and two-step trims, serial and parallel verification, passthrough, final header offsets and receipt output. Recordings are not distributed.
