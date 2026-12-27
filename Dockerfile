# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

# The `ursadb` command-line tool: build, merge, compact, verify and query
# index segments. mquery's image builds its own copy; this one is for
# running the tool on its own, for example
#   docker run --rm -v /data:/data ursadb verify /data/segment.seg

# Same release as rust-toolchain.toml. RUSTUP_TOOLCHAIN skips the
# clippy and rustfmt the file asks for, so rustup downloads nothing.
FROM rust:1.97.0-slim-trixie@sha256:686a437ead83701e8f871e66e838c3ec55f46b5fc235b025756396ac823bdc51 AS build
ENV RUSTUP_TOOLCHAIN=1.97.0
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ursadb \
    && install -D -s target/release/ursadb /out/ursadb

# glibc and libgcc only, no shell, runs as uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea
COPY --from=build /out/ursadb /usr/local/bin/ursadb
ENTRYPOINT ["/usr/local/bin/ursadb"]
