# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

# The `s2` command-line tool: build, merge, compact, verify and query
# index segments. mquery's image builds its own copy; this one is for
# running the tool on its own, for example
#   docker run --rm -v /data:/data ursadb verify /data/segment.s2seg

# Same release as stage2/rust-toolchain.toml. RUSTUP_TOOLCHAIN skips the
# clippy and rustfmt the file asks for, so rustup downloads nothing.
FROM rust:1.97.0-slim-trixie@sha256:686a437ead83701e8f871e66e838c3ec55f46b5fc235b025756396ac823bdc51 AS build
ENV RUSTUP_TOOLCHAIN=1.97.0
WORKDIR /src
COPY stage2 .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p s2 \
    && install -D -s target/release/s2 /out/s2

# glibc and libgcc only, no shell, runs as uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea
COPY --from=build /out/s2 /usr/local/bin/s2
ENTRYPOINT ["/usr/local/bin/s2"]
