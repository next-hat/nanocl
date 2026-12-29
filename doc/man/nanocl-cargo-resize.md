---
title: Cargo resize
---

# Cargo resize

## SYNOPSIS

`nanocl cargo resize KEY [--container NAME] LIMITS...`

## DESCRIPTION

Set one or more limits on a named container across all local replicas of a
Cargo. Use the canonical key, such as `global.web`. With one application,
omitting **--container** selects it. Name an init container explicitly to
update its saved configuration without running it again.

Running applications keep their container IDs. A stopped Cargo stays
stopped. Its new limits apply on the next start. All replicas must be local
for a live resize. The result includes the saved revision and the number of
live containers checked.

```sh
nanocl cargo resize global.web --container api --cpu 0.5 --memory 256 --memory-swap 512
nanocl cargo resize global.web --container api --cpu-shares 512 --cpuset-cpus 0,2-3 --pids-limit 128
```

See [container limits](nanocl-state-apply.md#container-limits) for units,
host requirements, memory risks and recovery after partial updates.
