# Glossary

Short definitions of the terms used across the concept and guide pages, written for the first time you meet them.

**Segment.** One file, written once, that indexes a set of files. It never changes after publication, so readers need no locks. [Segment file format](../reference/segment-format.md).

**Gram.** A short byte sequence extracted from every file at build time. g4 is every 4 bytes as a big-endian u32, w4 is every 8-byte window with odd bytes zero and even bytes printable ASCII, and g3 is every 3 bytes as a 24-bit key. [Query IR](../reference/query.md).

**Postings.** The posting list of a gram is the sorted list of local file ids that contain it. It uses varint gaps or Elias-Fano, whichever is smaller; a single id is special-cased. [Segment file format](../reference/segment-format.md).

**Directory.** The three-level lookup inside a segment that maps a gram key to its posting list, with a 10+10+12 bit key split, 128-byte node bitmaps and blocks of 4,096 grams.

**Capability.** A bit that says which sections a segment has: G4=1, W4=2, G3=4, SIZE=8, ALL=15, SLICE=16, UNITS=32, UNIT_GROUPS=64. Known low bits are required; unknown high bits are ignored. [Limits](../reference/limits.md#fixed-engine-constants).

**Partition.** One of 4,096 slices of a gram kind's key space, taken from the top 12 bits of the key. Builds and merges work a partition at a time.

**Catalog id.** The u64 number your manifest assigns to a file. `select` returns these; they are not the dense local ids stored in posting lists. [CLI reference](../reference/cli.md).

**Candidate.** A file id returned by `select`: a file that may match. The list is a superset of the true matches, and the scan removes the extras. [How the index narrows a search](narrowing.md).

**Query IR.** The JSON tree passed to `select`, with nodes such as `all`, `lit`, `filesize_lt`, `filesize_le`, `size`, `and`, `or`, `min` of and `near`. [Query IR](../reference/query.md).

**Elias-Fano.** A compact encoding for a sorted list of ids over a known universe. It is used for postings and directory blocks when it is smaller than the alternative.

**Compaction.** Merging several segments into one so there are fewer sets to query. Callers see successive immutable segment sets; there is no generation type or flag in ursadb. [Compact segments](../guides/compact-segments.md).

**Fast copy.** A `<segment>.fast` file holding the segment header and every section except postings, so a query can read directories from a fast directory and fall back to the segment when needed. [Fast copy and I/O](../internals/fast-copy-and-io.md).

**Chunk and near.** A chunked segment records which few-kilobyte chunk a gram appears in. A `near` node with a `span` requires its child strings to occur close together in the same file. [Chunked segments](../guides/chunked-segments.md).

**Deadline.** A limit on how long a query may run. If it is reached, `select` reports `complete false` and the ids may miss matches, so you discard the result. [How the index narrows a search](narrowing.md).

**mmap advice.** Hints such as MADV_RANDOM on gram sections, MADV_WILLNEED for sequential reads and MADV_DONTNEED to release pages. Hints change which pages are read, never the result. [Fast copy and I/O](../internals/fast-copy-and-io.md).

**Pack.** A file holding many zstd-compressed samples back to back. A manifest line `ID:zstd@OFFSET+LENGTH<tab>PATH` points at one sample inside it, and the build indexes the decoded bytes. [Build an index](../guides/build-an-index.md).

**Checksum.** CRC32C stored per section and in the header. `verify` checks them and then decodes every list and directory, while `verify_checksums` checks only the CRCs. [Verify a segment](../guides/verify-a-segment.md).

## Related

- [Architecture overview](architecture.md)
- [How the index narrows a search](narrowing.md)
- [Segment file format](../reference/segment-format.md)
