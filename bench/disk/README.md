# Disk and sweep benchmark

Run this on Linux with Python 3.11 or later. Point `--directory` at the filesystem to measure. The benchmark checks free space, writes and syncs a temporary file with random data, and removes it on exit, including on SIGINT and SIGTERM. It defaults to 1 GiB and allows up to 2 GiB. Disk-only runs use the Python standard library. The JSON output path must be new or a regular file. Symlinks and special files are refused.

```sh
python3 bench/disk/benchmark.py \
  --directory /path/to/scratch --sorel-sizes /path/to/sorel_keys.txt.gz \
  --output disk-benchmark.json
```

Omit `--sorel-sizes` to skip sparse fetch. The gzip input has one `SHA-256<TAB>size-in-bytes` row per file. The benchmark samples rows uniformly without replacement and lays out disjoint ranges at random offsets in the scratch file. Sparse fetch reads exactly the sampled byte lengths. If a sample does not fit, lower `--sparse-count` or increase `--size-mib`.

The direct workloads use aligned `preadv` calls for sequential 1 MiB blocks at queue depth 1, random 4 KiB blocks at queue depths 1 and 32, and posting reads of 4, 16 and 64 KiB at queue depth 1. The two random 4 KiB passes use the same offsets for comparison. The 4 KiB posting workload samples separate blocks. Each worker issues one synchronous request at a time. `mean_in_flight` divides the sum of request durations by pass wall time. Request durations include time spent waiting for Python to resume the worker after the syscall.

Before each buffered pass, the benchmark advises Linux to evict only the synced scratch file from the page cache. Direct I/O bypasses the filesystem page cache. Device and hypervisor caches can still affect both modes.

To add a sweep, install `yara-x` and `backports.zstd` and pass `--rules pack.yarc --sweep-files files.txt`. Use a trusted pack compiled with the installed YARA-X version. The manifest lists raw input paths, one per line, relative to the manifest or absolute. The benchmark compresses each file with Zstandard level 3 before timing and keeps the compressed set in memory. Choose a file set that fits in RAM. One untimed pass warms the scanner and records the total rule matches across files. The timed loop uses one scanner on one logical CPU and includes decode and scan. The report gives both CPU and wall seconds and uses raw bytes for throughput.

The JSON records all three passes, their medians and `(max − min) / median` spreads. Each metric's median is taken independently. The text summary flags figures with spreads over 10%. Throughput uses decimal MB/s and latency uses microseconds. The JSON also records the scratch filesystem, mount source and device major and minor numbers, and the kernel block-device name when available.

To estimate segments per disk, supply `--target-ms`, the query's distinct `--grams-per-query`, and one or more `--posting-list COUNT:BYTES` entries for the lists touched in a representative segment. The list count can be lower than the gram count when grams have no posting list. For example, `--target-ms 500 --grams-per-query 12 --posting-list 8:1200 --posting-list 4:20000` models eight 1,200-byte lists and four 20,000-byte lists.

The estimate splits each list into 64 KiB requests and rounds any remainder up to a measured size of 4, 16 or 64 KiB. For each request it adds a latency term and a transfer term. Transfer time uses the direct sequential rate. The latency term is the measured posting p50 with that transfer time subtracted, floored at zero. The segment count rounds down after dividing the budget by the total cost. The model assumes serial posting I/O and a resident directory. Query CPU, candidate fetch, scan and disk capacity are outside the estimate.
