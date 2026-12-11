# Compaction and successive segment sets

Compaction merges several immutable segments into one. This page explains why callers see successive immutable segment sets and follows one merge from inputs to a published output.

**In short**

- There is no type, flag or field called generation in ursadb. A caller such as mquery can pin a set of segment ids as a generation; ursadb itself only has segments.
- Compaction appends inputs with shifted file ids and merges gram partitions in parallel, each worker with a 128 MiB buffer.
- Output goes to a temporary file, is checked and hard linked into place; a killed merge starts over.

## What it does and where it sits

The builder writes segments and compaction rewrites several of them as one; both use the same writer and publish path. The format they share is in [Segment format](segment-format.md), and the component sits under [Architecture](../concepts/architecture.md).

## Before and now

Before, the 1.x merge walked millions of 128 MiB footer slots and peaked near 10 GB RSS. Now workers merge gram partitions in parallel from scratch space and publish one checked file.

```mermaid
flowchart TB
    A[Old datasets] --> B[Walk 2^24 footer slots]
    B --> C[Merge per gram slot and dataset]
    C --> D[Write new database, keep inputs]
```

```mermaid
flowchart TB
    A[Input segments] --> B[Shift file ids]
    B --> C[Merge by partition in parallel]
    C --> D[Write temp and check CRCs]
    D --> E[Hard link and publish]
```

*Caption: both diagrams end at a merged store. The before half pays per footer slot; the now half pays per posting byte.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the removed server.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Footer walk replaced by partition merges | Merge cost tracks postings, not slots | The old 20 to 1 merge over 14k files took 47.6 s and shrank 11.35 to 1.18 GB; the 56k case peaked at 9.97 GB RSS (daemon task timing, before) |
| Parallel per partition workers | Merge scales with cores up to 8 | Default `--workers` is one per core, at most 8, each with about 128 MiB |
| Full verify replaced by checks before publish | Publish is short | Header, layout and CRC check cut pre publish verify from 8.5 s to 0.18 s (cloud container estimate) |
| Mutable database replaced by immutable segment sets | Old segments stay readable until a merge replaces them | An 8M file merge of one real segment and seven id shifted copies took 79 s wall, 76 CPU s and 505 MiB RSS (cloud container estimate) |

Methods and raw series are in [Performance](../concepts/performance.md). Before numbers are from the removed C++ server (daemon task timing and /proc accounting). Cloud numbers are from an eight million file merge of one real segment and seven id shifted copies and from the build corpus, measured in a cloud container (estimate) on 4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk.

## How it works

![Input segments becoming shifted id ranges, per partition workers and one published segment](../img/compaction-flow.svg)

*Caption: file ids are shifted per input so each worker sees dense local ranges, then the writer publishes once.*

The merge steps:

1. `ursadb compact SEGMENT INPUT...` takes segments in the order given. They must agree on capabilities and partitions; if chunked, they must also agree on chunk lengths and proximity window.
2. File ids are shifted by an offset per input so local ids stay dense in the result. Sizes, file id rows and gram postings follow the same offset.
3. Workers merge gram partitions in parallel, each with about 128 MiB of buffer. A worker that exceeds that for one partition spills its lists to a scratch file under a `s2-compact-*` work directory.
4. Before publishing, the writer checks the section checksums of what it produced, writes a temporary file, hard links it to the final path and syncs the directory. The work directory is removed even on failure.
5. For chunked inputs the result keeps units and seams and sets `CAP_UNIT_GROUPS`, with pairs of u32 values giving the end of each original file and unit range.

```mermaid
flowchart LR
    A[Input segments] --> B{Capabilities, slice, chunking agree?}
    B -->|no| X[Refuse with mismatch]
    B -->|yes| C[Shift file ids per input]
    C --> D[Workers merge by partition, 128 MiB each]
    D --> E[Spill oversized lists to s2-compact-*]
    E --> F[Write temp, check CRCs]
    F --> G[Hard link to final, sync dir]
```

*Caption: the agreement gate runs first, so a bad set of inputs never reaches the writer.*

## Why it is faster

A single thread now writes about 52 MB/s of segment output and verifies at about 72 MB/s, while SHA-256 runs at 1.5 GB/s, measured in a cloud container (estimate) on the build corpus ([Performance](../concepts/performance.md)). An eight million file merge of one real segment and seven id shifted copies took 79 s wall, 76 CPU s and 505 MiB RSS in the cloud container (estimate) ([Performance](../concepts/performance.md)). Checking CRC32C with `verify_checksums` runs at about 55 MB/s per core, and swapping a full decode for a header, layout and CRC scrub cut pre publish verify from 8.5 s to 0.18 s in the cloud container (estimate) ([Performance](../concepts/performance.md)). Against the before numbers, the 20 to 1 merge over 14k files took 47.6 s and the 56k case 27.5 s with 9.97 GB RSS (daemon task timing on the removed C++ server) ([Performance](../concepts/performance.md)).

## Configuration

Two flags control compaction: `--workers N` (one per core, at most 8) and `--scratch DIR` (an existing directory on the segment filesystem). See [CLI reference](../reference/cli.md). There is no generation flag; callers manage sets of segments themselves. Hard limits are in [Limits](../reference/limits.md), including 2^32 - 1 files per segment across all inputs. Chunked compaction needs `CAP_UNIT_GROUPS` on the format side; see [Segment format](segment-format.md).

## Design decisions and trade-offs

Immutable segments mean compaction reads old files and writes a new one instead of editing in place, so peak disk is roughly inputs plus output until the inputs are removed. File id offsets keep postings dense but add a mapping step. A killed compaction starts over rather than resuming, unlike a build; the work directory is cleaned on failure. Scratch must be on the segment filesystem for the hard link publish to work.

## Edge cases and failure modes

- Mismatch: inputs that disagree on capabilities, slice or chunking are refused before any work is written.
- Full disk: the write or spill fails and the work directory is removed; no partial segment is published.
- Kill during merge: the temporary file and work directory are left; rerunning the command starts the merge again from the beginning.
- Bad input CRC: a checksum that does not match is refused before publication, since inputs are taken as they are only after verification.

## Related

- [CLI reference](../reference/cli.md)
- [Limits](../reference/limits.md)
- [What changed from 1.x](../concepts/what-changed.md)
- [Performance](../concepts/performance.md)
