# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS build
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && apt-get update \
    && apt-get install -y --no-install-recommends cmake g++ make
WORKDIR /src
COPY . .
# libzmq and every other dependency is vendored in extern/ and linked
# statically, so the binaries need nothing but the C++ runtime.
RUN --mount=type=cache,target=/src/build \
    cmake -S . -B build -D CMAKE_BUILD_TYPE=Release -D CMAKE_POLICY_VERSION_MINIMUM=3.5 \
    && cmake --build build -j"$(nproc)" --target ursadb ursadb_new ursacli ursadb_trim \
    && install -D -s -t /out build/ursadb build/ursadb_new build/ursacli build/ursadb_trim

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
# ursadb has no signal handlers of its own: tini runs it so that
# `docker stop` ends it at once instead of after the kill timeout.
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && apt-get update \
    && apt-get install -y --no-install-recommends tini \
    && useradd --uid 1000 --home-dir /var/lib/ursadb --no-create-home --shell /usr/sbin/nologin ursa \
    && install -d -o ursa -g ursa /var/lib/ursadb
COPY --from=build /out/ /usr/bin/
COPY --chmod=755 entrypoint.sh /entrypoint.sh

USER ursa
WORKDIR /var/lib/ursadb
VOLUME ["/var/lib/ursadb"]
EXPOSE 9281
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s \
    CMD ["ursacli", "-q", "-c", "ping;", "tcp://127.0.0.1:9281"]
ENTRYPOINT ["tini", "--", "/entrypoint.sh"]
CMD ["db.ursa", "tcp://0.0.0.0:9281"]
