# Build and update an index

Write a manifest, build a segment from it, and add files to an index later. This page covers every manifest form, how an interrupted build resumes, and the flags that set threads, memory, scratch space and slices.

## Write a manifest

A manifest is a text file with one line per file:

```text
CATALOG_ID<tab>PATH
```

- `CATALOG_ID` is an unsigned 64-bit number. Queries return it, so it should identify the file in your own catalog (a database row, for example). ursadb does not check that ids are unique.
- `PATH` is everything after the first tab. It is opened as given, relative to the directory you run `ursadb` in.
- Files get their ids inside the segment in manifest order, and queries return catalog ids sorted, whatever the order.
- Every line needs a tab. A blank line stops the build with `ursadb: manifest line without a tab`.

This makes a manifest of a directory tree, numbering from 1. `-readable` leaves out files you cannot read: one missing or unreadable file stops the whole build, for example with `ursadb: /srv/samples/x: No such file or directory (os error 2)`.

```sh
find /srv/samples -type f -readable | sort | awk '{ printf "%d\t%s\n", NR, $0 }' > files.tsv
```

<a id="compressed-samples"></a>

### Samples stored as zstd frames

Mark an id with `:zstd` when the sample is kept as zstd. ursadb then indexes the bytes the frames decompress to, not the compressed bytes:

```text
1001:zstd	/srv/samples/4f/4f2a...zst
```

Every frame must carry a zstd content checksum, as `zstd --check` writes. A file may hold several frames one after another. A damaged, truncated or unchecked frame fails the build instead of indexing a shorter file, for example with `ursadb: /srv/samples/4f/4f2a...zst: not a checksummed zstd frame`. An unmarked zstd file is indexed as raw bytes.

### Samples inside a pack file

Use `:zstd@OFFSET+LENGTH` when many samples share one file. `OFFSET` is the byte where this sample's frames start and `LENGTH` is how many bytes to read; the rest of the pack is ignored.

```text
1002:zstd@4096+2048	/srv/samples/pack-0001.pack
1003:zstd@6144+1024	/srv/samples/pack-0001.pack
```

The same frame rules apply. A range that is off by a byte fails the build, and the error names the pack and the range, for example `ursadb: /srv/samples/pack-0001.pack@4096+2048: not a checksummed zstd frame`. The range is fixed in the build's resume record, so a pack that grows while the build runs does not disturb a resumed build.

## Build a segment

```sh
ursadb build samples.seg files.tsv
```

Every flag and default is listed in [`ursadb build`](../reference/cli.md#ursadb-build). The build:

- refuses to start if `samples.seg` already exists and is neither its own unfinished work nor the finished result of this same build (`ursadb: entity already exists`). Segments are never overwritten;
- works in `s2-build-samples.seg`, a directory it creates next to the segment, or inside `--scratch DIR`. `DIR` must be on the same filesystem as the segment, because the finished segment is published with a hard link;
- reads the finished segment back and checks its section checksums, publishes it, then deletes the scratch directory;
- prints what it wrote, in bytes. See [the output of `ursadb build`](../reference/cli.md#ursadb-build).

A build reads each file while it runs. Do not change the files until it ends. The builder writes sorted runs and merges them into the final segment; [Builder and indexer](../internals/builder-and-indexer.md) explains why.

What one run of the command does, including a rerun after an interruption:

```mermaid
flowchart TB
    start["ursadb build SEGMENT MANIFEST"] --> exists{"SEGMENT exists?"}
    exists -->|"yes, no unfinished work"| check
    exists -->|"no, or unfinished work left"| scratch["open s2-build-NAME"]
    scratch --> same{"same manifest and options?"}
    same -->|no| stale["fail: scratch directory is incompatible"]
    same -->|"yes, not published"| scan["scan files into runs, skipping finished ones"]
    scan --> merge["merge runs, final merge from its checkpoint"]
    merge --> publish["check checksums, hard-link SEGMENT"]
    same -->|"yes, published"| check{"SEGMENT holds these files and verifies?"}
    check -->|no| taken["fail: entity already exists"]
    check -->|yes| tidy
    publish --> tidy["remove s2-build-NAME, print stats"]
    killed["killed at any step"] -.->|"run the same command"| start
```

*Notice that every path ends by running the same command again: a rerun picks up where the scratch directory left off.*

## Resume an interrupted build

Run the same command again. The build keeps the runs it had finished in the scratch directory and continues from there.

The scratch directory remembers the manifest (catalog ids, paths, sizes and modification times), `--partitions`, `--fan-in` and `--chunk-bytes`. If any of these changed, the build stops with `ursadb: invalid input: scratch directory is incompatible or belongs to another build; delete it to start over`. Delete `s2-build-NAME` and build again. `--workers`, `--run-mib` and `--scratch` may differ between attempts, but `--scratch` must point at the same place for the build to find its directory.

Running the command again after the build finished, or after it was stopped while it tidied up, is also safe. The build reopens the segment, checks that it holds exactly these files and passes `ursadb verify`, removes what is left of the scratch directory and exits with status 0 without writing anything. A segment built from other files still fails with `ursadb: entity already exists`.

## Tune memory, threads and disk

`--workers`, `--run-mib`, `--fan-in` and `--scratch` set the threads, the memory per worker, the merge width and where the scratch directory goes; see [`ursadb build`](../reference/cli.md#ursadb-build). `--workers` defaults to one per core, at most 8. `--run-mib` defaults to 128. `--fan-in` defaults to 256 and must be at least 2. Peak memory is roughly `workers x run-mib x 2` while scanning. Peak disk is printed as `peak scratch bytes` and includes the unpublished segment. Measured figures are in [Limits](../reference/limits.md#costs-to-plan-for).

## Add files later

Segments are immutable. To add files, build a new segment from a manifest of only the new files, with catalog ids that you have not used before:

```sh
find /srv/new-samples -type f -readable | sort | awk -v start=100000 '{ printf "%d\t%s\n", start + NR, $0 }' > new.tsv
ursadb build new.seg new.tsv
```

Then either query both segments together:

```sh
ursadb select query.json samples.seg new.seg
```

or merge them into one with [`ursadb compact`](compact-segments.md). A query over several segments returns the union of their candidates, sorted, each catalog id once. To map ids back to paths, use the manifest as [Your first index](../get-started/first-index.md#5-run-a-query) shows.

ursadb cannot remove a file from a segment. To drop files, build a new segment without them.

## Build part of gram space

`--partitions A..B[/STEP]` indexes only some of the 4096 partitions of each gram kind. It exists to measure how a large corpus would index on little disk: the segment holds partitions `A`, `A+STEP`, ... below `B`.

```sh
ursadb build part.seg files.tsv --partitions 0..4096/16
ursadb info part.seg | head -3
```

```text
version	1
capabilities	g4,w4,g3,size
partitions	0..4081/16
```

A partial segment cannot answer every query: a query that needs a gram outside its partitions fails with `ursadb: gram is outside the slice this segment holds`. Do not use partial segments for searching. A range that covers all 4096 partitions with step 1 is refused with `ursadb: invalid input: a slice must leave some partitions out`.

## Use the reference builder

`--reference` builds the segment with the in-memory reference builder, the simple single-threaded one that tests compare the parallel builder against. It produces the same bytes, holds about 8 bytes per (gram, file) pair in memory, prints nothing, and does not resume. Use it only for small inputs or to check the parallel builder.

## Related

- [Builder and indexer](../internals/builder-and-indexer.md)
- [Segment format](../internals/segment-format.md)
- [ursadb command line](../reference/cli.md)
- [Limits](../reference/limits.md)
