# ursadb command line

This page lists every `ursadb` subcommand, its arguments and options, and what it prints.

!!! info "In short"
    - `build` and `compact` write segments; `fast-copy` writes a fast copy; `info`, `verify` and `dump-postings` inspect one.
    - `select`, `dump-rules` and `bench` run queries. `select` prints whether the query finished, then the candidate catalog ids.
    - Exit status is 0 on success and 1 on any error, with the message on standard error.

```text
ursadb build SEGMENT MANIFEST [OPTION...]
ursadb compact SEGMENT INPUT... [--workers N] [--scratch DIR]
ursadb fast-copy SEGMENT FAST_DIR
ursadb info SEGMENT [--fast-dir FAST_DIR]
ursadb verify SEGMENT [--fast-dir FAST_DIR]
ursadb dump-postings SEGMENT g4|w4|g3 [GRAM_HEX] [--fast-dir FAST_DIR]
ursadb select [--deadline-ms MS] [--fast-dir FAST_DIR] IR_JSON SEGMENT...
ursadb dump-rules [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
ursadb bench [--warmup N] [--iters N] [--deadline-ms MS] [--fast-dir FAST_DIR] RULES_JSONL SEGMENT...
ursadb help | --help | --version
```

## Conventions

- On success `ursadb` exits with status 0. On any error it prints `ursadb: MESSAGE` to standard error and exits with status 1. Wrong arguments print the usage text the same way.
- `ursadb --help` (or `-h`, or `ursadb help`) prints the usage text and `ursadb --version` (or `-V`) prints the tool and segment format versions, both with status 0. `ursadb` with no arguments, or with arguments it does not understand, prints the usage text and exits with status 1. Subcommands have no help of their own.
- Every subcommand takes its options anywhere after the subcommand, before or after the paths. Every argument that starts with `--` is read as an option, so a path cannot start with `--`.
- `--fast-dir FAST_DIR` makes a command that reads segments take everything but the posting lists from each segment's [fast copy](#ursadb-fast-copy) in `FAST_DIR`. A copy that is missing, outdated or unreadable is ignored, and those reads go to the segment.
- An `IR_JSON` or `RULES_JSONL` of `-` is read from standard input.
- Output is tab-separated text, except `dump-rules`, which prints JSON Lines.

## ursadb build

```text
ursadb build SEGMENT MANIFEST [OPTION...]
```

Builds a new segment at `SEGMENT` from the files listed in `MANIFEST`. Fails if `SEGMENT` exists. An interrupted build carries on when the same command is run again. Running a finished build again succeeds without writing anything, as long as `SEGMENT` holds exactly these files and passes `ursadb verify`. See [Build and update an index](../guides/build-an-index.md).

`MANIFEST` has one line per file: `CATALOG_ID<tab>PATH`, `CATALOG_ID:zstd<tab>PATH` for a sample stored as checksummed zstd frames, which is indexed as the bytes they hold, or `CATALOG_ID:zstd@OFFSET+LENGTH<tab>PATH` for such frames at that byte range of a pack file. `CATALOG_ID` is an unsigned 64-bit integer. A line without a tab, a blank line included, fails with `ursadb: manifest line without a tab`.

| Option | Default | Meaning |
| --- | --- | --- |
| `--partitions A..B[/STEP]` | all | Index only partitions `A`, `A+STEP`, ... below `B` of the 4096 gram partitions. Makes a partial segment, for measurement only. |
| `--workers N` | one per core, at most 8 | Scanning and merging threads. |
| `--run-mib N` | 128 | MiB of pairs a worker sorts at once. Peak memory can reach about twice this on skewed input. |
| `--fan-in N` | 256 | Runs merged at once, at least 2. A resumed build must use the value it started with. |
| `--scratch DIR` | the directory of `SEGMENT` | Where the build makes its working directory, `s2-build-NAME`. Created if missing. Must be on the filesystem of `SEGMENT`. |
| `--chunk-bytes N` | off | Index content-defined chunks of about `N` bytes, each distinct one once, so that a query can ask for grams within 256 bytes of one another. `N` is at least 1020. See [chunked segments](../guides/chunked-segments.md). |
| `--reference` | off | Use the single-threaded in-memory reference builder. It does not resume and prints nothing. |

Output, unless `--reference`:

| Line | Meaning |
| --- | --- |
| `files` | Files in the manifest. |
| `segment bytes` | Size of the finished segment. |
| `written bytes` | All bytes the build wrote, as a multiple of the segment, then split into runs spilled by workers (and the file table), runs written by merge passes, and the output. The output counts directories and the size column twice: they are spooled first and copied into place. |
| `peak scratch bytes` | Most disk in use at once, the unpublished segment included, and as a multiple of the segment. |
| `units` | Chunked builds only: unit count, chunk lengths and window. |
| `input bytes` | Chunked builds only: bytes of all files, bytes of the distinct chunks, and their ratio. |

## ursadb compact

```text
ursadb compact SEGMENT INPUT... [--workers N] [--scratch DIR]
```

Merges the `INPUT` segments into a new segment at `SEGMENT`, their files in the order given. The inputs must agree in capabilities and partitions. If chunked, they must also agree in chunk lengths and proximity window. They are taken as they are; `ursadb verify` checks one in full. An interrupted compaction starts over when the command is run again. See [Compact segments](../guides/compact-segments.md).

| Option | Default | Meaning |
| --- | --- | --- |
| `--workers N` | one per core, at most 8 | Threads that merge gram partitions in parallel, each with a buffer of about 128 MiB. The result is byte-identical for any value. |
| `--scratch DIR` | the directory of `SEGMENT` | An existing directory on the filesystem of `SEGMENT` to work in. |

Output: `files`, the number of files in the result, and `segment bytes`, its size.

## ursadb fast-copy

```text
ursadb fast-copy SEGMENT FAST_DIR
```

Writes `FAST_DIR/NAME.fast`, where `NAME` is the segment's file name: a copy of every section of the segment except its posting lists. A lookup does most of its disk requests in those sections, so the copy can live on a small, fast disk (an NVMe) while the segments stay on hard disks. Commands read it when given `--fast-dir FAST_DIR`. Run it again after a segment is replaced; an outdated copy is ignored, not used.

The copy is about 0.15 GB per GB of indexed files on a large corpus, and a larger share of a small segment.

Output: `fast copy`, the path of the copy and its size in bytes.

## ursadb info

```text
ursadb info SEGMENT [--fast-dir FAST_DIR]
```

Opens the segment, checks its header, and prints, one per line:

| Line | Meaning |
| --- | --- |
| `version` | Format major version: 1. |
| `capabilities` | Gram kinds indexed (`g4`, `w4`, `g3`) and `size` if the segment has a size column. |
| `partitions` | Partial segments only: the slice, as `START..END/STEP`. |
| `files` | Number of files. |
| `units`, `input bytes` | Chunked segments only, as printed by `ursadb build`. |
| `bytes` | Size of the segment file. |
| `fast copy` | `in use` when `--fast-dir` found a current copy, otherwise `none`. |
| `g4`, `w4`, `g3` | Bytes of that kind's postings and directory sections. |
| `section` table | For each section: name, offset, length in bytes and CRC32C, in hex. The units section of a chunked segment is listed last as `units`. |

## ursadb verify

```text
ursadb verify SEGMENT [--fast-dir FAST_DIR]
```

Reads the whole segment and accepts it only if it is, byte for byte, what a writer produces for its contents. Prints nothing on success. See [Verify a segment](../guides/verify-a-segment.md).

## ursadb dump-postings

```text
ursadb dump-postings SEGMENT g4|w4|g3 [GRAM_HEX] [--fast-dir FAST_DIR]
```

Prints the posting list of the gram `GRAM_HEX`, or of every gram of that kind in ascending order. Each line is the gram key as 8 hex digits, a tab, and the ids separated by spaces. The ids are the segment's own file ids, from 0 in manifest order, not catalog ids. In a chunked segment, g4 and w4 lists hold unit ids. A gram with no list prints nothing. `KIND` is `g4`, `w4` or `g3`; a g3 key is 3 bytes, so ask for `7f454c`, not `7f454c46`.

```sh
ursadb dump-postings bin.seg g4 7f454c46 | cut -c1-60
```

```text
7f454c46	1 2 3 7 8 9 10 11 12 13 14 15 17 18 27 28 29 30 31
```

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
