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
    ResizeSnapshot, SpecDb, SystemState,
  },
  repositories::generic::*,
  utils::{
    self,
    container::{
      cargo, job,
      resize::{self, conflict, invalid},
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
  rx.await.map_err(|_| {
    conflict("Resize interrupted; inspect limits before retrying")
  })?
}

async fn with_mutex<T: ObjTask>(
  key: &str,
  request: ContainerResizeOptions,
  state: &SystemState,
) -> IoResult<ContainerResizeResult> {
  let mutex = T::create_mutex(key, "resize", state).await?;
  let pool = &state.inner.pool;
  let expected_spec = request.expected_spec_key;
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
    let result = run(op, spec, request, &guard, state).await;
    if let Err(error) = utils::operation::cleanup_owner(&guard, pool).await {
      log::warn!("Resize owner cleanup deferred: {error}");
    }
    result
  }
  .await;
  // A published revision already released its exact mutex in the transaction.
  // Rejection and read-only verification need explicit cleanup.
  if !result
    .as_ref()
    .is_ok_and(|saved| saved.spec_key != expected_spec)
    && let Err(error) = T::delete_mutex(&mutex.key, state).await
  {
    log::warn!("Resize mutex cleanup deferred: {error}");
    if result.is_ok() {
      return Err(error);
    }
  }
  result
}

async fn run(
  mut op: OperationDb,
  mut spec: SpecDb,
  request: ContainerResizeOptions,
  guard: &OperationGuard,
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
  tokio::time::timeout(Duration::from_secs(40), resize::apply(&targets, state))
    .await
    .map_err(|_| {
      timed_out(
        "Resize timed out. Some limits may have changed. Inspect and retry the same targets",
      )
    })?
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
      log::error!("Failed to persist resize for {kind} {name} revision {key}: {error}");
      IoError::other(
        "Container resize",
        "Resize persistence is uncertain. Inspect the current revision, run and Docker limits before retrying with fresh keys",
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

fn timed_out(message: &str) -> IoError {
  IoError::with_context(
    "Container resize",
    std::io::Error::new(std::io::ErrorKind::TimedOut, message),
  )
}
