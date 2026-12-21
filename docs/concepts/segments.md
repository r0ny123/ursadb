# Segments and builds

This page explains what a segment is, how it is laid out so that a query reads little of it, and how a build produces one with bounded memory. The exact byte layout is in [Segment file format](../reference/segment-format.md).

## One file, written once

A segment is a single file that never changes after it is published. That gives a few properties for free:

- Readers need no locks. Any number of processes can map the same segment and query it.
- A segment is either complete or absent. Builds and compactions write elsewhere and publish with a hard link once the file is finished and its checksums are checked.
- Adding files means writing another segment. A query takes a list of segments and unions their results; `ursadb compact` merges segments when there are too many.

Inside a segment, files have dense local ids, `0` to `files - 1`. The posting lists hold these small ids, which keeps them compact. A table at the end maps each local id to the caller's catalog id and the SHA-256 of the content.

## Layout

![The sections of a segment from top to bottom: header, posting lists, directories, file ids and sizes, optional slice and units; and a lookup that goes from the directory's root node by the top 10 bits of the gram to a mid node by the next 10 bits and a block by the last 12, which points at the posting list](../img/segment-layout.svg)

*Notice that a lookup reads three small directory pieces before it touches a posting list.*

The header holds a section table with the offset, length and CRC32C of every section. Posting lists of each gram kind are stored together, in gram order, followed by a directory per kind.

A lookup reads only a few small pieces:

1. The root node of the kind's directory, found through the last 8 bytes of the directory section.
2. The mid node for the top 10 bits of the key.
3. The block for the next 10 bits, which lists the grams present among 4096 neighbours and where their lists start.
4. The posting list itself.

Nodes are bitmaps with one offset per child, and blocks code grams and offsets with Elias-Fano or a bitmap, whichever is smaller. Posting lists use varint gaps or Elias-Fano, whichever is smaller. Segments are memory-mapped with random-access advice, so a query reads the pages it touches and little else.

## Checksums and verification

Every section has a CRC32C, and the header has its own. Opening a segment checks the header and that the sections tile the file exactly, which is cheap. `ursadb verify` goes further: it decodes every list and rebuilds every directory, and accepts the segment only if it is byte for byte what a writer would produce. After that, a lookup and a full walk of the lists cannot disagree.

## How a build works

```mermaid
flowchart LR
    F["files, in id order"] --> W["workers: read, scan grams, buffer pairs"]
    W -->|"buffer full: sort, spill"| R["runs on disk"]
    R -->|"more runs than --fan-in"| M["merge passes"]
    M --> R
    R --> FM["final merge: workers encode whole partitions"]
    FM --> S["segment, written in gram order"]
    S --> V["checksums checked, hard link published"]
```

*Notice that only the merge loop repeats; the final merge writes the segment once, in gram order.*

Workers take files in id order, read them 4 MiB at a time, and buffer (gram, file) pairs. When a buffer reaches `--run-mib`, the worker sorts it and writes it to the scratch directory as a run. Each run covers a contiguous range of file ids, so the list of a gram over several runs is their lists put end to end.

While there are more runs than `--fan-in`, the cheapest group of neighbouring runs is merged into one. In the final merge, each worker merges and encodes whole partitions (the 4096 slices of each kind's key space), and one thread appends them to the segment in gram order. As the final merge passes a partition, it frees the space that partition took in the runs.

The scratch directory holds the runs, a table of file sizes and hashes, a manifest that gains a line whenever a run is complete, and a checkpoint of the final merge. Running the same build again reads them and continues. The manifest starts with a fingerprint of the inputs and options, so a changed input cannot be mixed with work done before.

The parallel builder writes the same bytes as the in-memory reference builder, which the tests check.

## How compaction works

`ursadb compact` walks the inputs' lists of each kind in gram order, all at once, and concatenates each gram's lists, shifting each input's ids by the file counts of the inputs before it. [Compact segments](../guides/compact-segments.md) says what the result guarantees.

## Related

- [Segment format internals](../internals/segment-format.md)
- [Segment file format reference](../reference/segment-format.md)
- [Compact segments](../guides/compact-segments.md)
