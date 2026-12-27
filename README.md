# ursadb

ursadb is a Rust rewrite of CERT Polska's [ursadb](https://github.com/CERT-Polska/ursadb), an n-gram index over binary files. It has a new index format: exact 4-grams, which also answer literals of three bytes and wide (UTF-16) strings, file sizes, and an optional chunk index. A query returns the ids of the files that may match, so a YARA search only has to scan those candidates. [mquery](https://github.com/r0ny123/mquery) uses it through the `ursadb` Python binding.

The format is not compatible with the version 6 indexes of the original C++ daemon, which lives on the `archive/v6-final` branch. Version 6 indexes cannot be read: rebuild the index from the original files with `ursadb build`.

![ursadb build turns files into segments; ursadb select evaluates a query IR over segments and returns candidate ids for a YARA scan](docs/img/overview.svg)

## Quickstart

Get `ursadb` from the Docker image, which needs the folder you index mounted at the same path:

```sh
docker build -t ursadb .
alias ursadb='docker run --rm -i --user "$(id -u):$(id -g)" -v /usr/bin:/usr/bin:ro -v "$PWD:/data" -w /data ursadb'
```

or build it from source with the pinned Rust toolchain:

```sh
cargo build --release --locked -p ursadb && export PATH="$PWD/target/release:$PATH"
```

In an empty directory, list the files to index, one `CATALOG_ID<tab>PATH` line each, and build a segment:

```sh
find /usr/bin -maxdepth 1 -type f -readable | sort | awk '{ printf "%d\t%s\n", NR, $0 }' > files.tsv
ursadb build bin.seg files.tsv
```

Ask for the files that may contain the bytes `GNU coreutils`. A query is JSON, and literals are hex:

```sh
echo '{"lit": "474e5520636f72657574696c73"}' > query.json
ursadb select query.json bin.seg
```

`ursadb select` prints a `complete` line and then one candidate catalog id per line.

## Documentation

- [Documentation index](docs/index.md)
- [Install](docs/get-started/install.md)
- [Your first index](docs/get-started/first-index.md)
- [`ursadb` command line](docs/reference/cli.md)

## License

BSD 3-Clause. See [LICENSE](LICENSE).
