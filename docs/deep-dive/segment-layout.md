# Segment layout

A segment is one read-only file that holds the index of a set of files.
This page is the contributor's view of its bytes. The
[format reference](../reference/segment-format.md) is the normative list of
fields.

```text
header
  magic, version, section count, capabilities
  file count, whole file length
  one 24 byte entry per section: id, CRC32C, offset, length
  reserved word, header CRC32C
sections, back to back in any order, with no gaps
  g4, w4 and g3 postings (ids 0, 2, 4)
  g4, w4 and g3 directories (ids 1, 3, 5)
  file sizes (id 6)
  catalog id and SHA-256 of each file (id 7)
  optional slice and unit sections (ids 8, 9)
trailer
  magic
```

A segment has 232 header bytes with the default eight sections. The magic
is `URS2SEG` followed by a zero byte. Only version 1 is read; a different
version is refused. The capability bits say which sections exist. The low
16 bits are required: an unknown required bit makes the reader refuse the
file. The high 16 bits are optional. A reader checks the header CRC, the
trailer, the capabilities and that the sections tile the file from the
header to the trailer without overlaps. The full section CRCs are checked
by `ursadb verify`; opening a segment only checks the cheap parts.

Each posting list starts with a varint tag holding `2 * count + codec`.
Codec 0 stores varint gaps between file ids. Codec 1 stores an Elias-Fano
encoding over the id range. The writer picks whichever is smaller, with
varints winning a tie. Lists are sorted, so an intersection can walk them
with binary searches instead of decoding everything.

The directory is a sparse three level structure. The top ten bits select a
bitmap entry, the next ten bits select another, and the remaining twelve
bits address one of 4096 grams. A node is a 1024 bit bitmap followed by one
64 bit offset for each set bit. A leaf block encodes its grams as a 4096
bit bitmap or as Elias-Fano values relative to a base. The last eight
bytes of the directory hold the root offset. Empty gram ranges cost no
posting bytes.

File ids inside a segment are local and consecutive. The catalog id and SHA-256
of each local id live in their own section, so a query returns small integers
from the postings and maps them to catalog ids only for the final result.
The optional size section lets size bounds narrow a query without reading
the files. Slice and unit sections support partial segments and chunked
indexes.

A golden version 1 fixture is kept in the test tree. Any change to the
encoding has to keep reading it, or make a deliberate version change.
That is what keeps a segment written today readable by a reader built
later.
