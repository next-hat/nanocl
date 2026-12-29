# Resize Cargo containers and Job steps

`nanocl state apply` compares the complete declaration of each Cargo and Job. When only
the following **HostConfig** fields change, apply updates the selected live
containers in place. The same limits are available through
[cargo resize](man/nanocl-cargo-resize.md) and [job resize](man/nanocl-job-resize.md).

Select an application or init container by name. With one application the
CLI selects it by default. Select a Job step by zero-based index when there
is more than one.

Use `nanocl state diff --summary` or `--json` to see which edits only
change limits and which ones replace a Job and start a new run. The preview
validates resize values locally. The daemon checks runtime ownership and
host support during apply.

```sh
nanocl cargo resize global.web --container api --cpu 0.5 --memory 256 --memory-swap 512
nanocl job resize backup --step 0 --cpu-shares 512 --cpuset-cpus 0-1 --pids-limit 64
```

## Limits and units

| Statefile field | CLI option | Meaning |
| --- | --- | --- |
| `NanoCpus` | `--cpu` | Billionths of a CPU in the Statefile, cores in the CLI (`0.5` = `500000000`), minimum 0.01 core |
| `Memory` | `--memory` | RAM in bytes in the Statefile, MiB in the CLI, minimum 6 MiB |
| `CpuShares` | `--cpu-shares` | Relative weight under contention, 2 through 262144 |
| `CpusetCpus` | `--cpuset-cpus` | CPUs available on the host, for example `"0,2-3"` |
| `PidsLimit` | `--pids-limit` | Positive task count or `-1` for unlimited |
| `MemorySwap` | `--memory-swap` | RAM plus swap in bytes in the Statefile, MiB in the CLI, or `-1` for unlimited swap |

For example, set the following on an entry in **Containers**.

```yaml
HostConfig:
  NanoCpus: 500000000
  Memory: 134217728
  MemorySwap: 268435456
  CpuShares: 512
  CpusetCpus: "0-1"
  PidsLimit: 64
```

## Memory and CPU constraints

Increase or decrease any of these limits within the host's supported range.
**Lowering RAM can kill processes.** Set **MemorySwap** at least as high as
**Memory**. Equal values disable swap. With no explicit total, changing RAM
uses Docker's default total of twice the RAM limit. Set both together to
raise RAM past an existing explicit total. To switch to unlimited swap
(**-1**), resize a stopped Cargo or a Job step before it starts. Docker can
store **-1** without changing the running Linux task, so live changes require
a finite total. An already unlimited swap setting can stay in place without
an explicit RAM limit. **NanoCpus** cannot be combined with **CpuPeriod**
or **CpuQuota**.

## Which instances change

A stopped Cargo stays stopped on a resource-only edit. In a failed or
finished Cargo, running applications can still be resized and exited ones
stay down. Offline edits preserve the IDs of retained containers, including
replicas assigned to other nodes. Each owning daemon applies the saved
limits before starting its containers. Init containers keep their completed
state.

A Job keeps its current run, including completed steps.
Pending steps take the new limits on creation. Reapplying an identical Job
does not rerun it. Other edits, such as a new image or command, and
**--reload** use the usual update or replacement path. To remove an explicit
limit by omission, plan a replacement with **--reload**.

## Verification and recovery

Live updates require local replicas or a locally executing Job. The daemon
checks the target IDs, start times and Docker limits before committing a new
revision. A stale revision, unsupported limit or failed verification stops
apply without automatic replacement. Some limits may already have changed.
Inspect the current specification, Job run and Docker limits before retrying.
API clients must refresh the expected keys if the revision changed.

A client timeout does not cancel a Docker update. The daemon keeps the
operation lock while waiting for the Engine and may still save the revision.
If the Engine connection fails without an update response, the daemon
leaves the lock in place until its normal expiry (five minutes from
acquisition). Wait for the lock to clear, then check the saved revision
and Docker limits before retrying.

If a later Cargo replacement is interrupted, recovery can identify a
retained resized generation from its container IDs and creation labels.
The diagnostic field `RetainedSpecKey` names its last saved revision.
Inspect Docker separately to confirm the limits currently in effect.

When a Cargo is in **Start** or a Job is active, reapplying identical
declared limits checks the saved revision and running containers on the
contacted node. Remote replicas are left alone. A live change that would
require updates across nodes fails before Docker update. Use the explicit
resize command to correct drift.

An identical reapply still requests a start for a Cargo in **Create**,
**Stop**, **Fail** or **Finish**. To keep it down, use `nanocl cargo resize`
for further limit changes and avoid reapplying the unchanged Statefile.

The synchronous endpoints `POST /cargoes/{key}/resize` and
`POST /jobs/{name}/resize` take the expected specification UUID and an
array of patches in declaration order. Cargo applications precede init
containers. An empty object skips a position. For Jobs, also send the
current run UUID if present. The response includes the saved revision,
the declared limits, and the number of local live containers checked.
