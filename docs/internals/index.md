# Internals

These pages are for contributors to `ursadb`. They explain the segment
format, how a build and a query work, and what each component does with
immutable segments. Why the tool is a Rust library and command rather than
a long-running index server is in
[Why Rust replaced the C++ daemon](../concepts/why-rust.md).

The component pages are:

- [Segment format](segment-format.md): the header, sections, gram encodings
  and directory that make a lookup touch little of the file.
- [Builder and indexer](builder-and-indexer.md): manifests, runs, merge
  passes and a publish that can resume after interruption.
- [Query engine](query-engine.md): IR nodes, gram plans, posting
  intersections, deadlines and page-cache hints.
- [Compaction and generations](compaction-and-generations.md): merging
  immutable segments into one, and the successive segment sets callers see.
- [Fast copy and I/O](fast-copy-and-io.md): moving directory reads to a
  faster disk while postings stay in the segment.
- [CLI and Python binding](cli-and-python.md): the commands and the
  in-process API, including the packed select functions.

Numbers marked "measured in a cloud container (estimate)" come from a cloud
machine with four shared virtual CPUs. Numbers about the removed 1.x server
are labelled as such. The exact flags, query nodes, byte layout and limits
are in the reference pages.

## Related

- [Architecture overview](../concepts/architecture.md)
- [How the index narrows a search](../concepts/narrowing.md)
- [Performance](../concepts/performance.md)
- [Write docs](../contributing/writing-docs.md)
