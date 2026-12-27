# Build and update an index

Write a manifest, build a segment from it, and add files to an index later. This page covers every manifest form, how an interrupted build resumes, and the flags that set threads, memory and scratch space.

## Write a manifest

A manifest is a text file with one line per file:

```text
CATALOG_ID<tab>PATH
```

- `CATALOG_ID` is an unsigned 64-bit number. Queries return it, so it should identify the file in your own catalog (a database row, for example). ursadb does not check that ids are unique.
- `PATH` is everything after the first tab. It is opened as given, relative to the directory you run `ursadb` in.
- The order of the lines does not matter. Queries return catalog ids sorted.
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

- refuses to start if `samples.seg` already exists and is neither its own unfinished work nor the finished result of this same build (`ursadb: samples.seg: entity already exists`). Segments are never overwritten;
- works in `s2-build-samples.seg`, a directory it creates next to the segment, or inside `--scratch DIR`. `DIR` must be on the same filesystem as the segment, because the finished segment is published with a hard link;
- flushes the finished segment to disk, publishes it, then deletes the scratch directory. It does not read the segment back; [`ursadb verify`](verify-a-segment.md) does;
- prints what it wrote, in bytes. See [the output of `ursadb build`](../reference/cli.md#ursadb-build).

A build reads each file while it runs. Do not change the files until it ends. If the index fits in `--memory-mib` it is written in one go, and otherwise in pieces that are merged at the end.

What one run of the command does, including a rerun after an interruption:

```mermaid
flowchart TB
    start["ursadb build SEGMENT MANIFEST"] --> exists{"SEGMENT exists?"}
    exists -->|"yes, no unfinished work"| check
    exists -->|"no, or unfinished work left"| scratch["open s2-build-NAME"]
    scratch --> same{"same manifest and options?"}
    same -->|no| stale["fail: directory belongs to another build"]
    same -->|"yes, not published"| scan["index files, skipping those in finished pieces"]
    scan --> merge["merge the pieces, if there are any"]
    merge --> publish["flush, hard-link SEGMENT"]
    same -->|"yes, published"| check{"SEGMENT is from these files, checksums hold?"}
    check -->|no| taken["fail: entity already exists"]
    check -->|yes| tidy
    publish --> tidy["remove s2-build-NAME, print stats"]
    killed["killed at any step"] -.->|"run the same command"| start
```

*Notice that running the same command again after an interruption resumes from the saved work.*

## Resume an interrupted build

Run the same command again. The build keeps the pieces it had finished in the scratch directory and continues from there. A build that fits in memory has no pieces and starts over.

Each piece remembers the manifest (catalog ids and paths), the files' sizes, times and inode numbers, `--chunk-bytes` and the piece before it. If any of these changed, or the pieces are from another version of ursadb, the build stops with `ursadb: .../s2-build-NAME/0.piece: belongs to another build: an input, an option or the version of ursadb has changed, or a piece before it is missing; delete its directory to start over`. Delete `s2-build-NAME` and build again. `--workers`, `--memory-mib` and `--scratch` may differ between attempts, but `--scratch` must point at the same place for the build to find its directory.

Running the command again after the build finished, or after it was stopped while it tidied up, is also safe. The build reopens the segment, checks that it was made from exactly these files and that its checksums hold, removes what is left of the scratch directory and exits with status 0 without writing anything. A segment built from other files still fails with `entity already exists`.

## Tune memory, threads and disk

`--workers`, `--memory-mib` and `--scratch` set the threads, the memory to work in and where the scratch directory goes; see [`ursadb build`](../reference/cli.md#ursadb-build). Give a build as much memory as the machine can spare: one that needs no pieces is about twice as fast. Measured figures are in [Limits](../reference/limits.md#costs-to-plan-for).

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

## Related

- [Segment file format](../reference/segment-format.md)
- [ursadb command line](../reference/cli.md)
- [Limits](../reference/limits.md)
