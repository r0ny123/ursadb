# ursadb command line

This page lists every `ursadb` subcommand, its arguments and options, and what it prints.

!!! info "In short"
    - `build` and `compact` write segments; `fast-copy` writes a fast copy; `info` and `verify` inspect one.
    - `select`, `dump-rules` and `bench` run queries. `select` prints whether the query finished, then the candidate catalog ids.
    - Exit status is 0 on success and 1 on any error, with the message on standard error.

```text
ursadb build SEGMENT MANIFEST [OPTION...]
ursadb compact SEGMENT INPUT... [--workers N] [--scratch DIR]
ursadb fast-copy SEGMENT FAST_DIR
ursadb info SEGMENT [--fast-dir FAST_DIR]
ursadb verify SEGMENT [--fast-dir FAST_DIR]
ursadb select [--deadline-ms MS] [--fast-dir FAST_DIR] IR_JSON SEGMENT...
ursadb dump-rules [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
ursadb bench [--warmup N] [--iters N] [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
ursadb help | --help | --version
```

## Conventions

- On success `ursadb` exits with status 0. On any error it prints `ursadb: MESSAGE` to standard error and exits with status 1. Wrong arguments print the usage text the same way.
- `ursadb --help` (or `-h`, or `ursadb help`) prints the usage text and `ursadb --version` (or `-V`) prints the tool and segment format versions, both with status 0. `ursadb` with no arguments, or with arguments it does not understand, prints the usage text and exits with status 1. Subcommands have no help of their own.
- Every subcommand takes its options anywhere after the subcommand, before or after the paths. Every argument that starts with `--` is read as an option, so a path cannot start with `--`.
- `--fast-dir FAST_DIR` makes a command that reads segments take everything but the rows and tiles from each segment's [fast copy](#ursadb-fast-copy) in `FAST_DIR`. A copy that is missing, outdated or unreadable is ignored, and those reads go to the segment.
- An `IR_JSON` or `RULES_JSONL` of `-` is read from standard input.
- Output is tab-separated text, except `dump-rules`, which prints JSON Lines.

## ursadb build

```text
ursadb build SEGMENT MANIFEST [OPTION...]
```

Builds a new segment at `SEGMENT` from the files listed in `MANIFEST`. Fails if `SEGMENT` exists. The segment is synced to disk before it appears at `SEGMENT`, but not read back; [`ursadb verify`](#ursadb-verify) does that. An interrupted build carries on when the same command is run again. Running a finished build again succeeds without writing anything, as long as `SEGMENT` was made from exactly these files with the same options and its checksums hold. See [Build and update an index](../guides/build-an-index.md).

`MANIFEST` has one line per file: `CATALOG_ID<tab>PATH`, `CATALOG_ID:zstd<tab>PATH` for a sample stored as checksummed zstd frames, which is indexed as the bytes they hold, or `CATALOG_ID:zstd@OFFSET+LENGTH<tab>PATH` for such frames at that byte range of a pack file. `CATALOG_ID` is an unsigned 64-bit integer. A line without a tab, a blank line included, fails with `ursadb: manifest line without a tab`.

| Option | Default | Meaning |
| --- | --- | --- |
| `--workers N` | one per core, at most 8 | Threads. With one, the same files give the same bytes every time on the same processor; with more, the order inside rows varies. |
| `--memory-mib N` | 4096 | MiB of memory to work in. What does not fit is built in pieces, which are then merged. The least it can work in is about 45 MiB per worker and 64 MiB. |
| `--scratch DIR` | the directory of `SEGMENT` | Where the build makes its working directory, `s2-build-NAME`. Created if missing. Must be on the filesystem of `SEGMENT`. |
| `--chunk-bytes N` | off | Index content-defined chunks of about `N` bytes, each distinct one once (once per piece, if the build needs pieces), so that a query can ask for bytes within 256 bytes of one another. `N` is at least 1020. See [chunked segments](../guides/chunked-segments.md). |

Output:

| Line | Meaning |
| --- | --- |
| `files` | Files in the manifest. |
| `segment bytes` | Size of the finished segment. |
| `pieces` | How many pieces the build was made of because of `--memory-mib`, 0 for a build in one go, and their bytes. |
| `units` | Chunked builds only: unit count, chunk lengths and window. |
| `input bytes` | Chunked builds only: bytes of all files, bytes of the distinct chunks, and their ratio. |

## ursadb compact

```text
ursadb compact SEGMENT INPUT... [--workers N] [--scratch DIR]
```

Merges the `INPUT` segments into a new segment at `SEGMENT`. Either none of them is chunked, or all are, with the same chunk lengths. What is read of them is checked against its checksums; `ursadb verify` checks one in full. As for a build, the result is synced but not read back. An interrupted compaction starts over when the command is run again. See [Compact segments](../guides/compact-segments.md).

| Option | Default | Meaning |
| --- | --- | --- |
| `--workers N` | one per core, at most 8 | Threads. |
| `--scratch DIR` | the directory of `SEGMENT` | An existing directory on the filesystem of `SEGMENT` to work in. |

Output: `files`, the number of files in the result, and `segment bytes`, its size.

## ursadb fast-copy

```text
ursadb fast-copy SEGMENT FAST_DIR
```

Writes `FAST_DIR/NAME.fast` (`FAST_DIR` must exist), where `NAME` is the segment's file name: a copy of every section of the segment except its rows and tiles. Every lookup reads some of those sections, so the copy can live on a small, fast disk (an NVMe) while the segments stay on hard disks. Commands read it when given `--fast-dir FAST_DIR`. Run it again after a segment is replaced; an outdated copy is ignored, not used.

The copy of a large segment is 20 MB, 16 bytes for each row of 128 entries or more, 16 bytes per file, and 1 byte per KiB of the segment: 30.0 MB for a segment of 1.77 GB with 2,000 files, 22.2 MB for one of 0.37 GB with 40,000. In a chunked segment it also holds the units.

Output: `fast copy`, the path of the copy and its size in bytes.

## ursadb info

```text
ursadb info SEGMENT [--fast-dir FAST_DIR]
```

Opens the segment, checks its header, and prints, one per line:

| Line | Meaning |
| --- | --- |
| `version` | Format version: 3. |
| `digest` | SHA-256 that stands for the whole content of the segment. |
| `files` | Number of files. |
| `packed tiles` | Stretches of up to 8 MiB of files that look random. |
| `entries` | Entries in all rows. |
| `units`, `input bytes` | Chunked segments only, as printed by `ursadb build`. |
| `bytes` | Size of the segment file. |
| `fast copy` | `in use` when `--fast-dir` found a current copy, otherwise `none`. |
| `section` table | For each section: name, offset and length in bytes. See [Segment file format](segment-format.md#sections). |

## ursadb verify

```text
ursadb verify SEGMENT [--fast-dir FAST_DIR]
```

Reads the whole segment, checks every page against its checksum and that everything in it points to where it may. A fast copy in use is checked too. Prints nothing on success. See [Verify a segment](../guides/verify-a-segment.md).

## ursadb select

```text
ursadb select [--deadline-ms MS] [--fast-dir FAST_DIR] IR_JSON SEGMENT...
```

Evaluates the query in the file `IR_JSON` (see [Query IR](query.md)) over the segments and prints:

```text
complete	true
ID
ID
...
```

The first line is `complete`, a tab, and `true`, or `false` if the deadline ran out first, in which case the ids may be missing matches. Then the candidate catalog ids, sorted, each once, one per line.

| Option | Default | Meaning |
| --- | --- | --- |
| `--deadline-ms MS` | none | Stop after `MS` milliseconds. |

## ursadb dump-rules

```text
ursadb dump-rules [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
```

`RULES_JSONL` has one JSON object per line, `{"rule": ANY, "ir": IR}`; blank lines are skipped. For each line, prints `{"ids": [...], "rule": ANY}`, with the candidate catalog ids of `IR` and `rule` copied unchanged.

| Option | Default | Meaning |
| --- | --- | --- |
| `--deadline-ms MS` | none | Deadline for each rule. A rule that runs out of time stops the command with `ursadb: rule ... exceeded deadline`. |

## ursadb bench

```text
ursadb bench [--warmup N] [--iters N] [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
```

Runs every rule of `RULES_JSONL` (same format as `dump-rules`) `--warmup` times untimed, then `--iters` times timed, and prints one line:

```text
rules=2	iters=10	samples=20	p50_ms=0.003	p95_ms=0.016	p99_ms=0.016	max_ms=0.018	incomplete=0
```

`samples` is rules times iterations. The percentiles are over all samples, in milliseconds. `incomplete` counts samples that hit the deadline.

| Option | Default | Meaning |
| --- | --- | --- |
| `--warmup N` | 1 | Untimed rounds over all rules. |
| `--iters N` | 10 | Timed rounds over all rules, at least 1. |
| `--deadline-ms MS` | none | Deadline for each query. |

## Related

- [CLI and Python binding](../internals/cli-and-python.md)
- [Query IR](query.md)
- [Limits](limits.md)
