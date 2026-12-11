# Build and compaction

A build reads a manifest of files and writes one immutable segment.
Compaction merges several segments into one. Both are designed to be
killed and restarted without publishing a partial result.

```mermaid
flowchart TD
    A[Manifest of files] --> B[Workers read and index chunks]
    B --> C[Spill sorted runs]
    C --> D{Runs over fan-in?}
    D -->|yes| E[Merge runs with a loser tree]
    E --> C
    D -->|no| F[Final merge encodes gram partitions]
    F --> G[Write header and sections]
    G --> H[Check layout and CRCs]
    H --> I[Sync, hard link, sync directory]
    J[Old segments] --> K[Compact workers merge by gram partition]
    K --> G
```

## Runs and merges

`ursadb build SEGMENT MANIFEST` hands files to workers in id order. Each
worker reads a file a chunk at a time and buffers its (gram, file) pairs
for every gram kind. When the buffer is full (`--run-mib`, 128 MiB by
default) the worker sorts it and spills it as a run. A run is a
sequence of 128 KiB zstd frames with a 16 byte header each: partition key,
raw length, compressed length and CRC32C. An END frame and a trailer with
one offset per partition close the run. Scratch frames use a fast zstd
level because they are thrown away after the merge.

While more runs exist than the fan-in (256 by default), merge passes
combine them with a direct-entry loser tree over one frame per run. Small
gram-three merges take a bitmap path instead. The final merge seeks each
run to its partition offsets and encodes the whole partition in gram
order. At most two partitions per worker are in flight under a byte
budget. Checkpoints hold writer state and run offsets every 16 MiB, each
CRC protected, so a killed merge resumes from the last checkpoint.

Build memory is roughly the run buffer per worker, up to twice that while
sorting, plus a small constant per worker. It does not grow with the number of files. Compaction appends
inputs with an id offset, concatenates lists by gram kind and gives each
worker independent gram partitions. A worker spills a partition's lists
beyond 128 MiB to a scratch file, and the writer copies them in gram
order. Chunked segments keep their units and seams and set the unit group
capability bit.

## Publish

The writer uses a unique temporary file, writes the header last and calls
`sync_all`. Before the file becomes visible it checks the header, section
layout and CRCs, then hard-links it to the final path and syncs the parent
directory. A killed build leaves scratch files and a temporary file, not a
truncated segment. Full decoding is kept for the explicit `ursadb verify`
command. Compaction checks section checksums before it publishes and
removes its work directory even on failure; a killed compaction starts
again from the beginning.

## I/O patterns

Scratch runs are compressed and read in large frames, so a merge is mostly
sequential reads. Published postings are mapped with random access advice
and prefetched only for long reads; see [How a query runs](query.md).
`ursadb fast-copy SEGMENT FAST_DIR` writes a copy of a segment without its
posting lists, CRC checked and renamed into place. A reader uses it only
when its header matches the segment. The usual setup keeps the fast copies
on a small fast disk and the full segments on a large one.

A build wrote 1.84 times the corpus size to disk at 2,000 files and 2.56
times at 26,534 files, where merge passes were needed. Peak scratch was
1.22 times the corpus, and resident memory grew only from 190 to 207 MiB
on a one-sixteenth slice of the gram space (measured in a cloud container,
estimate).
Changing publish-time verification from a full decode to a header, layout
and CRC scrub cut that step from 8.5 to 0.18 seconds, with full decoding
still available in `ursadb verify` (measured in a cloud container,
estimate). A later build change made the build pipeline about 1.18 times
faster, with byte-identical segments (measured in a cloud container,
estimate).
