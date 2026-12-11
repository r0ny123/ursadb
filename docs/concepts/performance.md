# Performance

This page collects the measurements behind the claims on the other concept pages. It states what was measured, on which corpus or rule set, on which box and with which method, and labels cloud numbers as estimates.

## How we measure

A cloud container means 4 shared vCPU Xeon at 2.30 GHz, 15-15.7 GiB RAM and a virtio, SSD-like disk. Every number derived from that box is labeled measured in a cloud container (estimate). Before means the removed C++ 1.x daemon (1.5.3), its ZMQ command language, libyara and the 1.x index database. Where two measurements of the same thing exist, the later one wins.

Before numbers for build and query came from daemon task timing and /proc accounting. Current build numbers come from CPU-second and wall-clock accounting. Query numbers use the median of a small number of runs, usually three, and paired interleaved A/B runs on a pinned CPU, so a change in machine load does not decide the result. Cold numbers evict the page cache before each run. Fast-copy numbers come from the test box and from slow-disk and HDD models. Output is compared byte for byte where a change claims to preserve results.

## Build speed

![A horizontal bar chart of build speed: the old daemon build time and write amplification on the left, the current megabytes per CPU-second on the right](../img/perf-build-speed.svg)

Notice the gap between the old daemon build time and the current per-CPU-second rate; write amplification falls with it.

Before, a build of 56,355 benign files (3,921.6 MiB) with four index types took 653.9 s, 86 files/s and 6.00 MiB/s, peaked at 5,276 MiB RSS and wrote 38.4 GiB for 3.83 GiB of input (10x write amplification). A 7,000-file set took 53.3 s at 7.85 MiB/s. Method: daemon task timing and /proc accounting. The profile put radix `countsort` at 60.76% self time, and the 128 MiB uint64 footer per index type cost 537 MB per dataset and 49% of a 7.26 GiB database.

Now, a one-shot 800-file build on 1.31 GB of input, measured in a cloud container (estimate), ran at 6.3 MB per CPU-second and 15 MB/s wall on 4 vCPU, using 206 CPU-s and 87 s wall, with 1,030 MiB peak RSS, 1.94x output write amplification and 2.79x input. Later changes raised the rate to 11.7-14.7 MB per CPU-second.

A paired test on 1,102 Malpedia files (2,001.6 MB) measured a 1.276x speedup (CI 1.266-1.367) with byte-identical output, as CPU-s/MB fell from 0.09903 to 0.07556. A later paired test on 405 MB measured 1.178x (CI 1.095-1.219), CPU-s/MB from 0.0754 to 0.0646, cutting a 35 TB in 3 days estimate from 10.2 to 8.7 cores. Both are measured in a cloud container (estimate), with paired interleaved runs on a pinned CPU.

Merging and checking segments also got cheaper. Before, compaction of 20 datasets into one on 14k files took 47.6 s and shrank 11.35 GB to 1.18 GB, much of it walking 2^24 footer slots; the 56k-file case took 27.5 s and peaked at 9.97 GB RSS. On the test box now, one thread writes about 52 MB/s of segment output and verifies at about 72 MB/s, while SHA-256 runs at 1.5 GB/s. An 8M-file merge across one real segment and seven id-shifted copies took 79 s wall, 76 CPU-s and 505 MiB RSS. `ursadb verify` rebuilds every posting list and directory; `verify_checksums` only checks CRC32C at about 55 MB/s per core. Adding a header, layout and CRC check before publish cut that check from 8.5 s to 0.18 s.

## Index size

![A horizontal bar chart of bytes per corpus byte, with the 1.x format higher and the current format lower at large scale](../img/perf-size.svg)

Notice that the current index stays below one byte per corpus byte at large scale, while the 1.x format was higher.

Measured in a cloud container (estimate), the index is 0.82-0.86 bytes per corpus byte at 1M SOREL files (1.898 TB raw) and 1.19 at 3,900 files. Before, the 1.x format was about 1.42 B/B. The 128 MiB footer per index type was 537 MB per dataset and 49% of a 7.26 GiB database.

## Query latency

![A horizontal bar chart of query latency percentiles, with the before p95 and p99 much longer than the current warm signator percentiles](../img/perf-query-latency.svg)

Notice the long tail in the before p95 and p99, and how the current warm signator numbers keep p95 in single digits.

Before, 5,214 queries over 7 warm datasets, median of 3, gave p50 2.54 ms, p95 31.39 ms and p99 45.58 ms; one compacted dataset gave p50 0.97 ms and p95 25.5 ms. Of those, 269 match-everything rules produced 97.6% of candidates and 4,460 queries had zero candidates. Live iterators were expensive: at 10k live iterators, ping took 26.1 ms (0.23 ms at zero), `select into iterator` 70.9 ms (2.69 ms at zero), and `pop 50` 69 ms for 677 files/s (0.53 ms for 69,220 files/s at zero). The profile put the per-request snapshot deep copy at 45.6% and saving the database at 13.6%. Method: daemon timing and /proc accounting.

Now, on the Malpedia signator set of 1,687 rules over one dataset, warm, using `select into iterator` plus a drain and the median of 3, p50 is 2.62 ms, p95 6.06 ms and p99 10.3 ms. There were 11,764 candidate pairs in total, p50 6 per rule, p95 13, max 490, and 102 rules with none. Method: end-to-end client timing on a 4-vCPU host.

A short-candidate probe in the Elias-Fano posting lists cut the warm signator query from 9.21 s to 6.77 s (26.5% faster), signature-base from 25.7 s to 22.0 s (14.5%) and Elastic from 5.48 s to 4.49 s (18%), with p95 per rule falling from 0.50 ms to 0.35 ms. Cold lookups were unchanged and output was byte-identical on all rules. Measured in a cloud container (estimate), paired interleaved runs on a pinned CPU.

Query CPU is only 1-5% of a whole mquery hunt. Inside the select-to-scan slice it is 66% warm and 56% cold for Malpedia signator, 93% for SOREL signator, 19% for Malpedia Elastic and under 5% for signature-base. Most hunts have no candidates.

## Cold lookup and page cache

![A horizontal bar chart of cold lookup latency and bytes read per rule, with the random-access hint bars much lower than the sequential bars](../img/perf-cold-lookup.svg)

Notice how marking gram sections random-access cuts bytes read per rule, while sizes and file ids stay sequential.

Before, 200 queries over 7 datasets gave p50 5.2 ms cold versus 2.4 ms warm, with about 1.8 MiB read per query versus 0.7 MiB on one dataset.

Measured in a cloud container (estimate), a cold signator lookup fell from p50/p95 33.8/79.2 ms to 14.4/36.1 ms by marking gram sections MADV_RANDOM while keeping the size and file-id sections sequential. Bytes read per rule fell from 25.4 MiB to 1.36 MiB. Under a 1,124 MiB cgroup, a 23,429-rule cold pass fell from 41.6 s to 18.5 s and read 16.3 GiB instead of 0.82 GiB. Warm lookups stayed at about 0.033 ms p50. The trade-off: when the whole index fits in memory, a cold bulk pass slowed from 11.4 s to 18.0 s.

Another change, resolving directory entries before reading posting tags plus batched prefetch, made one cold signator lookup 2.33x faster (CI 2.18-2.39) across three Malpedia segments; warm was 1.03x and index size was unchanged at 2,986,602,662 bytes. A later figure with a deadline is 2.41x (CI 2.29-2.59), and cold block input fell 12.3%. Measured in a cloud container (estimate), paired interleaved runs on a pinned CPU.

Page-cache hints never change results. MADV_WILLNEED in 128 KiB pieces helps sequential work, MADV_DONTNEED releases 16 MiB chunks, and MADV_RANDOM is used on gram directories and postings. Before the hints, one page fault pulled in 128 KiB to use 4-8 KiB, and a cold rule read 25 MiB to need 1.4 MiB.

## Fast copy

![A horizontal bar chart of requests to the slow disk per rule before and after a fast copy, with the after bars much lower across three rule sets](../img/perf-fast-copy.svg)

Notice that the copy leaves out postings, so the slow disk sees far fewer requests per rule.

A fast copy is the segment header plus every section except postings, written to `<segment>.fast` in the fast directory. A query uses it only when the header is byte-identical and the length is right; otherwise it reads the segment. `verify` checks both. Measured on the test box, a fast copy is 414.0 MB for a 605.7 MB segment (0.68 GB/GB), and the g4 directory is 398.5 MB for 328.5 M distinct grams; the upper bound is about 5-6 GB of g4 directory per segment plus 48 bytes per file (estimate).

Slow-disk requests per rule for signator fell from 150.5 to 40.5 (73% moved off the slow disk), signature-base from 129.8 to 26.7 (79%) and Elastic from 66.0 to 16.5 (75%). Cold `dump-rules`, measured in a cloud container (estimate), went from 13.6 ms to 8.0 ms for signator (1.7x), from 11.7 ms to 7.0 ms for signature-base (1.67x) and from 12.2 ms to 9.6 ms for Elastic (1.27x). On the same virtio device the copy gave no gain, as expected. On an HDD model (estimate), signator went from 0.855 s to 0.322 s per segment (2.65x) and signature-base from 0.606 s to 0.169 s (3.59x).

## Python streaming

The maturin module and binary are both named `ursadb` and require Python 3.10 or newer. The API exposes `open`, `select`, `select_ids`, `select_count` and `Segment` with `verify` and `verify_checksums`. Opening and querying release the GIL, and `select_ids` returns packed little-endian u64 bytes.

Measured in a cloud container (estimate), at 300k candidates the streaming API cut `select` peak memory from 10.79 MB to 2.40 MB and wall time from 0.01251 s to 0.00887 s. `candidate_rows` went from 105.49 MB to 30.33 MB and from 0.19569 s to 0.12744 s. `select_count` used 148 bytes and 2.6 ms at 300k candidates; it requires unique catalog ids across segments.

## Related

- [What changed from 1.x](what-changed.md)
- [Architecture overview](architecture.md)
- [Build and update an index](../guides/build-an-index.md)
- [Query IR](../reference/query.md)
