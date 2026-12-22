# syntax=docker/dockerfile:1
# Castellan Core — source-available, All Rights Reserved (see LICENSE).
# Build from the repo root: podman build -t castellan-core:dev .
# Base images are digest-pinned so retags cannot silently change the build.

FROM docker.io/library/rust@sha256:0a933300da219c824fb1c34a4ffef9a6579eaab7ddbf175c3f8db68ddab345c6 AS builder
WORKDIR /repo
COPY LICENSE ./LICENSE
COPY core-rs ./core-rs
WORKDIR /repo/core-rs

# Cache dependency compilation separately from our source.
RUN mkdir -p src \
    && printf '' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY core-rs/src ./src
# COPY preserves source mtimes, which can be older than the cached stub build;
# touch the sources so Cargo always rebuilds the real binary.
RUN find src -type f -exec touch {} + && cargo build --release --locked

FROM docker.io/library/debian@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
# reqwest's rustls backend verifies HTTPS against the system trust store.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 0700 -o 10001 -g 10001 /data
COPY --from=builder /repo/core-rs/target/release/castellan /usr/local/bin/castellan
USER 10001:10001
ENV CASTELLAN_BIND=0.0.0.0:8080 \
    CASTELLAN_DB=/data/castellan.db
EXPOSE 8080
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/castellan", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/castellan"]
CMD ["serve"]
