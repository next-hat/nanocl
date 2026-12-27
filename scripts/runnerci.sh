#!/bin/sh
## name: runnerci.sh

docker run -i --rm \
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  -v "$PWD:/project" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v /etc/hosts:/etc/hosts \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
  -v "$HOME/.nanocl_dev/state:$HOME/.nanocl_dev/state" \
  -v /tmp:/tmp \
  -e HOME="$HOME" \
  -e NANOCL_CHANNEL="${NANOCL_CHANNEL:-nightly}" \
  -e RUST_MIN_STACK="${RUST_MIN_STACK:-8388608}" \
  -w /project \
  --network host \
  ghcr.io/next-hat/nanocl-dev:dev "$@"
