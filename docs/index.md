# ursadb

ursadb is an n-gram index over binary files. Its `ursadb` tool turns a list of
files into immutable index segments and, given a query, returns the ids of the
files that may match it. A YARA search then scans only those candidates instead
of every file. [mquery](https://github.com/r0ny123/mquery) uses it through the
`ursadb` Python binding.

![A manifest lists the files; ursadb build reads them and writes immutable segments, which ursadb compact can optionally merge. A query in JSON goes to ursadb select, which reads the segments and returns candidate ids; the caller scans those files with YARA-X](img/overview.svg)

For a complete query on a full segment, the index never drops a file that
matches: the candidate list is a superset of the true matches. It does return
some files that do not match, which the YARA scan rules out.
[How the index narrows a search](concepts/narrowing.md) explains why.

## Quickstart

From the root of a checkout, with Rust installed through rustup:

```sh
cargo build --release --locked -p ursadb && export PATH="$PWD/target/release:$PATH"
mkdir -p ~/ursadb-demo && cd ~/ursadb-demo
find /usr/bin -maxdepth 1 -type f -readable | sort | awk '{ printf "%d\t%s\n", NR, $0 }' > files.tsv
ursadb build bin.seg files.tsv
echo '{"lit": "474e5520636f72657574696c73"}' > query.json
ursadb select query.json bin.seg
```

[Your first index](get-started/first-index.md) walks through these steps
and what they print.

## Where next

| If you want to... | Start here |
| --- | --- |
| Build and query a segment | [Your first index](get-started/first-index.md), [Build an index](guides/build-an-index.md) and [Query segments](guides/query-segments.md) |
| Maintain an index | [Compact segments](guides/compact-segments.md), [Verify a segment](guides/verify-a-segment.md) and [chunked segments](guides/chunked-segments.md) |
| Call ursadb from code | [Use segments from Python](guides/python.md) |
| Understand the design | [Architecture](concepts/architecture.md), [How the index narrows a search](concepts/narrowing.md) and [What changed](concepts/what-changed.md) |
| Check the numbers | [Performance](concepts/performance.md) and the [glossary](concepts/glossary.md) |
| Work on ursadb | [Develop](contributing/develop.md) and [Write docs](contributing/writing-docs.md) |
| Look up a flag or limit | [Command line](reference/cli.md), [Query IR](reference/query.md), [Segment format](reference/segment-format.md) and [Limits](reference/limits.md) |

## Upgrading from 1.x

The C++ daemon of ursadb 1.x, its command language and its `db.ursa` databases
are gone. `ursadb` cannot read 1.x indexes; build new segments from the
original files.

## What is in this repository

- `crates/ursadb`: the `ursadb` command-line tool.
- `crates/ursadb-core`: the Rust library: the segment format, the builders and the query engine.
- `crates/ursadb-py`: the Python binding, which opens segments and runs queries.
- `Dockerfile`: an image with only the `ursadb` binary.

## Related

- [Architecture overview](concepts/architecture.md)
- [Your first index](get-started/first-index.md)
- [What changed from 1.x](concepts/what-changed.md)
