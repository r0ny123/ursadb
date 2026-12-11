# What changed from 1.x

This page compares the old C++ daemon with the current tool and points to the measurements behind the comparison. It covers the runtime shape, the index format and the speed of the common operations.

![The before view shows a C++ daemon reached over ZMQ with libyara scanning inside it; the now view shows one CLI and library, immutable segments and a scan box in the caller](../img/before-after-system.svg)

Notice that the daemon, the ZMQ command channel and libyara disappear in the now view, while build and select move into one process and the scan moves to its caller.

Before, queries went to a C++ daemon over ZMQ as commands such as `select into iterator` and `pop`; libyara did the scanning in that daemon. Now one `ursadb` CLI and a Rust library do the work, the Python binding opens and queries segments in-process with the GIL released, and the YARA-X scan runs in the caller. The 1.x database used a 128 MiB footer per index type. A segment now is one immutable file with a 232-byte header: each section entry holds an id, a CRC32C, an offset and a length, and the magic is repeated at the end of the file. Removing the C++ code took one commit that touched 276 files, adding 3 lines and removing 61,979.

Adding files writes another segment; it does not edit an existing one. Callers therefore see successive immutable segment sets. There is no generation type or flag in ursadb: a caller such as mquery can pin a set of segment ids and treat it as a snapshot, but the store itself only knows segments.

| Area | Before | Now | Basis |
| --- | --- | --- | --- |
| Runtime and scan | C++ daemon reached over ZMQ; `select into iterator` and `pop` streamed ids; libyara scanned in the daemon | One `ursadb` CLI plus a Rust library; Python binding opens and queries in-process with the GIL released; YARA-X scan runs in the caller | Design change, not a benchmark |
| Build throughput | 653.9 s, 86 files/s and 6.00 MiB/s to index 56,355 benign files (3,921.6 MiB) with four index types; 38.4 GiB written for 3.83 GiB of input (10x write amplification) | 11.7-14.7 MB per CPU-second | Before: daemon task timing and /proc accounting. Now: measured in a cloud container (estimate) |
| Index size | About 1.42 B/B in the 1.x format; a 128 MiB footer per index type was 49% of a 7.26 GiB database | 0.82-0.86 B/B | Before: upstream measurement. Now: measured in a cloud container (estimate), at 1M SOREL files (1.898 TB raw) |
| Cold lookup | 200 queries over 7 datasets: p50 5.2 ms cold versus 2.4 ms warm, about 1.8 MiB read per query | 2.33x faster (CI 2.18-2.39) | Before: daemon timing. Now: measured in a cloud container (estimate), three Malpedia segments, paired runs on a pinned CPU |
| Warm signator query | Before the short-candidate probe: 9.21 s over 1,687 signator rules | 26.5% faster (6.77 s); p95 per rule 0.50 to 0.35 ms | Measured in a cloud container (estimate), paired interleaved runs on a pinned CPU, byte-identical output |

Every number in the table is expanded, with method and corpus, on [Performance](performance.md).

## Related

- [Performance](performance.md)
- [Architecture overview](architecture.md)
- [How the index narrows a search](narrowing.md)
