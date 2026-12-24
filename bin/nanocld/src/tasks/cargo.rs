use std::{collections::BTreeMap, future::Future};

use nanocl_error::{
  http::{HttpError, HttpResult},
  io::{IoError, IoResult},
};
use nanocl_stubs::cargo::Cargo;
use nanocl_stubs::{
  node::CargoReplicaTask,
  system::{
    Event, EventActorKind, EventKind, EventPartial, NativeEventAction,
    ObjPsHealthStatusKind, ObjPsStatusKind,
  },
};

use crate::{
  models::{
    AcceptedCargoOperation, CargoAdmission, CargoDb, CargoOperationLease,
    CargoReplicaAssignment, CargoReplicaDb, CargoRuntimeContext,
    CargoRuntimeError, EventDb, NodeDb, ObjPsStatusDb, ObjPsStatusUpdate,
    OperationDb, OperationOwner, ProcessDb, RuntimeError, SystemState,
  },
  repositories::generic::*,
  utils::{self, container::generic::SelectionPlan},
};

use super::generic::*;

impl ObjTask for CargoDb {
  fn get_kind() -> String {
    EventActorKind::Cargo.to_string()
  }
}

fn group_assigned_replicas_by_node(
  cargo_key: &str,
  assignments: &[CargoReplicaAssignment],
  selection: &SelectionPlan,
) -> Result<Vec<(NodeDb, Vec<CargoReplicaTask>)>, IoError> {
  let mut replicas_by_node = BTreeMap::<String, Vec<CargoReplicaTask>>::new();
  for assignment in assignments {
    if let Some(node_name) = &assignment.node_name {
      replicas_by_node.entry(node_name.clone()).or_default().push(
        CargoReplicaTask {
          key: assignment.replica_key,
          ordinal: assignment.ordinal,
        },
      );
    }
  }
  for replicas in replicas_by_node.values_mut() {
    replicas.sort_by_key(|replica| replica.ordinal);
  }
  let dispatches = selection
    .assignments
    .iter()
    .filter_map(|assignment| {
      let replicas = replicas_by_node.remove(&assignment.node.name)?;
      Some((assignment.node.clone(), replicas))
    })
    .collect::<Vec<_>>();
  if let Some((node_name, _)) = replicas_by_node.into_iter().next() {
    return Err(IoError::other(
      "CargoScheduling",
      &format!(
        "Cargo {cargo_key:?} persisted an assignment for node {node_name:?} outside its placement result"
      ),
    ));
  }
  Ok(dispatches)
}

async fn reconcile_and_dispatch<R, RFut, D, DFut>(
  cargo_key: &str,
  selection: SelectionPlan,
  reconcile: R,
  mut dispatch: D,
) -> Result<Vec<CargoReplicaAssignment>, IoError>
where
  R: FnOnce(String, SelectionPlan) -> RFut,
  RFut: Future<Output = Result<Vec<CargoReplicaAssignment>, IoError>>,
  D: FnMut((NodeDb, Vec<CargoReplicaTask>)) -> DFut,
  DFut: Future<Output = Result<(), IoError>>,
{
  // The repository transaction commits before this future returns. Only the
  // returned persisted assignments are used to derive exact dispatch tasks.
  let assignments = reconcile(cargo_key.to_owned(), selection.clone()).await?;
  if assignments.len() != selection.total_replicas
    || assignments
      .iter()
      .any(|assignment| assignment.node_name.is_none())
  {
    return Err(IoError::other(
      "CargoScheduling",
      &format!(
        "Cargo {cargo_key:?} has {} assignments for {} desired replicas, including an unassigned replica",
        assignments.len(),
        selection.total_replicas
      ),
    ));
  }
  let dispatches =
    group_assigned_replicas_by_node(cargo_key, &assignments, &selection)?;
  for assignment in dispatches {
    dispatch(assignment).await?;
  }
  Ok(assignments)
}

pub(crate) fn http_error(error: IoError) -> HttpError {
  match error.inner.kind() {
    std::io::ErrorKind::WouldBlock => HttpError::conflict(error),
    std::io::ErrorKind::TimedOut => {
      HttpError::new(ntex::http::StatusCode::GATEWAY_TIMEOUT, error)
    }
    _ => error.into(),
  }
}

fn action_name(action: &NativeEventAction) -> HttpResult<&'static str> {
  match action {
    NativeEventAction::Starting => Ok("start"),
    NativeEventAction::Stopping => Ok("stop"),
    NativeEventAction::Restart => Ok("restart"),
    NativeEventAction::Updating => Ok("update"),
    NativeEventAction::Destroying => Ok("delete"),
    _ => Err(HttpError::bad_request("Unsupported Cargo operation")),
  }
}

fn validate_local_action<'a>(
  action: &str,
  local_node: &str,
  replica_nodes: impl IntoIterator<Item = Option<&'a str>>,
  process_nodes: impl IntoIterator<Item = &'a str>,
) -> HttpResult<()> {
  if matches!(action, "stop" | "restart")
    && (replica_nodes
      .into_iter()
      .flatten()
      .any(|node| node != local_node)
      || process_nodes.into_iter().any(|node| node != local_node))
  {
    return Err(HttpError::bad_request(
      "Cargo stop and restart require every assigned replica and process to be local to this node",
    ));
  }
  Ok(())
}

pub(crate) async fn accept_task_with_operation<P, F>(
  key: &str,
  action: NativeEventAction,
  state: &SystemState,
  prepare: P,
) -> HttpResult<(Cargo, uuid::Uuid)>
where
  P: FnOnce(OperationOwner, CargoOperationLease) -> F + 'static,
  F: Future<Output = HttpResult<AcceptedCargoOperation>> + 'static,
{
  let phase = action_name(&action)?;
  let (cargo, operation) = accept_owned(
    key,
    phase,
    action,
    state,
    prepare,
    None,
    CargoAdmission::Required,
  )
  .await?;
  let operation = operation.ok_or_else(|| {
    HttpError::internal_server_error("Cargo mutation returned no operation")
  })?;
  Ok((cargo, operation))
}

async fn accept_owned<P, F>(
  key: &str,
  phase: &'static str,
  event: NativeEventAction,
  state: &SystemState,
  prepare: P,
  target: Option<(String, Option<String>)>,
  admission: CargoAdmission,
) -> HttpResult<(Cargo, Option<uuid::Uuid>)>
where
  P: FnOnce(OperationOwner, CargoOperationLease) -> F + 'static,
  F: Future<Output = HttpResult<AcceptedCargoOperation>> + 'static,
{
  let lock = utils::container::cargo::lifecycle_lock(key);
  let guard = lock.admit_owned(&admission).await.map_err(http_error)?;
  let key = key.to_owned();
  let state = state.clone();
  let (reply, response) = tokio::sync::oneshot::channel();
  ntex::rt::spawn(async move {
    state
      .inner
      .task_manager
      .wait_task(&format!("Cargo@{key}"))
      .await;
    let incarnation = match CargoDb::incarnation(&key, &state.inner.pool).await
    {
      Ok(value) => value,
      Err(error) => {
        let _ = reply.send(Err(http_error(error)));
        return;
      }
    };
    let mutex = match CargoDb::create_mutex(&key, phase, &state).await {
      Ok(value) => value,
      Err(error) => {
        let _ = reply.send(Err(http_error(error)));
        return;
      }
    };
    if let Some(unchanged) =
      unchanged_current(&key, phase, admission, incarnation, &state)
        .await
        .transpose()
    {
      let cleanup = CargoDb::delete_mutex(&mutex.key, &state).await;
      drop(guard);
      let result = match unchanged {
        Ok(result) => cleanup.map(|()| result).map_err(http_error),
        Err(error) => {
          if let Err(cleanup) = cleanup {
            log::warn!(
              "Cargo unchanged admission cleanup failed: {key}: {cleanup}"
            );
          }
          Err(error)
        }
      };
      let _ = reply.send(result);
      return;
    }
    let (owner, owner_guard) = match utils::operation::create_owner(
      mutex.key,
      "Cargo",
      &key,
      incarnation,
      &state.inner.config.hostname,
      &state.inner.config.state_dir,
    ) {
      Ok(value) => value,
      Err(error) => {
        if let Err(cleanup) = CargoDb::delete_mutex(&mutex.key, &state).await {
          log::error!(
            "Cargo acceptance cleanup failed: {key} {}: {cleanup}",
            mutex.key
          );
        }
        let _ = reply.send(Err(http_error(error)));
        return;
      }
    };
    let lease = (std::sync::Arc::new(guard), owner_guard);
    let accepted = match prepare(owner, lease.clone()).await {
      Ok(value) => value,
      Err(error) => {
        match utils::operation::cleanup_owner(&lease.1, &state.inner.pool).await
        {
          Ok(true) => {
            if let Err(cleanup) =
              CargoDb::delete_mutex(&mutex.key, &state).await
            {
              log::error!(
                "Cargo acceptance cleanup failed: {key} {}: {cleanup}",
                mutex.key
              );
            }
          }
          Ok(false) => {}
          Err(cleanup) => log::warn!(
            "Cargo acceptance cleanup deferred: {key} {}: {cleanup}",
            mutex.key
          ),
        }
        let _ = reply.send(Err(error));
        return;
      }
    };
    let cargo = accepted.cargo.clone();
    let operation = accepted.operation.key;
    let revision = accepted.operation.spec_key;
    let error_state = state.clone();
    let error_actor = cargo.clone().into();
    let error_key = cargo.spec.cargo_key.clone();
    let context = CargoRuntimeContext {
      operation: accepted.operation.clone(),
      lease: (lease.0, Some(lease.1)),
      state: state.clone(),
    };
    let (start, ready) = tokio::sync::oneshot::channel();
    let (completed, completion) = tokio::sync::oneshot::channel();
    let task = owned_executor(async move {
      let _ = ready.await;
      let result = execute(accepted, context, target).await;
      let _ = completed.send(result);
      Ok(())
    });
    state
      .inner
      .task_manager
      .add_task(
        &format!("Cargo@{key}"),
        event.clone(),
        task,
        move |error| async move {
          if !is_targeted_action(phase) {
            log::warn!("Cargo operation {operation} executor stopped: {error}");
            let (actions, kind, reason) =
              operation_events(phase, false, true, false);
            for action in actions {
              let note = operation_failure_note(
                operation, &error_key, phase, false, None, None,
              );
              error_state.emit_action(
                &error_actor,
                action,
                kind.clone(),
                reason,
                Some(note),
                Some(serde_json::json!({"Operation": operation, "SpecKey": revision})),
              );
            }
          }
          Ok(())
        },
      )
      .await;
    if event != NativeEventAction::Restart {
      match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        publish_acceptance(&cargo, event, operation, &state),
      )
      .await
      {
        Ok(Ok(())) => {}
        _ => log::warn!(
          "Cargo operation {operation} acceptance notification unavailable; executing registered owner"
        ),
      }
    }
    let _ = start.send(());
    if is_targeted_action(phase) {
      match completion.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
          let _ = reply.send(Err(http_error(error)));
          return;
        }
        Err(_) => {
          let _ = reply.send(Err(HttpError::internal_server_error(
            "Cargo process owner stopped before reporting its result",
          )));
          return;
        }
      }
    }
    let _ = reply.send(Ok((cargo, Some(operation))));
  });
  response.await.map_err(|_| {
    HttpError::internal_server_error(
      "Cargo acceptance owner stopped before replying",
    )
  })?
}

/// TaskManager owns a waiter; cancellation cannot release the execution lease.
fn owned_executor(
  future: impl Future<Output = IoResult<()>> + 'static,
) -> ObjTaskFuture {
  let (send, receive) = tokio::sync::oneshot::channel();
  ntex::rt::spawn(async move {
    let _ = send.send(future.await);
  });
  Box::pin(async move {
    receive.await.map_err(|_| {
      IoError::interrupted("Cargo task", "Execution owner stopped unexpectedly")
    })?
  })
}

async fn publish_acceptance(
  cargo: &Cargo,
  action: NativeEventAction,
  operation: uuid::Uuid,
  state: &SystemState,
) -> IoResult<()> {
  let actor = cargo.clone().into();
  let event: Event = EventDb::create_try_from(
    EventPartial {
      reporting_controller: crate::vars::CONTROLLER_NAME.to_owned(),
      reporting_node: state.inner.config.hostname.clone(),
      kind: EventKind::Normal,
      action: action.to_string(),
      reason: "state_sync".to_owned(),
      note: Some(action.lifecycle_note(&actor)),
      actor: Some(actor),
      related: None,
      metadata: Some(
        serde_json::json!({"Operation": operation, "SpecKey": cargo.spec.key}),
      ),
    },
    &state.inner.pool,
  )
  .await?
  .try_into()?;
  state.inner.event_emitter_raw.emit(&event)
}

fn unchanged_status_matches(cargo: &Cargo, action: &str) -> bool {
  let requested = match action {
    "start" => ObjPsStatusKind::Start,
    "stop" => ObjPsStatusKind::Stop,
    _ => return false,
  };
  cargo.status.wanted == requested && cargo.status.actual == requested
}

async fn unchanged_current(
  key: &str,
  action: &str,
  admission: CargoAdmission,
  incarnation: uuid::Uuid,
  state: &SystemState,
) -> HttpResult<Option<(Cargo, Option<uuid::Uuid>)>> {
  if matches!(admission, CargoAdmission::Required) {
    return Ok(None);
  }
  let row = CargoDb::read_by_pk(key, &state.inner.pool).await?;
  if row.0.incarnation_key != incarnation {
    return Err(HttpError::conflict(
      "Cargo incarnation changed during admission",
    ));
  }
  let cargo = CargoDb::transform(row)?;
  if let CargoAdmission::SecretRefresh {
    spec,
    observed_operation,
  } = admission
  {
    // A stop or replacement may have completed while the secret event waited.
    // The local lifecycle lock and exact distributed mutex now fence admission.
    if cargo.spec.key != spec {
      return Err(HttpError::conflict(
        "Cargo revision changed before secret refresh",
      ));
    }
    if cargo.status.wanted != ObjPsStatusKind::Start {
      return Ok(Some((cargo, None)));
    }
    // An update accepted after we sampled the owner reads the committed
    // rotation. The owner active at that sample may have read older inputs.
    // Failed and interrupted updates do not prove materialization.
    let update = OperationDb::current("Cargo", key, &state.inner.pool).await?;
    return Ok(
      update
        .filter(|operation| {
          Some(operation.key) != observed_operation
            && operation.incarnation_key == incarnation
            && operation.spec_key == spec
            && operation.action == "update"
            && operation.outcome.as_deref() == Some("completed")
            && operation.completed_at.is_some()
        })
        .map(|operation| (cargo, Some(operation.key))),
    );
  }
  let operation = OperationDb::current("Cargo", key, &state.inner.pool).await?;
  if operation
    .as_ref()
    .is_some_and(|operation| operation.outcome.is_none())
  {
    return Err(HttpError::conflict(
      "Cargo has an unresolved pending operation",
    ));
  }
  if !unchanged_status_matches(&cargo, action)
    || operation.as_ref().is_some_and(|operation| {
      operation.incarnation_key != incarnation
        || operation.spec_key != cargo.spec.key
    })
  {
    return Ok(None);
  }
  let observed = tokio::time::timeout(
    std::time::Duration::from_secs(5),
    utils::container::cargo::runtime_is_unchanged(
      &cargo,
      incarnation,
      &cargo.status.actual,
      state,
    ),
  )
  .await;
  if !matches!(observed, Ok(Ok(true))) {
    return Ok(None);
  }
  // Recheck the observed definition while both admission locks are held.
  let current = CargoDb::transform_read_by_pk(key, &state.inner.pool).await?;
  if CargoDb::incarnation(key, &state.inner.pool).await? != incarnation
    || current.spec.key != cargo.spec.key
    || !unchanged_status_matches(&current, action)
    || OperationDb::current("Cargo", key, &state.inner.pool).await? != operation
  {
    return Err(HttpError::conflict(
      "Cargo changed during no-op observation",
    ));
  }
  Ok(Some((current, None)))
}

async fn accept_current(
  key: &str,
  event: NativeEventAction,
  state: &SystemState,
) -> HttpResult<Option<uuid::Uuid>> {
  let phase = action_name(&event)?;
  let prepare_key = key.to_owned();
  let prepare_state = state.clone();
  accept_owned(
    key,
    phase,
    event,
    state,
    move |owner, lease| async move {
      let cargo =
        CargoDb::transform_read_by_pk(&prepare_key, &prepare_state.inner.pool)
          .await?;
      // This runs with both the lifecycle and operation owner leases held, before
      // an operation or desired status is accepted. Only start/delete dispatch
      // work to other nodes; stop/restart operate on this node's Docker runtime.
      if matches!(phase, "stop" | "restart") {
        let replicas = CargoReplicaDb::list_by_cargo(
          &prepare_key,
          &prepare_state.inner.pool,
        )
        .await?;
        let processes = ProcessDb::read_by_kind_key(
          &prepare_key,
          None,
          &prepare_state.inner.pool,
        )
        .await?;
        validate_local_action(
          phase,
          &prepare_state.inner.config.hostname,
          replicas.iter().map(|replica| replica.node_name.as_deref()),
          processes.iter().map(|process| process.node_name.as_str()),
        )?;
      }
      let operation =
        OperationDb::new(&owner, "Cargo", &prepare_key, cargo.spec.key, phase);
      CargoDb::accept_operation(
        &cargo,
        None,
        operation,
        lease,
        &prepare_state.inner.pool,
      )
      .await
      .map_err(http_error)
    },
    None,
    if matches!(phase, "start" | "stop") {
      CargoAdmission::IfChanged
    } else {
      CargoAdmission::Required
    },
  )
  .await
  .map(|(_, operation)| operation)
}

pub(crate) async fn restart_operation(
  key: &str,
  state: &SystemState,
) -> HttpResult<uuid::Uuid> {
  accept_current(key, NativeEventAction::Restart, state)
    .await?
    .ok_or_else(|| {
      HttpError::internal_server_error("Cargo restart returned no operation")
    })
}
/// Return the exact accepted operation, even if a successor starts before reply.
pub(crate) async fn start_operation(
  key: &str,
  state: &SystemState,
) -> HttpResult<Option<uuid::Uuid>> {
  accept_current(key, NativeEventAction::Starting, state).await
}

pub(crate) async fn stop_operation(
  key: &str,
  state: &SystemState,
) -> HttpResult<Option<uuid::Uuid>> {
  accept_current(key, NativeEventAction::Stopping, state).await
}

pub(crate) async fn refresh(
  cargo: &Cargo,
  state: &SystemState,
) -> HttpResult<Option<uuid::Uuid>> {
  let observed =
    OperationDb::current("Cargo", &cargo.spec.cargo_key, &state.inner.pool)
      .await?;
  refresh_after(cargo, observed.map(|operation| operation.key), state).await
}

/// Return the operation that covers the rotation, or None if the Cargo is stopped.
pub(crate) async fn refresh_after(
  cargo: &Cargo,
  observed_operation: Option<uuid::Uuid>,
  state: &SystemState,
) -> HttpResult<Option<uuid::Uuid>> {
  let expected = cargo.clone();
  let prepare_state = state.clone();
  accept_owned(
    &cargo.spec.cargo_key,
    "update",
    NativeEventAction::Updating,
    state,
    move |owner, lease| async move {
      let operation = OperationDb::new(
        &owner,
        "Cargo",
        &expected.spec.cargo_key,
        expected.spec.key,
        "update",
      );
      CargoDb::accept_operation(
        &expected,
        None,
        operation,
        lease,
        &prepare_state.inner.pool,
      )
      .await
      .map_err(http_error)
    },
    None,
    CargoAdmission::SecretRefresh {
      spec: cargo.spec.key,
      observed_operation,
    },
  )
  .await
  .map(|(_, operation)| operation)
}

pub(crate) async fn process_action(
  key: &str,
  id: &str,
  action: &str,
  signal: Option<&str>,
  state: &SystemState,
) -> HttpResult<()> {
  let phase = match action {
    "stop_process" => "stop_process",
    "restart_process" => "restart_process",
    "signal" => "signal",
    _ => {
      return Err(HttpError::bad_request("Unsupported Cargo process action"));
    }
  };
  let prepare_key = key.to_owned();
  let prepare_id = id.to_owned();
  let prepare_state = state.clone();
  accept_owned(
    key,
    phase,
    NativeEventAction::Restart,
    state,
    move |owner, lease| async move {
      let cargo =
        CargoDb::transform_read_by_pk(&prepare_key, &prepare_state.inner.pool)
          .await?;
      utils::container::cargo::validate_target(
        &cargo,
        owner.incarnation_key,
        &prepare_id,
        &prepare_state,
      )
      .await?;
      let operation =
        OperationDb::new(&owner, "Cargo", &prepare_key, cargo.spec.key, phase);
      CargoDb::accept_operation(
        &cargo,
        None,
        operation,
        lease,
        &prepare_state.inner.pool,
      )
      .await
      .map_err(http_error)
    },
    Some((id.to_owned(), signal.map(str::to_owned))),
    CargoAdmission::Required,
  )
  .await
  .map(|_| ())
}

async fn dispatch_start(
  cargo: Cargo,
  assignment: (NodeDb, Vec<CargoReplicaTask>),
  context: CargoRuntimeContext,
) -> IoResult<()> {
  let (node, replicas) = assignment;
  utils::container::cargo::ensure_current(&context).await?;
  if node.name == context.inner.config.hostname
    || node.name == "init-test.nanocl.io"
  {
    return utils::container::cargo::start(&cargo, &replicas, &context).await;
  }
  let client =
    nanocld_client::NanocldClient::connect_to(&nanocld_client::ConnectOpts {
      url: node.endpoint,
      ssl: None,
      version: Some(node.version),
    })?;
  client
    .start_node_cargo_operation(
      &nanocl_stubs::node::StartNodeCargoOperationParams {
        cargo_key: cargo.spec.cargo_key.clone(),
        operation_key: context.operation.key,
        incarnation_key: context.operation.incarnation_key,
        spec_key: context.operation.spec_key,
        replicas,
      },
    )
    .await
    .map_err(|error| {
      if let Some(name) =
        remote_missing_reference(&error, &cargo, &context.operation)
      {
        CargoRuntimeError::remote_missing_secret(name)
      } else {
        RuntimeError::unconfirmed(IoError::interrupted(
          "Cargo remote execution",
          "Node did not confirm completion of the accepted Cargo operation",
        ))
      }
    })?;
  Ok(())
}

// A node response can be stale or untrusted. Only show a locally formatted
// reference from the captured specification and the exact accepted operation.
fn remote_missing_reference(
  error: &nanocl_error::http_client::HttpClientError,
  cargo: &Cargo,
  operation: &OperationDb,
) -> Option<String> {
  use nanocl_error::http_client::HttpClientError;
  let HttpClientError::HttpError(error) = error else {
    return None;
  };
  if error.status != ntex::http::StatusCode::NOT_FOUND {
    return None;
  }
  let report: crate::models::CargoNodeMissingSecretReport =
    serde_json::from_str(&error.msg).ok()?;
  if report.kind != "missing_secret_reference_v1"
    || report.operation != operation.key
    || report.incarnation != operation.incarnation_key
    || report.spec != operation.spec_key
    || cargo.spec.key != operation.spec_key
    || cargo.spec.cargo_key != operation.resource_key
  {
    return None;
  }
  cargo
    .spec
    .secrets
    .iter()
    .chain(
      cargo
        .spec
        .init_containers
        .iter()
        .chain(&cargo.spec.containers)
        .flat_map(|container| container.secrets.iter()),
    )
    .chain(
      cargo
        .spec
        .init_containers
        .iter()
        .chain(&cargo.spec.containers)
        .filter_map(|container| container.image_pull_secret.as_ref()),
    )
    .find(|reference| reference.as_str() == report.name)
    .cloned()
}

async fn execute_start(
  cargo: &Cargo,
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let key = &cargo.spec.cargo_key;
  let selection =
    utils::container::generic::plan_selection(cargo, state).await?;
  let reconcile_state = state.clone();
  let dispatch_state = state.clone();
  let dispatch_cargo = cargo.clone();
  reconcile_and_dispatch(
    key,
    selection,
    move |key, selection| async move {
      CargoReplicaDb::reconcile_assignments_owned(
        &key,
        &selection,
        Some(reconcile_state.operation.owner()),
        reconcile_state.lease.clone(),
        &reconcile_state.inner.pool,
      )
      .await
    },
    move |assignment| {
      dispatch_start(dispatch_cargo.clone(), assignment, dispatch_state.clone())
    },
  )
  .await?;
  let processes =
    ProcessDb::read_by_kind_key(key, None, &state.inner.pool).await?;
  let has_healthcheck =
    utils::container::cargo::has_container_healthcheck(cargo, &processes);
  if has_healthcheck {
    ObjPsStatusDb::update_owned(
      key,
      ObjPsStatusUpdate {
        health: Some(ObjPsHealthStatusKind::Healthy.to_string()),
        ..Default::default()
      },
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await?;
  }
  ObjPsStatusDb::update_actual_status_owned(
    key,
    &ObjPsStatusKind::Start,
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await?;
  // Publish readiness only after this operation's durable completion.
  Ok(has_healthcheck)
}

fn completion_action(action: &str) -> NativeEventAction {
  match action {
    "start" => NativeEventAction::Start,
    "stop" | "stop_process" => NativeEventAction::Stop,
    "update" => NativeEventAction::Update,
    "delete" => NativeEventAction::Destroy,
    _ => NativeEventAction::Restart,
  }
}

fn operation_events(
  action: &str,
  settled: bool,
  failed: bool,
  has_healthcheck: bool,
) -> (Vec<NativeEventAction>, EventKind, &'static str) {
  if !settled {
    return (
      vec![NativeEventAction::Other("operation_pending".to_owned())],
      EventKind::Warning,
      "operation_pending",
    );
  }
  let mut actions = vec![completion_action(action)];
  if action == "start" && !failed && has_healthcheck {
    actions.push(NativeEventAction::Healthy);
  }
  (
    actions,
    if failed {
      EventKind::Error
    } else {
      EventKind::Normal
    },
    "state_sync",
  )
}

fn operation_failure_note(
  operation: uuid::Uuid,
  resource_key: &str,
  action: &str,
  settled: bool,
  failure_detail: Option<&str>,
  remote_reference: Option<&str>,
) -> String {
  if !settled {
    let mut note = format!(
      "Cargo {resource_key} {action} outcome is unknown. Inspect its runtime and operation {operation} before retrying."
    );
    if let Some(detail) = remote_reference {
      note.push(' ');
      note.push_str(detail);
    }
    note
  } else if let Some(detail) = failure_detail {
    format!(
      "Cargo {resource_key} {action} failed (operation {operation}). {detail}"
    )
  } else {
    format!(
      "Cargo {resource_key} {action} failed. Inspect its runtime and operation {operation} before retrying."
    )
  }
}

fn operation_failure_diagnostic(
  error: &IoError,
  missing_reference: Option<&str>,
) -> String {
  if let Some(detail) = missing_reference {
    return detail.to_owned();
  }
  if let Some(
    failure @ (CargoRuntimeError::InitExit { .. }
    | CargoRuntimeError::ReadinessExit { .. }
    | CargoRuntimeError::ReadinessUnhealthy { .. }
    | CargoRuntimeError::ReadinessTimeout { .. }),
  ) = CargoRuntimeError::get(error)
  {
    return failure.to_string();
  }
  if let Some(detail) = utils::container::image::pull_failure_diagnostic(error)
  {
    return detail;
  }
  match error.context() {
    Some("CargoCompiler") => "Unable to compile the Cargo container configuration",
    Some("CargoRuntime") => "Unable to prepare the Cargo runtime configuration",
    Some("Secret" | "CargoSecrets") => "Invalid secret data for the Cargo",
    Some("CargoSecretMaterialization") => "Unable to verify or replace the Cargo container's secret configuration",
    Some("CargoReplacementImage") => "Unable to verify that the replacement container image is available locally",
    Some("CreateTlsSecrets") => "Unable to prepare TLS secrets for the Cargo",
    _ => "Accepted Cargo operation failed; inspect the observed runtime before retrying",
  }
  .to_owned()
}

async fn execute(
  accepted: AcceptedCargoOperation,
  state: CargoRuntimeContext,
  target: Option<(String, Option<String>)>,
) -> IoResult<()> {
  let action = accepted.operation.action.as_str();
  let mut start_has_healthcheck = false;
  let result = match utils::container::cargo::ensure_current(&state).await {
    Err(error) => Err(error),
    Ok(()) => match action {
      "start" => execute_start(&accepted.cargo, &state)
        .await
        .map(|has_healthcheck| start_has_healthcheck = has_healthcheck),
      "restart" => {
        utils::container::cargo::restart(&accepted.cargo, &state).await
      }
      "update" => {
        utils::container::cargo::update(&accepted.cargo, &state).await
      }
      "stop" => utils::container::cargo::stop(&accepted.cargo, &state).await,
      "delete" => {
        utils::container::cargo::delete(
          &accepted.operation.resource_key,
          &state,
        )
        .await
      }
      _ => match target {
        Some((id, signal)) => {
          utils::container::cargo::process_action(
            &accepted.cargo,
            &id,
            signal.as_deref(),
            &state,
          )
          .await
        }
        None => Err(IoError::invalid_input(
          "Cargo operation",
          "Missing targeted process",
        )),
      },
    },
  };
  let mut reported = result.as_ref().map(|_| ()).map_err(|error| {
    IoError::with_context(
      "Cargo operation",
      std::io::Error::new(
        error.inner.kind(),
        "Accepted Cargo operation did not complete",
      ),
    )
  });
  let mut settled = false;
  let mut failure_detail = None;
  let mut remote_reference = None;
  match result {
    Ok(()) => {
      let finished = if action == "delete" {
        CargoDb::delete_operation(
          &accepted.operation,
          state.lease.clone(),
          &state.inner.pool,
        )
        .await
      } else {
        CargoDb::complete_operation(
          &accepted.operation,
          "completed",
          None,
          state.lease.clone(),
          &state.inner.pool,
        )
        .await
      };
      match finished {
        Ok(true) => settled = true,
        Ok(false) => {
          log::warn!(
            "Cargo operation {} lost completion ownership",
            accepted.operation.key
          );
          reported = Err(IoError::interrupted(
            "Cargo operation",
            "Operation completion ownership was lost",
          ));
        }
        Err(error) => {
          log::warn!(
            "Cargo operation {} completion remains pending: {error}",
            accepted.operation.key
          );
          reported = Err(IoError::interrupted(
            "Cargo operation",
            "Operation completion remains pending",
          ));
        }
      }
    }
    Err(error) => {
      let missing_reference =
        utils::secret::missing_reference_diagnostic(&error);
      let owns_failure = CargoDb::validate_operation(
        &accepted.operation,
        state.lease.clone(),
        &state.inner.pool,
      )
      .await
      .unwrap_or(false);
      if owns_failure
        && let Some(report @ CargoRuntimeError::RemoteMissingSecret(_)) =
          CargoRuntimeError::get(&error)
      {
        remote_reference = Some(report.to_string());
      }
      let remote = CargoReplicaDb::list_by_cargo(
        &accepted.operation.resource_key,
        &state.inner.pool,
      )
      .await
      .map(|replicas| {
        replicas.iter().any(|replica| {
          replica.node_name.as_deref().is_some_and(|node| {
            node != state.inner.config.hostname && node != "init-test.nanocl.io"
          })
        })
      })
      .unwrap_or(true);
      if owns_failure
        && (!remote || is_targeted_action(action))
        && !RuntimeError::is_uncertain(&error)
      {
        let update = if is_targeted_action(action) {
          ObjPsStatusUpdate::default()
        } else {
          ObjPsStatusUpdate {
            actual: Some(ObjPsStatusKind::Fail.to_string()),
            prev_actual: if action == "update" {
              Some(ObjPsStatusKind::Updating.to_string())
            } else {
              None
            },
            health: Some(ObjPsHealthStatusKind::Unhealthy.to_string()),
            ..Default::default()
          }
        };
        let failure =
          operation_failure_diagnostic(&error, missing_reference.as_deref());
        failure_detail = Some(failure.clone());
        let diagnostic =
          serde_json::json!({"Phase": action, "Failure": failure});
        match CargoDb::finish_operation(
          &accepted.operation,
          update,
          "failed",
          Some(diagnostic),
          state.lease.clone(),
          &state.inner.pool,
        )
        .await
        {
          Ok(true) => settled = true,
          Ok(false) => log::warn!(
            "Cargo operation {} lost failure settlement ownership",
            accepted.operation.key
          ),
          Err(error) => log::warn!(
            "Cargo operation {} failure settlement deferred: {error}",
            accepted.operation.key
          ),
        }
      }
      log::warn!(
        "Cargo operation {} ({action}) failed in {:?}",
        accepted.operation.key,
        error.context()
      );
    }
  }
  if let Some(owner) = &state.lease.1
    && let Err(error) =
      utils::operation::cleanup_owner(owner, &state.inner.pool).await
  {
    log::warn!("Cargo operation owner cleanup deferred: {error}");
  }
  let event_state = state.state.clone();
  drop(state);
  if !is_targeted_action(action) {
    // This exact owner's committed Start precedes any Healthy notification.
    // Both are published after releasing the operation lease.
    let (actions, kind, reason) = operation_events(
      action,
      settled,
      reported.is_err(),
      start_has_healthcheck,
    );
    let actor = accepted.cargo.clone().into();
    for event_action in actions {
      let note = if kind == EventKind::Normal {
        event_action.lifecycle_note(&actor)
      } else {
        operation_failure_note(
          accepted.operation.key,
          &accepted.operation.resource_key,
          action,
          settled,
          failure_detail.as_deref(),
          remote_reference.as_deref(),
        )
      };
      // Do not publish Healthy when recording or delivering Start failed.
      if let Err(error) = event_state
        .emit_event(EventPartial {
          reporting_controller: crate::vars::CONTROLLER_NAME.to_owned(),
          reporting_node: event_state.inner.config.hostname.clone(),
          kind: kind.clone(),
          action: event_action.to_string(),
          reason: reason.to_owned(),
          note: Some(note),
          actor: Some(actor.clone()),
          related: None,
          metadata: Some(serde_json::json!({
            "Operation": accepted.operation.key,
            "SpecKey": accepted.operation.spec_key,
          })),
        })
        .await
      {
        log::warn!(
          "Cargo operation {} notification failed: {error}",
          accepted.operation.key
        );
        reported = Err(error);
        break;
      }
    }
  }
  if settled {
    utils::container::cargo::retry_pending_readiness(
      &accepted.operation.resource_key,
      &event_state,
    );
  }
  reported
}

fn is_targeted_action(action: &str) -> bool {
  matches!(action, "stop_process" | "restart_process" | "signal")
}

/// The receiver owns delegated work independently from the HTTP request.
/// Only the coordinator settles the shared operation after node acknowledgments.
pub(crate) async fn run_node_start(
  operation: OperationDb,
  replicas: Vec<CargoReplicaTask>,
  state: &SystemState,
) -> IoResult<()> {
  run_node(operation, Some(replicas), state).await
}
pub(crate) async fn run_node_delete(
  operation: OperationDb,
  state: &SystemState,
) -> IoResult<()> {
  run_node(operation, None, state).await
}
async fn run_node(
  operation: OperationDb,
  replicas: Option<Vec<CargoReplicaTask>>,
  state: &SystemState,
) -> IoResult<()> {
  let guard = utils::container::cargo::lifecycle_lock(&operation.resource_key)
    .admit_owned(&CargoAdmission::Required)
    .await?;
  let lease = (std::sync::Arc::new(guard), None);
  let state = CargoRuntimeContext {
    operation,
    lease,
    state: state.clone(),
  };
  let (reply, response) = tokio::sync::oneshot::channel();
  ntex::rt::spawn(async move {
    let result = async {
      utils::container::cargo::ensure_current(&state).await?;
      let cargo = CargoDb::transform_read_by_pk(
        &state.operation.resource_key,
        &state.inner.pool,
      )
      .await?;
      if let Some(mut requested) = replicas {
        if state.operation.action != "start" {
          return Err(IoError::invalid_input(
            "Cargo delegated operation",
            "Operation is not a start",
          ));
        }
        let mut assigned = CargoReplicaDb::list_by_cargo(
          &state.operation.resource_key,
          &state.inner.pool,
        )
        .await?
        .into_iter()
        .filter(|replica| {
          replica.node_name.as_deref()
            == Some(state.inner.config.hostname.as_str())
        })
        .map(|replica| CargoReplicaTask {
          key: replica.key,
          ordinal: replica.ordinal,
        })
        .collect::<Vec<_>>();
        assigned.sort_by_key(|replica| (replica.ordinal, replica.key));
        requested.sort_by_key(|replica| (replica.ordinal, replica.key));
        if requested != assigned {
          return Err(IoError::invalid_input(
            "Cargo delegated operation",
            "Requested replicas do not equal this node's persisted assignments",
          ));
        }
        utils::container::cargo::start(&cargo, &requested, &state).await
      } else {
        if state.operation.action != "delete" {
          return Err(IoError::invalid_input(
            "Cargo delegated operation",
            "Operation is not a delete",
          ));
        }
        utils::container::cargo::delete_instances(
          &state.operation.resource_key,
          false,
          &state,
        )
        .await
      }
    }
    .await;
    let _ = reply.send(result);
  });
  response.await.map_err(|_| {
    IoError::interrupted(
      "Cargo delegated operation",
      "Delegated worker stopped before reporting its result",
    )
  })?
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use crate::utils::container::generic::SelectionAssignment;
  use crate::vars;

  use super::*;

  #[test]
  fn remote_missing_secret_report_requires_matching_identity_and_reference() {
    use nanocl_error::http_client::HttpClientError;
    let operation = OperationDb {
      key: uuid::Uuid::from_u128(1),
      incarnation_key: uuid::Uuid::from_u128(2),
      resource_kind: "Cargo".into(),
      resource_key: "global.api".into(),
      action: "start".into(),
      spec_key: uuid::Uuid::from_u128(3),
      node_name: "coordinator".into(),
      owner_boot_id: "boot".into(),
      lock_device: 1,
      lock_inode: 2,
      accepted_at: chrono::DateTime::from_timestamp(1, 0).unwrap().naive_utc(),
      completed_at: None,
      outcome: None,
      diagnostic: None,
    };
    let mut cargo = Cargo::default();
    cargo.spec.key = operation.spec_key;
    cargo.spec.cargo_key = operation.resource_key.clone();
    cargo.spec.secrets = vec!["global.ref\n\u{1b}".into()];
    cargo.spec.init_containers = vec![
      serde_json::from_value(serde_json::json!({
        "Name": "init", "Image": "example", "Secrets": ["init.ref"],
        "ImagePullSecret": "init.pull"
      }))
      .unwrap(),
    ];
    cargo.spec.containers = vec![
      serde_json::from_value(serde_json::json!({
        "Name": "app", "Image": "example", "Secrets": ["app.ref"],
        "ImagePullSecret": "app.pull"
      }))
      .unwrap(),
    ];
    let report = |name: &str| {
      serde_json::json!({
        "kind": "missing_secret_reference_v1", "operation": operation.key,
        "incarnation": operation.incarnation_key, "spec": operation.spec_key,
        "name": name,
      })
    };
    let error = |status, msg: String| {
      HttpClientError::HttpError(HttpError::new(status, msg))
    };
    // Exercise the real node error builder through the same HTTP error envelope
    // consumed by the client before validating it against the accepted spec.
    let node_error = crate::services::node_start_error(
      crate::utils::secret::missing_secret_reference("app.pull"),
      operation.key,
      operation.incarnation_key,
      operation.spec_key,
    );
    let wire = serde_json::json!({"msg": node_error.msg}).to_string();
    let envelope: serde_json::Value = serde_json::from_str(&wire).unwrap();
    let client_error = error(
      node_error.status,
      envelope["msg"].as_str().unwrap().to_owned(),
    );
    assert_eq!(
      remote_missing_reference(&client_error, &cargo, &operation).as_deref(),
      Some("app.pull")
    );
    for name in [
      "global.ref\n\u{1b}",
      "init.ref",
      "app.ref",
      "init.pull",
      "app.pull",
    ] {
      let err =
        error(ntex::http::StatusCode::NOT_FOUND, report(name).to_string());
      let reference =
        remote_missing_reference(&err, &cargo, &operation).unwrap();
      assert_eq!(reference, name);
      let mut pending = CargoRuntimeError::remote_missing_secret(reference);
      pending.context = Some("Renamed remote error".into());
      assert!(RuntimeError::is_uncertain(&pending));
      let Some(verified @ CargoRuntimeError::RemoteMissingSecret(_)) =
        CargoRuntimeError::get(&pending)
      else {
        panic!("expected a verified remote reference");
      };
      let note = operation_failure_note(
        operation.key,
        "global.api",
        "start",
        false,
        None,
        Some(&verified.to_string()),
      );
      assert!(note.contains("outcome is unknown"));
      assert!(note.contains(&format!(
        "A node reported that secret {name:?} does not exist"
      )));
      assert!(!note.contains('\n'));
      assert!(!note.contains('\u{1b}'));
    }
    for (field, replacement) in [
      ("kind", serde_json::json!("other")),
      ("operation", serde_json::json!(uuid::Uuid::from_u128(4))),
      ("incarnation", serde_json::json!(uuid::Uuid::from_u128(4))),
      ("spec", serde_json::json!(uuid::Uuid::from_u128(4))),
      ("name", serde_json::json!("unrelated")),
    ] {
      let mut invalid = report("init.ref");
      invalid[field] = replacement;
      assert!(
        remote_missing_reference(
          &error(ntex::http::StatusCode::NOT_FOUND, invalid.to_string()),
          &cargo,
          &operation
        )
        .is_none(),
        "{field}"
      );
    }
    for msg in [
      "not JSON".to_owned(),
      "{}".to_owned(),
      report("app.ref")
        .to_string()
        .replace("{", "{\"kind\":\"duplicate\","),
    ] {
      assert!(
        remote_missing_reference(
          &error(ntex::http::StatusCode::NOT_FOUND, msg),
          &cargo,
          &operation
        )
        .is_none()
      );
    }
    assert!(
      remote_missing_reference(
        &error(
          ntex::http::StatusCode::CONFLICT,
          report("app.ref").to_string()
        ),
        &cargo,
        &operation
      )
      .is_none()
    );
    assert!(
      remote_missing_reference(
        &HttpClientError::IoError(IoError::interrupted("transport", "private")),
        &cargo,
        &operation
      )
      .is_none()
    );
    cargo.spec.key = uuid::Uuid::from_u128(9);
    assert!(
      remote_missing_reference(
        &error(
          ntex::http::StatusCode::NOT_FOUND,
          report("app.ref").to_string()
        ),
        &cargo,
        &operation
      )
      .is_none()
    );
    let lookalike = IoError::interrupted(
      "Cargo remote missing secret",
      "A node reported that secret \"app.ref\" does not exist",
    );
    assert!(CargoRuntimeError::get(&lookalike).is_none());
    let settled = operation_failure_note(
      operation.key,
      "global.api",
      "start",
      true,
      None,
      Some("untrusted"),
    );
    assert!(!settled.contains("untrusted"));
  }

  #[test]
  fn cargo_noop_status_requires_matching_desired_and_observed_state() {
    for (action, requested) in [
      ("start", ObjPsStatusKind::Start),
      ("stop", ObjPsStatusKind::Stop),
    ] {
      let mut cargo = Cargo::default();
      cargo.status.wanted = requested.clone();
      cargo.status.actual = requested.clone();
      assert!(unchanged_status_matches(&cargo, action));
      for other in [
        ObjPsStatusKind::Create,
        ObjPsStatusKind::Starting,
        ObjPsStatusKind::Updating,
        ObjPsStatusKind::Stopping,
        ObjPsStatusKind::Fail,
        ObjPsStatusKind::Finish,
        ObjPsStatusKind::Unknown,
      ] {
        cargo.status.actual = other.clone();
        assert!(!unchanged_status_matches(&cargo, action));
        cargo.status.actual = requested.clone();
        cargo.status.wanted = other;
        assert!(!unchanged_status_matches(&cargo, action));
        cargo.status.wanted = requested.clone();
      }
      assert!(!unchanged_status_matches(&cargo, "restart"));
      assert!(!unchanged_status_matches(&cargo, "delete"));
    }
  }

  #[test]
  fn cargo_failure_diagnostics_expose_only_settled_missing_references() {
    let operation = uuid::Uuid::from_u128(1);
    let missing = utils::secret::missing_secret_reference("cert.registry");
    let detail = utils::secret::missing_reference_diagnostic(&missing);
    let diagnostic = operation_failure_diagnostic(&missing, detail.as_deref());
    assert_eq!(diagnostic, "Secret \"cert.registry\" does not exist");
    assert_eq!(
      operation_failure_note(
        operation,
        "global.registry",
        "update",
        true,
        detail.as_deref(),
        None,
      ),
      format!(
        "Cargo global.registry update failed (operation {operation}). {diagnostic}"
      ),
    );
    let pending = operation_failure_note(
      operation,
      "global.registry",
      "update",
      false,
      detail.as_deref(),
      None,
    );
    assert_eq!(
      pending,
      format!(
        "Cargo global.registry update outcome is unknown. Inspect its runtime and operation {operation} before retrying."
      ),
    );
    assert!(!pending.contains(&diagnostic));

    for context in ["Secret", "CargoSecrets"] {
      let invalid = IoError::invalid_data(context, "secret value=private");
      assert_eq!(
        operation_failure_diagnostic(&invalid, None),
        "Invalid secret data for the Cargo"
      );
    }

    for error in [
      IoError::invalid_data("Secret", "secret value=private"),
      IoError::other("Docker", "secret value=private"),
    ] {
      let detail = utils::secret::missing_reference_diagnostic(&error);
      assert!(detail.is_none());
      assert!(
        !operation_failure_diagnostic(&error, detail.as_deref())
          .contains("private")
      );
      assert!(
        !operation_failure_note(
          operation,
          "global.registry",
          "update",
          true,
          detail.as_deref(),
          None,
        )
        .contains("private")
      );
    }
    let mut init_error = CargoRuntimeError::init_exit(2, false);
    init_error.context = Some("Renamed init exit".into());
    assert_eq!(
      operation_failure_diagnostic(&init_error, None),
      "Init container exited with code 2"
    );
    assert_eq!(
      operation_failure_diagnostic(
        &CargoRuntimeError::init_exit(137, true),
        None
      ),
      "Init container ran out of memory (exit code 137)"
    );
    let lookalike = IoError::interrupted(
      "CargoInitContainerExit",
      "Init container exited with code 2",
    );
    assert_eq!(
      operation_failure_diagnostic(&lookalike, None),
      "Accepted Cargo operation failed; inspect the observed runtime before retrying"
    );
  }

  #[test]
  fn cargo_rollout_diagnostics_preserve_failure_category_and_identity() {
    let cases = [
      (
        CargoRuntimeError::readiness_exit("web", "candidate-web"),
        "Cargo container \"web\" (process \"candidate-web\") exited before becoming ready",
      ),
      (
        CargoRuntimeError::readiness_unhealthy("web", "candidate-web"),
        "Cargo container \"web\" (process \"candidate-web\") became unhealthy",
      ),
      (
        CargoRuntimeError::readiness_timeout(vec![
          ("web".to_owned(), "candidate-web".to_owned()),
          ("worker".to_owned(), "candidate-worker".to_owned()),
        ]),
        "Timed out waiting for essential Cargo containers: \"web\" (process \"candidate-web\"), \"worker\" (process \"candidate-worker\")",
      ),
    ];
    for (mut error, expected) in cases {
      // Diagnostics use typed evidence, even when an outer layer adds context.
      error.context = Some("Cargo update rolled back".to_owned());
      assert!(!RuntimeError::is_uncertain(&error));
      let diagnostic = operation_failure_diagnostic(&error, None);
      assert_eq!(diagnostic, expected);
      let operation = uuid::Uuid::from_u128(1);
      let note = operation_failure_note(
        operation,
        "global.api",
        "update",
        true,
        Some(&diagnostic),
        None,
      );
      assert_eq!(
        note,
        format!(
          "Cargo global.api update failed (operation {operation}). {expected}"
        ),
      );
      let pending = operation_failure_note(
        operation,
        "global.api",
        "update",
        false,
        Some(&diagnostic),
        None,
      );
      assert!(pending.contains("outcome is unknown"));
      assert!(!pending.contains(expected));
    }
  }

  #[test]
  fn cargo_rollout_diagnostics_escape_identity_and_reject_untrusted_errors() {
    let name = "web\n\u{1b}[31m\"";
    let id = "candidate\t\\id";
    for error in [
      CargoRuntimeError::readiness_exit(name, id),
      CargoRuntimeError::readiness_unhealthy(name, id),
      CargoRuntimeError::readiness_timeout(vec![(
        name.to_owned(),
        id.to_owned(),
      )]),
    ] {
      let diagnostic = operation_failure_diagnostic(&error, None);
      assert!(diagnostic.contains(r#""web\n\u{1b}[31m\"""#));
      assert!(diagnostic.contains(r#""candidate\t\\id""#));
      assert!(!diagnostic.chars().any(char::is_control));
    }
    for error in [
      IoError::interrupted("CargoReadiness", "private healthcheck output"),
      IoError::interrupted("Cargo update rolled back", "private Docker error"),
      CargoRuntimeError::candidate(IoError::interrupted(
        "CargoReadiness",
        "private Docker error",
      )),
    ] {
      assert_eq!(
        operation_failure_diagnostic(&error, None),
        "Accepted Cargo operation failed; inspect the observed runtime before retrying",
      );
    }
  }

  #[test]
  fn cargo_failure_diagnostics_classify_image_pull_without_exposing_payloads() {
    use bollard_next::errors::Error as DockerError;
    let pull_error = |error| {
      IoError::with_context(
        "DownloadImage",
        std::io::Error::new(std::io::ErrorKind::InvalidData, error),
      )
    };
    let cases = [
      (
        pull_error(DockerError::DockerResponseServerError {
          status_code: 403,
          message: "private token".to_owned(),
        }),
        "Docker API returned HTTP status 403 while pulling an image",
      ),
      (
        pull_error(DockerError::DockerStreamError {
          error: "private token".to_owned(),
        }),
        "Docker reported an image download failure; inspect Docker logs for details",
      ),
      (
        pull_error(DockerError::DockerStreamError {
          error: "unauthorized: private token".to_owned(),
        }),
        "registry authentication or access appears to have been denied",
      ),
      (
        pull_error(DockerError::DockerStreamError {
          error: "manifest unknown: private token".to_owned(),
        }),
        "the registry reported a missing image manifest",
      ),
      (
        pull_error(DockerError::RequestTimeoutError),
        "Docker image pull request timed out",
      ),
      (
        IoError::other("DownloadImage", "private token"),
        "Unable to download an image through Docker; inspect Docker logs for details",
      ),
      (
        IoError::other("GetCredentials", "private token"),
        "Unable to read image-pull credentials from the configured secret",
      ),
      (
        IoError::other("unknown private token", "private token"),
        "Accepted Cargo operation failed; inspect the observed runtime before retrying",
      ),
      (
        IoError::other("CargoInitContainerExit", "private token"),
        "Accepted Cargo operation failed; inspect the observed runtime before retrying",
      ),
    ];
    for (error, expected) in cases {
      let diagnostic = operation_failure_diagnostic(&error, None);
      assert_eq!(diagnostic, expected);
      assert!(!diagnostic.contains("private token"));
      let operation = uuid::Uuid::from_u128(1);
      let settled = operation_failure_note(
        operation,
        "cargo",
        "start",
        true,
        Some(&diagnostic),
        None,
      );
      assert!(settled.contains(expected));
      let pending = operation_failure_note(
        operation,
        "cargo",
        "start",
        false,
        Some(&diagnostic),
        None,
      );
      assert!(pending.contains("outcome is unknown"));
      assert!(!pending.contains(expected));
    }
  }

  #[test]
  fn cargo_receipts_require_durable_settlement_for_terminal_events() {
    for (operation, terminal) in [
      ("start", NativeEventAction::Start),
      ("stop", NativeEventAction::Stop),
      ("restart", NativeEventAction::Restart),
      ("update", NativeEventAction::Update),
      ("delete", NativeEventAction::Destroy),
    ] {
      // A successful runtime call with a rejected commit and an uncertain
      // runtime failure must both leave the durable outcome unresolved.
      for failed in [false, true] {
        let (actions, kind, reason) =
          operation_events(operation, false, failed, true);
        assert_eq!(
          actions,
          vec![NativeEventAction::Other("operation_pending".to_owned())]
        );
        assert_eq!(kind, EventKind::Warning);
        assert_eq!(reason, "operation_pending");
      }
      for (failed, expected_kind) in
        [(false, EventKind::Normal), (true, EventKind::Error)]
      {
        let (actions, kind, reason) =
          operation_events(operation, true, failed, false);
        assert_eq!(actions, vec![terminal.clone()]);
        assert_eq!(kind, expected_kind);
        assert_eq!(reason, "state_sync");
      }
    }
  }

  #[test]
  fn cargo_healthy_follows_only_a_successfully_settled_start() {
    for settled in [false, true] {
      for failed in [false, true] {
        let (actions, _, _) = operation_events("start", settled, failed, true);
        assert_eq!(
          actions.contains(&NativeEventAction::Healthy),
          settled && !failed
        );
        if settled && !failed {
          assert_eq!(
            actions,
            vec![NativeEventAction::Start, NativeEventAction::Healthy]
          );
        }
      }
    }
    for operation in ["start", "stop", "restart", "update", "delete"] {
      let (actions, _, _) = operation_events(operation, true, false, false);
      assert_eq!(actions, vec![completion_action(operation)]);
    }
    for operation in ["stop", "restart", "update", "delete"] {
      let (actions, _, _) = operation_events(operation, true, false, true);
      assert_eq!(actions, vec![completion_action(operation)]);
    }
  }

  #[ntex::test]
  async fn cancelled_cargo_waiter_retains_executor_ownership_until_completion()
  {
    let key = format!("global.cargo-waiter-{}", uuid::Uuid::new_v4());
    let lifecycle = utils::container::cargo::lifecycle_lock(&key);
    let guard = lifecycle.clone().try_lock_owned().unwrap();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, proceed) = tokio::sync::oneshot::channel();
    let (finished, completed) = tokio::sync::oneshot::channel();
    let task = owned_executor(async move {
      entered.send(()).unwrap();
      proceed.await.unwrap();
      drop(guard);
      finished.send(()).unwrap();
      Ok(())
    });
    let manager = crate::models::TaskManager::default();
    manager
      .add_task(&key, NativeEventAction::Updating, task, |_| async {
        Ok(())
      })
      .await;
    started.await.unwrap();
    manager.remove_task(&key).await;
    assert!(manager.get_task(&key).await.is_none());
    assert!(lifecycle.clone().try_lock_owned().is_err());
    release.send(()).unwrap();
    completed.await.unwrap();
    assert!(lifecycle.try_lock_owned().is_ok());
  }

  #[test]
  fn cargo_targeted_actions_do_not_claim_whole_cargo_completion() {
    for action in ["stop_process", "restart_process", "signal"] {
      assert!(is_targeted_action(action));
    }
    for action in ["start", "stop", "restart", "update", "delete"] {
      assert!(!is_targeted_action(action));
    }
    let signal = RuntimeError::unconfirmed(IoError::interrupted(
      "Cargo process signal",
      "unconfirmed",
    ));
    assert!(RuntimeError::is_uncertain(&signal));
    assert!(!RuntimeError::is_uncertain(&IoError::invalid_input(
      "Cargo process rejection",
      "rejected"
    )));
  }

  #[test]
  fn confirmed_init_exit_can_settle_but_unknown_wait_remains_pending() {
    let mut exit = CargoRuntimeError::init_exit(17, false);
    exit.context = Some("CargoInitContainer".into());
    assert!(!RuntimeError::is_uncertain(&exit));
    let mut wait = CargoRuntimeError::candidate(IoError::interrupted(
      "CargoInitContainer",
      "outcome is not established",
    ));
    wait.context = Some("CargoInitContainerExit".into());
    assert!(RuntimeError::is_uncertain(&wait));
  }

  #[test]
  fn confirmed_local_rollback_can_settle_while_uncertain_runtime_stays_pending()
  {
    let candidate = CargoRuntimeError::candidate(IoError::interrupted(
      "InspectCargoProcess",
      "outcome is not established",
    ));
    assert!(RuntimeError::is_uncertain(&candidate));
    let rolled_back = CargoRuntimeError::settle_candidate(
      "Cargo update rolled back",
      candidate,
    );
    assert!(!RuntimeError::is_uncertain(&rolled_back));
    let mut remote = RuntimeError::unconfirmed(IoError::interrupted(
      "Cargo remote execution",
      "outcome is not established",
    ));
    remote.context = Some("Cargo update rolled back".into());
    assert!(RuntimeError::is_uncertain(&remote));
  }

  #[test]
  fn cargo_admission_timeouts_return_http_gateway_timeout() {
    let timeout = IoError::with_context(
      "Cargo lifecycle observation",
      std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "observation timed out",
      ),
    );
    let start = crate::services::node_start_error(
      timeout.clone(),
      uuid::Uuid::nil(),
      uuid::Uuid::nil(),
      uuid::Uuid::nil(),
    );
    let delete = http_error(timeout);
    assert_eq!(start.status, ntex::http::StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(delete.status, start.status);
    assert_eq!(delete.msg, start.msg);
  }

  #[test]
  fn cargo_ownership_conflicts_return_http_conflict() {
    let error = IoError::with_context(
      "Cargo ownership",
      std::io::Error::new(std::io::ErrorKind::WouldBlock, "stale operation"),
    );
    assert_eq!(http_error(error).status, ntex::http::StatusCode::CONFLICT);
    assert_eq!(
      http_error(IoError::invalid_input("Cargo", "invalid request")).status,
      ntex::http::StatusCode::BAD_REQUEST,
    );
  }

  #[test]
  fn cargo_local_actions_reject_remote_replicas_and_processes_before_admission()
  {
    for action in ["stop", "restart"] {
      assert!(
        validate_local_action(
          action,
          "node-a",
          [Some("node-a"), None],
          ["node-a"]
        )
        .is_ok()
      );
      assert!(validate_local_action(action, "node-a", [], []).is_ok());
      for (replicas, processes) in [
        (vec![Some("node-b")], vec!["node-a"]),
        (vec![Some("node-a")], vec!["node-b"]),
        (vec![], vec!["node-b"]),
        (vec![Some("init-test.nanocl.io")], vec![]),
      ] {
        let error =
          validate_local_action(action, "node-a", replicas, processes)
            .unwrap_err();
        assert_eq!(error.status, ntex::http::StatusCode::BAD_REQUEST);
      }
    }
    for action in ["start", "delete"] {
      assert!(
        validate_local_action(action, "node-a", [Some("node-b")], ["node-b"])
          .is_ok()
      );
    }
  }

  fn node(name: &str) -> NodeDb {
    NodeDb {
      name: name.to_owned(),
      created_at: chrono::Utc::now().naive_utc(),
      endpoint: format!("tcp://{name}:8585"),
      version: vars::VERSION.to_owned(),
      metadata: None,
    }
  }

  fn selection(
    total_replicas: usize,
    assignments: &[(&str, usize)],
  ) -> SelectionPlan {
    SelectionPlan {
      total_replicas,
      assignments: assignments
        .iter()
        .map(|(node_name, replicas)| SelectionAssignment {
          node: node(node_name),
          replicas: *replicas,
        })
        .collect(),
    }
  }

  fn assignment(
    ordinal: i32,
    node_name: Option<&str>,
  ) -> CargoReplicaAssignment {
    CargoReplicaAssignment {
      replica_key: uuid::Uuid::new_v4(),
      ordinal,
      node_name: node_name.map(str::to_owned),
    }
  }

  #[test]
  fn assigned_replica_grouping_preserves_stable_identity_and_order() {
    let selection = selection(4, &[("node-b", 1), ("node-a", 2)]);
    // Deliberately use noncontiguous, unsorted node-local ordinals and differ
    // from the planner quotas. Only committed durable assignments may be
    // dispatched.
    let assignments = vec![
      assignment(7, Some("node-a")),
      assignment(1, Some("node-b")),
      assignment(4, Some("node-a")),
      assignment(2, None),
    ];

    let grouped = group_assigned_replicas_by_node(
      "global.scheduler",
      &assignments,
      &selection,
    )
    .unwrap();
    assert_eq!(grouped[0].0.name, "node-b");
    assert_eq!(
      grouped[0].1,
      [CargoReplicaTask {
        key: assignments[1].replica_key,
        ordinal: 1,
      }]
    );
    assert_eq!(grouped[1].0.name, "node-a");
    assert_eq!(
      grouped[1].1,
      [
        CargoReplicaTask {
          key: assignments[2].replica_key,
          ordinal: 4,
        },
        CargoReplicaTask {
          key: assignments[0].replica_key,
          ordinal: 7,
        },
      ]
    );
    assert_eq!(
      grouped
        .iter()
        .map(|(_, replicas)| replicas.len())
        .sum::<usize>(),
      3,
      "the unassigned desired replica must not be dispatched"
    );
  }

  #[ntex::test]
  async fn scheduling_reconciles_before_dispatching_persisted_replicas() {
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured =
      Arc::new(Mutex::new(Vec::<(String, Vec<(uuid::Uuid, i32)>)>::new()));
    let reconcile_events = events.clone();
    let dispatch_events = events.clone();
    let dispatch_captured = captured.clone();
    let persisted =
      vec![assignment(0, Some("node-a")), assignment(1, Some("node-b"))];
    let returned = persisted.clone();

    let result = reconcile_and_dispatch(
      "global.scheduler",
      selection(2, &[("node-b", 1), ("node-a", 1)]),
      move |cargo_key, selection| {
        let events = reconcile_events.clone();
        let assignments = returned.clone();
        async move {
          assert_eq!(cargo_key, "global.scheduler");
          assert_eq!(selection.total_replicas, 2);
          assert_eq!(
            selection
              .assignments
              .iter()
              .map(|assignment| {
                (assignment.node.name.as_str(), assignment.replicas)
              })
              .collect::<Vec<_>>(),
            [("node-b", 1), ("node-a", 1)]
          );
          events.lock().unwrap().push("reconcile".to_owned());
          Ok(assignments)
        }
      },
      move |(node, replicas)| {
        let events = dispatch_events.clone();
        let captured = dispatch_captured.clone();
        async move {
          events
            .lock()
            .unwrap()
            .push(format!("dispatch:{}", node.name));
          captured.lock().unwrap().push((
            node.name,
            replicas
              .into_iter()
              .map(|replica| (replica.key, replica.ordinal))
              .collect(),
          ));
          Ok(())
        }
      },
    )
    .await
    .unwrap();

    assert_eq!(result, persisted);
    assert_eq!(
      *events.lock().unwrap(),
      ["reconcile", "dispatch:node-b", "dispatch:node-a"]
    );
    assert_eq!(
      *captured.lock().unwrap(),
      [
        (
          "node-b".to_owned(),
          vec![(persisted[1].replica_key, persisted[1].ordinal)],
        ),
        (
          "node-a".to_owned(),
          vec![(persisted[0].replica_key, persisted[0].ordinal)],
        ),
      ]
    );
  }

  #[ntex::test]
  async fn incomplete_assignment_prevents_every_dispatch() {
    let dispatches = Arc::new(Mutex::new(0usize));
    let observed_dispatches = dispatches.clone();
    let persisted = vec![
      assignment(0, Some("node-a")),
      assignment(1, Some("node-b")),
      assignment(2, None),
    ];
    let error = reconcile_and_dispatch(
      "global.scheduler",
      selection(3, &[("node-a", 1), ("node-b", 1)]),
      move |_, _| {
        let persisted = persisted.clone();
        async move { Ok(persisted) }
      },
      move |_| {
        let dispatches = observed_dispatches.clone();
        async move {
          *dispatches.lock().unwrap() += 1;
          Ok(())
        }
      },
    )
    .await
    .unwrap_err();

    assert_eq!(error.context(), Some("CargoScheduling"));
    assert_eq!(*dispatches.lock().unwrap(), 0);
  }

  #[ntex::test]
  async fn scheduling_repository_failure_prevents_dispatch() {
    let dispatches = Arc::new(Mutex::new(0usize));
    let observed_dispatches = dispatches.clone();
    let error = reconcile_and_dispatch(
      "global.scheduler",
      selection(1, &[("node-a", 1)]),
      |_, _| async {
        Err(IoError::other(
          "CargoReplicaReconcile",
          "injected repository failure",
        ))
      },
      move |_| {
        let dispatches = observed_dispatches.clone();
        async move {
          *dispatches.lock().unwrap() += 1;
          Ok(())
        }
      },
    )
    .await
    .unwrap_err();

    assert_eq!(error.inner.kind(), std::io::ErrorKind::Other);
    assert_eq!(*dispatches.lock().unwrap(), 0);
  }

  #[test]
  fn assigned_replica_grouping_rejects_unknown_persisted_nodes() {
    let error = group_assigned_replicas_by_node(
      "global.scheduler",
      &[assignment(0, Some("node-b"))],
      &selection(1, &[("node-a", 1)]),
    )
    .unwrap_err();

    assert_eq!(error.inner.kind(), std::io::ErrorKind::Other);
    assert_eq!(error.context(), Some("CargoScheduling"));
    assert!(error.to_string().contains("node-b"));
  }
}
