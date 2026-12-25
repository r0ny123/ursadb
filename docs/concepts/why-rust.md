# Why Rust replaced the C++ daemon

This page records why the C++ index server of ursadb 1.x was removed and what the current tool does in its place. Read it before you propose bringing back a server.

!!! info "In short"
    - The daemon, its ZMQ command language and its mutable database are gone. Queries run in the calling process; from Python they run with the GIL released.
    - One set of rows for exactly four neighbouring bytes replaced four index types with a fixed 128 MiB offset table each.
    - Segments are immutable files: adding files writes a new segment, and compaction merges old ones.

## What it does and where it sits

`ursadb` is a Rust library with a command line tool and a Python binding over one segment format. It builds, queries and merges segments in the process that calls it. See [Architecture](architecture.md) for the whole path.

## Before and now

![Two panels with the same layout. Before: a client sent text commands over ZMQ to the always-running C++ daemon, which read the 1.x database and kept an iterator of results that the client popped. Now: the CLI or the Python binding calls the Rust library in-process, which memory-maps segment files and returns the candidate ids](../img/before-after-system.svg)

*Notice that no state survives between calls any more: no daemon, no socket, no iterator.*

| | 1.x daemon | Now |
| --- | --- | --- |
| Requests | text commands over ZMQ; each copied the daemon's state | a function call in the caller's process |
| Results | an iterator kept in the daemon, drained with `pop` | candidate ids returned to the caller |
| Offset table | 128 MiB per index type, 49% of a 7.26 GiB database | a directory of about 20 MB per segment, 0.3 MB for a small one |
| Build | peaked at 5,276 MiB and wrote 38.4 GiB for 3.83 GiB of input | works in `--memory-mib` and writes the segment once, about twice if it does not fit |

The 1.x numbers were measured on the removed daemon over 56,355 benign files; see [Performance](performance.md).

## Why the daemon went

The daemon's costs came from its shape, not its code:

- **Every request copied state.** A profile put 45.6% of the daemon's time in the per-request snapshot copy. With 10,000 live iterators, a ping took 26.1 ms instead of 0.23 ms, and a `pop` of 50 files 69 ms instead of 0.53 ms.
- **Fixed costs per index.** The 128 MiB offset table per index type was written whatever the dataset's size.
- **A mutable database.** Builds and compactions changed shared files, so a crash or a slow command affected every reader.

The current tool removes those steps instead of making them faster: there is no request to copy state for, no large table per index and nothing to lock, because published segments never change.

## How a query works now

1. The caller opens one or more segments with the CLI or the Python binding.
2. The query is turned into rows to look up and size checks.
3. Rows are read from the memory-mapped segment, those with the fewest entries first, until no file or no row is left.
4. The files that are left are mapped to catalog ids.
5. The caller scans those files. ursadb never runs YARA, before or now.

The details are in [Query engine](../internals/query-engine.md).

## Design decisions and trade-offs

- **A library and a command, not a server.** Callers that keep segments open, such as mquery's workers, pay the open cost once. Callers that run the command pay it per call.
- **Immutable segments.** In-place updates are gone; a caller adds a segment and merges later. Old segments stay readable until the caller stops using them.
- **One format version.** A segment of another format version is refused with `unsupported segment version`; 1.x databases cannot be read at all.

## Related

- [What changed from 1.x](what-changed.md)
- [Segment format](../internals/segment-format.md)
- [Query engine](../internals/query-engine.md)
- [Performance](performance.md)
