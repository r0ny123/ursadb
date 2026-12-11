# Why Rust replaced the C++ daemon

This page records why the C++ index server was removed and what `ursadb` does in its place. The numbers below describe the removed server as a baseline; they are not measurements of the current tool.

**In short**

- The daemon, its ZMQ command language and its mutable database are gone. Queries now run in the calling process with the GIL released.
- A sparse directory and compact postings replaced a 128 MiB footer per gram type, so memory no longer tracks a fixed cost per index.
- Segments are immutable files. Adding files means a new segment, and compaction merges old ones.

## What it does and where it sits

`ursadb` is a Rust library, a command line tool and a Python binding over one immutable segment format. It indexes files, answers gram queries and writes or merges segments in the process that calls it. The architecture overview in [Architecture](../concepts/architecture.md) shows where this component fits.

## Before and now

![The removed C++ daemon with ZMQ clients and a mutable database compared with the current in-process library over immutable segments](../img/before-after-system.svg)

*Caption: both halves show clients, query work and storage in the same positions. The daemon, command protocol and mutable database are greyed out in the before half; the now half replaces them with an in-process library and immutable segments.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. Greyed parts in the before half were removed.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Daemon and ZMQ command language removed; queries run in process with the GIL released | No server state to copy on each request and no commands that wait forever | One commit changed 276 files, adding 3 lines and removing 61,979 (commit diff over the source tree in the local checkout). [Performance](../concepts/performance.md) |
| Sparse directory replaced the 128 MiB footer per gram type | Memory no longer grows with a fixed footer for every index type | The old index wrote a 128 MiB uint64 footer per type, 537 MB over one dataset and 49% of a 7.26 GiB benchmark database (profile on the removed server, before) |
| Live iterators and `pop` removed | Each request no longer deep copies the iterator map | At 10,000 live iterators a ping took 26.1 ms against 0.23 ms at zero, and `pop 50` took 69 ms against 0.53 ms (daemon task timing, before) |
| Mutable database files replaced by immutable segments | Builds have bounded memory and a kill safe publish | The old build peaked at 5,276 MiB RSS and wrote 38.4 GiB for 3.83 GiB of input over 56,355 files (daemon task timing and /proc accounting, before) |

Corpus and box for the before rows: the removed C++ server, over 56,355 benign files (3,921.6 MiB) and seven warm datasets, timed by daemon task timing and /proc accounting. The line count is a commit diff over the source tree in the local checkout. Methods and raw series are in [Performance](../concepts/performance.md).

## How it works

A query in the current tool takes this path:

1. The caller opens one or more segments from the CLI or Python.
2. The IR is planned into gram keys and size checks.
3. Directory lookups find the posting lists inside the mapped segment.
4. The engine combines candidate ids; the GIL is released for this work.
5. Catalog ids are mapped for the final result and the caller scans the files.

```mermaid
flowchart LR
    A[Caller: CLI or Python] --> B[Plan IR into gram keys]
    B --> C[Read mapped directory]
    C --> D[Decode posting lists]
    D --> E[Combine candidate ids]
    E --> F[Map to catalog ids]
```

*Caption: query work stays in the calling process; there is no protocol hop and no server side iterator table.*

## Why it is faster

The mechanism is removal of work, not just a faster implementation of the same steps. There is no IPC round trip, no per request snapshot deep copy and no footer to materialise for each gram type. Warm Malpedia signator queries over 1,687 rules on one dataset took p50 2.62 ms and p95 6.06 ms by end to end client timing, median of 3, on a 4 vCPU host ([Performance](../concepts/performance.md)). For comparison, the removed server reported p50 2.54 ms and p95 31.39 ms over 5,214 queries on seven warm datasets by daemon task timing; that is a different corpus and is not a paired comparison.

Index size also fell. A one million file slice of SOREL (1.898 TB raw) built into 0.82 to 0.86 bytes per corpus byte, measured in a cloud container (estimate), against about 1.42 bytes per byte for the 1.x format ([Performance](../concepts/performance.md)).

In end to end hunts over Malpedia and SOREL, the engine used only 1 to 5 percent of the CPU, so most of the gain lands in the select to scan slice rather than the whole hunt ([Performance](../concepts/performance.md)). Most hunts have no candidates at all.

## Configuration

There is no daemon to configure. The knobs that shape a segment are the build flags on [CLI reference](../reference/cli.md), with hard limits on [Limits](../reference/limits.md). The two most relevant defaults are `--workers` at one per core, at most 8, and `--run-mib` at 128. Change them when build memory or scan parallelism is the constraint.

## Design decisions and trade-offs

gRPC was evaluated and rejected. On the box where it was tried it added nothing and did not fix the snapshot copy, so direct library calls and a command line tool were kept. Immutable segments trade in place updates for compaction: old segments stay readable until a merge replaces them. Results are a superset, so a caller such as mquery still scans candidate bytes with YARA-X to find real matches.

## Edge cases and failure modes

- A segment written for another major version is refused with `unsupported segment version`.
- A killed build leaves scratch files and a temporary file, not a truncated segment.
- A deadline returns `complete=false`, and the ids printed may be missing matches.
- An unknown IR node is an error, never ignored.

## Related

- [What changed from 1.x](../concepts/what-changed.md)
- [Performance](../concepts/performance.md)
- [Architecture](../concepts/architecture.md)
