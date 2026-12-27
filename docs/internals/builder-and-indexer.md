# Builder and indexer

`ursadb build` turns a manifest of files into one immutable segment. This page follows a file from the first read to the published segment, and says what happens when memory runs out or the build is killed.

!!! info "In short"
    - Every file is read once. Its entries are dealt out to 4,096 partitions in memory, and each partition is counted, placed and written on its own. Only long rows are sorted.
    - `--memory-mib` is the memory the build works in. When it is full, what is there becomes a piece on disk, and the pieces are merged at the end.
    - A killed build carries on from its pieces when the same command runs again. The segment appears at its path complete or not at all.

## What it does and where it sits

The builder writes the [segment format](segment-format.md) that the [query engine](query-engine.md) reads. It is a command of its own; nothing runs between builds.

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb build, which reads the files and writes segments](../img/where-builder.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: the C++ daemon read the files of an index command and radix sorted every gram occurrence in memory before writing a dataset into the 1.x database. Now: workers read a manifest's files once and deal their entries out to partitions, which are counted, placed and written to one immutable segment](../img/build-before-after.svg)

*Notice that the big sort is gone: an entry's partition and row are known as soon as its bytes are read.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Turning files into lists | a radix sort of every occurrence, 60.76% of build CPU | a count and two moves per entry |
| Memory | 5,276 MiB at its peak for 3.83 GiB of files | what `--memory-mib` says |
| Written | 10 times the input | the segment once; with pieces, about twice |
| Interrupted | not resumed | resumed from the finished pieces |

The 1.x figures are from a build of 56,355 benign files; see [Performance](../concepts/performance.md#build).

## How it works

![Workers read the manifest's files once and deal their entries out to 4,096 partitions in memory; writers count and place each partition's entries and write them to the segment; if memory is full first, they write a piece on scratch instead, and the pieces are merged into the segment at the end](../img/build-flow.svg)

*Notice that the dashed path is only taken when the files do not fit in the memory given.*

1. **Check the inputs.** The build looks up the size, times, device and inode number of every file and hashes them with the paths, catalog ids and chunk lengths. That fingerprint names the build: it goes into every piece and into the segment.
2. **Read.** Each worker takes the next largest file and reads it 2 MiB at a time. A file that changes its length or cannot be read fails the build. Of a file of 1 MiB and more, the first block is scanned for one row in 64 at first: how many different ones there are tells whether the file is packed.
3. **Find entries, drop repeats.** For 64 bytes at a time, a kernel compares each with its neighbours, which says whether it is the centre of an entry and which bytes belong in that. A small table remembers entries seen a moment ago in this file. It misses some repeats, and those stay in the rows: they cost space, not correctness.
4. **Deal out.** What is left goes to the partition given by the top 12 bits of its row. Each partition has one open cache line per worker; a full line is written to memory past the caches. An entry is 4 bytes: 12 bits of row, the two bytes, and in 4 bits how many files later this one is than that of the partition's entry before. If those are too few, a word in front of the entry has the file's number.
5. **Count and place.** When the round is over, writers take partitions one by one: count the entries of each of its 4,096 rows, add the counts up to where each row starts, and move every entry there, right into the block that gets written. Rows of 2,048 entries and more are then sorted.
6. **Write.** Rows leave in blocks of 8 MiB past the page cache, with a checksum per page. Tiles of packed files are turned from a bit list per tile into a row per three-byte value and written alongside. The tables and the header come last.
7. **Publish.** The file is synced, hard-linked to its final path, and the directory is synced.

```mermaid
stateDiagram-v2
    [*] --> Reading
    Reading --> Writing: all files read, no pieces
    Reading --> Piece: memory is full
    Piece --> Reading: files left
    Piece --> Merging: all files read
    Merging --> Published
    Writing --> Published
    Published --> [*]
    Reading --> Reading: killed, run again
    Merging --> Merging: killed, run again
```

*Notice that a kill never loses a finished piece: the next run starts reading after it, or goes straight to the merge.*

**Pieces.** A piece is a segment like any other, with the places of its files in the manifest as catalog ids. When memory runs out in the middle of a file, the piece has the first part of it and the next piece the rest; the merge gives both the same file id. A piece names the digest of the one before it, so a missing or foreign piece is noticed.

**Chunked builds.** With `--chunk-bytes`, workers cut files into chunks and seams as they read and keep a table of SHA-256 to unit id. Only a chunk that is not in the table is dealt out, with its unit id in place of a file id.

## Why it is faster

Three things decide the speed: each file is read once, an entry moves twice in memory, and it is written once. A build of 2,000 malware files (2.32 GB, warm page cache, 4 workers) takes 3.3 s until the segment is synced, or 190 MB per CPU second. For 40,000 small files (0.58 GB) it takes 0.89 s. On 1.x, 56,355 other files ran at 6.0 MiB/s. Measured in a cloud container (estimate); see [Performance](../concepts/performance.md#build).

Small choices with a large share in that:

- Cache lines and streaming writes, because 4,096 places to append to are more than the caches and address tables of a processor hold.
- Huge pages for the memory of a round, for the same reason.
- Kernels for AVX-512, AVX2 and plain code, chosen when the build starts. All find the same entries, which a test checks; now and then one writes a repeat that another drops.
- Twice as many writers as workers, because half of them wait for the disk.

## Configuration

| Flag | Default | When to change it |
| --- | --- | --- |
| `--workers N` | one per core, at most 8 | Fewer to leave cores to other work. `1` gives the same bytes every time on the same processor. |
| `--memory-mib N` | 4096 | As much as the machine can spare. The 2,000 files above take 2,189 MiB in one go; with 1,024 MiB they need 3 pieces and 6.1 s. |
| `--scratch DIR` | next to the segment | Another directory on the same filesystem. |
| `--chunk-bytes N` | off | For [`near` queries](../guides/chunked-segments.md). |

See the [CLI reference](../reference/cli.md#ursadb-build).

## Design decisions and trade-offs

- **A piece is a whole segment.** That makes it larger than a raw spill file, since it has its own tables. But the merge of a build and [`ursadb compact`](compaction-and-generations.md) are then one piece of code, and a piece can be checked and resumed like a segment.
- **Bytes differ between runs.** With more than one worker, the ids that files have inside the segment depend on who read which. Answers do not. Numbering the files anew at the end would cost time on every build.
- **The segment is not read back.** It is synced before it is published, and every page carries a checksum that was computed from memory, but the build does not read the file again to compare. A disk that returned something else is noticed at the first read of the page. To know right away, run [`ursadb verify`](../guides/verify-a-segment.md).
- **An unreadable file stops the build.** Leaving it out would make an index that misses it.

## Edge cases and failure modes

- **Not enough memory asked for:** the build works in what it needs at least, about 45 MiB per worker and 64 MiB.
- **Many pieces:** the merge works on them a partition at a time, in about 100 MiB per worker, and each worker has one of them open at a time.
- **Killed:** run the same command again. Files that were being written are discarded, finished pieces are kept.
- **Failed:** the error names the file, for example `ursadb: /srv/samples/x: No such file or directory (os error 2)`. If files are gone, it has a line for each of them. The scratch directory stays only if a finished piece is in it.
- **An input changed between two attempts:** its size, times or inode number no longer match the pieces, and the build stops with `PATH/N.piece: belongs to another build: ...`. The same goes for a file that only got another owner or name, because that changes one of its times, and for pieces that another version of ursadb left. Delete the directory in that message and build again.

## Related

- [Build and update an index](../guides/build-an-index.md)
- [Compaction and generations](compaction-and-generations.md)
- [Limits](../reference/limits.md)
- [Performance](../concepts/performance.md#build)
