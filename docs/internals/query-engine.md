# Query engine

The query engine evaluates a query tree against one or more immutable segments and returns candidate file ids. It does not run YARA and does not decide real matches; this page follows a query from the CLI or Python to those ids.

!!! info "In short"
    - A query tree is planned into gram lookups and size checks, then read from the directory and posting lists.
    - The lists of an `and` are taken shortest first; a small candidate set probes a long Elias-Fano list instead of decoding it.
    - A deadline, checked every 4,096 ids, bounds the work; a query that runs out of time says it is incomplete.

## What it does and where it sits

The query engine reads the segment format written by the builder; together they are the two sides of [Architecture](../concepts/architecture.md). The query language itself is defined in [Query IR reference](../reference/query.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: ursadb select, which reads segments and returns candidate ids](../img/where-query-engine.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: a query went over ZMQ to the daemon, which copied its state, planned per dataset, looked grams up in offset tables and kept the results in an iterator. Now: the query is parsed once in the caller, each segment compiles a plan from its capabilities, directory lookups read the posting lists, and the candidate ids are returned to the caller](../img/query-before-after.svg)

*Notice that the daemon's per-request state copy and its iterator are gone: the ids go straight back to the caller.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Per request | a copy of the daemon's state, 45.6% of request time | no state snapshot; the query runs in the caller |
| Planning | once per dataset, up to 48% of slow-query time on 7 datasets | the query is parsed once; a small plan is compiled per segment from its capabilities |
| Results | an iterator kept in the daemon, drained with `pop` | ids returned to the caller |

The 1.x figures are from profiles of the removed daemon; see [Performance](../concepts/performance.md#warm-queries).

## How it works

![The planner turns the query's nodes into gram lookups and size ranges; each directory lookup gives the offset of a posting list; the lists are combined shortest first and filtered by the size column into sorted, distinct candidate ids](../img/query-flow.svg)

*Notice that the size column filters ids after the gram lists are combined.*

The path:

1. Parse the IR. Nodes are `"all"`, `{"lit": HEX}`, `{"filesize_lt": N}`, `{"filesize_le": N}`, `{"size": [[LO, HI], ...]}`, `{"and": [...]}`, `{"or": [...]}`, `{"min": K, "of": [...]}` and `{"near": NODE, "span": N}`. `near` accepts only lit, and and or children. Unknown nodes are errors, truncated to 200 characters.
2. Build a gram plan. A literal of 4 bytes or more becomes an AND of exact g4 grams plus w4 windows; 3 bytes use g3; sizes use the size column. If the segment lists packed files, they get a second plan, with g3 grams and one g4 gram in eight ([Query IR](../reference/query.md#gram-kinds)), and the result is the union of both. With no usable gram the node is `all`, and a deadline that expires returns `complete=false`.
3. Resolve directory entries first, walking the three levels of 10 + 10 + 12 bits, then read posting tags. In an AND, a missing gram gives an empty result without reading any tags.
4. Sort AND lists by count and decode shortest first. When one list is more than 16 times shorter than the other, intersect in place with binary searches. On a plain segment, a candidate set of up to 32 ids probes a whole Elias-Fano list directly instead of decoding it; a varint list or a partial range is decoded. On a chunked segment, a g4 or w4 list holds unit ids; outside `near` each list is normally mapped to its files before it is combined. OR unions lists, `min K of` keeps ids seen in at least K children, and `near` narrows only on chunked segments when the span and longest literal fit the 256-byte window.
5. Skip a unit list when its unit count divided by 64, rounded down, is more than the number of files still in hand, since mapping it would cost more than it could remove. Leaving a list out only keeps more files, so a chunked segment can return extra candidates where a plain one would not, but never fewer true matches.
6. Check the deadline every 4,096 ids. With more than one segment and cold reads, evaluate up to 4 overlap groups in parallel. Catalog ids are mapped and prefetched in batches of 4,096.
7. Return ids through `select`, `select_ids` (packed little-endian u64 bytes) or `select_count`, which counts the local ids and never maps them to catalog ids.

```mermaid
flowchart TB
    A[IR JSON] --> B[Plan gram keys and size checks]
    B --> C[Resolve directory entries]
    C --> D[Sort AND lists by count]
    D --> E{"Plain segment, whole Elias-Fano list, 32 ids or fewer?"}
    E -->|yes| F[Probe the list]
    E -->|no| G[Decode lists and intersect]
    F --> K{Count only?}
    G --> K
    K -->|yes| J[select_count]
    K -->|no| H[Map to catalog ids]
    H --> I[select / select_ids]
```

*Notice that the probe branch avoids decoding a long list when the current candidate set is small.*

## Why it is faster

- **Short-candidate probe:** the warm time of the 1,687 Malpedia signator rules fell from 9.21 to 6.77 s (26.5%), and p95 per rule from 0.50 to 0.35 ms, with byte-identical output.
- **Random-access advice:** marking the gram sections `MADV_RANDOM` cut a cold rule on a 6.4 GB segment from 33.8 to 14.4 ms at p50 and from 79.2 to 36.1 ms at p95, reading 1.36 MiB per rule instead of 25.4 MiB.
- **Directory first, then batched reads:** one cold signator lookup over three segments got 2.33 times faster (95% CI 2.18 to 2.39), with warm time and index size unchanged.

All measured in a cloud container (estimate); see [Performance](../concepts/performance.md#cold-lookups).

## Configuration

Deadlines come from `--deadline-ms` on `select`, `dump-rules` and `bench`; `--fast-dir` chooses a fast copy. See [CLI reference](../reference/cli.md). The fixed bounds are in [Limits](../reference/limits.md#fixed-engine-constants): a 256-byte `near` window, a 3-byte minimum literal for any narrowing, the 32-id probe limit, the 64-units-per-file skip, a deadline check every 4,096 ids and at most 4 overlap groups. The IR vocabulary is in [Query IR reference](../reference/query.md).

## Design decisions and trade-offs

Results are a superset, so the caller's YARA-X scan makes the final decision. Random-access advice helps cold lookups but slowed a cold pass of 23,429 rules over a segment that fits in memory from 11.4 s to 18.0 s (estimate). The query is parsed once. Each segment compiles its own plan, because a segment's capabilities and chunk window decide which grams it can answer. A 32-id probe is preferred to a full decode only when the candidate set is small, since probing a long list would cost more.

## Edge cases and failure modes

- Deadline incomplete: the first output line is `complete false` and ids may be missing matches.
- Bad IR: an unknown node, key, value or a `near` child that is not `lit`, `and` or `or` gives `invalid query: unsupported IR node ...`, truncated to 200 characters.
- Missing gram in an AND: the result is empty and no posting tags are read.
- `near` outside a chunked segment, or with a span beyond the window: it matches what its child matches.

## Related

- [Query IR reference](../reference/query.md)
- [Limits](../reference/limits.md)
- [CLI reference](../reference/cli.md)
- [Performance](../concepts/performance.md)
