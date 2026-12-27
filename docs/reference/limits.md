# Limits

This page lists the hard limits in the code and the costs to plan for.

## Hard limits

| Limit | Value | Where it comes from |
| --- | --- | --- |
| Files per segment | 2^32 - 1 | File ids are u32. A larger build fails with `ursadb: invalid input: too many files for one segment`, as does a compaction whose inputs add up to more. |
| Units per chunked segment | 2^32 - 1 | Unit ids are u32: `ursadb: invalid input: too many units for one segment`. |
| Catalog id | 0 to 2^64 - 1 | u64 in the manifest and the catalog id section. |
| File size | 2^64 - 1 bytes | u64 in the size column. |
| `--workers` | at least 1 | `ursadb: invalid input: a build needs a worker`. |
| `--chunk-bytes` | 1020 to 536870911 | The shortest chunk, `N/4`, must be at least 255 bytes; the longest, `8N`, must fit in u32. |
| `near` window | 256 bytes | Fixed for segments built with `ursadb build --chunk-bytes`. Longer spans do not narrow. |
| Literal length for any narrowing | 3 bytes | Shorter literals match every file. |
| Segment format versions read | 3 | Any other version is refused. |

## Fixed engine constants

These are constants in the code, not settings. Those of the format are in [Segment file format](segment-format.md).

| Constant | Value | Where it applies |
| --- | --- | --- |
| Working memory outside `--memory-mib`'s pool | 40 MiB per worker, 64 MiB shared | A build takes these off the budget first, but keeps at least 4 MiB of pool per worker. |
| Tile space | at least 16 MiB in a segment with a packed file | A tile has a bit for each of 2^24 rows, and up to 7 bits per row are padding: 2 MiB per tile when there are many. |

## Platform

ursadb runs on Linux. It uses Unix file APIs, memory-maps segments, and writes them past the page cache where the filesystem allows it. On x86-64 a build uses AVX2 or AVX-512 if the processor has them; the answers are the same without. It also builds for 64-bit ARM, where plain code does that work: the tests pass there under emulation, but its speed has not been measured. The CI and the Docker image are for Linux on x86-64.

The scratch directory of a build or compaction must be on the same filesystem as the segment, because the segment is published with a hard link.

## Costs to plan for

These figures come from indexing the 777 files (778 MB) of `/usr/bin` on one Linux machine with 4 cores. They depend on the corpus; measure on yours.

| Measure | Plain segment | Chunked, `--chunk-bytes 4096` |
| --- | --- | --- |
| Segment size | 438,575,524 bytes | 830,251,800 bytes |
| Peak memory of the build | 679 MiB | 1,506 MiB |
| The same with `--memory-mib 512` | 418 MiB | 498 MiB |
| `ursadb verify` time, warm cache | 1.2 s | 1.6 s |

A build writes the segment once. If it does not fit in `--memory-mib`, it also writes the pieces and needs scratch disk for them. A few large pieces together are somewhat larger than the segment, 487 MB for one of 333 MB with `--memory-mib 512`. Many small ones take more: 217 pieces of the same segment took 768 MB. A compaction writes the segment once and works in about 100 MiB per worker.

A query maps the segments and reads only the pages it needs. `ursadb.select(..., with_bytes=True)` reports how many bytes that was.

## Related

- [Command line](cli.md)
- [Query engine](../internals/query-engine.md)
- [Performance](../concepts/performance.md)
