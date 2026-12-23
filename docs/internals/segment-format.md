# Segment format

A segment is one immutable file that maps grams to the files that contain them. This page is the contributor view of those bytes; the normative field list is in [Segment file format reference](../reference/segment-format.md).

!!! info "In short"
    - Version 1 starts with a 232 byte header for a plain segment, ends with a repeated magic, and has a CRC32C for the header and for each section.
    - A sparse three-level directory finds a gram in blocks of 4,096 grams; empty gram ranges cost nothing.
    - Posting lists use varint gaps or Elias-Fano, whichever is smaller, over dense local file ids.

## What it does and where it sits

The segment format is the storage contract between the builder, the query engine and the verifier. It sits below every other component; see [Architecture](../concepts/architecture.md) for the picture.

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: the segment files that ursadb build writes, ursadb compact merges and ursadb select reads](../img/where-segment-format.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: a gram key was looked up in a fixed 128 MiB offset table with a slot for every possible key, inside a dataset of the 1.x database that was changed in place. Now: a sparse three-level directory holds only the grams present and gives the offset of a varint or Elias-Fano posting list, in one immutable segment file](../img/segment-before-after.svg)

*Notice that the fixed table is gone: the directory grows with the grams a segment holds, not with every possible key.*

| | 1.x | Now |
| --- | --- | --- |
| Container | a mutable database of datasets | one immutable, versioned file |
| Gram lookup | a 128 MiB uint64 offset table per index type, 49% of a 7.26 GiB database | a sparse three-level directory per gram kind |
| Building the lists | a radix sort of every gram occurrence, 60.76% of build CPU | sorted runs merged one partition at a time |

The 1.x figures are from profiles of the removed daemon; see [Performance](../concepts/performance.md).

## How it works

![The sections of a segment from top to bottom: header, posting lists, directories, file ids and sizes, optional slice and units; and a lookup that goes from the directory's root node by the top 10 bits of the gram to a mid node by the next 10 bits and a block by the last 12, which points at the posting list](../img/segment-layout.svg)

*Notice that a lookup reads three small directory pieces before it touches a posting list.*

The byte layout, in order:

1. Header: magic `URS2SEG\0` (8 bytes), major version 1 (u16), section count (u16), capability bits (u32), file count (u64), whole file length (u64).
2. Section table: one 24 byte entry per section, ascending by id, with id (u32), CRC32C (u32), offset (u64) and length (u64).
3. Reserved u32 (zero) and CRC32C of the header bytes before it.
4. Sections back to back in any order, with no gaps or overlaps. A plain segment has 8 sections, ids 0 to 7; adding slice and units gives 10, ids 8 and 9. The header is `32 + 24 x sections + 8` bytes, so 232 bytes for 8 sections.
5. Trailer: the magic repeated at EOF.

Capabilities are bits: `CAP_G4` 1, `CAP_W4` 2, `CAP_G3` 4, `CAP_SIZE` 8, `CAP_SLICE` 16, `CAP_UNITS` 32, `CAP_UNIT_GROUPS` 64 and `CAP_PACKED` 128; `ALL` is 15. The low 16 bits are required and the high 16 bits are optional. Gram keys are big-endian: g4 takes every 4 bytes as a u32, w4 takes every 8 byte window whose odd bytes are zero and even bytes are printable ASCII as a u32, and g3 takes every 3 bytes as a 24 bit key. Each kind has 4,096 partitions from the top 12 bits. The directory has three-levels of 10 + 10 + 12 bits, using 128 byte node bitmaps and 4,096 gram blocks. A posting list starts with the varint tag `2 x count + codec`; codec 0 is varint gaps and codec 1 is Elias-Fano over `0..universe`. File ids are dense and local; section 7 holds a 40 byte row per file (u64 catalog id plus 32 byte SHA-256), and section 6 holds a u64 size per file. Chunked segments add units (section 9) and, after compaction, unit groups under `CAP_UNIT_GROUPS`.

```mermaid
flowchart TB
    A[Map segment] --> B{Magic and version ok?}
    B -->|bad version| X[Refuse: unsupported segment version]
    B -->|ok| C{Header CRC ok?}
    C -->|mismatch| W[Refuse: checksum mismatch in header]
    C -->|ok| D{Required capabilities known?}
    D -->|unknown bit| Y[Refuse: unknown capability bits]
    D -->|ok| T{Length, trailer and tiling ok?}
    T -->|gap or overlap| Z[Refuse: sections do not tile the file]
    T -->|ok| E{Open or verify?}
    E -->|open| F[Fast path: ready]
    E -->|verify| G[Check every section CRC and decode]
```

*Notice that opening checks only cheap fields; `ursadb verify` adds the full decode.*

## Why it is faster

The sparse directory and compact codecs cut index size: 1.19 bytes per corpus byte for a full index of 3,900 files, and an estimated 0.82 to 0.86 at a million SOREL files, calibrated from slices, against about 1.42 for 1.x ([Performance](../concepts/performance.md)). Checking the header, layout and CRC instead of decoding everything dropped pre publish verify from 8.5 s to 0.18 s on a one-shot build in the same cloud container (estimate), with full decoding still in `ursadb verify` ([Performance](../concepts/performance.md)).

## Configuration

The byte layout is fixed by version 1; no flag changes field order. Two build flags add sections: `--partitions A..B[/STEP]` sets `CAP_SLICE` and section 8, and `--chunk-bytes N` sets `CAP_UNITS` and section 9. See [CLI reference](../reference/cli.md). Hard limits are in [Limits](../reference/limits.md): 2^32 - 1 files per segment, u64 catalog ids and file sizes and u32 unit ids. The fixed format bounds are in [Fixed engine constants](../reference/limits.md#fixed-engine-constants): at most 5 bytes or 35 bits per varint, 1 to 4,096 grams per block and a required capability mask of 0xffff.

## Design decisions and trade-offs

Everything is little-endian and the version is 1, pinned by a golden fixture so a segment written now stays readable later. Unknown high capability bits and unknown section ids are ignored, so the format can grow without a new major version; unknown required bits are refused to avoid silently dropping matches. Varints win ties with Elias-Fano, and bitmap block encoding is used only when Elias-Fano would exceed 512 bytes. Dense local ids keep posting numbers small at the cost of a mapping step for final results.

## Edge cases and failure modes

- Bad version: a major version other than 1 is refused with `unsupported segment version`.
- Unknown required capability: an unknown bit in the low 16 bits is refused with `unknown capability bits`.
- Bad CRC: `ursadb verify` reports it; the open path checks only the header CRC, so a section CRC is caught on verify.
- Gap between sections: sections must tile from header to trailer with no gaps or overlaps; otherwise open fails with `corrupt segment: sections do not tile the file`.

## Related

- [Segment file format reference](../reference/segment-format.md)
- [Limits](../reference/limits.md)
- [Architecture](../concepts/architecture.md)
