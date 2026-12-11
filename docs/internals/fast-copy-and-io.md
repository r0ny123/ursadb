# Fast copy and I/O

A fast copy is the segment header plus every section except the posting lists. This page explains how readers use it, how page cache hints change cold lookups and when a copy helps or does not.

**In short**

- `ursadb fast-copy` writes `<segment>.fast` into a fast directory: header and all sections but postings.
- A reader uses a copy only when its header is byte identical and its length is right; otherwise it reads the segment.
- MADV advice changes how pages are fetched, never the results: WILLNEED for sequential work, DONTNEED to release pages, RANDOM for gram sections.

## What it does and where it sits

The fast copy is a storage side path for the query engine; the I/O hints are applied where the engine maps sections. It sits beside [Segment format](segment-format.md) under [Architecture](../concepts/architecture.md).

## Before and now

Before, every lookup read from one segment on one disk with default readahead, so sparse directory reads pulled far more data than they used. Now most non posting pages come from a small fast disk and gram sections carry random access advice.

```mermaid
flowchart TB
    A[Lookup] --> B[One segment on slow disk]
    B --> C[Default readahead]
    C --> D[Unused pages pulled in]
```

```mermaid
flowchart TB
    A[Lookup] --> B[Header + directories from fast copy]
    B --> C[Postings from segment]
    C --> D[MADV advice per access]
```

*Caption: both diagrams end at the pages a lookup needs. The before half reads everything from one device; the now half splits sections and bounds readahead.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the default path that the copy replaces.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Non posting sections copied to a fast disk | Most per rule requests leave the slow device | Signator slow requests fell 150.5 to 40.5 per rule, 73%; signature base 129.8 to 26.7, 79% (measured on the benchmark host) |
| Default readahead replaced by MADV advice on gram sections | Cold reads stop pulling unused pages | Cold lookup p50/p95 fell 33.8/79.2 ms to 14.4/36.1 ms and bytes per rule 25.4 to 1.36 MiB (cloud container estimate) |
| Page release with DONTNEED | Memory can be reclaimed in 16 MiB chunks | MADV_WILLNEED works in 128 KiB pieces and MADV_DONTNEED releases 16 MiB, with no change to results |
| Copy validated by header and length | A stale copy is ignored rather than trusted | `verify` checks both the segment and its fast copy |

Methods and raw series are in [Performance](../concepts/performance.md). Measured counts use the signator, signature base and Elastic rule sets on one Linux host. Cloud numbers use signator and related rule sets, measured in a cloud container (estimate) on 4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk.

## How it works

![A segment split into a fast copy of header and non posting sections with postings left on the segment](../img/fast-copy-layout.svg)

*Caption: the copy holds the parts a lookup touches most; the large posting lists stay where the segment lives.*

The path:

1. `ursadb fast-copy SEGMENT FAST_DIR` writes `FAST_DIR/NAME.fast` with the header and every section except postings. The copy is written to a temporary file, synced, renamed and followed by a directory sync.
2. A reader takes the copy only when its header is byte identical to the segment and its length is right. A missing, outdated or unreadable copy is ignored, and reads fall back to the segment. `ursadb verify` checks both.
3. `--fast-dir DIR` is accepted by `info`, `verify`, `dump-postings`, `select`, `dump-rules` and `bench`. Python opens a segment with `open(path, fast_dir=...)`.
4. Sequential work asks for pages with `MADV_WILLNEED` in 128 KiB pieces; finished regions are released with `MADV_DONTNEED` in 16 MiB chunks; gram directories and postings carry `MADV_RANDOM`. A page fault used to pull 128 KiB to use 4 to 8 KiB, and a cold rule read 25 MiB to need 1.4 MiB.

```mermaid
flowchart TB
    A[Reader opens segment] --> B{Fast copy header identical and length right?}
    B -->|no| C[Read all sections from segment]
    B -->|yes| D[Read non posting sections from fast copy]
    D --> E[Read postings from segment]
    E --> F[Apply MADV advice by access type]
```

*Caption: the header and length gate decides the path once, before any section is read.*

## Why it is faster

A fast copy is small: 414.0 MB for a 605.7 MB segment, 0.68 GB per GB, measured on the benchmark host, with the g4 directory at 398.5 MB for 328.5 M distinct grams and an upper bound near 5 to 6 GB of g4 directory per segment plus 48 bytes per file (estimate) ([Performance](../concepts/performance.md)). Slow disk requests per signator rule fell from 150.5 to 40.5, 73%, with signature base at 79% and Elastic at 75% (measured on the benchmark host) ([Performance](../concepts/performance.md)). Cold `dump-rules` fell from 13.6 ms to 8.0 ms for signator, 1.7 times, from 11.7 to 7.0 ms for signature base and from 12.2 to 9.6 ms for Elastic, measured in a cloud container (estimate) ([Performance](../concepts/performance.md)). An HDD model gave signator 0.855 s to 0.322 s per segment, 2.65 times, and signature base 0.606 s to 0.169 s, estimate ([Performance](../concepts/performance.md)). On the same virtio device the copy gave no gain, as expected ([Performance](../concepts/performance.md)).

## Configuration

Make a copy with `ursadb fast-copy SEGMENT FAST_DIR`, then pass `--fast-dir FAST_DIR` on read commands or `fast_dir=` in Python. See [CLI reference](../reference/cli.md). Copy size depends on the gram directory, not on postings; limits on segment parts are in [Limits](../reference/limits.md).

## Design decisions and trade-offs

The copy excludes postings because they are the largest section and the one a lookup touches least per gram; this is why it pays off only when the fast and slow devices differ. Page hints never change output, only which pages are fetched. Marking gram sections `MADV_RANDOM` helps cold lookups but slows a cold bulk pass that fits in memory from 11.4 s to 18.0 s in the cloud container (estimate) ([Performance](../concepts/performance.md)). A copy must be regenerated when a segment is replaced; an old one is ignored.

## Edge cases and failure modes

- Stale copy: a header that differs from the segment is ignored and reads fall back to the segment.
- Wrong length: a copy with the wrong exact length is ignored in the same way.
- Same device: when the copy and segment are on one virtio device, the copy gives no gain.
- Cold bulk pass trade off: random advice can make a bulk pass slower when the whole index fits in memory.

## Related

- [CLI reference](../reference/cli.md)
- [Query engine](query-engine.md)
- [Segment format](segment-format.md)
- [Performance](../concepts/performance.md)
