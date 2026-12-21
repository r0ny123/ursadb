# Compaction and generations

Compaction merges several immutable segments into one. This page explains why callers see successive immutable segment sets and follows one merge from inputs to a published output.

!!! info "In short"
    - ursadb has no generations; it only has segments. A caller such as mquery pins a list of segments and calls it a generation.
    - Compaction puts its inputs end to end with shifted file ids, merging gram partitions in parallel, each worker with about 128 MiB of buffer.
    - The output is written to a temporary file, checked and hard-linked into place; a killed compaction starts over.

## What it does and where it sits

The builder writes segments and compaction rewrites several of them as one; both use the same writer and publish path. The format they share is in [Segment format](segment-format.md), and the component sits under [Architecture](../concepts/architecture.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb compact, which merges segments into one](../img/where-compaction.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: the C++ daemon merged datasets inside the 1.x database, walking every slot of their offset tables, and changed the database in place. Now: ursadb compact reads immutable segments, merges only the posting lists that exist, and writes one new checked and hard-linked segment](../img/compaction-before-after.svg)

*Notice that the inputs are only read now; before, the merge changed the database that readers used.*

| | 1.x daemon | Now |
| --- | --- | --- |
| What a merge walks | every slot of the 2^24-entry offset table, per dataset | the posting lists that exist, one partition at a time |
| Inputs | changed in place | read only; the caller deletes them when it no longer needs them |

On 1.x, merging 20 datasets of 14k files into one took 47.6 s, and a merge of 56k files took 27.5 s with 9.97 GB peak memory. Now, compacting one segment and seven id-shifted copies, 8M files in all, took 79 s with 505 MiB peak memory (estimate). The two sides were measured on different data, so these show scale, not a ratio. See [Performance](../concepts/performance.md#build).

## How it works

![Three immutable input segments feed their posting lists to partition workers, which shift the ids of later inputs and write one new segment that is checked and hard-linked; work files go to a scratch directory named s2-compact-NAME](../img/compaction-flow.svg)

*Notice that the inputs are only read; nothing changes them.*

The merge steps:

1. `ursadb compact SEGMENT INPUT...` takes segments in the order given. They must agree on capabilities and partitions; if chunked, they must also agree on chunk lengths and proximity window.
2. File ids are shifted by an offset per input so local ids stay dense in the result. Sizes, file id rows and gram postings follow the same offset.
3. Workers merge gram partitions in parallel, each with about 128 MiB of buffer. A worker that exceeds that for one partition spills its lists to a scratch file under a `s2-compact-*` work directory.
4. The writer writes a temporary file, checks its section checksums, hard links it to the final path and syncs the directory. The work directory is removed even on failure.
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

*Notice that the agreement check runs first, so a bad set of inputs never reaches the writer.*

## Why it is faster

The 1.x merge paid for every slot of its offset table whether a gram was present or not. A compaction now reads only the posting lists that exist. One thread writes about 52 MB/s of segment and verifies at about 72 MB/s, measured in a cloud container (estimate); see [Performance](../concepts/performance.md#build).

## Configuration

Two flags control compaction: `--workers N` (one per core, at most 8) and `--scratch DIR` (an existing directory on the segment filesystem). See [CLI reference](../reference/cli.md). There is no generation flag; callers manage sets of segments themselves. Hard limits are in [Limits](../reference/limits.md), including 2^32 - 1 files per segment across all inputs. Chunked compaction needs `CAP_UNIT_GROUPS` on the format side; see [Segment format](segment-format.md).

## Design decisions and trade-offs

Immutable segments mean compaction reads old files and writes a new one instead of editing in place, so peak disk is roughly inputs plus output until the inputs are removed. File id offsets keep postings dense but add a mapping step. A killed compaction starts over rather than resuming, unlike a build; the work directory is cleaned on failure. Scratch must be on the segment filesystem for the hard-link publish to work.

## Edge cases and failure modes

- Mismatch: inputs that disagree on capabilities, slice or chunking are refused before any work is written.
- Kill during merge: the temporary file and work directory are left; rerunning the command starts the merge again from the beginning.
- A damaged input: compaction takes its inputs as they are, so run `ursadb verify` on an input you do not trust first. The output is checked before it is published.

## Related

- [CLI reference](../reference/cli.md)
- [Limits](../reference/limits.md)
- [What changed from 1.x](../concepts/what-changed.md)
- [Performance](../concepts/performance.md)
