#!/usr/bin/env bash
# Prepare the Ubuntu runner daemon shared by NanoCL and Buildx.
set -euo pipefail

DOCKER_ENGINE_VERSION=29.10.2

# Configure the signed apt source explicitly on hosted runners.
sudo install -m 0755 -d /etc/apt/keyrings
sudo curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
sudo chmod a+r /etc/apt/keyrings/docker.asc
. /etc/os-release
sudo tee /etc/apt/sources.list.d/docker.sources >/dev/null <<EOF
Types: deb
URIs: https://download.docker.com/linux/ubuntu
Suites: ${UBUNTU_CODENAME:-$VERSION_CODENAME}
Components: stable
Architectures: $(dpkg --print-architecture)
Signed-By: /etc/apt/keyrings/docker.asc
EOF
sudo apt-get update
package_version="$(apt-cache madison docker-ce | awk -v version="$DOCKER_ENGINE_VERSION" '
  index($3, "5:" version "-") == 1 && !found {print $3; found = 1}
')"
if [ -z "$package_version" ]; then
  echo "Docker Engine $DOCKER_ENGINE_VERSION is unavailable in the runner's apt repository" >&2
  exit 1
fi
sudo apt-get install --yes --no-install-recommends \
  "docker-ce=$package_version" "docker-ce-cli=$package_version" containerd.io

server_version() {
  docker --host unix:///var/run/docker.sock version --format '{{.Server.Version}}'
}

# The package usually restarts Docker. Restarting it again on a fresh runner
# can hit the systemd start limit. Recover once if the upgrade left it stale.
if ! version="$(server_version)" || [ "$version" != "$DOCKER_ENGINE_VERSION" ]; then
  sudo systemctl reset-failed docker.service
  sudo systemctl restart docker.service
  version="$(server_version)"
fi
if [ "$version" != "$DOCKER_ENGINE_VERSION" ]; then
  echo "Expected Docker Engine $DOCKER_ENGINE_VERSION, got $version" >&2
  exit 1
fi
curl --fail --silent --show-error --output /dev/null \
  --unix-socket /var/run/docker.sock http://localhost/v1.53/info
