# Performance

This page collects the measurements behind ursadb's design: what was measured, on which data and machine, and how. Use it to judge how far a number carries.

!!! info "In short"
    - The index takes 1.19 bytes per corpus byte at 3,900 files and an estimated 0.82 to 0.86 at a million files; 1.x took about 1.42.
    - A cold rule lookup on a 6.4 GB segment takes 14.4 ms at p50 after marking the gram sections for random access, down from 33.8 ms.
    - A fast copy on a faster disk moves 73 to 79% of a cold rule's disk requests off the slow disk.

## How we measure

- **Cloud container:** 4 shared vCPU Xeon at 2.30 GHz, about 15 GiB RAM, a virtio SSD-like disk. Numbers from it are marked "measured in a cloud container (estimate)", because the CPU is shared.
- **Before** means ursadb 1.5.3: the C++ daemon, its ZMQ command language and the 1.x database, measured on a quiet box.
- Most comparisons within the current design are paired and interleaved runs on a pinned CPU, so a change in machine load does not decide the result. Cold runs drop the page cache first. Where a change should keep results, output was compared byte for byte.
- When two measurements of the same thing disagree, the later one wins.

## Index size

![Three horizontal bars of index bytes per corpus byte: 1.42 for 1.x in grey, 1.19 measured at 3,900 files and 0.86 estimated at a million files in violet](../img/perf-size.svg)

*Notice that the current index gets smaller per byte as the corpus grows, because the directories stop growing once most grams are present.*

- **1.x:** about 1.42 bytes per corpus byte over four held-out indexes. The 128 MiB offset table per index type alone was 49% of a 7.26 GiB database.
- **Now:** 1.19 bytes per corpus byte for a full index of 3,900 files (9.30 GB for 7.81 GB), measured in a cloud container (estimate). At a million SOREL files (1.898 TB) the estimate is 0.82 to 0.86, calibrated from slices of the gram space rather than a full build.

## Build

- **1.x:** 56,355 benign files (3.83 GiB) with four index types took 653.9 s, 6.00 MiB/s, and wrote 38.4 GiB, 10 times the input. Radix sorting took 60.76% of the CPU.
- **Now:** a one-shot build of 800 files (1.31 GB) ran at 6.3 MB per CPU second, 87 s on 4 vCPU, with 1,030 MiB peak memory. It wrote 1.94 times its output size and 2.79 times its input. Later changes raised the rate to 11.7 to 14.7 MB per CPU second. Measured in a cloud container (estimate).
- **Compaction:** one thread writes about 52 MB/s of segment and verifies at about 72 MB/s, measured in a cloud container (estimate). Merging one 1M-file segment with seven id-shifted copies (8M files) took 79 s and 505 MiB.

The 1.x and current build rates are in different units on different corpora; together they suggest about two times less CPU per byte, not an exact ratio.

## Cold lookups

![Two pairs of horizontal bars for one cold rule lookup on a 6.4 GB segment, grey with the default read-ahead and violet with random-access advice: p50 33.8 and 14.4 ms, p95 79.2 and 36.1 ms](../img/perf-cold-lookup.svg)

*Notice that both the median and the tail halve; the lookup reads 1.36 MiB per rule instead of 25.4 MiB.*

- **Random-access advice:** marking the gram directories and postings `MADV_RANDOM`, while file ids and sizes stay sequential, cut a cold signator rule on a 6.4 GB segment from 33.8 to 14.4 ms at p50 and from 79.2 to 36.1 ms at p95. Under a 1,124 MiB memory limit, a cold pass of 23,429 rules fell from 41.6 s to 18.5 s and read 0.82 GiB instead of 16.3 GiB. Measured in a cloud container (estimate).
- **The cost:** when the whole segment fits in memory, the same cold pass got slower, 11.4 s to 18.0 s, because the old read-ahead loaded pages that later rules reused. Warm lookups did not change (p50 0.033 ms).
- **Batched reads:** resolving directory entries first and then prefetching posting pages in batches made a cold signator lookup over three Malpedia segments 2.33 times faster (95% CI 2.18 to 2.39). Warm lookups and index size did not change. Measured in a cloud container (estimate).
- **1.x, for scale:** 200 queries over 7 datasets took 5.2 ms at p50 cold and 2.4 ms warm.

## Warm queries

![Three pairs of horizontal bars for the warm time of a whole rule set, grey without and violet with the short-candidate probe: signator 9.21 and 6.77 s, signature-base 25.7 and 22.0 s, Elastic 5.48 and 4.49 s](../img/perf-query-latency.svg)

*Notice that the gain is largest on signator, whose rules have the fewest candidates.*

- **Short-candidate probe:** when one side of an `and` has few candidates, looking them up in a long Elias-Fano list instead of decoding it cut the warm time of the Malpedia signator rules from 9.21 to 6.77 s (26.5%), with p95 per rule from 0.50 to 0.35 ms. Cold times did not change, and output was byte-identical. Measured in a cloud container (estimate).
- **In a whole hunt** the index lookup is about 1 to 5% of the time an mquery user waits; the queue and polling took 51% and admission 27% in the same runs.
- **1.x, for scale:** on the same 1,687 signator rules over one Malpedia dataset, a warm `select into iterator` took 2.62 ms at p50 and 6.06 ms at p95 per rule. Over 7 datasets and 5,214 queries, p95 was 31.39 ms. With 10,000 live iterators, a `pop` of 50 files took 69 ms instead of 0.53 ms.

## Fast copy

![Three pairs of horizontal bars for slow-disk requests per cold rule, grey without and violet with a fast copy: signator 150.5 and 40.5, signature-base 129.8 and 26.7, Elastic 66.0 and 16.5](../img/perf-fast-copy.svg)

*Notice that what is left on the slow disk is mostly the posting lists themselves.*

- **Requests moved:** with a fast copy on another device, 73% of a cold signator rule's slow-disk requests moved to the fast one; 79% for signature-base and 75% for Elastic. Counted with block-layer tracing on two loop devices.
- **Time:** with the copy on memory-backed storage, a cold `dump-rules` per rule fell from 13.6 to 8.0 ms for signator, 11.7 to 7.0 ms for signature-base and 12.2 to 9.6 ms for Elastic, measured in a cloud container (estimate). With both on the same physical disk there was no gain. A hard-disk model puts the gain at 2.65 to 3.59 times per segment (estimate).
- **Size:** 414 MB for a 600-file segment over 605.7 MB of files (0.68 GB per GB), falling to about 0.15 GB per GB for all 16,550 Malpedia files in one segment, because the directories stop growing once most grams are present.

## Python binding

At 300,000 candidates, `select_ids` returning packed ids instead of a list of Python integers cut peak memory from 10.79 MB to 2.40 MB, and mquery's candidate rows from 105.49 MB to 30.33 MB. `select_count` used 148 bytes. Measured in a cloud container (estimate).

## Related

- [What changed from 1.x](what-changed.md)
- [Query engine](../internals/query-engine.md)
- [Fast copy and I/O](../internals/fast-copy-and-io.md)
- [Build an index](../guides/build-an-index.md)
