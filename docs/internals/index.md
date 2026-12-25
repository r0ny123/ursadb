# Internals

These pages are for contributors to `ursadb`. They explain the segment format, how a build and a query work, and what each component does with immutable segments. Why the tool is a Rust library and command rather than a long-running index server is in [Why Rust replaced the C++ daemon](../concepts/why-rust.md).

The component pages are:

- [Segment format](segment-format.md): rows of three bytes with the bytes next to them, the small table that finds them, and the checksums.
- [Builder and indexer](builder-and-indexer.md): one pass over the files, partitions in memory, pieces when memory runs out, and a publish that survives a kill.
- [Query engine](query-engine.md): from query nodes to row lookups, rarest first, and the deadline.
- [Compaction and generations](compaction-and-generations.md): merging immutable segments into one, and the successive segment sets callers see.
- [Fast copy and I/O](fast-copy-and-io.md): what is read, written and released when, and moving the small tables to a faster disk.
- [CLI and Python binding](cli-and-python.md): the commands and the in-process API.

## Where the code is

Everything below is in `crates/ursadb-core/src`; the command is `crates/ursadb` and the Python module `crates/ursadb-py`.

| File | What it holds |
| --- | --- |
| `layout.rs` | The format: constants, header, sections. |
| `scan.rs`, `kernels.rs` | Reading files and dealing their values out to partitions; the SIMD parts of that. |
| `build.rs` | Rounds, pieces and the rows of a piece. |
| `output.rs` | Writing rows, tiles, tables and checksums. |
| `merge.rs` | Merging pieces and segments. |
| `workdir.rs` | The scratch directory, resuming and publishing. |
| `units.rs` | Cutting files into chunks for `near`. |
| `reader.rs`, `query.rs`, `set.rs` | Opening a segment, looking rows up, evaluating a query. |
| `cold.rs` | Whether reads come from disk. |

Numbers marked "measured in a cloud container (estimate)" come from a cloud machine with four shared virtual CPUs. Numbers about the removed 1.x server are labelled as such. The exact flags, query nodes, byte layout and limits are in the reference pages.

## Related

- [Architecture overview](../concepts/architecture.md)
- [How the index narrows a search](../concepts/narrowing.md)
- [Performance](../concepts/performance.md)
- [Write docs](../contributing/writing-docs.md)
