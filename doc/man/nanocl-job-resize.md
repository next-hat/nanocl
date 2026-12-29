---
title: Job resize
---

# Job resize

## SYNOPSIS

`nanocl job resize NAME [--step INDEX] LIMITS...`

## DESCRIPTION

Select a step by its zero-based position in **Containers**. A single-step
Job needs no **--step**. Resizing the running step updates its current Docker
container in place. A pending step picks up its saved limits before creation.
For a finished step or an idle Job, only the saved configuration changes.

Resize never launches a Job. The current run keeps its ID, original revision
and completed steps. Use `nanocl job start NAME` to run the new configuration
again after the current execution finishes.

```sh
nanocl job resize backup --step 0 --cpu 1.5 --memory 512 --memory-swap 768
nanocl job resize backup --step 1 --cpu-shares 256 --cpuset-cpus 0-1 --pids-limit 64
```

See [container limits](nanocl-state-apply.md#container-limits) for units,
host requirements, memory risks and recovery after partial updates.
