# Develop

How to build ursadb from a checkout, run the checks that CI runs, and build
the docs site.

## Build

The pinned toolchain is in `rust-toolchain.toml`; rustup picks it up
automatically.

```sh
git clone https://github.com/r0ny123/ursadb.git && cd ursadb
cargo build --release --locked -p ursadb
export PATH="$PWD/target/release:$PATH"
```

The Python binding needs maturin and is built from the same workspace:

```sh
uv run --locked maturin develop --locked -m crates/ursadb-py/Cargo.toml
```

## Checks

Run the same commands as the Rust job in `.github/workflows/ci.yml`:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo deny --locked check
```

The Python binding is imported separately, because `cargo test` only compiles
it:

```sh
uv run --locked python -m pytest -q crates/ursadb-py/tests
```

The Python job also runs `ruff` over the benchmark scripts and the binding:

```sh
uv run --locked ruff check --output-format=github bench crates/ursadb-py
uv run --locked ruff format --check --diff bench crates/ursadb-py
uv run --locked python -m pytest -q bench
```

## Fuzzing

Fuzz targets live under `fuzz/`, with seeds for the segment reader and the
query parser. See the fuzz workflow for the build command.

## Docs

The site is built with Zensical from `docs/` and `zensical.toml`:

```sh
uv run --locked --no-config --only-group docs zensical build --strict
uv run --locked --no-config --only-group docs zensical serve
```

This uses the Zensical version pinned in `uv.lock`, the same one CI uses.

[Write docs](writing-docs.md) describes the page structure, the diagram
standards and the render check.

## Related

- [Command line](../reference/cli.md)
- [Write docs](writing-docs.md)
- [Overview](../concepts/architecture.md)
