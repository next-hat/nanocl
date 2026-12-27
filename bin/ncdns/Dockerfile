# syntax=docker/dockerfile:1.20
FROM --platform=$BUILDPLATFORM rust:1-alpine3.25 AS builder
WORKDIR /app
COPY rust-toolchain.toml ./
RUN rustup toolchain install --profile minimal --no-self-update
RUN apk add --no-cache build-base musl-dev git perl

COPY Cargo.toml Cargo.lock ./
COPY --parents crates/*/Cargo.toml crates/*/src crates/nanocl_stubs/schemas ./
COPY --parents bin/*/Cargo.toml bin/*/src bin/*/build.rs ./
COPY --parents bin/ncdns/specs ./

ARG channel=stable
ENV NANOCL_CHANNEL=$channel
ENV RUSTFLAGS="-C target-feature=+crt-static"
# Refresh local sources and Git metadata even when the target cache is newer.
RUN --mount=type=bind,source=.git,target=/app/.git \
    --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/app/target,sharing=locked \
    touch crates/*/src/lib.rs bin/ncdns/build.rs && \
    target="$(uname -m)-unknown-linux-musl" && \
    cargo build --locked --release -p ncdns --target "$target" && \
    cp "target/$target/release/ncdns" /bin/ncdns

FROM --platform=$BUILDPLATFORM alpine:3.25

RUN apk --update add ca-certificates dnsmasq && \
  rm -rf /var/cache/apk/* && \
  rm -rf /tmp/* && \
  rm -rf /var/log/* && \
  rm -rf /var/tmp/*

LABEL org.opencontainers.image.source=https://github.com/next-hat/nanocl
LABEL org.opencontainers.image.description="Nanocl Controller Dns"

COPY --from=builder /bin/ncdns /bin/ncdns

USER root

ENTRYPOINT ["ncdns"]
