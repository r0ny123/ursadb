# Compact segments

Merge several segments into one with `ursadb compact`. The result is a single immutable segment you can query in place of the inputs, and merging cuts the directory lookups a query has to make.

## Merge segments

```sh
ursadb compact all.seg bin.seg sbin.seg
```

```text
files	844
segment bytes	415106168
```

The first argument is the new segment; the rest are the inputs. The inputs are not changed or removed. Each input's files are appended after those of the inputs before it, so a file's id inside the result is its old id plus the file counts of the earlier inputs. Catalog ids do not change. For the example above:

```mermaid
flowchart LR
    bin["bin.seg<br/>708 files, ids 0..707"] -->|"ids + 0"| all["all.seg<br/>844 files"]
    sbin["sbin.seg<br/>136 files, ids 0..135"] -->|"ids + 708"| all
```

*Notice that each input's ids move up by the file counts of the inputs before it.*

What you get:

- The files keep their order: those of the first input first, then those of the second, and so on.
- For whole-file inputs, the result is byte for byte the segment that one build over all the files, in that order, would write.
- For chunked inputs, the result keeps each input's chunks and seams, including chunks that also appear in another input.
- Queries return the same catalog ids from the result as from the inputs together.

The merge reads the inputs as they are and writes each gram partition again, which is why the inputs need matching layouts. [Compaction and generations](../internals/compaction-and-generations.md) explains the mechanism and the file-id shifting.

## After the merge

Query the result instead of the inputs, then delete the inputs yourself. ursadb has no generation flag or field: it only holds segments. Callers that need a stable set of segments, such as mquery, pin the ids of the segments they query. Each compaction leaves the next immutable segment set for the caller to adopt.

## Requirements

- All inputs must have the same capabilities and the same partitions. A [partial segment](build-an-index.md#build-part-of-gram-space) only merges with partial segments of the same slice. Otherwise: `ursadb: invalid input: segments differ in capabilities or slice`.
- Chunked segments (built with `--chunk-bytes`) must all have the same shortest, average and longest chunk lengths and the same proximity window: `ursadb: invalid input: segments differ in chunk parameters`. Chunked and whole-file segments do not mix: `ursadb: invalid input: cannot mix chunked and unchunked segments`.
- Compacting chunked segments sets a new required format bit in the result, so `ursadb` and mquery builds from before chunked compaction refuse to open it. Upgrade every reader before you compact chunked segments.
- The output must not exist yet: `ursadb: entity already exists`.
- The inputs together must hold fewer than 2^32 files, and fewer than 2^32 files and units combined: `ursadb: invalid input: too many files for one segment`, or `too many files and units for one segment`.

`ursadb compact` trusts its inputs and does not verify them in full. If you are not sure an input is sound, run [`ursadb verify`](verify-a-segment.md) on it first.

## Scratch directory and interruptions

The compaction works in `s2-compact-NAME`, a directory it creates next to the output or inside `--scratch DIR`. `DIR` must already exist and be on the same filesystem as the output. The result is read back, its section checksums are checked, and only then is it published at the output path. The working directory is removed afterwards, also when the compaction fails.

A killed compaction leaves the working directory behind. Run the same command again: it starts over, or, if the segment had already been published, only tidies up.

## Memory

A compaction merges gram partitions in parallel, one per worker (`--workers`, by default one per core, at most 8). Each worker buffers about 128 MiB of output, and holds one cursor per input and the longest posting list, 4 bytes per file in it. The inputs are read through memory maps, and pages are given back as the merge moves on. Lower `--workers` to use less memory; the result is the same byte for byte. See [Limits](../reference/limits.md#costs-to-plan-for) for the measured figures.

## Related

- [Compaction and generations](../internals/compaction-and-generations.md)
- [Build and update an index](build-an-index.md)
- [Verify a segment](verify-a-segment.md)
- [ursadb command line](../reference/cli.md)
