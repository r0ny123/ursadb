# Fast copy and I/O

This page says what ursadb reads and writes when, how it keeps the page cache useful, and how a fast copy moves the small reads of a query to a faster disk.

!!! info "In short"
    - `ursadb fast-copy` writes `NAME.fast` into a fast directory: the header and everything but rows and tiles, 20 MB and more for a large segment.
    - A copy is used only if it was made from exactly this segment. Otherwise reads go to the segment.
    - A build writes past the page cache; a query maps the segment and reads single pages.

## What it does and where it sits

The fast copy is a side path for the [query engine](query-engine.md). It sits beside the [segment format](segment-format.md) under [Architecture](../concepts/architecture.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: the segments and the select step that reads them](../img/where-fast-copy.svg)

*Notice the thick border: that is the part this page covers.*

## Without and with a copy

1.x had nothing like it, so this compares one query on a segment that is not in the page cache, without a copy and with one on a faster device:

| 400 rules, 2,000 files, 1.77 GB segment | Without | With |
| --- | --- | --- |
| Read from the segment's disk per rule, mean | 800 KiB | 230 KiB |
| Time per rule, p50 | 2.5 ms | 1.4 ms |
| Time per rule, p95 | 14.3 ms | 8.1 ms |

Measured in a cloud container (estimate), with the copy in memory; see [Performance](../concepts/performance.md#fast-copy).

## How it works

![A segment on the large disk holds the header, rows and tiles, the directory and file tables. The fast copy on the fast disk holds the same header byte for byte, the directory and the file tables, but no rows or tiles. A query reads the directory and the tables from the copy and rows and tiles from the segment](../img/fast-copy-layout.svg)

*Notice that rows and tiles, most of the bytes, stay on the large disk.*

**Making a copy.** `ursadb fast-copy SEGMENT FAST_DIR` reads the sections, checks every page, writes them to a temporary file, syncs it and renames it to `FAST_DIR/NAME.fast`.

**Using it.** The rows and tiles come first in a segment, so a copy is the header page and then the rest of the file as it is. An offset beyond the rows is read from the copy, any other from the segment.

```mermaid
flowchart TB
    A["Open segment with a fast directory"] --> B{"Copy there, right length?"}
    B -->|no| C["Read everything from the segment"]
    B -->|yes| D{"Its header and last section fit the segment's digest?"}
    D -->|no| C
    D -->|yes| E["Tables from the copy, rows and tiles from the segment"]
```

*Notice that a missing or outdated copy is not an error: reads go to the segment.*

**What each command does to the disk:**

| Work | Reads | Writes |
| --- | --- | --- |
| Build | each input file once from start to end, 2 MiB at a time | the segment once, in blocks of 8 MiB past the page cache; pieces likewise |
| Merge | about 16 MiB of rows per worker at a time, plus the tables for them, whose memory is given back afterwards | the segment once |
| Query | single pages of the mapped segment; longer stretches are asked for ahead | nothing |
| Verify | the whole segment in steps of 16 MiB, given back after each | nothing |

Segments are mapped with `MADV_RANDOM`: a page fault reads one page and not its neighbours, which nobody asked for. Where the engine knows that it will read a stretch, it says so with `MADV_WILLNEED`. While a process finds its reads coming from disk, it asks at the start of a query for the pages of the directory that the query needs. If those are more than an eighth of the directory, it asks for all of it: about 20 MB in one go are quicker than that many seeks. Hints change what is read, never the result.

## Why it helps

A query looks in the directory for every four bytes of every literal, and reads the rows only of those few that decide it. On a hard disk that is many seeks for a byte each. With the copy, the segment's disk is left with the rows: 230 KiB per rule instead of 800, or 40 instead of 441 on the segment of 40,000 small files.

The copy is small because its size hardly depends on the segment's: 30.0 MB for a segment of 1.77 GB (1.7%) and 22.2 MB for one of 0.37 GB (5.9%). A segment with few entries has a small directory, so its copy is smaller still. In a [chunked segment](../guides/chunked-segments.md) the copy also holds the units.

## Configuration

`ursadb fast-copy` makes a copy; `--fast-dir DIR` on `info`, `verify`, `select`, `dump-rules` and `bench`, or `fast_dir=` in Python, uses it. See the [CLI reference](../reference/cli.md#ursadb-fast-copy).

## Design decisions and trade-offs

- **No copy on by default.** Once the tables are in memory, a copy changes nothing. It is for segments on hard disks that are queried now and then, with too little memory to keep them all warm.
- **Same bytes, other place.** The copy has no format of its own, so it needs no version and no checks beyond those of a segment.
- **Past the page cache.** A build that wrote through it would push out the pages of the segments that are being queried. Where a filesystem does not allow direct writes, ordinary ones are used.

## Edge cases and failure modes

- **Segment replaced:** the old copy no longer fits its digest and is ignored. Run `ursadb fast-copy` again. `ursadb info --fast-dir DIR` says `in use` or `none`.
- **Copy damaged:** a page that fails its checksum fails the query, as in a segment. Delete the copy or make it again.
- **Same disk:** a copy on the segment's own disk gains nothing.

## Related

- [CLI reference](../reference/cli.md#ursadb-fast-copy)
- [Query engine](query-engine.md)
- [Performance](../concepts/performance.md#fast-copy)
