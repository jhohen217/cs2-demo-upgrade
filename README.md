# VersionUpgrade 2.0 (archived)

**Development has moved to [S2DVR DemoTools](https://github.com/jhohen217/S2DVR-DemoTools).** Use the [current upgrader](https://github.com/jhohen217/S2DVR-DemoTools/tree/main/cs2-demo-upgrade) for new work and [download the latest Windows release](https://github.com/jhohen217/S2DVR-DemoTools/releases/latest).

This repository preserves the native trimming, parallel clip conversion and replay repairs added to [upstream v1.0.2](https://github.com/ChetdeJong/cs2-demo-upgrade/tree/0224e04c3e3631e232bcbe640263fa0b2f23a403). The conversion target remains **1.41.5.5**.

[Archived command guide](https://github.com/jhohen217/cs2-demo-upgrade/blob/master/USAGE.md) · [Performance tests](https://github.com/jhohen217/cs2-demo-upgrade/blob/master/PERFORMANCE.md)

## Changes since upstream v1.0.2

| Feature | What changed |
| --- | --- |
| Round and tick trimming | Extract a live round, consecutive rounds, a list of separate clips or a tick range. Round numbering accounts for match restarts. Preview the selection with `--dry-run`. |
| Trim and upgrade | Convert only the selected footage with `trim --upgrade`. Multiple clips from one match share the same source parse. |
| Conversion speed | Reuse decoded entity updates, packet streams and animation fields. With at least six threads per file, verification reads completed output while conversion continues. |
| Batch processing | Use up to 16 workers for batches of eight or more clips up to 16 MiB each. Larger or mixed inputs share the thread budget across up to four files. |
| Seeking in trimmed demos | Preserve sparse baseline updates across checkpoints and verify that the correct entity classes are available after a seek. |
| Extra verification | Use `verify --roundtrip-limit` to decode and re-encode a selected number of packets with DemoWriter. |
| Modern recordings | Pass demos on protocol 14155 or newer through byte for byte during ordinary conversion. This includes existing 14201 files. |
| Inspection recovery | Recover inspection starts from retained player inputs in older 14201 conversions with `repair-inspects`. Missing inputs and exact original poses cannot be reconstructed. |
| Automation | Write a candidate and a JSON receipt with `--out`, audit without saving a candidate, or skip previously verified files when their hashes match. A binary pipe connects the converter to other tools. |
| Historical maps | Use `--map-compat` to request a compatible Workshop map. For a previously converted demo, `map-version --source` can use the original recording to create a playback copy. |

## Updates in S2DVR DemoTools

DemoTools adds direct conversion of gzip and Zstandard recordings, automatic historical map selection, model repair for existing conversions and embedded processing history. Its companion writer supports reversible edits and selective undo.

See the [verified speed comparison](https://github.com/jhohen217/S2DVR-DemoTools/blob/main/cs2-demo-upgrade/PERFORMANCE.md#verified-conversion-speed-vs-upstream-v102) for the DemoTools build. The browser build uses the upstream conversion core.

## Credits and license

Based on [upstream v1.0.2](https://github.com/ChetdeJong/cs2-demo-upgrade/tree/0224e04c3e3631e232bcbe640263fa0b2f23a403). See the [original conversion stages](https://github.com/ChetdeJong/cs2-demo-upgrade/blob/0224e04c3e3631e232bcbe640263fa0b2f23a403/README.md#conversion-stages) and [LaihoE’s demo format research](https://github.com/LaihoE/demoparser).

Copyright © 2026 ChetdeJong. [GPL-3.0-or-later](LICENSE), without warranty. Valve retains ownership of its game data. This project is unofficial and has no affiliation with Valve.
