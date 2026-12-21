# Limits

This page lists the hard limits in the code and the costs to plan for.

## Hard limits

| Limit | Value | Where it comes from |
| --- | --- | --- |
| Files per segment | 2^32 - 1 | File ids are u32. A larger build fails with `ursadb: invalid input: too many files for one segment`, as does a compaction whose inputs add up to more. |
| Units per chunked segment, plus its files | 2^32 - 1 | Unit ids and file ids share u32 run ids during the build: `ursadb: invalid input: too many units for one segment`. |
| Catalog id | 0 to 2^64 - 1 | u64 in the manifest and the file id section. |
| File size | 2^64 - 1 bytes | u64 in the size column. |
| Gram partitions | 4096 per kind | The top 12 bits of the key. `--partitions` ranges are within `0..4096`. |
| `--fan-in` | at least 2 | `ursadb: invalid input: a build needs a worker and a fan-in of at least 2`. |
| `--workers` | at least 1 | Same message. |
| `--chunk-bytes` | 1020 to 536870911 | The shortest chunk, `N/4`, must be at least 255 bytes; the longest, `8N`, must fit in u32. |
| `near` window | 256 bytes | Fixed for segments built with `ursadb build --chunk-bytes`. Longer spans do not narrow. |
| Literal length for any narrowing | 3 bytes | Shorter literals match every file. |
| Segment format versions read | 1 | Any other major version is refused. |

## Fixed engine constants

These are constants in the code, not settings. Changing one needs a new build of ursadb, and for the format bounds a new segment version.

| Constant | Value | Where it applies |
| --- | --- | --- |
| Probe limit | 32 ids | On a plain segment, a candidate set of up to 32 ids is looked up in an Elias-Fano list instead of decoding the list. |
| Unit list skip | 64 units per candidate file | On a chunked segment, a unit list is skipped when its unit count divided by 64, rounded down, is more than the files still in hand. Mapping it would cost more than it removes; skipping it can only add candidates. |
| Deadline check | every 4,096 ids | How often the query engine looks at `--deadline-ms` while it maps ids. |
| Overlap groups | at most 4 | With more than one segment and cold reads, the segments are split into up to 4 groups evaluated in parallel. |
| Varint length | at most 5 bytes, 35 bits | Ids, gaps and tags are below 2^33. A longer varint is a corrupt segment. |
| Grams per directory block | 1 to 4,096 | A block covers the last 12 bits of a gram key. |
| Required capability mask | `0xffff` | An unknown bit in the low 16 capability bits is refused; the high 16 bits are optional. |

## Platform

ursadb runs on Linux. It uses Unix file APIs, memory-maps segments, and on Linux frees the space of finished runs during a build by punching holes in them. The CI and the Docker image are Linux only.

The scratch directory of a build or compaction must be on the same filesystem as the segment, because the segment is published with a hard link.

## Costs to plan for

These figures come from indexing the 708 files (661 MB) of `/usr/bin` on one Linux machine. They depend on the corpus; measure on yours.

| Measure | Plain segment | Chunked, `--chunk-bytes 4096` |
| --- | --- | --- |
| Segment size | 410,589,583 bytes | 767,610,595 bytes |
| Bytes written during the build | 2.02 x segment | 2.06 x segment |
| Peak scratch disk, segment included | 1.30 x segment | 1.17 x segment |
| `ursadb verify` time, warm cache | 5.4 s | 7.5 s |

The gram buffers during a build take about `workers x run-mib x 2`, plus one 4 MiB read buffer per worker. `--run-mib` is a spill threshold checked after each 4 MiB read (after each chunk in a chunked build), not a hard cap. The manifest, about 40 bytes per input file in the scratch table plus its paths, is also held in memory, so a very large manifest adds to that. A merge holds one 128 KiB frame per run it reads and the longest posting list, 4 bytes per file. `ursadb compact` needs about 128 MiB per worker. The reference builder (`--reference`) keeps about 8 bytes per (gram, file) pair in memory and suits only small inputs.

A query maps the segments and reads only the directory pages and posting lists it needs. `ursadb.select(..., with_bytes=True)` reports how many bytes that was.

## Related

- [Command line](cli.md)
- [Query engine](../internals/query-engine.md)
- [Performance](../concepts/performance.md)
