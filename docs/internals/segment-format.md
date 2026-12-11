# Segment format

A segment is one immutable file that maps grams to the files that contain them. This page is the contributor view of those bytes; the normative field list is in [Segment file format reference](../reference/segment-format.md).

**In short**

- Version 1 starts with a 232 byte header for a plain segment, ends with a repeated magic, and has a CRC32C for the header and for each section.
- A sparse three level directory finds a gram in 4,096 gram blocks; empty gram ranges cost no posting bytes.
- Posting lists use varint gaps or Elias Fano, whichever is smaller, over dense local file ids.

## What it does and where it sits

The segment format is the storage contract between the builder, the query engine and the verifier. It sits below every other component; see [Architecture](../concepts/architecture.md) for the picture.

## Before and now

Before, the 1.x index was a mutable database with a 128 MiB uint64 footer per gram type and a radix countsort over every n gram occurrence. Now it is one versioned, immutable file with a section table and sparse structures.

```mermaid
flowchart TB
    A[Files] --> B[Radix countsort every occurrence]
    B --> C[128 MiB footer per gram type]
    C --> D[Mutable database]
```

```mermaid
flowchart TB
    A[Files] --> B[Sorted runs and partitions]
    B --> C[Section table and sparse directory]
    C --> D[Varint or Elias Fano postings]
    D --> E[Immutable segment with CRCs]
```

*Caption: the same four stages appear in both diagrams. The before half sorts all occurrences and keeps a large footer; the now half writes partitioned, encoded sections.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the removed format.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Footer replaced by a sparse directory | No fixed 128 MiB cost per gram type | The old footer was 128 MiB of uint64 per type, 537 MB over one dataset and 49% of a 7.26 GiB benchmark database (profile on the removed server, before) |
| Radix countsort replaced by sorted runs and codecs | Less CPU in sorting and fewer bytes written | `countsort` was 60.76% self time (profile, before); a one shot 800 file build wrote 1.94 times its output (cloud container estimate) |
| Mutable database replaced by a versioned file | A reader can check a segment before trusting it | Magic `URS2SEG\0`, version 1, header and per section CRC32C, repeated magic at EOF |
| Global ids replaced by dense local ids and 40 byte rows | Posting numbers stay small | Each row is a u64 catalog id plus a 32 byte SHA-256 |

Methods and raw series are in [Performance](../concepts/performance.md). The before numbers come from profiles on the removed C++ server over the benchmark datasets. The build figure comes from a one shot build of 800 files (1.31 GB input) in the cloud container (4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk), measured in a cloud container (estimate).

## How it works

![The header, section table, back to back sections and trailer of a version 1 segment, with the three level gram directory expanded](../img/segment-layout.svg)

*Caption: the header is followed by sections with no gaps, and the directory splits a gram key into 10 + 10 + 12 bits.*

The byte layout, in order:

1. Header: magic `URS2SEG\0` (8 bytes), major version 1 (u16), section count (u16), capability bits (u32), file count (u64), whole file length (u64).
2. Section table: one 24 byte entry per section, ascending by id, with id (u32), CRC32C (u32), offset (u64) and length (u64).
3. Reserved u32 (zero) and CRC32C of the header bytes before it.
4. Sections back to back in any order, with no gaps or overlaps. A plain segment has 8 sections, ids 0 to 7; adding slice and units gives 10, ids 8 and 9. The header is `32 + 24 x sections + 8` bytes, so 232 bytes for 8 sections.
5. Trailer: the magic repeated at EOF.

Capabilities are bits: `CAP_G4` 1, `CAP_W4` 2, `CAP_G3` 4, `CAP_SIZE` 8, `CAP_SLICE` 16, `CAP_UNITS` 32 and `CAP_UNIT_GROUPS` 64; `ALL` is 15. The low 16 bits are required and the high 16 bits are optional. Gram keys are big endian: g4 takes every 4 bytes as a u32, w4 takes every 8 byte window whose odd bytes are zero and even bytes are printable ASCII as a u32, and g3 takes every 3 bytes as a 24 bit key. Each kind has 4,096 partitions from the top 12 bits. The directory has three levels of 10 + 10 + 12 bits, using 128 byte node bitmaps and 4,096 gram blocks. A posting list starts with the varint tag `2 x count + codec`; codec 0 is varint gaps and codec 1 is Elias Fano over `0..universe`. File ids are dense and local; section 7 holds a 40 byte row per file (u64 catalog id plus 32 byte SHA-256), and section 6 holds a u64 size per file. Chunked segments add units (section 9) and, after compaction, unit groups under `CAP_UNIT_GROUPS`.

```mermaid
flowchart TB
    A[Map segment] --> B{Magic and version ok?}
    B -->|bad version| X[Refuse: unsupported segment version]
    B -->|ok| C{Required capabilities known?}
    C -->|unknown bit| Y[Refuse: unknown capability bits]
    C -->|ok| D{Header CRC, trailer and tiling ok?}
    D -->|gap or overlap| Z[Refuse: layout error]
    D -->|ok| E{Open or verify?}
    E -->|open| F[Fast path: ready]
    E -->|verify| G[Check every section CRC and decode]
```

*Caption: opening checks only cheap fields; `ursadb verify` adds the full decode.*

## Why it is faster

The sparse directory and compact codecs cut index size. A one million file slice of SOREL (1.898 TB raw) stored 0.82 to 0.86 bytes per corpus byte, measured in a cloud container (estimate), against about 1.42 for the 1.x format ([Performance](../concepts/performance.md)). Checking the header, layout and CRC instead of decoding everything dropped pre publish verify from 8.5 s to 0.18 s on a one shot build in the same cloud container (estimate), with full decoding still in `ursadb verify` ([Performance](../concepts/performance.md)).

## Configuration

The byte layout is fixed by version 1; no flag changes field order. Two build flags add sections: `--partitions A..B[/STEP]` sets `CAP_SLICE` and section 8, and `--chunk-bytes N` sets `CAP_UNITS` and section 9. See [CLI reference](../reference/cli.md). Hard limits are in [Limits](../reference/limits.md): 2^32 - 1 files per segment, u64 catalog ids and file sizes, u32 unit counts, at most 5 bytes or 35 bits per varint, 1 to 4,096 grams per block and a required capability mask of 0xffff.

## Design decisions and trade-offs

Everything is little endian and the version is 1, pinned by a golden fixture so a segment written now stays readable later. Unknown high capability bits and unknown section ids are ignored, so the format can grow without a new major version; unknown required bits are refused to avoid silently dropping matches. Varints win ties with Elias Fano, and bitmap block encoding is used only when Elias Fano would exceed 512 bytes. Dense local ids keep posting numbers small at the cost of a mapping step for final results.

## Edge cases and failure modes

- Bad version: a major version other than 1 is refused with `unsupported segment version`.
- Unknown required capability: an unknown bit in the low 16 bits is refused with `unknown capability bits`.
- Bad CRC: `ursadb verify` reports it; the open path checks only the header CRC, so a section CRC is caught on verify.
- Gap between sections: sections must tile from header to trailer with no gaps or overlaps, and a layout error is refused at open.

## Related

- [Segment file format reference](../reference/segment-format.md)
- [Limits](../reference/limits.md)
- [Architecture](../concepts/architecture.md)
