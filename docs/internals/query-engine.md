# Query engine

The query engine evaluates a query tree against one or more immutable segments and returns candidate file ids. It does not run YARA and does not decide real matches; this page follows a query from the CLI or Python to those ids.

!!! info "In short"
    - Every four bytes of a literal are a value to look up. A byte per row says how rare each is, and the rarest is looked up first.
    - What is left after a lookup is one bit per file. As soon as no bit is left, the rest is skipped.
    - A deadline bounds the work; a query that runs out of time says that it is incomplete.

## What it does and where it sits

The query engine reads the [segment format](segment-format.md) written by the builder; together they are the two sides of [Architecture](../concepts/architecture.md). The query language itself is defined in [Query IR reference](../reference/query.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb select, which reads segments and returns candidate ids](../img/where-query-engine.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: a query went over ZMQ to the daemon, which copied its state, planned per dataset, looked grams up in offset tables and kept the results in an iterator. Now: the query is parsed once in the caller, each segment tells how many entries every row has, rows are read with the fewest entries first, and the candidate ids are returned to the caller](../img/query-before-after.svg)

*Notice that the daemon's per-request state copy and its iterator are gone: the ids go straight back to the caller.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Per request | a copy of the daemon's state, 45.6% of request time | no state; the query runs in the caller |
| Planning | once per dataset, up to 48% of slow-query time on 7 datasets | the query is parsed once; each segment is asked for the counts of its rows |
| Results | an iterator kept in the daemon, drained with `pop` | ids returned to the caller |

The 1.x figures are from profiles of the removed daemon; see [Performance](../concepts/performance.md#queries).

## How it works

![The planner finds the row of every four bytes of a literal and asks the directory how many entries it has; rows are read shortest first and leave fewer files each time, kept as one bit per file; tiles and sizes rule out more; the catalog ids of what is left are returned](../img/query-flow.svg)

*Notice that the planner reads the directory only: about a byte per row, before any row is touched.*

1. **Parse.** Unknown nodes, keys and values are errors, never ignored, because ignoring one could drop a match or widen the result without a word.
2. **Plan.** Every four bytes of a literal have a row, and an entry in it that every file with the literal has. If the literal has both bytes that belong in the entry, both are looked for. The directory tells about how many entries each row has. A known byte makes a look-up cheaper; the best one is the cost of the literal, and nodes are sorted by cost, so that the cheapest comes first in an `and`.
3. **Look up.** The entries of a row that have the right bytes are turned into a bit per file and combined with the files that are left. The next row is only read if there still are any. In a sorted row, only the blocks around the right bytes are read. If only the byte after the row is known, the second of two, its entries are scattered over up to 256 places. A row of a million entries is not read for that if the literal has another one.
4. **Combine.** `and` hands what is left from child to child. `or` asks each child only about files that no earlier child found. `min K of` keeps a set for "at least 1", "at least 2" and so on, and drops files that can no longer reach K.
5. **Three bytes.** A literal of three bytes takes its whole row, or if that one is always empty, the entries with its first byte in the 256 rows that start with the other two.
6. **Packed files.** A packed file is only in the common rows, those of text and those with a zero at one end. The other rows rule out other files only. Packed files that are left at the end are kept if some tile has all three-byte values of the literal, 256 bytes of it at a time.
7. **Sizes** come last, because they look at each file that is left.
8. **Return.** Catalog ids are read for the files that are left, sorted, and each returned once. `select_count` counts bits instead.

```mermaid
flowchart TB
    A["Rows of a literal, shortest first"] --> B{"Files left?"}
    B -->|no| Z["No candidates, stop"]
    B -->|yes| C{"Another row?"}
    C -->|yes| D["Look the bytes up, keep files that have them"]
    D --> B
    C -->|no| E{"Packed files left?"}
    E -->|yes| F["Keep those with a tile that has the literal"]
    E -->|no| G["Candidates"]
    F --> G
```

*Notice that every step only removes files that cannot match, so stopping early or leaving a step out never loses one.*

**Chunked segments.** Rows hold units instead of files. Outside `near`, a literal is looked up in units and its result turned into files before anything else happens, so every node means what it does on a plain segment. A `near` whose span and literals fit the 256-byte window is evaluated on units as a whole and turned into files at the end.

**Cold reads.** The engine notices when a query waited for the disk, by the major page faults of its thread. The next queries of the process then ask for the pages of the directory that they need ahead of using them, or for all of it if they need more than one page in eight, and evaluate up to four groups of segments at once. A process starts out this way. After eight queries without a fault it stops. It never changes a result.

## Why it is fast

Looking the rarest bytes up first means that most rules are done after a few short rows. A pass of 6,460 rules over 2,000 files takes 0.51 s on one thread with the segment in memory, and over 40,000 small files 0.23 s. Measured in a cloud container (estimate); see [Performance](../concepts/performance.md#queries).

## Configuration

`--deadline-ms` on `select`, `dump-rules` and `bench`, and `deadline_ms` in Python, bound the time. `--fast-dir` chooses a [fast copy](fast-copy-and-io.md). The bounds that are fixed, such as three bytes as the shortest literal that narrows anything, are in [Limits](../reference/limits.md).

## Design decisions and trade-offs

- **All rows of a literal, not a sample of them.** Rows after the first few are cheap, because few files are left and most rows are short. Each one removes files that a scan would otherwise open, which costs far more than a lookup.
- **One bit per file.** For 40,000 files that is 5 KB, so combining sets is a pass over a few cache lines. For tens of millions of files it is a few megabytes per set, which is the price of large segments.
- **Candidates are a superset.** The index knows that four bytes are in a file, not that they follow the four before them. The caller's YARA scan decides.
- **A query sees one segment at a time.** Nothing is shared between segments, so they can be added and removed freely, and a query over many small ones repeats the lookups in each. [Compaction](compaction-and-generations.md) is the cure.

## Edge cases and failure modes

- **Deadline reached:** `complete` is false and ids may be missing. Treat the result as failed.
- **Damaged page:** the query fails with `checksum mismatch in page N of PATH`. It never goes on without the page.
- **Bad query:** `invalid query: unsupported IR node ...`, cut to 200 characters.
- **Literals under three bytes, or `"all"`:** every file is a candidate.
- **`near` on a plain segment, or with a span or literal beyond the window:** it matches what the node inside it matches.

## Related

- [Query IR reference](../reference/query.md)
- [How the index narrows a search](../concepts/narrowing.md)
- [Limits](../reference/limits.md)
- [Performance](../concepts/performance.md)
