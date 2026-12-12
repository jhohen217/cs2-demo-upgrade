# VersionUpgrade 2.0

This fork uses [ChetdeJong's CS2 Demo Upgrade](https://github.com/ChetdeJong/cs2-demo-upgrade/tree/0224e04c3e3631e232bcbe640263fa0b2f23a403) for conversion and DemoWriter for trimming. The CLI accepts files, directories and multiple inputs. WASM uses the upstream core only.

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

# Technical overview

## CS2 Demo structure

Because a newer CS2 only recognize its own schema and animation contract, upgrading a demo means translating the schema, rewriting every affected entity and baseline to match it, updating asset references, and recreating any new state the older server never recorded.


| Demo Component | Role |
| --- | --- |
| **File header & server info** | Declares the game patch version, build number, class count, and the session resource manifest (which models, particles, and assets to precache). |
| **Entity schema (`SendTables` & `ClassInfo`)** | Describes every entity class (players, weapons, grenades, map props) and the bit layout used to serialize each field. |
| **String tables & baselines** | Lookup tables for game assets, animation definitions, and instancebaseline default entity states that newly created entities inherit from. |
| **Packet frames (net messages)** | Tick by tick stream of game events, user messages (particles, effects), and delta-compressed entity creates, updates, and deletions. |
| **Full-packet checkpoints** | Periodic self-contained snapshots that allow seeking without replaying from the start of the demo. |


## Conversion process

`cs2-demo-upgrade` streams frames through a chain of in-memory upgrade stages in a single pass:

1. **File inspection.** Header getting parsed to validate supported range of patch vesion (`1.39.4.8`–`1.41.4.1`).
2. **Build stage chain.** Based on the patch version, the core decides what stages to run and precomputes schema mappings between source and target classes.
3. **Stream frames.** Each frame flows through the active stages. Unmodified frames pass straight through without decompression or recompression.
4. **Re-encode & write.** Modified frames are re-packed, compressed as needed, and written to a temporary `.partial` file alongside the destination path.
5. **Save & optional verify.** Once conversion finishes, the `.partial` file is renamed to the final output. With optional `--verify`, extra decode-back and structural checks run during and after conversion.

## Conversion stages

There were 3 breaking CS2 updates, and depending on demo version it goes through 1, 2, or all 3 stages. Across schema changing updates (Stages 1 and 3), the converter updates headers, swaps entity schemas, translates baselines and entities, updates resource manifests, and remaps moved asset ids. Each stage then handles what is specific to that update:

### Stage 1: pre 1.40.8.9 to 1.40.8.9 (Viewmodel & first AnimGraph2 update)

Patch `1.40.8.9` removed legacy separate viewmodel entities and moved weapons to AnimGraph2 models under `phase2/` paths.

- **Class & model updates**: Drops removed classes (such as old viewmodels and obsolete panorama entities) and remaps weapon models to their `phase2` AG2 equivalents.
- **Gameplay state recreation**: Tracks player positions across ticks to recreate pawn velocity, runs a weapon state machine to generate `1.40.8.9` weapon animation states (deploy, idle, shoot, reload, inspect, grenade pull/throw, C4 plant), updates player body-group mesh masks, and fixes legacy silenced gunshot sound ids.

### Stage 2: 1.40.8.9–1.41.2.9 to 1.41.3.0 (Weapon Model Path Cleanup)

Patch `1.41.3.0` moved `phase2` weapon models back to standard paths without changing the entity schema. Stage 2 bumps the version to `1.41.3.0`, swaps `phase2` weapon resource ids to their standard variantss on live entities, and watches `instancebaseline` entries so newly created weapons inheriting a `phase2` model get the standard model injected.

### Stage 3: Up to 1.41.4.1 to 1.41.5.5 (Second AG2 update & particle effects)

Patch `1.41.5.5` moved third-person player animation onto server serialized AnimGraph2 pose recipes, reorganized character asset paths and player skeleton bones, and moved weapon muzzle flashes and magazine drops onto explicit user messages.

- **Skeleton & animation tables**: Translates hit/ragdoll bone indices to the `1.41.5.5` player skeleton and injects the required animation lookup tables (worldmodel graph resources, character skeleton, and weapon skeletons).
- **Weapon & pawn linking**: Populates static AG2 controller fields on pawns, links each living pawn's secondary skeleton to its active weapon, switches held weapons into secondary-skeleton animation mode, and strips legacy sequence fields.
- **AG2 simulation & pose recipes**: Tracks each player's movement, view angles, stance, weapon actions, and damage events tick by tick, feeds them into a evaluator running CS2's worldmodel animation graphs and clips, and writes compact cached pose recipes (delta-updated each tick and reset on death).
- **Recreated weapon effects**: Emits muzzle-flash/shell-ejection particle messages and reload-timed magazine-drop messages into each tick's packet stream.

## Assets preparation & build packing

Upgrading demos requires Valve's schemas, model paths, skeletons, and animation graphs. These assets are extracted once into `data/*.json`, then packed into compressed binary blobs embedded directly into the executable during build process.


| Source | Tooling | Assets |
| --- | --- | --- |
| **CS2 game installs (VPKs)** | Scripts in `./scripts/` with `Source2Viewer-CLI` | Patch manifests, `phase2` weapon lists, model/resource remap tables, agent mesh groups, weapon skeletons, bone masks, and stripped AG2 graphs and clips. |
| **Native reference demos (`1.40.8.9`, `1.41.4.1`, `1.41.5.5`)** | `extract-ref` crate | Server-side structures unavailable in VPKs: entity schemas, invariant baseline defaults, animation lookup tables, and static AG2 pawn defaults—cross-checked across multiple demos to avoid leaking match-specific state. |


## Notes

- Research and *most* of the code in this project are AI-assisted.
- Thanks to [LaihoE/demoparser](https://github.com/LaihoE/demoparser) and [related projects](https://github.com/LaihoE/demoparser#acknowledgements) for researching on CS2 demo format, that made this tool possible.
- This project does not accept PRs without prior discussion.
- This project does not provide any technical support, but you are free to create an issue to report bugs.

# License notes

The source code of `cs2-demo-upgrade` is licensed under the **GNU General Public License v3.0 or later (GPL-3.0-or-later)**. You are free to use, modify, and redistribute it under the terms of the GPLv3, with no warranty.

This is an unofficial tool and is not affiliated with or endorsed by Valve. The GPL license applies only to this project's code; structural metadata extracted from CS2 files and demos (schemas, asset paths, skeleton and animation graph definitions in `data/`) remain the property of Valve and is used solely for demo compatibility conversion.

(C) 2026 ChetdeJong
