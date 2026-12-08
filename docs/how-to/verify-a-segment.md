# Verify a segment

This page shows how to check that a segment is sound.

## Verify

```sh
s2 verify bin.s2seg && echo verified
```

`s2 verify` reads the whole segment. It accepts the segment only if it is, byte for byte, what a writer produces for its contents:

- the header checksum, magic, version, trailer and file length are right, and the sections tile the file;
- every section's CRC32C matches the section table;
- every posting list is in its one valid encoding, its ids ascending and in range;
- every directory is exactly the one a writer builds for those lists;
- in a chunked segment, every unit's file list is ascending, in range and stored back to back.

It prints nothing and exits with status 0 when the segment passes. Otherwise it prints the first problem and exits with status 1:

```text
s2: checksum mismatch in g4 postings
```

Other messages include `not a stage-2 segment`, `truncated segment`, `unsupported segment version N`, `unknown capability bits 0x...` and `corrupt segment: ...`.

Builds and compactions already check section checksums before they publish. Run `s2 verify` on segments you copied from elsewhere, or after a disk or filesystem problem. It reads every byte, so it takes time on large segments; [Limits](../reference/limits.md#costs-to-plan-for) has a measured figure.

## Look inside

`s2 info` prints the header, capabilities and section table without reading the lists, and `s2 dump-postings` prints posting lists; see the [command reference](../reference/cli.md#s2-info).
