# syntax=docker/dockerfile:1

# Multi-stage build for Etalink (etalink-server and etalink CLI).
# Builds only the workspace runtime binaries from locked dependencies and copies
# them into a minimal unprivileged Debian runtime image.

FROM docker.io/library/rust:1.94-slim-bookworm@sha256:cf9dd0ec73e75f827fe59123fff9dc65af1a1c8363c3c31ee8d7f8ad0b6a5fb2 AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        cmake \
        perl \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

RUN cargo build --release --locked -p etalink-server -p etalink-cli \
    && strip target/release/etalink-server target/release/etalink

FROM docker.io/library/debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 --system etalink \
    && useradd --uid 10001 --gid 10001 --system --home-dir /var/lib/etalink --shell /usr/sbin/nologin etalink \
    && mkdir -p /var/lib/etalink /etc/etalink \
    && chown 10001:10001 /var/lib/etalink \
    && chmod 0700 /var/lib/etalink

COPY --from=builder /src/target/release/etalink-server /usr/local/bin/etalink-server
COPY --from=builder /src/target/release/etalink /usr/local/bin/etalink

USER 10001:10001
WORKDIR /var/lib/etalink

VOLUME ["/var/lib/etalink"]

EXPOSE 8787 8788

ENTRYPOINT ["/usr/local/bin/etalink-server"]
CMD ["--config", "/etc/etalink/config.toml"]
