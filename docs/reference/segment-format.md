# Segment file format

This page specifies the on-disk format of a segment, version 1, as `ursadb-core` writes and reads it. A picture of the layout is in [Segment format](../internals/segment-format.md).

A segment is one immutable file that maps grams to the files that contain them. File ids are dense, `0` to `file count - 1`, and local to the segment. All integers are little-endian. The extension `.seg` is a convention; ursadb does not check it.

## Header

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 8 | Magic `URS2SEG\0` |
| 8 | 2 | Major version, u16: `1` |
| 10 | 2 | Section count, u16 |
| 12 | 4 | Capability bits, u32 |
| 16 | 8 | File count, u64 (at most 2^32 - 1) |
| 24 | 8 | Length of the whole file in bytes, u64 |
| 32 | 24 per section | Section table, ascending by id. Each entry: id u32, CRC32C u32, offset u64, length u64. |
| after the table | 4 | Reserved, u32, must be 0 |
| after that | 4 | CRC32C of the header up to here, u32 |

The header is `32 + 24 x sections + 8` bytes: 232 bytes for the 8 sections of a plain segment.

The file ends with the magic again, as a trailer.

## Capability bits

| Bit | Name | Meaning |
| --- | --- | --- |
| 1 | `CAP_G4` | g4 postings and directory present |
| 2 | `CAP_W4` | w4 postings and directory present |
| 4 | `CAP_G3` | g3 postings and directory present |
| 8 | `CAP_SIZE` | Size column present |
| 16 | `CAP_SLICE` | Partial segment: holds only a slice of gram space |
| 32 | `CAP_UNITS` | Chunked segment: g4 and w4 lists hold unit ids |
| 64 | `CAP_UNIT_GROUPS` | Original file and unit ranges in a compacted chunked segment |
| 128 | `CAP_PACKED` | Some files are packed, and only some of their g4 grams list them |

The low 16 bits are required: a reader refuses a segment with a bit there that it does not know (`unknown capability bits`), because skipping an index it cannot read could return fewer files than it should. The high 16 bits are optional: they mark additions that do not change what the known sections mean, and a reader ignores the ones it does not know. A reader also ignores sections with ids it does not know. So version 1 can grow new sections without a new major version. Any other major version is refused (`unsupported segment version`).

## Sections

| Id | Section | Present when | Length |
| --- | --- | --- | --- |
| 0 | g4 postings | `CAP_G4` | varies |
| 1 | g4 directory | `CAP_G4` | varies |
| 2 | w4 postings | `CAP_W4` | varies |
| 3 | w4 directory | `CAP_W4` | varies |
| 4 | g3 postings | `CAP_G3` | varies |
| 5 | g3 directory | `CAP_G3` | varies |
| 6 | sizes | `CAP_SIZE` | 8 x file count |
| 7 | file ids | always | 40 x file count |
| 8 | slice | `CAP_SLICE` | 6 |
| 9 | units | `CAP_UNITS` | varies |

A section exists if and only if its capability bit is set. Sections follow the header back to back, in any order, and fill the file up to the trailer with no gaps or overlaps. The writer puts them in the order postings (g4, w4, g3), directories (g4, w4, g3), file ids, sizes, slice, units.

Each section has a CRC32C over its bytes in the section table. Opening a segment checks the header CRC, the magic, the version, the capabilities, the file length, the trailer and the tiling. `ursadb verify` checks every section CRC and decodes everything.

### File ids and sizes

- File ids: per file, the catalog id (u64) and the SHA-256 of its content (32 bytes), in file id order. For a `:zstd` input, the hash is of the decompressed bytes.
- Sizes: per file, its length in bytes, u64.

### Slice

Three u16: start, end and step of the partitions held. Only the canonical form is accepted: `end` is one past the last partition taken, and a slice of every partition is refused.

### Units

The header, 40 bytes: window, shortest, average and longest chunk length (u32 each); unit count, bytes of all files and bytes of the distinct chunks (u64 each). Then `unit count + 1` u64 values: where each unit's files start, and where the last one's end, as indexes into the u32 file ids that follow. Each unit's file ids are ascending. See [Index chunks for proximity queries](../guides/chunked-segments.md#how-it-works).

Compaction adds the byte counts of the inputs. With `CAP_UNIT_GROUPS`, the file ids are followed by pairs of u32 values giving one past the last file and one past the last unit of each original range. The total file and unit counts give the last range's ends. The file ends increase strictly. Unit ends can repeat for ranges with files that have no units. Each unit's files belong to its range.

## Posting lists

A posting list holds the ascending ids that contain one gram: file ids, or unit ids for g4 and w4 in a chunked segment. It starts with a varint (LEB128) tag `2 x count + codec`, then the ids in whichever coding is smaller (codec 0 on ties):

- codec 0: the first id, then each gap to the previous id, as varints;
- codec 1: Elias-Fano over the universe `0..N`, where `N` is the file count (or unit count): `count` low parts of `floor(log2(N / count))` bits packed LSB first, then a unary high-bit vector, both rounded up to whole bytes.

Lists of one kind are stored in ascending gram order. Every list has at least one id; a gram that occurs in no file has no list.

## Gram keys and partitions

A g4 or w4 key is a u32 and a g3 key a 24-bit number, built as [Query IR](query.md#gram-kinds) defines. `ursadb dump-postings` prints keys as 8 hex digits, so the g3 key of `ELF` prints as `00454c46`. Each kind's keys are split into 4096 partitions by their top 12 bits, in key order; a partial segment holds only some of them. The w4 key 0 is not a gram: its list holds the [packed files](query.md#gram-kinds).

## Directories

A directory finds a gram's list in three steps, splitting the 32-bit key into 10 + 10 + 12 bits (a g3 key is a 24-bit number in the same space):

1. The last 8 bytes of the section hold the offset of the root node.
2. The root node maps the top 10 bits to a mid node, which maps the next 10 bits to a block. A node is a 1024-bit bitmap (16 u64 words) followed by one u64 offset per set bit, in bit order.
3. A block covers 4096 consecutive grams and lists the ones present by their low 12 bits, with the offset of each one's posting list.

Block layout:

| Size | Field |
| --- | --- |
| 8 | Posting base offset, u64 |
| 2 | Gram count, u16 |
| 1 | Gram coding, u8: 1 = 4096-bit bitmap, 0 = Elias-Fano over `0..4096`, whichever is smaller |
| 1 | Offset low-part width, u8 |
| 2 | Offset high-vector byte count, u16 |
| varies | The grams' low 12 bits in that coding |
| varies | The posting offsets, Elias-Fano coded relative to the base |

Node and block offsets are relative to the directory section; posting offsets are relative to the postings section. Blocks and nodes are written as soon as they are complete, so a writer holds one of each plus the root.

## Compatibility

There is one format version, 1. The fixture `crates/ursadb-core/tests/fixtures/v1.seg` pins version 1 byte for byte: the tests build the same input again and compare. A change to the format fails them and needs a new major version. ursadb cannot read the index files of ursadb 1.x.

## Related

- [Segment format internals](../internals/segment-format.md)
- [Verify a segment](../guides/verify-a-segment.md)
- [Limits](limits.md)
