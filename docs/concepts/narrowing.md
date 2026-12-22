# How the index narrows a search

This page explains how a query over a segment turns into a list of candidate files, why that list never leaves out a match, and what happens when the index has nothing useful to say.

<a id="the-problem"></a>
<a id="grams-and-posting-lists"></a>

## Why candidates are a superset

A YARA scan reads every byte of every file it is given, so its cost grows with the whole collection. Many rules contain literals that a file must hold to match. A segment records, for each 4-byte sequence (a g4 gram), the list of files that contain it: its posting list. It does the same for 3-byte sequences (g3) and 4-character UTF-16LE strings (w4). To find files that may contain a literal, the query looks up the posting list of each gram and intersects them.

A file that contains `Copyright` contains each of its 4-byte windows, so it appears in all six lists and in the intersection. The reverse does not hold: a file can hold all six windows in different places without the whole word. In [Your first index](../get-started/first-index.md), `Copyright` gave 333 candidates for 330 real matches. The scan that follows removes the extra three. That is the contract: a candidate list may contain extra files, but it never misses a true match.

```mermaid
flowchart LR
    Q["query IR"] --> N{"can the index narrow?"}
    N -->|yes| G["read gram postings and sizes"]
    G --> I["combine: intersect, union, min-of"]
    I --> D{"deadline hit?"}
    D -->|no| C["candidate catalog ids"]
    D -->|yes| F["complete false, discard the result"]
    N -->|no gram or size| A["widen to all files"]
    A --> D
    C --> Y["YARA scan outside ursadb"]
```

*Notice that both paths end at candidate ids; only the deadline branch produces a result you must throw away.*

<a id="conditions"></a>

## What the index can and cannot narrow

A query is a tree of nodes (see [Query IR](../reference/query.md)). Each node returns a superset of the files that satisfy it, and every combination keeps that property:

- `and` intersects its children, `or` unions them, and `min K of` keeps files found in at least K children.
- Size conditions compare an exact per-file size, so they are exact.
- A plain segment knows that a gram occurs somewhere in a file, not where it occurs.

A gram that occurs in no file has no posting list. A literal that needs such a gram has no candidates, which is correct because no file can contain it.

## Filesize and size nodes

Every file has a u64 size stored in the segment. `filesize_lt` and `filesize_le` test one limit; `size` takes a list of `[LO, HI]` ranges. These conditions read the size column directly, so they narrow exactly and never need a gram. See [Query IR](../reference/query.md) for the node syntax and [Query engine](../internals/query-engine.md) for how nodes are evaluated.

<a id="proximity"></a>

## Near queries and chunked segments

A plain segment cannot tell whether two literals are close together. A chunked segment records which chunk of a few kilobytes each gram appears in. A `near` node takes a `span` and a child that must be a `lit`, `and` or `or` of literals; it keeps files where those strings occur within the span. Because the chunk index is coarser than a byte offset, `near` can still admit extra files, which the scan removes. See [Chunked segments](../guides/chunked-segments.md) and [Query IR](../reference/query.md).

## When the index cannot help

Whenever the index lacks the information to rule a file out, it keeps the file:

- A literal of 0 to 2 bytes has no gram, so the query widens to all files in the segment set.
- If a segment has no lists of a gram kind or no size column, conditions that need them are skipped and the result widens.
- A partial segment does not know grams outside its partitions; a query that needs one fails instead of guessing.

Widening keeps the superset property. It costs more scanning, not missed matches.

## Deadlines and incomplete results

A deadline limits how long a query may run. If it is reached, `select` returns `complete: false`. The ids in that result may be missing matches, so treat the whole result as failed and discard it. A complete result is the only one you can scan safely. See [Query engine](../internals/query-engine.md) for where the deadline is checked.

## Related

- [Query IR](../reference/query.md)
- [Query engine](../internals/query-engine.md)
- [Chunked segments](../guides/chunked-segments.md)
