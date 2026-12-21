# CLI and Python binding

The command line tool and the Python binding are two front ends over the same engine. The command builds, compacts, copies, checks and queries segments; the Python binding only opens, verifies and queries them. This page lists every command with its flags and defaults, then the Python API and the errors each front end reports.

!!! info "In short"
    - Nine subcommands cover build, compact, fast copy, info, verify, dump postings, select, dump rules and bench.
    - Python exposes `open`, `select`, `select_ids`, `select_count` and a `Segment` with `verify` and `verify_checksums`, on Python 3.10 or newer.
    - The binding releases the GIL while it queries, verifies, and opens paths passed to a select call; `open()` itself holds it. Engine errors become `OSError` or `ValueError`; a wrong argument type is a `TypeError`.

## What it does and where it sits

The two front ends are the surface of [Architecture](../concepts/architecture.md): they call the same engine described in [Query engine](query-engine.md). Command syntax is normative in [CLI reference](../reference/cli.md).

![The ursadb overview picture: a manifest goes to ursadb build, which writes segments that ursadb compact can merge and ursadb select reads to return candidate ids for a YARA-X scan. Highlighted: the build, compact and select steps; build and compact are commands only, select is a command and a Python call](../img/where-cli-and-python.svg)

*Notice the thick border: that is the part this page covers.*

## Before and now

![Two panels with the same layout. Before: a client sent text commands over ZMQ to the always-running C++ daemon, which read the 1.x database and kept an iterator of results that the client popped. Now: the CLI or the Python binding calls the Rust library in-process, which memory-maps segment files and returns the candidate ids](../img/before-after-system.svg)

*Notice that the socket and the daemon are gone: both front ends call the library directly.*

| | 1.x | Now |
| --- | --- | --- |
| How callers talk to ursadb | a ZMQ command language to a running daemon | a command, or a Python module in the caller's process |
| Results | an iterator kept in the daemon, drained with `pop` | printed, or returned to the caller |

## How it works

Every subcommand follows the same conventions: success exits 0, an error prints `ursadb: MESSAGE` to standard error and exits 1, options may appear anywhere after the subcommand, and an argument of `-` for a JSON input means standard input.

| Command | Flags and defaults | Output |
| --- | --- | --- |
| `build SEGMENT MANIFEST` | `--partitions A..B[/STEP]` all, `--workers N` one per core at most 8, `--run-mib N` 128, `--fan-in N` 256 minimum 2, `--scratch DIR` segment directory, `--chunk-bytes N` off (1020 to 536,870,911, window 256), `--reference` off | `files`, `segment bytes`, `written bytes`, `peak scratch bytes`; chunked builds also `units` and `input bytes` |
| `compact SEGMENT INPUT...` | `--workers N` one per core at most 8, `--scratch DIR` segment directory | `files`, `segment bytes` |
| `fast-copy SEGMENT FAST_DIR` | none | `fast copy` path and size |
| `info SEGMENT` | `--fast-dir DIR` | version, capabilities, partitions, files, units, bytes, fast copy status, g4/w4/g3 sizes, section table |
| `verify SEGMENT` | `--fast-dir DIR` | nothing on success |
| `dump-postings SEGMENT g4|w4|g3 [GRAM_HEX]` | `--fast-dir DIR` | gram key, tab, ids separated by spaces |
| `select [--deadline-ms MS] IR_JSON SEGMENT...` | `--deadline-ms` none, `--fast-dir DIR` | `complete` true or false, then sorted candidate ids, one per line |
| `dump-rules [--deadline-ms MS] RULES_JSONL SEGMENT...` | `--deadline-ms` none per rule, `--fast-dir DIR` | JSON Lines of `{"ids": [...], "rule": ANY}` |
| `bench [--warmup N] [--iters N] [--deadline-ms MS] RULES_JSONL SEGMENT...` | `--warmup N` 1, `--iters N` 10, `--deadline-ms` none, `--fast-dir DIR` | one line with `rules`, `iters`, `samples`, p50, p95, p99, max in ms and `incomplete` |

`ursadb --help` prints usage and `ursadb --version` prints tool and format versions. The Python module is also named `ursadb` and needs Python 3.10 or newer. `open(path, fast_dir=...)` maps a segment and checks its header; it holds the GIL. `select`, `select_ids` and `select_count` take IR and an optional deadline; `select_ids` returns packed little-endian u64 bytes, and `select_count` requires unique catalog ids across segments. `Segment.verify` decodes the whole file and `Segment.verify_checksums` checks CRC32C only. A file that cannot be opened or read raises `OSError`. A damaged or unknown segment and a bad query raise `ValueError`. An argument of the wrong type, such as a segment list item that is neither a `Segment` nor a path, raises `TypeError`.

```mermaid
sequenceDiagram
    participant P as Python caller
    participant B as ursadb binding
    participant E as Query engine
    participant S as Mapped segment
    P->>B: open(path, fast_dir=...)
    B->>S: Map and check header
    P->>B: select_ids([segment], ir, deadline_ms=...)
    B->>E: Plan and run with GIL released
    E->>S: Read directory and postings
    S-->>E: Candidate ids
    E-->>B: ids and complete flag
    B-->>P: packed ids and complete flag
```

*Notice that a query leaves nothing behind in the binding; the GIL is released for the engine call.*

## Why it is faster

`select_ids` returns ids as packed bytes instead of a list of Python integers. At 300,000 candidates that cut peak memory from 10.79 MB to 2.40 MB, and mquery's candidate rows from 105.49 MB to 30.33 MB. `select_count` never maps catalog ids and used 148 bytes. Measured in a cloud container (estimate); see [Performance](../concepts/performance.md#python-binding).

## Configuration

Flags and defaults are in the command table above; the normative list is [CLI reference](../reference/cli.md) and hard limits are in [Limits](../reference/limits.md). The IR accepted by `select`, `dump-rules` and `bench` is in [Query IR reference](../reference/query.md).

## Design decisions and trade-offs

CLI output is tab-separated text except `dump-rules`, which is JSON Lines, so commands compose with shell tools. One error shape, `ursadb: MESSAGE` on standard error with status 1, keeps scripting simple. Python keeps the same engine but maps engine failures to `OSError` and `ValueError` so callers can handle them without parsing text. `select_ids` returns packed bytes to keep memory low; `select_count` drops the ids entirely when only a count is needed.

## Edge cases and failure modes

- Broken pipe: a reader that stops early, such as `head`, ends the command quietly with status 0.
- Deadline incomplete: `select` prints `complete false` and ids may be missing matches; `dump-rules` stops with `ursadb: rule ... exceeded deadline`.
- Bad IR: an unknown node or value is refused with `invalid query: unsupported IR node ...`, truncated to 200 characters, and maps to `ValueError` in Python.
- Wrong arguments: usage text is printed to standard error with status 1. Any argument that starts with `--` is read as an option, so a path cannot.

## Related

- [CLI reference](../reference/cli.md)
- [Query IR reference](../reference/query.md)
- [Query engine](query-engine.md)
- [Performance](../concepts/performance.md)
