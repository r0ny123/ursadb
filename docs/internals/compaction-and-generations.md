# Compaction and generations

Compaction merges several immutable segments into one. This page follows one merge from its inputs to the published segment, and explains why callers see successive sets of segments.

!!! info "In short"
    - ursadb has no generations, only segments. A caller such as mquery pins a list of segments and calls that a generation.
    - Rows are put together one partition at a time, so the size of the inputs does not matter to the memory it takes.
    - The inputs are only read. The result appears at its path complete or not at all.

## What it does and where it sits

A build that ran out of memory merges its pieces with the same code that `ursadb compact` runs on whole segments. The format is described in [Segment format](segment-format.md), and the component sits under [Architecture](../concepts/architecture.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb compact, which merges segments into one](../img/where-compaction.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: the C++ daemon merged datasets inside the 1.x database, walking every slot of their offset tables, and changed the database in place. Now: ursadb compact reads immutable segments, puts their rows together a partition at a time, and writes one new segment that is synced and hard-linked](../img/compaction-before-after.svg)

*Notice that the inputs are only read now; before, the merge changed the database that readers used.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Memory | 9.97 GB at its peak for 56k files | about 100 MiB per worker, whatever the size |
| Inputs | changed in place | read only; the caller deletes them when it no longer needs them |

On 1.x, merging 20 datasets of 14k files took 47.6 s, and a merge of 56k files 27.5 s. Now, merging 100 segments of 400 small files each (675 MB) takes 0.82 s with 327 MiB (estimate). The two were measured on different data, so they show scale, not a ratio. See [Performance](../concepts/performance.md#build).

## How it works

![Three immutable input segments feed their rows to workers, which take one partition at a time, shift the ids of later inputs and write one new segment that is synced and hard-linked](../img/compaction-flow.svg)

*Notice that the inputs are only read; nothing changes them.*

1. **Check.** Either no input is chunked or all are, with the same chunk lengths and window. Files and units have to fit in 32 bits together.
2. **Number.** The files of each input get the numbers after those of the inputs before it. Large segments are taken before small ones. Catalog ids stay as they are.
3. **Read.** Each worker takes the next partitions, enough of them for about 16 MiB, and reads their rows from every input with one read per stretch, past the memory mapping. Every page is checked against its checksum.
4. **Merge.** The entries of a short row are put one input behind the other, with the ids of later inputs raised. Long rows are decoded, sorted and coded again.
5. **Release.** The memory of the tables that a worker is done with goes back to the system, so that many inputs do not add up.
6. **Finish.** Tiles are put side by side, tables and header are written, and the file is synced and hard-linked to its path.

```mermaid
flowchart LR
    A["Input segments"] --> B{"Chunked alike?"}
    B -->|no| X["Refuse"]
    B -->|yes| C["Number the files"]
    C --> D["Merge a batch of partitions"]
    D --> R["Release their memory"]
    R -->|"partitions left"| D
    R -->|"none left"| F["Tiles, tables, header, sync"]
    F --> G["Hard link to final path"]
```

*Notice that the check comes first, so a bad set of inputs is refused before anything is written.*

## Why it is faster

A partition's rows lie next to each other in every input, so a worker reads them in a few stretches and nothing is looked up. Merging 40,000 small files from 10 or 100 segments takes 3 to 5 ns of CPU time per input byte, and 2,000 larger ones from 3 segments 2.2 ns, measured in a cloud container (estimate); see [Performance](../concepts/performance.md#build).

The gain of a merged segment is in the queries: the lookups are made once instead of once per segment, and each segment that goes away takes its directory with it.

## Configuration

`--workers N` (one per core, at most 8) and `--scratch DIR` (an existing directory on the segment's filesystem); see the [CLI reference](../reference/cli.md#ursadb-compact). There is no generation flag; callers manage sets of segments themselves.

## Design decisions and trade-offs

- **Inputs stay.** The disk holds inputs and output until the caller removes the inputs. In return, readers of the inputs notice nothing.
- **Starting over.** A killed compaction begins again, unlike a build. It costs seconds to minutes, and its inputs are still there.
- **No removal.** A merge cannot leave a file out. Build a new segment without it.
- **Repeats stay.** If two inputs hold the same file, both entries are kept, under both ids. ursadb does not compare files.

## Edge cases and failure modes

- **Inputs chunked differently:** `segments are not all chunked in the same way`.
- **Damaged input:** the merge fails with the page's checksum. Pages that are fine but were written wrong are not noticed; [`ursadb verify`](../guides/verify-a-segment.md) on an input checks that.
- **Output exists:** `ursadb: PATH: entity already exists`, unless it is the result of this same merge, in which case the command succeeds.

## Related

- [Compact segments](../guides/compact-segments.md)
- [Builder and indexer](builder-and-indexer.md)
- [CLI reference](../reference/cli.md)
- [Performance](../concepts/performance.md)
