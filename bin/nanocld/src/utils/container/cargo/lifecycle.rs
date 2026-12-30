use super::{
  LABEL_INCARNATION, LABEL_OPERATION, LABEL_SPEC, all_desired_replicas_ready,
  is_rollout_process_name, process_identity, running_for_readiness,
  stop_process,
};
use crate::{
  models::{
    CargoAdmission, CargoDb, CargoLifecycleGuard, CargoLifecycleLock,
    CargoLifecycleLocks, CargoObservationGuard, CargoReplicaDb,
    CargoReplicaProcessDb, CargoReplicaProcessRole, CargoRuntimeContext,
    CargoRuntimeError, DeferredCargoEvents, ObjPsStatusDb, ObjPsStatusUpdate,
    OperationDb, ProcessDb, RuntimeError, SystemState,
  },
  repositories::generic::*,
  utils::container::process::docker_request_rejected,
};
use bollard_next::{
  models::ContainerState,
  query_parameters::{
    KillContainerOptions, ListContainersOptions, RemoveContainerOptions,
  },
};
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{
  cargo::Cargo,
  process::{Process, ProcessKind},
  system::{ObjPsHealthStatusKind, ObjPsStatusKind},
};
use std::{
  collections::{HashMap, HashSet},
  sync::{Arc, LazyLock, Mutex},
};

static LOCKS: LazyLock<CargoLifecycleLocks> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn lifecycle_lock(key: &str) -> Arc<CargoLifecycleLock> {
  let mut locks = LOCKS.lock().unwrap_or_else(|error| error.into_inner());
  locks.retain(|_, lock| lock.strong_count() > 0);
  if let Some(lock) = locks.get(key).and_then(std::sync::Weak::upgrade) {
    return lock;
  }
  let lock = Arc::new(CargoLifecycleLock::default());
  locks.insert(key.to_owned(), Arc::downgrade(&lock));
  lock
}

impl CargoLifecycleLock {
  // Leave time to send HTTP 504 before NanocldClient's 20-second deadline.
  pub(crate) const REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(15);

  pub(crate) fn deferred_events(
    &self,
  ) -> std::sync::MutexGuard<'_, Option<DeferredCargoEvents>> {
    self
      .deferred
      .lock()
      .unwrap_or_else(|error| error.into_inner())
  }

  pub(crate) fn try_observe_owned(
    self: Arc<Self>,
  ) -> Result<CargoObservationGuard, tokio::sync::TryLockError> {
    Ok(CargoObservationGuard {
      _observation: self.observation.clone().try_lock_owned()?,
      _lock: self,
    })
  }

  pub(crate) async fn observe_owned(self: Arc<Self>) -> CargoObservationGuard {
    CargoObservationGuard {
      _observation: self.observation.clone().lock_owned().await,
      _lock: self,
    }
  }

  /// Recovery defers if either a mutation or an observation is active.
  pub(crate) fn try_lock_owned(
    self: Arc<Self>,
  ) -> Result<CargoLifecycleGuard, tokio::sync::TryLockError> {
    Ok(CargoLifecycleGuard {
      _mutation: self.mutation.clone().try_lock_owned()?,
      _observation: self.try_observe_owned()?,
    })
  }

  #[cfg(test)]
  pub(crate) async fn lock_owned(self: Arc<Self>) -> CargoLifecycleGuard {
    CargoLifecycleGuard {
      _mutation: self.mutation.clone().lock_owned().await,
      _observation: self.observe_owned().await,
    }
  }

  /// Secret refresh queues behind earlier mutations so it can recheck
  /// their result. All callers bound the wait once they hold admission.
  pub(crate) async fn admit_owned(
    self: Arc<Self>,
    admission: &CargoAdmission,
  ) -> IoResult<CargoLifecycleGuard> {
    let wait = match admission {
      CargoAdmission::SecretRefresh { .. } => {
        std::time::Duration::from_secs(30)
      }
      _ => Self::REQUEST_TIMEOUT,
    };
    self.admit_with_timeout(admission, wait).await
  }

  async fn admit_with_timeout(
    self: Arc<Self>,
    admission: &CargoAdmission,
    wait: std::time::Duration,
  ) -> IoResult<CargoLifecycleGuard> {
    let mutation = match admission {
      CargoAdmission::SecretRefresh { .. } => {
        self.mutation.clone().lock_owned().await
      }
      _ => self.mutation.clone().try_lock_owned().map_err(|_| {
        std::io::Error::new(
          std::io::ErrorKind::WouldBlock,
          "A Cargo lifecycle action is active",
        )
      })?,
    };
    let observation = tokio::time::timeout(wait, self.observe_owned())
      .await
      .map_err(|_| {
        IoError::with_context(
          "Cargo lifecycle observation",
          std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Docker observation timed out before Cargo mutation admission",
          ),
        )
      })?;
    Ok(CargoLifecycleGuard {
      _mutation: mutation,
      _observation: observation,
    })
  }
}

pub(crate) async fn ensure_current(
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  if !CargoDb::validate_operation(
    &state.operation,
    state.lease.clone(),
    &state.inner.pool,
  )
  .await?
  {
    return Err(IoError::with_context(
      "Cargo operation",
      std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "Cargo operation no longer owns its accepted incarnation and specification",
      ),
    ));
  }
  Ok(())
}

pub(super) async fn set_health(
  key: &str,
  health: &ObjPsHealthStatusKind,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ObjPsStatusDb::update_owned(
    key,
    ObjPsStatusUpdate {
      health: Some(health.to_string()),
      ..Default::default()
    },
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await?;
  Ok(())
}

pub(super) async fn delete_instance(
  id: &str,
  options: Option<RemoveContainerOptions>,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  validate_process(id, state).await?;
  match state.inner.docker_api.remove_container(id, options).await {
    Ok(())
    | Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 404,
      ..
    }) => {}
    Err(_) => {
      return Err(RuntimeError::unconfirmed(IoError::interrupted(
        "DeleteProcess",
        "Docker did not confirm removal of the Cargo process",
      )));
    }
  }
  ProcessDb::delete_owned(
    id,
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
}

pub(super) async fn validate_process(
  id: &str,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  ProcessDb::validate_cargo_owned(
    id,
    state.operation.owner(),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
}

/// Resolve once and prove the runtime's durable replica belongs to this Cargo.
/// Subsequent Docker mutations target the immutable ID, never its reusable name.
pub(crate) async fn validate_target(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  id: &str,
  state: &SystemState,
) -> IoResult<Process> {
  validate_assigned_target(
    cargo,
    incarnation,
    id,
    &state.inner.config.hostname,
    state,
  )
  .await
}

/// Validate persisted ownership against a specific assignment. Offline
/// configuration edits can check remote IDs without issuing Docker requests.
pub(super) async fn validate_assigned_target(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  id: &str,
  node: &str,
  state: &SystemState,
) -> IoResult<Process> {
  let process = ProcessDb::transform_read_by_pk(id, &state.inner.pool).await?;
  if process.kind != ProcessKind::Cargo
    || process.kind_key != cargo.spec.cargo_key
    || process.node_name != node
  {
    return Err(IoError::invalid_input(
      "Cargo process",
      "Process is not assigned to this Cargo and node",
    ));
  }
  let identity = process_identity(&process)?;
  let replica =
    CargoReplicaDb::get(identity.replica_key, &state.inner.pool).await?;
  if replica.cargo_key != cargo.spec.cargo_key
    || replica.ordinal != identity.ordinal
    || replica.node_name.as_deref() != Some(node)
  {
    return Err(IoError::invalid_input(
      "Cargo process",
      "Process replica assignment changed",
    ));
  }
  let labels = process
    .data
    .config
    .as_ref()
    .and_then(|config| config.labels.as_ref());
  if let Some(owner) = labels.and_then(|labels| labels.get(LABEL_INCARNATION)) {
    if owner != &incarnation.to_string() {
      return Err(IoError::invalid_input(
        "Cargo process",
        "Process belongs to another Cargo incarnation",
      ));
    }
    let spec = labels
      .and_then(|labels| labels.get(LABEL_SPEC))
      .and_then(|value| value.parse::<uuid::Uuid>().ok());
    let operation = labels
      .and_then(|labels| labels.get(LABEL_OPERATION))
      .and_then(|value| value.parse::<uuid::Uuid>().ok());
    let (Some(spec), Some(operation)) = (spec, operation) else {
      return Err(IoError::invalid_input(
        "Cargo process",
        "Process has incomplete operation identity",
      ));
    };
    let operation = OperationDb::get(operation, &state.inner.pool)
      .await?
      .ok_or_else(|| {
        IoError::invalid_input(
          "Cargo process",
          "Process operation is not retained",
        )
      })?;
    if operation.resource_kind != "Cargo"
      || operation.resource_key != cargo.spec.cargo_key
      || operation.incarnation_key != incarnation
      || operation.spec_key != spec
    {
      return Err(IoError::invalid_input(
        "Cargo process",
        "Process specification and operation identities disagree",
      ));
    }
  } else {
    if labels.is_some_and(|labels| {
      labels.contains_key(LABEL_OPERATION) || labels.contains_key(LABEL_SPEC)
    }) {
      return Err(IoError::invalid_input(
        "Cargo process",
        "Process has incomplete operation identity",
      ));
    }
    // The persisted replica UUID is scoped to this live Cargo incarnation.
    // A promoted mapping may no longer reference its retained bootstrap ID.
  }
  Ok(process)
}

pub(crate) async fn stop(
  cargo: &Cargo,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let processes =
    ProcessDb::read_by_kind_key(&cargo.spec.cargo_key, None, &state.inner.pool)
      .await?;
  for process in processes {
    let process = validate_target(
      cargo,
      state.operation.incarnation_key,
      &process.key,
      state,
    )
    .await?;
    stop_process(&process, state).await?;
  }
  let observed = confirmed_stop_observation(observe(cargo, state).await)?;
  ObjPsStatusDb::update_owned(
    &cargo.spec.cargo_key,
    observed,
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
  .map(|_| ())
  .map_err(RuntimeError::unconfirmed)
}

fn confirmed_stop_observation(
  result: IoResult<ObjPsStatusUpdate>,
) -> IoResult<ObjPsStatusUpdate> {
  let observed = result.map_err(RuntimeError::unconfirmed)?;
  if observed.actual.as_deref()
    != Some(ObjPsStatusKind::Stop.to_string().as_str())
  {
    return Err(RuntimeError::unconfirmed(IoError::interrupted(
      "Cargo stop",
      "Docker has not confirmed every runtime stopped",
    )));
  }
  Ok(observed)
}

pub(crate) async fn process_action(
  cargo: &Cargo,
  id: &str,
  signal: Option<&str>,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let process =
    validate_target(cargo, state.operation.incarnation_key, id, state).await?;
  validate_process(id, state).await?;
  match state.operation.action.as_str() {
    "stop_process" => {
      match state.inner.docker_api.stop_container(id, None).await {
        Ok(_)
        | Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 304,
          ..
        }) => {}
        Err(error) => {
          return Err(targeted_docker_error(error, "StopCargoProcess"));
        }
      }
    }
    "restart_process" => {
      let carried = CargoDb::resized_creations(
        state.operation.incarnation_key,
        cargo.spec.key,
        &state.inner.pool,
      )
      .await?;
      super::resize::before_restart(cargo, &process, &carried, state).await?;
      state
        .inner
        .docker_api
        .restart_container(id, None)
        .await
        .map_err(|error| {
          targeted_docker_error(error, "Cargo process restart")
        })?;
    }
    "signal" => {
      state
        .inner
        .docker_api
        .kill_container(
          id,
          Some(KillContainerOptions {
            signal: signal.unwrap_or("SIGKILL").to_owned(),
          }),
        )
        .await
        .map_err(|error| {
          targeted_docker_error(error, "Cargo process signal")
        })?;
    }
    _ => {
      return Err(IoError::invalid_input(
        "Cargo process",
        "Unsupported targeted operation",
      ));
    }
  }
  // A single process action does not establish the state of other replicas.
  // Docker events can refresh aggregate observations after this owner finishes.
  Ok(())
}

fn targeted_docker_error(
  error: bollard_next::errors::Error,
  phase: &str,
) -> IoError {
  if docker_request_rejected(&error) {
    IoError::invalid_input(
      "Cargo process rejection",
      "Docker rejected the targeted process action",
    )
  } else {
    RuntimeError::unconfirmed(IoError::interrupted(
      phase,
      "Docker did not confirm the targeted process action",
    ))
  }
}

pub(super) fn start_docker_error(
  error: bollard_next::errors::Error,
) -> IoError {
  if docker_request_rejected(&error) {
    IoError::invalid_input(
      "Cargo runtime rejection",
      "Docker rejected the Cargo runtime action",
    )
  } else {
    CargoRuntimeError::candidate(IoError::interrupted(
      "StartCargoProcess",
      "Docker did not confirm the Cargo runtime action",
    ))
  }
}

/// Verify a no-op from complete local inventory without mutating runtime.
/// The caller holds lifecycle and distributed ownership until replying.
pub(crate) async fn runtime_is_unchanged(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  requested: &ObjPsStatusKind,
  state: &SystemState,
) -> IoResult<bool> {
  let key = &cargo.spec.cargo_key;
  let replicas = CargoReplicaDb::list_by_cargo(key, &state.inner.pool).await?;
  let processes =
    ProcessDb::read_by_kind_key(key, None, &state.inner.pool).await?;
  let Some((_, observed)) =
    inspect_owned_generation(cargo, incarnation, &replicas, &processes, state)
      .await?
  else {
    return Ok(false);
  };
  let replica_keys = replicas.iter().map(|replica| replica.key).collect();
  Ok(observed_state_matches(
    cargo,
    &replica_keys,
    &observed,
    requested,
  ))
}

/// Inspect the complete local inventory, checking each immutable ID against
/// its own persisted creation operation and the supplied Cargo specification.
async fn inspect_owned_generation(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  replicas: &[CargoReplicaDb],
  processes: &[Process],
  state: &SystemState,
) -> IoResult<Option<(Vec<CargoReplicaProcessDb>, Vec<Process>)>> {
  let key = &cargo.spec.cargo_key;
  // Remote starts retain their existing coordinated operation. Cached remote
  // observations cannot justify skipping that operation.
  if replicas.iter().any(|replica| {
    replica.node_name.as_deref() != Some(state.inner.config.hostname.as_str())
  }) {
    return Ok(None);
  }
  if processes.iter().any(|process| {
    process.node_name != state.inner.config.hostname
      || is_rollout_process_name(&process.name)
  }) {
    return Ok(None);
  }
  let ids = processes
    .iter()
    .map(|process| process.key.as_str())
    .collect::<HashSet<_>>();
  let carried =
    CargoDb::resized_creations(incarnation, cargo.spec.key, &state.inner.pool)
      .await?;
  let mut unmapped_ids = ids.clone();
  let mut mappings = Vec::new();
  for replica in replicas {
    for mapping in
      CargoReplicaProcessDb::list_by_replica(replica.key, &state.inner.pool)
        .await?
    {
      if let Some(id) = &mapping.process_key
        && !unmapped_ids.remove(id.as_str())
      {
        return Ok(None);
      }
      mappings.push(mapping);
    }
  }
  if !unmapped_ids.is_empty() {
    return Ok(None);
  }
  let inventory = state
    .inner
    .docker_api
    .list_containers(Some(ListContainersOptions {
      all: true,
      filters: Some(HashMap::from([(
        "label".to_owned(),
        vec![format!("io.nanocl.c={key}")],
      )])),
      ..Default::default()
    }))
    .await
    .map_err(|_| {
      IoError::interrupted("Cargo observation", "Docker inventory unavailable")
    })?;
  let inventory_ids = inventory
    .iter()
    .filter_map(|container| container.id.as_deref())
    .collect::<HashSet<_>>();
  if inventory_ids.len() != inventory.len() || inventory_ids != ids {
    return Ok(None);
  }
  let mut observed = Vec::with_capacity(processes.len());
  for container in inventory {
    let id = container.id.as_deref().expect("inventory IDs were checked");
    let mut process = validate_target(cargo, incarnation, id, state).await?;
    let runtime = state
      .inner
      .docker_api
      .inspect_container(id, None)
      .await
      .map_err(|_| {
        IoError::interrupted(
          "Cargo observation",
          "Docker runtime observation unavailable",
        )
      })?;
    let labels = runtime
      .config
      .as_ref()
      .and_then(|config| config.labels.as_ref());
    let persisted_labels = process
      .data
      .config
      .as_ref()
      .and_then(|config| config.labels.as_ref());
    if id.is_empty()
      || process.data.id.as_deref() != Some(id)
      || runtime.id.as_deref() != Some(id)
      || container.names.as_ref().is_some_and(|names| {
        names.iter().any(|name| is_rollout_process_name(name))
      })
      || runtime.name.as_deref().is_some_and(is_rollout_process_name)
      || !super::recovery::observed_identity_matches(
        container.labels.as_ref(),
        persisted_labels,
      )
      || !super::recovery::observed_identity_matches(labels, persisted_labels)
      || !super::recovery::accepted_creation_identity(
        labels,
        persisted_labels,
        incarnation,
        super::resize::creation_spec(&process, cargo.spec.key, &carried),
      )
    {
      return Ok(None);
    }
    process.data = runtime;
    observed.push(process);
  }
  Ok(Some((mappings, observed)))
}

/// A healthy retained generation includes every authored slot in its original
/// assignment, even slots that do not participate in serving readiness.
pub(super) async fn retained_runtime_is_intact(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  replicas: &[CargoReplicaDb],
  processes: &[Process],
  state: &SystemState,
) -> IoResult<bool> {
  let Some((mappings, observed)) =
    inspect_owned_generation(cargo, incarnation, replicas, processes, state)
      .await?
  else {
    return Ok(false);
  };
  Ok(retained_slots_are_intact(
    cargo, replicas, &mappings, &observed,
  ))
}

fn retained_slots_are_intact(
  cargo: &Cargo,
  replicas: &[CargoReplicaDb],
  mappings: &[CargoReplicaProcessDb],
  observed: &[Process],
) -> bool {
  use CargoReplicaProcessRole::{App, Init, Sandbox};
  use bollard_next::models::ContainerStateStatusEnum;

  if observed.is_empty() || replicas.len() != cargo.spec.replicas {
    return false;
  }
  // list_by_cargo returns the durable assignments in ordinal order.
  let mut expected = HashMap::new();
  for (ordinal, replica) in replicas.iter().enumerate() {
    if replica.cargo_key != cargo.spec.cargo_key
      || usize::try_from(replica.ordinal) != Ok(ordinal)
    {
      return false;
    }
    let mut slot = |role, name, essential| {
      expected.insert((replica.key, role, name, essential), replica.ordinal);
    };
    if super::needs_sandbox(cargo) {
      slot(Sandbox, super::SANDBOX_LOGICAL_NAME, true);
    }
    for app in &cargo.spec.containers {
      slot(App, app.name.as_str(), app.essential);
    }
    for init in &cargo.spec.init_containers {
      slot(Init, init.name.as_str(), true);
    }
  }

  let mut by_id = observed
    .iter()
    .map(|process| (process.key.as_str(), process))
    .collect::<HashMap<_, _>>();
  for mapping in mappings {
    let Some(process) = mapping
      .process_key
      .as_deref()
      .and_then(|id| by_id.remove(id))
    else {
      return false;
    };
    let Ok(identity) = process_identity(process) else {
      return false;
    };
    let slot = (
      mapping.replica_key,
      mapping.role,
      mapping.container_name.as_str(),
      mapping.essential,
    );
    if identity.replica_key != mapping.replica_key
      || identity.role != mapping.role
      || identity.container_name != mapping.container_name
      || identity.essential != mapping.essential
      || expected.remove(&slot) != Some(identity.ordinal)
    {
      return false;
    }
    let name = process.name.trim_start_matches('/');
    if name.is_empty()
      || process
        .data
        .name
        .as_deref()
        .map(|name| name.trim_start_matches('/'))
        != Some(name)
    {
      return false;
    }
    let Some(state) = process.data.state.as_ref() else {
      return false;
    };
    let settled = match mapping.role {
      Init => {
        state.status == Some(ContainerStateStatusEnum::EXITED)
          && state.running == Some(false)
          && state.exit_code == Some(0)
      }
      App | Sandbox => {
        state.status == Some(ContainerStateStatusEnum::RUNNING)
          && if mapping.role == App && mapping.essential {
            super::observed_container_ready(&process.data)
          } else {
            running_for_readiness(&process.data)
          }
      }
    };
    if state.restarting == Some(true) || !settled {
      return false;
    }
  }
  expected.is_empty() && by_id.is_empty()
}

fn observed_state_matches(
  cargo: &Cargo,
  replicas: &HashSet<uuid::Uuid>,
  processes: &[Process],
  requested: &ObjPsStatusKind,
) -> bool {
  match requested {
    ObjPsStatusKind::Start => {
      all_desired_replicas_ready(cargo, replicas, processes)
        && processes.iter().all(|process| {
          let Ok(identity) = process_identity(process) else {
            return false;
          };
          if identity.role != CargoReplicaProcessRole::Init {
            let state = process.data.state.as_ref();
            return running_for_readiness(&process.data)
              && state.and_then(|state| state.restarting) != Some(true);
          }
          process.data.state.as_ref().is_some_and(|state| {
            state.running == Some(false)
              && state.status
                == Some(bollard_next::models::ContainerStateStatusEnum::EXITED)
              && state.exit_code == Some(0)
          })
        })
        && replicas.iter().all(|replica| {
          cargo.spec.containers.iter().all(|declared| {
            processes
              .iter()
              .filter(|process| {
                process_identity(process).is_ok_and(|identity| {
                  identity.replica_key == *replica
                    && identity.role == CargoReplicaProcessRole::App
                    && identity.container_name == declared.name
                })
              })
              .count()
              == 1
          }) && cargo.spec.init_containers.iter().all(|declared| {
            processes.iter().any(|process| {
              process_identity(process).is_ok_and(|identity| {
                identity.replica_key == *replica
                  && identity.role == CargoReplicaProcessRole::Init
                  && identity.container_name == declared.name
              })
            })
          })
        })
    }
    ObjPsStatusKind::Stop => processes.iter().all(|process| {
      process.data.state.as_ref().is_some_and(|state| {
        state.running == Some(false) && state.restarting != Some(true)
      })
    }),
    _ => false,
  }
}

/// Observe exact mappings without replaying or cleaning any runtime work.
/// This node's Docker API cannot settle remote execution.
pub(crate) async fn observe(
  cargo: &Cargo,
  state: &SystemState,
) -> IoResult<ObjPsStatusUpdate> {
  observe_runtime(cargo, state, false).await
}

pub(super) async fn observe_interrupted_delete(
  cargo: &Cargo,
  state: &SystemState,
) -> IoResult<ObjPsStatusUpdate> {
  observe_runtime(cargo, state, true).await
}

fn deletion_inspection_settles(state: Option<&ContainerState>) -> bool {
  state.is_some_and(|state| {
    super::recovery::deletion_runtime_settles(
      state.status.as_ref().map(AsRef::as_ref),
    ) && state.restarting != Some(true)
      && state.running.is_some()
  })
}

async fn observe_runtime(
  cargo: &Cargo,
  state: &SystemState,
  require_settled_deletion: bool,
) -> IoResult<ObjPsStatusUpdate> {
  let replicas =
    CargoReplicaDb::list_by_cargo(&cargo.spec.cargo_key, &state.inner.pool)
      .await?;
  if replicas.iter().any(|replica| {
    replica.node_name.as_deref().is_some_and(|node| {
      node != state.inner.config.hostname && node != "init-test.nanocl.io"
    })
  }) {
    return Err(RuntimeError::unconfirmed(IoError::interrupted(
      "Cargo remote observation",
      "Remote execution remains uncertain; local inventory cannot settle the operation",
    )));
  }
  let mut processes = Vec::new();
  let mut missing = false;
  for replica in &replicas {
    for mapping in
      CargoReplicaProcessDb::list_by_replica(replica.key, &state.inner.pool)
        .await?
    {
      let required =
        super::requires_steady_state_readiness(mapping.role, mapping.essential);
      let Some(id) = mapping.process_key else {
        missing |= required;
        continue;
      };
      let mut process =
        ProcessDb::transform_read_by_pk(&id, &state.inner.pool).await?;
      process.data =
        match state.inner.docker_api.inspect_container(&id, None).await {
          Ok(runtime) => runtime,
          Err(bollard_next::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
          }) => {
            missing |= required;
            continue;
          }
          Err(_) => {
            return Err(IoError::interrupted(
              "Cargo observation",
              "Docker runtime observation unavailable",
            ));
          }
        };
      if process.data.id.as_deref() != Some(id.as_str())
        || process
          .data
          .state
          .as_ref()
          .and_then(|state| state.running)
          .is_none()
      {
        return Err(IoError::invalid_data(
          "Cargo observation",
          "Docker runtime identity or running state is unknown",
        ));
      }
      if require_settled_deletion
        && !deletion_inspection_settles(process.data.state.as_ref())
      {
        return Err(IoError::interrupted(
          "Cargo observation",
          "Cargo deletion runtime is still changing or its state is unknown",
        ));
      }
      processes.push(process);
    }
  }
  let running = processes.iter().any(|process| {
    process.data.state.as_ref().and_then(|state| state.running) == Some(true)
  });
  let replica_keys = replicas.iter().map(|replica| replica.key).collect();
  let ready = !missing
    && replicas.len() == cargo.spec.replicas
    && !processes
      .iter()
      .any(|process| is_rollout_process_name(&process.name))
    && all_desired_replicas_ready(cargo, &replica_keys, &processes);
  let actual = if ready {
    ObjPsStatusKind::Start
  } else if !running {
    ObjPsStatusKind::Stop
  } else {
    ObjPsStatusKind::Fail
  };
  Ok(ObjPsStatusUpdate {
    actual: Some(actual.to_string()),
    health: Some(
      if ready {
        ObjPsHealthStatusKind::Healthy
      } else {
        ObjPsHealthStatusKind::Unknown
      }
      .to_string(),
    ),
    ..Default::default()
  })
}

#[cfg(test)]
mod tests {
  use super::super::tests::{
    declared_container, readiness_cargo, readiness_process,
    ready_replica_processes,
  };
  use super::*;

  #[ntex::test]
  async fn cancelled_or_expired_admission_leaves_the_observer_in_control() {
    use futures::FutureExt;

    let key = "global.cargo-admission-wait";
    let observer = lifecycle_lock(key).try_observe_owned().unwrap();
    // Poll once, then drop the pending request without releasing the observer.
    assert!(
      lifecycle_lock(key)
        .admit_owned(&CargoAdmission::Required)
        .now_or_never()
        .is_none()
    );
    let refresh = CargoAdmission::SecretRefresh {
      spec: uuid::Uuid::nil(),
      observed_operation: None,
    };
    // Queue refresh behind an existing mutation. Only the subsequent
    // observation wait should expire and release the mutation reservation.
    let prior = lifecycle_lock(key)
      .mutation
      .clone()
      .try_lock_owned()
      .unwrap();
    let request = lifecycle_lock(key)
      .admit_with_timeout(&refresh, std::time::Duration::ZERO);
    futures::pin_mut!(request);
    assert!(request.as_mut().now_or_never().is_none());
    drop(prior);
    let Err(error) = request.await else {
      panic!("refresh must expire while the observer holds the lock");
    };
    assert_eq!(error.inner.kind(), std::io::ErrorKind::TimedOut);
    let Err(error) = lifecycle_lock(key)
      .admit_with_timeout(&CargoAdmission::Required, std::time::Duration::ZERO)
      .await
    else {
      panic!("admission must expire while the observer holds the lock");
    };
    assert_eq!(error.inner.kind(), std::io::ErrorKind::TimedOut);
    assert!(lifecycle_lock(key).try_observe_owned().is_err());
    drop(observer);
    let mutation = lifecycle_lock(key)
      .admit_owned(&CargoAdmission::Required)
      .await
      .unwrap();
    assert!(lifecycle_lock(key).try_observe_owned().is_err());
    assert!(lifecycle_lock(key).try_lock_owned().is_err());
    drop(mutation);
    assert!(lifecycle_lock(key).try_lock_owned().is_ok());
  }

  #[test]
  fn retained_generation_requires_exact_slot_attachments_and_settled_runtime() {
    use bollard_next::models::ContainerStateStatusEnum::{EXITED, RUNNING};

    let (cargo, mut replicas, mappings, mut processes) =
      super::super::restart::tests::restart_fixture(2);
    replicas.sort_by_key(|replica| replica.ordinal);
    for process in &mut processes {
      let identity = process_identity(process).unwrap();
      process.data.name = Some(format!("/{}", process.name));
      let state = process.data.state.as_mut().unwrap();
      if identity.role == CargoReplicaProcessRole::Init {
        state.status = Some(EXITED);
        state.exit_code = Some(0);
      } else {
        state.status = Some(RUNNING);
      }
    }

    let intact = retained_slots_are_intact;
    assert!(intact(&cargo, &replicas, &mappings, &processes));
    assert!(!intact(&cargo, &replicas[..1], &mappings, &processes));
    let mut gapped = replicas.clone();
    gapped[1].ordinal += 1;
    assert!(!intact(&cargo, &gapped, &mappings, &processes));
    // Both immutable IDs still exist, but their durable mappings are crossed.
    let mut crossed = mappings.clone();
    crossed[0].process_key = mappings[1].process_key.clone();
    crossed[1].process_key = mappings[0].process_key.clone();
    assert!(!intact(&cargo, &replicas, &crossed, &processes));
    // Neither a missing optional process nor a leftover init mapping is intact.
    let mut missing = processes.clone();
    missing.retain(|process| process_identity(process).unwrap().essential);
    assert!(!intact(&cargo, &replicas, &mappings, &missing));
    let mut desired = cargo.clone();
    desired.spec.init_containers.clear();
    assert!(!intact(&desired, &replicas, &mappings, &processes));
    desired.spec.containers.truncate(1);
    assert!(!intact(&desired, &replicas, &mappings, &processes));
    processes
      .iter_mut()
      .find(|p| {
        process_identity(p).unwrap().role == CargoReplicaProcessRole::Init
      })
      .unwrap()
      .data
      .state
      .as_mut()
      .unwrap()
      .exit_code = Some(1);
    assert!(!intact(&cargo, &replicas, &mappings, &processes));
  }

  #[test]
  fn interrupted_delete_rechecks_inspection_after_settled_inventory() {
    use bollard_next::models::ContainerStateStatusEnum;

    assert!(super::super::recovery::deletion_runtime_settles(Some(
      "exited"
    )));
    let mut inspected = ContainerState {
      status: Some(ContainerStateStatusEnum::EXITED),
      running: Some(false),
      restarting: Some(false),
      ..Default::default()
    };
    assert!(deletion_inspection_settles(Some(&inspected)));
    for status in [
      None,
      Some(ContainerStateStatusEnum::EMPTY),
      Some(ContainerStateStatusEnum::REMOVING),
      Some(ContainerStateStatusEnum::RESTARTING),
      Some(ContainerStateStatusEnum::STOPPING),
    ] {
      inspected.status = status;
      assert!(!deletion_inspection_settles(Some(&inspected)), "{status:?}");
    }
    inspected.status = Some(ContainerStateStatusEnum::EXITED);
    inspected.restarting = Some(true);
    assert!(!deletion_inspection_settles(Some(&inspected)));
    inspected.restarting = Some(false);
    inspected.running = None;
    assert!(!deletion_inspection_settles(Some(&inspected)));
    assert!(!deletion_inspection_settles(None));
  }

  #[test]
  fn cargo_noop_requires_complete_ready_runtime_and_finished_init() {
    let replica = uuid::Uuid::new_v4();
    let replicas = HashSet::from([replica]);
    let mut cargo = readiness_cargo(1);
    let mut processes = ready_replica_processes(replica);
    let app = processes
      .iter_mut()
      .find(|process| {
        process_identity(process).unwrap().role == CargoReplicaProcessRole::App
      })
      .unwrap();
    *app = readiness_process(
      replica,
      "api.c",
      "app",
      "api",
      true,
      true,
      Some(bollard_next::models::HealthStatusEnum::HEALTHY),
    );
    // Readiness alone permits a missing optional app. An explicit start would
    // create it, so skipping that start requires every declared app.
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    let optional = readiness_process(
      replica,
      "metrics.c",
      "app",
      "metrics",
      false,
      true,
      Some(bollard_next::models::HealthStatusEnum::UNHEALTHY),
    );
    processes.push(optional.clone());
    // Optional health does not become an essential readiness requirement.
    assert!(observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    // A fully ready subset cannot stand in for every desired replica.
    cargo.spec.replicas = 2;
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    let second_replica = uuid::Uuid::new_v4();
    let both_replicas = HashSet::from([replica, second_replica]);
    assert!(!observed_state_matches(
      &cargo,
      &both_replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    let mut both_processes = processes.clone();
    both_processes.extend(ready_replica_processes(second_replica));
    both_processes.push(readiness_process(
      second_replica,
      "metrics-2.c",
      "app",
      "metrics",
      false,
      true,
      None,
    ));
    assert!(observed_state_matches(
      &cargo,
      &both_replicas,
      &both_processes,
      &ObjPsStatusKind::Start
    ));
    cargo.spec.replicas = 1;
    assert!(!observed_state_matches(
      &cargo,
      &both_replicas,
      &both_processes,
      &ObjPsStatusKind::Start
    ));
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &both_processes,
      &ObjPsStatusKind::Start
    ));
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes[..1],
      &ObjPsStatusKind::Start
    ));
    for (running, paused, restarting) in [
      (Some(false), false, false),
      (None, false, false),
      (Some(true), true, false),
      (Some(true), false, true),
    ] {
      let state = processes.last_mut().unwrap().data.state.as_mut().unwrap();
      state.running = running;
      state.paused = Some(paused);
      state.restarting = Some(restarting);
      assert!(!observed_state_matches(
        &cargo,
        &replicas,
        &processes,
        &ObjPsStatusKind::Start
      ));
    }
    *processes.last_mut().unwrap() = optional.clone();
    processes.push(optional);
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    processes.pop();
    cargo
      .spec
      .init_containers
      .push(declared_container("migrate", true));
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    let mut init = readiness_process(
      replica,
      "migrate.c",
      "init",
      "migrate",
      true,
      false,
      None,
    );
    init.data.state.as_mut().unwrap().exit_code = Some(0);
    init.data.state.as_mut().unwrap().status =
      Some(bollard_next::models::ContainerStateStatusEnum::EXITED);
    processes.push(init);
    assert!(observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    processes
      .last_mut()
      .unwrap()
      .data
      .state
      .as_mut()
      .unwrap()
      .running = Some(true);
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    processes
      .last_mut()
      .unwrap()
      .data
      .state
      .as_mut()
      .unwrap()
      .running = Some(false);
    processes
      .last_mut()
      .unwrap()
      .data
      .state
      .as_mut()
      .unwrap()
      .exit_code = Some(1);
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
    processes.pop();
    cargo.spec.init_containers.clear();
    for process in &mut processes {
      if let Some(health) = process.data.state.as_mut().unwrap().health.as_mut()
      {
        health.status = Some(bollard_next::models::HealthStatusEnum::UNHEALTHY);
      }
    }
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Start
    ));
  }

  #[test]
  fn stop_requires_a_confirmed_final_observation() {
    use bollard_next::errors::Error as DockerError;
    let observation = |actual: Option<ObjPsStatusKind>| ObjPsStatusUpdate {
      actual: actual.map(|status| status.to_string()),
      ..Default::default()
    };
    assert!(
      confirmed_stop_observation(Ok(observation(Some(ObjPsStatusKind::Stop))))
        .is_ok()
    );
    for actual in [
      Some(ObjPsStatusKind::Start),
      Some(ObjPsStatusKind::Fail),
      None,
    ] {
      let error =
        confirmed_stop_observation(Ok(observation(actual))).unwrap_err();
      assert!(RuntimeError::is_uncertain(&error));
      assert_eq!(error.context(), Some("Cargo stop"));
    }
    let unavailable = IoError::with_context(
      "Cargo observation",
      std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        DockerError::RequestTimeoutError,
      ),
    );
    let error = confirmed_stop_observation(Err(unavailable)).unwrap_err();
    assert!(RuntimeError::is_uncertain(&error));
    assert_eq!(error.context(), Some("Cargo observation"));
    assert_eq!(error.inner.kind(), std::io::ErrorKind::TimedOut);
    assert!(matches!(
      RuntimeError::cause(&error)
        .get_ref()
        .and_then(|cause| cause.downcast_ref()),
      Some(DockerError::RequestTimeoutError)
    ));
  }

  #[test]
  fn cargo_stop_noop_requires_every_runtime_confirmed_stopped() {
    let replica = uuid::Uuid::new_v4();
    let replicas = HashSet::from([replica]);
    let cargo = readiness_cargo(1);
    let mut processes = ready_replica_processes(replica);
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Stop
    ));
    for process in &mut processes {
      process.data.state.as_mut().unwrap().running = Some(false);
    }
    assert!(observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Stop
    ));
    processes[0].data.state.as_mut().unwrap().running = None;
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Stop
    ));
    assert!(!observed_state_matches(
      &cargo,
      &replicas,
      &processes,
      &ObjPsStatusKind::Unknown
    ));
  }

  #[test]
  fn targeted_docker_rejections_preserve_certainty_without_daemon_payloads() {
    for code in [400, 404, 409] {
      let error = targeted_docker_error(
        bollard_next::errors::Error::DockerResponseServerError {
          status_code: code,
          message: "sensitive daemon payload".into(),
        },
        "Cargo process signal",
      );
      assert_eq!(error.context(), Some("Cargo process rejection"));
      assert_eq!(error.inner.kind(), std::io::ErrorKind::InvalidInput);
      assert!(!RuntimeError::is_uncertain(&error));
      assert!(!error.to_string().contains("sensitive"));
      let error = start_docker_error(
        bollard_next::errors::Error::DockerResponseServerError {
          status_code: code,
          message: "sensitive daemon payload".into(),
        },
      );
      assert_eq!(error.context(), Some("Cargo runtime rejection"));
      assert_eq!(error.inner.kind(), std::io::ErrorKind::InvalidInput);
      assert!(!RuntimeError::is_uncertain(&error));
      assert!(!error.to_string().contains("sensitive"));
    }
    let error = targeted_docker_error(
      bollard_next::errors::Error::DockerResponseServerError {
        status_code: 500,
        message: "sensitive daemon payload".into(),
      },
      "Cargo process signal",
    );
    assert_eq!(error.context(), Some("Cargo process signal"));
    assert!(RuntimeError::is_uncertain(&error));
    assert!(CargoRuntimeError::get(&error).is_none());
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
    assert!(!error.to_string().contains("sensitive"));
    let error = start_docker_error(
      bollard_next::errors::Error::DockerResponseServerError {
        status_code: 500,
        message: "sensitive daemon payload".into(),
      },
    );
    assert_eq!(error.context(), Some("StartCargoProcess"));
    assert!(RuntimeError::is_uncertain(&error));
    assert!(matches!(
      CargoRuntimeError::get(&error),
      Some(CargoRuntimeError::Candidate(_))
    ));
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
    assert!(!error.to_string().contains("sensitive"));
  }
}
