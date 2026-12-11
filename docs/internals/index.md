# Deep dive

These pages are for contributors to `ursadb`. They explain the segment
format, how a query is evaluated, and why the tool is a single Rust binary
with immutable segments rather than a long-running index server.

![Files become runs, a merged segment and a published file; compaction merges old segments into a new one](../img/deep-dive-build.svg)

The pages are:

- [Why the Rust rewrite](why-rust.md): what the previous design cost, and
  what the current format and build pipeline do instead.
- [How a query runs](query.md): from a query tree to candidate ids.
- [Segment layout](segment-layout.md): the bytes in a segment file.
- [Build and compaction](compaction.md): runs, merges, publish and the I/O
  hints used on the way.

Numbers marked "measured in a cloud container, estimate" come from small
cloud runs. Numbers about the removed index server are labelled as a
baseline, not as behaviour of the current tool. The reference pages on
[the CLI](../reference/cli.md) and [the segment format](../reference/segment-format.md)
are the short versions.
