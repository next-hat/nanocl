#!/usr/bin/env bash
# Prepare host-networked ncproxy for the Tests and E2E jobs only.
set -euo pipefail

if [ "${GITHUB_ACTIONS:-}" != "true" ]; then
  exec "$@"
fi

# Some hosted runners reserve 127.0.0.2:443 (actions/runner-images#15496).
# Keep the runner's outbound proxy alive. Reject any other port conflict.
for attempt in {1..15}; do
  listeners="$(sudo ss -H -ltnp '( sport = :80 or sport = :443 )')"
  if [ -z "$listeners" ]; then
    exec "$@"
  fi
  conflicts="$(awk '
    $4 == "127.0.0.2:443" && /"outbound-proxy"/ {next}
    NF
  ' <<< "$listeners")"
  [ -z "$conflicts" ] && break
  if [ "$attempt" -eq 15 ]; then
    echo "Conflicting listeners on ncproxy ports 80 and 443:" >&2
    echo "$listeners" >&2
    exit 1
  fi
  sleep 1
done

echo "$listeners"
echo "Binding the CI default HTTPS server to 127.0.0.1:443"
# ncproxy embeds this template at compile time. Restore it before coverage
# builds the test binaries, including the production wildcard assertions.
template=bin/ncproxy/src/models/templates/nginx.conf
default='    listen 443 ssl default_server reuseport;'
loopback='    listen 127.0.0.1:443 ssl default_server reuseport;'
grep -Fxq "$default" "$template"
backup="$(mktemp -d)"
cp "$template" "$backup/nginx.conf"
trap 'mv "$backup/nginx.conf" "$template" && rmdir "$backup"' EXIT
sed "s/^$default$/$loopback/" "$backup/nginx.conf" > "$template"
grep -Fxq "$loopback" "$template"

"$@"
sudo ss -H -ltnp 'sport = :443' |
  awk '{print} $4 == "127.0.0.1:443" && /"nginx"/ {bound=1} END {exit !bound}'
