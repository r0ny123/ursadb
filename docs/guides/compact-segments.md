# Compact segments

Merge several segments into one with `ursadb compact`. The result is a single immutable segment you can query in place of the inputs, and merging cuts the lookups a query has to make.

## Merge segments

```sh
ursadb compact all.seg bin.seg sbin.seg
```

```text
files	914
segment bytes	336130372
```

The first argument is the new segment; the rest are the inputs. The inputs are not changed or removed. Each input's files are appended after those of the inputs before it, large segments before small ones, so a file's id inside the result is its old id plus the file counts of the earlier inputs. Catalog ids do not change. For the example above:

```mermaid
flowchart LR
    bin["bin.seg<br/>777 files, ids 0..776"] -->|"ids + 0"| all["all.seg<br/>914 files"]
    sbin["sbin.seg<br/>137 files, ids 0..136"] -->|"ids + 777"| all
```

*Notice that each input's ids move up by the file counts of the inputs before it.*

What you get:

- The files of each input stay together and in their order. Which input comes first is not promised.
- For chunked inputs, the result keeps each input's chunks and seams, including chunks that also appear in another input.
- Queries return the same catalog ids from the result as from the inputs together.

## After the merge

Query the result instead of the inputs, then delete the inputs yourself. ursadb has no generation flag or field: it only holds segments. Callers that need a stable set of segments, such as mquery, pin the ids of the segments they query. Each compaction leaves the next immutable segment set for the caller to adopt.

## Requirements

- Chunked segments (built with `--chunk-bytes`) must all have the same shortest, average and longest chunk lengths and the same proximity window, and do not mix with whole-file segments: `ursadb: invalid input: segments are not all chunked in the same way`.
- The output must not exist yet: `ursadb: all.seg: entity already exists`.
- The inputs together must hold fewer than 2^32 files and fewer than 2^32 units: `ursadb: invalid input: too many files for one segment`, or `too many units`.

`ursadb compact` checks every page it reads against its checksum, so a damaged input fails the compaction. It does not check what a faulty writer might have written; [`ursadb verify`](verify-a-segment.md) does. Nor does it read the result back; run `ursadb verify` on that too before you delete the inputs, if you do not trust the disk.

## Scratch directory and interruptions

The compaction works in `s2-compact-NAME`, a directory it creates next to the output or inside `--scratch DIR`. `DIR` must already exist and be on the same filesystem as the output. The result is flushed to disk and only then published at the output path. The working directory is removed afterwards, also when the compaction fails.

A killed compaction leaves the working directory behind. Run the same command again: it starts over, or, if the segment had already been published, only tidies up.

## Memory

A compaction works in about 100 MiB per worker (`--workers`, by default one per core, at most 8), however large the inputs are.

## Related

- [Compaction and generations](../internals/compaction-and-generations.md)
- [Build and update an index](build-an-index.md)
- [Verify a segment](verify-a-segment.md)
- [ursadb command line](../reference/cli.md)
