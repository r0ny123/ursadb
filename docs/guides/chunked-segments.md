# Index chunks for proximity queries

Build a segment that indexes pieces of each file, then ask for strings that lie close together. On a chunked segment, a `near` query returns only files where the strings can sit within a short span of each other, not merely somewhere in the same file.

## Build a chunked segment

Add `--chunk-bytes N` to `ursadb build`:

```sh
ursadb build bin-chunked.seg files.tsv --chunk-bytes 4096
```

```text
files	708
segment bytes	767610595
written bytes	1582522855	2.06x segment	spills 693261509 + merge passes 0 + output 889261346
peak scratch bytes	901850441	1.17x segment
units	248710	chunks of 1024..32768 bytes, about 4096	window 256
input bytes	660726959	in distinct chunks 639138677	1.03x
```

These figures come from the 708 files of `/usr/bin` (661 MB) on one Linux machine. The `units` line gives the number of units, the chunk lengths and the window: 256 bytes, the longest span a `near` can narrow. The `input bytes` line compares all input bytes with the bytes of the distinct chunks.

`N` must be at least 1020, so that the shortest chunk (`N/4`) is at least 255 bytes, one less than the window. `8N` must fit in 32 bits, so the largest value is 536870911. The exact limit is in [Limits](../reference/limits.md#hard-limits). A chunked segment is larger than a plain one; [Limits](../reference/limits.md#costs-to-plan-for) compares the two on the same input.

## How it works

A chunked build cuts every file into chunks with a content-defined rolling hash. Where a cut falls depends only on the bytes since the previous cut, so equal content in two files is mostly cut the same way, even at different offsets. Chunks are about `N` bytes long, at least `N/4` and at most `8N`; a file's last chunk is whatever is left. Equal chunks are indexed once, whichever files they are in.

A string can straddle a cut, so between each chunk and the next the build also indexes a seam: the last 255 bytes of the first chunk and the first 255 bytes of the next. Since every chunk but a file's last is at least 255 bytes long, any 256 bytes of a file lie whole in one chunk or in one seam. Chunks and seams together are the segment's units.

```mermaid
flowchart LR
    C1["chunk 1"] --- S12["seam 1|2"] --- C2["chunk 2"] --- S23["seam 2|3"] --- C3["chunk 3"]
```

*Notice that a seam sits on each cut, so any string of up to 256 bytes that crosses a cut lies whole in one seam.*

In a chunked segment, the g4 and w4 lists hold unit ids instead of file ids, and a units section maps each unit to the files it is in. The g3 lists still hold file ids: a 3-byte string says little on its own, and listing units for every one would cost more than everything else.

Outside `near`, a query takes each g4 or w4 list to the files of its units before combining anything, so every node means what it means on a plain segment. A unit list much longer than the files still in hand is left out instead; that can only add candidates, never drop a true match. Inside a `near` whose span is at most the window, the node is evaluated on units: its literals must be found in the same unit. Any `span` bytes of a file lie in one unit, so a file where the literals really are that close is always found. [Query engine](../internals/query-engine.md) explains when a unit list is left out.

## Ask for strings near each other

Wrap the node in `near` with a `span` in bytes:

```json
{"near": {"and": [{"lit": "474c4942435f32"}, {"lit": "6d616c6c6f63"}]}, "span": 64}
```

This asks for files where `GLIBC_2` and `malloc` may occur within some 64 consecutive bytes. On the `/usr/bin` example:

| Query | Plain segment | Chunked segment |
| --- | --- | --- |
| `and` of both literals | 353 | 353 |
| the same inside `near`, span 64 | 353 | 289 |

The node inside `near` may use only `lit`, `and` and `or`, so this is valid too:

```json
{"near": {"or": [{"lit": "474c4942435f32"}, {"lit": "6d616c6c6f63"}]}, "span": 128}
```

3-byte literals inside `near` are checked against whole files. On a plain segment, `near` gives the same answer as the node inside it. It narrows only on a chunked segment, and only when the span, and every literal in the node, is at most 256 bytes long. Longer spans and longer literals still work, but they do not narrow.

## Limits

- Chunked segments [compact](compact-segments.md) only with chunked segments of the same chunk lengths. A compacted chunked segment sets a new required format bit, so older `ursadb` and mquery builds refuse to open it.
- The window is fixed at 256 bytes; only the chunk length can be chosen.
- A resumed chunked build must use the same `--chunk-bytes`.

## Related

- [Query engine](../internals/query-engine.md)
- [Query IR](../reference/query.md)
- [Limits](../reference/limits.md)
- [Query segments](query-segments.md)
