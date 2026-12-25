# What changed from 1.x

This page compares ursadb 1.x, a C++ daemon, with the current Rust tool and library, and points to the measurements behind each difference.

!!! info "In short"
    - The daemon, its ZMQ command language and its `db.ursa` database are gone. One `ursadb` program and a Rust library build and query immutable segment files.
    - One index of exactly four neighbouring bytes replaces four index types. On the same 2,000 malware files it is a quarter smaller than a 1.x index, on the same 40,000 small files two thirds.
    - A build reads each file once and writes the segment once. 2.32 GB take 3.3 s on 4 virtual CPUs (estimate); 1.x ran at 6.0 MiB/s.

![Two panels with the same layout. Before: a client sent commands over ZMQ to the C++ daemon, which kept iterators in memory and read the 1.x database. Now: the CLI or the Python binding calls the Rust library in-process, which memory-maps immutable segments](../img/before-after-system.svg)

*Notice that nothing runs between queries any more: no daemon, no socket and no iterator state.*

## Before and now

| | 1.x | Now |
| --- | --- | --- |
| Shape | C++ daemon; clients send commands over ZMQ, such as `select into iterator` and `pop` | `ursadb` CLI and a Rust library; the Python binding queries in-process with the GIL released |
| On disk | a `db.ursa` database of datasets, four index types, a 128 MiB offset table per index type | one immutable file per segment, with a directory of about 20 MB to find rows and a checksum per page |
| Updates | `index` and `compact` commands change the database | a build writes a new segment; nothing is edited |
| Index size, same 2,000 malware files | 1.06 bytes per input byte, fully merged | 0.79 (estimate) |
| Index size, same 40,000 small files | 1.89 bytes per input byte, fully merged | 0.65 (estimate) |
| Candidates left by 50 rules, same 2,000 malware files | 339 | 76 |
| Time until ready to search, same 2,000 malware files | 56 s, 130 s until merged | 4.8 s (estimate) |
| Bytes written while building | 10 times the input | the segment once, about twice if it does not fit in memory |
| Build speed | 6.0 MiB/s on 56,355 benign files | 700 MB/s with 4 workers, 190 MB per CPU second, on 2,000 malware files (estimate) |
| Memory of a build | 5,276 MiB at its peak for 3.83 GiB | what `--memory-mib` says |

Rows that name the same files compare both versions on one machine. The others were measured on different files and machines, so read them as scale, not as an exact ratio. ursadb never scanned files with YARA, before or now; the caller does that on the candidates.

The commit that removed the C++ code deleted 61,981 lines. ursadb cannot read 1.x databases; build new segments from the original files.

The numbers and how they were measured are on [Performance](performance.md).

## Related

- [Performance](performance.md)
- [Architecture overview](architecture.md)
- [Why Rust replaced the C++ daemon](why-rust.md)
