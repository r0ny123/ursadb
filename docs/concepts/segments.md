# Segments and builds

This page explains what a segment is, how it is laid out so that a query reads little of it, and how a build makes one in limited memory. The exact byte layout is in [Segment file format](../reference/segment-format.md).

!!! info "In short"
    - A segment is one file that never changes. New files go into a new segment.
    - It lists every four neighbouring bytes with the files that hold them. Of packed files it lists text and values with a zero, and keeps a bit map for the rest.
    - A build reads each file once and works in the memory you give it.

## One file, written once

A segment is a single file that never changes after it is published. That gives a few properties for free:

- Readers need no locks. Any number of processes can map the same segment and query it.
- A segment is either complete or absent. Builds and compactions write elsewhere and publish with a hard link once the file is on disk.
- Adding files means writing another segment. A query takes a list of segments and unions their results; `ursadb compact` merges segments when there are too many.

Inside a segment, files have dense ids, `0` to `files - 1`. The rows hold these small ids in two bytes each for up to 65,536 files. Tables map each id to the caller's catalog id and the size.

## Layout

![The sections of a segment from top to bottom: header with a digest, tiles for packed files, rows, directory, tables per file, page checksums; and a lookup that takes three of four bytes as the row, reads the row's count and the offset of its group from the directory, and picks the entries in the row by the fourth byte](../img/segment-layout.svg)

*Notice that a lookup reads one byte to learn how rare a row is, and the row only if it needs to.*

A lookup of four bytes takes two small reads:

1. The lower one of the two bytes in the middle and its neighbours are the row. Its place in the directory tells how many entries it has, in one byte. A query does this for every four bytes of a literal and starts with the shortest row.
2. Next to that byte is the offset of the row's group of 64. Add the counts before the row, and read the row. Entries with the right fourth byte name the files.

Segments are memory-mapped for random access, so a query reads the pages it touches and little else.

## Checksums and verification

Every page of 4 KiB has a checksum, and the header has a digest that covers the header and all checksums. Opening a segment checks the header and the digest, which is quick whatever the size. Each other page is checked when it is first read, so damage is an error and never a file that goes missing. `ursadb verify` reads everything and also checks that every id and offset points to where it may.

## How a build works

```mermaid
flowchart LR
    F["files, largest first"] --> W["workers: read, deal entries out"]
    W --> P["4,096 partitions in memory"]
    P -->|"all files fit"| S["segment"]
    P -->|"memory is full"| R["piece on scratch"]
    R -->|"files left"| W
    R -->|"no files left"| M["merge the pieces"]
    M --> S
    S --> V["synced, hard link published"]
```

*Notice that the loop through pieces only runs when `--memory-mib` is less than the files take.*

Workers read each file once, 2 MiB at a time, and hand its entries to 4,096 partitions in memory. An entry's row is known from its bytes alone, so nothing has to be sorted but the longest rows: writers count the entries of each row in a partition, put every entry in its place and write the partition out.

When `--memory-mib` is used up before the last file, what is in memory becomes a piece, a small segment in the scratch directory, and the workers carry on where they were. At the end, the pieces are merged into the segment. A build that is killed finds its finished pieces again when the same command runs, and reads only what is not in them.

## How compaction works

`ursadb compact` merges whole segments with the code that merges pieces. Partition by partition, it reads the rows of all inputs and puts them together, long ones in order, shifting each input's ids by the number of files in the inputs before it. [Compact segments](../guides/compact-segments.md) says what the result guarantees.

## Related

- [Segment format internals](../internals/segment-format.md)
- [Builder and indexer](../internals/builder-and-indexer.md)
- [Segment file format reference](../reference/segment-format.md)
- [Compact segments](../guides/compact-segments.md)
