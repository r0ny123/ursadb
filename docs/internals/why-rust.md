# Why the Rust rewrite

The current `ursadb` is a Rust library, a command line tool and a Python
binding over one immutable segment format. An earlier C++ index server was
removed: its daemon, its client protocol and its mutable database files are
not part of this repository any more. This page records why, using the
measurements taken before the change.

!!! note
    The numbers below describe the removed C++ server as a baseline. They
    are not measurements of the current `ursadb` binary.

## What the old design cost

A build wrote a 128 MiB footer per gram type per dataset, even for a small
spill. Indexing 56355 files (3.83 GiB) in one task took 654 seconds, about
86 files per second, with a peak of 5.28 GB of memory and 38.4 GiB of
writes for 3.83 GiB of input. Most of the CPU went into radix sorting every
n-gram occurrence before duplicates were removed (measured on the removed
server, not current behaviour).

Merging was charged per gram slot and per input dataset, not per posting
byte. Merging 20 small datasets took about 48 seconds and reading 10 GiB of
footers; merging 7 larger datasets took 27 seconds. Peak disk use was the
input plus the output, because a merge wrote the whole new dataset before
unlinking its inputs (measured on the removed server).

Query latency grew with the number of datasets. A warm select with no live
iterators had a median of 2.4 ms over seven datasets and 0.97 ms after
compacting to one. Planning and optimisation ran again for each dataset
and made up about 48% of the slowest queries. Live iterators made it worse:
at 10000 iterators a no-op command took 26 ms, because every request deep
copied the iterator map (measured on the removed server).

## What the current design does instead

- One immutable file per build. A segment is memory-mapped and never
  edited. Adding files means a new segment; compaction merges old ones.
  There is no daemon state to copy on every request.
- A sparse directory. The gram space is split into 4096-gram blocks, with a
  three-level bitmap tree. Empty blocks occupy no postings. A lookup is a
  few mapped reads, not a 128 MiB footer per index type.
- Compact postings. Each list is encoded as varint gaps or Elias-Fano,
  whichever is smaller. Local file ids keep the numbers small. The header
  and every section carry CRC32C values, so a reader can check a segment
  without decoding it.
- Bounded build memory. Workers scan input in chunks and write sorted runs.
  A loser-tree merge combines runs with a 256-way fan-in, holding one
  128 KiB compressed frame per run. Memory grows with the number of
  workers, not with the corpus.
- A kill-safe publish. The writer writes a temporary file, syncs it, checks
  its header and layout, hard-links it to the final name and syncs the
  directory. A killed build leaves scratch files, never a half-written
  segment.

The result is a tool that can be run as one command or from Python, with no
long-lived daemon, no protocol and no server-side iterator table. A one
million file slice built into segments of 0.82 to 0.86 bytes per corpus
byte. A merge test of eight million files, one real segment plus seven
copies with shifted file ids, took 79 seconds and 505 MiB (measured in a
cloud container, estimate). Successive build-pipeline changes made segment
building about 1.85, then 1.28, then 1.18 times faster, each compared with
its predecessor and each with byte-identical output (measured in a cloud
container, estimate). On held-out data the current index selected 1.12 to
12.1 times fewer candidate bytes than the old server, with no missed
matches over about 1.2 million matching pairs (measured in a cloud
container, estimate).

The index still returns a superset. A downstream YARA-X scan removes the
extra files; nothing in `ursadb` claims to be the final verdict.
