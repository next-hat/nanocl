use super::{
  LABEL_SPEC, is_rollout_process_name, lifecycle::validate_assigned_target,
  process_identity, recovery::observed_identity_matches,
};
use crate::{
  models::{
    CargoDb, CargoReplicaDb, CargoReplicaProcessDb, CargoReplicaProcessRole,
    CreationSpecs, ResizeTarget, SystemState,
  },
  utils::container::resize::{self, conflict},
};
use nanocl_error::io::IoResult;
use nanocl_stubs::{
  cargo::Cargo,
  process::Process,
  resize::{ContainerLimits, ContainerResizeOptions},
  system::ObjPsStatusKind,
};
use std::collections::HashSet;

/// A resize never rewrites the Docker creation labels. Only the exact IDs
/// carried through a committed resize may use a previous creation revision.
pub(super) fn creation_spec(
  process: &Process,
  current: uuid::Uuid,
  carried: &CreationSpecs,
) -> uuid::Uuid {
  carried.get(&process.key).copied().unwrap_or(current)
}

// Identical Statefiles check the saved revision and the local part of
// the runtime. Never silently narrow a write to a subset of replicas.
fn include_replica(
  node: Option<&str>,
  local: &str,
  verify_only: bool,
  inspect_live: bool,
) -> IoResult<bool> {
  if !inspect_live || node == Some(local) {
    return Ok(true);
  }
  if verify_only {
    return Ok(false);
  }
  Err(conflict(
    "Resize requires all Cargo replicas to be assigned locally",
  ))
}

fn check_replica_assignments(
  replicas: &[CargoReplicaDb],
  expected: usize,
  status: &ObjPsStatusKind,
) -> IoResult<()> {
  if *status != ObjPsStatusKind::Start {
    return Ok(());
  }
  // Remote replicas may be skipped during verification, but an absent
  // assignment does not establish that the replica belongs to another node.
  if replicas.is_empty()
    || replicas.len() != expected
    || replicas.iter().enumerate().any(|(i, replica)| {
      usize::try_from(replica.ordinal) != Ok(i)
        || replica.node_name.as_deref().is_none_or(str::is_empty)
    })
  {
    return Err(conflict("Incomplete running Cargo replica assignments"));
  }
  Ok(())
}

pub(crate) async fn targets(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  slots: &[(CargoReplicaDb, CargoReplicaProcessDb)],
  status: &ObjPsStatusKind,
  options: &ContainerResizeOptions,
  limits: &[ContainerLimits],
  state: &SystemState,
) -> IoResult<(Vec<ResizeTarget>, CreationSpecs)> {
  let pool = &state.inner.pool;
  let previous =
    CargoDb::resized_creations(incarnation, cargo.spec.key, pool).await?;
  let replicas =
    CargoReplicaDb::list_by_cargo(&cargo.spec.cargo_key, pool).await?;
  // Even an init-only edit carries forward the running generation's IDs.
  check_replica_assignments(&replicas, cargo.spec.replicas, status)?;
  let running = *status == ObjPsStatusKind::Start;
  let inactive =
    matches!(status, ObjPsStatusKind::Stop | ObjPsStatusKind::Create);
  let selected_apps = options
    .containers
    .iter()
    .take(cargo.spec.containers.len())
    .filter(|c| !c.is_empty())
    .count();
  let inspect_live = !inactive && selected_apps > 0;
  let mut included = HashSet::new();
  for replica in &replicas {
    if include_replica(
      replica.node_name.as_deref(),
      &state.inner.config.hostname,
      options.verify_only,
      inspect_live,
    )? {
      included.insert(replica.key);
    }
  }
  let mut carried = CreationSpecs::new();
  let mut found = HashSet::new();
  let mut targets = Vec::new();
  for (replica, slot) in slots {
    if !replicas.contains(replica) || replica.key != slot.replica_key {
      return Err(conflict("Cargo replica assignment changed"));
    }
    if !included.contains(&replica.key) {
      continue;
    }
    let Some(id) = slot.process_key.as_deref() else {
      continue;
    };
    let node = replica
      .node_name
      .as_deref()
      .ok_or_else(|| conflict("Attached Cargo process has no assigned node"))?;
    let process =
      validate_assigned_target(cargo, incarnation, id, node, state).await?;
    let identity = process_identity(&process)?;
    let labels = process.data.config.as_ref().and_then(|c| c.labels.as_ref());
    let expected = creation_spec(&process, cargo.spec.key, &previous);
    if identity.replica_key != replica.key
      || identity.ordinal != replica.ordinal
      || identity.role != slot.role
      || identity.container_name != slot.container_name
      || identity.essential != slot.essential
      || is_rollout_process_name(&process.name)
      || process.data.id.as_deref() != Some(id)
      || labels
        .and_then(|l| l.get(LABEL_SPEC))
        .is_some_and(|s| s.parse() != Ok(expected))
      || carried.insert(id.to_owned(), expected).is_some()
    {
      return Err(conflict(
        "Cargo process does not match the current replica and revision",
      ));
    }
    if slot.role != CargoReplicaProcessRole::App {
      continue;
    }
    let i = cargo
      .spec
      .containers
      .iter()
      .position(|c| {
        c.name == slot.container_name && c.essential == slot.essential
      })
      .ok_or_else(|| conflict("Missing application declaration"))?;
    if options.containers[i].is_empty() || !inspect_live {
      continue;
    }
    if !found.insert((replica.key, i)) {
      return Err(conflict("Duplicate Cargo application slot"));
    }
    let runtime = resize::inspect(id, state).await?;
    if !observed_identity_matches(
      runtime.config.as_ref().and_then(|c| c.labels.as_ref()),
      labels,
    ) || runtime.name.as_deref().is_some_and(is_rollout_process_name)
    {
      return Err(conflict(
        "Docker ownership labels disagree with the Cargo mapping",
      ));
    }
    // A failed Cargo can have a stopped essential app and live sidecars.
    // Save the new limits for the stopped ID without starting it.
    if (!running || !slot.essential)
      && runtime.state.as_ref().is_some_and(|s| {
        s.running == Some(false)
          && s.restarting != Some(true)
          && s.paused != Some(true)
          && s.dead != Some(true)
      })
    {
      continue;
    }
    targets.push(resize::target(
      id,
      &runtime,
      &resize::selected(&options.containers[i], &limits[i])?,
      options.verify_only,
    )?);
  }
  if running && found.len() != included.len() * selected_apps {
    return Err(conflict(
      "Missing selected application on a running Cargo replica",
    ));
  }
  Ok((targets, carried))
}

/// Apply saved limits before reusing a retained container ID.
pub(super) async fn before_restart(
  cargo: &Cargo,
  process: &Process,
  carried: &CreationSpecs,
  state: &SystemState,
) -> IoResult<()> {
  if !carried.contains_key(&process.key) {
    return Ok(());
  }
  let identity = process_identity(process)?;
  let declarations = match identity.role {
    CargoReplicaProcessRole::App => &cargo.spec.containers,
    CargoReplicaProcessRole::Init => &cargo.spec.init_containers,
    CargoReplicaProcessRole::Sandbox => return Ok(()),
  };
  let container = declarations
    .iter()
    .find(|c| c.name == identity.container_name)
    .ok_or_else(|| conflict("Resized container missing from Cargo"))?;
  resize::before_start(&process.key, &container.container_config, state).await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn running_resize_requires_complete_assignments_even_for_verification() {
    let mut replica = CargoReplicaDb {
      key: uuid::Uuid::nil(),
      cargo_key: "global.web".into(),
      ordinal: 0,
      node_name: Some("remote".into()),
      created_at: Default::default(),
      updated_at: Default::default(),
    };
    let running = &ObjPsStatusKind::Start;
    assert!(check_replica_assignments(&[], 1, running).is_err());
    let check = |r: &CargoReplicaDb, count| {
      check_replica_assignments(std::slice::from_ref(r), count, running)
    };
    check(&replica, 1).unwrap();
    assert!(check(&replica, 2).is_err());
    replica.ordinal = 1;
    assert!(check(&replica, 1).is_err());
    replica.ordinal = 0;
    for node in [None, Some(String::new())] {
      replica.node_name = node;
      assert!(check(&replica, 1).is_err());
    }
    for offline in [ObjPsStatusKind::Stop, ObjPsStatusKind::Create] {
      check_replica_assignments(&[], 1, &offline).unwrap();
    }
  }

  #[test]
  fn container_resize_fences_live_writes_but_preserves_offline_assignments() {
    for verify in [false, true] {
      assert!(include_replica(Some("local"), "local", verify, true).unwrap());
      assert!(include_replica(Some("remote"), "local", verify, false).unwrap());
    }
    for node in [None, Some("remote")] {
      assert!(include_replica(node, "local", false, true).is_err());
      assert!(!include_replica(node, "local", true, true).unwrap());
    }
  }
}
