# ursadb

ursadb is an n-gram index over binary files. Its `s2` tool builds immutable index segments from a list of files and answers queries with the ids of the files that may match, so a YARA search only has to scan those candidates. [mquery](https://github.com/r0ny123/mquery) uses it through the `s2py` Python binding.

![s2 build turns files into segments; s2 select evaluates a query IR over segments and returns candidate ids for a YARA scan](docs/img/overview.svg)

## Quickstart

Get `s2` from the Docker image, which needs the folder you index mounted at the same path:

```sh
docker build -t ursadb .
alias s2='docker run --rm -i --user "$(id -u):$(id -g)" -v /usr/bin:/usr/bin:ro -v "$PWD:/data" -w /data ursadb'
```

or build it from source with the pinned Rust toolchain:

```sh
(cd stage2 && cargo build --release --locked -p s2) && export PATH="$PWD/stage2/target/release:$PATH"
```

In an empty directory, list the files to index, one `CATALOG_ID<tab>PATH` line each, and build a segment:

```sh
find /usr/bin -maxdepth 1 -type f -readable | sort | awk '{ printf "%d\t%s\n", NR, $0 }' > files.tsv
s2 build bin.s2seg files.tsv
```

Ask for the files that may contain the bytes `GNU coreutils`. A query is JSON, and literals are hex:

```sh
echo '{"lit": "474e5520636f72657574696c73"}' > query.json
s2 select query.json bin.s2seg
```

`s2 select` prints a `complete` line and then one candidate catalog id per line.

## Documentation

- [Documentation index](docs/index.md)
- [Install](docs/getting-started/install.md)
- [Your first index](docs/getting-started/first-index.md)
- [`s2` command line](docs/reference/cli.md)

## History

This is a fork of [CERT-Polska/ursadb](https://github.com/CERT-Polska/ursadb). The v1.x C++ daemon was replaced by `s2`; see [RELEASES.md](RELEASES.md).

## License

BSD 3-Clause. See [LICENSE](LICENSE).
