# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.20.0] - unreleased

### Breaking

- SQLite replaces CockroachDB. Each daemon owns
  `<state-dir>/store/nanocl.sqlite3` on a local filesystem. There is no import
  from earlier releases. Export your configuration and back up workload data
  before starting with a fresh state directory and reapplying Statefiles.
- Remove `--store-addr` and `--node` from startup commands. Shared storage and
  cluster joins are no longer supported. Unknown keys in `nanocl.conf`,
  including `store_addr`, now prevent startup.
- API timestamps now include the UTC designator `Z`. The Rust client models
  use `DateTime<Utc>`. Log queries still use signed Unix seconds for `since`
  and `until`.

### Changed

- The daemon clears expired locks and prunes events and metrics after 30 days.
- Date-only filters mean midnight UTC. Timestamp filters require an offset.
  Predicates with unknown fields or invalid dates match no rows.
- Collect CPU, memory, swap, disk, and network metrics directly in `nanocld`
  every 10 seconds, preserving the `nanocl.io/metrs` format.

## [0.19.0] - 2026-12-31

### Breaking

- The VM, Cargo, and Job operation and incarnation schemas require a fresh
  cluster recreated from Statefiles. Existing schemas and runtimes are not
  backfilled or adopted, and overlapping old and new daemons are unsupported.
- VMs require an IPv4-only Docker bridge with external connectivity and a
  compatible `nanocl-qemu` image advertising `io.nanocl.vm-runtime-api=0.19`,
  `io.nanocl.vm-qmp=1` and `io.nanocl.vm-resize=1`.
- Jobs reject individual step stop, restart and kill requests. To rerun a Job,
  stop the current run, wait for it to finish and start a new one. Job wait
  streams now include a terminal run result and reject `next-exit` and `removed`.

### Added

- VM provisioning on Docker bridge networks with persistent guest MAC
  addresses, isolated DHCP, optional cloud-init user data, and an operator
  console. A stable MAC does not reserve an IP across runtime replacement.
  Custom user data is stored in VM specifications and history and appears in
  the interactive Statefile apply preview; `state diff` redacts it.
- `POST /vms/{key}/resize` adds vCPUs and RAM through QEMU's private QMP
  socket without stopping the guest. Set `HostConfig.MaxCpu` and
  `HostConfig.MaxMemory` above the initial allocation to reserve room for
  growth. RAM increases use 128 MiB increments. Live shrinking is unsupported.
  Supply `ExpectedSpecKey` to reject a stale resize with HTTP 409 before
  modifying the VM.
- CPU and RAM changes update the restart configuration and create a database
  revision with the observed totals. `GET /vms/{key}/resources` sets
  `Persistent` to true when both match QEMU. After a partial failure, inspect the
  allocation and retry the same totals to repair persistence.
- Live boot disk growth for supported raw and qcow2 images. The new capacity
  is stored in the image. Guest partitions and filesystems need separate
  expansion.
- VM status reports QEMU execution state. By default, stop, restart,
  replacement and deletion wait for ACPI shutdown. A timeout returns
  HTTP 504 on the dedicated stop and restart endpoints.
- Persisted VM, Cargo, and Job operations with conservative recovery of
  interrupted work based on confirmed runtime state.
- Job configuration revisions and retained execution and step outcomes, with
  Job and VM configuration history and revert APIs.
- Job runs use fresh containers and pin the configuration they started with.
  A pending or running execution, including one with an unknown outcome,
  blocks overlapping starts. Recovery never replays a step.
- Job logs follow the current run. Retained execution history includes step
  results and exit codes when available. Docker still manages log retention.
- Optional `IpAddress` in process list and inspection responses, resolved from
  stored network state, including shared container networks and IPv6.

### Changed

- Migrate the networking stack to ntex 4.13 and require Rust 1.101.0 for builds.
- Refresh Rust dependencies to their latest compatible stable releases.
- Upgrade `metrsd_client` to 0.6.0 for ntex 4 runtime compatibility.
- VM PATCH merges supplied host settings and replaces the runtime. Only
  the dedicated resize endpoint changes a running VM's allocation in place.
- Lifecycle events identify the affected workload and operation. Cargo
  diagnostics retain missing Secret names, image pull failures, init exit
  codes, failed health checks and readiness timeouts.
- Newly created Cargo processes use readable, sanitized application and init
  container names, and a `sandbox` label for sandbox processes.

### Fixed

- Restore group access to the default Unix socket on every daemon restart.
- Report event stream overflow to slow subscribers after delivering queued
  events. Keep conditional watches open until all conditions match.
- Keep stopped Cargoes stopped across Secret rotation. Check for stale
  credentials before reusing stopped containers on the next start.
- Resume paused Cargo containers on start and allow interrupted Cargo deletion
  to be retried once the daemon confirms the runtime state.
- Clean up containers from all retained runs of a Job on deletion, replacement
  or TTL expiry. Keep execution history and allow retries if cleanup fails.
- Convert CPU usage percentages to ratios before checking available cores,
  utilization caps and node placement scores.
- Refresh aggregate Cargo readiness and VM status after missed Docker events.
  An interrupted VM stop now settles once the daemon confirms the runtime
  has stopped or been removed.
- Coalesce Docker events for a busy Cargo into one waiting readiness check.
  Preserve all candidate IDs and removals across failed database lookups.
  Let a Cargo lifecycle request wait for an in-flight check.
  Local and delegated requests return HTTP 504 if the wait expires.
  Competing mutations still return HTTP 409.
- Retry busy installer adoption without blocking other startup recovery.
- Recheck Cargo readiness on container removal even if deleting the Process
  row fails. Retry mapped recovery events when removal is uncertain.
- Notify controllers when Docker networks change or disappear so DNS rules
  can pick up new gateways and ncproxy can withdraw obsolete listeners
  even when no Process changed.
- Include Secret writes in the next inventory notification so ncproxy can
  recover missed certificate changes. Skip notifications when another
  handler already removed the stale Job records.
- After a daemon restart, mark an abandoned Cargo update as interrupted when
  the previous generation is intact and serving. Recovery leaves those containers
  running and preserves the requested specification for an explicit retry.
- Stop old Cargo init containers before replacement and settle failed updates
  only after confirming cleanup and the previous runtime's state.
- Restore persisted Job schedules at startup after listeners are ready, and
  roll back unpublished Jobs when schedule setup fails. If global schedule
  restoration fails, the API remains available with scheduling disabled.
- Correlate lifecycle completion and errors with the accepted operation.
- Preserve selected node ordering during capacity-based placement and retain
  Resource ownership through controller application and publication.
- Scope process statistics by workload kind as well as resource key,
  preventing cargoes and VMs with the same key from sharing stats results.

## [0.18.1] - 2026-09-26

### Security

- Fix cron job injection through `JobPartial.schedule` by validating schedules
  before persistence and crontab construction with the dependency-free parser
  in `nanocl_stubs`. Reject control characters, extra commands, and malformed
  cron expressions. Reported by [@muhammadam11n](https://github.com/muhammadam11n)
- Fix job name path traversal that could write TLS secrets outside their
  intended directory. Validate job names and secret path components, and
  check directory confinement before writing secrets or changing permissions.
  Reported by [@wsparks-vc](https://github.com/wsparks-vc)


## [0.18.0] - 2026-09-05

### Added

- Docker daemon background thread health check to restart nanocld if docker is not reachable.
- Durable Cargo replicas with named application and ordered init containers.
  Multi-container replicas share a sandbox network namespace, while a
  single-application replica runs directly without a sandbox.
- Health-aware cargo rollouts: wait for replacement containers to become healthy before removing previous instances, and restore the previous instances when a replacement becomes unhealthy.
- Process-scoped exec and kill APIs for one concrete container.
- Persisted Docker network discovery, inspection APIs, and automatic creation
  of missing named bridge networks used by workloads.
- Persist CockroachDB TLS certificate, private-key and CA PEM values instead of filesystem paths; readable legacy path records are migrated at daemon startup.
- Node placement and resource requirements for cargoes, and commands to start or delete a cargo on a specific node.

### Changed

- **Breaking:** The Cargo API and Statefile model now use named `Containers` and
  ordered `InitContainers`, an integer `Replicas` field, and Cargo-owned
  network mode, port bindings, hostname, and DNS settings. The former
  single-container shape and replication modes were removed.
- **Breaking:** Namespaced Cargo and VM APIs now require canonical
  `{namespace}.{name}` resource keys, and managed process identities use that
  ordering.
- **Breaking:** Job status and timestamps moved out of `Spec` to top-level
  fields in job, summary, and inspection responses.
- VM image preparation now uses an optional init container and a full local
  image path in the VM specification.
- The installer runs proxy and DNS controllers with their embedded Nginx and
  dnsmasq data planes instead of separate `nproxy` and `ndns` containers.

### Removed

- Cargo-scoped exec endpoints and daemon-managed VM image APIs.

### Fixed

- Persisted replica/process mappings and startup reconstruction now recover
  managed Cargo topology, including direct single-container and shared-sandbox
  replicas, after daemon or installer bootstrap.
- Container updates now apply changed host-port bindings.
- `$$INTERNAL_GATEWAY` resolves from the workload's effective custom network
  instead of always using the default bridge gateway.
- TLS secret mounts reject unsafe names and use private directory and file
  permissions.

## [0.17.0] - 2025-09-12

### Added

- Endpoint `GET /process/{name}/stats` to get process stats by it's name by [n0tank3sh](https://github.com/n0tank3sh)
- Save database cert into a secret for multinode exchange and sync.
- Distributed mutex lock to avoid node to run the same task at the same time.

## [0.16.3] - 2025-03-14

### Fixed

- Fix docker event error handling when an container die
- Fixed vulnerability that allowed deletion of critical namespaces (global and system) by [n0tank3sh](https://github.com/n0tank3sh)

## [0.16.2] - 2024-11-24

### Changed

- Use of ntex-util 2.6.1 to remove debug print

## [0.16.1] - 2024-11-23

### Changed

- Use of nanocld_client 0.16.1 with better ssl/tls handling
- Dependencies update

## [0.16.0] - 2024-11-01

### Added

- Mount tls secret inside cargo
- Load environment secret inside init cargo and job
- Inject data on cargo such as $$INTERNAL_GATEWAY

### Changed

- Removed network to namespace binding

### Fixed

- Missing metadata in job spec
- Better event error handling
- Init container was using wrong network and couldn't be started
- Init container status
- Init container now run every time a cargo is started
- Status when stopping an living object (cargo, vm, job)

## [0.15.0] - 2024-06-11

### Core

- Update ntex to version 2

### Added

- `--store-addr` options from the command line to specify the store address
- Endpoint `GET /metrics/{key}/inspect` to get details about a metric
- Endpoint `GET /event/{key}/inspect` to get details about an event
- Generic RepositoryCountBy interface
- Endpoint `GET /metrics/count` to get the number of metrics
- status field for VmSummary, CargoSummary
- Better generic filter to sql filter
- Indexes for all sql schema
- Filter query by dates
- Updating a secret now trigger an update for related cargoes

### Fixed

- Removing a job with a running process will now stop the process before removing the job
- Patch a restarting cargo was not working and returning an error
- Create network namespace if not existing when inspecting a listing namespaces

### Changed

- The path to inspect a resource `GET /resources/{name}` is now `GET /resources/{name}/inspect`

## [0.14.0] - 2024-05-08

### Changed

- New event system
- Download image in background
- Queu task for process object (job, cargo, vm)
- Object process status
- ImagePullPolicy option to always pull the image or only if it doesn't exists
- ImagePullSecret option for private registry

### Fixed

- Send correct event when updating a secret and a resource
- Replication feature

## [0.13.0] - 2023-12-28

### Changed

- Removed state apply and remove endpoints.

### Fixed

- Secret creation when using native kind.
- Resource kind was saved with it's version.
- Openssl linking.

### Added

- Processes with generic filter from the endpoint.


## [0.12.0] - 2023-12-22

### Added

- SSL/TLS connection to the store (db).
- StateApplyQuery with reload option to skip diff.
- Job to run a command as container.
- Job schedule to run job at scheduler interval like a cron.
- Process to save container state and reduce repeated code.
- Generic filter on find and find_one for all models.
- Better versionning middleware that return the version.
- Cleaner code and data structure in general
- Stabilize spec with modification on Kind and Version handling and history of object

## Changed

- Event datastructure

## [0.11.0] 2023-11-06

### Added

- Filter by kind, existing key and contains for data and metadata of a secret. [@anonkey](https://github.com/anonkey)
- Filter by existing key and contains for data and metadata of a resource.
- InitContainer to Cargo, to run a command before creating the cargo.

## [0.10.0] - 2023-10-04

### Changed

- split exec_cargo in create_exec start_exec [@anonkey](https://github.com/anonkey)

### Added

- inspect_exec endpoint [@anonkey](https://github.com/anonkey)
- stats_cargo endpoint
- metadata attribute for vm cargo and resource
- secret model for sensitive data, env variable or ssl certificate

### Removed

- exec_cargo endpoint [@anonkey](https://github.com/anonkey)

## [0.9.1] - 2023-07-15

### Added

- Log tcp/udp request by [@Narayanbhat166](https://github.com/Narayanbhat166)

### Fixed

- Virtual image sync naming

## [0.9.0] - 2023-07-04

### Added

- Cargo scale endpoint on `PATCH /cargoes/{Name}/scale` to scale up or down a Cargo.
- Sync VM image directory to nanocld system by [@tyrone-wu](https://github.com/tyrone-wu)
- Acceptance of `VirtualMachine` type for state files by [@tyrone-wu](https://github.com/tyrone-wu)

### Fixed

- VM runtime with default to latest `nanocl-qemu` image
- Removed useless devices bindings to start a VM

### Changed

- State apply and remove event

## [0.8.0] - 2023-06-03

### Changed

- Cargo instances handling with `FutureUnordored`
- Better state apply and remove with `FutureUnordored` by [@cszach](https://github.com/cszach)
- Resource `Custom` renamed to `Kind` and allow custom url for hook by [@CreepyPvP](https://github.com/CreepyPvP)

### Fixed

- Unix socket permission when rebooting

## [0.7.0] - 2023-05-22

### Changed

- Vm runtime image to `ghcr.io/next-hat/nanocl-qemu:7.1.0.0`
- Better state messages

### Added

- Endpoint to restart a cargo
- Statefile use Kind instead of Type
- Replication `Static` that can allow development tests

### Fixed

- Rename reset to revert
- Missing `created_at` field for resources
- Order by `created_at` by default for resources

## [0.6.1] - 2023-05-14

### Fixed

- Patch a cargo when he is restarting

## [0.6.0] - 2023-05-05

### Added

- Add latest version in openapi
- HEAD /\_ping method from computed version in url
- GET /version method from computed verion in url
- Metrics listing by `kind`
- Namespace filter by ilike `%Name%` and by `limit` and `offset`
- Open Cors policy
- OPTIONS endpoints for browser compatibility with Cors
- State apply and revert return a stream
- Option to force remove a cargo by [@CreepyPvP](https://github.com/CreepyPvP)
- Cargo logs options `follow` | `tail` | `until` | `since` | `timestamps` by [@CreepyPvP](https://github.com/CreepyPvP)
- Cargo filter by ilike `%Name%` and by `limit` and `offset` by [@CreepyPvP](https://github.com/CreepyPvP)
- Better controller definition with version
- GET /info now return information about daemon configuration

### Fixed

- Cargo logs return type if `stream`
- Image name

### Refactor

- Better error handling

## [0.5.0] - 2023-04-15

### Added

- Namespace network information
- Upgrade ncproxy to 0.3
- Upgrade nproxy to 1.23.4.0
