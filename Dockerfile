# Multi-stage deterministic build for yubi-bond-engine
FROM rust:1.94.0-slim-bookworm AS builder

WORKDIR /app

# Copy dependency manifests first for layer caching and strict lockfile enforcement
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY tests ./tests

# Verify all unit, edge-case, and proptest invariants, then compile release binary
RUN cargo test --release --locked && \
    cargo build --release --locked --bin yubi-bond-engine

FROM debian:bookworm-slim AS runtime

RUN useradd --create-home --shell /bin/bash yubi
WORKDIR /home/yubi

COPY --from=builder /app/target/release/yubi-bond-engine /usr/local/bin/yubi-bond-engine

USER yubi

EXPOSE 8080

# Single-command end-to-end execution on sample & stress evaluation workloads
CMD ["yubi-bond-engine", "evaluate", "--num-bonds", "10000"]
