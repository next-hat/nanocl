use std::{
  collections::HashMap,
  sync::{Arc, OnceLock},
  time::Duration,
};

use bollard_next::{
  models::{
    ContainerCreateBody as Config, ContainerInspectResponse, ContainerSummary,
    HostConfig,
  },
  query_parameters::{
    CreateContainerOptions, ListContainersOptions, RemoveContainerOptions,
    StartContainerOptions, StopContainerOptions, WaitContainerOptions,
  },
};
use futures::StreamExt;
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{
  job::Job,
  process::ProcessKind,
  system::{EventKind, NativeEventAction},
};

use crate::{
  models::{
    AcceptedJobControl, AcceptedJobRun, JobDb, JobDeletionInventory,
    JobLifecycleLock, JobLifecycleLocks, JobRunDb, JobRunInventory,
    JobRunStepDb, JobRuntimeObservation, OperationGuard, ProcessDb,
    RuntimeError, SystemState,
  },
  repositories::generic::*,
  utils,
};

mod recovery;
pub(crate) use recovery::spawn as spawn_reconciliation;

pub(crate) const RUN_LABEL: &str = "io.nanocl.job.run";
pub(crate) const INCARNATION_LABEL: &str = "io.nanocl.job.incarnation";
pub(crate) const STEP_LABEL: &str = "io.nanocl.job.step";

pub(crate) fn lifecycle_lock(key: &str) -> JobLifecycleLock {
  static LOCKS: OnceLock<JobLifecycleLocks> = OnceLock::new();
  let mut locks = LOCKS
    .get_or_init(Default::default)
    .lock()
    .unwrap_or_else(|error| error.into_inner());
  locks.retain(|_, lock| lock.strong_count() > 0);
  if let Some(lock) = locks.get(key).and_then(std::sync::Weak::upgrade) {
    return lock;
  }
  let lock = Arc::new(tokio::sync::Mutex::new(()));
  locks.insert(key.to_owned(), Arc::downgrade(&lock));
  lock
}

fn docker_error_kind(error: &bollard_next::errors::Error) -> String {
  match error {
    bollard_next::errors::Error::DockerResponseServerError {
      status_code,
      ..
    } => format!("Docker HTTP {status_code}"),
    _ => "Docker transport or response error".into(),
  }
}

fn preparation_failure(stage: &str, error: &IoError) -> String {
  let detail = if stage == "image" {
    super::image::pull_failure_diagnostic(error)
  } else if stage == "configuration" {
    utils::secret::missing_reference_diagnostic(error).or_else(|| {
      (error.context() == Some("Secret")
        && error.inner.kind() == std::io::ErrorKind::InvalidData)
        .then(|| "Secret configuration is invalid".to_owned())
    })
  } else {
    error
      .inner
      .get_ref()
      .and_then(|source| source.downcast_ref::<bollard_next::errors::Error>())
      .map(docker_error_kind)
  };
  let message = match stage {
    "image" => "Job image preparation failed",
    "configuration" => "Job secret or runtime configuration preparation failed",
    _ => "Job network preflight failed",
  };
  match detail {
    Some(detail) => format!("{message}: {detail}"),
    None => message.to_owned(),
  }
}

fn create_error(error: bollard_next::errors::Error) -> IoError {
  let kind = docker_error_kind(&error);
  if super::process::docker_request_rejected(&error) {
    std::io::Error::new(
      std::io::ErrorKind::InvalidInput,
      format!("Container creation rejected ({kind})"),
    )
    .into()
  } else {
    RuntimeError::unconfirmed(std::io::Error::new(
      std::io::ErrorKind::Interrupted,
      format!("Container creation outcome is unconfirmed ({kind})"),
    ))
  }
}

fn conflict(message: &str) -> IoError {
  IoError::with_context(
    "Job execution",
    std::io::Error::new(std::io::ErrorKind::WouldBlock, message),
  )
}

fn network_modes(job: &Job) -> Vec<String> {
  job
    .spec
    .containers
    .iter()
    .map(super::network::container_network_mode)
    .collect()
}

fn labelled_step(
  name: &str,
  incarnation: uuid::Uuid,
  labels: Option<&HashMap<String, String>>,
) -> IoResult<(uuid::Uuid, i32)> {
  let label = |key: &str| {
    labels
      .and_then(|labels| labels.get(key))
      .map(String::as_str)
  };
  if label("io.nanocl.kind") != Some("job")
    || label("io.nanocl.j") != Some(name)
    || label(INCARNATION_LABEL) != Some(incarnation.to_string().as_str())
  {
    return Err(conflict(
      "Docker container does not belong to this exact Job run",
    ));
  }
  let run = label(RUN_LABEL)
    .and_then(|raw| {
      raw
        .parse::<uuid::Uuid>()
        .ok()
        .filter(|key| key.to_string() == raw)
    })
    .ok_or_else(|| {
      conflict("Job container run identity is missing or invalid")
    })?;
  let index = label(STEP_LABEL)
    .and_then(|value| value.parse::<i32>().ok())
    .filter(|index| *index >= 0)
    .ok_or_else(|| {
      conflict("Job container step identity is missing or invalid")
    })?;
  Ok((run, index))
}

pub(crate) fn runtime_step(
  run: &JobRunDb,
  runtime: &ContainerInspectResponse,
) -> IoResult<i32> {
  let (key, index) = labelled_step(
    &run.job_name,
    run.incarnation_key,
    runtime
      .config
      .as_ref()
      .and_then(|config| config.labels.as_ref()),
  )?;
  if key != run.key {
    return Err(conflict(
      "Docker container does not belong to this exact Job run",
    ));
  }
  Ok(index)
}

fn observation(
  runtime: &ContainerInspectResponse,
) -> IoResult<JobRuntimeObservation> {
  let observed = runtime
    .state
    .as_ref()
    .ok_or_else(|| conflict("Docker container state is unavailable"))?;
  if observed.running == Some(true) || observed.restarting == Some(true) {
    return Ok(JobRuntimeObservation::Running);
  }
  if observed.running != Some(false) {
    return Err(conflict("Docker container running state is unknown"));
  }
  let started = observed.started_at.as_deref().is_some_and(|time| {
    !time.starts_with("0001-")
      && time.parse::<chrono::DateTime<chrono::Utc>>().is_ok()
  });
  if !started {
    return Ok(JobRuntimeObservation::NotStarted);
  }
  let finished = observed.finished_at.as_deref().is_some_and(|time| {
    !time.starts_with("0001-")
      && time.parse::<chrono::DateTime<chrono::Utc>>().is_ok()
  });
  if !finished {
    return Err(conflict("Docker has not confirmed a finished execution"));
  }
  observed
    .exit_code
    .map(JobRuntimeObservation::Exited)
    .ok_or_else(|| conflict("Docker did not report the actual exit code"))
}

async fn runtime_config(
  job: &Job,
  run: &JobRunDb,
  index: i32,
  item: &Config,
  state: &SystemState,
) -> IoResult<Config> {
  let mut container = item.clone();
  // Called under the lifecycle lock after can_execute verified this exact
  // run. Only limits may follow a resize while an earlier step was running.
  let live =
    JobDb::transform_read_by_pk(&run.job_name, &state.inner.pool).await?;
  if live.incarnation_key != run.incarnation_key
    || live.current_run_key != Some(run.key)
  {
    return Err(conflict("Job execution changed before container creation"));
  }
  if live.spec_key != run.spec_key {
    let step = live
      .spec
      .containers
      .get(index as usize)
      .ok_or_else(|| conflict("Missing Job step after resize"))?;
    nanocl_stubs::resize::ContainerLimits::from_config(step)
      .apply(&mut container);
  }
  let mut labels = container.labels.take().unwrap_or_default();
  labels.insert("io.nanocl".into(), "enabled".into());
  labels.insert("io.nanocl.kind".into(), "job".into());
  labels.insert("io.nanocl.j".into(), run.job_name.clone());
  labels.insert(RUN_LABEL.into(), run.key.to_string());
  labels.insert(INCARNATION_LABEL.into(), run.incarnation_key.to_string());
  labels.insert(STEP_LABEL.into(), index.to_string());
  container.labels = Some(labels);
  let env_secrets =
    utils::secret::load_env_secrets(&job.spec.secrets, state).await?;
  // Secret injection only affects this disposable runtime configuration. The
  // accepted immutable specification is never replaced with this value.
  let secret_dir = utils::secret::create_tls_secrets(
    &job.spec.name,
    &ProcessKind::Job,
    &job.spec.secrets,
    state,
  )
  .await?;
  container.env = Some(
    container
      .env
      .unwrap_or_default()
      .into_iter()
      .chain(env_secrets)
      .collect(),
  );
  let host = container.host_config.unwrap_or_default();
  let mut binds = host.binds.clone().unwrap_or_default();
  binds.push(format!("{secret_dir}/:/opt/nanocl.io/secrets"));
  container.host_config = Some(HostConfig {
    network_mode: Some(super::network::resolve_network_mode(host.network_mode)),
    binds: Some(binds),
    ..host
  });
  Ok(container)
}

fn immutable_id(id: Option<String>) -> IoResult<String> {
  id.filter(|id| !id.trim().is_empty())
    .ok_or_else(|| conflict("Job container inventory has no immutable ID"))
}

/// Inventory uses retained run labels as well as immutable recorded IDs. It
/// catches a crash between Docker creation and recording the returned ID.
async fn inventory(
  run: &JobRunDb,
  state: &SystemState,
) -> IoResult<Vec<(i32, String, ContainerInspectResponse)>> {
  let steps = JobRunDb::steps(run.key, &state.inner.pool).await?;
  Ok(inspect_run(run, &steps, state).await?.present)
}

async fn inspect_run(
  run: &JobRunDb,
  steps: &[JobRunStepDb],
  state: &SystemState,
) -> IoResult<JobRunInventory> {
  let containers = list_containers(
    vec![
      format!("{RUN_LABEL}={}", run.key),
      format!("{INCARNATION_LABEL}={}", run.incarnation_key),
    ],
    state,
  )
  .await?;
  let ids = containers
    .into_iter()
    .map(|container| immutable_id(container.id))
    .collect::<IoResult<Vec<_>>>()?;
  inspect_inventory(run, steps, ids, None, state).await
}

/// Check both directions: the labelled step may have a recorded ID, and the
/// inspected ID may already be recorded against a different step or run.
async fn inventory_step(
  run: &JobRunDb,
  steps: &[JobRunStepDb],
  id: &str,
  runtime: &ContainerInspectResponse,
  state: &SystemState,
) -> IoResult<usize> {
  if runtime.id.as_deref() != Some(id) {
    return Err(conflict(
      "Docker inspection changed the immutable container ID",
    ));
  }
  let index = runtime_step(run, runtime)?;
  let position = steps
    .iter()
    .position(|step| step.step_index == index)
    .ok_or_else(|| {
      conflict(
        "Docker container refers to a step outside the accepted definition",
      )
    })?;
  match steps[position].container_id.as_deref() {
    Some(expected) if expected != id => {
      return Err(conflict(
        "More than one container identifies the same Job run step",
      ));
    }
    None
      if steps
        .iter()
        .any(|step| step.container_id.as_deref() == Some(id))
        || JobRunStepDb::recorded_position(id, &state.inner.pool)
          .await?
          .is_some_and(|recorded| recorded != (run.key, index)) =>
    {
      return Err(conflict("Container ID belongs to another Job run step"));
    }
    _ => {}
  }
  Ok(position)
}

async fn list_containers(
  labels: Vec<String>,
  state: &SystemState,
) -> IoResult<Vec<ContainerSummary>> {
  state
    .inner
    .docker_api
    .list_containers(Some(ListContainersOptions {
      all: true,
      filters: Some(HashMap::from([("label".to_owned(), labels)])),
      ..Default::default()
    }))
    .await
    .map_err(|error| {
      IoError::interrupted("Job runtime inventory", &docker_error_kind(&error))
    })
}

async fn inspect_inventory(
  run: &JobRunDb,
  steps: &[JobRunStepDb],
  mut ids: Vec<String>,
  previously_absent: Option<&std::collections::HashSet<String>>,
  state: &SystemState,
) -> IoResult<JobRunInventory> {
  let mut inventory = JobRunInventory::default();
  for step in steps {
    if let Some(id) = &step.container_id {
      let id = immutable_id(Some(id.clone()))?;
      if previously_absent.is_some_and(|absent| absent.contains(&id)) {
        inventory.absent.push((step.step_index, id));
      } else {
        ids.push(id);
      }
    }
  }
  ids.sort();
  ids.dedup();
  let mut positions = HashMap::new();
  for id in ids {
    let runtime =
      match state.inner.docker_api.inspect_container(&id, None).await {
        Ok(runtime) => runtime,
        Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 404,
          ..
        }) => {
          if let Some(step) = steps
            .iter()
            .find(|step| step.container_id.as_deref() == Some(&id))
          {
            inventory.absent.push((step.step_index, id));
          }
          continue;
        }
        Err(error) => {
          return Err(IoError::interrupted(
            "Job immutable container inspection",
            &docker_error_kind(&error),
          ));
        }
      };
    let position = inventory_step(run, steps, &id, &runtime, state).await?;
    let index = steps[position].step_index;
    if positions.insert(index, id.clone()).is_some() {
      return Err(conflict(
        "More than one container identifies the same Job run step",
      ));
    }
    inventory.present.push((index, id, runtime));
  }
  inventory.present.sort_by_key(|(index, _, _)| *index);
  Ok(inventory)
}

async fn record_observation(
  run: &JobRunDb,
  index: i32,
  id: &str,
  runtime: &ContainerInspectResponse,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<JobRuntimeObservation> {
  JobRunDb::attach_container(run, index, id, owner.clone(), &state.inner.pool)
    .await?;
  let observed = observation(runtime)?;
  let (step_state, code) = match observed {
    JobRuntimeObservation::Running => ("Running", None),
    JobRuntimeObservation::NotStarted => return Ok(observed),
    JobRuntimeObservation::Exited(0) => ("Succeeded", Some(0)),
    JobRuntimeObservation::Exited(code) => ("Failed", Some(code)),
  };
  JobRunDb::update_step(
    run,
    index,
    step_state,
    code,
    None,
    owner.clone(),
    &state.inner.pool,
  )
  .await?;
  // Process rows are a current runtime view. Their removal cannot delete the
  // durable step IDs/results kept separately in job_run_steps.
  utils::system::sync_process(&run.job_name, "job", runtime, state).await?;
  Ok(observed)
}

fn terminal_event(
  job_name: &str,
  outcome: &str,
  diagnostic: Option<&str>,
) -> (NativeEventAction, EventKind, String) {
  let (action, kind, summary) = match outcome {
    "Succeeded" => {
      return (
        NativeEventAction::Finish,
        EventKind::Normal,
        format!("Job {job_name} completed successfully"),
      );
    }
    "Interrupted" => (
      NativeEventAction::Stop,
      EventKind::Normal,
      "was interrupted",
    ),
    _ => (NativeEventAction::Fail, EventKind::Error, "failed"),
  };
  let mut note = format!("Job {job_name} {summary}");
  if let Some(detail) = diagnostic {
    note.push_str(": ");
    note.push_str(detail);
  }
  (action, kind, note)
}

fn step_exit_reason(index: i32, code: i64, oom_killed: bool) -> String {
  if oom_killed {
    format!("Step {index} ran out of memory (exit code {code})")
  } else {
    format!("Step {index} exited with code {code}")
  }
}

fn confirmed_oom_exit(
  runtime: &ContainerInspectResponse,
  id: &str,
  code: i64,
) -> bool {
  runtime.id.as_deref() == Some(id)
    && runtime.state.as_ref().is_some_and(|state| {
      state.oom_killed == Some(true)
        && state.running == Some(false)
        && state.restarting != Some(true)
        && state.exit_code == Some(code)
    })
}

async fn finish(
  run: &JobRunDb,
  outcome: &str,
  reason: Option<String>,
  exit: Option<(&str, i64, bool)>,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  // The caller constructs this diagnostic from known execution facts. Stored
  // step errors and arbitrary Docker response text do not belong in events.
  let (action, kind, note) =
    terminal_event(&run.job_name, outcome, reason.as_deref());
  if !JobRunDb::finish(run, outcome, reason, owner.clone(), &state.inner.pool)
    .await?
  {
    return Ok(());
  }
  if let Ok(job) =
    JobDb::transform_read_by_pk(&run.job_name, &state.inner.pool).await
    && job.incarnation_key == run.incarnation_key
    && job.current_run_key == Some(run.key)
  {
    state
      .emit_action_sync(
        &job.clone().into(),
        action,
        kind,
        "state_sync",
        Some(note),
        exit.map(|(id, code, oom_killed)| {
          let mut metadata =
            serde_json::json!({"ContainerId": id, "ExitCode": code});
          if oom_killed {
            metadata["OOMKilled"] = true.into();
          }
          metadata
        }),
      )
      .await;
    schedule_ttl(&job, run.key, state);
  }
  Ok(())
}

fn schedule_ttl(job: &Job, run: uuid::Uuid, state: &SystemState) {
  let Some(ttl) = job.spec.ttl else {
    return;
  };
  let job = job.clone();
  let state = state.clone();
  ntex::rt::spawn(async move {
    ntex::time::sleep(Duration::from_secs(ttl as u64)).await;
    if let Err(error) = crate::tasks::job::delete_if_current(
      &job.spec.name,
      job.incarnation_key,
      run,
      &state,
    )
    .await
    {
      log::debug!("Job TTL cleanup deferred for run {run}: {error}");
    }
  });
}

/// Settle only after fresh evidence proves no runtime is still executing. A
/// stopped first step never establishes success for an unexecuted later step.
async fn settle_observed(
  run: &JobRunDb,
  fallback: &str,
  reason: String,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<bool> {
  let observed = inventory(run, state).await?;
  settle_inventory(run, &observed, fallback, reason, owner, state).await
}

async fn settle_inventory(
  run: &JobRunDb,
  observed: &[(i32, String, ContainerInspectResponse)],
  fallback: &str,
  reason: String,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<bool> {
  let mut running = false;
  let mut uncertain_creation = false;
  let present = observed
    .iter()
    .map(|(_, id, _)| id.clone())
    .collect::<std::collections::HashSet<_>>();
  for (index, id, runtime) in observed {
    match record_observation(run, *index, id, runtime, owner, state).await? {
      JobRuntimeObservation::Running => running = true,
      JobRuntimeObservation::NotStarted => {
        JobRunDb::update_step(
          run,
          *index,
          fallback,
          None,
          Some(reason.clone()),
          owner.clone(),
          &state.inner.pool,
        )
        .await?;
      }
      JobRuntimeObservation::Exited(_) => {}
    }
  }
  for step in JobRunDb::steps(run.key, &state.inner.pool).await? {
    if step.finished_at.is_none()
      && step
        .container_id
        .as_ref()
        .is_some_and(|id| !present.contains(id))
    {
      JobRunDb::update_step(
        run,
        step.step_index,
        "Interrupted",
        None,
        Some("Container is absent; no exit code was observed".into()),
        owner.clone(),
        &state.inner.pool,
      )
      .await?;
    } else if step.finished_at.is_none()
      && step.container_id.is_none()
      && matches!(step.state.as_str(), "Creating" | "Unknown" | "Running")
      && run.cancellation_requested
    {
      JobRunDb::update_step(
        run,
        step.step_index,
        "Interrupted",
        None,
        Some("Cancelled before any container was observed".into()),
        owner.clone(),
        &state.inner.pool,
      )
      .await?;
    } else if fallback == "Interrupted"
      && step.finished_at.is_none()
      && step.container_id.is_none()
      && matches!(step.state.as_str(), "Creating" | "Unknown" | "Running")
    {
      uncertain_creation = true;
    } else if fallback == "Failed"
      && step.finished_at.is_none()
      && step.container_id.is_none()
      && step.error.is_some()
    {
      JobRunDb::update_step(
        run,
        step.step_index,
        "Failed",
        None,
        step.error.clone(),
        owner.clone(),
        &state.inner.pool,
      )
      .await?;
    }
  }
  if running || uncertain_creation {
    JobRunDb::mark_unknown(run, reason, owner.clone(), &state.inner.pool)
      .await?;
    return Ok(false);
  }
  let steps = JobRunDb::steps(run.key, &state.inner.pool).await?;
  let all_succeeded = steps
    .iter()
    .all(|step| step.state == "Succeeded" && step.exit_code == Some(0));
  let failed_step = steps.iter().find(|step| {
    step.state == "Failed" || step.exit_code.is_some_and(|code| code != 0)
  });
  let outcome = if fallback == "Interrupted" && run.cancellation_requested {
    "Interrupted"
  } else if fallback == "Failed" {
    "Failed"
  } else if all_succeeded {
    "Succeeded"
  } else if failed_step.is_some() {
    "Failed"
  } else {
    fallback
  };
  let (reason, exit) = if outcome == "Failed"
    && let Some(step) = failed_step
    && let Some((code, oom_killed)) =
      settled_step_exit(step, observed, fallback)
  {
    (
      format!(
        "{}. {reason}",
        step_exit_reason(step.step_index, code, oom_killed)
      ),
      step
        .container_id
        .as_deref()
        .map(|id| (id, code, oom_killed)),
    )
  } else {
    (reason, None)
  };
  finish(run, outcome, Some(reason), exit, owner, state).await?;
  Ok(true)
}

fn settled_step_exit(
  step: &JobRunStepDb,
  observed: &[(i32, String, ContainerInspectResponse)],
  fallback: &str,
) -> Option<(i64, bool)> {
  let code = step.exit_code.filter(|code| *code != 0)?;
  let Some((_, id, runtime)) = observed
    .iter()
    .find(|(index, _, _)| *index == step.step_index)
  else {
    // Recovery can still report the recorded exit after container removal.
    // On a wait failure the recorded code may itself be unconfirmed.
    return (fallback == "Interrupted").then_some((code, false));
  };
  if step.container_id.as_deref() != Some(id.as_str())
    || !matches!(observation(runtime), Ok(JobRuntimeObservation::Exited(actual)) if actual == code)
  {
    return None;
  }
  Some((code, confirmed_oom_exit(runtime, id, code)))
}

async fn fail_execution(
  run: &JobRunDb,
  index: Option<i32>,
  reason: String,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  let reason = match index {
    Some(index) => format!("Step {index}: {reason}"),
    None => reason,
  };
  if let Some(index) = index {
    JobRunDb::update_step(
      run,
      index,
      "Unknown",
      None,
      Some(reason.clone()),
      owner.clone(),
      &state.inner.pool,
    )
    .await?;
  }
  match settle_observed(run, "Failed", reason.clone(), owner, state).await {
    Ok(_) => Ok(()),
    Err(observation_error) => {
      JobRunDb::mark_unknown(
        run,
        format!(
          "{reason}; runtime observation unavailable: {observation_error}"
        ),
        owner.clone(),
        &state.inner.pool,
      )
      .await?;
      Ok(())
    }
  }
}

/// Executes only the admitted immutable revision. No historical container is
/// restarted, and no step is launched after cancellation or ownership loss.
pub(crate) async fn execute(
  accepted: &AcceptedJobRun,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  let run = &accepted.run;
  let job = &accepted.job;
  if let Err(error) =
    super::network::ensure_networks(network_modes(job), state).await
  {
    let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
    return fail_execution(
      run,
      None,
      preparation_failure("network", &error),
      owner,
      state,
    )
    .await;
  }
  for (position, container) in job.spec.containers.iter().enumerate() {
    let index =
      i32::try_from(position).map_err(|_| conflict("Too many Job steps"))?;
    {
      let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
      if !JobRunDb::begin_step(run, index, owner.clone(), &state.inner.pool)
        .await?
      {
        return Ok(());
      }
    }
    let prepared = super::image::download(
      &container.image.clone().unwrap_or_default(),
      job.spec.image_pull_secret.clone(),
      job.spec.image_pull_policy.clone().unwrap_or_default(),
      job,
      state,
    )
    .await;
    match prepared {
      Ok(()) => (),
      Err(error) => {
        let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
        return fail_execution(
          run,
          Some(index),
          preparation_failure("image", &error),
          owner,
          state,
        )
        .await;
      }
    };
    let id = {
      let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
      if !JobRunDb::can_execute(run, owner.clone(), &state.inner.pool).await? {
        return Ok(());
      }
      let config = match runtime_config(job, run, index, container, state).await
      {
        Ok(config) => config,
        Err(error) => {
          return fail_execution(
            run,
            Some(index),
            preparation_failure("configuration", &error),
            owner,
            state,
          )
          .await;
        }
      };
      let name = format!(
        "{}-{index}-{}.j",
        run.job_name,
        utils::key::generate_short_id(6)
      );
      let created = state
        .inner
        .docker_api
        .create_container(
          Some(CreateContainerOptions {
            name: Some(name),
            ..Default::default()
          }),
          config,
        )
        .await
        .map_err(create_error);
      let id = match created {
        Ok(created) => created.id,
        Err(error) => {
          let uncertain = RuntimeError::is_uncertain(&error);
          let reason = format!("Step {index}: {error}");
          JobRunDb::update_step(
            run,
            index,
            if uncertain { "Unknown" } else { "Failed" },
            None,
            Some(reason.clone()),
            owner.clone(),
            &state.inner.pool,
          )
          .await?;
          if uncertain {
            JobRunDb::mark_unknown(
              run,
              reason,
              owner.clone(),
              &state.inner.pool,
            )
            .await?;
            return Ok(());
          }
          return finish(run, "Failed", Some(reason), None, owner, state).await;
        }
      };
      if !JobRunDb::attach_container(
        run,
        index,
        &id,
        owner.clone(),
        &state.inner.pool,
      )
      .await?
      {
        return Err(conflict(
          "Created container could not be associated with its exact run",
        ));
      }
      if !JobRunDb::can_execute(run, owner.clone(), &state.inner.pool).await? {
        return Ok(());
      }
      if let Err(error) = state
        .inner
        .docker_api
        .start_container(&id, None::<StartContainerOptions>)
        .await
      {
        return fail_execution(
          run,
          Some(index),
          format!("Container start failed ({})", docker_error_kind(&error)),
          owner,
          state,
        )
        .await;
      }
      JobRunDb::update_step(
        run,
        index,
        "Running",
        None,
        None,
        owner.clone(),
        &state.inner.pool,
      )
      .await?;
      if let Ok(runtime) =
        state.inner.docker_api.inspect_container(&id, None).await
        && utils::system::sync_process(&run.job_name, "job", &runtime, state)
          .await
          .is_err()
      {
        // Process inventory is disposable; its failure must not abandon the
        // wait observer after Docker has already started the command.
        log::warn!(
          "Job process observation refresh deferred for run {} container {id}",
          run.key
        );
      }
      state
        .emit_action_sync(
          &job.clone().into(),
          NativeEventAction::Start,
          EventKind::Normal,
          "state_sync",
          Some(format!("Job {} started step {index}", run.job_name)),
          None,
        )
        .await;
      id
    };
    let mut waits = state.inner.docker_api.wait_container(
      &id,
      Some(WaitContainerOptions {
        condition: "not-running".to_owned(),
      }),
    );
    let waited = waits.next().await;
    drop(waits);
    let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
    let current = JobRunDb::get(run.key, &state.inner.pool).await?;
    if current.finished_at.is_some() || current.cancellation_requested {
      return Ok(());
    }
    let result = match waited {
      Some(Ok(exit))
        if exit
          .error
          .as_ref()
          .and_then(|error| error.message.as_ref())
          .is_some_and(|message| !message.is_empty()) =>
      {
        Err("Docker wait reported an execution error".into())
      }
      Some(Ok(exit)) => {
        match state.inner.docker_api.inspect_container(&id, None).await {
          Ok(runtime) if runtime_step(run, &runtime)? == index => {
            match observation(&runtime)? {
              JobRuntimeObservation::Exited(code)
                if code == exit.status_code =>
              {
                Ok((code, confirmed_oom_exit(&runtime, &id, code)))
              }
              _ => Err(
                "Docker did not confirm that the waited container stopped"
                  .into(),
              ),
            }
          }
          Err(bollard_next::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
          }) => Ok((exit.status_code, false)),
          _ => Err("Docker wait result could not be confirmed".into()),
        }
      }
      Some(Err(bollard_next::errors::Error::DockerContainerWaitError {
        code,
        ..
      })) => match state.inner.docker_api.inspect_container(&id, None).await {
        Ok(runtime) if runtime_step(run, &runtime)? == index => {
          match observation(&runtime)? {
            JobRuntimeObservation::Exited(observed) if observed == code => {
              Ok((code, confirmed_oom_exit(&runtime, &id, code)))
            }
            _ => Err(
              "Docker wait exit was followed by an unconfirmed runtime state"
                .into(),
            ),
          }
        }
        Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 404,
          ..
        }) => Ok((code, false)),
        _ => {
          JobRunDb::update_step(run, index, "Failed", Some(code), Some(format!("Container exited with code {code}; runtime confirmation is unavailable")), owner.clone(), &state.inner.pool).await?;
          Err("Docker wait exit was observed but runtime confirmation is unavailable".into())
        }
      },
      // A transport error is not an execution result. The common failure
      // observer records any subsequently confirmed exit, while preserving the
      // wait error and preventing the remaining steps from being launched.
      Some(Err(error)) => Err(format!(
        "Container wait failed ({})",
        docker_error_kind(&error)
      )),
      None => Err("Docker wait ended without an execution result".to_owned()),
    };
    let (code, mut oom_killed) = match result {
      Ok(exit) => exit,
      Err(error) => {
        return fail_execution(run, Some(index), error, owner, state).await;
      }
    };
    JobRunDb::update_step(
      run,
      index,
      if code == 0 { "Succeeded" } else { "Failed" },
      Some(code),
      if code == 0 {
        None
      } else {
        Some(format!("Container exited with code {code}"))
      },
      owner.clone(),
      &state.inner.pool,
    )
    .await?;
    if let Ok(runtime) =
      state.inner.docker_api.inspect_container(&id, None).await
      && runtime_step(run, &runtime)? == index
    {
      oom_killed |= confirmed_oom_exit(&runtime, &id, code);
      if let Err(error) =
        utils::system::sync_process(&run.job_name, "job", &runtime, state).await
      {
        log::warn!(
          "Job process observation refresh deferred for {}: {error}",
          run.key
        );
      }
    }
    if code != 0 {
      return finish(
        run,
        "Failed",
        Some(step_exit_reason(index, code, oom_killed)),
        Some((&id, code, oom_killed)),
        owner,
        state,
      )
      .await;
    }
  }
  let _serialized = lifecycle_lock(&run.job_name).lock_owned().await;
  if JobRunDb::can_execute(run, owner.clone(), &state.inner.pool).await? {
    finish(run, "Succeeded", None, None, owner, state).await?;
  }
  Ok(())
}

/// Confirm the immutable ID again even if stop reports already stopped or absent.
async fn stop_container(
  run: &JobRunDb,
  index: i32,
  id: &str,
  runtime: &ContainerInspectResponse,
  state: &SystemState,
) -> IoResult<Option<ContainerInspectResponse>> {
  if observation(runtime)? == JobRuntimeObservation::Running {
    match state
      .inner
      .docker_api
      .stop_container(id, None::<StopContainerOptions>)
      .await
    {
      Ok(_)
      | Err(bollard_next::errors::Error::DockerResponseServerError {
        status_code: 404,
        ..
      }) => {}
      Err(error) => {
        return Err(IoError::interrupted(
          "Stop Job container",
          &docker_error_kind(&error),
        ));
      }
    }
  }
  let confirmed = match state.inner.docker_api.inspect_container(id, None).await
  {
    Ok(runtime) => runtime,
    Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 404,
      ..
    }) => return Ok(None),
    Err(error) => {
      return Err(IoError::interrupted(
        "Confirm Job container stopped",
        &docker_error_kind(&error),
      ));
    }
  };
  if confirmed.id.as_deref() != Some(id)
    || runtime_step(run, &confirmed)? != index
    || observation(&confirmed)? == JobRuntimeObservation::Running
  {
    return Err(conflict("Job container stop was not confirmed"));
  }
  Ok(Some(confirmed))
}

async fn stop_run(
  run: &JobRunDb,
  observed: &[(i32, String, ContainerInspectResponse)],
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  if run.finished_at.is_none() {
    let steps = JobRunDb::steps(run.key, &state.inner.pool).await?;
    for (index, id, _) in observed {
      let missing_id = steps.iter().any(|step| {
        step.step_index == *index
          && step.finished_at.is_none()
          && step.container_id.is_none()
      });
      if missing_id
        && !JobRunDb::attach_container(
          run,
          *index,
          id,
          owner.clone(),
          &state.inner.pool,
        )
        .await?
      {
        return Err(conflict(
          "Observed container could not be recorded before stopping its Job step",
        ));
      }
    }
  }
  for (index, id, runtime) in observed {
    if let Some(confirmed) =
      stop_container(run, *index, id, runtime, state).await?
    {
      record_observation(run, *index, id, &confirmed, owner, state).await?;
    }
  }
  Ok(())
}

impl JobDeletionInventory {
  fn add(&mut self, id: String, run: uuid::Uuid, index: i32) -> IoResult<()> {
    if let Some(previous) = self.by_id.insert(id.clone(), (run, index))
      && previous != (run, index)
    {
      return Err(conflict("Container ID belongs to another Job run step"));
    }
    if self
      .by_run
      .entry(run)
      .or_default()
      .insert(index, id.clone())
      .is_some_and(|previous| previous != id)
    {
      return Err(conflict(
        "More than one container identifies the same Job run step",
      ));
    }
    Ok(())
  }

  async fn load(job: &Job, state: &SystemState) -> IoResult<Self> {
    let mut inventory = Self::default();
    let incarnation = job.incarnation_key;
    for container in
      list_containers(vec![format!("{INCARNATION_LABEL}={incarnation}")], state)
        .await?
    {
      let id = immutable_id(container.id)?;
      let (run, index) =
        labelled_step(&job.spec.name, incarnation, container.labels.as_ref())?;
      inventory.add(id, run, index)?;
    }
    let ids = inventory.by_id.keys().cloned().collect::<Vec<_>>();
    for process in
      ProcessDb::job_cleanup_observations(incarnation, &ids, &state.inner.pool)
        .await?
    {
      let id = immutable_id(process.data.id)?;
      if process.kind != ProcessKind::Job
        || process.kind_key != job.spec.name
        || process.node_name != state.inner.config.hostname
        || id != process.key
      {
        return Err(conflict(
          "Process does not belong to the accepted Job deletion",
        ));
      }
      let labels = process
        .data
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
      let (run, index) = labelled_step(&job.spec.name, incarnation, labels)?;
      inventory.process_ids.insert(id.clone());
      inventory.add(id, run, index)?;
    }
    Ok(inventory)
  }

  // Inspect recorded IDs even when no listing or Process row mentions them.
  // A rejected delete leaves the active executor in charge of its run.
  pub(crate) async fn preflight(
    job: &Job,
    state: &SystemState,
  ) -> IoResult<Self> {
    let mut inventory = Self::load(job, state).await?;
    let pool = &state.inner.pool;
    let mut after = None;
    let mut claimed_runs_seen = 0;
    loop {
      let page =
        JobRunDb::incarnation_page(job.incarnation_key, after, pool).await?;
      let Some(last) = page.last() else {
        break;
      };
      after = Some(last.key);
      let mut steps = page_steps(&page, state).await?;
      for run in page {
        let mut run_steps = steps.remove(&run.key).unwrap_or_default();
        let inspected =
          inventory.inspect_steps(&run, &mut run_steps, state).await?;
        if run.finished_at.is_some() {
          inventory
            .absent_terminal_ids
            .extend(inspected.absent.into_iter().map(|(_, id)| id));
        }
        if inventory.by_run.contains_key(&run.key) {
          claimed_runs_seen += 1;
        }
      }
    }
    if claimed_runs_seen != inventory.by_run.len() {
      return Err(conflict(
        "Container refers to a run outside the retained Job history",
      ));
    }
    Ok(inventory)
  }

  async fn inspect_steps(
    &self,
    run: &JobRunDb,
    steps: &mut [JobRunStepDb],
    state: &SystemState,
  ) -> IoResult<JobRunInventory> {
    let claims = self.by_run.get(&run.key);
    let mut matched = 0;
    for step in steps.iter_mut() {
      let position = (run.key, step.step_index);
      let claimed = claims.and_then(|claims| claims.get(&step.step_index));
      if claimed.is_some() {
        matched += 1;
      }
      if let Some(recorded) = &step.container_id {
        if self
          .by_id
          .get(recorded)
          .is_some_and(|owner| *owner != position)
          || claimed.is_some_and(|id| id != recorded)
        {
          return Err(conflict(
            "Inventory conflicts with the recorded Job run step",
          ));
        }
      } else if let Some(id) = claimed {
        if JobRunStepDb::recorded_position(id, &state.inner.pool)
          .await?
          .is_some_and(|owner| owner != position)
        {
          return Err(conflict("Container ID belongs to another Job run step"));
        }
        // Include a discovered or previously inspected ID in this scan only.
        step.container_id = Some(id.clone());
      }
    }
    if matched != claims.map_or(0, HashMap::len) {
      return Err(conflict(
        "Container refers to a step outside the accepted definition",
      ));
    }
    inspect_inventory(
      run,
      steps,
      Vec::new(),
      run
        .finished_at
        .is_some()
        .then_some(&self.absent_terminal_ids),
      state,
    )
    .await
  }
}

async fn page_steps(
  page: &[JobRunDb],
  state: &SystemState,
) -> IoResult<HashMap<uuid::Uuid, Vec<JobRunStepDb>>> {
  let keys = page.iter().map(|run| run.key).collect::<Vec<_>>();
  let mut steps = HashMap::<_, Vec<_>>::new();
  for step in JobRunDb::steps_for_runs(&keys, &state.inner.pool).await? {
    steps.entry(step.run_key).or_default().push(step);
  }
  Ok(steps)
}

async fn remove_run(
  run: &JobRunDb,
  mut steps: Vec<JobRunStepDb>,
  deletion: &mut JobDeletionInventory,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  let pool = &state.inner.pool;
  let mut inventory = deletion.inspect_steps(run, &mut steps, state).await?;
  deletion.by_run.remove(&run.key);
  if run.finished_at.is_none() {
    // Both Docker and cached Process claims have been checked before any stop
    // or Process refresh. Settlement may create observations for these IDs.
    stop_run(run, &inventory.present, owner, state).await?;
    deletion
      .process_ids
      .extend(inventory.present.iter().map(|(_, id, _)| id.clone()));
    inventory = inspect_run(run, &steps, state).await?;
    for (index, id, _) in &inventory.present {
      if !steps.iter().any(|step| {
        step.step_index == *index && step.container_id.as_deref() == Some(id)
      }) {
        return Err(conflict("Job runtime inventory changed during deletion"));
      }
      deletion.process_ids.insert(id.clone());
    }
    if !settle_inventory(
      run,
      &inventory.present,
      "Interrupted",
      "Job delete requested".into(),
      owner,
      state,
    )
    .await?
    {
      return Err(conflict("Job runtime stop remains unconfirmed"));
    }
  }
  for (index, id, runtime) in inventory.present {
    // A terminal run needs no settlement. If it restarted after this fresh
    // inspection, Docker's non-forced removal must refuse the running ID.
    let stopped = run.finished_at.is_some()
      && observation(&runtime)? != JobRuntimeObservation::Running;
    if stopped
      || stop_container(run, index, &id, &runtime, state)
        .await?
        .is_some()
    {
      match state
        .inner
        .docker_api
        .remove_container(
          &id,
          Some(RemoveContainerOptions {
            force: false,
            ..Default::default()
          }),
        )
        .await
      {
        Ok(())
        | Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 404,
          ..
        }) => {}
        Err(error) => {
          return Err(IoError::interrupted(
            "Remove Job container",
            &docker_error_kind(&error),
          ));
        }
      }
    }
    if deletion.process_ids.contains(&id) {
      ProcessDb::delete_job_run_observation(run, index, &id, owner, pool)
        .await?;
    }
  }
  for (index, id) in inventory.absent {
    if deletion.process_ids.contains(&id) {
      ProcessDb::delete_job_run_observation(run, index, &id, owner, pool)
        .await?;
    }
  }
  Ok(())
}

async fn remove_incarnation(
  accepted: &AcceptedJobControl,
  preflight: Option<JobDeletionInventory>,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<()> {
  let pool = &state.inner.pool;
  let job = &accepted.job;
  let mut page =
    JobRunDb::incarnation_page(job.incarnation_key, None, pool).await?;
  if page.is_empty() {
    // Admission persists a run before Docker create. A never-started Job
    // needs no Docker scan, but cannot own a cached Process without a run.
    if !ProcessDb::job_cleanup_observations(job.incarnation_key, &[], pool)
      .await?
      .is_empty()
    {
      return Err(conflict(
        "Process refers to a run outside the retained Job history",
      ));
    }
    return Ok(());
  }
  let mut inventory = match preflight {
    Some(inventory) => inventory,
    None => JobDeletionInventory::load(job, state).await?,
  };
  let active = accepted
    .run
    .as_ref()
    .filter(|run| run.finished_at.is_none());
  if let Some(run) = active {
    let steps = JobRunDb::steps(run.key, pool).await?;
    remove_run(run, steps, &mut inventory, owner, state).await?;
  }
  while let Some(last) = page.last() {
    let after = Some(last.key);
    let mut steps = page_steps(&page, state).await?;
    for run in page {
      if active.is_some_and(|active| active.key == run.key) {
        continue;
      }
      if run.finished_at.is_none() {
        return Err(conflict(
          "An unfinished Job run is not the accepted current run",
        ));
      }
      remove_run(
        &run,
        steps.remove(&run.key).unwrap_or_default(),
        &mut inventory,
        owner,
        state,
      )
      .await?;
    }
    page = JobRunDb::incarnation_page(job.incarnation_key, after, pool).await?;
  }
  if !inventory.by_run.is_empty() {
    return Err(conflict(
      "Container refers to a run outside the retained Job history",
    ));
  }
  Ok(())
}

/// Caller holds the same local lifecycle lock as container create/start. The
/// durable cancellation flag was committed before this method was dispatched.
pub(crate) async fn control(
  accepted: &AcceptedJobControl,
  preflight: Option<JobDeletionInventory>,
  owner: &OperationGuard,
  state: &SystemState,
) -> IoResult<bool> {
  let deleting = accepted.operation.action == "delete";
  if !deleting && let Some(run) = &accepted.run {
    let observed = inventory(run, state).await?;
    stop_run(run, &observed, owner, state).await?;
    if run.finished_at.is_none()
      && !settle_observed(
        run,
        "Interrupted",
        format!("Job {} requested", accepted.operation.action),
        owner,
        state,
      )
      .await?
    {
      return Err(conflict("Job runtime stop remains unconfirmed"));
    }
  }
  if deleting {
    remove_incarnation(accepted, preflight, owner, state).await?;
    if accepted.job.spec.schedule.is_some() {
      utils::cron::remove_cron_rule(&accepted.job, state).await?;
    }
    JobDb::delete_operation(
      &accepted.operation,
      accepted.job.current_run_key,
      owner.clone(),
      &state.inner.pool,
    )
    .await
  } else {
    JobDb::complete_control(
      &accepted.operation,
      "completed",
      None,
      owner.clone(),
      &state.inner.pool,
    )
    .await
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use bollard_next::models::ContainerState;
  use nanocl_error::io::FromIo;

  #[test]
  fn job_terminal_events_distinguish_failed_steps_interruption_and_success() {
    assert_eq!(
      terminal_event("backup", "Failed", Some("Step 1 exited with code 7")),
      (
        NativeEventAction::Fail,
        EventKind::Error,
        "Job backup failed: Step 1 exited with code 7".into()
      )
    );
    assert_eq!(
      terminal_event("backup", "Interrupted", Some("Job stop requested")),
      (
        NativeEventAction::Stop,
        EventKind::Normal,
        "Job backup was interrupted: Job stop requested".into()
      )
    );
    assert_eq!(
      terminal_event(
        "backup",
        "Succeeded",
        Some("A recovery pass observed the runtime")
      ),
      (
        NativeEventAction::Finish,
        EventKind::Normal,
        "Job backup completed successfully".into()
      )
    );
  }

  #[test]
  fn job_preparation_failure_reports_safe_specific_causes() {
    let missing = utils::secret::missing_secret_reference("registry.test");
    let image = preparation_failure("image", &missing);
    let config = preparation_failure("configuration", &missing);
    assert!(image.contains("registry.test"));
    assert!(config.contains("registry.test"));

    let docker_error = bollard_next::errors::Error::DockerResponseServerError {
      status_code: 503,
      message: "secret-value-must-not-persist".into(),
    };
    let network = preparation_failure(
      "network",
      &docker_error.map_err_context(|| "network"),
    );
    assert!(network.contains("Docker HTTP 503"));
    assert!(!network.contains("secret-value"));

    let other = IoError::other("other", "secret-value-must-not-persist");
    for stage in ["network", "image", "configuration"] {
      assert!(!preparation_failure(stage, &other).contains("secret-value"));
    }
  }

  fn container_on(network: &str) -> Config {
    Config {
      host_config: Some(HostConfig {
        network_mode: Some(network.to_owned()),
        ..Default::default()
      }),
      ..Default::default()
    }
  }

  #[test]
  fn job_create_rejection_excludes_server_and_transport_uncertainty() {
    for status_code in [400, 404, 409, 408, 429, 500, 503] {
      let error =
        create_error(bollard_next::errors::Error::DockerResponseServerError {
          status_code,
          message: "secret-value-must-not-persist".into(),
        });
      let rejected = matches!(status_code, 400 | 404 | 409);
      assert_eq!(RuntimeError::is_uncertain(&error), !rejected);
      let expected = if rejected {
        format!("Container creation rejected (Docker HTTP {status_code})")
      } else {
        format!(
          "Container creation outcome is unconfirmed (Docker HTTP {status_code})"
        )
      };
      assert_eq!(error.to_string(), expected);
    }
    let error = create_error(bollard_next::errors::Error::RequestTimeoutError);
    assert!(RuntimeError::is_uncertain(&error));
    assert_eq!(
      error.to_string(),
      "Container creation outcome is unconfirmed (Docker transport or response error)"
    );
  }

  #[test]
  fn network_preflight_includes_every_job_container_mode() {
    let job = Job {
      spec: nanocl_stubs::job::JobSpec {
        containers: vec![
          container_on("private-api"),
          container_on("private-db"),
        ],
        ..Default::default()
      },
      ..Default::default()
    };
    assert_eq!(
      network_modes(&job),
      vec!["private-api".to_owned(), "private-db".to_owned()]
    );
  }

  #[test]
  fn created_container_default_exit_code_is_not_success() {
    let runtime = ContainerInspectResponse {
      state: Some(ContainerState {
        running: Some(false),
        exit_code: Some(0),
        started_at: Some("0001-01-01T00:00:00Z".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert_eq!(
      observation(&runtime).unwrap(),
      JobRuntimeObservation::NotStarted
    );
  }

  #[test]
  fn runtime_observation_requires_confirmed_exit_and_preserves_real_code() {
    let mut runtime = ContainerInspectResponse {
      state: Some(ContainerState {
        running: Some(false),
        exit_code: Some(7),
        started_at: Some("2026-10-27T18:00:00Z".into()),
        finished_at: Some("2026-10-27T18:00:01Z".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert_eq!(
      observation(&runtime).unwrap(),
      JobRuntimeObservation::Exited(7)
    );
    runtime.state.as_mut().unwrap().finished_at = None;
    assert!(observation(&runtime).is_err());
    runtime.state.as_mut().unwrap().running = Some(true);
    assert_eq!(
      observation(&runtime).unwrap(),
      JobRuntimeObservation::Running
    );
  }
  #[test]
  fn job_exit_requires_a_matching_stopped_container_to_report_oom() {
    let mut runtime = ContainerInspectResponse {
      id: Some("container".into()),
      state: Some(ContainerState {
        running: Some(false),
        exit_code: Some(137),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert!(!confirmed_oom_exit(&runtime, "container", 137));
    assert_eq!(
      step_exit_reason(1, 137, false),
      "Step 1 exited with code 137"
    );
    runtime.state.as_mut().unwrap().oom_killed = Some(true);
    assert!(confirmed_oom_exit(&runtime, "container", 137));
    assert_eq!(
      step_exit_reason(1, 137, true),
      "Step 1 ran out of memory (exit code 137)"
    );
    assert!(!confirmed_oom_exit(&runtime, "other-container", 137));
    assert!(!confirmed_oom_exit(&runtime, "container", 1));
    runtime.state.as_mut().unwrap().running = Some(true);
    assert!(!confirmed_oom_exit(&runtime, "container", 137));
  }

  #[test]
  fn wait_failure_reports_only_the_failed_steps_confirmed_exit() {
    let mut step = JobRunStepDb {
      run_key: uuid::Uuid::nil(),
      step_index: 1,
      container_id: Some("worker".into()),
      state: "Failed".into(),
      started_at: None,
      finished_at: Some(Default::default()),
      exit_code: Some(137),
      error: Some("Container wait failed".into()),
    };
    let runtime = ContainerInspectResponse {
      id: Some("worker".into()),
      state: Some(ContainerState {
        running: Some(false),
        started_at: Some("2026-10-27T18:00:00Z".into()),
        finished_at: Some("2026-10-27T18:00:01Z".into()),
        exit_code: Some(137),
        oom_killed: Some(true),
        ..Default::default()
      }),
      ..Default::default()
    };
    let mut observed = [(step.step_index, "worker".into(), runtime)];
    for fallback in ["Failed", "Interrupted"] {
      assert_eq!(
        settled_step_exit(&step, &observed, fallback),
        Some((137, true))
      );
    }
    assert_eq!(settled_step_exit(&step, &[], "Failed"), None);
    assert_eq!(
      settled_step_exit(&step, &[], "Interrupted"),
      Some((137, false))
    );

    observed[0].2.state.as_mut().unwrap().oom_killed = None;
    assert_eq!(
      settled_step_exit(&step, &observed, "Failed"),
      Some((137, false))
    );
    step.container_id = Some("another-container".into());
    assert_eq!(settled_step_exit(&step, &observed, "Failed"), None);
    step.container_id = Some("worker".into());
    step.exit_code = Some(7);
    assert_eq!(settled_step_exit(&step, &observed, "Failed"), None);
    step.exit_code = Some(137);
    observed[0].2.state.as_mut().unwrap().finished_at = None;
    assert_eq!(settled_step_exit(&step, &observed, "Failed"), None);
  }
}

#[cfg(test)]
mod runtime_tests;
