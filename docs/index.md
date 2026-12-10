# ursadb

ursadb is an n-gram index over binary files. Its `ursadb` tool turns a list of files into immutable index segments and, given a query, returns the ids of the files that may match it. A YARA search then scans only those candidates instead of every file. [mquery](https://github.com/r0ny123/mquery) uses it through the `ursadb` Python binding.

![ursadb build turns files into segments; ursadb select evaluates a query IR over segments and returns candidate ids for a YARA scan](img/overview.svg)

For a complete query on a full segment, the index never drops a file that matches: the candidate list is a superset of the true matches. It does return some files that do not match, which the YARA scan then rules out. [How the index narrows a search](explanation/narrowing.md) explains why.

## What is in this repository

- `crates/ursadb`: the `ursadb` command-line tool. It builds, compacts, verifies, inspects and queries segments.
- `crates/ursadb-core`: the Rust library behind it: the segment format, the builders and the query evaluator.
- `crates/ursadb-py`: Python bindings to open segments and run queries.
- `Dockerfile`: an image with only the `ursadb` binary, on a distroless base.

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

[Your first index](getting-started/first-index.md) walks through these steps and what they print.

Contributors can start with the [deep dive](deep-dive/index.md): why the
index is a single Rust tool, how a query is evaluated and how segments are
built.

## Upgrading from 1.x

The C++ daemon of ursadb 1.x, its command language and its `db.ursa` databases are gone. `ursadb` cannot read 1.x indexes; build new segments from the original files.
