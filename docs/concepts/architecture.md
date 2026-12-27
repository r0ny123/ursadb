# Architecture overview

This page shows how a search moves through ursadb, from the manifest that describes the files to the candidate ids that a caller scans. It also names the pieces you can read about in more depth.

!!! info "In short"
    - A build reads a manifest and writes immutable segments; nothing is updated in place.
    - A query reads query IR and returns candidate catalog ids, which are a superset of the matches.
    - The YARA scan runs in the caller, outside ursadb.

![A manifest lists the files; ursadb build reads them and writes immutable segments, which ursadb compact can optionally merge. A query in JSON goes to ursadb select, which reads the segments and returns candidate ids; the caller scans those files with YARA-X](../img/overview.svg)

*Notice the dashed box: the scan sits outside ursadb, so `select` ends at candidate catalog ids.*

## The path through the system

1. The caller supplies a manifest: one catalog id per file plus a path, optionally a zstd source.
2. `ursadb build` reads each file once, lists every four neighbouring bytes it holds, and writes one segment.
3. Segments are published as immutable files. Adding files means writing another segment, not editing one.
4. The caller sends query IR to `select`, which reads the segments and returns candidate catalog ids.
5. The caller runs a YARA-X scan on those files. The scan, not the index, decides which ones really match.

## Components

| Piece | Role |
| --- | --- |
| Core library | Builds segments from a manifest and answers queries over a set of segments. Both front ends use it. |
| CLI | The `ursadb` binary: `build`, `compact`, `fast-copy`, `info`, `verify`, `select`, `dump-rules` and `bench`. |
| Python binding | A maturin module named `ursadb` for Python 3.10 and newer. It opens segments and queries them in-process, and queries run with the GIL released. `select_ids` returns packed little-endian u64 bytes. |
| mquery | Not part of ursadb. It translates YARA rules into query IR, calls `select_ids` through the Python binding, and runs the YARA-X scan on the returned files itself. |

## Component internals

- [Segment format](../internals/segment-format.md)
- [Builder and indexer](../internals/builder-and-indexer.md)
- [Query engine](../internals/query-engine.md)
- [Compaction and generations](../internals/compaction-and-generations.md)
- [Fast copy and I/O](../internals/fast-copy-and-io.md)
- [CLI and Python binding](../internals/cli-and-python.md)
- [How the index narrows a search](narrowing.md)

## Related

- [How the index narrows a search](narrowing.md)
- [What changed from 1.x](what-changed.md)
- [Why Rust replaced the C++ daemon](why-rust.md)
- [Your first index](../get-started/first-index.md)
