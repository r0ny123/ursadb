# Segment format

A segment is one immutable file that lists every four neighbouring bytes of its files with the files they occur in. This page explains why the bytes are laid out as they are; the normative field list is in [Segment file format](../reference/segment-format.md).

!!! info "In short"
    - Three of every four neighbouring bytes are a row, and its entries have the fourth byte and the file. So the index is exact: no hashes that two values could share.
    - Which three depends on the bytes alone, and neighbouring fours mostly agree on it. So one entry often lists two of them, and there are fewer entries than fours.
    - A byte per row says how many entries it has, which is all a query needs to find the rarest part of a literal.
    - Every 4 KiB page has a checksum that is checked when the page is first read, and one digest in the header covers the whole file.

## What it does and where it sits

The segment format is the contract between the builder, the query engine and the verifier. It sits below every other component; see [Architecture](../concepts/architecture.md) for the picture.

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: the segment files that ursadb build writes, ursadb compact merges and ursadb select reads](../img/where-segment-format.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: a gram key was looked up in a fixed 128 MiB offset table with a slot for every possible key, inside a dataset of the 1.x database that was changed in place. Now: three bytes give a row number, a byte per row tells how many entries the row has, and the row lists the bytes next to those three and their files, in one immutable segment file with checksums](../img/segment-before-after.svg)

*Notice that one kind of row replaces four kinds of index, each of which had its own offset table.*

| | 1.x | Now |
| --- | --- | --- |
| Container | a mutable database of datasets | one immutable, versioned file |
| What is indexed | up to four index types: three bytes, text, a hash of four bytes, wide text | one set of rows for exact four bytes, wide text included |
| Finding a list | a 128 MiB offset table per index type, 49% of a 7.26 GiB database | a directory of about 20 MB per segment |

The 1.x figures are from the removed daemon; see [Performance](../concepts/performance.md#index-size).

## How it works

![The sections of a segment from top to bottom: header with a digest, tiles for packed files, rows, directory, tables per file, page checksums; and a lookup that takes three of four bytes as the row, reads the row's count and the offset of its group from the directory, and picks the entries in the row by the fourth byte](../img/segment-layout.svg)

*Notice that the fourth byte is only needed at the very end: count and offset depend on the row alone.*

**Rows.** Of four neighbouring bytes, the lower one of the two in the middle is the centre, and the row is that byte with its neighbours on both sides. The fourth byte is in the entry. Take `v i r u s`: in `viru` the centre is `i`, in `irus` it is `r`, because both are lower than the byte next to them. A byte that is lower than both its neighbours is the centre of two fours, the one that ends with the byte after it and the one that starts with the byte before it. They have the same row, so they share an entry with two bytes, the one before and the one after. That happens about a third of the time, and it is why a segment has a quarter to a third fewer entries than there are fours.

What a query needs to know is only which bytes a row stores, and the row's own three bytes say that: the one before if the centre is lower than the first of the three, the one after if it is not higher than the last.

**Zeros and wide text.** Which byte is lower is a matter of definition, so 0 counts as the highest of all. In UTF-16LE text every other byte is 0. The characters are then always the centres, and one entry holds three characters: `0 i 0` with `v` before and `r` after. Wide strings that share only two characters are told apart without a second index for them.

**Three bytes.** A literal of three bytes is a row, and all of its entries are the answer. Only if the row never has entries, because neither neighbour would be stored, its last byte is the centre of the fours that start with it. Then the answer is in the 256 rows that start with its last two bytes, in the entries with its first byte before them. The row numbers are made so that these 256 lie side by side.

**Ends of files.** The last bytes of a file have no neighbours. Two zeros stand in for them, at the start as well, so every three bytes of a file are found. In return, a literal that ends in zeros may match a file that ends in the rest of it.

**Row numbers.** Three bytes are multiplied by an odd constant and turned by eight bits. No two rows share a number, and common ones are spread, so that the partitions a build works in are about equally full.

**Finding a row.** Most rows are short. The directory has a byte per row for its number of entries and one file offset for every 64 rows, together in 76 bytes, so one page tells how rare a row is and where to find it. The rest is adding up at most 63 bytes. Rows of 128 entries and more have a record of 16 bytes instead, with an offset of their own.

**Small segments.** With 2^24 rows the directory takes 20 MB, which would be most of a small segment. A segment of up to about 16,777,216 entries therefore has 2^18 rows that each stand for 64, and six more bits in every entry tell them apart. Its directory takes about 0.3 MB.

**Long rows.** A long row is worth sorting: byte before, byte after and file id together are one ascending list of numbers, in blocks of 64. A block has of every number only what the ones before it do not tell already, in about two bits more than the logarithm of the average gap. In a list where nearly every file occurs that is little more than two bits per file. A small table at the end of the row says where each eighth block starts, so a look-up reads a few pages of the row, however long it is.

**Packed files.** A compressed or encrypted file has a new entry at nearly every byte, which costs more than twice its size and tells a query almost nothing. If the first 2 MiB of a file look like that, it is listed only in the **common** rows: three characters from space to `~`, or a zero first or last. Random bytes have one entry of sixteen there. Literals of text have all of theirs, and those of code about a third. For the other rows, every 8 MiB stretch gets a tile: one bit for each of the 2^24 three bytes there can be. A literal can only be in the file if all its three-byte windows are in one tile. Stretches overlap by 256 bytes, so no literal falls between two.

**Checksums.** Every page has a CRC32C, the pages of those checksums have one each, and the header holds a SHA-256 over itself and that last list. The digest therefore changes with any byte of the file, and it can be read without reading the file.

```mermaid
flowchart TB
    A[Map segment] --> B{Magic, version 3, constants?}
    B -->|no| X[Refuse: not a segment, or unsupported version]
    B -->|yes| C{Length and sections tile the file?}
    C -->|no| Z[Refuse: truncated or corrupt]
    C -->|yes| D{Digest matches header and last section?}
    D -->|no| W[Refuse: checksum mismatch in header]
    D -->|yes| E[Open]
    E --> F[Page read for the first time]
    F --> G{CRC32C matches?}
    G -->|no| Y[Error: checksum mismatch in page N of PATH]
    G -->|yes| H[Use it, remember that it is intact]
```

*Notice that a damaged page is an error at the moment it would be used, never a file that is not found.*

## Why it is smaller and faster to read

A segment takes 0.76 bytes per input byte for 2,000 malware files and 0.65 for 40,000 small ones, and 0.65 and 0.58 once it was merged, against 1.06 for 1.x on the same malware files ([Performance](../concepts/performance.md#index-size)). An entry of a large segment is 3 or 4 bytes for up to 65,536 files, less in long rows, and often stands for two fours. Nothing is stored for what does not occur except the directory, whose size is fixed.

Exact bytes also mean fewer candidates than a hash: over 40,000 small files, 6,460 rules gave 313,215 candidate pairs of rule and file, 309,996 of which really hold the literals.

## Configuration

The layout is fixed by the version. `--chunk-bytes N` makes the rows list chunks instead of files and adds the units section; see [Index chunks for proximity queries](../guides/chunked-segments.md). The bounds are in [Limits](../reference/limits.md).

## Design decisions and trade-offs

- **Exact bytes, and only long rows are coded.** Entries of short rows are stored as they are, in any order. Coding them would cost time in every build and save little on a few ids. A build codes rows of 2,048 entries and more, a merge those of 128 and more: what it writes is there to stay.
- **Rows of 64 per offset.** One offset per row would take 128 MiB in every segment. One per 64 rows takes 3 MiB, and adding up the counts before a row reads one cache line.
- **Two sizes of directory, not a scale.** Small segments need a small one, but every size in between would be another case to test.
- **No optional bits.** A reader refuses every bit, constant or section it does not know. A segment can be built again from the files; a match that was silently dropped cannot be noticed.
- **What it gives up.** Literals of one or two bytes match every file. A packed file costs 2 MiB of tile per 8 MiB, and at least 16 MiB per segment that has any, because a row of tiles is at least a byte.

## Edge cases and failure modes

- An empty file has no entries. It is a candidate only for conditions that match every file, or its size.
- A segment of version 1 or 2 is refused, for example with `unsupported segment version 2`.
- A file cut short is refused with `truncated segment`.
- Damage in a page that no query reads goes unnoticed until [`ursadb verify`](../guides/verify-a-segment.md) reads it.

## Related

- [Segment file format](../reference/segment-format.md)
- [Limits](../reference/limits.md)
- [Query engine](query-engine.md)
