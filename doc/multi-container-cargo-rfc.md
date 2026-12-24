# RFC: Multi-container Cargo

Status: Implemented

Last updated: 2026-08-22

## 1. Purpose

This RFC defines Nanocl's multi-container Cargo model and the invariants that
must be preserved by public declarations, persistence, runtime reconciliation,
Docker-event reduction, and Cargo lifecycle commands.

A Cargo is a replicated group of named application containers. Each replica
may also contain ordered init containers and, except in Cargo-level host
network mode, an internal network sandbox. Containers in the same sandbox use
one network namespace and communicate over localhost.

This document describes the implemented contract. It supersedes the original
pre-implementation multi-container Cargo audit.

## 2. Design goals

- Allow one Cargo replica to run multiple named application containers.
- Preserve an ordered init-container phase for every replica.
- Give each non-host replica one stable network identity.
- Keep the authored declaration separate from Docker-effective and observed
  configuration.
- Give replicas and their logical processes durable identities independent of
  Docker container IDs and generated names.
- Keep the generic process model usable by Cargoes, Jobs, and VMs.
- Make readiness depend on the complete essential application topology.
- Preserve retained workloads when a safe update candidate fails.

The design does not introduce a general container dependency graph, shared
PID/IPC/UTS namespace model, Kubernetes-compatible workload API, or ambiguous
Cargo-scoped raw process identity.

## 3. Public declaration

The canonical declaration types are `CargoSpec`, `ContainerSpec`,
`CargoSpecRevision`, and `CargoSpecPatch` in
[`crates/nanocl_stubs/src/cargo_spec.rs`](../crates/nanocl_stubs/src/cargo_spec.rs).

`ContainerSpec` is deliberately flattened. Nanocl-owned fields such as `Name`,
`Essential`, and `Secrets` appear beside the typed Bollard container fields
such as `Image`, `Cmd`, `Env`, and `HostConfig`.

```yaml
ApiVersion: v0.18
Namespace: example

Cargoes:
- Name: web
  Replicas: 1
  PortBindings:
    "8080/tcp":
    - HostIp: 127.0.0.1
      HostPort: "8080"
  Secrets:
  - shared-settings
  InitContainers:
  - Name: prepare
    Image: busybox:1.36
    Cmd:
    - sh
    - -c
    - test -d /data
    HostConfig:
      Binds:
      - app-data:/data
  Containers:
  - Name: api
    Image: example/api:1
    Env:
    - LISTEN=0.0.0.0:8080
    HostConfig:
      Binds:
      - app-data:/data
  - Name: metrics
    Essential: false
    Image: example/metrics:1
    Env:
    - API=http://127.0.0.1:8080
```

### 3.1 Cargo fields

| Field | Contract |
|---|---|
| `Name` | Required Cargo name. |
| `Metadata` | Optional user metadata. |
| `Replicas` | Durable replica count. Defaults to one and must be at least one. |
| `NetworkMode` | Optional Cargo-owned Docker network mode. |
| `PortBindings` | Optional Cargo-owned Bollard `PortMap`. |
| `Secrets` | Secrets inherited by every declared app and init container. |
| `Placement` | Existing node-placement policy. |
| `ResourceRequirement` | Existing scheduling requirements. |
| `InitContainers` | Ordered init-container declarations. Defaults to empty. |
| `Containers` | Required nonempty application-container declarations. |

### 3.2 Container fields

| Field | Contract |
|---|---|
| `Name` | Required logical name, unique across app and init collections. |
| `Essential` | Whether the application participates in replica readiness. Defaults to `true`. Init containers must remain essential. |
| `Secrets` | Secrets injected only into this container. Defaults to empty. |
| `ImagePullSecret` | Optional registry credential for this container image. |
| `ImagePullPolicy` | Per-container pull policy. Defaults to `IfNotPresent`. |
| Other fields | Strictly decoded Bollard container `Config` fields. `Image` is required. |

The exact logical name `_sandbox` is reserved for Nanocl's internal sandbox.
Names such as `sandbox` and `_sandbox-helper` are not reserved by this rule.

Application and init names share one namespace and must not be duplicated. At
least one application must be essential. Unknown outer or nested Bollard fields
are rejected instead of being silently ignored.

`CargoSpec`, stored `CargoSpecRevision` declarations, and a complete spec
produced by applying `CargoSpecPatch` all use the same semantic validation.
Patch collections replace their complete corresponding collection; PATCH does
not merge individual container entries.

## 4. Network topology

The Cargo network mode determines whether a replica has a sandbox and how a
container with no explicit override is compiled.

| Cargo `NetworkMode` | Sandbox | Default app/init effective mode |
|---|---:|---|
| omitted or `nanoclbr0` | Yes | `container:<sandbox-id>` |
| custom network | Yes | `container:<sandbox-id>` |
| `bridge` or `default` | Yes | `container:<sandbox-id>` |
| `none` | Yes | `container:<sandbox-id>` |
| `host` | No | `host` |

An omitted mode uses Nanocl's default network. A custom network is validated
and ensured through Nanocl's existing network handling. Cargo-level
`container:<id>` is forbidden because declarations cannot depend on an
ephemeral Docker process.

A sandbox-backed replica shares only its network namespace. Nanocl does not
implicitly share PID, IPC, UTS, cgroup, or user namespaces. The `none` Cargo
mode still creates a sandbox: its containers share localhost with each other
but have no external network attachment.

A declared app or init container may explicitly set
`HostConfig.NetworkMode` to `host` or `none`. Such a container does not join
the Cargo sandbox. Other per-container network modes are rejected.

Docker fields that conflict with `container:<sandbox-id>` are rejected before
Docker mutation. This includes container-owned hostname, MAC address, exposed
ports, DNS settings, extra hosts, and links. Raw per-container port bindings,
publish-all-ports, auto-remove, and user-authored `container:<id>` namespace
references are also forbidden.

## 5. Port ownership

Host port bindings belong to the Cargo, not to an individual application.
Nanocl installs the Cargo `PortBindings` and matching exposed-port keys on the
sandbox. Every application in the shared network namespace can bind the
container port, so application authors must avoid internal listener conflicts.

Cargo port bindings are invalid with Cargo-level `host` or `none`. Keys must
use `<port>/<tcp|udp|sctp>`, and explicit host ports must be valid numeric
ports. Dynamic host ports remain supported through an empty or zero host-port
value.

The current local runtime rejects multiple replicas assigned to one node when
the Cargo declares a fixed host port. Docker remains authoritative for
conflicts with processes not managed by Nanocl.

## 6. Declared and effective configuration

The authored Cargo revision is desired state. Runtime compilation always works
on a clone and must not write injected Docker values back into the revision.

The pure compiler in
[`bin/nanocld/src/utils/container/cargo_compiler.rs`](../bin/nanocld/src/utils/container/cargo_compiler.rs)
owns:

- the effective Docker network mode;
- Cargo identity, replica, role, logical-container, and essential labels;
- Nanocl runtime environment variables;
- application restart-policy defaults;
- Cargo port installation on the sandbox;
- `$$INTERNAL_GATEWAY` expansion in the effective configuration; and
- rejection of user labels and environment variables reserved by Nanocl.

Cargo-level secrets are inherited by every app and init declaration.
Container-level secrets are added only to that container. The sandbox receives
neither application secrets nor application configuration.

The three representations remain distinct:

1. authored `CargoSpec` persisted in spec history;
2. ephemeral Docker configuration produced by the Cargo compiler; and
3. Docker inspect observations stored with concrete generic processes.

## 7. Durable runtime identity

A Cargo replica is not a Docker container. It is a stable UUID plus a
zero-based ordinal and node assignment stored in `cargo_replicas`.

Each logical replica process is stored in `cargo_replica_processes` with:

- its replica UUID;
- role: `sandbox`, `init`, or `app`;
- logical container name;
- essential flag; and
- optional attachment to the current generic `processes` row.

The `_sandbox` name is valid only with the `sandbox` role. Init and sandbox
roles are always essential. A concrete process may be attached to only one
logical mapping.

Reserved Docker labels repeat the stable replica UUID, ordinal, role, logical
name, and essential flag. Generated Docker names are operational details and
must not be used as durable identity.

Each live Cargo also references a retained `resource_incarnations` UUID. Its
authored revisions and shared `operations` records belong to that incarnation.
New runtime containers carry the incarnation, specification, and creating
operation UUIDs. Recreating a canonical Cargo key creates a new incarnation.

The generic `processes` table remains the concrete Docker inventory for
Cargoes, Jobs, and VMs. Cargo-specific identity augments it rather than
changing its meaning for other workload kinds.

## 8. Replica lifecycle

Start, stop, restart, update/revert, delete, and individual managed-process
control enter the shared operation admission path. Acceptance atomically pins
the specification, records the operation, and updates desired/pending status.
Rejected admission leaves those values unchanged. One pending operation owns
an incarnation; mutex expiry or cancellation of an HTTP/task waiter does not
release that ownership. The detached worker retains its lease through database
commits and runtime cleanup.

Secret refresh uses the same admission path against the current revision.
Lifecycle events report accepted work; they do not authorize another worker.
Individual process controls retain their targeted-container semantics and use
the selected immutable Docker ID rather than acting again by name.

### 8.1 Start and reconciliation

Replicas are reconciled in ordinal order on their assigned node:

1. validate networks, ports, secrets, and effective container configuration;
2. create or reuse the replica sandbox when required and start it;
3. run init containers sequentially in declaration order and require exit code
   zero;
4. create and start application containers in declaration order; and
5. wait for the complete required topology to become ready.

A completed init container is retained as an observation. Starting or
restarting an unchanged Cargo does not rerun a successfully completed init
container.

A confirmed nonzero init exit fails the accepted local operation and retains
its exit code, allowing a later lifecycle request. An unavailable or ambiguous
Docker wait result remains pending until the outcome can be safely observed.

### 8.2 Restart

Explicit Cargo restart validates the complete persisted topology, then issues
Docker restart only for mapped application containers. It preserves the
sandbox and completed init containers. Success is emitted only after every
essential application and required sandbox is ready again.

### 8.3 Update and revert

PUT, PATCH, and revert persist a validated declaration and use the same Cargo
update path. The current safe rollout does not support changing `Replicas` or
`Placement`, and it rejects a rollout that requires remote-node coordination.

For supported local updates, replacement candidates are preflighted and made
ready before promotion. The prior generation is retained for rollback and
route handoff when its network/port ownership permits overlap. Fixed host-port
and host-network replacements stop the old listener first because the old and
new processes cannot safely own the same host resources concurrently.

### 8.4 Stop and destroy

Stop handles application containers before the sandbox. Init containers are
normally already stopped. Runtime deletion removes applications, then init
containers, then the sandbox so no live application retains a deleted network
namespace.

Destroy removes runtime processes before deleting desired Cargo state and its
dependent replica mappings. It retains the incarnation, authored revisions,
and operation outcomes. The live Cargo history/revert interface uses its current
incarnation, as VM history does; it cannot select an earlier same-name Cargo.

## 9. Readiness and Docker events

A desired replica is ready only when:

- its exact essential application set is present and running;
- every essential application with an enabled Docker healthcheck is healthy;
- it has exactly one running sandbox for multiple applications outside host
  mode, and no sandbox for a single application or host mode.

A Docker healthcheck with `Test: ["NONE"]` is disabled. Applications without
an enabled healthcheck are ready when running. Nonessential applications do
not gate aggregate readiness.

Aggregate Cargo readiness requires every desired durable replica to satisfy
the replica rule. A first or arbitrary process must never represent the whole
Cargo.

Only the active stable Cargo runtime participates in Docker-event reduction.
Stopped init containers and retained or candidate rollout processes do not
become runtime failures. Intentional stop and destroy transitions also suppress
unexpected-death handling. During synchronous reconciliation, the reconciler
owns promotion and rollback so out-of-order Docker events cannot promote an
incomplete candidate. Aggregate observations are fenced by the current
incarnation, revision, operation pointer, and exact mapped container IDs.

Startup, Docker event stream reconnection, and the five-minute inventory
refresh also check aggregate readiness. The daemon checks even unchanged
Process rows because a previous scan may have recorded the exit or health
change without updating the Cargo. A possible mismatch triggers a fresh
check of the required serving slots under the Cargo lifecycle lock. A
confirmed exit, unhealthy application, or missing required slot changes a
Cargo that still wants `Start` to `Fail`/`Unhealthy`, even if the previous
observation was `Stop`. An explicit stop remains stopped.
Docker can report `Running=true` between automatic restart attempts.
A required container with matching `restarting` status and restart flags
is unavailable during that interval. Contradictory flags leave readiness
unconfirmed. When all required slots recover, the
aggregate returns to `Start`/`Healthy`. A confirmed local failure disproves
readiness even if a sibling's health sample is missing or its inspection
fails. A cached failure tells the daemon which slot to inspect first. Once
a guarded inspection confirms that failure, the daemon can skip the remaining
inspections. It still checks the generation and all slot assignments before
writing. Unknown readiness alone never establishes failure or recovery.
Inventory only confirms recovery when it can inspect the entire serving set
locally. A Docker event for a mapped container can still use persisted
observations for siblings assigned elsewhere. A detached sibling cannot
prove recovery or mask a confirmed local failure. The daemon checks all
Process rows for this Cargo, including rows beyond the default API page.

A lifecycle request can reserve mutation admission while a readiness
check finishes. Local requests wait up to 15 seconds. Delegated requests
include the operation lookup in those 15 seconds so the node can return
HTTP 504 before the client's 20-second deadline. An admission timeout
releases the reservation without starting a worker. An admitted worker
continues if the client disconnects. A competing mutation still gets
HTTP 409. Secret refresh queues behind earlier mutations so it can observe
an explicit stop. Once it holds admission, it waits up to 30 seconds for
the observation and reports a refresh error if the wait expires.
Inventory skips busy Cargoes and checks again on a later pass.

Docker events for a busy Cargo share one waiting readiness check. The
daemon keeps distinct container IDs and records whether a removal needs
checking. Once it acquires the guard, it validates those IDs against the
current serving slots and checks live readiness. A removal still gets a
check if every queued ID has detached. Events that arrive during that check
share one follow-up, so a burst cannot queue a task per event ahead of the
next mutation.

If the daemon cannot read the operation, Cargo or slot assignments, it
keeps the whole batch for the next event or inventory pass. Each retry
checks the operation and any known incarnation, specification and status
timestamp before reusing the IDs. A lookup failure never selects one
candidate at the expense of another. Only a current local attachment can
serve as a recovery trigger.

If Process cleanup fails, the removed container can remain attached to
its slot. A failed or inconclusive removal check keeps a request to check
again even if inventory has no sample for that ID. A change to a known
operation or status version invalidates the saved request. If the first
operation lookup failed, the request has no owner to compare. It can
trigger a fresh check of a completed successor even without an inventory
mismatch. If the operation is still pending when the lookup succeeds, the
daemon saves the request against that operation. Completion or recovery
tries the check after releasing the lifecycle lock. A busy lock leaves it
for the next event or scan. No retry reuses an earlier readiness result.

A duplicate healthy event or a repeated failure of the triggering container
can skip extra sibling inspections. If the Process changes while Docker is
answering, the handler reads the row and inspects the container again.
After a second conflict a mapped event uses the same guarded check as a
queued event, including fresh local inspections.
If Docker missed a sibling exit, that shortcut can leave readiness stale
until the next successful startup, reconnect or five-minute scan. Inventory
uses the current scan even when no Process row changed.

The daemon records the aggregate change and its lifecycle events in one
transaction. If the event insert fails, the next scan can retry the change.
After a successful slot lookup, the daemon can keep one mapped trigger ID
per Cargo in memory across incomplete assignments, inconclusive removal
evidence, unknown readiness or a persistence error. While the aggregate
remains unhealthy, the daemon keeps the trigger if a sibling is unready or
the triggering container is waiting for its first successful health check.
Either can recover without another event. A retry requires the same
incarnation, specification, operation and status timestamp. The ID must be
attached to a required local slot. The daemon validates the complete mapping
and checks readiness again.
The local event loop receives the events only after commit.

An unchanged scan leaves Process rows and timestamps alone. Probe timestamps
and repeated copies of the same result in Docker's health log alone do not
trigger a write or an inventory notification. A first result, a changed exit
code or output, and changes to health or network settings still refresh the
Process. Docker can also report a temporary change to the active exec IDs
while a probe runs. This is a separate change to the Process snapshot.

Before reconciling status, inventory checks the Cargo and VM rows it did
not write in one batch. A concurrent change can leave a stored row out of
date even when Docker matches the original snapshot. Inventory inspects
that ID once more if the assignment is still the same. A conflict on
the retry leaves the competing write intact for a later scan.

A Docker event can also record a changed address without changing workload
readiness. The daemon coalesces material Cargo and VM Process changes, including
removals, into one inventory notification at the next scan. This lets ncproxy
and ncdns pick up changes that are already present in the database. Adding,
changing or deleting a Docker network snapshot also requests this notification.
Even when no Process changes, ncdns can resolve a new gateway and ncproxy
can withdraw listeners for a deleted network. Identical inspections and
repeated deletions stay silent, including a stale Job cleanup that finds
no remaining rows. If the notification fails, the pending flag stays set
for the next scan.

Secret creates, updates and deletions request the same notification before
publishing their live events. The proxy resolves credentials by name, so
this includes custom Secret kinds. Several writes before a scan share one
notification. Both controllers can refresh once even when a Secret has no
consumers. No additional polling of Secret data is needed. A proxy rebuild
invalidates in-flight rule preparations and checks the rendered configuration
and credential bytes before committing or reloading. If a failed Secret
deletion left a withdrawal pending, the proxy first applies that withdrawal.
It then resolves the rules once more in case it missed a recreation.

Each controller still rebuilds on subscription and retries failed rebuilds.
After success, its existing timer checks the latest stored inventory event
every five minutes. An unseen event triggers a refresh even if the live
stream missed it. An unchanged or empty result skips the rebuild. If the
history lookup fails or takes longer than one second, the controller
refreshes directly and remembers the last event it processed. Seeing that
event again skips a redundant rebuild. The deadline covers only the lookup.
Queued events wait for any DNS update or nginx reload to finish. The
history check writes no inventory events or acknowledgements.

Removing a Process clears its slot attachment. A destroy event for a
required container triggers a guarded recheck even if deleting the Process
row fails. In that case the daemon reports the error and checks the still
attached ID directly. A failed deletion alone cannot establish runtime loss.
Before declaring a slot missing, the daemon lists Docker containers for
the Cargo. The list must account for every other required local
attachment, including any sibling whose inspection failed. For a detached
slot the daemon checks this list before waiting on siblings. If the list
proves removal, the daemon can skip their inspections. If a local exit
is also suspected and the list is still outstanding halfway through the
remaining observation time, the daemon rechecks that container while the
list continues. Either request can establish failure within the same
five-second deadline. A cached exit alone is insufficient. The daemon locks
the mappings for the final status comparison and write.
Ambiguous identities, incomplete observations, pending operations,
and failed updates remain for a later scan or explicit recovery.
Debug logs identify deferred checks and the evidence that was missing.
Observation never changes the desired specification or starts containers.

## 10. Startup recovery

Startup inventory rebuilds concrete process observations from Docker. Once a
Cargo has accepted an operation, inventory does not reconstruct its authored
revision or replace its durable mappings from container names or labels.

Installer/bootstrap workloads are the explicit adoption exception. When
desired rows are absent, or an installer generation must be finalized, Nanocl
may reconstruct a validated declaration from a complete stable labelled
generation. Reconstruction removes compiler-owned labels, runtime environment,
internal secret mounts, effective network references, and rollout artifacts
before persisting the declaration. Contradictory or incomplete identity is an
error rather than a reason to guess. Adoption requires an initial incarnation
with no accepted operation; an absent Cargo with retained identity history must
not be reconstructed. Retired or foreign operation labels cannot resurrect a
deleted Cargo or attach its containers to a replacement.

If a readiness check or lifecycle request holds the local lock at startup,
adoption defers immediately so other workloads can recover. The inventory
worker retries on its existing backoff. It retains the original container IDs
in memory and uses fresh inspections and a filtered Docker list to check
the complete set again. If a Process row is missing, the worker inspects
that immutable ID. A live container can restore the row for the next scan.
A confirmed removal or a new generation cancels adoption. An unavailable
inspection or a five-second list timeout leaves it pending. The same lifecycle
and database ownership checks apply on every attempt. Stop or delete intent,
a transitional status, or an accepted operation prevents adoption and ends
the retry. Completing an operation leaves its identity on the incarnation,
so even a subsequent startup cannot adopt that runtime from labels.

If an installer container was replaced while the daemon was offline, startup
can reattach its existing slot after Docker confirms the old ID is gone and
the cached row is removed. A failed inspection, a concurrent change, or a
conflicting replica UUID prevents that reattachment.

Recovery first establishes whether the local execution owner is abandoned,
then inspects the captured incarnation and exact runtime. A safely observed
local operation can finish as `interrupted`, recording the current runtime
state without claiming that its requested action succeeded. Reused containers
retain their validated creation operation identity. Recovery does not replay
init commands, restarts, signals, rollouts, or cleanup, and it does not promote
a partial candidate. Unavailable or ambiguous evidence keeps the operation
pending. Deletion still requires separate proof that runtime removal finished.

Remote start and delete retain their existing node dispatch. Operation-aware
node routes require the accepted operation, incarnation, specification, and
assigned replica identities. All participating nodes must support these routes;
there is no key-only or mixed-version fallback. A lost remote response or a
coordinator restart does not prove that the remote worker stopped. Such work
remains pending when completion cannot be established; this release adds no
distributed failover or participant-recovery protocol.

Stop and restart currently execute on the accepting node. If durable replica
assignments or existing processes require another node, these requests are
rejected before operation admission. Remote start errors, including validation
rejections, remain pending because one rejected request does not prove that no
other request for the same operation is executing. Safely releasing ownership
requires durable participant tracking, which is outside this release.

The schema requires a fresh cluster recreated from Statefiles. There is no
upgrade/backfill or rolling migration path. Recreating an installation remains
an explicit operator action.

## 11. API, CLI, and observability boundaries

Cargo-wide create, start, stop, restart, update, revert, remove, logs, and
stats operations remain workload lifecycle operations. A Cargo key identifies
the group; it does not identify one Docker process.

Operations that require one concrete runtime process must resolve an exact
managed process name or ID. Cargo-scoped raw exec and grouped kill semantics
are intentionally not part of this contract.

`nanocl cargo ls` reports Cargo resources and aggregate replica counts.
`nanocl ps` reports concrete managed processes, including internal sandbox and
init processes where applicable. Seeing a sandbox in process inventory but not
as a separate Cargo in `cargo ls` is expected.

Cargo inspect currently exposes a flat process list for compatibility. Durable
replica/process mappings and labels remain authoritative for internal topology;
consumers must not infer replica identity from list order or generated names.

## 12. Current implementation limits

- Safe update does not change replica count or placement.
- Safe update does not coordinate a candidate rollout across remote nodes.
- Multiple local replicas cannot share one fixed host port.
- Container dependencies are limited to ordered init containers followed by
  applications; there is no general dependency graph.
- Only network namespaces are shared implicitly.

These are explicit boundaries of the implemented RFC, not placeholders for
automatic compatibility behavior.

## 13. Primary implementation locations

- Public model and semantic validation:
  [`crates/nanocl_stubs/src/cargo_spec.rs`](../crates/nanocl_stubs/src/cargo_spec.rs)
- Pure declared-to-effective compiler:
  [`bin/nanocld/src/utils/container/cargo_compiler.rs`](../bin/nanocld/src/utils/container/cargo_compiler.rs)
- Runtime reconciliation, restart, rollout, readiness, and deletion:
  [`bin/nanocld/src/utils/container/cargo.rs`](../bin/nanocld/src/utils/container/cargo.rs)
- Docker-event reduction:
  [`bin/nanocld/src/system/docker_event.rs`](../bin/nanocld/src/system/docker_event.rs)
- Startup inventory and bootstrap adoption:
  [`bin/nanocld/src/utils/system.rs`](../bin/nanocld/src/utils/system.rs)
- Durable replica models and repository:
  [`bin/nanocld/src/models/cargo_replica.rs`](../bin/nanocld/src/models/cargo_replica.rs)
  and
  [`bin/nanocld/src/repositories/cargo_replica.rs`](../bin/nanocld/src/repositories/cargo_replica.rs)
- Shared operation admission, completion, and retained identity:
  [`bin/nanocld/src/repositories/cargo_operation.rs`](../bin/nanocld/src/repositories/cargo_operation.rs)
  and [`bin/nanocld/src/tasks/cargo.rs`](../bin/nanocld/src/tasks/cargo.rs)
- Durable replica schema:
  [`cargo_replicas`](../bin/nanocld/migrations/2026-08-22-000000_cargo_replicas/up.sql)
  and
  [`cargo_replica_processes`](../bin/nanocld/migrations/2026-08-22-000001_cargo_replica_processes/up.sql)

Changes to these areas must preserve the public declaration, identity,
topology, readiness, and lifecycle invariants defined above. Focused unit and
integration tests remain the executable conformance suite.
