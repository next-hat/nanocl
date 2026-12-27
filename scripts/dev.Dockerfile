FROM --platform=$BUILDPLATFORM rust:1-alpine3.25 AS ci

WORKDIR /project
COPY rust-toolchain.toml ./
# Install LLVM for the toolchain selected by the repository override. Otherwise
# cargo-llvm-cov downloads it again in every disposable test container.
RUN rustup toolchain install --no-self-update && \
    rustup component add llvm-tools-preview

ENV TZ=UTC

RUN apk add --update \
  alpine-sdk \
  bash \
  build-base \
  ca-certificates \
  cdrkit \
  cloud-utils \
  curl \
  dnsmasq \
  git \
  libgcc \
  libpq \
  libpq-dev \
  musl-dev \
  nginx \
  nginx-mod-http-headers-more \
  nginx-mod-http-lua \
  nginx-mod-stream \
  openssl \
  openssl-dev \
  perl \
  procps-ng \
  tzdata \
  util-linux

RUN cargo install cargo-llvm-cov --version 0.9.4 --locked

ENV RUSTFLAGS="-C target-feature=-crt-static"

LABEL org.opencontainers.image.source=https://github.com/next-hat/nanocl
LABEL org.opencontainers.image.description="The dev image for nanocl services"

ENTRYPOINT ["cargo"]

# Interactive development only. The CI target never starts a watcher.
FROM ci AS dev
RUN RUSTFLAGS="" cargo install cargo-watch --locked
