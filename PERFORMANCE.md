# VersionUpgrade 2.0 performance and replay checks

## Post-2.0 stream reuse and writer cleanup

This run compares the released v2.0.0 executable against the stream reuse changes on the same local Windows SSD. The Train source and the 24-clip batch match the earlier study. Times are medians in seconds across three alternating conversion trials and five alternating trim trials. Lower is faster. Compare builds within each row because storage and system load differ from earlier measurements.

| Workload | v2.0.0 | Stream reuse | Elapsed time change |
| --- | ---: | ---: | ---: |
| Full match with verification | 6.9539 | 6.9923 | +0.6% |
| 24 clips with verification | 2.2307 | 2.2085 | -1.0% |
| One raw round | 0.4000 | 0.3907 | -2.3% |
| Three separate raw rounds | 0.4369 | 0.4434 | +1.5% |
| One round with conversion | 0.7186 | 0.7213 | +0.4% |
| Full match with default checks | 7.1617 | 7.0651 | -1.3% |

These changes have no clear wall-clock advantage. A separate four-pair repeat of verified full-match conversion measured 6.6920 s for v2.0.0 and 6.5885 s for stream reuse. A run overlapping unrelated parser activity was slower and excluded from these comparisons. The cleanup removes obsolete writer scans, reuses decoded packet streams and lets scoped animation jobs borrow entity fields. The output order remains deterministic.

All six workloads had identical final SHA-256 demo hashes across builds. A separate check matched 33 clips, explicit tick and round ranges, and a historical map copy. One live round produced identical bytes with 1, 2, 4, 8 and 16 threads. These checks establish equivalence on these inputs. They do not establish playback for every recording.

To reproduce with two 2.x builds, use a new output directory and the same live round number in both builds.

~~~powershell
python scripts/compare_releases.py old.exe new.exe train.dem holdout comparison --same-target --round 12 --runs 3 --threads 16
~~~

## Historical 1.2.4 comparison

Measured on Windows with an Intel Core i9-9900K, 16 logical processors and warm local storage. Each value is median elapsed seconds from launching the CLI through its exit. Lower is faster. Conversion includes file I/O, JSON progress and, where enabled, each implementation’s built-in verification. The two targets use different verification routines and produce different protocols.

| Workload | 1.2.4 at 14155 | 1.2.4 at 14201 | 2.0 at 14155 |
| --- | ---: | ---: | ---: |
| Full demo with verification | 10.592 | 7.326 | 6.924 |
| 24 compact demos with verification | 4.394 | 3.158 | 2.406 |
| One raw round | — | 0.497 | 0.434 |
| Three separate raw rounds | — | 0.442 | 0.439 |
| One round with conversion | — | 0.824 | 0.742 |
| Full demo with default checks | 7.319 | 7.056 | 6.442 |

Inputs were a 375.55 MiB Train recording on protocol 14082 and a separate 195.62 MiB batch of 24 trimmed clips from eight maps. Order rotated for each of three conversion trials or five trim trials. Both 1.2.4 targets share one raw trimmer. The raw clips from both versions matched by SHA-256. Small differences in repeated subsecond runs can be timing noise.

The source match includes a restart. The same first window is live round 12 in 2.0 and ordinal 13 in 1.2.4, from tick 67315 through 70183. Saved ordinal selections should be checked before reprocessing an archive.

## Reproduce

Run from the fork root with Python 3.11 or newer. Provide an unused output directory and a recording with three consecutive rounds. Keep the clip folder separate from the match and output folder.

~~~powershell
python scripts/compare_releases.py old.exe VersionUpgrade.exe match.dem clips results --threads 16 --round 12 --old-round 13
~~~

For batches of at least eight files no larger than 16 MiB each, the CLI runs up to 16 independent single-threaded conversions. Large and mixed batches run up to four files in parallel, sharing the requested thread count. For a single full file, verification can read back already written bytes while later frames are still converting.

## Replay validation

Both packaged builds converted and verified 33 compact clips. All 882 recorded damage events matched the originals. Compared with 1.2.4 at 14155, 19 clips were byte-identical. All changed network messages in the other 14 were the 29 string-table updates inside full-packet checkpoints.

CS2 successfully loaded, played and sought in three test clips. Both conversion orders preserved all 242 sampled input, FOV and scope writes for the Train highlight. Reconstructed poses differed between orders. These checks do not establish pixel parity or universal compatibility.

## Trial times in seconds

### Full demo with verification

- 1.2.4 at 14155   10.0936, 10.7876, 10.5916
- 1.2.4 at 14201   7.3262, 7.1789, 7.4278
- 2.0   6.9359, 6.9125, 6.9236

### 24 compact demos with verification

- 1.2.4 at 14155   4.1283, 4.3936, 4.7325
- 1.2.4 at 14201   2.9561, 3.1583, 3.4682
- 2.0   2.1980, 2.4056, 2.4806

### One raw round

- 1.2.4 at 14201   0.5087, 0.4922, 0.4967, 0.5518, 0.4944
- 2.0   0.4378, 0.4337, 0.4184, 0.4867, 0.4204

### Three separate raw rounds

- 1.2.4 at 14201   0.4344, 0.4378, 0.4482, 0.4417, 0.4501
- 2.0   0.4315, 0.4508, 0.4395, 0.4317, 0.4797

### One round with conversion

- 1.2.4 at 14201   0.8914, 0.7735, 0.7665, 0.8237, 0.8328
- 2.0   0.7596, 0.7372, 0.7395, 0.7421, 0.8618

### Full demo with default checks

- 1.2.4 at 14155   7.2250, 7.3192, 7.4050
- 1.2.4 at 14201   7.3501, 7.0346, 7.0559
- 2.0   6.4424, 7.3763, 6.4409
