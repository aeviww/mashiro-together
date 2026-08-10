# сборка релея
FROM rust:1.85-slim-bookworm AS builder

WORKDIR /build
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config \
 && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates

RUN cargo build --release --bin mashiro-together-server

FROM debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home relay

COPY --from=builder /build/target/release/mashiro-together-server /usr/local/bin/mashiro-together-server

USER relay

ENV MASHIRO_TOGETHER_ADDR=0.0.0.0 \
    MASHIRO_TOGETHER_PORT=7332 \
    MASHIRO_TOGETHER_LOG_LEVEL=info

EXPOSE 7332

ENTRYPOINT ["/usr/local/bin/mashiro-together-server"]
