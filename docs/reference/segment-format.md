# Segment file format

This page specifies the on-disk format of a segment, version 3, as `ursadb-core` writes and reads it.

A segment is one immutable file that lists every four neighbouring bytes of its files with all files they occur in. It lists other files only for bytes that start or end with zeros and for packed files, as explained below. File ids are dense, `0` to `file count - 1`, and local to the segment. All integers are little-endian. The extension `.seg` is a convention; ursadb does not check it.

## Rows

Four neighbouring bytes `w x y z` are listed in the **row** of three of them. The lower of the two in the middle is the **centre**, or `x` if they are equal; 1 counts as the lowest byte, 255 as the last but one and 0 as the highest. The row is the centre with the byte at either side of it, `w x y` or `x y z`, and an entry of the row has the fourth byte and the file id.

In a row `a c b` with the centre `c`, entries have the byte **before** these three if `c` is lower than `a`, and the byte **after** them if `c` is not higher than `b`. This is the same for all entries of a row: a third of the rows needs both bytes, a third one of them, and a third none. Those are always empty.

Each byte of a file is the centre of one entry at most, as if two zeros stood in front of the file and behind it. Bytes that start or end with zeros are therefore also listed where a file, or a unit, starts or ends with the rest of them.

- **Row number.** The three bytes, read as a little-endian number and multiplied by `0x9e3779b9`, modulo 2^24, are `p`. The row's number is `(p mod 2^16) x 2^8 + p / 2^16`, rounded down. Rows with the same first two bytes differ in the low 8 bits only.
- **Packed files.** A file is packed if its first 2 MiB hold at least 1 MiB and about half as many distinct three bytes as bytes or more. It has entries only in the **common** rows: those whose three bytes are all from `0x20` to `0x7e`, and those whose first or last byte is 0. Each stretch of up to 8 MiB of it, and the 256 bytes behind that, are a **tile**: a bit per row number, set if the row's three bytes occur there. A chunked segment treats no file as packed.

In a chunked segment, rows hold units in place of files.

| Literal | What is read |
| --- | --- |
| Four bytes | Their row, for the entries with the fourth byte |
| More | The same for every four bytes in it. If two of those have the same centre, both bytes have to be in one entry |
| Three bytes `x y z` | All entries of their row or, if that is always empty, those with `x` before in the 256 rows that start with `y z` |

## Header

One page of 4,096 bytes, zero where nothing is listed.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | Magic `URS2SEG\0` |
| 8 | 2 | Version, u16: `3` |
| 10 | 2 | Section count, u16: 10 |
| 12 | 4 | Capability bits, u32 |
| 16 | 8 | File count, u64 (at most 2^32 - 1) |
| 24 | 8 | Length of the whole file in bytes, u64 |
| 32 | 24 per section | Section table, ascending by id. Each entry: id u32, 0 u32, offset u64, length u64 |
| 272 | 4 | Columns: what the ids in rows are below, files or units |
| 276 | 4 | Tile count |
| 280 | 4 | Row bits: 24, or 18 in a small segment |
| 284 | 16 | 8 MiB, 256, `0x9e3779b9` and 0, u32 each |
| 304 | 8 | Entries in all rows, u64 |
| 312 | 32 | Fingerprint of what the segment was made from |
| 344 | 32 | Digest: SHA-256 of this page with the digest zeroed, then of the last section |

The fingerprint lets a repeated command recognise its own result. It covers paths, sizes, times, devices and inode numbers, so the same files in another place give a segment with other bytes and the same answers.

| Capability bit | Meaning |
| --- | --- |
| 1, 2, 4, 8 | Always set |
| 32 | Chunked segment |
| 128 | Some files are packed |

A reader refuses any other version, bit, constant or section table.

## Sections

| Id | Section | Contents |
| --- | --- | --- |
| 0 | rows | The entries of all rows |
| 1 | directory | Per 64 rows, 76 bytes that tell how many entries each has and where they are |
| 2 | long rows | Per row of 128 entries and more, 16 bytes |
| 3 | tiles | Per row number of 24 bits, one bit per tile, in whole bytes; from 4,096 bytes on a multiple of 512 |
| 4 | tile files | The file of each tile, u32 |
| 5 | sizes | Per file, its length, u64 |
| 6 | catalog ids | Per file, u64 |
| 7 | units | Chunked segments only |
| 8 | page checksums | CRC32C of every page before this section, u32; that of the header page is 0, since the digest covers it |
| 9 | checksums of checksums | CRC32C of every page of section 8, u32 |

Tiles come first in the file, then the rows, in any order. The sections from the directory on are what a [fast copy](cli.md#ursadb-fast-copy) holds, behind the same header page.

A page is checked when it is first read, against a checksum that is itself covered by the digest. Damage is therefore an error and never a file that is not found.

### Entries

An entry is the byte before, the byte after, whichever of them its row needs, and then the file id in 2 bytes for up to 65,536 columns, 3 for up to 2^24, and 4 above. The same entry may be in a row more than once, unless the row is sorted.

A segment of up to about 16,777,216 entries has 2^18 rows; the header says which. Each stands for 64 rows, those whose numbers have the same upper 18 bits. Its entries start with two bytes in any case, the second one 0 if the row needs only one, and then have a byte with the lower 6 bits of the row's number.

### Directory

| Bytes | Field, per 64 rows |
| --- | --- |
| 8 | File offset of the first of their short rows, u64. The others follow in the order of their numbers |
| 4 | Number of long rows before these 64, u32 |
| 64 | A byte per row: the number of its entries, or for a long row 128 and more |

For a long row with `n` entries, the byte is `128 + 4 x (e - 7) + m`, at most 255, where `2^e` is the highest power of two in `n` and `m` the two bits of `n` below that one. A query takes this as about how many there are.

### Long rows

A merge that drops repeats can leave a long row with fewer than 128 entries; it stays a long one. A record is a number of 128 bits. From the lowest on, 47 bits are the file offset of the row, one is set if the row is sorted, 40 are its length in bytes and 40 the number of its entries.

A build sorts rows of 2,048 entries or more, a merge all long ones, and neither does in a segment with 2^18 rows. The entries of a **sorted** row are numbers: the byte before, below it the byte after, whichever the row needs, and below those the file id in as many bits as the largest one has. They ascend, and no two are the same.

The numbers are coded 64 at a time, and those left at the end as a shorter block. `s` is the smallest that a block can start with: 0 for the first one, and for the others one more than the last number of the block before. Of the number `v` at place `i`, counted from 0, the block has `d = v - s - i`.

| Bytes | Contents of a block of `N` numbers |
| --- | --- |
| 1 | `b`, at most 48 |
| `N / 4`, rounded up | A bitmap, lowest bit first. For each number, bit `d / 2^b + i` is set, with the quotient rounded down |
| `N x b / 8`, rounded up | The low `b` bits of each `d`, lowest bit first |

Behind the blocks there is a **head** for every 512 numbers but the first: `s` of the block that starts there and the offset of that block in the row, 6 bytes each. A look-up searches the heads and then reads the blocks from one of them on.

### Units

The header, 40 bytes: window, shortest, average and longest chunk length (u32 each); unit count, bytes of all files and bytes of the distinct chunks (u64 each). Then `unit count + 1` u64 values: where each unit's files start, and where the last one's end, as indexes into the u32 file ids that follow. A unit has each file id once, in no promised order. See [Index chunks for proximity queries](../guides/chunked-segments.md#how-it-works).

## Compatibility

ursadb reads version 3 only. Segments of versions 1 and 2 and the index files of ursadb 1.x have to be built again from the files. The test `the_same_files_make_the_same_bytes` pins the format: a change to it needs a new version.

## Related

- [Verify a segment](../guides/verify-a-segment.md)
- [Limits](limits.md)
