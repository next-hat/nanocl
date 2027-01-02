#!/usr/bin/env bats

cleanup_statefile() {
  local statefile="$1"
  nanocl state rm -ys "$statefile" >/dev/null 2>&1 || true
}

cleanup_nanocl_artifacts() {
  cleanup_statefile ./examples/deploy_example.yml
  cleanup_statefile ./examples/job_example.yml
  cleanup_statefile ./tests/job_with_error.yml
  cleanup_statefile ./tests/multi_container_networking.yml
  cleanup_statefile ./tests/cargo_none.yml
  cleanup_statefile ./tests/network_partitioning_dns_secondary.yml
  cleanup_statefile ./tests/network_partitioning.yml
  cleanup_statefile ./tests/routing_recovery.yml
  local cargo
  for cargo in \
    test \
    e2e-missed-exit \
    e2e-multi-container \
    e2e-none \
    e2e-private-api \
    e2e-private-peer \
    e2e-default-client \
    e2e-routing-backend
  do
    nanocl cargo rm -yf "global.$cargo" >/dev/null 2>&1 || true
  done
  docker network rm e2e-private >/dev/null 2>&1 || true
  docker network rm e2e-routing-recovery >/dev/null 2>&1 || true
}

assert_dns_address() {
  local container="$1"
  local name="$2"
  local expected="$3"
  local lookup_args=("$name")
  if [ -n "${4:-}" ]; then
    lookup_args+=("$4")
  fi
  local answers
  local deadline=$((SECONDS + ${5:-60}))
  while [ "$SECONDS" -lt "$deadline" ]; do
    run timeout 5s docker exec "$container" nslookup "${lookup_args[@]}"
    answers=""
    if [ "$status" -eq 0 ]; then
      answers="$(printf '%s\n' "$output" | awk '
        /^Name:[[:space:]]/ { answer = 1; next }
        answer && /^Address(:|[[:space:]][0-9]+:)/ { print $NF }
      ')"
      if [ "$answers" = "$expected" ]; then
        return 0
      fi
    fi
    sleep 1
  done
  echo "expected ${name} to resolve to ${expected}, got ${answers:-<none>}" >&2
  return 1
}

assert_dns_missing() {
  local container="$1"
  local name="$2"
  run docker exec "$container" nslookup "$name"
  [ "$status" -ne 0 ]
}

running_cargo_container() {
  local cargo_key="$1"
  local role="$2"
  local logical_name="${3:-}"
  local ids
  local count
  local filters=(
    --filter "label=io.nanocl.c=${cargo_key}"
    --filter "label=io.nanocl.cargo.role=${role}"
  )
  if [ -n "$logical_name" ]; then
    filters+=(--filter "label=io.nanocl.cargo.container=${logical_name}")
  fi
  ids="$(docker ps --no-trunc --quiet "${filters[@]}")" || return 1
  count="$(printf '%s\n' "$ids" | awk 'NF { count++ } END { print count + 0 }')"
  if [ "$count" -ne 1 ]; then
    echo "expected one running ${role} container ${logical_name:-<any>} for ${cargo_key}, found ${count}" >&2
    docker ps --no-trunc "${filters[@]}" >&2
    return 1
  fi
  printf '%s\n' "$ids"
}

running_installer_cargo() {
  local cargo_key="$1"
  local ids
  local count
  ids="$(docker ps --no-trunc --quiet \
    --filter "label=io.nanocl.c=${cargo_key}" \
    --filter label=io.nanocl.not-init-c=true)" || return 1
  count="$(printf '%s\n' "$ids" | awk 'NF { count++ } END { print count + 0 }')"
  if [ "$count" -ne 1 ]; then
    echo "expected one running installer Cargo container for ${cargo_key}, found ${count}" >&2
    docker ps --no-trunc \
      --filter "label=io.nanocl.c=${cargo_key}" >&2
    return 1
  fi
  printf '%s\n' "$ids"
}

assert_no_cargo_containers() {
  local cargo_key="$1"
  local ids
  local attempt
  for attempt in 1 2 3 4 5 6 7 8 9 10; do
    ids="$(docker ps --all --quiet \
      --filter "label=io.nanocl.c=${cargo_key}")"
    if [ -z "$ids" ]; then
      return 0
    fi
    sleep 1
  done
  docker ps --all --no-trunc \
    --filter "label=io.nanocl.c=${cargo_key}" >&2
  return 1
}

assert_no_cargo_role_containers() {
  local cargo_key="$1"
  local role="$2"
  local ids
  ids="$(docker ps --all --quiet \
    --filter "label=io.nanocl.c=${cargo_key}" \
    --filter "label=io.nanocl.cargo.role=${role}")" || return 1
  if [ -z "$ids" ]; then
    return 0
  fi
  docker ps --all --no-trunc \
    --filter "label=io.nanocl.c=${cargo_key}" \
    --filter "label=io.nanocl.cargo.role=${role}" >&2
  return 1
}

cleanup_secret_refresh_fixture() {
  local fixture="$1" deadline=$((SECONDS + 60)) image
  # A previous interrupted run can still own the Cargo during rollout.
  until timeout 30s nanocl cargo rm -yf "global.$fixture" >/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 1
  done
  nanocl secret rm -y "$fixture-shared-env" "$fixture-app-tls" "$fixture-init-env" \
    "$fixture-app-pull" "$fixture-init-pull" >/dev/null || return 1
  for image in "localhost/$fixture:app" "localhost/$fixture:init"; do
    if docker image inspect "$image" >/dev/null 2>&1; then
      docker image rm "$image" >/dev/null || return 1
    fi
  done
}

setup_file() {
  cleanup_nanocl_artifacts
  cleanup_secret_refresh_fixture e2e-secret-stopped
  cleanup_secret_refresh_fixture e2e-secret-never-started
}

wait_unix_health() {
  local socket="$1"
  local url="$2"
  local curl_command=(curl)
  case "$socket" in
    /run/nanocl/proxy.sock|/run/nanocl/dns.sock)
      # Recreated controller sockets are private to root, like their nanocld
      # caller. The runner's preparation-time ACL may no longer grant write.
      curl_command=(sudo -n curl)
      ;;
  esac
  local health_error=""
  local deadline=$((SECONDS + 120))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if health_error="$("${curl_command[@]}" --silent --show-error --fail --max-time 2 \
      --output /dev/null --unix-socket "$socket" "$url" 2>&1)"; then
      return 0
    fi
    sleep 1
  done
  echo "service did not recover: $socket $url: $health_error" >&2
  ls -l "$socket" >&2 || true
  return 1
}

ensure_containers_running() {
  local container running failed=0
  for container in "$@"; do
    if ! running="$(timeout 10s docker inspect \
      --format '{{.State.Running}}' "$container")"; then
      failed=1
      continue
    fi
    [ "$running" = true ] && continue

    # Docker's restart policy may win the race after the first inspection.
    # Keep start diagnostics, and accept only an observed running container.
    timeout 30s docker start "$container" || true
    if ! running="$(timeout 10s docker inspect \
      --format '{{.State.Running}}' "$container")" ||
      [ "$running" != true ]; then
      echo "container did not start: $container" >&2
      failed=1
    fi
  done
  return "$failed"
}

teardown() {
  local recovery_failed=0
  if [ -n "${E2E_OFFLINE_DAEMON:-}" ]; then
    ensure_containers_running "$E2E_OFFLINE_DAEMON" || recovery_failed=1
    wait_unix_health /run/nanocl/nanocl.sock http://localhost/v0.0/version || recovery_failed=1
  fi
  if [ -z "${BATS_TEST_COMPLETED:-}" ] && [ -n "${E2E_RECOVERY_PROXY:-}" ]; then
    local service
    for service in "$E2E_RECOVERY_DAEMON" "$E2E_RECOVERY_PROXY" "$E2E_RECOVERY_DNS"; do
      echo "Recovery service state before cleanup: $service" >&2
      timeout 10s docker inspect --format \
        '{{.Name}} status={{.State.Status}} exit_code={{.State.ExitCode}} error={{.State.Error}}' \
        "$service" >&2 || true
      timeout 10s docker logs --tail 80 "$service" >&2 || true
    done
  fi
  # The restart regression holds nanocld offline deliberately. Restore its
  # original policy and services even when an intermediate assertion fails.
  if [ -n "${E2E_RECOVERY_DAEMON_POLICY:-}" ]; then
    timeout 90s sudo -n systemctl start docker || recovery_failed=1
    timeout 20s docker update --restart="$E2E_RECOVERY_DAEMON_POLICY" \
      "$E2E_RECOVERY_DAEMON" || recovery_failed=1
    ensure_containers_running "$E2E_RECOVERY_PROXY" "$E2E_RECOVERY_DNS" \
      "$E2E_RECOVERY_DAEMON" || recovery_failed=1
    wait_unix_health /run/nanocl/nanocl.sock http://localhost/v0.0/version || recovery_failed=1
  fi
  if [ -z "${BATS_TEST_COMPLETED:-}" ] && [ -n "${E2E_DIAGNOSTIC_CARGO:-}" ]; then
    echo "Cargo container state before cleanup: $E2E_DIAGNOSTIC_CARGO" >&2
    local container_ids container_id
    container_ids="$(timeout 10s docker ps --all --no-trunc --quiet \
      --filter "label=io.nanocl.c=$E2E_DIAGNOSTIC_CARGO")" || true
    if [ -n "$container_ids" ]; then
      for container_id in $container_ids; do
        timeout 10s docker inspect --format \
          '{{.Id}} {{.Name}} status={{.State.Status}} exit_code={{.State.ExitCode}}' \
          "$container_id" >&2 || true
      done
    else
      echo "No matching Cargo containers remain" >&2
    fi
  fi
  if [ -n "${resize_fixture:-}" ]; then
    cleanup_statefile "$resize_fixture"
  fi
  if [ -n "${secret_fixture:-}" ]; then
    cleanup_secret_refresh_fixture "$secret_fixture" || recovery_failed=1
  fi
  cleanup_nanocl_artifacts
  [ "$recovery_failed" -eq 0 ]
}

teardown_file() {
  cleanup_nanocl_artifacts
}

@test "nanocl prints its CLI version" {
  run nanocl --version
  [ "$status" -eq 0 ]
}

@test "nanocl prints CLI and daemon versions" {
  run nanocl version
  [ "$status" -eq 0 ]
}

@test "nanocl displays help" {
  run nanocl help
  [ "$status" -eq 0 ]
}

@test "nanocl displays host information" {
  run nanocl info
  [ "$status" -eq 0 ]
}

@test "nanocld persists a complete local node sample" {
  local filter
  filter="$(jq -cn --arg node "$(hostname)" \
    '{where:{kind:{eq:"nanocl.io/metrs"},node_name:{eq:$node}},limit:1}')"
  curl --unix-socket /run/nanocl/nanocl.sock --fail --silent --show-error \
    --max-time 5 --get --data-urlencode "filter=$filter" \
    http://localhost/v0.0/metrics | jq -e '
      .[0].Data |
      (.Cpus | length > 0 and all(.[]; .Usage | type == "number")) and
      (.Memory | .Total > 0 and has("Used") and has("SwapTotal")) and
      (.Disks | length > 0 and all(.[]; has("MountPoint") and has("AvailableSpace"))) and
      (.Networks | length > 0 and all(.[]; has("Received") and has("Transmitted")))
    '
}

@test "nanocl lists Cargo resources" {
  run nanocl cargo ls
  [ "$status" -eq 0 ]
}

@test "nanocl runs and removes a Cargo" {
  E2E_DIAGNOSTIC_CARGO="global.test"
  run nanocl cargo run test nginx:latest
  [ "$status" -eq 0 ]

  # Existing Cargo operations require a canonical namespace.name key.
  # A rejected batch item must fail the command and leave the Cargo intact.
  run nanocl cargo rm -yf test
  [ "$status" -ne 0 ]
  [[ "$output" == *"400 Bad Request"* ]]

  run nanocl cargo inspect global.test
  [ "$status" -eq 0 ]

  run nanocl cargo rm -yf global.test
  [ "$status" -eq 0 ]

  run nanocl cargo inspect global.test
  [ "$status" -ne 0 ]
  [[ "$output" == *"404 Not Found"* ]]
}

@test "daemon restart observes an offline Cargo exit without replaying the workload" {
  [ "${NANOCL_E2E_DOCKER_RESTART:-0}" = "1" ] || skip "requires a disposable daemon"
  E2E_DIAGNOSTIC_CARGO=global.e2e-missed-exit
  local app before deadline
  curl --unix-socket /run/nanocl/nanocl.sock --fail --silent --show-error \
    --header 'Content-Type: application/json' --data-binary @- \
    http://localhost/v0.18.0/cargoes >/dev/null <<'JSON'
{
  "Name": "e2e-missed-exit",
  "Containers": [{
    "Name": "app", "Image": "alpine:latest", "Cmd": ["sleep", "600"],
    "Healthcheck": {"Test": ["CMD", "true"], "Interval": 1000000000}
  }]
}
JSON
  nanocl cargo start "$E2E_DIAGNOSTIC_CARGO"
  app="$(running_cargo_container "$E2E_DIAGNOSTIC_CARGO" app app)"
  nanocl cargo inspect --display json "$E2E_DIAGNOSTIC_CARGO" |
    jq -e '.Status | .Actual == "start" and .Health == "healthy"'

  E2E_OFFLINE_DAEMON="$(running_installer_cargo system.ndaemon)"
  timeout 30s docker stop --timeout 10 "$E2E_OFFLINE_DAEMON"
  docker kill "$app"
  before="$(docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.RestartCount}}' "$app")"
  ensure_containers_running "$E2E_OFFLINE_DAEMON"
  wait_unix_health /run/nanocl/nanocl.sock http://localhost/v0.0/version
  # A root client can connect even if the replacement socket lost group write.
  run stat -c '%a' /run/nanocl/nanocl.sock
  [ "$status" -eq 0 ]
  [ "$output" = "770" ]
  unset E2E_OFFLINE_DAEMON

  deadline=$((SECONDS + 60))
  until nanocl cargo inspect --display json "$E2E_DIAGNOSTIC_CARGO" | jq -es --arg id "$app" '
    length == 1 and (.[0] |
      (.Status | .Wanted == "start" and .Actual == "fail" and .Health == "unhealthy") and
      (.Instances | length == 1 and .[0].Key == $id and .[0].Data.State.Status == "exited"))' >/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 1
  done
  [ "$(docker inspect --format '{{.Id}} {{.State.StartedAt}} {{.RestartCount}}' "$app")" = "$before" ]
}

@test "nanocl applies, renders, serves, and removes a deployment Statefile" {
  E2E_DIAGNOSTIC_CARGO="global.deploy-example"
  run nanocl state apply -ys ./examples/deploy_example.yml
  [ "$status" -eq 0 ]

  run nanocl state render -s ./examples/deploy_example.yml
  [ "$status" -eq 0 ]

  run curl --silent --show-error --fail --retry 10 --retry-all-errors \
    --retry-delay 1 --retry-max-time 30 --connect-timeout 2 --max-time 5 \
    --header "Host: deploy-example.com" 127.0.0.1
  [ "$status" -eq 0 ]

  run nanocl state rm -ys ./examples/deploy_example.yml
  [ "$status" -eq 0 ]
}

@test "resource-only Statefile edits preserve Cargo IDs and the active Job execution" {
  set -o pipefail
  local cargo=global.resize-web job=resize-batch app step run_id original deadline second cpu pinned
  E2E_DIAGNOSTIC_CARGO="$cargo"
  resize_fixture="$BATS_TEST_TMPDIR/resize.yml"
  cat > "$resize_fixture" <<'YAML'
ApiVersion: v0.19
Cargoes:
- Name: resize-web
  Containers:
  - Name: web
    Image: alpine:latest
    Cmd: ["sleep", "300"]
Jobs:
- Name: resize-batch
  Containers:
  - Image: alpine:latest
    Cmd: ["sh", "-c", "until test -f /tmp/release; do sleep 1; done"]
  - Image: alpine:latest
    Cmd: ["true"]
YAML
  nanocl state apply -ys "$resize_fixture"
  app="$(running_cargo_container "$cargo" app web)"
  run_id="$(nanocl job inspect --display json "$job" | jq -er .CurrentRunKey)"
  pinned="$(nanocl job inspect --display json "$job" | jq -er .SpecKey)"
  deadline=$((SECONDS + 60))
  until step="$(nanocl job runs "$job" --id "$run_id" --display json |
    jq -er '.Steps[0] | select(.State == "Running") | .ContainerId')"; do
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 1
  done
  original="$(docker inspect --format '{{.Id}} {{.State.StartedAt}}' "$app" "$step")"
  # Add limits to both live containers and the not-yet-started second step.
  sed -i '/^    Cmd:/a\    HostConfig: {NanoCpus: 500000000, Memory: 134217728, MemorySwap: 268435456, CpuShares: 512, PidsLimit: 64}' "$resize_fixture"
  nanocl state apply -ys "$resize_fixture"
  nanocl state apply -ys "$resize_fixture"
  docker inspect "$app" "$step" | jq -e 'all(.[];
    .State.Running and (.HostConfig | .NanoCpus == 500000000 and
      .Memory == 134217728 and .MemorySwap == 268435456 and
      .CpuShares == 512 and .PidsLimit == 64))'
  cpu="$(awk '/Cpus_allowed_list/ {split($2,a,/[-,]/); print a[1]}' /proc/self/status)"
  nanocl cargo resize "$cargo" --container web --cpu 0.25 --memory 64 \
    --memory-swap 128 --cpu-shares 256 --cpuset-cpus "$cpu" --pids-limit 32
  nanocl job resize "$job" --step 0 --cpu 1 --pids-limit 128
  nanocl job resize "$job" --step 1 --pids-limit 42
  [ "$original" = "$(docker inspect --format '{{.Id}} {{.State.StartedAt}}' "$app" "$step")" ]
  docker inspect "$app" | jq -e --arg cpu "$cpu" '.[0].HostConfig |
    .NanoCpus == 250000000 and .Memory == 67108864 and .MemorySwap == 134217728 and
    .CpuShares == 256 and .CpusetCpus == $cpu and .PidsLimit == 32'
  docker inspect "$step" | jq -e '.[0].HostConfig | .NanoCpus == 1000000000 and .PidsLimit == 128'
  nanocl cargo resize "$cargo" --pids-limit -1
  docker inspect "$app" | jq -e '.[0].HostConfig.PidsLimit | . == -1 or . == 0'
  nanocl cargo resize "$cargo" --pids-limit 32
  # Exercise swap-only changes in both directions. On private cgroup v2
  # mounts also verify the effective swap budget, which excludes RAM.
  nanocl cargo resize "$cargo" --memory-swap 192
  docker inspect "$app" | jq -e '.[0].HostConfig | .Memory == 67108864 and .MemorySwap == 201326592'
  if [ "$(docker inspect --format '{{.HostConfig.CgroupnsMode}}' "$app")" = private ] &&
     docker exec "$app" test -f /sys/fs/cgroup/memory.swap.max; then
    [ "$(docker exec "$app" cat /sys/fs/cgroup/memory.swap.max)" = 134217728 ]
  fi
  nanocl cargo resize "$cargo" --memory-swap 64
  docker inspect "$app" | jq -e '.[0].HostConfig | .Memory == 67108864 and .MemorySwap == 67108864'
  run nanocl cargo resize "$cargo" --memory-swap -1
  [ "$status" -ne 0 ]
  [ "$original" = "$(docker inspect --format '{{.Id}} {{.State.StartedAt}}' "$app" "$step")" ]
  docker exec "$step" touch /tmp/release
  timeout 60s nanocl job wait "$job"
  second="$(nanocl job runs "$job" --id "$run_id" --display json |
    jq -er 'select(.Run.State == "Succeeded") | .Steps[1].ContainerId')"
  docker inspect "$second" | jq -e '.[0].HostConfig.PidsLimit == 42'
  nanocl job resize "$job" --step 1 --pids-limit 45
  nanocl job inspect --display json "$job" | jq -e --arg run "$run_id" --arg spec "$pinned" '
    .CurrentRunKey == $run and .SpecKey != $spec and .Spec.Containers[1].HostConfig.PidsLimit == 45'
  nanocl job runs "$job" --id "$run_id" --display json | jq -e --arg spec "$pinned" '
    .Run.SpecKey == $spec and .Spec.Key == $spec and .Run.State == "Succeeded"'
  docker inspect "$second" | jq -e '.[0].HostConfig.PidsLimit == 42'
  nanocl cargo stop "$cargo"
  nanocl cargo resize "$cargo" --pids-limit 48
  docker inspect "$app" | jq -e '.[0] | (.State.Running == false) and .HostConfig.PidsLimit == 32'
  nanocl cargo start "$cargo"
  docker inspect "$app" | jq -e '.[0] | .State.Running and .HostConfig.PidsLimit == 48'
  nanocl state rm -ys "$resize_fixture"
  unset resize_fixture
}

@test "removing a Job Statefile cleans every run and preserves execution history" {
  set -o pipefail
  local job=job-example incarnation key attempt file ids remaining
  local runs=()
  run nanocl state apply -ys ./examples/job_example.yml
  [ "$status" -eq 0 ]

  incarnation="$(nanocl job inspect --display json "$job" | jq -er '.IncarnationKey')"
  for attempt in 1 2 3; do
    if [ "$attempt" -gt 1 ]; then
      nanocl job start "$job"
    fi
    timeout 90s nanocl job wait "$job"
    key="$(nanocl job inspect --display json "$job" | jq -er '.CurrentRunKey')"
    runs+=("$key")
    file="$BATS_TEST_TMPDIR/$key.json"
    nanocl job runs "$job" --id "$key" --display json | jq -S . > "$file"
    jq -e --arg incarnation "$incarnation" '
      .Run.IncarnationKey == $incarnation and .Run.State == "Succeeded" and
      .Operation.Outcome == "completed" and (.Steps | length == 2) and
      all(.Steps[]; .ExitCode == 0 and .StartedAt and .FinishedAt and .ContainerId)
    ' "$file"
    ids="$(docker ps --all --no-trunc --quiet --filter "label=io.nanocl.job.run=$key" |
      sort)"
    [ "$ids" = "$(jq -r '.Steps[].ContainerId' "$file" | sort)" ]
  done
  [ "$(printf '%s\n' "${runs[@]}" | sort -u | wc -l)" -eq 3 ]

  run nanocl state rm -ys ./examples/job_example.yml
  [ "$status" -eq 0 ]
  remaining="$(docker ps --all --no-trunc --filter "label=io.nanocl.job.incarnation=$incarnation" \
    --format '{{.ID}} {{.Label "io.nanocl.job.run"}}')"
  if [ -n "$remaining" ]; then
    printf 'Containers remaining after Job deletion (ID and run):\n%s\n' "$remaining" >&2
    return 1
  fi
  for key in "${runs[@]}"; do
    nanocl job runs "$job" --id "$key" --display json | jq -S . > "$BATS_TEST_TMPDIR/after.json"
    diff -u "$BATS_TEST_TMPDIR/$key.json" "$BATS_TEST_TMPDIR/after.json"
  done
}

build_secret_refresh_init_image() {
  # Use the engine's local base and a distinct image configuration so removing
  # this init image by ID cannot remove the application or shared Alpine image.
  docker buildx build --builder default --pull=false --provenance=false --load \
    --tag "localhost/$secret_fixture:init" - <<DOCKERFILE
FROM localhost/$secret_fixture:app
LABEL nanocl.test.init="$secret_fixture"
DOCKERFILE
}

create_secret_refresh_cargo() {
  secret_fixture="e2e-secret-$1"
  E2E_DIAGNOSTIC_CARGO="global.$secret_fixture"
  E2E_SECRET_DAEMON="$(running_installer_cargo system.ndaemon)"
  # This tag only exists on the runner. A forced pull would fail.
  docker image inspect alpine:latest >/dev/null 2>&1 || docker pull alpine:latest
  docker image tag alpine:latest "localhost/$secret_fixture:app"
  build_secret_refresh_init_image
  nanocl secret create "$secret_fixture-shared-env" env SHARED=v1 RETIRED=v1
  nanocl secret create "$secret_fixture-app-tls" tls --certificate cert-v1 --certificate-key key-v1
  nanocl secret create "$secret_fixture-init-env" env INIT_INPUT=v1
  nanocl secret create "$secret_fixture-app-pull" container-registry fixture app-v1
  nanocl secret create "$secret_fixture-init-pull" container-registry fixture init-v1
  curl --unix-socket /run/nanocl/nanocl.sock --fail --silent --show-error \
    --header 'Content-Type: application/json' --data-binary @- \
    http://localhost/v0.18.0/cargoes >/dev/null <<JSON
{
  "Name": "$secret_fixture",
  "Secrets": ["$secret_fixture-shared-env"],
  "InitContainers": [{
    "Name": "prepare", "Image": "localhost/$secret_fixture:init",
    "ImagePullPolicy": "Never", "ImagePullSecret": "$secret_fixture-init-pull",
    "Secrets": ["$secret_fixture-init-env"],
    "Cmd": ["sh", "-c", "echo \"\$SHARED/\$INIT_INPUT\""]
  }],
  "Containers": [{
    "Name": "app", "Image": "localhost/$secret_fixture:app",
    "ImagePullPolicy": "IfNotPresent", "ImagePullSecret": "$secret_fixture-app-pull",
    "Secrets": ["$secret_fixture-app-tls"], "Cmd": ["sleep", "600"],
    "Healthcheck": {
      "Test": ["CMD-SHELL", "test \"\$SHARED\" != rejected"],
      "Interval": 500000000, "Timeout": 1000000000, "Retries": 1
    }
  }, {
    "Name": "peer", "Image": "localhost/$secret_fixture:app", "Cmd": ["sleep", "600"]
  }]
}
JSON
}

wait_for_secret_deferrals() {
  local since="$1" deadline=$((SECONDS + 60)) logs secret missing
  shift
  while [ "$SECONDS" -lt "$deadline" ]; do
    logs="$(timeout 5s docker logs --since "$since" "$E2E_SECRET_DAEMON" 2>&1)" || return 1
    missing=""
    for secret in "$@"; do
      if [[ "$logs" != *"Deferred secret refresh for Cargo $E2E_DIAGNOSTIC_CARGO after update to secret $secret"* ]]; then
        missing="$secret"
        break
      fi
    done
    [ -z "$missing" ] && return 0
    sleep 1
  done
  echo "Timed out waiting for $E2E_DIAGNOSTIC_CARGO to defer refresh of $missing" >&2
  return 1
}

secret_refresh_init_id() {
  docker ps --all --no-trunc --quiet --filter "label=io.nanocl.c=$E2E_DIAGNOSTIC_CARGO" \
    --filter label=io.nanocl.cargo.role=init
}

secret_refresh_runtime_snapshot() {
  local ids slots
  ids="$(docker ps --all --no-trunc --quiet --filter "label=io.nanocl.c=$E2E_DIAGNOSTIC_CARGO")" || return 1
  # Include every role and any candidate. IDs and start times must survive a
  # failed start, including for the init that has already exited successfully.
  slots="$(docker inspect --type container --format \
    '{{.Id}} {{.Name}} {{.State.Status}} {{.State.StartedAt}} {{.RestartCount}}' $ids)" || return 1
  printf '%s\n' "$slots" | sort
}

wait_for_failed_secret_refresh() {
  local deadline=$((SECONDS + 60))
  until nanocl cargo inspect --display json "$E2E_DIAGNOSTIC_CARGO" |
    jq -es 'length == 1 and (.[0].Status | .Wanted == "start" and .Actual == "fail" and .PrevActual == "updating")' >/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 1
  done
}

wait_for_secret_rollout() {
  local previous="$1" deadline=$((SECONDS + 60))
  until nanocl cargo inspect --display json "$E2E_DIAGNOSTIC_CARGO" | jq -es --arg old "$previous" '
    length == 1 and (.[0] | .Status.Actual == "start" and (.Instances | length == 4 and all(.[];
      .Key != $old and (.Name | endswith(".tmp.c") or endswith(".candidate.c") | not))))' >/dev/null; do
    [ "$SECONDS" -lt "$deadline" ] || return 1
    sleep 1
  done
  running_cargo_container "$E2E_DIAGNOSTIC_CARGO" app app
}

assert_no_secret_refresh_starts() {
  # Container IDs can change on a rollout. The Cargo label includes transient
  # candidates as well as all three roles of the retained generation.
  run timeout 10s docker events --since "$1" --until "$(date -u +%FT%T.%NZ)" \
    --filter type=container --filter "label=io.nanocl.c=$E2E_DIAGNOSTIC_CARGO" \
    --filter event=start --filter event=restart --filter event=unpause --format '{{.Action}}'
  [ "$status" -eq 0 ]
  [ -z "$output" ]
}

@test "secret rotation keeps a stopped Cargo down and materializes current secrets after daemon restart" {
  [ "${NANOCL_E2E_DOCKER_RESTART:-0}" = "1" ] || skip "requires a disposable daemon"
  create_secret_refresh_cargo stopped
  local key="$E2E_DIAGNOSTIC_CARGO" app init init_start init_image since rotated version
  nanocl cargo start "$key"
  app="$(running_cargo_container "$key" app app)"
  init="$(secret_refresh_init_id)"
  init_start="$(docker inspect --format '{{.State.StartedAt}}' "$init")"
  [ "$(docker logs "$init")" = v1/v1 ]
  running_cargo_container "$key" sandbox _sandbox >/dev/null

  nanocl cargo stop "$key"
  init_image="$(docker image inspect --format '{{.Id}}' "localhost/$secret_fixture:init")"
  [ "$init_image" != "$(docker image inspect --format '{{.Id}}' "localhost/$secret_fixture:app")" ]
  docker image rm --force --no-prune "$init_image"
  run docker image inspect "localhost/$secret_fixture:init"
  [ "$status" -ne 0 ]
  # An unchanged, completed Never init needs no image for this start.
  nanocl cargo start "$key"
  [ "$(running_cargo_container "$key" app app)" = "$app" ]
  [ "$(secret_refresh_init_id)" = "$init" ]
  [ "$(docker inspect --format '{{.State.StartedAt}}' "$init")" = "$init_start" ]
  nanocl cargo stop "$key"
  since="$(date -u +%FT%T.%NZ)"
  for version in v2 v3; do
    rotated="$(date -u +%FT%T.%NZ)"
    nanocl secret patch "$secret_fixture-app-tls" tls --certificate "cert-$version" \
      --certificate-key "key-$version" --certificate-client "ca-$version"
    nanocl secret patch "$secret_fixture-init-env" env "INIT_INPUT=$version"
    nanocl secret patch "$secret_fixture-shared-env" env "SHARED=$version"
    wait_for_secret_deferrals "$rotated" "$secret_fixture-app-tls" "$secret_fixture-init-env" "$secret_fixture-shared-env"
  done
  assert_no_secret_refresh_starts "$since"
  nanocl cargo inspect --display json "$key" | jq -e '.Status | .Wanted == "stop" and .Actual == "stop"'

  timeout 40s docker restart --timeout 10 "$E2E_SECRET_DAEMON"
  wait_unix_health /run/nanocl/nanocl.sock http://localhost/v0.0/version
  assert_no_secret_refresh_starts "$since"
  nanocl cargo inspect --display json "$key" | jq -e '.Status | .Wanted == "stop" and .Actual == "stop"'

  # Fail an explicit start after a rotation. Restoring the missing reference
  # must permit retry even though the old mapped containers still exist.
  nanocl secret rm -y "$secret_fixture-init-env"
  run nanocl cargo start "$key"
  [ "$status" -ne 0 ]
  [[ "$output" == *"$secret_fixture-init-env"*"does not exist"* ]]
  assert_no_secret_refresh_starts "$since"
  nanocl secret create "$secret_fixture-init-env" env INIT_INPUT=repaired
  # The same absent image is required now that the init's inputs changed.
  run nanocl cargo start "$key"
  [ "$status" -ne 0 ]
  [[ "$output" == *"replacement container image"* ]]
  [ "$(secret_refresh_init_id)" = "$init" ]
  [ "$(docker inspect --format '{{.State.StartedAt}}' "$init")" = "$init_start" ]
  build_secret_refresh_init_image
  nanocl cargo start "$key"
  app="$(running_cargo_container "$key" app app)"
  [ "$(docker exec "$app" printenv SHARED)" = v3 ]
  run docker exec "$app" printenv RETIRED
  [ "$status" -eq 1 ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.crt")" = cert-v3 ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.key")" = key-v3 ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.ca")" = ca-v3 ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = v3/repaired ]

  # Only the app's TLS input changes, including dropping its optional CA.
  init="$(secret_refresh_init_id)"
  init_start="$(docker inspect --format '{{.State.StartedAt}}' "$init")"
  nanocl cargo stop "$key"
  since="$(date -u +%FT%T.%NZ)"
  nanocl secret patch "$secret_fixture-app-tls" tls --certificate cert-v4 --certificate-key key-v4
  wait_for_secret_deferrals "$since" "$secret_fixture-app-tls"
  assert_no_secret_refresh_starts "$since"
  nanocl cargo start "$key"
  app="$(running_cargo_container "$key" app app)"
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.crt")" = cert-v4 ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.key")" = key-v4 ]
  docker exec "$app" test ! -e "/opt/nanocl.io/secrets/$secret_fixture-app-tls.ca"
  [ "$(secret_refresh_init_id)" = "$init" ]
  [ "$(docker inspect --format '{{.State.StartedAt}}' "$init")" = "$init_start" ]
}

@test "secret rotation preserves never-started intent and refreshes running Cargoes" {
  create_secret_refresh_cargo never-started
  local key="$E2E_DIAGNOSTIC_CARGO" since app old secret stable retained
  since="$(date -u +%FT%T.%NZ)"
  nanocl secret patch "$secret_fixture-shared-env" env SHARED=first-start
  wait_for_secret_deferrals "$since" "$secret_fixture-shared-env"
  assert_no_secret_refresh_starts "$since"
  nanocl cargo inspect --display json "$key" | jq -e '.Status | .Wanted == "create" and .Actual == "create"'
  nanocl cargo start "$key"
  app="$(running_cargo_container "$key" app app)"
  [ "$(docker exec "$app" printenv SHARED)" = first-start ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = first-start/v1 ]

  # Rotate each reference separately to exercise event discovery as well as
  # the production rollout. A completed rollout removes the retained app.
  for secret in "$secret_fixture-app-pull" "$secret_fixture-init-pull" "$secret_fixture-app-tls" "$secret_fixture-init-env"; do
    old="$app"
    case "$secret" in
      *-pull) nanocl secret patch "$secret" container-registry fixture rotated ;;
      *-tls) nanocl secret patch "$secret" tls --certificate live-cert --certificate-key live-key ;;
      *-env) nanocl secret patch "$secret" env INIT_INPUT=live ;;
    esac
    app="$(wait_for_secret_rollout "$old")"
    [ "$app" != "$old" ]
  done
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.crt")" = live-cert ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = first-start/live ]

  # A rejected candidate leaves a complete serving generation marked .tmp.c.
  # An explicit start must reject those rollout identities without touching them.
  stable="$(secret_refresh_runtime_snapshot)"
  [ "$(wc -l <<< "$stable")" -eq 4 ]
  retained="$(sed 's/\.c /.tmp.c /' <<< "$stable")"
  nanocl secret patch "$secret_fixture-shared-env" env SHARED=rejected
  wait_for_failed_secret_refresh
  [ "$(secret_refresh_runtime_snapshot)" = "$retained" ]
  run nanocl cargo start "$key"
  [ "$status" -ne 0 ]
  [[ "$output" == *"$key start failed"* ]]
  [ "$(secret_refresh_runtime_snapshot)" = "$retained" ]
  [ "$(docker exec "$app" printenv SHARED)" = first-start ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = first-start/live ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.crt")" = live-cert ]

  old="$app"
  nanocl secret patch "$secret_fixture-shared-env" env SHARED=recovered
  app="$(wait_for_secret_rollout "$old")"
  [ "$app" != "$old" ]
  [ "$(docker exec "$app" printenv SHARED)" = recovered ]
  [ "$(docker exec "$app" cat "/opt/nanocl.io/secrets/$secret_fixture-app-tls.key")" = live-key ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = recovered/live ]

  # Preflight failure leaves the predecessor under its canonical names. Fix
  # the missing input without a second patch, then start the intact generation.
  stable="$(secret_refresh_runtime_snapshot)"
  nanocl secret rm -y "$secret_fixture-init-env"
  nanocl secret patch "$secret_fixture-shared-env" env SHARED=corrected
  wait_for_failed_secret_refresh
  [ "$(secret_refresh_runtime_snapshot)" = "$stable" ]
  nanocl secret create "$secret_fixture-init-env" env INIT_INPUT=repaired
  nanocl cargo start "$key"
  [ "$(secret_refresh_runtime_snapshot)" = "$stable" ]
  [ "$(docker exec "$app" printenv SHARED)" = recovered ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = recovered/live ]
  nanocl cargo stop "$key"
  nanocl cargo start "$key"
  app="$(running_cargo_container "$key" app app)"
  [ "$(docker exec "$app" printenv SHARED)" = corrected ]
  [ "$(docker logs "$(secret_refresh_init_id)")" = corrected/repaired ]
}

@test "nanocl runs one Cargo replica with shared default networking and published ports" {
  local cargo_key="global.e2e-multi-container"

  run nanocl state apply -ys ./tests/multi_container_networking.yml
  [ "$status" -eq 0 ]

  sandbox_id="$(running_cargo_container "$cargo_key" sandbox _sandbox)"
  server_id="$(running_cargo_container "$cargo_key" app server)"
  client_id="$(running_cargo_container "$cargo_key" app client)"

  app_ids="$(docker ps --no-trunc --quiet \
    --filter "label=io.nanocl.c=${cargo_key}" \
    --filter label=io.nanocl.cargo.role=app)"
  app_count="$(printf '%s\n' "$app_ids" | awk 'NF { count++ } END { print count + 0 }')"
  [ "$app_count" -eq 2 ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$server_id"
  [ "$status" -eq 0 ]
  [ "$output" = "container:${sandbox_id}" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$client_id"
  [ "$status" -eq 0 ]
  [ "$output" = "container:${sandbox_id}" ]

  server_namespace="$(docker exec "$server_id" readlink /proc/self/ns/net)"
  client_namespace="$(docker exec "$client_id" readlink /proc/self/ns/net)"
  [ -n "$server_namespace" ]
  [ "$server_namespace" = "$client_namespace" ]

  server_ip="$(docker exec "$server_id" hostname -i)"
  client_ip="$(docker exec "$client_id" hostname -i)"
  [ -n "$server_ip" ]
  [ "$server_ip" = "$client_ip" ]

  run docker exec "$client_id" sh -c \
    'for attempt in 1 2 3 4 5; do wget -q -T 2 -O - http://127.0.0.1:9000 && exit 0; sleep 1; done; exit 1'
  [ "$status" -eq 0 ]
  [[ "$output" == *"multi-container-ok"* ]]

  run docker inspect --format \
    '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}' \
    "$sandbox_id"
  [ "$status" -eq 0 ]
  [[ "$output" == *"nanoclbr0"* ]]

  run docker inspect --format \
    '{{if .HostConfig.PortBindings}}present{{else}}absent{{end}}' \
    "$sandbox_id"
  [ "$status" -eq 0 ]
  [ "$output" = "present" ]

  run docker inspect --format \
    '{{if .HostConfig.PortBindings}}present{{else}}absent{{end}}' \
    "$server_id"
  [ "$status" -eq 0 ]
  [ "$output" = "absent" ]

  host_port="$(docker inspect --format \
    '{{(index (index .NetworkSettings.Ports "9000/tcp") 0).HostPort}}' \
    "$sandbox_id")"
  [[ "$host_port" =~ ^[0-9]+$ ]]

  run curl --silent --fail --retry 10 --retry-all-errors \
    "http://127.0.0.1:${host_port}"
  [ "$status" -eq 0 ]
  [[ "$output" == *"multi-container-ok"* ]]

  run nanocl state rm -ys ./tests/multi_container_networking.yml
  [ "$status" -eq 0 ]
  assert_no_cargo_containers "$cargo_key"
}

@test "nanocl runs a Cargo in none mode with shared localhost and no external network" {
  local cargo_key="global.e2e-none"

  run nanocl state apply -ys ./tests/cargo_none.yml
  [ "$status" -eq 0 ]

  sandbox_id="$(running_cargo_container "$cargo_key" sandbox _sandbox)"
  server_id="$(running_cargo_container "$cargo_key" app server)"
  client_id="$(running_cargo_container "$cargo_key" app client)"

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$sandbox_id"
  [ "$status" -eq 0 ]
  [ "$output" = "none" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$server_id"
  [ "$status" -eq 0 ]
  [ "$output" = "container:${sandbox_id}" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$client_id"
  [ "$status" -eq 0 ]
  [ "$output" = "container:${sandbox_id}" ]

  run docker inspect --format \
    '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}' \
    "$sandbox_id"
  [ "$status" -eq 0 ]
  [[ "$output" != *"nanoclbr0"* ]]
  [[ "$output" != *"e2e-private"* ]]
  [[ "$output" != *"bridge"* ]]

  run docker exec "$client_id" sh -c \
    'for attempt in 1 2 3 4 5; do wget -q -T 2 -O - http://127.0.0.1:9000 && exit 0; sleep 1; done; exit 1'
  [ "$status" -eq 0 ]
  [[ "$output" == *"cargo-none-ok"* ]]

  run nanocl state rm -ys ./tests/cargo_none.yml
  [ "$status" -eq 0 ]
  assert_no_cargo_containers "$cargo_key"
}

@test "nanocl isolates and routes workloads on a custom network" {
  run docker network inspect e2e-private
  [ "$status" -ne 0 ]

  run nanocl state apply -ys ./tests/network_partitioning.yml
  [ "$status" -eq 0 ]

  run docker network inspect e2e-private
  [ "$status" -eq 0 ]

  api_container="$(running_cargo_container global.e2e-private-api app api)"
  peer_container="$(running_cargo_container global.e2e-private-peer app peer)"
  default_container="$(running_cargo_container global.e2e-default-client app client)"
  assert_no_cargo_role_containers global.e2e-private-api sandbox
  assert_no_cargo_role_containers global.e2e-private-peer sandbox
  assert_no_cargo_role_containers global.e2e-default-client sandbox
  job_container="$(docker ps -aq --filter label=io.nanocl.j=e2e-private-job | head -n 1)"
  [ -n "$job_container" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$api_container"
  [ "$status" -eq 0 ]
  [ "$output" = "e2e-private" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$peer_container"
  [ "$status" -eq 0 ]
  [ "$output" = "e2e-private" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$default_container"
  [ "$status" -eq 0 ]
  [ "$output" = "nanoclbr0" ]

  run docker inspect --format '{{.HostConfig.NetworkMode}}' "$job_container"
  [ "$status" -eq 0 ]
  [ "$output" = "e2e-private" ]

  run docker inspect --format \
    '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}' \
    "$api_container"
  [ "$status" -eq 0 ]
  [[ "$output" == *"e2e-private"* ]]
  [[ "$output" != *"nanoclbr0"* ]]

  run docker inspect --format \
    '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}' \
    "$default_container"
  [ "$status" -eq 0 ]
  [[ "$output" == *"nanoclbr0"* ]]
  [[ "$output" != *"e2e-private"* ]]

  api_address="$(docker inspect --format \
    '{{(index .NetworkSettings.Networks "e2e-private").IPAddress}}' \
    "$api_container")"
  [ -n "$api_address" ]

  run docker exec "$peer_container" sh -c \
    "for attempt in 1 2 3 4 5; do wget -q -T 2 -O - 'http://${api_address}:9000' && exit 0; sleep 1; done; exit 1"
  [ "$status" -eq 0 ]

  run docker exec "$default_container" \
    wget -q -T 2 -O - "http://${api_address}:9000"
  [ "$status" -ne 0 ]

  run curl --silent --fail --unix-socket /run/nanocl/nanocl.sock \
    http://localhost/v0.18.0/networks
  [ "$status" -eq 0 ]
  [[ "$output" == *'"Name":"e2e-private"'* ]]

  ncproxy_container="$(running_cargo_container system.ncproxy app ncproxy)"
  node_name="$(docker inspect --format \
    '{{range .Config.Env}}{{println .}}{{end}}' "$ncproxy_container" | \
    sed -n 's/^NANOCL_NODE=//p' | head -n 1)"
  [ -n "$node_name" ]

  run curl --silent --fail --unix-socket /run/nanocl/nanocl.sock \
    "http://localhost/v0.18.0/networks/${node_name}.e2e-private/inspect"
  [ "$status" -eq 0 ]
  [[ "$output" == *'"Key":"'"${node_name}"'.e2e-private"'* ]]

  gateway="$(docker network inspect --format '{{(index .IPAM.Config 0).Gateway}}' e2e-private)"
  [ -n "$gateway" ]

  compiled_gateway="$(docker inspect --format \
    '{{range .Config.Env}}{{println .}}{{end}}' "$peer_container" | \
    sed -n 's/^E2E_INTERNAL_GATEWAY=//p')"
  [ "$compiled_gateway" = "$gateway" ]

  run docker inspect --format \
    '{{range .HostConfig.Dns}}{{println .}}{{end}}' "$peer_container"
  [ "$status" -eq 0 ]
  [ "$output" = "$gateway" ]

  run curl --silent --show-error --fail --retry 10 --retry-all-errors \
    --retry-delay 1 --retry-max-time 30 --connect-timeout 2 --max-time 5 \
    --header 'Host: network-partitioning.nanocl.test' "http://${gateway}"
  [ "$status" -eq 0 ]

  run docker exec "$peer_container" sh -c \
    'wget -q -T 5 -O - --header="Host: network-partitioning.nanocl.test" "http://${E2E_INTERNAL_GATEWAY}"'
  [ "$status" -eq 0 ]

  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"

  sleep 11
  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"

  run nanocl state apply -ys \
    ./tests/network_partitioning_dns_secondary.yml
  [ "$status" -eq 0 ]
  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"
  assert_dns_address \
    "$peer_container" network-partitioning-secondary.nanocl.test "$gateway"

  run nanocl state apply -ys \
    ./tests/network_partitioning_dns_secondary_updated.yml
  [ "$status" -eq 0 ]
  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"
  assert_dns_address \
    "$peer_container" network-partitioning-secondary-updated.nanocl.test \
    192.0.2.42
  assert_dns_missing \
    "$peer_container" network-partitioning-secondary.nanocl.test

  run nanocl state rm -ys ./tests/network_partitioning_dns_secondary.yml
  [ "$status" -eq 0 ]
  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"
  assert_dns_missing \
    "$peer_container" network-partitioning-secondary-updated.nanocl.test

  run nanocl cargo restart system.ncdns
  [ "$status" -eq 0 ]
  assert_dns_address \
    "$peer_container" network-partitioning.nanocl.test "$gateway"

  run nanocl state rm -ys ./tests/network_partitioning.yml
  [ "$status" -eq 0 ]

  assert_no_cargo_containers global.e2e-private-api
  assert_no_cargo_containers global.e2e-private-peer
  assert_no_cargo_containers global.e2e-default-client

  run docker network inspect e2e-private
  [ "$status" -eq 0 ]
}

@test "ncproxy and ncdns recover changed addresses after Docker restarts" {
  # This restarts the host Docker service. CI opts in on its disposable runner;
  # local runs must explicitly opt in on a dedicated test host as well.
  [ "${NANOCL_E2E_DOCKER_RESTART:-0}" = "1" ] || \
    skip "set NANOCL_E2E_DOCKER_RESTART=1 on a dedicated Docker test host"
  run sudo -n systemctl is-active docker
  [ "$status" -eq 0 ]
  run docker info --format '{{.LiveRestoreEnabled}}'
  [ "$status" -eq 0 ]
  [ "$output" = "false" ]

  run docker network create --subnet 192.0.2.0/24 --gateway 192.0.2.1 \
    e2e-routing-recovery
  [ "$status" -eq 0 ]
  run nanocl state apply -ys ./tests/routing_recovery.yml
  [ "$status" -eq 0 ]
  E2E_DIAGNOSTIC_CARGO=global.e2e-routing-backend
  local backend old_address old_started_at new_started_at new_address
  backend="$(running_cargo_container global.e2e-routing-backend app backend)"
  old_address="$(docker inspect --format \
    '{{(index .NetworkSettings.Networks "e2e-routing-recovery").IPAddress}}' "$backend")"
  [ -n "$old_address" ]
  old_started_at="$(docker inspect --format '{{.State.StartedAt}}' "$backend")"
  run curl --silent --fail --retry 20 --retry-all-errors \
    --retry-delay 1 --retry-max-time 60 --connect-timeout 2 --max-time 5 \
    --header 'Host: routing-recovery.nanocl.test' http://127.0.0.1:18080
  [ "$status" -eq 0 ]
  [ "$output" = "routing-recovery-ok" ]
  assert_dns_address "$backend" routing-recovery.nanocl.test 192.0.2.1 192.0.2.1

  # Inspect and history must stay byte-for-byte equal: recovery is not a
  # resource mutation and must not add a revision or rewrite dynamic selectors.
  local resource view index=0
  local snapshots=()
  for resource in e2e-routing-proxy e2e-routing-dns; do
    for view in inspect histories; do
      run curl --silent --show-error --fail --max-time 5 \
        --unix-socket /run/nanocl/nanocl.sock \
        "http://localhost/v0.18.0/resources/${resource}/${view}"
      [ "$status" -eq 0 ]
      snapshots+=("$output")
    done
  done

  E2E_RECOVERY_DAEMON="$(running_installer_cargo system.ndaemon)"
  E2E_RECOVERY_PROXY="$(running_cargo_container system.ncproxy app ncproxy)"
  E2E_RECOVERY_DNS="$(running_cargo_container system.ncdns app ncdns)"
  E2E_RECOVERY_DAEMON_POLICY="$(docker inspect --format \
    '{{.HostConfig.RestartPolicy.Name}}{{if eq .HostConfig.RestartPolicy.Name "on-failure"}}:{{.HostConfig.RestartPolicy.MaximumRetryCount}}{{end}}' \
    "$E2E_RECOVERY_DAEMON")"
  [ -n "$E2E_RECOVERY_DAEMON_POLICY" ]
  run docker update --restart=no "$E2E_RECOVERY_DAEMON"
  [ "$status" -eq 0 ]
  run timeout 30s docker stop --timeout 10 "$E2E_RECOVERY_DAEMON"
  [ "$status" -eq 0 ]
  run timeout 30s docker stop --timeout 10 "$E2E_RECOVERY_PROXY" "$E2E_RECOVERY_DNS"
  [ "$status" -eq 0 ]

  # Force different addresses instead of depending on Docker's allocation
  # order. Keep the same backend container and canonical Statefile resources.
  run docker network disconnect e2e-routing-recovery "$backend"
  [ "$status" -eq 0 ]
  run docker network rm e2e-routing-recovery
  [ "$status" -eq 0 ]
  run docker network create --subnet 198.51.100.0/24 --gateway 198.51.100.1 \
    e2e-routing-recovery
  [ "$status" -eq 0 ]
  run docker network connect --ip 198.51.100.2 e2e-routing-recovery "$backend"
  [ "$status" -eq 0 ]
  run timeout 90s sudo -n systemctl restart docker
  [ "$status" -eq 0 ]
  run ensure_containers_running "$backend" "$E2E_RECOVERY_PROXY" "$E2E_RECOVERY_DNS"
  [ "$status" -eq 0 ]
  run docker inspect --format '{{.State.Running}}' "$E2E_RECOVERY_DAEMON"
  [ "$status" -eq 0 ]
  [ "$output" = "false" ]
  run docker inspect --format '{{.State.StartedAt}}' "$backend"
  [ "$status" -eq 0 ]
  [ "$output" != "$old_started_at" ]
  new_started_at="$output"
  new_address="$(docker inspect --format \
    '{{(index .NetworkSettings.Networks "e2e-routing-recovery").IPAddress}}' "$backend")"
  [ "$new_address" = "198.51.100.2" ]
  [ "$new_address" != "$old_address" ]
  wait_unix_health /run/nanocl/proxy.sock http://localhost/health
  wait_unix_health /run/nanocl/dns.sock http://localhost/health

  # The backend start event has already happened while nanocld was offline.
  # Neither a Statefile reapply nor a workload restart may repair the routes.
  run ensure_containers_running "$E2E_RECOVERY_DAEMON"
  [ "$status" -eq 0 ]
  wait_unix_health /run/nanocl/nanocl.sock http://localhost/v0.0/version
  run timeout 100s curl --silent --fail --retry 90 --retry-all-errors \
    --retry-delay 1 --retry-max-time 90 --connect-timeout 2 --max-time 5 \
    --header 'Host: routing-recovery.nanocl.test' http://127.0.0.1:18080
  [ "$status" -eq 0 ]
  [ "$output" = "routing-recovery-ok" ]
  assert_dns_address "$backend" routing-recovery.nanocl.test 198.51.100.1 198.51.100.1 90

  # Controllers must also recover independently while nanocld stays available.
  # The backend remains untouched, so a Cargo lifecycle event cannot help.
  run timeout 40s docker restart --timeout 10 "$E2E_RECOVERY_PROXY" "$E2E_RECOVERY_DNS"
  [ "$status" -eq 0 ]
  wait_unix_health /run/nanocl/proxy.sock http://localhost/health
  wait_unix_health /run/nanocl/dns.sock http://localhost/health
  run timeout 100s curl --silent --fail --retry 90 --retry-all-errors \
    --retry-delay 1 --retry-max-time 90 --connect-timeout 2 --max-time 5 \
    --header 'Host: routing-recovery.nanocl.test' http://127.0.0.1:18080
  [ "$status" -eq 0 ]
  [ "$output" = "routing-recovery-ok" ]
  assert_dns_address "$backend" routing-recovery.nanocl.test 198.51.100.1 198.51.100.1 90

  # Change only the endpoint while the daemon and its event stream stay alive.
  # Network connect/disconnect does not refresh the process observation, so the
  # periodic inventory must repair this address without a Cargo start event.
  local daemon_started_at
  daemon_started_at="$(docker inspect --format '{{.State.StartedAt}}' "$E2E_RECOVERY_DAEMON")"
  run docker network disconnect e2e-routing-recovery "$backend"
  [ "$status" -eq 0 ]
  run docker network connect --ip 198.51.100.3 e2e-routing-recovery "$backend"
  [ "$status" -eq 0 ]
  run docker inspect --format \
    '{{(index .NetworkSettings.Networks "e2e-routing-recovery").IPAddress}}' "$backend"
  [ "$status" -eq 0 ]
  [ "$output" = "198.51.100.3" ]
  run timeout 370s curl --silent --fail --retry 360 --retry-all-errors \
    --retry-delay 1 --retry-max-time 360 --connect-timeout 2 --max-time 5 \
    --header 'Host: routing-recovery.nanocl.test' http://127.0.0.1:18080
  [ "$status" -eq 0 ]
  [ "$output" = "routing-recovery-ok" ]
  run docker inspect --format '{{.State.StartedAt}}' "$E2E_RECOVERY_DAEMON"
  [ "$status" -eq 0 ]
  [ "$output" = "$daemon_started_at" ]
  run docker inspect --format '{{.State.StartedAt}}' "$backend"
  [ "$status" -eq 0 ]
  [ "$output" = "$new_started_at" ]
  [ "$(running_cargo_container global.e2e-routing-backend app backend)" = "$backend" ]
  for resource in e2e-routing-proxy e2e-routing-dns; do
    for view in inspect histories; do
      run curl --silent --show-error --fail --max-time 5 \
        --unix-socket /run/nanocl/nanocl.sock \
        "http://localhost/v0.18.0/resources/${resource}/${view}"
      [ "$status" -eq 0 ]
      [ "$output" = "${snapshots[$index]}" ]
      index=$((index + 1))
    done
  done
}

@test "nanocl rejects an invalid Statefile" {
  run nanocl state apply -ys ./tests/invalid_statefile.yaml
  [ "$status" -ne 0 ]
}
