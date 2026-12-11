# Query engine

The query engine evaluates a query tree against one or more immutable segments and returns candidate file ids. It does not run YARA and does not decide real matches; this page follows a query from the CLI or Python to those ids.

**In short**

- An IR tree is planned into gram keys and size checks, then read from the sparse directory and posting lists.
- AND lists are sorted by count; short candidate sets probe an Elias Fano list instead of decoding it.
- A deadline, a 32 id probe limit and a 64 id per unit skip rule bound the work on large segments.

## What it does and where it sits

The query engine reads the segment format written by the builder; together they are the two sides of [Architecture](../concepts/architecture.md). The query language itself is defined in [Query IR reference](../reference/query.md).

## Before and now

Before, a ZMQ `select into iterator` copied the whole iterator map on each request and planned again for every dataset. Now the IR is planned once per query in process and the GIL is released while lists are read.

```mermaid
flowchart TB
    A[ZMQ select] --> B[Deep copy snapshot]
    B --> C[Plan per dataset]
    C --> D[Live iterator table]
```

```mermaid
flowchart TB
    A[CLI or Python] --> B[Plan IR once]
    B --> C[Sort AND lists by count]
    C --> D[Probe or decode postings]
    D --> E[Candidate ids]
```

*Caption: both diagrams end at candidate ids. The before half spends a request copying state; the now half spends it reading lists.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the removed daemon.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Per request snapshot copy removed | No cost proportional to live iterators | The copy was 45.6% of request cost and saving db.ursa 13.6% (profile, before); at 10,000 iterators a ping was 26.1 ms against 0.23 ms (daemon task timing, before) |
| Planning per dataset removed | One plan per query | Planning was about 48% of the slowest before queries (profile, before) |
| Short candidate probe added | Few ids avoid a full decode | Warm signator query fell 9.21 s to 6.77 s, 26.5%, and p95 per rule 0.50 ms to 0.35 ms (cloud container estimate) |
| Random access advice on gram sections | Cold reads stop pulling unused pages | Cold lookup p50/p95 fell 33.8/79.2 ms to 14.4/36.1 ms (cloud container estimate) |

Methods and raw series are in [Performance](../concepts/performance.md). Before numbers are from the removed C++ server over seven warm datasets (5,214 queries) by daemon task timing and profiling. Cloud numbers use the Malpedia signator rules (1,687) and related rule sets, measured in a cloud container (estimate) with paired interleaved runs and pinned CPU on 4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk.

![A query walks the three-level directory, reads posting lists, intersects them shortest first, and returns sorted candidate ids](../img/deep-dive-query.svg)

*Notice that the directory is small enough to stay resident while posting reads depend on the corpus.*

## How it works

![A query tree becoming gram keys, directory lookups, posting lists and a candidate id set](../img/query-flow.svg)

*Caption: grams are resolved before tags are read, so a missing gram in an AND stops early.*

The path:

1. Parse the IR. Nodes are `"all"`, `{"lit": HEX}`, `{"filesize_lt": N}`, `{"filesize_le": N}`, `{"size": [[LO, HI], ...]}`, `{"and": [...]}`, `{"or": [...]}`, `{"min": K, "of": [...]}` and `{"near": NODE, "span": N}`. `near` accepts only lit, and and or children. Unknown nodes are errors, truncated to 200 characters.
2. Build a gram plan. A literal of 4 bytes or more becomes an AND of exact g4 grams plus w4 windows; 3 bytes use g3; sizes use the size column. With no usable gram the node is `all`, and a deadline that expires returns `complete=false`.
3. Resolve directory entries first, walking the three levels of 10 + 10 + 12 bits, then read posting tags. In an AND, a missing gram gives an empty result without reading any tags.
4. Sort AND lists by count and decode shortest first. When one list is at least 16 times smaller, intersect in place with binary searches. For a short candidate set, probe an Elias Fano list directly, up to 32 ids. OR unions lists, `min K of` keeps ids seen in at least K children, and `near` narrows only on chunked segments when the span and longest literal fit the 256 byte window.
5. Skip a unit list when there are more units than 64 times the remaining candidates, since mapping it would cost more than it could remove.
6. Check the deadline every 4,096 ids. With more than one segment and cold reads, evaluate up to 4 overlap groups in parallel. Prefetch catalog ids once a result has at least 32 ids, and use MADV advice on gram sections.
7. Return ids through `select`, `select_ids` (packed little endian u64 bytes) or `select_count`, which never maps catalog ids.

```mermaid
flowchart TB
    A[IR JSON] --> B[Plan gram keys and size checks]
    B --> C[Resolve directory entries]
    C --> D[Sort AND lists by count]
    D --> E{Short candidate set?}
    E -->|yes| F[Probe Elias Fano up to 32 ids]
    E -->|no| G[Decode lists and intersect]
    F --> H[Map to catalog ids]
    G --> H
    H --> I[select / select_ids / select_count]
```

*Caption: the probe branch avoids decoding a long list when the current candidate set is small.*

## Why it is faster

Warm Malpedia signator with 1,687 rules on one dataset took p50 2.62 ms and p95 6.06 ms by end to end client timing (`select into iterator` plus drain, median of 3) on a 4 vCPU host; there were 11,764 candidate pairs, p50 6 per rule, p95 13 and 102 rules with none ([Performance](../concepts/performance.md)). The 32 id probe, measured with paired interleaved runs and pinned CPU in the cloud container (estimate), cut a warm signator pass from 9.21 s to 6.77 s (26.5%) and p95 per rule from 0.50 ms to 0.35 ms; signature base went 25.7 s to 22.0 s and Elastic 5.48 s to 4.49 s, with cold lookups unchanged and output byte identical ([Performance](../concepts/performance.md)). Marking gram sections `MADV_RANDOM` while keeping sizes and file ids sequential cut a cold lookup p50/p95 from 33.8/79.2 ms to 14.4/36.1 ms and bytes read per rule from 25.4 to 1.36 MiB; under a 1,124 MiB cgroup a 23,429 rule cold pass fell from 41.6 s to 18.5 s and 16.3 to 0.82 GiB, in the cloud container (estimate) ([Performance](../concepts/performance.md)). Resolving directory entries before reading tags and batching prefetch made one cold signator lookup 2.33 times faster (CI 2.18 to 2.39), warm 1.03 times, with segment size unchanged at 2,986,602,662 bytes, also in the cloud container (estimate) ([Performance](../concepts/performance.md)).

## Configuration

Deadlines come from `--deadline-ms` on `select`, `dump-rules` and `bench`; `--fast-dir` chooses a fast copy. See [CLI reference](../reference/cli.md). The fixed bounds are in [Limits](../reference/limits.md): a 256 byte `near` window, a 3 byte minimum literal for any narrowing, the 32 id probe limit, the 64 id per unit skip, a deadline check every 4,096 ids and at most 4 overlap groups. The IR vocabulary is in [Query IR reference](../reference/query.md).

## Design decisions and trade-offs

Results are a superset, so upstream YARA-X does the final scan. Setting random access advice helps cold lookups but slows a cold bulk pass that fits in memory from 11.4 s to 18.0 s in the cloud container (estimate) ([Performance](../concepts/performance.md)). Planning is done once per query rather than once per segment, and a 32 id probe is preferred to a full decode only when the candidate set is small, since probing a long list would cost more.

## Edge cases and failure modes

- Deadline incomplete: the first output line is `complete false` and ids may be missing matches.
- Bad IR: an unknown node, key, value or a `near` child that is not lit, and or gives `invalid query: unsupported IR node ...`, truncated to 200 characters.
- Missing gram in an AND: the result is empty and no posting tags are read.
- `near` outside a chunked segment, or with a span beyond the window: it matches what its child matches.

## Related

- [Query IR reference](../reference/query.md)
- [Limits](../reference/limits.md)
- [CLI reference](../reference/cli.md)
- [Performance](../concepts/performance.md)
