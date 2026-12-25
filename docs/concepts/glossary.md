# Glossary

Short definitions of the terms used across these pages, written for the first time you meet them.

**Segment.** One file, written once, that indexes a set of files. It never changes after publication, so readers need no locks. [Segment file format](../reference/segment-format.md).

**Value.** Four bytes that follow each other somewhere in a file, at any offset. A segment lists every value of every file. [Query IR](../reference/query.md#gram-kinds).

**Centre.** The lower one of the two bytes in the middle of a value, the first if they are equal. 0 counts as the highest byte.

**Row.** Where a value is listed: three of its bytes, the centre and the ones next to it, are the row, and the row holds an entry of the fourth byte and the file id for each file with the value. Two values around the same centre share an entry. [Segment format](../internals/segment-format.md).

**Directory.** The section that tells how many entries a row has and where it is. It takes about 20 MB in a large segment and 0.3 MB in a small one.

**Partition.** One of 4,096 slices of the rows. Builds and merges work on one at a time.

**Packed file.** A file that looks compressed or encrypted. It is only listed in the rows of text and in those with a zero at one end, and it gets tiles for the others.

**Tile.** For 8 MiB of a packed file, one bit for every three-byte value: set if it occurs there.

**Piece.** What a build writes when its memory is full: a segment of its own on scratch, merged with the others at the end. [Builder and indexer](../internals/builder-and-indexer.md).

**Catalog id.** The u64 number your manifest assigns to a file. `select` returns these; they are not the dense file ids stored in rows. [CLI reference](../reference/cli.md).

**Candidate.** A file id returned by `select`: a file that may match. The list is a superset of the true matches, and the scan removes the extras. [How the index narrows a search](narrowing.md).

**Query IR.** The JSON tree passed to `select`, with nodes such as `all`, `lit`, `filesize_lt`, `filesize_le`, `size`, `and`, `or`, `min` of and `near`. [Query IR](../reference/query.md).

**Compaction.** Merging several segments into one so there are fewer to query. Callers see successive sets of immutable segments; there is no generation type or flag in ursadb. [Compact segments](../guides/compact-segments.md).

**Fast copy.** A `NAME.fast` file with a segment's header and everything but its rows and tiles, for a faster disk. [Fast copy and I/O](../internals/fast-copy-and-io.md).

**Chunk, seam and unit.** A chunked segment cuts files into chunks of a few kilobytes. A seam is the bytes around a cut. Both are units, and rows list units instead of files. [Chunked segments](../guides/chunked-segments.md).

**Near.** A query node with a `span`: its strings must occur close together in a file. It narrows on chunked segments only.

**Deadline.** A limit on how long a query may run. If it is reached, `select` reports `complete false` and the ids may miss matches, so you discard the result. [How the index narrows a search](narrowing.md).

**Pack.** A file holding many zstd-compressed samples back to back. A manifest line `ID:zstd@OFFSET+LENGTH<tab>PATH` points at one sample inside it, and the build indexes the decoded bytes. Not to be confused with a packed file. [Build an index](../guides/build-an-index.md).

**Checksum.** A CRC32C for each page of 4 KiB, checked when the page is first read. [Verify a segment](../guides/verify-a-segment.md).

**Digest.** A SHA-256 in the header of a segment that covers all its bytes by way of the checksums. Two segments with the same digest are the same file. `ursadb info` prints it.

## Related

- [Architecture overview](architecture.md)
- [How the index narrows a search](narrowing.md)
- [Segment file format](../reference/segment-format.md)
