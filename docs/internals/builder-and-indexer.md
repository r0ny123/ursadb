# Builder and indexer

The builder turns a manifest of files into one immutable segment. This page follows that path from input lines to a published file and shows how the writer is reused by compaction.

**In short**

- Workers scan files in 4 MiB chunks, buffer gram pairs and spill sorted runs when the buffer reaches `--run-mib`.
- Merge passes use a loser tree, with checkpoints every 16 MiB so an interrupted build resumes.
- The final file is written to a temporary path, checked, hard linked into place and synced.

## What it does and where it sits

The builder is the writer side of the segment format; the query engine is the reader side. It sits below the build guide and above the scratch filesystem; see [Architecture](../concepts/architecture.md).

## Before and now

Before, the C++ daemon radix sorted every gram occurrence and wrote a 128 MiB footer per index type, peaking at 5,276 MiB RSS. Now workers spill compressed runs and a merge writes partitioned sections under bounded memory.

```mermaid
flowchart TB
    A[Files] --> B[Radix countsort all occurrences]
    B --> C[128 MiB footer per type]
    C --> D[Single mutable database]
```

```mermaid
flowchart TB
    A[Manifest] --> B[Workers: 4 MiB chunks]
    B --> C[Spill sorted runs]
    C --> D[Loser tree merges]
    D --> E[Encode partitions, publish]
```

*Caption: both diagrams move from input to stored index. The before half sorts everything in memory and writes a footer; the now half spills runs and merges under a byte budget.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the removed server.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Radix countsort replaced by sorted runs | Peak memory no longer follows corpus size | `countsort` was 60.76% self time and the build peaked at 5,276 MiB RSS (profile and /proc accounting on the removed server, before) |
| Footer replaced by encoded partitions | Fewer bytes written per input byte | Old build wrote 38.4 GiB for 3.83 GiB of input (daemon task timing, before); a one shot 800 file build wrote 1.94 times its output (cloud container estimate) |
| Single writer replaced by workers plus fan in | Scan and merge scale with cores up to 8 | Default `--workers` is one per core, at most 8; default `--fan-in` is 256 |
| Full decode at publish replaced by header and CRC check | Publish is short | Pre publish verify fell from 8.5 s to 0.18 s in a one shot build in the cloud container (estimate) |

Methods and raw series are in [Performance](../concepts/performance.md). Before numbers are from the removed C++ server over 56,355 benign files (3,921.6 MiB). Cloud numbers use a one shot build of 800 files (1.31 GB input) in the cloud container (4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk); they are measured in a cloud container (estimate).

![Files are scanned in id order, sorted runs spill to scratch, merge passes fold them into partitions, and the segment is verified before publication](../img/deep-dive-build.svg)

*Notice that the scratch directory holds the work that lets an interrupted build resume.*

## How it works

![Manifest lines becoming scanned chunks, spilled runs, merge passes and a published segment](../img/build-flow.svg)

*Caption: runs are written many times and merged a few at a time; only the last merge writes the published sections.*

The build steps:

1. Each manifest line is `CATALOG_ID<TAB>PATH`, `CATALOG_ID:zstd<TAB>PATH` or `CATALOG_ID:zstd@OFFSET+LENGTH<TAB>PATH`. Stored samples must be checksummed zstd frames, indexed as the bytes they hold.
2. Workers take files in id order and read 4 MiB scan chunks, buffering (gram, file) pairs for each gram kind. A full buffer is sorted and spilled as a run at `--run-mib` bytes (128 MiB by default).
3. A run is a sequence of 128 KiB zstd level 8 frames, each with a 16 byte header of partition key, raw length, compressed length and CRC32C. An END frame and a trailer with one offset per partition close the run.
4. While runs outnumber the fan in (256 by default, minimum 2), merge passes combine them with a direct entry loser tree over one frame per run. Small g3 merges take a bitmap path.
5. The final merge seeks each run to its partition offsets and encodes the whole partition in gram order, with at most two partitions per worker under a byte budget. Checkpoints every 16 MiB are CRC protected and carry writer state and run offsets, so a killed merge resumes from the last fingerprint.
6. The writer writes the header last, calls `sync_all`, checks header, layout and CRCs, hard links the temporary file to the final path and syncs the parent directory.

```mermaid
flowchart TD
    A[Manifest lines] --> B[Workers: 4 MiB chunks]
    B --> C{Run buffer full?}
    C -->|yes| D[Spill 128 KiB zstd run]
    D --> E{Runs over fan in?}
    E -->|yes| F[Loser tree merge pass]
    F --> D
    E -->|no| G[Final merge by partition]
    G --> H[Checkpoint every 16 MiB]
    H --> I[Write header, check CRCs, hard link, sync dir]
```

*Caption: the loop repeats until few enough runs remain; the checkpoint lets a killed build continue.*

## Why it is faster

Build throughput rose from 6.3 MB per CPU second to 11.7 to 14.7 MB per CPU second across later build changes, measured in a cloud container (estimate) on a one shot 800 file build (1.31 GB input, 206 CPU s and 87 s wall at 4 vCPU, 1,030 MiB peak RSS) ([Performance](../concepts/performance.md)). Two paired measurements used the same input and compared byte identical output. The first was 1.276 times faster (CI 1.266 to 1.367) over 1,102 Malpedia files (2,001.6 MB), with CPU seconds per MB falling from 0.09903 to 0.07556. The second was 1.178 times faster (CI 1.095 to 1.219) over 405 MB, with CPU seconds per MB falling from 0.0754 to 0.0646. Both are measured in a cloud container (estimate) ([Performance](../concepts/performance.md)). The resulting index stored 0.82 to 0.86 bytes per corpus byte at one million SOREL files (1.898 TB raw), measured in a cloud container (estimate) ([Performance](../concepts/performance.md)).

## Configuration

| Flag | Default | When to change |
| --- | --- | --- |
| `--partitions A..B[/STEP]` | all | Measure only some of the 4,096 partitions; the segment is partial. |
| `--workers N` | one per core, at most 8 | Raise or lower scan and merge parallelism. |
| `--run-mib N` | 128 | Trade peak memory, about twice this on skewed input, against run count. |
| `--fan-in N` | 256, minimum 2 | Change merge width; a resumed build must reuse its original value. |
| `--scratch DIR` | directory of the segment | Move scratch space; it must be on the segment filesystem. |
| `--chunk-bytes N` | off; range 1020 to 536,870,911, average 4096, window 256 | Build chunked segments for proximity queries. |
| `--reference` | off | Use the single threaded in memory builder for small inputs; it does not resume. |

Full flag text is in [CLI reference](../reference/cli.md) and hard limits are in [Limits](../reference/limits.md).

## Design decisions and trade-offs

Scratch must share the filesystem with the segment because publication uses a hard link. Build memory is about `workers x run-mib x 2` plus a 4 MiB read buffer per worker, so it grows with concurrency, not with the number of files. A fan in change breaks resume, and the reference builder trades resume and parallelism for a simple single threaded path. Chunked builds index distinct content defined chunks and roughly double segment size in exchange for `near` queries inside a 256 byte window.

## Edge cases and failure modes

- Interrupted build: rerunning the same command resumes from the last CRC protected checkpoint and fingerprint.
- Scratch on the wrong filesystem: publication by hard link cannot work, so the build fails; put scratch beside the segment.
- Duplicate segment path: `ursadb build` fails if the target already exists; a finished build rerun succeeds only if the segment still holds exactly these files and passes verify.
- Malformed manifest: a line without a tab, including a blank line, gives `ursadb: manifest line without a tab`; a full disk leaves scratch files, never a published segment.

## Related

- [CLI reference](../reference/cli.md)
- [Limits](../reference/limits.md)
- [Build an index guide](../guides/build-an-index.md)
- [Performance](../concepts/performance.md)
