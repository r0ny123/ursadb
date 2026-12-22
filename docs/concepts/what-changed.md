# What changed from 1.x

This page compares ursadb 1.x, a C++ daemon, with the current Rust tool and library, and points to the measurements behind each difference.

!!! info "In short"
    - The daemon, its ZMQ command language and its `db.ursa` database are gone. One `ursadb` program and a Rust library build and query immutable segment files.
    - The index takes 1.19 bytes per corpus byte at 3,900 files and an estimated 0.82 to 0.86 at a million files, against about 1.42 for 1.x.
    - Building writes about 2.8 times its input to disk on an 800-file build (estimate), against 10 times for 1.x.

![Two panels with the same layout. Before: a client sent commands over ZMQ to the C++ daemon, which kept iterators in memory and read the 1.x database. Now: the CLI or the Python binding calls the Rust library in-process, which memory-maps immutable segments](../img/before-after-system.svg)

*Notice that nothing runs between queries any more: no daemon, no socket and no iterator state.*

## Before and now

| | 1.x | Now |
| --- | --- | --- |
| Shape | C++ daemon; clients send commands over ZMQ, such as `select into iterator` and `pop` | `ursadb` CLI and a Rust library; the Python binding queries in-process with the GIL released |
| On disk | a `db.ursa` database of datasets, four index types, a 128 MiB offset table per index type | one immutable file per segment, a 232-byte header (for the usual 8 sections) with a CRC32C per section |
| Updates | `index` and `compact` commands change the database | a build writes a new segment; nothing is edited |
| Index size | about 1.42 bytes per corpus byte | 1.19 at 3,900 files; 0.82 to 0.86 at 1M files (estimate) |
| Bytes written while building | 10 times the input | 2.8 times the input, 1.9 times the segment, on an 800-file build (estimate) |
| Build CPU | 6.0 MiB/s per task on 56,355 benign files | 11.7 to 14.7 MB per CPU second (estimate) |

The two build rates use different units and corpora, so read them as roughly two times, not as an exact ratio. ursadb never scanned files with YARA, before or now; the caller does that on the candidates.

The commit that removed the C++ code deleted 61,981 lines. ursadb cannot read 1.x databases; build new segments from the original files.

The numbers, how they were measured and what else changed within the new design are on [Performance](performance.md).

## Related

- [Performance](performance.md)
- [Architecture overview](architecture.md)
- [Why Rust replaced the C++ daemon](why-rust.md)
