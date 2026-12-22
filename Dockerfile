# syntax=docker/dockerfile:1
# Castellan Core — source-available, All Rights Reserved (see LICENSE).
# Build from the repo root: podman build -t castellan-core:dev .

FROM docker.io/library/rust:1-bookworm AS builder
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

FROM docker.io/library/debian:bookworm-slim
RUN install -d -o 10001 -g 10001 /data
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
