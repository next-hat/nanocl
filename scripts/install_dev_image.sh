#!/bin/sh

if [ ! -f "tests/ubuntu-24.04-minimal-cloudimg-amd64.img" ]; then
  echo "Downloading vm images.."
  wget https://cloud-images.ubuntu.com/minimal/releases/noble/release/ubuntu-24.04-minimal-cloudimg-amd64.img
  mv ubuntu-24.04-minimal-cloudimg-amd64.img tests/ubuntu-24.04-minimal-cloudimg-amd64.img
fi

echo "Downloading container images.."
docker pull ghcr.io/next-hat/nanocl-get-started:latest

set -eu
image=ghcr.io/next-hat/nanocl-dev:dev
docker buildx build --load -t "$image" -f ./scripts/dev.Dockerfile .

# Compile each service as cargo watch will, before the installer waits for it.
# Create the mount point as the current user so the host CLI can use it too.
mkdir -p target
for service in nanocld ncproxy ncdns ncvpnkit; do
  docker run --rm \
    -v "$PWD:/project" \
    -v nanocl-deps:/project/target \
    -v rust-cache:/usr/local/cargo/registry \
    "$image" build --locked --no-default-features --features dev -p "$service"
done
