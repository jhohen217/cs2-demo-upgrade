# CS2 Demo Upgrade (`VersionUpgrade.exe`)

This is the primary standalone demo upgrader for [demoparser](https://github.com/jhohen217/demoparser). The fork binary is named `VersionUpgrade.exe` to distinguish it from upstream ChetdeJong's `cs2-demo-upgrade.exe`, and it includes both playback targets plus round/tick-window trimming. Reconstruction of animation and effects is approximate.

## Quick start

```powershell
cargo build --release --locked -p cs2-demo-upgrade
.\target\release\VersionUpgrade.exe match.dem -o upgraded.dem
.\target\release\VersionUpgrade.exe match.dem --target 14155 -o upgraded-14155.dem
.\target\release\VersionUpgrade.exe trim match.dem --round 1 --upgrade -o round1.dem
.\target\release\VersionUpgrade.exe verify round1.dem
```

| Mode | Behavior |
| --- | --- |
| Default or `--target 14201` | DemoWriter upgrades protocols 13948–14154 to 14201. Demos recorded on protocol 14155 or later keep their original protocol and bytes. |
| `--target 14155` | Chet's streaming engine converts its supported legacy protocols to 14155. |
| `trim` | Select a round with `--round`, a range with `--rounds`, multiple separate clips with `--round-list`, or a tick window with `--ticks`. `--upgrade` uses the 14201 mode. |
| `--out <dir>` | Use the DemoWriter receipt interface. Add `--no-hash` to omit SHA-256 or `--audit-only` to keep receipts only. |
| `verify` | Inspect an existing demo. Add `--roundtrip-limit <N>` for DemoWriter's packet roundtrip checks. |

The CLI accepts multiple files or folders and writes `*_upgraded.dem` alongside its inputs by default. Use `-o` for a specific file or batch directory, `-r` to recurse, `-v` for per-stage `14201:` or `14155` timings, `--profiles-dir` / `--target-reference` / `--game-dir` to override `14201` assets directly, and `--json` for newline-delimited progress. The 14201 engine streams output with live step progress and validates converted data; `--verify` also checks the written file through the parallelized structural verifier. Batch runs launch `14201` jobs inside a shared `rayon` thread pool (up to 4 concurrent demos) and size `14155` concurrency to keep per-demo pools populated (`>= 5` threads per demo).

The [upstream web version](https://cs2-demo-upgrade.chetdejong.com/) continues to use the 14155 engine. See [native source provenance](native/README.md) for the embedded DemoWriter build inputs.

## Performance

Median wall time over three alternating Windows runs (`RAYON_NUM_THREADS=16`). Each pair used the same input, target protocol, and thread budget. Times include writing the output. The 14201 runs used 16 threads with receipt hashing disabled. The 14155 runs used 10 threads with the optional verification pass disabled. Fork 1.2.0 was paired in the same session against Pass 4 / Chet (`2.40s / 10.00s / 8.69s / 13.44s` for 14201; `3.73s / 10.71s / 10.09s / 17.17s` for 14155; `0.76s` for `verify 14055`).

| Target | Source demo | Baseline | Fork 1.1.0 | Fork 1.2.0 |
| --- | --- | ---: | ---: | ---: |
| 14201 | 13984 | 2.45 s | 2.47 s | 1.88 s |
| 14201 | 14055 | 10.20 s | 10.14 s | 7.66 s |
| 14201 | 14082 | 8.73 s | 8.98 s | 6.78 s |
| 14201 | All three in one batch | 13.52 s | 14.19 s | 10.44 s |
| 14155 | 13984 | 3.80 s | 2.80 s | 2.78 s |
| 14155 | 14055 | 10.38 s | 7.62 s | 7.63 s |
| 14155 | 14082 | 10.07 s | 7.50 s | 7.56 s |
| 14155 | All three in one batch | 17.17 s | — | 12.66 s |
| `verify` | 14055 | 0.76 s | — | 0.26 s |

The 14201 baseline was [DemoWriter Pass 4](https://github.com/jhohen217/demoparser/commit/a5b442d0716862f86815e86d180c56d7daf03dcc). The 14155 baseline was the [ChetdeJong 1.0.0 source at `03d8a44`](https://github.com/ChetdeJong/cs2-demo-upgrade/commit/03d8a44b86c906b19fd10ddb46f1b7fe871714d8).

All three 14155 outputs matched Chet's output byte for byte. Two 14201 outputs matched Pass 4 byte for byte. The 13984 input produced one different sendtable due to light-probe symbol order. Resolving the symbols yielded identical schemas, and all gameplay packets matched. The fork uses a stable symbol order on repeated runs.

`1.2.2` merges [upstream `v1.0.1` (`2b56b5e`)](https://github.com/ChetdeJong/cs2-demo-upgrade/commit/2b56b5e96d1e4637fa153a75422cf1eb75d3bfbd), which strips deprecated `CSVCMsg_PacketEntities` PVS field 16 in Stage 1 and fixes Dual Berettas firing animation on pre-`1.40.8.9` demos.

## Known issues (cannot be fixed)

- Demos with maps that were removed from current CS2 build will fail to load. There are no workshop ids for these maps (in demos) to download from. Unlike with CSGO Valve doesn't maintain older versions in workshop for CS2. Only workaround is to download older CS2 build and manually add the map to `game/csgo/maps`.
- Demos with newer map version (e.g. anubis) will play on currently installed one, same issue as above.

# Technical overview

The stages below describe the 14155 streaming engine.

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
