use super::{
  LABEL_SPEC, is_rollout_process_name, process_identity,
  recovery::observed_identity_matches, validate_target,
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

pub(crate) async fn targets(
  cargo: &Cargo,
  incarnation: uuid::Uuid,
  slots: &[(CargoReplicaDb, CargoReplicaProcessDb)],
  running: bool,
  options: &ContainerResizeOptions,
  limits: &[ContainerLimits],
  state: &SystemState,
) -> IoResult<(Vec<ResizeTarget>, CreationSpecs)> {
  let pool = &state.inner.pool;
  let previous =
    CargoDb::resized_creations(incarnation, cargo.spec.key, pool).await?;
  let replicas =
    CargoReplicaDb::list_by_cargo(&cargo.spec.cargo_key, pool).await?;
  if replicas
    .iter()
    .any(|r| r.node_name.as_deref() != Some(&state.inner.config.hostname))
    || (running
      && (replicas.is_empty() || replicas.len() != cargo.spec.replicas))
  {
    return Err(conflict(
      "Resize requires all Cargo replicas to be assigned locally",
    ));
  }
  let mut carried = CreationSpecs::new();
  let mut found = HashSet::new();
  let mut targets = Vec::new();
  for (replica, slot) in slots {
    if !replicas.contains(replica) || replica.key != slot.replica_key {
      return Err(conflict("Cargo replica assignment changed"));
    }
    let Some(id) = slot.process_key.as_deref() else {
      continue;
    };
    let process = validate_target(cargo, incarnation, id, state).await?;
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
    if options.containers[i].is_empty() || !running {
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
    if !slot.essential
      && runtime
        .state
        .as_ref()
        .is_some_and(|s| s.running == Some(false) && s.restarting != Some(true))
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
  if running
    && found.len()
      != replicas.len()
        * options
          .containers
          .iter()
          .take(cargo.spec.containers.len())
          .filter(|c| !c.is_empty())
          .count()
  {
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
