# Query IR

This page defines the JSON query language that `ursadb select`, `ursadb dump-rules`, `ursadb bench` and `ursadb.select` accept. It is the intermediate representation that mquery's YARA translator emits. ursadb does not parse YARA itself.

A query is one JSON value, a node. A node matches a set of files. The result of a query is always a superset of the files that really satisfy it; see [How the index narrows a search](../concepts/narrowing.md).

## Nodes

| Node | Matches |
| --- | --- |
| `"all"` | Every file. |
| `{"lit": HEX}` | Files that may contain these bytes. |
| `{"filesize_lt": N}` | Files smaller than `N` bytes. |
| `{"filesize_le": N}` | Files of at most `N` bytes. |
| `{"size": [[LO, HI], ...]}` | Files whose size is in any of the inclusive ranges. |
| `{"and": [NODE, ...]}` | Files that match every child. |
| `{"or": [NODE, ...]}` | Files that match any child. |
| `{"min": K, "of": [NODE, ...]}` | Files that match at least `K` children. |
| `{"near": NODE, "span": N}` | Files that may hold what `NODE` asks for within some `N` consecutive bytes. |

Rules:

- `HEX` is a string of hex digit pairs, upper or lower case. It may be empty.
- `N`, `LO`, `HI` and `K` are unsigned 64-bit integers. In a range, `LO <= HI`. The list of ranges may be empty, which matches no file.
- `and`, `or` and `of` need at least one child. `K` is between 1 and the number of children.
- The node inside `near` may contain only `lit`, `and` and `or`.
- Any other node, key or value is an error (`invalid query: unsupported IR node ...`), never ignored. For example `{"lit": "41", "nocase": true}` is refused.

## How nodes combine

Each node yields a set of candidate files, and its parent combines them. This query asks for files under 1,000,000 bytes that may contain `GNU coreutils` and either `zstd` or `lzma`:

```json
{"and": [
  {"lit": "474e5520636f72657574696c73"},
  {"or": [{"lit": "7a737464"}, {"lit": "6c7a6d61"}]},
  {"filesize_lt": 1000000}
]}
```

```mermaid
flowchart TB
    and["and: intersect"] --> lit1["lit GNU coreutils:<br/>intersect the lists of its grams"]
    and --> or["or: union"]
    and --> size["filesize_lt 1000000:<br/>size column"]
    or --> lit2["lit zstd"]
    or --> lit3["lit lzma"]
```

*Notice that each node combines the candidate sets of its children: `and` intersects, `or` unions.*

`min K of` keeps the files found in at least `K` of its children.

## Gram kinds

Every segment that `ursadb build` writes indexes three kinds of grams and the size of each file. A file is in a gram's posting list if and only if the gram occurs in it at least once; a file shorter than a gram has none of that kind. Empty files are indexed too, with a size and no grams.

| Kind | What is indexed | Key |
| --- | --- | --- |
| `g4` | Every 4 consecutive bytes, at every offset. | The 4 bytes as a big-endian u32. |
| `w4` | Every 8-byte window, at every offset (odd ones too), that is 4 UTF-16LE characters of printable ASCII: bytes 1, 3, 5 and 7 are zero, bytes 0, 2, 4 and 6 are in `0x20..=0x7e`. | The 4 characters as a big-endian u32. |
| `g3` | Every 3 consecutive bytes, at every offset. | The 3 bytes as a big-endian 24-bit number. |

A packed or encrypted file is the exception. Nearly every 4 bytes of it are new, so its g4 lists would take more space than the file itself. Such a file is listed under one g4 gram in eight only, those whose key times `0x9e3779b9`, as a u32, is below 2^29. A file is packed if it is at least 1 MiB long and its first 4 MiB hold at least half as many distinct 4-byte windows as bytes. Its id is also in the w4 list of key 0, which no wide string has. Partial and chunked segments, and segments without all three kinds, list every file under all its grams.

w4 exists because a 4-byte window of a UTF-16LE string such as `k\0e\0r\0n\0` holds only two characters, which many unrelated wide strings share; a w4 key holds four.

## How literals are looked up

| Literal length | Grams required |
| --- | --- |
| 0 to 2 bytes | none: matches every file |
| 3 bytes | its g3 gram |
| 4 bytes or more | every g4 gram (each 4-byte window) and every w4 gram (each 8-byte window of the shape above) |

A file is a candidate only if it is in the posting list of every required gram. g3 grams are indexed for every file but used only for 3-byte literals, which have no g4 gram, and for packed files: from those, a longer literal requires its w4 grams, all its g3 grams and the g4 grams that packed files are listed under. That is less exact, so a packed file is a candidate somewhat more often than other files, and never missed. `filesize_lt`, `filesize_le` and `size` read the size column. If a segment lacks a gram kind or the size column, the condition that needs it is skipped, which only widens the result.

## How `near` is evaluated

On a [chunked segment](../guides/chunked-segments.md), if `span` and the longest literal in the node are both at most the segment's window (256 bytes), the node is evaluated on units, and the result is the files of the units that satisfy it. 3-byte literals inside it are asked of whole files.

Otherwise, and on every segment that is not chunked, `{"near": NODE, "span": N}` matches what `NODE` matches.

## Examples

Files that may contain `This program` and are under 1 MiB:

```json
{"and": [{"lit": "546869732070726f6772616d"}, {"filesize_lt": 1048576}]}
```

Files with at least two of three strings:

```json
{"min": 2, "of": [{"lit": "7a737464"}, {"lit": "6c7a6d61"}, {"lit": "627a6970"}]}
```

A wide string or its ASCII form:

```json
{"or": [{"lit": "6b00650072006e0065006c0033003200"}, {"lit": "6b65726e656c3332"}]}
```

Files between 4 KiB and 64 KiB, or exactly 0 bytes:

```json
{"size": [[4096, 65536], [0, 0]]}
```

## Related

- [Query engine](../internals/query-engine.md)
- [How the index narrows a search](../concepts/narrowing.md)
- [Command line](cli.md)
