# CLI and Python binding

The command line tool and the Python binding are two front ends over the same query engine and segment writer. This page lists every command with its flags and defaults, then the streamed Python API and the errors each front end reports.

**In short**

- Nine subcommands cover build, compact, fast copy, info, verify, dump postings, select, dump rules and bench.
- Python exposes `open`, `select`, `select_ids`, `select_count` and a `Segment` with `verify` and `verify_checksums`, on Python 3.10 or newer.
- Both release the GIL while opening and querying; Python errors map to `OSError` and `ValueError`.

## What it does and where it sits

The two front ends are the surface of [Architecture](../concepts/architecture.md): they call the same engine described in [Query engine](query-engine.md). Command syntax is normative in [CLI reference](../reference/cli.md).

## Before and now

Before, callers spoke a ZMQ command language to a daemon that held live iterators and copied its snapshot per request. Now callers invoke a local command or import a module, and both work in process.

```mermaid
flowchart TB
    A[Client] --> B[ZMQ command language]
    B --> C[Daemon snapshot copy]
    C --> D[Live iterator table]
```

```mermaid
flowchart TB
    A[CLI or Python] --> B[Subcommand or binding call]
    B --> C[Same query engine]
    C --> D[Immutable segments]
```

*Caption: both diagrams reach stored segments. The before half goes through a protocol and a copied snapshot; the now half calls the engine directly.*

Legend: solid boxes are compute, hatched boxes are stored data, dashed boxes are gates. The before half shows the removed daemon.

| What changed | Why it matters | Evidence |
| --- | --- | --- |
| Protocol replaced by CLI and module | No wire format or long lived server to manage | One commit changed 276 files, adding 3 lines and removing 61,979 (commit diff over the source tree in the local checkout) |
| Streamed Python results replaced materialised rows | Peak memory falls for large candidate sets | 300k candidates: `select` peak 10.79 MB to 2.40 MB, rows 105.49 MB to 30.33 MB (cloud container estimate) |
| Count only path added | A count needs no id mapping | `select_count` used 148 bytes and 2.6 ms at 300k candidates (cloud container estimate) |
| Commands that wait forever removed | Every call has a bounded output | `select`, `dump-rules` and `bench` take `--deadline-ms`; an expiry gives `complete=false` |

Methods and raw series are in [Performance](../concepts/performance.md). Cloud numbers use 300k candidates, measured in a cloud container (estimate) on 4 shared vCPU Xeon 2.30 GHz, 15-15.7 GiB RAM, virtio/SSD-like disk. The line count is a commit diff over the source tree in the local checkout.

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

`ursadb --help` prints usage and `ursadb --version` prints tool and format versions. The module and binary are both named `ursadb` and need Python 3.10 or newer. `open(path, fast_dir=...)` maps a segment with the GIL released. `select`, `select_ids` and `select_count` take IR and an optional deadline; `select_ids` returns packed little endian u64 bytes, and `select_count` requires unique catalog ids across segments. `Segment.verify` decodes the whole file and `Segment.verify_checksums` checks CRC32C only. Mapping errors become `OSError` and bad IR or arguments become `ValueError`.

```mermaid
sequenceDiagram
    participant P as Python caller
    participant B as ursadb binding
    participant E as Query engine
    participant S as Mapped segment
    P->>B: open(path, fast_dir=...)
    B->>S: Map and check header
    P->>B: select(ir, deadline_ms=...)
    B->>E: Plan and run with GIL released
    E->>S: Read directory and postings
    S-->>E: Candidate ids
    E-->>B: ids and complete flag
    B-->>P: Rows or packed ids
```

*Caption: the binding holds no daemon state; the GIL is released for the engine call.*

## Why it is faster

The streamed Python API keeps results small. Over 300k candidates, `select` peak memory fell from 10.79 MB to 2.40 MB and wall time from 0.01251 s to 0.00887 s; `candidate_rows` fell from 105.49 MB to 30.33 MB and from 0.19569 s to 0.12744 s, measured in a cloud container (estimate) ([Performance](../concepts/performance.md)). `select_count` at 300k candidates used 148 bytes and 2.6 ms in the same cloud container (estimate), because it never maps catalog ids ([Performance](../concepts/performance.md)). Keeping the query in process also removes the per request snapshot copy of the old daemon ([Performance](../concepts/performance.md)).

## Configuration

Flags and defaults are in the command table above; the normative list is [CLI reference](../reference/cli.md) and hard limits are in [Limits](../reference/limits.md). The IR accepted by `select`, `dump-rules` and `bench` is in [Query IR reference](../reference/query.md).

## Design decisions and trade-offs

CLI output is tab separated text except `dump-rules`, which is JSON Lines, so commands compose with shell tools. One error shape, `ursadb: MESSAGE` on standard error with status 1, keeps scripting simple. Python keeps the same engine but maps failures to `OSError` and `ValueError` so callers can handle them without parsing text. Streaming lowers peak memory at the cost of an iterator the caller must drain; `select_count` drops the ids entirely when only a count is needed.

## Edge cases and failure modes

- Broken pipe: a downstream reader that closes early stops the CLI while it writes to standard output; the command exits non zero.
- Deadline incomplete: `select` prints `complete false` and ids may be missing matches; `dump-rules` stops with `ursadb: rule ... exceeded deadline`.
- Bad IR: an unknown node or value is refused with `invalid query: unsupported IR node ...`, truncated to 200 characters, and maps to `ValueError` in Python.
- Wrong arguments: usage text is printed to standard error with status 1; a path cannot start with `--`.

## Related

- [CLI reference](../reference/cli.md)
- [Query IR reference](../reference/query.md)
- [Query engine](query-engine.md)
- [Performance](../concepts/performance.md)
