# Builder and indexer

The builder turns a manifest of files into one immutable segment. This page follows that path from input lines to a published file and shows how the writer is reused by compaction.

!!! info "In short"
    - Workers read files 4 MiB at a time, buffer gram and file pairs, and spill sorted runs when the buffer reaches `--run-mib`.
    - Merge passes use a loser tree; the final merge writes a checkpoint every 16 MiB so an interrupted build carries on.
    - The segment is written to a temporary path, checked, hard-linked into place and synced.

## What it does and where it sits

The builder is the writer side of the segment format; the query engine is the reader side. It sits below the build guide and above the scratch filesystem; see [Architecture](../concepts/architecture.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb build, which reads the manifest and writes segments](../img/where-builder.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: the C++ daemon read the files of an index command and radix sorted every gram occurrence in memory before writing a dataset into the 1.x database. Now: workers read a manifest's files, spill sorted runs to scratch, and merges write one new segment](../img/build-before-after.svg)

*Notice that the in-memory sort became runs on disk, so the gram buffers no longer grow with the number of files.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Sorting | a radix sort of every gram occurrence in memory, 60.76% of build CPU | workers spill a sorted run once the buffer reaches `--run-mib`, merged later |
| Peak memory | 5,276 MiB on 56,355 benign files | gram buffers of about `workers x run-mib x 2`, plus the manifest held in memory |
| Bytes written | 38.4 GiB for 3.83 GiB of input | 2.79 times the input, 1.94 times the segment, on an 800-file build (estimate) |

The 1.x figures are from the removed daemon; "estimate" marks numbers measured in a cloud container. Before publishing, the builder now checks the header, the layout and every CRC32C instead of decoding the whole segment, which took 0.18 s instead of 8.5 s (estimate). See [Performance](../concepts/performance.md#build).

## How it works

![Workers read the manifest's files in id order and spill sorted runs on scratch; merge passes combine runs while there are more than --fan-in; the final merge writes the segment in gram order and records a checkpoint; the segment is checked and hard-linked into place](../img/build-flow.svg)

*Notice that only the final merge writes the segment; everything before it lives on scratch.*

The build steps:

1. Each manifest line is `CATALOG_ID<TAB>PATH`, `CATALOG_ID:zstd<TAB>PATH` or `CATALOG_ID:zstd@OFFSET+LENGTH<TAB>PATH`. Stored samples must be checksummed zstd frames, indexed as the bytes they hold.
2. Workers take files in id order and read 4 MiB scan chunks, buffering (gram, file) pairs for each gram kind. A full buffer is sorted and spilled as a run at `--run-mib` bytes (128 MiB by default).
3. A run is a sequence of frames of up to 128 KiB, compressed with zstd's fast level -8, each with a 16 byte header of partition key, raw length, compressed length and CRC32C. An END frame and a trailer with one offset per partition close the run.
4. While runs outnumber the fan-in (256 by default, minimum 2), merge passes combine them with a direct entry loser tree over one frame per run. g3 partitions take a bitmap path when 8 to 256 runs are active for that partition.
5. The final merge seeks each run to its partition offsets and encodes the whole partition in gram order, with at most two partitions per worker under a byte budget. Checkpoints every 16 MiB are CRC-protected and carry writer state and run offsets, so a killed merge resumes from the last checkpoint. A fingerprint of the inputs and options makes sure it is the same build.
6. The writer writes the header last, calls `sync_all`, checks header, layout and CRCs, hard links the temporary file to the final path and syncs the parent directory.

```mermaid
flowchart TB
    A[Manifest lines] --> B[Workers: 4 MiB chunks]
    B --> C{Run buffer full?}
    C -->|yes| D[Spill 128 KiB zstd run]
    D --> E{Runs over fan-in?}
    E -->|yes| F[Loser tree merge pass]
    F --> D
    E -->|no| G[Final merge by partition]
    G --> H[Checkpoint every 16 MiB]
    H --> I[Write header, check CRCs, hard link, sync dir]
```

*Notice that the loop repeats until few enough runs remain, and the checkpoint lets a killed build continue.*

## Why it is faster

The one-shot build of 800 files (1.31 GB) ran at 6.3 MB per CPU second; later changes raised that to 11.7 to 14.7 MB per CPU second. Two of those changes were measured as paired runs with byte-identical output: 1.276 times faster (95% CI 1.266 to 1.367) on 1,102 Malpedia files, and 1.178 times (95% CI 1.095 to 1.219) on 405 MB. All measured in a cloud container (estimate); see [Performance](../concepts/performance.md#build).

## Configuration

| Flag | Default | When to change |
| --- | --- | --- |
| `--partitions A..B[/STEP]` | all | Measure only some of the 4,096 partitions; the segment is partial. |
| `--workers N` | one per core, at most 8 | Raise or lower scan and merge parallelism. |
| `--run-mib N` | 128 | Trade peak memory, about twice this on skewed input, against run count. |
| `--fan-in N` | 256, minimum 2 | Change merge width; a resumed build must reuse its original value. |
| `--scratch DIR` | directory of the segment | Move scratch space; it must be on the segment filesystem. |
| `--chunk-bytes N` | off; `N` from 1020 to 536,870,911 is the average chunk length; window 256 | Build chunked segments for proximity queries. |
| `--reference` | off | Use the single-threaded in-memory builder for small inputs; it does not resume. |

Full flag text is in [CLI reference](../reference/cli.md) and hard limits are in [Limits](../reference/limits.md).

## Design decisions and trade-offs

Scratch must share the filesystem with the segment because publication uses a hard link. The gram buffers take about `workers x run-mib x 2` plus a 4 MiB read buffer per worker, so they grow with concurrency, not with the number of files. `--run-mib` is a spill threshold checked after each 4 MiB read (after each chunk in a chunked build), not a hard cap, and the manifest is also held in memory. A fan-in change breaks resume, and the reference builder trades resume and parallelism for a simple single threaded path. Chunked builds index each distinct content-defined chunk once. On `/usr/bin` that made the segment 1.9 times larger, in exchange for `near` queries within a 256-byte window (see [Limits](../reference/limits.md#costs-to-plan-for)). When the planning step finds a chunk it has seen before, it compares the two byte for byte. For stored samples it keeps the first copy of each repeated chunk in memory, up to `--run-mib` bytes in total, so the earlier sample is not decoded again; past that budget the sample is decoded again for each comparison. The segment is the same either way.

## Edge cases and failure modes

- Interrupted build: rerunning the same command resumes from the last CRC-protected checkpoint.
- Scratch on the wrong filesystem: publication by hard link cannot work, so the build fails; put scratch beside the segment.
- Segment path already taken: `ursadb build` fails, unless the file there is the finished result of this same build, which a rerun accepts.
- Malformed manifest: a line without a tab, including a blank line, gives `ursadb: manifest line without a tab`; a full disk leaves scratch files, never a published segment.

## Related

- [CLI reference](../reference/cli.md)
- [Limits](../reference/limits.md)
- [Build an index guide](../guides/build-an-index.md)
- [Performance](../concepts/performance.md)
