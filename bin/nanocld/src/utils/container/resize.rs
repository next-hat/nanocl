//! Docker phase of a resource-only edit. Validate every selected instance
//! before the first write and verify every result before publishing a revision.
use super::job;
use crate::models::{
  JobRunDb, JobRunStepDb, ProcessDb, ResizeTarget, RuntimeError, SystemState,
};
use crate::{repositories::generic::*, utils};
use bollard_next::models::{ContainerInspectResponse, ContainerUpdateBody};
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{
  cargo_spec::Config,
  resize::{ContainerLimits, ContainerResizeOptions},
};
use tokio::time::{Duration, Instant, timeout_at};

pub(crate) fn timed_out(message: &str) -> IoError {
  IoError::with_context(
    "Container resize",
    std::io::Error::new(std::io::ErrorKind::TimedOut, message),
  )
}

pub(crate) fn conflict(message: &str) -> IoError {
  IoError::with_context(
    "Container resize",
    std::io::Error::new(std::io::ErrorKind::WouldBlock, message),
  )
}

pub(crate) fn invalid(message: &str) -> IoError {
  IoError::invalid_input("Container resize", message)
}

pub(crate) fn patch_configs<'a>(
  configs: impl Iterator<Item = &'a mut Config>,
  request: &ContainerResizeOptions,
) -> IoResult<Vec<ContainerLimits>> {
  let configs: Vec<_> = configs.collect();
  if configs.len() != request.containers.len() {
    return Err(invalid("Expected one patch per container or Job step"));
  }
  configs
    .into_iter()
    .zip(&request.containers)
    .map(|(config, patch)| {
      let old = ContainerLimits::from_config(config);
      patch.apply(config);
      let limits = ContainerLimits::from_config(config);
      if request.verify_only && old != limits {
        return Err(conflict("Verification does not match the saved limits"));
      }
      if !patch.is_empty() {
        limits.validate().map_err(|e| invalid(&e))?;
        let host = config.host_config.as_ref().unwrap();
        if limits.nano_cpus.is_some()
          && (host.cpu_quota.unwrap_or_default() != 0
            || host.cpu_period.unwrap_or_default() != 0)
        {
          return Err(invalid("NanoCpus conflicts with CpuPeriod or CpuQuota"));
        }
        if limits.memory_swap.is_some_and(|total| total > 0)
          && limits.memory.is_none()
        {
          return Err(invalid("A finite MemorySwap requires a Memory limit"));
        }
        if let Some(memory) = limits.memory {
          if host.memory_reservation.is_some_and(|v| v > memory) {
            return Err(invalid("Memory cannot be below MemoryReservation"));
          }
          effective(limits.clone())?;
        }
      }
      Ok(limits)
    })
    .collect()
}

// Docker defaults MemorySwap to twice Memory on create. During an update it
// instead checks the old cap, so send the new total with a RAM change.
fn effective(mut limits: ContainerLimits) -> IoResult<ContainerLimits> {
  if let Some(memory) = limits.memory
    && limits.memory_swap.is_none()
  {
    limits.memory_swap = Some(
      memory
        .checked_mul(2)
        .ok_or_else(|| invalid("Default MemorySwap overflows"))?,
    );
  }
  Ok(limits)
}

// Only write fields selected by the caller. Memory and total swap must
// stay consistent, including when a manual request supplies just one.
pub(super) fn selected(
  patch: &ContainerLimits,
  saved: &ContainerLimits,
) -> IoResult<ContainerLimits> {
  let mut selected = patch.clone();
  if selected.memory.is_some() {
    selected.memory_swap = saved.memory_swap;
  }
  effective(selected)
}

fn update_body(
  limits: &ContainerLimits,
  observed: &ContainerLimits,
) -> ContainerUpdateBody {
  let memory = limits
    .memory
    .filter(|value| Some(*value) != observed.memory);
  let memory_swap = limits
    .memory_swap
    .filter(|v| memory.is_some() || Some(*v) != observed.memory_swap);
  // cgroup v2 enforces swap separately. Give Docker the RAM value needed
  // to compute the swap budget, preserving observed RAM on swap-only edits.
  let memory = if memory_swap.is_some_and(|v| v > 0) {
    memory.or(observed.memory)
  } else {
    memory
  };
  ContainerUpdateBody {
    nano_cpus: limits.nano_cpus.filter(|v| Some(*v) != observed.nano_cpus),
    memory,
    memory_swap,
    cpu_shares: limits
      .cpu_shares
      .filter(|v| Some(*v) != observed.cpu_shares),
    cpuset_cpus: limits
      .cpuset_cpus
      .clone()
      .filter(|v| Some(v) != observed.cpuset_cpus.as_ref()),
    pids_limit: limits
      .pids_limit
      .filter(|v| Some(*v) != observed.pids_limit),
    ..Default::default()
  }
}

fn docker_error(
  action: &str,
  id: &str,
  error: bollard_next::errors::Error,
) -> IoError {
  log::warn!(
    "Docker {action} failed for container {id} during resize: {error}"
  );
  let context = "Container resize";
  if let bollard_next::errors::Error::DockerResponseServerError {
    status_code,
    ..
  } = error
  {
    let message =
      format!("Docker {action} failed for {id} (HTTP {status_code})");
    return match status_code {
      400 => invalid(&message),
      404 | 409 => conflict(&message),
      _ => IoError::other(context, &message),
    };
  }
  let message = format!("Docker {action} transport or response error for {id}");
  let timeout =
    matches!(error, bollard_next::errors::Error::RequestTimeoutError);
  let failure = |message: &str| {
    if timeout {
      timed_out(message)
    } else {
      IoError::other(context, message)
    }
  };
  if action == "update" {
    return RuntimeError::unconfirmed(failure(&format!(
      "{message}. The update may still be running. Wait for the operation lock to expire and inspect limits before retrying"
    )));
  }
  failure(&message)
}

pub(super) async fn inspect(
  id: &str,
  state: &SystemState,
) -> IoResult<ContainerInspectResponse> {
  if id.is_empty() {
    return Err(conflict("Missing container ID"));
  }
  let runtime = state
    .inner
    .docker_api
    .inspect_container(id, None)
    .await
    .map_err(|error| docker_error("inspect", id, error))?;
  if runtime.id.as_deref() != Some(id) || runtime.host_config.is_none() {
    return Err(conflict(
      "Docker returned a different container or no HostConfig",
    ));
  }
  Ok(runtime)
}

fn running_since(runtime: &ContainerInspectResponse) -> IoResult<&str> {
  runtime
    .state
    .as_ref()
    .filter(|s| {
      s.running == Some(true)
        && s.paused != Some(true)
        && s.restarting != Some(true)
        && s.dead != Some(true)
    })
    .and_then(|s| s.started_at.as_deref())
    .filter(|s| !s.is_empty())
    .ok_or_else(|| conflict("Docker cannot confirm a stable running instance"))
}

fn observed(runtime: &ContainerInspectResponse) -> IoResult<ContainerLimits> {
  runtime
    .host_config
    .as_ref()
    .map(|host| {
      let mut limits = ContainerLimits::from(host);
      // Docker can report an explicit zero for an unlimited task count.
      // An absent field, in contrast, provides no evidence of a reset.
      if host.pids_limit == Some(0) {
        limits.pids_limit = Some(-1);
      }
      limits
    })
    .ok_or_else(|| conflict("Missing HostConfig"))
}

fn check_live_swap(
  limits: &ContainerLimits,
  current: &ContainerLimits,
) -> IoResult<()> {
  // Moby can persist -1 in HostConfig while forwarding only positive
  // MemorySwap values to the running task (daemon/update_linux.go).
  if limits.memory_swap == Some(-1) && current.memory_swap != Some(-1) {
    return Err(conflict(
      "Docker cannot confirm a live switch to unlimited swap. Use a finite total or set -1 while stopped",
    ));
  }
  if let Some(total) = limits.memory_swap
    && total > 0
    && limits.memory.is_none()
    && current.memory.is_none_or(|ram| total < ram)
  {
    return Err(conflict(
      "MemorySwap conflicts with the live RAM limit. Set Memory and MemorySwap together",
    ));
  }
  Ok(())
}

pub(super) fn target(
  id: &str,
  runtime: &ContainerInspectResponse,
  limits: &ContainerLimits,
  verify: bool,
) -> IoResult<ResizeTarget> {
  let current = observed(runtime)?;
  check_live_swap(limits, &current)?;
  let update = !limits.matches(&current);
  if verify && update {
    return Err(conflict(
      "Live Docker limits differ from the saved specification; inspect and retry resize explicitly",
    ));
  }
  Ok(ResizeTarget {
    id: id.to_owned(),
    limits: limits.clone(),
    started_at: running_since(runtime)?.into(),
    update,
  })
}

fn step_target(step: &JobRunStepDb) -> IoResult<Option<&str>> {
  match step.state.as_str() {
    "Pending" | "Creating" if step.container_id.is_none() => Ok(None),
    "Succeeded" | "Skipped" | "Failed" if step.finished_at.is_some() => {
      Ok(None)
    }
    "Running" if step.finished_at.is_none() => step
      .container_id
      .as_deref()
      .filter(|id| !id.is_empty())
      .map(Some)
      .ok_or_else(|| conflict("Missing Job container ID")),
    _ => Err(conflict("Unsettled Job step")),
  }
}

pub(crate) async fn job_targets(
  run: &JobRunDb,
  steps: &[JobRunStepDb],
  request: &ContainerResizeOptions,
  limits: &[ContainerLimits],
  state: &SystemState,
) -> IoResult<Vec<ResizeTarget>> {
  if run.finished_at.is_some() {
    return Ok(vec![]);
  }
  if steps.len() != limits.len()
    || steps
      .iter()
      .enumerate()
      .any(|(i, s)| s.step_index != i as i32 || s.run_key != run.key)
    || steps.iter().filter(|s| s.state == "Running").count() > 1
  {
    return Err(conflict("Job step inventory changed"));
  }
  let mut targets = Vec::new();
  for (i, step) in steps.iter().enumerate() {
    if request.containers[i].is_empty() {
      continue;
    }
    let Some(id) = step_target(step)? else {
      continue;
    };
    let runtime = inspect(id, state).await?;
    if job::runtime_step(run, &runtime)? != step.step_index {
      return Err(conflict("Docker returned another Job step"));
    }
    targets.push(target(
      id,
      &runtime,
      &selected(&request.containers[i], &limits[i])?,
      request.verify_only,
    )?);
  }
  Ok(targets)
}

async fn update(
  id: &str,
  limits: &ContainerLimits,
  current: &ContainerInspectResponse,
  state: &SystemState,
) -> IoResult<()> {
  let active = current
    .state
    .as_ref()
    .is_some_and(|s| s.running == Some(true));
  let current = observed(current)?;
  if limits.matches(&current) {
    return Ok(());
  }
  if active {
    check_live_swap(limits, &current)?;
  }
  state
    .inner
    .docker_api
    .update_container(id, update_body(limits, &current))
    .await
    .map_err(|error| docker_error("update", id, error))
}

fn confirmed(
  target: &ResizeTarget,
  current: &ContainerInspectResponse,
) -> IoResult<()> {
  if current.id.as_deref() != Some(&target.id)
    || running_since(current)? != target.started_at
    || !target.limits.matches(&observed(current)?)
  {
    return Err(conflict(
      "Docker did not confirm the requested limits on the same execution",
    ));
  }
  Ok(())
}

pub(crate) async fn apply(
  targets: &[ResizeTarget],
  dispatch_by: Instant,
  state: &SystemState,
) -> IoResult<()> {
  let deadline = dispatch_by.min(Instant::now() + Duration::from_secs(40));
  let expired = || timed_out("Resize deadline reached before the next update");
  for target in targets.iter().filter(|t| t.update) {
    let current = timeout_at(deadline, inspect(&target.id, state))
      .await
      .map_err(|_| expired())??;
    if running_since(&current)? != target.started_at {
      return Err(conflict("Container restarted before resize"));
    }
    if Instant::now() >= deadline {
      return Err(expired());
    }
    // Keep ownership until Docker answers, even past the dispatch deadline.
    update(&target.id, &target.limits, &current, state).await?;
  }
  let read_by = Instant::now() + Duration::from_secs(40);
  // Share one short budget across all cache refreshes. A slow cache must
  // not prevent the authoritative Docker readback and SQL publication.
  let cache_by = Instant::now() + Duration::from_secs(2);
  for target in targets {
    // Take the snapshot before inspecting Docker. A newer observation
    // must win the conditional write, even if a DB worker returns late.
    let process = if target.update && Instant::now() < cache_by {
      timeout_at(
        cache_by,
        ProcessDb::read_by_pk(&target.id, &state.inner.pool),
      )
      .await
      .ok()
      .and_then(Result::ok)
    } else {
      None
    };
    let current = timeout_at(read_by, inspect(&target.id, state))
      .await
      .map_err(|_| timed_out("Docker resize readback timed out"))??;
    confirmed(target, &current)?;
    if let Some(process) = process
      && Instant::now() < cache_by
    {
      let _ = timeout_at(
        cache_by,
        utils::system::update_process_observation(
          &process,
          &process.name,
          &current,
          state,
        ),
      )
      .await;
    }
  }
  Ok(())
}

/// Stopped Cargo containers retain the original Docker configuration. Bring
/// their limits up to date before starting the same immutable container ID.
pub(super) async fn before_start(
  id: &str,
  config: &Config,
  state: &SystemState,
) -> IoResult<()> {
  let limits = effective(ContainerLimits::from_config(config))?;
  if limits.is_empty() {
    return Ok(());
  }
  let current = inspect(id, state).await?;
  if limits.matches(&observed(&current)?) {
    return Ok(());
  }
  update(id, &limits, &current, state).await?;
  if !limits.matches(&observed(&inspect(id, state).await?)?) {
    return Err(conflict("Docker did not confirm saved limits before start"));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use bollard_next::models::{ContainerState, HostConfig};
  use serde_json::json;

  #[test]
  fn container_resize_step_only_targets_live_execution() {
    let mut step = JobRunStepDb {
      run_key: uuid::Uuid::nil(),
      step_index: 1,
      container_id: None,
      state: "Pending".into(),
      started_at: None,
      finished_at: None,
      exit_code: None,
      error: None,
    };
    assert_eq!(step_target(&step).unwrap(), None);
    step.state = "Creating".into();
    assert_eq!(step_target(&step).unwrap(), None);
    step.state = "Running".into();
    assert!(step_target(&step).is_err());
    step.container_id = Some("id".into());
    assert_eq!(step_target(&step).unwrap(), Some("id"));
    step.state = "Unknown".into();
    assert!(step_target(&step).is_err());
    step.state = "Succeeded".into();
    step.finished_at = Some(chrono::NaiveDateTime::default());
    assert_eq!(step_target(&step).unwrap(), None);
  }

  #[test]
  fn container_resize_patch_preserves_unrelated_fields_and_merges_swap() {
    let mut items = [
      Config {
        host_config: Some(HostConfig {
          memory: Some(64 << 20),
          memory_swap: Some(128 << 20),
          readonly_rootfs: Some(true),
          ..Default::default()
        }),
        ..Default::default()
      },
      Config::default(),
    ];
    let mut request = ContainerResizeOptions {
      containers: vec![
        ContainerLimits {
          memory: Some(256 << 20),
          ..Default::default()
        },
        ContainerLimits::default(),
      ],
      ..Default::default()
    };
    assert!(patch_configs(items.clone().iter_mut(), &request).is_err());
    request.containers[0].memory_swap = Some(-1);
    request.verify_only = true;
    assert!(patch_configs(items.clone().iter_mut(), &request).is_err());
    request.verify_only = false;
    let limits = patch_configs(items.iter_mut(), &request).unwrap();
    assert_eq!(limits[0].memory, Some(256 << 20));
    assert_eq!(limits[0].memory_swap, Some(-1));
    assert_eq!(
      items[0].host_config.as_ref().unwrap().readonly_rootfs,
      Some(true)
    );
    assert!(items[1].host_config.is_none());
    request.containers.pop();
    assert!(patch_configs(items.iter_mut(), &request).is_err());
  }

  #[test]
  fn container_resize_sparse_patch_keeps_unselected_limits() {
    let saved = ContainerLimits {
      memory: Some(64 << 20),
      memory_swap: Some(96 << 20),
      cpu_shares: Some(256),
      ..Default::default()
    };
    let cpu = ContainerLimits {
      cpu_shares: saved.cpu_shares,
      ..Default::default()
    };
    assert_eq!(selected(&cpu, &saved).unwrap(), cpu);
    let swap = ContainerLimits {
      memory_swap: saved.memory_swap,
      ..Default::default()
    };
    assert_eq!(selected(&swap, &saved).unwrap(), swap);
    let memory = ContainerLimits {
      memory: saved.memory,
      ..Default::default()
    };
    let pair = selected(&memory, &saved).unwrap();
    assert_eq!(pair.memory_swap, saved.memory_swap);
    assert_eq!(pair.cpu_shares, None);
    let runtime = ContainerInspectResponse {
      id: Some("id".into()),
      host_config: Some(HostConfig {
        memory: Some(128 << 20),
        ..Default::default()
      }),
      state: Some(ContainerState {
        running: Some(true),
        started_at: Some("generation-a".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert!(target("id", &runtime, &swap, false).is_err());
  }

  #[test]
  fn container_resize_preserves_existing_unlimited_swap_without_ram() {
    let unlimited = ContainerLimits {
      memory_swap: Some(-1),
      ..Default::default()
    };
    let mut config = Config::default();
    unlimited.apply(&mut config);
    let mut request = ContainerResizeOptions {
      containers: vec![unlimited.clone()],
      verify_only: true,
      ..Default::default()
    };
    let saved = patch_configs(std::iter::once(&mut config), &request).unwrap();
    assert_eq!(saved, request.containers);
    check_live_swap(&unlimited, &unlimited).unwrap();

    request.verify_only = false;
    request.containers = vec![ContainerLimits {
      cpu_shares: Some(512),
      ..Default::default()
    }];
    let saved = patch_configs(std::iter::once(&mut config), &request).unwrap();
    assert_eq!(saved[0].memory, None);
    assert_eq!(saved[0].memory_swap, Some(-1));
    assert_eq!(saved[0].cpu_shares, Some(512));
    assert_eq!(update_body(&saved[0], &unlimited).memory_swap, None);

    let finite = ContainerLimits {
      memory_swap: Some(128 << 20),
      ..Default::default()
    };
    assert!(check_live_swap(&finite, &unlimited).is_err());
    request.containers = vec![finite];
    assert!(patch_configs(std::iter::once(&mut config), &request).is_err());
  }

  #[test]
  fn container_resize_live_swap_keeps_ram_and_rejects_unlimited() {
    let current = ContainerLimits {
      memory: Some(64 << 20),
      memory_swap: Some(128 << 20),
      ..Default::default()
    };
    for total in [64, 96, 192] {
      let change = ContainerLimits {
        memory_swap: Some(total << 20),
        ..Default::default()
      };
      check_live_swap(&change, &current).unwrap();
      let body = update_body(&change, &current);
      assert_eq!(body.memory, current.memory);
      assert_eq!(body.memory_swap, change.memory_swap);
    }
    let unlimited = ContainerLimits {
      memory_swap: Some(-1),
      ..Default::default()
    };
    assert!(check_live_swap(&unlimited, &current).is_err());
    // Inactive containers can persist -1 for the next start.
    assert_eq!(update_body(&unlimited, &current).memory_swap, Some(-1));
    let already_unlimited = ContainerLimits {
      memory_swap: Some(-1),
      ..current
    };
    check_live_swap(&unlimited, &already_unlimited).unwrap();
  }

  #[test]
  fn container_resize_docker_update_shrinks_or_grows_only_selected_fields() {
    let mut old = ContainerLimits::default();
    for (memory, cpu, shares, affinity, pids, swap) in [
      (128, 2, 512, "0-3", 100, 256),
      (64, 1, 128, "1", 50, 64),
      (256, 3, 1024, "0,2", -1, -1),
    ] {
      let next = ContainerLimits {
        memory: Some(memory << 20),
        nano_cpus: Some(cpu * 1_000_000_000),
        cpu_shares: Some(shares),
        cpuset_cpus: Some(affinity.into()),
        pids_limit: Some(pids),
        memory_swap: Some(if swap == -1 { -1 } else { swap << 20 }),
      };
      next.validate().unwrap();
      assert_eq!(
        serde_json::to_value(update_body(&next, &old)).unwrap(),
        serde_json::to_value(&next).unwrap()
      );
      assert_eq!(
        serde_json::to_value(update_body(&next, &next)).unwrap(),
        json!({})
      );
      old = next;
    }
    assert_eq!(
      effective(ContainerLimits {
        memory: Some(64 << 20),
        ..Default::default()
      })
      .unwrap()
      .memory_swap,
      Some(128 << 20)
    );
    assert!(
      effective(ContainerLimits {
        memory: Some(i64::MAX),
        ..Default::default()
      })
      .is_err()
    );
  }

  #[test]
  fn container_resize_classifies_docker_errors_without_returning_payloads() {
    use std::io::ErrorKind;
    for (status_code, kind) in [
      (400, ErrorKind::InvalidInput),
      (404, ErrorKind::WouldBlock),
      (409, ErrorKind::WouldBlock),
      (500, ErrorKind::Other),
    ] {
      let error = docker_error(
        "update",
        "id",
        bollard_next::errors::Error::DockerResponseServerError {
          status_code,
          message: "private details".into(),
        },
      );
      assert_eq!(error.inner.kind(), kind);
      assert!(!RuntimeError::is_uncertain(&error));
      assert!(error.to_string().contains(&status_code.to_string()));
      assert!(!error.to_string().contains("private details"));
    }
  }

  #[test]
  fn container_resize_lost_update_reply_retains_the_fence() {
    use bollard_next::errors::Error;
    for action in ["inspect", "update"] {
      let timeout = docker_error(action, "id", Error::RequestTimeoutError);
      assert_eq!(timeout.inner.kind(), std::io::ErrorKind::TimedOut);
      let lost = docker_error(
        action,
        "id",
        Error::IOError {
          err: std::io::Error::other("private details"),
        },
      );
      for error in [timeout, lost] {
        assert_eq!(RuntimeError::is_uncertain(&error), action == "update");
        assert!(!error.to_string().contains("private details"));
      }
    }
  }

  #[test]
  fn container_resize_unlimited_tasks_requires_explicit_readback() {
    let mut runtime = ContainerInspectResponse {
      id: Some("id".into()),
      host_config: Some(HostConfig {
        pids_limit: Some(64),
        ..Default::default()
      }),
      state: Some(ContainerState {
        running: Some(true),
        started_at: Some("generation-a".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    let limits = ContainerLimits {
      pids_limit: Some(-1),
      ..Default::default()
    };
    let selected = target("id", &runtime, &limits, false).unwrap();
    assert!(selected.update);
    assert_eq!(
      update_body(&limits, &observed(&runtime).unwrap()).pids_limit,
      Some(-1)
    );
    for reported in [Some(0), Some(-1)] {
      runtime.host_config.as_mut().unwrap().pids_limit = reported;
      confirmed(&selected, &runtime).unwrap();
      assert!(!target("id", &runtime, &limits, true).unwrap().update);
    }
    runtime.host_config.as_mut().unwrap().pids_limit = None;
    assert!(confirmed(&selected, &runtime).is_err());
  }

  #[test]
  fn container_resize_readback_rejects_restarts_drift_and_missing_evidence() {
    let mut runtime = ContainerInspectResponse {
      id: Some("id".into()),
      host_config: Some(HostConfig::default()),
      state: Some(ContainerState {
        running: Some(true),
        started_at: Some("generation-a".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    let limits = ContainerLimits {
      pids_limit: Some(25),
      ..Default::default()
    };
    assert!(target("id", &runtime, &limits, true).is_err());
    let selected = target("id", &runtime, &limits, false).unwrap();
    assert!(selected.update);
    assert!(confirmed(&selected, &runtime).is_err());
    runtime.host_config.as_mut().unwrap().pids_limit = Some(25);
    confirmed(&selected, &runtime).unwrap();
    assert!(!target("id", &runtime, &limits, true).unwrap().update);
    runtime.state.as_mut().unwrap().restarting = Some(true);
    assert!(confirmed(&selected, &runtime).is_err());
    runtime.state.as_mut().unwrap().restarting = Some(false);
    runtime.id = Some("replacement".into());
    assert!(confirmed(&selected, &runtime).is_err());
    runtime.id = Some("id".into());
    runtime.state.as_mut().unwrap().started_at = Some("generation-b".into());
    assert!(confirmed(&selected, &runtime).is_err());
    runtime.host_config = None;
    assert!(target("id", &runtime, &limits, false).is_err());
  }
}
