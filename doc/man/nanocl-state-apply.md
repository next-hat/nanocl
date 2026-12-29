---
title: State apply
sidebar_position: 67
---

# State apply

# NAME

apply - Create or Update elements from a Statefile

## SYNOPSIS

**apply** \[**-s**\|**--source**\] \[**-f**\|**--follow**\]
\[**-y**\|**--yes**\] \[**-r**\|**--reload**\] \[**--remove-orphans**\]
\[**--json**\] \[**--wide**\] \[**-h**\|**--help**\] \[*ARGS*\]

## DESCRIPTION

Create or Update elements from a Statefile

Without **-y**, print the complete rendered Statefiles before asking for
confirmation. This includes Statefiles loaded from a URL and their SubStates.
With **-y**, print a concise summary of each rendered source before applying:
namespace, effective group (explicit or derived), object counts, Cargo images
and declared health-check policy. Environment values, secret data, resource
payloads and health-check commands are omitted from this summary. URL
credentials, query strings and fragments are omitted from summary sources.

## Container limits

When a Cargo or Job changes only **NanoCpus**, **Memory**, **CpuShares**,
**CpusetCpus**, **PidsLimit** or **MemorySwap**, apply updates live
containers in place. Inactive instances keep the new configuration for
their next start. An identical Job keeps its current run.

See [container limits](../container-resize.md) for units, examples, host
requirements, memory risks and recovery after partial updates.

## Virtual machines

When only **HostConfig.Cpu**, **HostConfig.Memory** or both change on a
running VM, apply uses [live resize](nanocl-vm-resize.md). Reserve capacity
at boot with **MaxCpu** and **MaxMemory**. Without the corresponding limit,
the resource cannot grow live. Shrinking, exceeding a limit or increasing
memory by anything other than a multiple of 128 MiB fails apply without
replacing the VM. If the VM specification changes after inspection, the
daemon rejects the resize. Review the new specification before reapplying.
Changes to other mutable settings and updates to stopped VMs replace
the runtime. Changing the disk image or MAC address requires a new VM.

For running VMs with an explicit **HostConfig**, apply also checks live CPU
and memory totals and persistence before reporting **Unchanged**. If this
read-only check fails, apply stops before processing later Statefile entries.

- If the runtime lacks `io.nanocl.vm-resize=1`, **nanocl vm resources** also
  fails. Set **HostConfig.Runtime** to a
  [compatible NanoCL 0.19 image](../vm-runtime.md#live-resource-growth).
  Schedule downtime and run **nanocl state apply** with **--reload**.
  Review the entire Statefile first, since **--reload** can also update
  other VMs, Cargoes, Jobs and Resources.
- After a partial resize or other verification failure, run
  `nanocl vm resources KEY` before retrying. If QEMU is temporarily
  unavailable, restore access and reapply. Returning to a smaller allocation
  requires a planned replacement with **--reload**.

## Progress

Progress includes elapsed time and resource names, including when output is
redirected. Long-running steps print a waiting update every 30 seconds in plain
logs. Cargo rollout observations are labelled **pending** and describe phases
seen on the event stream; they do not mark the operation complete. An observed
healthy candidate can still fail later in the rollout. Missing event detail
leaves the ordinary operation progress in place. Optional event subscription setup is limited to
two seconds before apply falls back to ordinary progress.

After each successful Cargo step, a best-effort current snapshot shows application
process counts as **running/observed**, followed by each process's runtime and
effective health status. These counts are not desired replicas or readiness.
Compact process names omit the Cargo prefix already shown in the parent row,
while retaining replica and incarnation identifiers and the node. Long snapshot
and observation lines wrap to the terminal width. **--wide** adds full revision,
process and image IDs to the snapshot. Image IDs are not registry manifest
digests. Disabled checks are distinguished from unavailable health information.
The snapshot is an observation, not an extra readiness gate or a guarantee
that no concurrent update occurred. A
failed or timed-out snapshot, or a failure to write it, does not fail apply;
use **nanocl state status** to inspect current state. Existing apply completion
and exit-code semantics are unchanged.

## OPTIONS

**-s**, **--source** *\<SOURCE\>*  
Path or Url to the Statefile

**-f**, **--follow**  
Follow logs of the deployed cargo

**-y**, **--yes**  
Skip confirmation and show a concise Statefile summary

**-r**, **--reload**  
Force an update even if the configuration is unchanged. This bypasses live
resize and replaces existing Jobs, starting a new run for each. For VMs this
replaces the runtime, including for CPU-only or memory-only changes.

**--remove-orphans**  
Remove orphaned elements

**--json**

Emit newline-delimited JSON (NDJSON) for tools and dashboards. Requires
**-y**/**--yes** and cannot be combined with **-f**/**--follow** or **--wide**.
See [State command JSON output](../state-json.md) for the record format.

**--wide**

Show full revision, process and image IDs in Cargo snapshots without wrapping.
Cannot be combined with **--json**, which always retains its complete fields.

**-h**, **--help**  
Print help

\[*ARGS*\]  
Additional arguments to pass to the file

## JSON EXAMPLE

```sh
nanocl state apply -s Statefile.yml -y --json
```
