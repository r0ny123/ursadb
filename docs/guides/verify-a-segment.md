# Verify a segment

Check that a segment is sound with `ursadb verify`. It rebuilds the index from the segment's bytes and compares the result, so it catches damage that a checksum alone would miss.

## Verify

```sh
ursadb verify bin.seg && echo verified
```

`ursadb verify` reads the whole segment. It accepts the segment only if it is, byte for byte, what a writer produces for its contents:

- the header checksum, magic, version, trailer and file length are right, and the sections tile the file;
- every section's CRC32C matches the section table;
- every posting list is in its one valid encoding, its ids ascending and in range;
- every directory is exactly the one a writer builds for those lists;
- in a chunked segment, every unit's file list is ascending, in range and stored back to back.

It prints nothing and exits with status 0 when the segment passes. Otherwise it prints the first problem and exits with status 1:

```text
ursadb: checksum mismatch in g4 postings
```

Other messages include:

| Message | Meaning |
| --- | --- |
| `not a segment` | The header magic does not match. |
| `truncated segment` | The file is shorter than its own length field says. |
| `unsupported segment version N` | The major version is not 1. |
| `unknown capability bits 0x...` | A required capability bit is not known to this reader. |
| `checksum mismatch in SECTION` | A section's CRC32C does not match the table. |
| `corrupt segment: grams not ascending or out of range` | Gram keys are not in ascending order, or a key is too wide for its kind. |
| `corrupt segment: posting list is not what a writer produces` | The encoding is not the one a writer would choose. |
| `corrupt segment: directory is not what a writer produces` | The directory does not match the postings. |

The header, section table and layout are checked when the segment is opened, and the section checksums are checked before the deeper decode. [Segment format](../internals/segment-format.md) shows what each section holds. Builds and compactions already check section checksums before they publish. Run `ursadb verify` on segments you copied from elsewhere, or after a disk or filesystem problem. It reads every byte, so it takes time on large segments; [Limits](../reference/limits.md#costs-to-plan-for) has a measured figure.

`ursadb verify` takes `--fast-dir DIR`: section reads then come from a matching fast copy in that directory. The copy must have the same header and the right length, or the reads fall back to the segment.

## Check media integrity only

`verify_checksums` walks the section table and recomputes every CRC32C. It does not decode posting lists, check gram order or rebuild directories, so it is not a substitute for a full `verify`. Use it for bit rot or truncation when you trust the writer. In Python it is `Segment.verify_checksums()`; see [Use segments from Python](python.md).

## Look inside

`ursadb info` prints the header, capabilities and section table without reading the lists, and `ursadb dump-postings` prints posting lists. Both take `--fast-dir`; see the [command reference](../reference/cli.md#ursadb-info).

## Related

- [Segment format](../internals/segment-format.md)
- [Segment file format](../reference/segment-format.md)
- [Use segments from Python](python.md)
- [Limits](../reference/limits.md)
