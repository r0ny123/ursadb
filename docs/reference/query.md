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
    and["and: intersect"] --> lit1["lit GNU coreutils:<br/>files with all its four-byte windows"]
    and --> or["or: union"]
    and --> size["filesize_lt 1000000:<br/>size column"]
    or --> lit2["lit zstd"]
    or --> lit3["lit lzma"]
```

*Notice that each node combines the candidate sets of its children: `and` intersects, `or` unions.*

`min K of` keeps the files found in at least `K` of its children.

<a id="gram-kinds"></a>

## How literals are looked up

A segment lists for every file which three-byte values it has and which bytes stand next to them, and the size of each file. [Segment file format](segment-format.md#rows) defines how.

| Literal length | What a file needs |
| --- | --- |
| 0 to 2 bytes | nothing: matches every file |
| 3 bytes | these three bytes anywhere |
| 4 bytes or more | each four-byte window of the literal, and two of them as five bytes in a row where both have the same [centre](segment-format.md#rows) |

Those five bytes matter most in wide strings: four bytes of a UTF-16LE string such as `k\0e\0r\0n\0` hold only two characters, which many unrelated wide strings share, but five hold three.

A packed or encrypted file has a new value at nearly every byte, so it is only listed in the rows of three characters from space to `~` and in those with a zero first or last. What it needs instead of the others is that each three-byte window of the literal occurs in the same 8 MiB of the file. That is less exact, so a packed file is a candidate somewhat more often than other files, and never missed.

`filesize_lt`, `filesize_le` and `size` read the sizes.

## How `near` is evaluated

On a [chunked segment](../guides/chunked-segments.md), if `span` and the longest literal in the node are both at most the segment's window (256 bytes), the node is evaluated on units, and the result is the files of the units that satisfy it.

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
