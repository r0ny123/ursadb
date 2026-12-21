# Install

This page shows the two ways to get the `ursadb` tool: the Docker image, or a build from source. Both give the same binary. To use segments from Python, see [Use segments from Python](../guides/python.md).

## Docker image

The `Dockerfile` at the repository root builds `ursadb` with the pinned Rust toolchain and copies only the binary onto a distroless base (glibc and libgcc, no shell). The image runs as uid 65532 and its entrypoint is `ursadb`. It is about 46 MB.

```sh
git clone https://github.com/r0ny123/ursadb.git
cd ursadb
docker build -t ursadb .
docker run --rm ursadb
```

With no arguments, `ursadb` prints its usage and exits with status 1.

The container sees only what you mount. Mount the folder you index read-only at the same path, so that the paths in your manifest work inside the container, and mount your working directory as `/data`. An alias makes the rest of the documentation work unchanged:

```sh
alias ursadb='docker run --rm -i --user "$(id -u):$(id -g)" -v /usr/bin:/usr/bin:ro -v "$PWD:/data" -w /data ursadb'
ursadb build bin.seg files.tsv
```

Replace `/usr/bin` with the folder you index. Do not mount `/lib` or `/usr/lib` this way: that hides the image's own glibc and `ursadb` cannot start. `--user` makes the segment yours and lets the container write to a directory you own. Paths in arguments must be inside `/data` (relative to it) or inside the mounted folder.

## Build from source

You need:

- Linux;
- [rustup](https://rustup.rs/). `rust-toolchain.toml` pins Rust 1.97.0, and rustup installs it the first time you build in the checkout;
- a C compiler (`cc`), which the `zstd` crate uses to build zstd.

```sh
git clone https://github.com/r0ny123/ursadb.git
cd ursadb
cargo build --release --locked -p ursadb
./target/release/ursadb
```

Run bare, `ursadb` prints its usage and exits with status 1; that means the build worked.

The binary is `target/release/ursadb`. Copy it somewhere on your `PATH`, or add the directory:

```sh
export PATH="$PWD/target/release:$PATH"
```

To run the test suite of the whole workspace:

```sh
cargo test --locked
```

<a id="next"></a>

## Related

- [Your first index](first-index.md)
- [Develop](../contributing/develop.md)
- [Architecture overview](../concepts/architecture.md)
