#!/bin/sh

set -eu

docker run -i --rm \
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  -v "$PWD:/project" \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
  -e NANOCL_CHANNEL="${NANOCL_CHANNEL:-nightly}" \
  ghcr.io/next-hat/nanocl-dev:dev \
  build --locked -p nanocld --no-default-features --features "test"

docker run -i --rm \
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  -v "$PWD:/project" \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
  ghcr.io/next-hat/nanocl-dev:dev \
  build --locked -p ncproxy --no-default-features --features "dev"

# The process tests inspect the running daemon, as in the development stack.
docker network inspect nanoclbr0 >/dev/null 2>&1 ||
  docker network create --opt com.docker.network.bridge.name=nanoclbr0 nanoclbr0
daemon_id=$(docker ps -aq --filter label=io.nanocl.ci=daemon \
  --filter 'name=^/system\.ndaemon\.c$')
if [ -n "$daemon_id" ]; then
  docker rm -f "$daemon_id"
fi
docker rm -f ncproxy-ci >/dev/null 2>&1 || true

docker run -d \
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  --name system.ndaemon.c \
  --label io.nanocl.ci=daemon \
  --label io.nanocl=enabled \
  --label io.nanocl.kind=cargo \
  --label io.nanocl.c=system.ndaemon \
  --label io.nanocl.n=system \
  --label io.nanocl.not-init-c=true \
  --label io.nanocl.cargo.replica=270a8143-4f58-4504-9c30-05924e2cc7d4 \
  --label io.nanocl.cargo.replica-ordinal=0 \
  --label io.nanocl.cargo.container=ndaemon \
  --label io.nanocl.cargo.role=app \
  --label io.nanocl.cargo.essential=true \
  --label io.nanocl.cargo.network-mode=host \
  --label io.nanocl.cargo.position=0 \
  -v "$PWD:/project" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
  -v "$HOME/.nanocl_dev/state:$HOME/.nanocl_dev/state" \
  -v /tmp:/tmp \
  -v /run/nanocl:/run/nanocl \
  -e HOME="$HOME" \
  -e NANOCL_CHANNEL="${NANOCL_CHANNEL:-nightly}" \
  -w /project \
  --hostname nanocl.internal \
  --network host \
  --add-host nanocl.internal:127.0.0.1 \
  ghcr.io/next-hat/nanocl-dev:dev \
  run --locked -p nanocld --no-default-features --features "test" -- \
    --hosts tcp://0.0.0.0:8585 --state-dir "$HOME/.nanocl_dev/state"

docker run -d \
  -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
  --name ncproxy-ci \
  -v "$PWD:/project" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
  -v "$HOME/.nanocl_dev/state:$HOME/.nanocl_dev/state" \
  -v /tmp:/tmp \
  -v /run/nanocl:/run/nanocl \
  -e HOME="$HOME" \
  -e NANOCL_NODE=nanocl.internal \
  -w /project \
  --network host \
  --add-host nanocl.internal:127.0.0.1 \
  ghcr.io/next-hat/nanocl-dev:dev \
  run --locked -p ncproxy --no-default-features --features "dev" -- --state-dir "$HOME/.nanocl_dev/state/proxy"

API_BASE_URL="http://127.0.0.1:8585/v0.0"

i=0
while [ "$i" -lt 180 ]; do
  if curl --silent --fail "$API_BASE_URL/resource/kinds/ncproxy.io/rule/inspect" >/dev/null 2>&1; then
    exit 0
  fi

  if ! docker ps --format '{{.Names}}' | grep -Fxq 'system.ndaemon.c'; then
    echo "system.ndaemon.c exited unexpectedly" >&2
    docker logs system.ndaemon.c || true
    exit 1
  fi

  if ! docker ps --format '{{.Names}}' | grep -q '^ncproxy-ci$'; then
    echo "ncproxy-ci exited unexpectedly" >&2
    docker logs ncproxy-ci || true
    exit 1
  fi

  i=$((i + 1))
  sleep 1
done

echo "ncproxy resource kind did not become ready" >&2
docker logs system.ndaemon.c || true
docker logs ncproxy-ci || true
exit 1
