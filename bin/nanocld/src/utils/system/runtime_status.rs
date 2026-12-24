//! Compare a scan with current workload status. Only a potential change
//! requires fresh Docker evidence under the workload's lifecycle guard.
use std::time::Duration;

use bollard_next::models::ContainerInspectResponse;
use diesel::{
  dsl::{exists, not},
  prelude::*,
};
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::system::{EventKind, NativeEventAction, ObjPsStatusKind};

use super::{emit_process_sync, inspect_process};
use crate::{
  models::{
    CargoDb, CargoReadinessTrigger, ProcessDb, RuntimeInventory, SystemState,
    VmDb,
  },
  repositories::{generic::*, operation::run_query_owned},
  schema::{
    cargo_replica_processes, cargo_replicas, cargoes, nodes,
    object_process_statuses as status, operations, processes,
    resource_incarnations, vms,
  },
  utils::container::{cargo, process::observed_running, vm},
};

impl RuntimeInventory {
  /// The second value is true only when Docker confirmed absence and
  /// the same Process snapshot was successfully deleted.
  pub(super) async fn refresh(
    &mut self,
    process: ProcessDb,
    state: &SystemState,
  ) -> (Option<ContainerInspectResponse>, bool) {
    let (observed, changed) = self
      .inspect(
        &process.key,
        &process.kind,
        &process.kind_key,
        Some(&process),
        state,
      )
      .await;
    let removed = observed.is_none() && changed;
    if observed.is_some() && !changed && process.kind != "job" {
      self.unwritten.insert(process.key.clone(), process);
    }
    (observed, removed)
  }

  pub(super) async fn inspect(
    &mut self,
    id: &str,
    kind: &str,
    key: &str,
    snapshot: Option<&ProcessDb>,
    state: &SystemState,
  ) -> (Option<ContainerInspectResponse>, bool) {
    match inspect_process(id, kind, key, snapshot, state).await {
      Ok(Some((instance, changed))) => {
        self.changed |= changed;
        self.record(kind, key, id, &instance);
        (Some(instance), changed)
      }
      Ok(None) => {
        // A cleanup error must not turn a Docker 404 into an unavailable
        // inspection. The guarded VM check independently proves absence.
        let Some(row) = snapshot else {
          return (None, false);
        };
        let result = row.delete_observation_if_current(&state.inner.pool).await;
        (None, self.record_removal(id, result))
      }
      Err(error) => {
        log::warn!("Process inventory {id}: {error}");
        if kind == "vm" {
          // An auxiliary failure cannot erase a canonical observation.
          // The guarded check still verifies every auxiliary before writing.
          self.vm_running.entry(key.to_owned()).or_insert(None);
        }
        self.failure.get_or_insert(error);
        (None, false)
      }
    }
  }

  pub(super) fn record_removal(
    &mut self,
    id: &str,
    result: IoResult<bool>,
  ) -> bool {
    match result {
      Ok(removed) => {
        self.changed |= removed;
        removed
      }
      Err(error) => {
        log::warn!("Process inventory cleanup {id}: {error}");
        self.failure.get_or_insert(error);
        false
      }
    }
  }

  /// A Docker sample can match the pre-scan row after an event has written
  /// different data. Check those snapshots and rejected writes in one read.
  /// Only retry the same local assignment, never recreate a deleted row.
  async fn recheck_unwritten(&mut self, state: &SystemState) -> IoResult<()> {
    let snapshots = std::mem::take(&mut self.unwritten);
    if snapshots.is_empty() {
      return Ok(());
    }
    let changed = run_query_owned(&state.inner.pool, (), move |conn| {
      let rows = processes::table
        .filter(processes::key.eq_any(snapshots.keys()))
        .load_iter::<ProcessDb, diesel::connection::DefaultLoadingMode>(conn)
        .map_err(ProcessDb::map_err)?;
      let mut changed = Vec::new();
      for row in rows {
        let row = row.map_err(ProcessDb::map_err)?;
        if let Some(old) = snapshots.get(&row.key)
          && row.node_name == old.node_name
          && row.kind == old.kind
          && row.kind_key == old.kind_key
          && row.created_at == old.created_at
          && &row != old
        {
          changed.push(row);
        }
      }
      Ok(changed)
    })
    .await?;
    for row in changed {
      // Discard the first hint before retrying. A transient failure must
      // not leave the old readiness sample available to the reducer.
      if row.kind == "cargo" {
        self.cargo_ready.remove(&row.key);
      } else if row.kind == "vm" && row.name == format!("{}.v", row.kind_key) {
        self.vm_running.remove(&row.kind_key);
      }
      self
        .inspect(&row.key, &row.kind, &row.kind_key, Some(&row), state)
        .await;
    }
    Ok(())
  }

  pub(super) async fn finish(mut self, state: &SystemState) -> IoResult<()> {
    if let Err(error) = self.recheck_unwritten(state).await {
      self.failure.get_or_insert(error);
    }
    if let Err(error) = self.reconcile(state).await {
      self.failure.get_or_insert(error);
    }
    if let Err(error) = emit_process_sync(state, self.changed).await {
      self.failure.get_or_insert(error);
    }
    self.failure.map_or(Ok(()), Err)
  }

  fn record(
    &mut self,
    kind: &str,
    key: &str,
    id: &str,
    instance: &ContainerInspectResponse,
  ) {
    match kind {
      "cargo" => {
        if let Some(ready) = cargo::observed_readiness(instance) {
          self.cargo_ready.insert(id.to_owned(), ready);
        }
      }
      "vm" if instance.name.as_deref() == Some(&format!("/{key}.v")) => {
        self.vm_running.insert(
          key.to_owned(),
          instance.state.as_ref().and_then(observed_running),
        );
      }
      _ => {}
    }
  }

  /// Scan the assignments, not just changed Process rows. In particular,
  /// ON DELETE SET NULL can detach the last process before this scan starts.
  async fn reconcile(&mut self, state: &SystemState) -> IoResult<()> {
    let pending = &state.inner.pending_observations;
    let mut stale = pending.cargo_events().clone();
    let node = state.inner.config.hostname.clone();
    let (cargoes, vms) = run_query_owned(&state.inner.pool, (), move |conn| {
      let cargoes = cargo_replicas::table
        .inner_join(cargo_replica_processes::table)
        .inner_join(cargoes::table.inner_join(status::table))
        .filter(cargo_replicas::node_name.eq(&node))
        .filter(
          cargo_replica_processes::role.eq("sandbox").or(
            cargo_replica_processes::role
              .eq("app")
              .and(cargo_replica_processes::essential.eq(true)),
          ),
        )
        .filter(status::wanted.eq("start"))
        .filter(
          status::actual.eq_any(["start", "stop"]).or(
            status::actual
              .eq("fail")
              .and(status::prev_actual.ne("updating")),
          ),
        )
        .order(cargo_replicas::cargo_key)
        .select((
          cargo_replicas::cargo_key,
          status::actual,
          status::health,
          cargo_replica_processes::process_key,
        ))
        .load::<(String, String, String, Option<String>)>(conn)
        .map_err(CargoDb::map_err)?;
      // VMs predating operation tracking have no placement on the VM row.
      // Without a local runtime, only the sole registered node can infer
      // absence. Keep the node check independent of the number of VMs.
      let sole_node = not(exists(nodes::table.filter(nodes::name.ne(&node))));
      let vms = vms::table
        .inner_join(status::table)
        .inner_join(resource_incarnations::table)
        .left_join(
          operations::table.on(
            resource_incarnations::current_operation_key
              .eq(operations::key.nullable()),
          ),
        )
        .filter(
          resource_incarnations::current_operation_key.is_null().or(
            operations::node_name
              .eq(&node)
              .and(operations::outcome.is_not_null()),
          ),
        )
        .filter(
          status::wanted
            .eq("stop")
            .and(status::actual.eq("stopping"))
            .or(
              status::wanted
                .eq("start")
                .and(status::actual.eq_any(["start", "fail", "stop"])),
            ),
        )
        .select((
          vms::key,
          status::actual,
          resource_incarnations::current_operation_key
            .is_not_null()
            .or(sole_node),
        ))
        .load::<(String, String, bool)>(conn)
        .map_err(VmDb::map_err)?;
      Ok((cargoes, vms))
    })
    .await?;
    // Revalidate every known owner. If the first operation lookup failed,
    // only a request to check current evidence survived.
    let mut checks = pending
      .cargo_lookups()
      .keys()
      .map(|key| (key.clone(), CargoReadinessTrigger::Retry))
      .collect::<std::collections::BTreeMap<_, _>>();
    for slots in cargoes.chunk_by(|a, b| a.0 == b.0) {
      let (key, actual, health, _) = &slots[0];
      // Keep retries whose attachment is still eligible, even if inspection
      // failed. Only discard entries captured before reading assignments.
      if (actual != "start" || health != "healthy")
        && let Some(event) = stale.get(key)
        && slots.iter().any(|slot| slot.3.as_ref() == Some(&event.id))
      {
        stale.remove(key);
      }
      // Unknown evidence can block recovery, but cannot hide a local
      // failure. A detached slot also warrants a guarded absence check.
      let mut ready = Some(true);
      for (_, _, _, id) in slots {
        match id
          .as_ref()
          .map_or(Some(false), |id| self.cargo_ready.get(id).copied())
        {
          Some(false) => {
            ready = Some(false);
            break;
          }
          None => ready = None,
          Some(true) => {}
        }
      }
      let mismatch = match ready {
        Some(true) => actual != "start" || health != "healthy",
        // The query already excludes explicit stops via wanted = start.
        Some(false) => actual != "fail" || health != "unhealthy",
        None => false,
      };
      if mismatch {
        checks.insert(key.clone(), CargoReadinessTrigger::Scan);
      }
    }
    for (key, source) in checks {
      if let Err(error) = reconcile_cargo(&key, source, state).await {
        log::warn!("Cargo inventory {key}: {error}");
        self.failure.get_or_insert(error);
      }
    }
    pending.discard_stale(stale);
    for (key, actual, can_check_absence) in vms {
      let mismatch = match self.vm_running.get(&key) {
        Some(Some(true)) => matches!(actual.as_str(), "fail" | "stop"),
        Some(Some(false)) => matches!(actual.as_str(), "start" | "stopping"),
        Some(None) => false,
        // Missing row or 404: resolve the canonical runtime under the guard.
        None => can_check_absence,
      };
      if mismatch && let Err(error) = reconcile_vm(&key, state).await {
        log::warn!("VM inventory {key}: {error}");
        self.failure.get_or_insert(error);
      }
    }
    Ok(())
  }
}

async fn reconcile_cargo(
  key: &str,
  source: CargoReadinessTrigger<'_>,
  state: &SystemState,
) -> IoResult<()> {
  let Ok(guard) = cargo::lifecycle_lock(key).try_observe_owned() else {
    log::debug!(
      "Cargo inventory {key} deferred while the lifecycle lock is busy"
    );
    return Ok(());
  };
  cargo::reduce_runtime_readiness(key, source, "inventory", state, guard)
    .await?;
  Ok(())
}

/// An ordinary stop has a local owner but no pending operation for recovery.
/// Reuse recovery's read-only proof, never its operation completion path.
async fn reconcile_vm(key: &str, state: &SystemState) -> IoResult<()> {
  let Some(guard) = vm::lifecycle_lock(key).try_observe_owned() else {
    log::debug!("VM inventory {key} deferred while the lifecycle lock is busy");
    return Ok(());
  };
  let Some(target) = guard.target(state).await? else {
    log::debug!("VM inventory {key} has no eligible local lifecycle target");
    return Ok(());
  };
  let vm = &target.vm;
  use ObjPsStatusKind::{Fail, Start, Stop, Stopping};
  let (observed, metadata, identity) = tokio::time::timeout(
    Duration::from_secs(5),
    vm::recovery::observe_with_identity(vm, state),
  )
  .await
  .map_err(|_| {
    IoError::interrupted("VM inventory", "Runtime observation timed out")
  })??;
  let (actual, action) = match (&vm.status.wanted, &vm.status.actual, observed)
  {
    (Stop, Stopping, Stop) => (Stop, NativeEventAction::Stop),
    (Start, Start, Stop) => (Fail, NativeEventAction::Die),
    (Start, Fail | Stop, Start)
      if metadata["AcceptedGenerationObserved"] == true =>
    {
      (Start, NativeEventAction::Start)
    }
    (wanted, actual, observed) => {
      log::debug!(
        "VM inventory {key} deferred (wanted={wanted}, actual={actual}, observed={observed}, accepted generation={})",
        metadata["AcceptedGenerationObserved"]
      );
      return Ok(());
    }
  };
  let actor = vm.clone().into();
  let event = if action == NativeEventAction::Die {
    state.action_event(
      &actor,
      action,
      EventKind::Error,
      "state_sync",
      Some(format!(
        "VM {key} stopped unexpectedly during runtime observation"
      )),
      Some(metadata),
    )
  } else {
    state.normal_action_event(&actor, action)
  };
  let changed = VmDb::observe_runtime_status(
    target,
    actual,
    identity,
    vec![event],
    guard,
    state,
  )
  .await?;
  if !changed {
    log::debug!(
      "VM inventory {key} not written: ownership, status or canonical runtime no longer match"
    );
  }
  Ok(())
}
