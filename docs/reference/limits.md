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

Memory during a build is about `workers x run-mib x 2` plus one 4 MiB read buffer per worker. A merge holds one 128 KiB frame per run it reads and the longest posting list, 4 bytes per file. `ursadb compact` needs about 128 MiB per worker. The reference builder (`--reference`) keeps about 8 bytes per (gram, file) pair in memory and suits only small inputs.

A query maps the segments and reads only the directory pages and posting lists it needs. `ursadb.select(..., with_bytes=True)` reports how many bytes that was.
