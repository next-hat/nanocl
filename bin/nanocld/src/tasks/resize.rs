use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{
  job::JobPartial,
  process::ProcessKind,
  resize::{ContainerResizeOptions, ContainerResizeResult},
  system::NativeEventAction,
};
use std::time::Duration;

use super::generic::ObjTask;
use crate::{
  models::{
    CargoAdmission, CargoDb, CreationSpecs, JobDb, OperationDb, OperationGuard,
    ResizeSnapshot, RuntimeError, SpecDb, SystemState,
  },
  repositories::generic::*,
  utils::{
    self,
    container::{
      cargo, job,
      resize::{self, conflict, invalid, timed_out},
    },
  },
};

/// The detached task keeps the lifecycle lock through Docker readback and
/// SQL publication even when the caller disconnects during a resize.
pub(crate) async fn execute(
  kind: ProcessKind,
  key: String,
  request: ContainerResizeOptions,
  state: &SystemState,
) -> IoResult<ContainerResizeResult> {
  request.validate().map_err(|e| invalid(&e))?;
  utils::key::validate_kind_key(&kind, &key)?;
  let state = state.clone();
  let (tx, rx) = tokio::sync::oneshot::channel();
  ntex::rt::spawn(async move {
    let result = async {
      match kind {
        ProcessKind::Cargo => {
          let _lock = cargo::lifecycle_lock(&key)
            .admit_owned(&CargoAdmission::Required)
            .await?;
          with_mutex::<CargoDb>(&key, request, &state).await
        }
        ProcessKind::Job => {
          // The executor briefly holds this lock while moving from one
          // step to the next. Recheck the run and spec after admission.
          let _lock = tokio::time::timeout(
            Duration::from_secs(10),
            job::lifecycle_lock(&key).lock_owned(),
          )
          .await
          .map_err(|_| {
            timed_out("Timed out waiting for a Job step transition")
          })?;
          with_mutex::<JobDb>(&key, request, &state).await
        }
        ProcessKind::Vm => Err(invalid("Use VM resize")),
      }
    }
    .await;
    let _ = tx.send(result);
  });
  // Only stop waiting for the reply. Dropping the Docker request itself
  // cannot cancel an update which the Engine has already accepted.
  tokio::time::timeout(Duration::from_secs(115), rx)
    .await
    .map_err(|_| timed_out(
      "Resize may still be running. Inspect the revision and limits before retrying",
    ))?
    .map_err(|_| {
      conflict("Resize interrupted; inspect limits before retrying")
    })?
}

async fn with_mutex<T: ObjTask>(
  key: &str,
  request: ContainerResizeOptions,
  state: &SystemState,
) -> IoResult<ContainerResizeResult> {
  // Reserve time in the five-minute mutex lease for a full Docker call
  // (120s), readback (40s) and publication even after a slow preflight.
  let dispatch_by = tokio::time::Instant::now() + Duration::from_secs(100);
  let mutex = T::create_mutex(key, "resize", state).await?;
  let pool = &state.inner.pool;
  let result = async {
    let spec = match mutex.resource_kind.as_str() {
      "Cargo" => CargoDb::read_by_pk(key, pool).await?.1,
      "Job" => JobDb::read_by_pk(key, pool).await?.1,
      _ => return Err(invalid("Unsupported resource kind")),
    };
    if request.expected_spec_key != spec.key
      || spec.kind_key != key
      || spec.kind_name != mutex.resource_kind
    {
      return Err(conflict(
        "Stale resize request; inspect the current specification",
      ));
    }
    let incarnation = spec
      .incarnation_key
      .ok_or_else(|| conflict("Missing resource incarnation"))?;
    let (owner, guard) = utils::operation::create_owner(
      mutex.key,
      &spec.kind_name,
      key,
      incarnation,
      &state.inner.config.hostname,
      &state.inner.config.state_dir,
    )?;
    let op = OperationDb::new(&owner, &spec.kind_name, key, spec.key, "resize");
    let result = run(op, spec, request, &guard, dispatch_by, state).await;
    if let Err(error) = utils::operation::cleanup_owner(&guard, pool).await {
      log::warn!("Resize owner cleanup deferred: {error}");
    }
    result
  }
  .await;
  // Successful saves release the mutex in SQL. With no Docker response a
  // late write is possible, so leave the mutex for normal lease expiry.
  if let Err(failure) = &result
    && !RuntimeError::is_uncertain(failure)
    && let Err(error) = T::delete_mutex(&mutex.key, state).await
  {
    log::warn!("Resize mutex cleanup deferred: {error}");
  }
  result
}

async fn run(
  mut op: OperationDb,
  mut spec: SpecDb,
  request: ContainerResizeOptions,
  guard: &OperationGuard,
  dispatch_by: tokio::time::Instant,
  state: &SystemState,
) -> IoResult<ContainerResizeResult> {
  let pool = &state.inner.pool;
  let snapshot = ResizeSnapshot::read(&op, &request, pool).await?;
  let (data, limits, targets, creations, changed) =
    tokio::time::timeout(Duration::from_secs(60), async {
      match &snapshot {
        ResizeSnapshot::Cargo { slots, status } => {
          let cargo =
            CargoDb::transform_read_by_pk(&op.resource_key, pool).await?;
          if cargo.spec.key != spec.key {
            return Err(conflict("Cargo revision changed"));
          }
          let mut next = spec.try_to_cargo_spec()?;
          let original = next.clone();
          let limits = resize::patch_configs(
            next
              .containers
              .iter_mut()
              .chain(&mut next.init_containers)
              .map(|c| &mut c.container_config),
            &request,
          )?;
          next.validate().map_err(|e| invalid(&e.to_string()))?;
          let (targets, creations) = cargo::resize::targets(
            &cargo,
            op.incarnation_key,
            slots,
            status,
            &request,
            &limits,
            state,
          )
          .await?;
          Ok((
            serde_json::to_value(&next)?,
            limits,
            targets,
            creations,
            next != original,
          ))
        }
        ResizeSnapshot::Job { local_run, steps } => {
          let mut next = JobPartial::from(spec.try_to_job_spec()?);
          let original = next.clone();
          let limits =
            resize::patch_configs(next.containers.iter_mut(), &request)?;
          JobDb::validate_partial(&next)?;
          let targets = match local_run {
            Some(run) => {
              resize::job_targets(run, steps, &request, &limits, state).await?
            }
            None => Vec::new(),
          };
          Ok((
            serde_json::to_value(&next)?,
            limits,
            targets,
            CreationSpecs::new(),
            next != original,
          ))
        }
      }
    })
    .await
    .map_err(|_| {
      timed_out("Resize preflight timed out before Docker update")
    })??;
  resize::apply(&targets, dispatch_by, state)
    .await
    .map_err(partial_failure)?;
  if changed {
    spec.key = uuid::Uuid::new_v4();
    spec.created_at = chrono::Utc::now().naive_utc();
    spec.data = data;
    op.spec_key = spec.key;
  }
  let key = spec.key;
  let kind = spec.kind_name.clone();
  let name = spec.kind_key.clone();
  snapshot
    .save(op, spec, request, creations, guard.clone(), pool)
    .await
    .map_err(|error| {
      if error.inner.kind() == std::io::ErrorKind::WouldBlock {
        return partial_failure(error);
      }
      // Docker has replied and the transaction has returned. No late
      // runtime write remains, so allow a guarded retry after inspection.
      log::error!("Failed to persist resize for {kind} {name} revision {key}: {error}");
      IoError::other(
        "Container resize",
        "Resize persistence is uncertain. Inspect the revision, run and Docker limits. Retry with the currently observed keys",
      )
    })?;
  if changed {
    if kind == "Cargo" {
      if let Ok(cargo) = CargoDb::transform_read_by_pk(&name, pool).await {
        state
          .emit_normal_native_action_sync(&cargo, NativeEventAction::Update)
          .await;
      }
    } else if let Ok(job) = JobDb::transform_read_by_pk(&name, pool).await {
      state
        .emit_normal_native_action_sync(&job, NativeEventAction::Update)
        .await;
    }
  }
  Ok(ContainerResizeResult {
    spec_key: key,
    containers: limits,
    live_containers: targets.len(),
  })
}

fn partial_failure(error: IoError) -> IoError {
  if RuntimeError::is_uncertain(&error) {
    return error;
  }
  IoError::with_context(
    "Container resize",
    std::io::Error::new(
      error.inner.kind(),
      format!(
        "{}. Limits may be partially applied. Inspect before retrying",
        error.inner
      ),
    ),
  )
}
