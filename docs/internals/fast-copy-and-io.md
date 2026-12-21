# Fast copy and I/O

A fast copy is the segment header plus every section except the posting lists. This page explains how readers use it, how page cache hints change cold lookups and when a copy helps or does not.

!!! info "In short"
    - `ursadb fast-copy` writes `<segment>.fast` into a fast directory: the header and every section but the posting lists.
    - A reader uses a copy only when its header is byte-identical to the segment's and its length is right; otherwise it reads the segment.
    - Page-cache advice changes which pages are fetched, never the results: `MADV_WILLNEED` for sequential work, `MADV_DONTNEED` to release pages, `MADV_RANDOM` for gram sections.

## What it does and where it sits

The fast copy is a storage side path for the query engine; the I/O hints are applied where the engine maps sections. It sits beside [Segment format](segment-format.md) under [Architecture](../concepts/architecture.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: the segments and the select step that reads them](../img/where-fast-copy.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

Both are changes within the current design; 1.x had neither.

| | Without | With |
| --- | --- | --- |
| Slow-disk requests per cold signator rule | 150.5 | 40.5 with a fast copy |
| Cold signator rule on a 6.4 GB segment, p50 | 33.8 ms with default read-ahead | 14.4 ms with `MADV_RANDOM` |
| Bytes read per cold rule | 25.4 MiB | 1.36 MiB with `MADV_RANDOM` |

Request counts come from block-layer tracing on loop devices; times were measured in a cloud container (estimate). See [Performance](../concepts/performance.md#fast-copy).

## How it works

![A segment on the large disk holds the header, posting lists, directories, and file ids and sizes. The fast copy on the fast disk holds the same header byte for byte, the directories and the file ids and sizes, but no posting lists. A query reads lookups from the copy and posting lists from the segment](../img/fast-copy-layout.svg)

*Notice that the posting lists, most of the bytes, stay on the large disk.*

The path:

1. `ursadb fast-copy SEGMENT FAST_DIR` writes `FAST_DIR/NAME.fast` with the header and every section except postings. The copy is written to a temporary file, synced, renamed and followed by a directory sync.
2. A reader takes the copy only when its header is byte-identical to the segment and its length is right. A missing, outdated or unreadable copy is ignored, and reads fall back to the segment. `ursadb verify` checks both.
3. `--fast-dir DIR` is accepted by `info`, `verify`, `dump-postings`, `select`, `dump-rules` and `bench`. Python opens a segment with `open(path, fast_dir=...)`.
4. Sequential work asks for pages with `MADV_WILLNEED` in 128 KiB pieces; finished regions are released with `MADV_DONTNEED` in 16 MiB chunks; gram directories and postings carry `MADV_RANDOM`. A page fault used to pull 128 KiB to use 4 to 8 KiB, and a cold rule read 25 MiB to need 1.4 MiB.

```mermaid
flowchart TB
    A[Reader opens segment] --> B{Fast copy header identical and length right?}
    B -->|no| C[Read all sections from segment]
    B -->|yes| D[Read non-posting sections from fast copy]
    D --> E[Read postings from segment]
    E --> F[Apply MADV advice by access type]
```

*Notice that the header and length check decides the path once, before any section is read.*

## Why it is faster

A cold lookup on a hard disk is a series of seeks, and most of them land in the directories, file ids and sizes, not in the posting lists. With those on a fast disk, 73% of a cold signator rule's slow-disk requests moved off the slow disk (79% for signature-base, 75% for Elastic). With the copy on memory-backed storage, a cold `dump-rules` per signator rule fell from 13.6 to 8.0 ms, measured in a cloud container (estimate); a hard-disk model puts the gain at 2.65 to 3.59 times per segment. On the same physical disk the copy gives nothing.

The copy is 0.68 GB per GB of files for a 600-file segment and about 0.15 GB per GB for 16,550 files in one segment, since the directories stop growing once most grams are present. See [Performance](../concepts/performance.md#fast-copy).

## Configuration

Make a copy with `ursadb fast-copy SEGMENT FAST_DIR`, then pass `--fast-dir FAST_DIR` on read commands or `fast_dir=` in Python. See [CLI reference](../reference/cli.md). Copy size depends on the gram directory, not on postings. There are no other settings.

## Design decisions and trade-offs

The copy excludes postings because they are the largest section and the one a lookup touches least per gram; this is why it pays off only when the fast and slow devices differ. Page hints never change output, only which pages are fetched. Marking gram sections `MADV_RANDOM` helps cold lookups but slowed a cold pass of 23,429 rules over a segment that fits in memory from 11.4 s to 18.0 s (estimate). A copy must be regenerated when a segment is replaced; an old one is ignored.

## Edge cases and failure modes

- Stale copy: a header that differs from the segment is ignored and reads fall back to the segment.
- Wrong length: a copy with the wrong exact length is ignored in the same way.
- Same device: when the copy and segment are on one virtio device, the copy gives no gain.
- Cold bulk pass trade-off: random advice can make a bulk pass slower when the whole index fits in memory.

## Related

- [CLI reference](../reference/cli.md)
- [Query engine](query-engine.md)
- [Segment format](segment-format.md)
- [Performance](../concepts/performance.md)
