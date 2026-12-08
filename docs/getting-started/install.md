# Install

This page shows the two ways to get the `s2` tool: the Docker image, or a build from source. Both give the same binary. To use segments from Python, see [Use segments from Python](../how-to/python.md).

## Docker image

The `Dockerfile` at the repository root builds `s2` with the pinned Rust toolchain and copies only the binary onto a distroless base (glibc and libgcc, no shell). The image runs as uid 65532 and its entrypoint is `s2`. It is about 46 MB.

```sh
git clone https://github.com/r0ny123/ursadb.git
cd ursadb
docker build -t ursadb .
docker run --rm ursadb
```

With no arguments, `s2` prints its usage and exits with status 1.

The container sees only what you mount. Mount the folder you index read-only at the same path, so that the paths in your manifest work inside the container, and mount your working directory as `/data`. An alias makes the rest of the documentation work unchanged:

```sh
alias s2='docker run --rm -i --user "$(id -u):$(id -g)" -v /usr/bin:/usr/bin:ro -v "$PWD:/data" -w /data ursadb'
s2 build bin.s2seg files.tsv
```

Replace `/usr/bin` with the folder you index. Do not mount `/lib` or `/usr/lib` this way: that hides the image's own glibc and `s2` cannot start. `--user` makes the segment yours and lets the container write to a directory you own. Paths in arguments must be inside `/data` (relative to it) or inside the mounted folder.

## Build from source

You need:

- Linux;
- [rustup](https://rustup.rs/). `stage2/rust-toolchain.toml` pins Rust 1.97.0, and rustup installs it the first time you build in `stage2/`;
- a C compiler (`cc`), which the `zstd` crate uses to build zstd.

```sh
git clone https://github.com/r0ny123/ursadb.git
cd ursadb/stage2
cargo build --release --locked -p s2
./target/release/s2
```

Run bare, `s2` prints its usage and exits with status 1; that means the build worked.

The binary is `stage2/target/release/s2`. Copy it somewhere on your `PATH`, or add the directory:

```sh
export PATH="$PWD/target/release:$PATH"
```

To run the test suite of the whole workspace:

```sh
cargo test --locked
```

## Next

[Build your first index](first-index.md).
