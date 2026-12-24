//! Steady-state Cargo observation shared by inventory and Docker events.
//! Lifecycle recovery owns incomplete operations and generation selection.
use std::{
  collections::{HashMap, HashSet},
  pin::pin,
  time::Duration,
};

use bollard_next::{
  models::ContainerInspectResponse, query_parameters::ListContainersOptions,
};
use futures::future::{Either, select};
use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_stubs::{
  cargo::Cargo,
  process::{Process, ProcessKind},
  system::{NativeEventAction, ObjPsHealthStatusKind, ObjPsStatusKind},
};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
  models::{
    CargoDb, CargoObservationGuard, CargoReadinessObservation,
    CargoReadinessTrigger, CargoReadinessVersion, CargoReplicaDb,
    CargoReplicaProcessDb, DeferredCargoEvents, OperationDb, PendingCargoEvent,
    PendingCargoLookup, ProcessDb, SystemState,
  },
  repositories::{cargo_operation::pending_phase, generic::*},
  utils::container::cargo_compiler::{LABEL_CARGO_KEY, LABEL_KIND},
};

use super::{
  LABEL_INCARNATION, LABEL_OPERATION, LABEL_SPEC, all_desired_replicas_ready,
  is_rollout_process_name, observed_readiness, process_identity,
  required_candidate_topology_complete, requires_steady_state_readiness,
};

impl CargoReadinessObservation {
  pub(crate) fn status(&self) -> (ObjPsStatusKind, ObjPsHealthStatusKind) {
    if self.ready {
      (ObjPsStatusKind::Start, ObjPsHealthStatusKind::Healthy)
    } else {
      (ObjPsStatusKind::Fail, ObjPsHealthStatusKind::Unhealthy)
    }
  }
}

// Legacy/bootstrap containers may have no operation labels, but callers must
// first establish their exact durable mapping. An unchanged slot may retain
// its creation revision after a completed rollout. Partial or foreign
// incarnation identities never qualify as observations of the current Cargo.
fn record_creation(
  specs: &mut HashMap<uuid::Uuid, uuid::Uuid>,
  incarnation: uuid::Uuid,
  labels: Option<&HashMap<String, String>>,
) -> bool {
  let Some(labels) = labels else {
    return false;
  };
  match (
    labels.get(LABEL_INCARNATION),
    labels.get(LABEL_SPEC),
    labels.get(LABEL_OPERATION),
  ) {
    (None, None, None) => true,
    (Some(current_incarnation), Some(current_spec), Some(operation)) => {
      let (Ok(spec), Ok(operation)) = (current_spec.parse(), operation.parse())
      else {
        return false;
      };
      current_incarnation.parse::<uuid::Uuid>() == Ok(incarnation)
        && *specs.entry(operation).or_insert(spec) == spec
    }
    _ => false,
  }
}

pub(crate) async fn listed_cargo_ids(
  key: &str,
  state: &SystemState,
) -> IoResult<Option<HashSet<String>>> {
  let containers = state
    .inner
    .docker_api
    .list_containers(Some(ListContainersOptions {
      all: true,
      filters: Some(HashMap::from([(
        "label".into(),
        vec![format!("{LABEL_CARGO_KEY}={key}")],
      )])),
      ..Default::default()
    }))
    .await
    .map_err(|err| err.map_err_context(|| "Cargo inventory"))?;
  Ok(
    containers
      .into_iter()
      .map(|container| container.id.filter(|id| !id.is_empty()))
      .collect(),
  )
}

// Deleting a Process clears its attachment. An empty attachment alone is not
// evidence of removal. Refuse to select or adopt any unaccounted-for runtime,
// including an uncommitted candidate, by name or by label.
async fn confirm_missing(
  key: &str,
  mapped: &HashSet<&str>,
  slots: &[(CargoReplicaDb, CargoReplicaProcessDb)],
  state: &SystemState,
) -> IoResult<bool> {
  let Some(listed) = listed_cargo_ids(key, state).await? else {
    return Ok(false);
  };
  // The list must account for every required local attachment except
  // confirmed 404s, including siblings whose inspection failed.
  Ok(
    listed.iter().all(|id| mapped.contains(id.as_str()))
      && slots
        .iter()
        .filter(|(_, slot)| {
          requires_steady_state_readiness(slot.role, slot.essential)
        })
        .filter_map(|(_, slot)| slot.process_key.as_deref())
        .filter(|id| mapped.contains(id))
        .all(|id| listed.contains(id)),
  )
}

fn serving_replicas(
  cargo: &Cargo,
  slots: &[(CargoReplicaDb, CargoReplicaProcessDb)],
) -> Option<HashSet<uuid::Uuid>> {
  let mut replicas = HashSet::new();
  for (ordinal, group) in slots.chunk_by(|a, b| a.0.key == b.0.key).enumerate()
  {
    let replica = &group[0].0;
    if replica.node_name.as_deref().is_none_or(str::is_empty)
      || usize::try_from(replica.ordinal) != Ok(ordinal)
      || !required_candidate_topology_complete(
        cargo,
        group.iter().map(|(_, slot)| {
          (slot.role, slot.container_name.as_str(), slot.essential)
        }),
      )
    {
      return None;
    }
    replicas.insert(replica.key);
  }
  (!replicas.is_empty() && replicas.len() == cargo.spec.replicas)
    .then_some(replicas)
}

/// A durable slot ID is necessary but a candidate may still occupy it
/// during an interrupted promotion. Check the current name and creation
/// identity before using the fresh observation.
fn serving_process(
  mut process: Process,
  runtime: Option<ContainerInspectResponse>,
  incarnation: uuid::Uuid,
  creation_specs: &mut HashMap<uuid::Uuid, uuid::Uuid>,
) -> Option<Process> {
  if let Some(runtime) = runtime {
    if !super::recovery::observed_identity_matches(
      runtime
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref()),
      process
        .data
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref()),
    ) {
      return None;
    }
    process.data = runtime;
  }
  let runtime = &process.data;
  let name = runtime
    .name
    .as_deref()
    .map(|name| name.trim_start_matches('/'))
    .filter(|name| !name.is_empty())?;
  let labels = runtime.config.as_ref()?.labels.as_ref()?;
  if runtime.id.as_ref() != Some(&process.key)
    || is_rollout_process_name(name)
    || labels.get(LABEL_KIND).map(String::as_str) != Some("cargo")
    || labels.get(LABEL_CARGO_KEY) != Some(&process.kind_key)
    || !record_creation(creation_specs, incarnation, Some(labels))
  {
    return None;
  }
  process.name = name.to_owned();
  Some(process)
}

impl CargoReadinessTrigger<'_> {
  /// Only events carry work across a failed lookup. An ordinary scan
  /// already gets another chance on the existing inventory cadence.
  fn into_events(self) -> Option<DeferredCargoEvents> {
    let mut events = DeferredCargoEvents::default();
    match self {
      Self::Scan | Self::Retry => return None,
      Self::Destroy => events.requires_scan = true,
      Self::Container(id) => {
        events.ids.insert(id.to_owned());
      }
      Self::Deferred(batch) => return Some(batch),
    }
    Some(events)
  }

  fn merge(self, mut prior: DeferredCargoEvents) -> Self {
    match self {
      Self::Retry => {}
      // An inventory mismatch needs its own check even if every ID is stale.
      Self::Scan | Self::Destroy => prior.requires_scan = true,
      Self::Container(id) => {
        prior.ids.insert(id.to_owned());
      }
      Self::Deferred(events) => {
        prior.ids.extend(events.ids);
        prior.requires_scan |= events.requires_scan;
      }
    }
    Self::Deferred(prior)
  }

  fn needs_scan_retry(&self) -> bool {
    match self {
      Self::Destroy => true,
      Self::Deferred(events) => events.requires_scan,
      _ => false,
    }
  }
}

fn readiness_timeout(_: tokio::time::error::Elapsed) -> IoError {
  IoError::interrupted("Cargo readiness", "Runtime observation timed out")
}

impl PendingCargoLookup {
  fn retain(self, key: &str, state: &SystemState) {
    if self.operation.is_some() || self.cargo.is_some() || self.slots.is_some()
    {
      state
        .inner
        .pending_observations
        .cargo_lookups()
        .insert(key.to_owned(), self);
    }
  }
}

fn retain_trigger(
  key: &str,
  trigger: Option<PendingCargoEvent>,
  state: &SystemState,
) {
  if let Some(event) = trigger {
    state
      .inner
      .pending_observations
      .cargo_events()
      .insert(key.to_owned(), event.into());
  }
}

/// Called under the Cargo lifecycle guard. A confirmed local failure disproves
/// readiness even when a sibling is assigned elsewhere. Only a mapped event
/// can use that sibling's persisted health to establish readiness.
async fn observe_readiness(
  cargo: &Cargo,
  version: CargoReadinessVersion,
  slots: Vec<(CargoReplicaDb, CargoReplicaProcessDb)>,
  source: CargoReadinessTrigger<'_>,
  retry: &mut Option<PendingCargoEvent>,
  deadline: Instant,
  state: &SystemState,
) -> IoResult<Option<CargoReadinessObservation>> {
  let key = &cargo.spec.cargo_key;
  let defer = |reason: &str| {
    log::debug!(
      "Cargo {key} readiness deferred (actual={}, health={}): {reason}",
      cargo.status.actual,
      cargo.status.health
    );
    Ok(None)
  };
  // A retry is only a request to check this exact lifecycle decision.
  // Never reuse an earlier observation of readiness.
  let pending = state
    .inner
    .pending_observations
    .cargo_events()
    .get(key)
    .filter(|event| event.version == version)
    .cloned();
  let local = state.inner.config.hostname.as_str();
  let local_attachments = slots
    .iter()
    .filter(|(replica, slot)| {
      replica.node_name.as_deref() == Some(local)
        && requires_steady_state_readiness(slot.role, slot.essential)
    })
    .filter_map(|(_, slot)| slot.process_key.as_deref());
  let is_mapped = |id: &str| local_attachments.clone().any(|key| key == id);
  // Only current assignments can qualify an event after a lifecycle wait.
  // A queued destroy still needs a full scan even if every ID went stale.
  let trigger = match &source {
    CargoReadinessTrigger::Retry => {
      return defer("no saved event matches this lifecycle decision");
    }
    CargoReadinessTrigger::Scan | CargoReadinessTrigger::Destroy => None,
    CargoReadinessTrigger::Container(id) => {
      if !is_mapped(id) {
        return defer("trigger is not a required local attachment");
      }
      Some(*id)
    }
    CargoReadinessTrigger::Deferred(events) => {
      let id = local_attachments
        .clone()
        .find(|id| events.ids.contains(*id));
      if id.is_none() && !events.requires_scan {
        return defer("no queued event is a required local attachment");
      }
      id
    }
  };
  if let Some(id) = trigger
    && (cargo.status.actual != ObjPsStatusKind::Start
      || cargo.status.health != ObjPsHealthStatusKind::Healthy)
  {
    *retry = Some(PendingCargoEvent {
      id: id.to_owned(),
      version,
    });
  }
  let Some(replicas) = serving_replicas(cargo, &slots) else {
    retain_trigger(key, retry.take(), state);
    return defer("incomplete serving topology");
  };
  let mapped_event =
    trigger.is_some() || pending.is_some_and(|event| is_mapped(&event.id));
  let mapped = slots
    .iter()
    .filter_map(|(_, slot)| slot.process_key.as_deref())
    .collect::<HashSet<_>>();
  let mut instances =
    ProcessDb::runtime_observations(key, &state.inner.pool).await?;
  let unaccounted = instances.iter().any(|process| {
    process.kind == ProcessKind::Cargo && !mapped.contains(process.key.as_str())
  });
  instances.retain(|process| mapped.contains(process.key.as_str()));
  // Only an immediate event can take the duplicate shortcut. A deferred
  // batch can include a sibling change during a lifecycle commit.
  if let CargoReadinessTrigger::Container(id) = source {
    let ready = all_desired_replicas_ready(cargo, &replicas, &instances);
    if (ready
      && cargo.status.actual == ObjPsStatusKind::Start
      && cargo.status.health == ObjPsHealthStatusKind::Healthy)
      || (!ready
        && cargo.status.actual == ObjPsStatusKind::Fail
        && cargo.status.health == ObjPsHealthStatusKind::Unhealthy
        // A missing health sample can also make the cached set unready.
        // Skip a failed duplicate only if the trigger is itself unready.
        && instances.iter().any(|process| {
          process.key == id && observed_readiness(&process.data) == Some(false)
        }))
    {
      // A repeated start can precede a missed healthy event.
      if !ready {
        retain_trigger(key, retry.take(), state);
      }
      return Ok(None);
    }
  }
  let mut instances = instances
    .into_iter()
    .map(|process| (process.key.clone(), process))
    .collect::<HashMap<_, _>>();
  let mut observed = Vec::new();
  let mut creation_specs = HashMap::new();
  let mut local_ids = mapped;
  let mut detached = false;
  let mut unconfirmed = false;
  let mut inspection_error = None;
  let mut local_failure = false;
  // Only local attachments belong in the Docker list check. Look for
  // gaps and a suspected failure without reordering the slots checked
  // by the status transaction.
  let mut first = None;
  for (index, (replica, slot)) in slots.iter().enumerate() {
    if replica.node_name.as_deref() != Some(local) {
      if let Some(id) = &slot.process_key {
        local_ids.remove(id.as_str());
      }
      continue;
    }
    if !requires_steady_state_readiness(slot.role, slot.essential) {
      continue;
    }
    let Some(id) = &slot.process_key else {
      detached = true;
      continue;
    };
    if first.is_none()
      && instances
        .get(id)
        .is_some_and(|p| observed_readiness(&p.data) == Some(false))
    {
      first = Some((index, id));
    }
  }
  // A fast list can prove removal without a second sibling inspection.
  // If an exit is also suspected, let neither request consume the entire
  // deadline. Keep the same list in flight while checking the exit.
  let mut first_result = None;
  if detached && !unaccounted {
    let confirmation = async {
      let mut list = pin!(confirm_missing(key, &local_ids, &slots, state));
      let Some((_, id)) = first else {
        return list.await;
      };
      let remaining = deadline.saturating_duration_since(Instant::now());
      if let Ok(result) = timeout(remaining / 2, &mut list).await {
        return result;
      }
      let inspect = pin!(state.inner.docker_api.inspect_container(id, None));
      match select(list, inspect).await {
        Either::Left((removed, inspect)) => {
          if !matches!(removed, Ok(true)) {
            first_result = Some(inspect.await);
          }
          removed
        }
        Either::Right((result, list)) => {
          // A suspected exit still needs every serving identity check below.
          let failed = result
            .as_ref()
            .is_ok_and(|runtime| observed_readiness(runtime) == Some(false));
          first_result = Some(result);
          if failed { Ok(false) } else { list.await }
        }
      }
    };
    match confirmation.await {
      Ok(true) => {
        return Ok(Some(CargoReadinessObservation {
          slots,
          creation_specs,
          ready: false,
        }));
      }
      Ok(false) => {}
      Err(error) => inspection_error = Some(error),
    }
  }
  let mut not_found = false;
  let (before, rest) = slots.split_at(first.map_or(0, |(index, _)| index));
  for (replica, slot) in rest.iter().chain(before) {
    let is_local = replica.node_name.as_deref() == Some(local);
    if !requires_steady_state_readiness(slot.role, slot.essential) {
      continue;
    }
    // Inventory cannot verify another node. An event also needs a mapped
    // sibling to use its stored observation. Neither gap masks a local loss.
    if !is_local && (!mapped_event || slot.process_key.is_none()) {
      unconfirmed = true;
      continue;
    }
    let Some(id) = &slot.process_key else {
      continue;
    };
    let Some(process) = instances.remove(id) else {
      return defer("mapped Process is missing");
    };
    if process.kind != ProcessKind::Cargo
      || Some(&process.node_name) != replica.node_name.as_ref()
    {
      return defer("Process kind or node conflicts with assignment");
    }
    let runtime = if is_local {
      let result = match first_result.take() {
        Some(inspection) => inspection,
        None => state.inner.docker_api.inspect_container(id, None).await,
      };
      match result {
        Ok(runtime) => Some(runtime),
        Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 404,
          ..
        }) => {
          local_ids.remove(id.as_str());
          not_found = true;
          continue;
        }
        Err(error) => {
          // A different required slot may still prove a local failure.
          inspection_error.get_or_insert_with(|| {
            *error.map_err_context(|| "Cargo readiness")
          });
          continue;
        }
      }
    } else {
      None
    };
    let Some(process) = serving_process(
      process,
      runtime,
      version.incarnation,
      &mut creation_specs,
    ) else {
      return defer("container identity is unconfirmed");
    };
    let Ok(identity) = process_identity(&process) else {
      return defer("invalid replica or slot labels");
    };
    if identity.replica_key != replica.key
      || identity.ordinal != replica.ordinal
      || identity.container_name != slot.container_name
      || identity.role != slot.role
      || identity.essential != slot.essential
    {
      return defer("replica or slot labels do not match");
    }
    match observed_readiness(&process.data) {
      None => unconfirmed = true,
      Some(false) if is_local => {
        // This serving slot alone disproves readiness. Do not lose that
        // proof to the deadline while waiting on another Docker request.
        // The transaction still checks its generation and the full mapping.
        local_failure = true;
        break;
      }
      _ => {}
    }
    observed.push(process);
  }
  // A new 404 changes which IDs the list must account for.
  if !local_failure && not_found && !unaccounted {
    local_failure = confirm_missing(key, &local_ids, &slots, state).await?;
  }
  if !local_failure {
    if let Some(error) = inspection_error {
      return Err(error);
    }
    if detached || not_found {
      retain_trigger(key, retry.take(), state);
      return defer("unaccounted container or incomplete removal evidence");
    }
    if unconfirmed {
      retain_trigger(key, retry.take(), state);
      return defer("required container or sibling readiness is unconfirmed");
    }
  }
  let ready =
    !local_failure && all_desired_replicas_ready(cargo, &replicas, &observed);
  Ok(Some(CargoReadinessObservation {
    slots,
    creation_specs,
    ready,
  }))
}

pub(crate) fn reconciliation_owns_cargo_health(
  actual: &str,
  prev_actual: &str,
) -> bool {
  pending_phase(actual) || (actual == "fail" && prev_actual == "updating")
}

fn successful_cargo_readiness_actions(
  actual_changed: bool,
  health_changed: bool,
) -> Vec<NativeEventAction> {
  let mut actions = Vec::new();
  if actual_changed {
    actions.push(NativeEventAction::Start);
  }
  if health_changed {
    actions.push(NativeEventAction::Healthy);
  }
  actions
}

/// A failed completion can release the local guard while the operation
/// is still pending. Recheck saved events once settlement releases it.
pub(crate) fn retry_pending_readiness(key: &str, state: &SystemState) {
  if !state
    .inner
    .pending_observations
    .cargo_lookups()
    .contains_key(key)
  {
    return;
  }
  // A competing observer or mutation leaves the work for the next scan.
  let Ok(guard) = super::lifecycle_lock(key).try_observe_owned() else {
    return;
  };
  // Reserve the one observer before spawning. A slow check must not delay
  // the operation receipt or the recovery worker's next Cargo.
  let state = state.clone();
  let key = key.to_owned();
  ntex::rt::spawn(async move {
    if let Err(error) = reduce_runtime_readiness(
      &key,
      CargoReadinessTrigger::Retry,
      "operation settlement",
      &state,
      guard,
    )
    .await
    {
      log::warn!("Cargo {key} readiness after settlement: {error}");
    }
  });
}

pub(crate) async fn reduce_runtime_readiness(
  kind_key: &str,
  source: CargoReadinessTrigger<'_>,
  trigger: &str,
  state: &SystemState,
  guard: CargoObservationGuard,
) -> IoResult<Option<bool>> {
  // A deferred batch can fail before even the operation is readable.
  // Resume from the last successful lookup, never from cached readiness.
  let pending = &state.inner.pending_observations;
  let mut saved = pending.cargo_lookups().remove(kind_key).unwrap_or_default();
  let source = match saved.operation.take() {
    Some(events) => source.merge(events),
    None => source,
  };
  let operation =
    match OperationDb::current("Cargo", kind_key, &state.inner.pool).await {
      Ok(value) => value,
      Err(error) => {
        saved.operation = source.into_events();
        saved.retain(kind_key, state);
        return Err(error);
      }
    };
  // A completed operation's coordinator need not own the serving slots.
  // The concrete assignment and operation pointer are checked separately.
  let unsettled = operation.as_ref().is_some_and(|op| op.outcome.is_none());
  let operation = operation.map(|operation| operation.key);
  let source = match saved.cargo.take() {
    Some((expected, events)) if expected == operation => source.merge(events),
    _ => source,
  };
  if unsettled {
    // The operation is now known, even if the original lookup failed.
    // Never let its events follow a different owner after this point.
    saved.cargo = source.into_events().map(|events| (operation, events));
    saved.slots = saved
      .slots
      .filter(|(version, _)| version.operation == operation);
    saved.retain(kind_key, state);
    log::debug!(
      "Cargo {kind_key} readiness deferred while an operation is pending"
    );
    return Ok(None);
  }
  let (live, spec, status) =
    match CargoDb::read_by_pk(kind_key, &state.inner.pool).await {
      Ok(current) => current,
      Err(error) if error.inner.kind() == std::io::ErrorKind::NotFound => {
        log::debug!("Cargo {kind_key} disappeared before the readiness check");
        return Ok(None);
      }
      Err(error) => {
        saved.cargo = source.into_events().map(|events| (operation, events));
        saved.retain(kind_key, state);
        return Err(error);
      }
    };
  if status.wanted != "start" {
    log::debug!(
      "ignore Cargo readiness trigger while wanted={}: key={kind_key} trigger={trigger}",
      status.wanted
    );
    return Ok(None);
  }
  if reconciliation_owns_cargo_health(&status.actual, &status.prev_actual) {
    // Cargo reconciliation performs a synchronous, per-replica readiness
    // gate and owns promotion or rollback. Docker events can be delivered out
    // of order, so they must not mutate aggregate state or delete/restore a
    // generation while reconciliation is in progress.
    log::debug!(
      "ignore Cargo readiness trigger during {}: key={kind_key} trigger={trigger}",
      status.actual
    );
    return Ok(None);
  }
  let incarnation = live.incarnation_key;
  let version = CargoReadinessVersion {
    incarnation,
    operation,
    spec: live.spec_key,
    updated_at: status.updated_at,
  };
  let source = match saved.slots.take() {
    Some((expected, events)) if expected == version => source.merge(events),
    _ => source,
  };
  let deadline = Instant::now() + Duration::from_secs(5);
  let lookup = async {
    let cargo = CargoDb::transform((live, spec, status))?;
    let slots =
      CargoReplicaDb::runtime_slots(kind_key, &state.inner.pool).await?;
    Ok((cargo, slots))
  };
  let (cargo, slots) = match timeout_at(deadline, lookup)
    .await
    .map_err(readiness_timeout)
    .flatten()
  {
    Ok(current) => current,
    Err(error) => {
      saved.slots = source.into_events().map(|events| (version, events));
      saved.retain(kind_key, state);
      return Err(error);
    }
  };
  // A destroy can leave a Process attached when cleanup fails. A later
  // inventory with no sample for that ID cannot infer a mismatch on its own.
  let retry_scan = source.needs_scan_retry();
  let mut retry = None;
  let proof = timeout_at(
    deadline,
    observe_readiness(
      &cargo, version, slots, source, &mut retry, deadline, state,
    ),
  )
  .await
  .map_err(readiness_timeout)
  .flatten();
  let retain = |trigger| {
    retain_trigger(kind_key, trigger, state);
    if retry_scan {
      let events = DeferredCargoEvents {
        requires_scan: true,
        ..Default::default()
      };
      pending
        .cargo_lookups()
        .entry(kind_key.to_owned())
        .or_default()
        .slots = Some((version, events));
    }
  };
  let Some(observed) = proof.inspect_err(|_| retain(retry.take()))? else {
    retain(None);
    return Ok(None);
  };
  let ready = observed.ready;
  let (actual, health) = observed.status();
  let actual_changed = cargo.status.actual != actual;
  let health_changed = cargo.status.health != health;
  if !actual_changed && !health_changed {
    // A mapped event can precede another slot's silent recovery.
    if !ready {
      retain_trigger(kind_key, retry.take(), state);
    }
    log::debug!("Cargo {kind_key} already matches the guarded readiness check");
    return Ok(None);
  }
  let actions = if ready {
    successful_cargo_readiness_actions(actual_changed, health_changed)
  } else {
    vec![NativeEventAction::Unhealthy]
  };
  let actor = cargo.clone().into();
  let events = actions
    .into_iter()
    .map(|action| state.normal_action_event(&actor, action))
    .collect();
  // The blocking worker must retain ownership if this future is cancelled.
  // The caller must also keep it until a failed trigger has been recorded,
  // so an older error cannot overwrite a later event's retry.
  let guard = std::sync::Arc::new(guard);
  let changed = CargoDb::observe_runtime_status(
    cargo,
    incarnation,
    operation,
    observed,
    events,
    guard.clone(),
    state,
  )
  .await
  .inspect_err(|_| retain(retry))?;
  if !changed {
    log::debug!(
      "Cargo {kind_key} readiness not written: ownership, status or serving slots no longer match"
    );
  }
  Ok(changed.then_some(ready))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_inventory_retry_preserves_only_the_saved_scan_requirement() {
    use CargoReadinessTrigger::{Container, Destroy, Retry, Scan};

    // A retry has no independent authority after its saved owner expires.
    assert!(Retry.into_events().is_none());
    assert!(!Scan.needs_scan_retry());
    assert!(Destroy.needs_scan_retry());
    let removal = Retry.merge(Destroy.into_events().unwrap());
    assert!(removal.needs_scan_retry());
    assert!(removal.into_events().unwrap().ids.is_empty());

    // An ID must still be attached. An independent inventory mismatch
    // needs a scan even if that ID is gone.
    let ids = || Container("old-id").into_events().unwrap();
    assert!(!Retry.merge(ids()).needs_scan_retry());
    assert!(Scan.merge(ids()).needs_scan_retry());
  }

  #[test]
  fn reconciliation_owns_in_progress_and_failed_update_events() {
    assert!(reconciliation_owns_cargo_health(
      &ObjPsStatusKind::Starting.to_string(),
      &ObjPsStatusKind::Create.to_string()
    ));
    assert!(reconciliation_owns_cargo_health(
      &ObjPsStatusKind::Updating.to_string(),
      &ObjPsStatusKind::Start.to_string()
    ));
    assert!(reconciliation_owns_cargo_health(
      &ObjPsStatusKind::Fail.to_string(),
      &ObjPsStatusKind::Updating.to_string()
    ));
    assert!(!reconciliation_owns_cargo_health(
      &ObjPsStatusKind::Start.to_string(),
      &ObjPsStatusKind::Updating.to_string()
    ));
    assert!(!reconciliation_owns_cargo_health(
      &ObjPsStatusKind::Fail.to_string(),
      &ObjPsStatusKind::Start.to_string()
    ));
  }

  #[test]
  fn repeated_successful_status_does_not_emit_duplicate_actions() {
    assert_eq!(
      successful_cargo_readiness_actions(true, true),
      vec![NativeEventAction::Start, NativeEventAction::Healthy]
    );
    assert!(successful_cargo_readiness_actions(false, false).is_empty());
  }

  #[test]
  fn cargo_observation_rejects_foreign_and_partial_runtime_identity() {
    fn cargo_observation_identity_matches(
      incarnation: uuid::Uuid,
      labels: Option<&HashMap<String, String>>,
    ) -> bool {
      record_creation(&mut HashMap::new(), incarnation, labels)
    }
    let incarnation = uuid::Uuid::new_v4();
    let spec = uuid::Uuid::new_v4();
    let mut labels = std::collections::HashMap::from([
      (LABEL_INCARNATION.into(), incarnation.to_string()),
      (LABEL_SPEC.into(), spec.to_string()),
      (LABEL_OPERATION.into(), uuid::Uuid::new_v4().to_string()),
    ]);
    assert!(cargo_observation_identity_matches(
      incarnation,
      Some(&labels)
    ));
    assert!(!cargo_observation_identity_matches(
      uuid::Uuid::new_v4(),
      Some(&labels)
    ));
    labels.insert(LABEL_SPEC.into(), uuid::Uuid::new_v4().to_string());
    assert!(
      cargo_observation_identity_matches(incarnation, Some(&labels)),
      "exact mapped slots can retain an earlier creation revision"
    );
    labels.remove(LABEL_OPERATION);
    assert!(!cargo_observation_identity_matches(
      incarnation,
      Some(&labels)
    ));
    labels.clear();
    assert!(cargo_observation_identity_matches(
      incarnation,
      Some(&labels)
    ));
    assert!(!cargo_observation_identity_matches(incarnation, None));
  }
}
