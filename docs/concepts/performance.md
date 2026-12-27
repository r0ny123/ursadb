# Performance

This page collects the measurements behind ursadb's design: what was measured, on which data and machine, and how. Use it to judge how far a number carries.

!!! info "In short"
    - Indexing 2.32 GB of malware takes 3.3 s on 4 virtual CPUs, until the segment is on disk (estimate).
    - The index takes 0.56 to 0.76 bytes per input byte on three sets of files. On the same malware files it is a quarter smaller than a 1.x index, on the same small files two thirds.
    - 6,460 rules over 42,000 files missed none of 338,387 files that satisfy a rule's query.

## How we measure

- **Cloud container:** 4 shared virtual CPUs of a 2.1 GHz Xeon with AVX-512, about 16 GB of memory, a virtual disk. Numbers from it are marked "measured in a cloud container (estimate)", because the CPU and the disk are shared.
- **Files:** 2,000 malware files (2.32 GB), 40,000 small malware files (0.58 GB), and the 777 files of `/usr/bin` on the same machine (778 MB).
- **Rules:** 6,460 translated YARA rules, 1,687 of them the Malpedia signator rules.
- **Builds** read files that are in the page cache and are timed until the segment is synced and published. Numbers are the median of five runs or more, with 4 workers, on an otherwise quiet machine. Its speed changes by a third within a day, so all of them are from the same hour.
- **Cold** means that the segment was dropped from the page cache before the run or, where it says so, before every rule.
- **Before** means ursadb 1.5.3: the C++ daemon, its ZMQ command language and the 1.x database, measured on other files unless a line says that both had the same ones. Pairs on different files show scale, not an exact ratio.

## Nothing is missed

A separate program searched every file for the literals of every rule and worked out which rules' queries each file really satisfies: 338,387 pairs of a rule and a file. All of them were among the candidates, for a build of each set in one go, for the 2,000 files built in pieces with 1 GiB of memory, for a build that was killed 15 times, and for merges of 3 to 400 segments. On the 40,000 small files, 309,996 of 313,215 candidate pairs were real. Nor was any of 297,575 pairs missed on all 26,652 files (17.2 GB) of Malpedia.

## Index size

![Horizontal bars of index bytes per input byte, 1.x in grey and now in violet: 1.06 and 0.79 on the same 2,000 malware files, 1.89 and 0.65 on the same 40,000 small files of a Linux install](../img/perf-size.svg)

*Notice that the gap is widest on small files, where the fixed tables of 1.x weigh most.*

Both versions indexed the same files on the same machine, through mquery: 2,000 malware files (2.16 GiB) take 2.28 GiB in a fully merged 1.x index and 1.71 GiB now, and 40,000 files of at most 1 MiB from a Linux install (0.54 GiB) take 1.02 GiB and 0.35 GiB. With 50 signator rules, 339 of the malware files were left to scan before and 76 are now.

Size depends on what is indexed. The 2,000 malware files hold many that are packed, which cost most. Built with `ursadb` alone, in one segment:

| Files | Input | Segment | Bytes per input byte |
| --- | --- | --- | --- |
| 2,000 malware files | 2.32 GB | 1.77 GB | 0.76 |
| the same, merged | | 1.51 GB | 0.65 |
| 40,000 small malware files | 0.58 GB | 0.37 GB | 0.65 |
| the same, merged | | 0.34 GB | 0.58 |
| `/usr/bin`, 777 files | 778 MB | 439 MB | 0.56 |

- **1.x elsewhere:** about 1.42 bytes per input byte over four other indexes. The 128 MiB offset table per index type alone was 49% of a 7.26 GiB database.
- **Merged:** a build keeps rows of up to 2,047 entries as they are, because sorting them would take longer than writing them. A merge sorts and codes them from 128 entries on.
- **Packed files:** in the first set, tiles are 436 MB of the segment, for 203 stretches of up to 8 MiB.

## Build

| Work | Time | CPU time | Peak memory |
| --- | --- | --- | --- |
| 2,000 files, in one go | 3.3 s | 12.2 s | 2,189 MiB |
| the same with `--memory-mib 1024`, 3 pieces | 6.1 s | 18.9 s | 942 MiB |
| 40,000 small files | 0.89 s | 3.3 s | 690 MiB |
| 1, 10 or 100 small files | 0.015, 0.019 or 0.028 s | 0.03, 0.04 or 0.07 s | |
| Merge of 10 segments with those, 645 MB | 0.65 s | 2.3 s | 291 MiB |
| Merge of 100 segments with those, 675 MB | 0.82 s | 3.0 s | 327 MiB |
| `ursadb verify` of the 1.77 GB segment, one thread | 3.0 s | 3.0 s | |

Measured in a cloud container (estimate).

- **Same files, side by side:** with four workers, mquery has 2,000 malware files registered, indexed and ready to search after 4.8 s, and 40,000 small files after 4.0 s. 1.x took 56 and 35 s to index them, and 130 and 102 s until its datasets were merged into one. Mean of two runs on the same 4 virtual CPUs. The merged times include a 2 s pause after each round of merges.
- **1.x:** 56,355 benign files (3.83 GiB) with four index types took 653.9 s, or 6.0 MiB/s, and wrote 38.4 GiB, 10 times the input. Radix sorting took 60.76% of the CPU.
- **Now:** 190 MB per CPU second on the 2,000 files. The segment is written once, and a build from pieces writes them once as well: 1.9 GB before the final 1.5 GB.
- **Without AVX-512**, with that kernel switched off on the same machine, both sets took about 1.2 to 1.3 times as long. Merges and queries do not use it.

## Queries

| Segment | All 6,460 rules, in memory | Per rule, p50 and p95 | First pass from disk |
| --- | --- | --- | --- |
| 2,000 files, 1.77 GB | 0.51 s | 0.03 and 0.28 ms | 5.2 s |
| 40,000 files, 0.37 GB | 0.23 s | 0.03 and 0.12 ms | 1.5 s |

One thread, measured in a cloud container (estimate).

- **Many segments** cost more than one, because every rule asks each of them: all rules took 2.2 s on the 2,000 files in 12 segments and 6.3 s in 31. That is what [compaction](../guides/compact-segments.md) is for.
- **The first question after a start** reads only what it needs: 0.8 MB for a rule on the 1.77 GB segment, 7 MB if the files are in 12 segments and 19 MB if in 32 (medians of 14 rules).
- **In a whole hunt** the index lookup was about 1 to 5% of the time an mquery user waited, measured with an earlier version; the scan of the candidates and the queue are the rest.
- **1.x, for scale:** on the 1,687 signator rules over one Malpedia dataset, a warm `select into iterator` took 2.62 ms at p50 and 6.06 ms at p95 per rule. Over 7 datasets and 5,214 queries, p95 was 31.39 ms. With 10,000 live iterators, a `pop` of 50 files took 69 ms instead of 0.53 ms.

## Fast copy

![Two pairs of horizontal bars for the time of one cold rule on a 1.77 GB segment, grey without and violet with a fast copy: p50 2.5 and 1.4 ms, p95 14.3 and 8.1 ms](../img/perf-fast-copy.svg)

*Notice that two fifths of the time go away: the rest are the rows, which the copy does not hold.*

For 400 of the rules, the segment was dropped from the page cache before each one and opened anew; the copy stayed in memory, which stands for a much faster disk. Median of four rounds, measured in a cloud container (estimate).

| Segment | Copy | Read from the segment's disk per rule, without and with | p50 | p95 |
| --- | --- | --- | --- | --- |
| 2,000 files, 1.77 GB | 30.0 MB, 1.7% | 800 and 230 KiB | 2.5 and 1.4 ms | 14.3 and 8.1 ms |
| 40,000 files, 0.37 GB | 22.2 MB, 5.9% | 441 and 40 KiB | 1.1 and 0.6 ms | 3.4 and 1.8 ms |

What the copy saves are scattered pages of the directory, one or two for each four bytes of a literal. On this disk a page takes about 0.1 ms, and many are read at a time. On a hard disk each would be a seek; that was not measured.

## Python binding

At 300,000 candidates, `select_ids` returning packed ids instead of a list of Python integers cut peak memory from 10.79 MB to 2.40 MB, and mquery's candidate rows from 105.49 MB to 30.33 MB. `select_count` used 148 bytes. Measured in a cloud container (estimate).

## Related

- [What changed from 1.x](what-changed.md)
- [Builder and indexer](../internals/builder-and-indexer.md)
- [Fast copy and I/O](../internals/fast-copy-and-io.md)
- [Limits](../reference/limits.md#costs-to-plan-for)
