use std::{
  collections::{HashMap, HashSet},
  hash::{DefaultHasher, Hash, Hasher},
  time::{Duration, Instant},
};

use bollard_next::models::{
  ContainerInspectResponse, ContainerStateStatusEnum,
};
use bollard_next::query_parameters::{
  InspectContainerOptions, ListContainersOptions, RemoveContainerOptions,
  RenameContainerOptions, StartContainerOptions, StopContainerOptions,
};
use futures::future::try_join_all;
use nanocld_client::{ConnectOpts, NanocldClient};

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_stubs::{
  cargo::Cargo,
  cargo_spec::{CargoNetworkMode, Config as DockerConfig, ContainerSpec},
  generic::{GenericClause, GenericFilter, ImagePullPolicy},
  node::{CargoReplicaTask, DeleteNodeCargoOperationParams},
  process::{Process, ProcessKind},
  system::{NativeEventAction, ObjPsHealthStatusKind, ObjPsStatusKind},
};

use crate::{
  models::{
    CargoCandidateFailure, CargoDb, CargoPreviousRuntime, CargoReplicaDb,
    CargoReplicaProcessDb, CargoReplicaProcessRole, CargoRuntimeContext,
    CargoRuntimeError, CompileDeclaredOpts, EnsureExistingSlotOpts,
    NewCargoReplicaProcessDb, NodeDb, ObjPsStatusDb, ObjPsStatusUpdate,
    ProcessDb, ProcessUpdateDb, ResolvedSecrets, RuntimeError, SystemState,
  },
  repositories::generic::*,
  utils,
};

use super::{
  cargo_compiler::{
    CargoContainerRole, CargoRuntimeMetadata, ContainerCompileInput,
    LABEL_REPLICA, SandboxCompileInput, compile_container, compile_sandbox,
  },
  network::DEFAULT_NETWORK,
};

mod identity;
mod init;
mod lifecycle;
mod observation;
mod readiness;
pub(crate) mod recovery;
mod replacement;
pub(crate) mod resize;
mod restart;
#[cfg(test)]
pub(crate) mod rollback_fault;
mod secrets;

pub(crate) use lifecycle::{
  ensure_current, lifecycle_lock, observe, process_action,
  runtime_is_unchanged, stop, validate_target,
};
pub(crate) const LABEL_INCARNATION: &str = "io.nanocl.cargo.incarnation";
pub(crate) const LABEL_SPEC: &str = "io.nanocl.cargo.spec";
pub(crate) const LABEL_OPERATION: &str = "io.nanocl.cargo.operation";

pub(crate) use identity::{
  is_candidate_process_name, is_retained_process_name, is_rollout_process_name,
};
use identity::{
  process_identity, replica_ordinal, validate_observed_identities,
};
use init::{create_candidate_containers, reconcile_containers};
#[cfg(test)]
pub(crate) use init::{fail_next_init_wait, pause_next_init_start};

pub(crate) use observation::{
  listed_cargo_ids, reconciliation_owns_cargo_health, reduce_runtime_readiness,
  retry_pending_readiness,
};
pub use readiness::has_container_healthcheck;
pub(crate) use readiness::{
  all_desired_replicas_ready, observed_readiness, promotion_actions,
};
use readiness::{
  container_is_paused, healthcheck_enabled, observed_container_ready,
  required_candidate_topology_complete, required_slots_ready,
  requires_steady_state_readiness, running_for_readiness,
};
#[cfg(test)]
pub(crate) use replacement::stop_fault::forget_next_init_stop;
use replacement::{
  confirm_init_stopped, requires_removal_before_replacement,
  requires_stop_before_replacement, validate_local_fixed_port_ownership,
};
use restart::{CargoRestartPlan, plan_cargo_restart};

const SANDBOX_LOGICAL_NAME: &str = "_sandbox";
const DEFAULT_SANDBOX_IMAGE: &str = "registry.k8s.io/pause:3.10";
const CARGO_PROCESS_SUFFIX: &str = ".c";
const PROCESS_CONTAINER_NAME_MAX_LEN: usize = 32;
const READY_TIMEOUT: Duration = Duration::from_secs(300);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(500);
const ROUTE_HANDOFF_GRACE: Duration = Duration::from_secs(4);
const RUNTIME_DELETION_ORDER: [CargoReplicaProcessRole; 3] = [
  CargoReplicaProcessRole::App,
  CargoReplicaProcessRole::Init,
  CargoReplicaProcessRole::Sandbox,
];

#[derive(Clone, Debug)]
struct RuntimeSlot {
  mapping: CargoReplicaProcessDb,
  process: Process,
  role: CargoReplicaProcessRole,
  container_name: String,
  essential: bool,
}

struct ReplicaRuntime {
  slots: Vec<RuntimeSlot>,
}

struct PreparedReplicaUpdate {
  task: CargoReplicaTask,
  old: Vec<RuntimeSlot>,
  previous: CargoPreviousRuntime,
  candidate: ReplicaRuntime,
  stop_first: bool,
}

fn sandbox_image() -> String {
  std::env::var("NANOCL_CARGO_SANDBOX_IMAGE")
    .ok()
    .filter(|image| !image.trim().is_empty())
    .unwrap_or_else(|| DEFAULT_SANDBOX_IMAGE.to_owned())
}

fn cargo_network_mode(cargo: &Cargo) -> &str {
  cargo
    .spec
    .network_mode
    .as_ref()
    .map_or(DEFAULT_NETWORK, CargoNetworkMode::as_str)
}

pub(super) fn needs_sandbox(cargo: &Cargo) -> bool {
  cargo.spec.containers.len() > 1 && cargo_network_mode(cargo) != "host"
}

fn runtime_metadata<'a>(
  cargo: &'a Cargo,
  replica_id: &'a str,
  ordinal: u32,
  state: &'a SystemState,
) -> CargoRuntimeMetadata<'a> {
  CargoRuntimeMetadata {
    cargo_key: &cargo.spec.cargo_key,
    namespace: &cargo.namespace_name,
    replica_id,
    replica_ordinal: ordinal,
    node_name: &state.inner.config.hostname,
    node_address: &state.inner.config.gateway,
  }
}

fn effective_secret_refs(
  cargo: &Cargo,
  container: &ContainerSpec,
) -> Vec<String> {
  let mut seen = HashSet::new();
  cargo
    .spec
    .secrets
    .iter()
    .chain(&container.secrets)
    .filter(|secret| seen.insert((*secret).clone()))
    .cloned()
    .collect()
}

fn runtime_path_component(value: &str) -> String {
  let mut hasher = DefaultHasher::new();
  value.hash(&mut hasher);
  format!("{:016x}", hasher.finish())
}

fn overlay_environment(base: Vec<String>, overlay: Vec<String>) -> Vec<String> {
  let mut values = Vec::new();
  let mut positions = HashMap::<String, usize>::new();
  for value in base.into_iter().chain(overlay) {
    let name = value
      .split_once('=')
      .map_or(value.as_str(), |(name, _)| name)
      .to_owned();
    if let Some(position) = positions.get(&name).copied() {
      values[position] = value;
    } else {
      positions.insert(name, values.len());
      values.push(value);
    }
  }
  values
}

async fn validated_secrets(
  cargo: &Cargo,
  declared: &ContainerSpec,
  state: &SystemState,
) -> IoResult<ResolvedSecrets> {
  let secrets = Some(effective_secret_refs(cargo, declared));
  let resolved = utils::secret::resolve_secrets(&secrets, state).await?;
  if let Some(variable) = resolved.env.iter().find_map(|value| {
    let variable = value.split_once('=').map_or(value.as_str(), |item| item.0);
    variable.starts_with("NANOCL_").then_some(variable)
  }) {
    return Err(IoError::invalid_data(
      "CargoSecrets",
      &format!(
        "Cargo {} container {:?} secret defines reserved environment variable {variable:?}",
        cargo.spec.cargo_key, declared.name
      ),
    ));
  }
  Ok(resolved)
}

async fn inject_secrets(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  declared: &ContainerSpec,
  role: CargoReplicaProcessRole,
  attempt_id: &str,
  mut config: DockerConfig,
  state: &SystemState,
) -> IoResult<DockerConfig> {
  let resolved = validated_secrets(cargo, declared, state).await?;
  config.env = Some(overlay_environment(
    resolved.env,
    config.env.take().unwrap_or_default(),
  ));

  let secret_key = format!(
    "{}-{}-{}-{}-{}",
    runtime_path_component(&cargo.spec.cargo_key),
    task.key,
    runtime_path_component(attempt_id),
    role,
    runtime_path_component(&declared.name)
  );
  let secret_dir = utils::secret::write_tls_secrets(
    &secret_key,
    &ProcessKind::Cargo,
    resolved.tls,
    state,
  )
  .await?;
  let mut host_config = config.host_config.take().unwrap_or_default();
  let mut binds = host_config.binds.take().unwrap_or_default();
  binds.push(format!("{secret_dir}{}", secrets::SECRET_BIND_SUFFIX));
  host_config.binds = Some(binds);
  config.host_config = Some(host_config);
  Ok(config)
}

async fn internal_gateway(
  cargo: &Cargo,
  state: &SystemState,
) -> IoResult<String> {
  super::generic::resolve_internal_gateway(cargo_network_mode(cargo), state)
    .await
}

async fn compile_declared(
  opts: CompileDeclaredOpts<'_>,
) -> IoResult<DockerConfig> {
  let CompileDeclaredOpts {
    cargo,
    task,
    declared,
    role,
    sandbox_id,
    attempt_id,
    gateway,
    state,
  } = opts;
  let config = compile_declared_base(
    cargo, task, declared, role, sandbox_id, gateway, state,
  )?;
  inject_secrets(cargo, task, declared, role, attempt_id, config, state).await
}

fn declared_container_position(
  cargo: &Cargo,
  declared: &ContainerSpec,
  role: CargoReplicaProcessRole,
) -> IoResult<usize> {
  let declarations = match role {
    CargoReplicaProcessRole::App => &cargo.spec.containers,
    CargoReplicaProcessRole::Init => &cargo.spec.init_containers,
    CargoReplicaProcessRole::Sandbox => {
      return Err(IoError::other(
        "CargoRuntime",
        "The internal sandbox has no user declaration position",
      ));
    }
  };
  declarations
    .iter()
    .position(|candidate| candidate.name == declared.name)
    .ok_or_else(|| {
      IoError::other(
        "CargoRuntime",
        &format!(
          "Cargo {} container {:?} is not present in its declared {role} collection",
          cargo.spec.cargo_key, declared.name
        ),
      )
    })
}

fn compile_declared_base(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  declared: &ContainerSpec,
  role: CargoReplicaProcessRole,
  sandbox_id: Option<&str>,
  gateway: &str,
  state: &SystemState,
) -> IoResult<DockerConfig> {
  let replica_id = task.key.to_string();
  let ordinal = replica_ordinal(task)?;
  compile_declared_config(
    cargo,
    declared,
    role,
    sandbox_id,
    runtime_metadata(cargo, &replica_id, ordinal, state),
    gateway,
  )
}

fn compile_declared_config(
  cargo: &Cargo,
  declared: &ContainerSpec,
  role: CargoReplicaProcessRole,
  sandbox_id: Option<&str>,
  runtime: CargoRuntimeMetadata<'_>,
  gateway: &str,
) -> IoResult<DockerConfig> {
  let compiler_role = match role {
    CargoReplicaProcessRole::App => CargoContainerRole::Application,
    CargoReplicaProcessRole::Init => CargoContainerRole::Init,
    CargoReplicaProcessRole::Sandbox => {
      return Err(IoError::other(
        "CargoRuntime",
        "A declared container cannot use the sandbox role",
      ));
    }
  };
  let declaration_position =
    declared_container_position(cargo, declared, role)?;
  let application_owns_network =
    role == CargoReplicaProcessRole::App && sandbox_id.is_none();
  let compiled = compile_container(ContainerCompileInput {
    declared,
    declaration_position,
    cargo_network_mode: cargo.spec.network_mode.as_ref(),
    sandbox_id,
    cargo_port_bindings: application_owns_network
      .then_some(cargo.spec.port_bindings.as_ref())
      .flatten(),
    cargo_hostname: application_owns_network
      .then_some(cargo.spec.hostname.as_deref())
      .flatten(),
    cargo_dns: application_owns_network
      .then_some(cargo.spec.dns.as_deref())
      .flatten(),
    role: compiler_role,
    runtime,
    internal_gateway: Some(gateway),
  })?;
  Ok(compiled.config)
}

async fn compile_sandbox_config(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  gateway: &str,
  state: &SystemState,
) -> IoResult<Option<DockerConfig>> {
  let replica_id = task.key.to_string();
  let ordinal = replica_ordinal(task)?;
  let image = sandbox_image();
  compile_sandbox_config_base(
    cargo,
    &image,
    runtime_metadata(cargo, &replica_id, ordinal, state),
    gateway,
  )
}

fn compile_sandbox_config_base(
  cargo: &Cargo,
  image: &str,
  runtime: CargoRuntimeMetadata<'_>,
  gateway: &str,
) -> IoResult<Option<DockerConfig>> {
  if !needs_sandbox(cargo) {
    return Ok(None);
  }
  Ok(
    compile_sandbox(SandboxCompileInput {
      cargo_network_mode: cargo.spec.network_mode.as_ref(),
      port_bindings: cargo.spec.port_bindings.as_ref(),
      hostname: cargo.spec.hostname.as_deref(),
      dns: cargo.spec.dns.as_deref(),
      sandbox_image: image,
      runtime,
      internal_gateway: Some(gateway),
    })?
    .map(|compiled| compiled.config),
  )
}

async fn download_declared_images(
  cargo: &Cargo,
  state: &SystemState,
) -> IoResult<()> {
  for declared in cargo
    .spec
    .init_containers
    .iter()
    .chain(&cargo.spec.containers)
  {
    let image =
      declared.container_config.image.as_deref().ok_or_else(|| {
        IoError::invalid_data("CargoRuntime", "Missing image")
      })?;
    super::image::download(
      image,
      declared.image_pull_secret.clone(),
      declared.image_pull_policy.clone(),
      cargo,
      state,
    )
    .await?;
  }
  Ok(())
}

async fn preflight_replica(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  state: &SystemState,
) -> IoResult<()> {
  let mode = cargo_network_mode(cargo).to_owned();
  super::network::ensure_networks([mode], state).await?;
  let gateway = internal_gateway(cargo, state).await?;
  let sandbox = compile_sandbox_config(cargo, task, &gateway, state).await?;
  if sandbox.is_some() {
    let image = sandbox_image();
    super::image::download(
      &image,
      None,
      ImagePullPolicy::IfNotPresent,
      cargo,
      state,
    )
    .await?;
  }
  download_declared_images(cargo, state).await?;
  let placeholder = sandbox.as_ref().map(|_| "preflight-sandbox");
  for declared in &cargo.spec.init_containers {
    let _ = compile_declared_base(
      cargo,
      task,
      declared,
      CargoReplicaProcessRole::Init,
      None,
      &gateway,
      state,
    )?;
    validated_secrets(cargo, declared, state).await?;
  }
  for declared in &cargo.spec.containers {
    let _ = compile_declared_base(
      cargo,
      task,
      declared,
      CargoReplicaProcessRole::App,
      placeholder,
      &gateway,
      state,
    )?;
    validated_secrets(cargo, declared, state).await?;
  }
  Ok(())
}

// Keep logical names readable without allowing arbitrary declaration text into
// Docker names. This is separate from the hashes used for secret paths.
fn process_container_name(value: &str) -> String {
  let mut name = String::new();
  for character in value.chars() {
    if name.len() == PROCESS_CONTAINER_NAME_MAX_LEN {
      break;
    }
    if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
    {
      name.push(character);
    } else if !name.ends_with('-') {
      name.push('-');
    }
  }
  let name = name.trim_matches(['.', '_', '-']);
  if name.is_empty() {
    "container".to_owned()
  } else {
    name.to_owned()
  }
}

fn process_name(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  role: CargoReplicaProcessRole,
  logical_name: &str,
  pending: bool,
) -> String {
  let short_id = utils::key::generate_short_id(6);
  let lifecycle_suffix = if pending { ".candidate" } else { "" };
  let (logical_name, role_suffix) = match role {
    CargoReplicaProcessRole::Sandbox => ("sandbox".to_owned(), ""),
    CargoReplicaProcessRole::Init => {
      (process_container_name(logical_name), ".init")
    }
    CargoReplicaProcessRole::App => (process_container_name(logical_name), ""),
  };
  format!(
    "{}.{}-r{}-{logical_name}-{short_id}{role_suffix}{lifecycle_suffix}{CARGO_PROCESS_SUFFIX}",
    cargo.namespace_name, cargo.spec.name, task.ordinal
  )
}

fn with_lifecycle_suffix(name: &str, lifecycle: &str) -> String {
  let stem = name.strip_suffix(CARGO_PROCESS_SUFFIX).unwrap_or(name);
  format!("{stem}.{lifecycle}{CARGO_PROCESS_SUFFIX}")
}

fn without_candidate_suffix(name: &str) -> Option<String> {
  name
    .strip_suffix(".candidate.c")
    .map(|stem| format!("{stem}{CARGO_PROCESS_SUFFIX}"))
}

async fn ensure_mapping(
  task: &CargoReplicaTask,
  role: CargoReplicaProcessRole,
  container_name: &str,
  essential: bool,
  state: &CargoRuntimeContext,
) -> IoResult<CargoReplicaProcessDb> {
  let mappings =
    CargoReplicaProcessDb::list_by_replica(task.key, &state.inner.pool).await?;
  if let Some(mapping) = mappings.into_iter().find(|mapping| {
    mapping.role == role && mapping.container_name == container_name
  }) {
    return Ok(mapping);
  }
  CargoReplicaProcessDb::create_owned(
    NewCargoReplicaProcessDb::new(task.key, container_name, role, essential),
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
}

async fn mapped_process(
  mapping: &CargoReplicaProcessDb,
  state: &CargoRuntimeContext,
) -> IoResult<Option<Process>> {
  let Some(process_key) = mapping.process_key.as_deref() else {
    return Ok(None);
  };
  match ProcessDb::transform_read_by_pk(process_key, &state.inner.pool).await {
    Ok(process) => Ok(Some(process)),
    Err(error) if error.inner.kind() == std::io::ErrorKind::NotFound => {
      CargoReplicaProcessDb::clear_process_owned(
        mapping.key,
        Some(state.operation.owner()),
        state.lease.clone(),
        &state.inner.pool,
      )
      .await?;
      Ok(None)
    }
    Err(error) => Err(error),
  }
}

async fn create_process(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  role: CargoReplicaProcessRole,
  container_name: &str,
  config: &DockerConfig,
  pending: bool,
  state: &CargoRuntimeContext,
) -> IoResult<Process> {
  ensure_current(state).await?;
  let name = process_name(cargo, task, role, container_name, pending);
  let mut config = config.clone();
  let labels = config.labels.get_or_insert_with(HashMap::new);
  labels.insert(
    LABEL_INCARNATION.into(),
    state.operation.incarnation_key.to_string(),
  );
  labels.insert(LABEL_SPEC.into(), state.operation.spec_key.to_string());
  labels.insert(LABEL_OPERATION.into(), state.operation.key.to_string());
  let process = super::process::create_owned(
    &ProcessKind::Cargo,
    &name,
    &cargo.spec.cargo_key,
    &config,
    Some(state.operation.owner()),
    state.lease.clone(),
    state,
  )
  .await?;
  #[cfg(test)]
  if pending {
    rollback_fault::after_create(&process)?;
  }
  Ok(process)
}

async fn attach_process(
  mapping: &CargoReplicaProcessDb,
  process: &Process,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  if let Err(error) = CargoReplicaProcessDb::attach_process_owned(
    mapping.key,
    &process.key,
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
  {
    let cleanup = lifecycle::delete_instance(
      &process.key,
      Some(RemoveContainerOptions {
        force: true,
        ..Default::default()
      }),
      state,
    )
    .await;
    rollback_result(cleanup.is_err())?;
    return Err(error);
  }
  Ok(())
}

async fn inspect_process(
  process_key: &str,
  state: &SystemState,
) -> IoResult<bollard_next::models::ContainerInspectResponse> {
  state
    .inner
    .docker_api
    .inspect_container(process_key, None::<InspectContainerOptions>)
    .await
    .map_err(|error| {
      CargoRuntimeError::candidate(
        error.map_err_context(|| "InspectCargoProcess"),
      )
    })
}

#[derive(Debug, PartialEq, Eq)]
enum ProcessStartAction {
  AlreadyRunning,
  Start,
  Unpause,
}

fn process_start_action(
  inspected: &ContainerInspectResponse,
) -> ProcessStartAction {
  if container_is_paused(inspected) {
    ProcessStartAction::Unpause
  } else if inspected.state.as_ref().and_then(|state| state.running)
    == Some(true)
  {
    ProcessStartAction::AlreadyRunning
  } else {
    ProcessStartAction::Start
  }
}

fn unpause_confirmed(id: &str, observed: &ContainerInspectResponse) -> bool {
  observed.id.as_deref() == Some(id)
    && process_start_action(observed) == ProcessStartAction::AlreadyRunning
    && observed
      .state
      .as_ref()
      .and_then(|state| state.status.as_ref())
      == Some(&ContainerStateStatusEnum::RUNNING)
}

fn settle_unpause_error(
  id: &str,
  error: bollard_next::errors::Error,
  inspection: IoResult<ContainerInspectResponse>,
) -> IoResult<()> {
  // Another caller may have resumed the container, or Docker may have lost
  // the reply. Only an inspection of this exact ID proves the desired state.
  let observed = inspection?;
  if unpause_confirmed(id, &observed) {
    return Ok(());
  }
  Err(lifecycle::start_docker_error(error))
}

async fn start_process(
  process: &Process,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  lifecycle::validate_process(&process.key, state).await?;
  let inspected = inspect_process(&process.key, state).await?;
  let docker = &state.inner.docker_api;
  match process_start_action(&inspected) {
    ProcessStartAction::AlreadyRunning => Ok(()),
    ProcessStartAction::Start => {
      match docker
        .start_container(&process.key, None::<StartContainerOptions>)
        .await
      {
        Ok(_)
        | Err(bollard_next::errors::Error::DockerResponseServerError {
          status_code: 304,
          ..
        }) => Ok(()),
        Err(error) => Err(lifecycle::start_docker_error(error)),
      }
    }
    ProcessStartAction::Unpause => {
      match docker.unpause_container(&process.key).await {
        Ok(()) => Ok(()),
        Err(error) => settle_unpause_error(
          &process.key,
          error,
          inspect_process(&process.key, state).await,
        ),
      }
    }
  }
}

async fn stop_process(
  process: &Process,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  lifecycle::validate_process(&process.key, state).await?;
  let inspected = inspect_process(&process.key, state).await?;
  if !inspected
    .state
    .as_ref()
    .and_then(|state| state.running)
    .unwrap_or_default()
  {
    return Ok(());
  }
  match state
    .inner
    .docker_api
    .stop_container(&process.key, None::<StopContainerOptions>)
    .await
  {
    Ok(_)
    | Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 304,
      ..
    }) => Ok(()),
    Err(error) => Err(RuntimeError::unconfirmed(
      error.map_err_context(|| "StopCargoProcess"),
    )),
  }
}

async fn wait_until_ready(
  slots: &[RuntimeSlot],
  state: &SystemState,
) -> IoResult<bool> {
  let deadline = Instant::now() + READY_TIMEOUT;
  let mut any_healthcheck = false;
  loop {
    let mut pending = Vec::new();
    for slot in slots
      .iter()
      .filter(|slot| requires_steady_state_readiness(slot.role, slot.essential))
    {
      let inspected = inspect_process(&slot.process.key, state).await?;
      let container_state = inspected.state.as_ref();
      if !running_for_readiness(&inspected) {
        let status = container_state
          .and_then(|state| state.status.as_ref())
          .map(ToString::to_string)
          .unwrap_or_else(|| "unknown".to_owned());
        if matches!(status.as_str(), "exited" | "dead") {
          return Err(CargoRuntimeError::readiness_exit(
            &slot.container_name,
            &slot.process.key,
          ));
        }
        pending.push((slot.container_name.clone(), slot.process.key.clone()));
        continue;
      }
      if slot.role == CargoReplicaProcessRole::Sandbox {
        continue;
      }
      let healthcheck = inspected
        .config
        .as_ref()
        .and_then(|config| config.healthcheck.as_ref());
      if !healthcheck_enabled(healthcheck) {
        continue;
      }
      any_healthcheck = true;
      let health = container_state
        .and_then(|state| state.health.as_ref())
        .and_then(|health| health.status.as_ref())
        .map(ToString::to_string)
        .unwrap_or_else(|| "starting".to_owned());
      match health.as_str() {
        "healthy" => {}
        "unhealthy" => {
          return Err(CargoRuntimeError::readiness_unhealthy(
            &slot.container_name,
            &slot.process.key,
          ));
        }
        _ => {
          pending.push((slot.container_name.clone(), slot.process.key.clone()))
        }
      }
    }
    if pending.is_empty() {
      return Ok(any_healthcheck);
    }
    if Instant::now() >= deadline {
      return Err(CargoRuntimeError::readiness_timeout(pending));
    }
    ntex::time::sleep(READY_POLL_INTERVAL).await;
  }
}

async fn refresh_slot_observations(
  slots: &mut [RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  for slot in slots {
    let inspected = inspect_process(&slot.process.key, state).await?;
    let data = serde_json::to_value(&inspected)
      .map_err(|error| error.map_err_context(|| "ObserveCargoProcess"))?;
    let updated_at = chrono::Utc::now().naive_utc();
    ProcessDb::update_owned(
      &slot.process.key,
      ProcessUpdateDb {
        data: Some(data),
        updated_at: Some(updated_at),
        ..Default::default()
      },
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await?;
    slot.process.data = inspected;
    slot.process.updated_at = updated_at;
  }
  Ok(())
}

async fn ensure_existing_slot(
  opts: EnsureExistingSlotOpts<'_>,
) -> IoResult<(RuntimeSlot, Option<ContainerInspectResponse>)> {
  let EnsureExistingSlotOpts {
    cargo,
    task,
    mapping,
    role,
    container_name,
    essential,
    config,
    uses_runtime_secrets,
    state,
  } = opts;
  let mut existing = mapped_process(&mapping, state).await?;
  let mut running = None;
  if let Some(process) = &existing {
    let identity = process_identity(process)?;
    if identity.replica_key != task.key
      || identity.ordinal != task.ordinal
      || identity.role != role
      || identity.container_name != container_name
    {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        &format!(
          "Cargo mapping {} does not match attached process {} identity",
          mapping.key, process.key
        ),
      ));
    }
    if uses_runtime_secrets {
      match secrets::reusable_container(&process.key, config, state).await? {
        Some(observed) => {
          running = running_for_readiness(&observed).then_some(observed);
        }
        None => {
          // Non-forced removal also protects a slot that just became active.
          lifecycle::delete_instance(&process.key, None, state).await?;
          existing = None;
        }
      }
    }
  }
  let process = match existing {
    Some(process) => process,
    None => {
      let process =
        create_process(cargo, task, role, container_name, config, false, state)
          .await?;
      attach_process(&mapping, &process, state).await?;
      process
    }
  };
  Ok((
    RuntimeSlot {
      mapping,
      process,
      role,
      container_name: container_name.to_owned(),
      essential,
    },
    running,
  ))
}

async fn reconcile_replica(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  state: &CargoRuntimeContext,
) -> IoResult<ReplicaRuntime> {
  ensure_current(state).await?;
  let gateway = internal_gateway(cargo, state).await?;
  let attempt_id = uuid::Uuid::new_v4().to_string();
  let mut slots = Vec::new();

  let sandbox_config =
    compile_sandbox_config(cargo, task, &gateway, state).await?;
  let sandbox = if let Some(config) = sandbox_config {
    let mapping = ensure_mapping(
      task,
      CargoReplicaProcessRole::Sandbox,
      SANDBOX_LOGICAL_NAME,
      true,
      state,
    )
    .await?;
    let (slot, _) = ensure_existing_slot(EnsureExistingSlotOpts {
      cargo,
      task,
      mapping,
      role: CargoReplicaProcessRole::Sandbox,
      container_name: SANDBOX_LOGICAL_NAME,
      essential: true,
      config: &config,
      uses_runtime_secrets: false,
      state,
    })
    .await?;
    start_process(&slot.process, state).await?;
    let id = slot.process.key.clone();
    slots.push(slot);
    Some(id)
  } else {
    None
  };

  reconcile_containers(cargo, task, &attempt_id, &gateway, &mut slots, state)
    .await?;

  for declared in &cargo.spec.containers {
    let config = compile_declared(CompileDeclaredOpts {
      cargo,
      task,
      declared,
      role: CargoReplicaProcessRole::App,
      sandbox_id: sandbox.as_deref(),
      attempt_id: &attempt_id,
      gateway: &gateway,
      state,
    })
    .await?;
    let mapping = ensure_mapping(
      task,
      CargoReplicaProcessRole::App,
      &declared.name,
      declared.essential,
      state,
    )
    .await?;
    let (slot, running) = ensure_existing_slot(EnsureExistingSlotOpts {
      cargo,
      task,
      mapping,
      role: CargoReplicaProcessRole::App,
      container_name: &declared.name,
      essential: declared.essential,
      config: &config,
      uses_runtime_secrets: !cargo.spec.secrets.is_empty()
        || !declared.secrets.is_empty(),
      state,
    })
    .await?;
    // The running observation permits readiness checks only. If that runtime
    // exits or pauses now, never launch it based on the earlier observation.
    if running.is_none() {
      start_process(&slot.process, state).await?;
    }
    slots.push(slot);
  }
  wait_until_ready(&slots, state).await?;
  refresh_slot_observations(&mut slots, state).await?;
  Ok(ReplicaRuntime { slots })
}

fn restart_topology_error(cargo_key: &str, reason: &str) -> IoError {
  IoError::other(
    "CargoRestartTopology",
    &format!("Cargo {cargo_key:?} cannot be restarted: {reason}"),
  )
}

fn validate_restart_sandbox(process: &Process) -> IoResult<()> {
  if running_for_readiness(&process.data) {
    return Ok(());
  }
  let status = if container_is_paused(&process.data) {
    "paused"
  } else {
    "not running"
  };
  Err(restart_topology_error(
    &process.kind_key,
    &format!(
      "sandbox process {} is {status} and will not be repaired by restart",
      process.key
    ),
  ))
}

async fn preflight_cargo_restart(
  plan: &mut CargoRestartPlan,
  state: &SystemState,
) -> IoResult<()> {
  for slot in &mut plan.slots {
    let expected_identity = process_identity(&slot.process)?;
    let inspected = inspect_process(&slot.process.key, state).await?;
    let current_name = inspected
      .name
      .as_deref()
      .map(|name| name.trim_start_matches('/'))
      .filter(|name| !name.is_empty())
      .unwrap_or(&slot.process.name)
      .to_owned();
    if is_rollout_process_name(&current_name) {
      return Err(restart_topology_error(
        &slot.process.kind_key,
        &format!(
          "mapped {} process {} is currently named {current_name:?}",
          slot.role, slot.process.key
        ),
      ));
    }
    slot.process.name = current_name;
    slot.process.data = inspected;
    let identity = process_identity(&slot.process)?;
    if identity != expected_identity {
      return Err(restart_topology_error(
        &slot.process.kind_key,
        &format!(
          "mapped {} process {} changed runtime identity before restart",
          slot.role, slot.process.key
        ),
      ));
    }
    if slot.role == CargoReplicaProcessRole::Sandbox {
      validate_restart_sandbox(&slot.process)?;
    }
  }
  Ok(())
}

async fn mark_cargo_restarting(
  cargo_key: &str,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  let current = ObjPsStatusDb::read_by_pk(cargo_key, &state.inner.pool).await?;
  ObjPsStatusDb::update_owned(
    cargo_key,
    ObjPsStatusUpdate {
      wanted: Some(ObjPsStatusKind::Start.to_string()),
      prev_wanted: Some(current.wanted),
      actual: Some(ObjPsStatusKind::Starting.to_string()),
      prev_actual: Some(current.actual),
      health: Some(ObjPsHealthStatusKind::Unknown.to_string()),
    },
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await?;
  Ok(())
}

/// Docker-restart every mapped application while preserving the sandbox and
/// completed init containers, then publish success only after full essential
/// readiness is restored.
pub(crate) async fn restart(
  cargo: &Cargo,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let key = &cargo.spec.cargo_key;
  let replicas = CargoReplicaDb::list_by_cargo(key, &state.inner.pool).await?;
  let mut mappings = Vec::new();
  for replica in &replicas {
    mappings.extend(
      CargoReplicaProcessDb::list_by_replica(replica.key, &state.inner.pool)
        .await?,
    );
  }
  let processes =
    ProcessDb::read_by_kind_key(key, None, &state.inner.pool).await?;
  let mut plan = plan_cargo_restart(
    cargo,
    &replicas,
    &mappings,
    &processes,
    &state.inner.config.hostname,
  )?;
  preflight_cargo_restart(&mut plan, state).await?;
  let carried = CargoDb::resized_creations(
    state.operation.incarnation_key,
    cargo.spec.key,
    &state.inner.pool,
  )
  .await?;
  mark_cargo_restarting(key, state).await?;

  for slot in plan
    .slots
    .iter()
    .filter(|slot| slot.role == CargoReplicaProcessRole::App)
  {
    lifecycle::validate_process(&slot.process.key, state).await?;
    resize::before_restart(cargo, &slot.process, &carried, state).await?;
    state
      .inner
      .docker_api
      .restart_container(&slot.process.key, None)
      .await
      .map_err(|error| {
        RuntimeError::unconfirmed(
          error.map_err_context(|| "RestartCargoProcess"),
        )
      })?;
  }
  let any_healthcheck = wait_until_ready(&plan.slots, state).await?;
  refresh_slot_observations(&mut plan.slots, state).await?;
  if !required_slots_ready(&plan.slots) {
    return Err(IoError::interrupted(
      "CargoReadiness",
      &format!(
        "Cargo {key:?} changed readiness after its application containers were restarted"
      ),
    ));
  }
  let status = ObjPsStatusDb::read_by_pk(key, &state.inner.pool).await?;
  if status.actual != ObjPsStatusKind::Starting.to_string()
    || status.wanted != ObjPsStatusKind::Start.to_string()
  {
    return Err(IoError::interrupted(
      "CargoRestart",
      &format!(
        "Cargo {key:?} lifecycle changed to wanted={} actual={} while restart was waiting for readiness",
        status.wanted, status.actual
      ),
    ));
  }
  if any_healthcheck {
    lifecycle::set_health(key, &ObjPsHealthStatusKind::Healthy, state).await?;
  }
  ObjPsStatusDb::update_actual_status_owned(
    key,
    &ObjPsStatusKind::Start,
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await?;
  for action in promotion_actions(any_healthcheck) {
    state.emit_normal_native_action_sync(cargo, action).await;
  }
  Ok(())
}

/// Start exactly the persisted replica identities assigned to this node.
pub async fn start(
  cargo: &Cargo,
  replicas: &[CargoReplicaTask],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let mut replicas = replicas.to_vec();
  replicas.sort_by_key(|replica| replica.ordinal);
  validate_local_fixed_port_ownership(cargo, replicas.len())?;
  let processes =
    ProcessDb::read_by_kind_key(&cargo.spec.cargo_key, None, &state.inner.pool)
      .await?;
  let carried = CargoDb::resized_creations(
    state.operation.incarnation_key,
    cargo.spec.key,
    &state.inner.pool,
  )
  .await?;
  validate_observed_identities(
    &cargo.spec.cargo_key,
    cargo.spec.key,
    &carried,
    &replicas,
    &processes,
    &state.inner.config.hostname,
  )?;
  let mut assignments = Vec::with_capacity(replicas.len());
  for replica in &replicas {
    let persisted = CargoReplicaDb::get(replica.key, &state.inner.pool).await?;
    if persisted.cargo_key != cargo.spec.cargo_key
      || persisted.ordinal != replica.ordinal
      || persisted.node_name.as_deref() != Some(&state.inner.config.hostname)
    {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        &format!(
          "Cargo replica {} / ordinal {} is not assigned to node {:?}",
          replica.key, replica.ordinal, state.inner.config.hostname
        ),
      ));
    }
    preflight_replica(cargo, replica, state).await?;
    assignments.push(persisted);
  }
  for process in &processes {
    if !carried.contains_key(&process.key)
      || process.node_name != state.inner.config.hostname
    {
      continue;
    }
    let identity = process_identity(process)?;
    if assignments.iter().any(|r| r.key == identity.replica_key) {
      lifecycle::validate_process(&process.key, state).await?;
      resize::before_restart(cargo, process, &carried, state).await?;
    }
  }
  // A failed same-spec refresh can leave a complete, ready generation.
  // Start acknowledges it, including its already completed init containers.
  if cargo.status.prev_wanted == ObjPsStatusKind::Start
    && cargo.status.prev_actual == ObjPsStatusKind::Fail
    && cargo
      .spec
      .init_containers
      .iter()
      .any(|init| !cargo.spec.secrets.is_empty() || !init.secrets.is_empty())
    && lifecycle::retained_runtime_is_intact(
      cargo,
      state.operation.incarnation_key,
      &assignments,
      &processes,
      state,
    )
    .await?
  {
    return Ok(());
  }
  let mut slots = Vec::new();
  for replica in &replicas {
    slots.extend(reconcile_replica(cargo, replica, state).await?.slots);
  }
  // Earlier replicas can stop while later replicas wait for readiness.
  // Reobserve the complete local set before acknowledging this node's start.
  refresh_slot_observations(&mut slots, state).await?;
  if !required_slots_ready(&slots) {
    return Err(IoError::interrupted(
      "CargoReadiness",
      "Cargo changed readiness while its replicas were starting",
    ));
  }
  Ok(())
}

async fn active_slots(
  task: &CargoReplicaTask,
  state: &CargoRuntimeContext,
) -> IoResult<Vec<RuntimeSlot>> {
  let mappings =
    CargoReplicaProcessDb::list_by_replica(task.key, &state.inner.pool).await?;
  #[cfg(test)]
  rollback_fault::after_mappings_snapshot(&mappings, state).await?;
  let mut slots = Vec::new();
  for mapping in mappings {
    let Some(id) = mapping.process_key.as_deref() else {
      continue;
    };
    let process =
      match ProcessDb::transform_read_by_pk(id, &state.inner.pool).await {
        Ok(process) => process,
        Err(error) if error.inner.kind() == std::io::ErrorKind::NotFound => {
          // A destroy event can remove the row before its durable attachment.
          // Only an affirmative absence for this immutable ID permits clearing it.
          let inspected = state
            .inner
            .docker_api
            .inspect_container(id, None::<InspectContainerOptions>)
            .await;
          rollback_result(!docker_reports_missing(&inspected))?;
          CargoReplicaProcessDb::clear_process_owned(
            mapping.key,
            Some(state.operation.owner()),
            state.lease.clone(),
            &state.inner.pool,
          )
          .await
          .map_err(rollback_error)?;
          continue;
        }
        Err(error) => {
          return Err(rollback_error(error));
        }
      };
    let identity = process_identity(&process)?;
    slots.push(RuntimeSlot {
      role: mapping.role,
      container_name: mapping.container_name.clone(),
      essential: mapping.essential,
      mapping,
      process,
    });
    let slot = slots.last().expect("a runtime slot was just inserted");
    if identity.replica_key != task.key
      || identity.ordinal != task.ordinal
      || identity.role != slot.role
      || identity.container_name != slot.container_name
      || identity.essential != slot.essential
    {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        "Persisted Cargo mapping does not match its concrete process identity",
      ));
    }
  }
  Ok(slots)
}

fn docker_reports_missing<T>(
  result: &Result<T, bollard_next::errors::Error>,
) -> bool {
  matches!(
    result,
    Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 404,
      ..
    })
  )
}

fn replica_absent_from_inventory(
  replica: uuid::Uuid,
  process_replicas: impl IntoIterator<Item = Option<uuid::Uuid>>,
  runtime_replicas: impl IntoIterator<Item = Option<uuid::Uuid>>,
) -> bool {
  process_replicas
    .into_iter()
    .chain(runtime_replicas)
    .all(|observed| observed.is_some_and(|key| key != replica))
}

fn observed_running_state(
  inspected: &bollard_next::models::ContainerInspectResponse,
) -> Option<bool> {
  let state = inspected.state.as_ref()?;
  if state.restarting == Some(true) {
    return None;
  }
  state.running
}

fn previous_running_state(
  inspected: &bollard_next::models::ContainerInspectResponse,
) -> Option<bool> {
  let state = inspected.state.as_ref()?;
  // Docker's restart policy is active even between process attempts. Permit a
  // repair rollout, while confirmation still requires stable running state.
  if state.restarting == Some(true) {
    return Some(true);
  }
  state.running
}

fn previous_snapshot_error(error: IoError) -> IoError {
  CargoRuntimeError::settle_candidate("Cargo update preflight", error)
}

fn rollback_error(error: IoError) -> IoError {
  RuntimeError::unconfirmed(IoError::with_context(
    "Cargo rollback",
    error.inner,
  ))
}

fn previous_runtime_matches_ids<'a>(
  previous: &CargoPreviousRuntime,
  ids: impl IntoIterator<Item = &'a str>,
) -> bool {
  let ids = ids.into_iter().collect::<HashSet<_>>();
  match previous {
    CargoPreviousRuntime::Absent => ids.is_empty(),
    CargoPreviousRuntime::Observed(running) => {
      !running.is_empty()
        && ids.len() == running.len()
        && running.keys().all(|id| ids.contains(id.as_str()))
    }
  }
}

fn previously_running(previous: &CargoPreviousRuntime, id: &str) -> bool {
  matches!(previous, CargoPreviousRuntime::Observed(running) if running.get(id) == Some(&true))
}

async fn capture_previous_runtime(
  task: &CargoReplicaTask,
  old: &mut [RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<CargoPreviousRuntime> {
  if !old.is_empty() {
    #[cfg(test)]
    rollback_fault::before_previous_snapshot(&state.operation.resource_key)
      .map_err(previous_snapshot_error)?;
    let mut running = HashMap::new();
    for slot in old {
      lifecycle::validate_process(&slot.process.key, state).await?;
      // No runtime mutation has occurred for this replica. The caller first
      // confirms rollback of any earlier prepared replicas before returning it.
      let inspected = inspect_process(&slot.process.key, state)
        .await
        .map_err(previous_snapshot_error)?;
      if inspected.id.as_deref() != Some(slot.process.key.as_str()) {
        return Err(IoError::interrupted(
          "Cargo update preflight",
          "Previous Cargo process identity was not observed",
        ));
      }
      let was_running =
        previous_running_state(&inspected).ok_or_else(|| {
          IoError::interrupted(
            "Cargo update preflight",
            "Previous Cargo running state was not observed",
          )
        })?;
      running.insert(slot.process.key.clone(), was_running);
      slot.process.data = inspected;
    }
    return Ok(CargoPreviousRuntime::Observed(running));
  }
  // Empty attachments alone cannot distinguish a never-started replica from
  // orphaned runtime. Read this Cargo's complete persisted and Docker inventory.
  let filter = GenericFilter::new()
    .r#where("kind", GenericClause::Eq(ProcessKind::Cargo.to_string()))
    .r#where(
      "kind_key",
      GenericClause::Eq(state.operation.resource_key.clone()),
    );
  let count = usize::try_from(
    ProcessDb::count_by(&filter, &state.inner.pool)
      .await
      .map_err(rollback_error)?,
  )
  .map_err(|_| rollback_result(true).unwrap_err())?;
  let processes =
    ProcessDb::transform_read_by(&filter.limit(count), &state.inner.pool)
      .await
      .map_err(rollback_error)?;
  if processes.len() != count {
    return Err(rollback_result(true).unwrap_err());
  }
  let inventory = state
    .inner
    .docker_api
    .list_containers(Some(ListContainersOptions {
      all: true,
      filters: Some(HashMap::from([(
        "label".to_owned(),
        vec![format!("io.nanocl.c={}", state.operation.resource_key)],
      )])),
      ..Default::default()
    }))
    .await
    .map_err(|_| rollback_result(true).unwrap_err())?;
  let absent = replica_absent_from_inventory(
    task.key,
    processes.iter().map(|process| {
      process_identity(process)
        .ok()
        .map(|identity| identity.replica_key)
    }),
    inventory.iter().map(|container| {
      container.id.as_ref().filter(|id| !id.is_empty())?;
      container.labels.as_ref()?.get(LABEL_REPLICA)?.parse().ok()
    }),
  );
  rollback_result(!absent)?;
  Ok(CargoPreviousRuntime::Absent)
}

async fn confirm_previous_runtime(
  old: &mut [RuntimeSlot],
  previous: &CargoPreviousRuntime,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  rollback_result(!previous_runtime_matches_ids(
    previous,
    old.iter().map(|slot| slot.process.key.as_str()),
  ))?;
  let CargoPreviousRuntime::Observed(running) = previous else {
    return Ok(());
  };
  // Stopped prior processes must remain stopped. Readiness is relevant only to
  // the processes that were actually running before this update.
  let formerly_running = old
    .iter()
    .filter(|slot| previously_running(previous, &slot.process.key))
    .cloned()
    .collect::<Vec<_>>();
  wait_until_ready(&formerly_running, state).await?;
  refresh_slot_observations(old, state).await?;
  rollback_result(old.iter().any(|slot| {
    let observed = observed_running_state(&slot.process.data);
    let expected = running[&slot.process.key];
    // Init commands can finish while preparing a candidate; never replay them.
    if slot.role == CargoReplicaProcessRole::Init && expected {
      observed.is_none()
    } else {
      observed != Some(expected)
    }
  }))
}

async fn rename_old_slots(
  slots: &mut [RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  for slot in slots {
    lifecycle::validate_process(&slot.process.key, state).await?;
    if is_retained_process_name(&slot.process.name) {
      ProcessDb::update_owned(
        &slot.process.key,
        ProcessUpdateDb {
          name: Some(slot.process.name.clone()),
          updated_at: Some(chrono::Utc::now().naive_utc()),
          ..Default::default()
        },
        Some(state.operation.owner()),
        state.lease.clone(),
        &state.inner.pool,
      )
      .await?;
      continue;
    }
    let name = with_lifecycle_suffix(&slot.process.name, "tmp");
    state
      .inner
      .docker_api
      .rename_container(
        &slot.process.key,
        RenameContainerOptions { name: name.clone() },
      )
      .await
      .map_err(|error| {
        CargoRuntimeError::candidate(
          error.map_err_context(|| "RenameCargoProcess"),
        )
      })?;
    slot.process.name = name.clone();
    ProcessDb::update_owned(
      &slot.process.key,
      ProcessUpdateDb {
        name: Some(name.clone()),
        updated_at: Some(chrono::Utc::now().naive_utc()),
        ..Default::default()
      },
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await?;
  }
  Ok(())
}

async fn set_candidate_marker(
  slots: &mut [RuntimeSlot],
  pending: bool,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  for slot in slots {
    lifecycle::validate_process(&slot.process.key, state).await?;
    let (name, rename) = if pending {
      if is_candidate_process_name(&slot.process.name) {
        (slot.process.name.clone(), false)
      } else {
        (with_lifecycle_suffix(&slot.process.name, "candidate"), true)
      }
    } else {
      let Some(name) = without_candidate_suffix(&slot.process.name) else {
        continue;
      };
      (name, true)
    };
    if rename {
      state
        .inner
        .docker_api
        .rename_container(
          &slot.process.key,
          RenameContainerOptions { name: name.clone() },
        )
        .await
        .map_err(|error| {
          CargoRuntimeError::candidate(
            error.map_err_context(|| "MarkCargoCandidate"),
          )
        })?;
      slot.process.name = name.clone();
    }
    ProcessDb::update_owned(
      &slot.process.key,
      ProcessUpdateDb {
        name: Some(name),
        updated_at: Some(chrono::Utc::now().naive_utc()),
        ..Default::default()
      },
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await?;
  }
  Ok(())
}

async fn activate_candidate_slots(
  slots: &mut [RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  // The proxy requires the exact essential application set before selecting
  // an active attempt. Activate infrastructure and nonessential processes
  // first, then essential applications last so no fallible rename follows a
  // newly routable group.
  for essential_phase in [false, true] {
    for slot in slots.iter_mut().filter(|slot| {
      (slot.role == CargoReplicaProcessRole::App && slot.essential)
        == essential_phase
    }) {
      set_candidate_marker(std::slice::from_mut(slot), false, state).await?;
    }
  }
  Ok(())
}

async fn retain_old_slots(
  slots: &mut [RuntimeSlot],
  restart: bool,
  previous: &CargoPreviousRuntime,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  // The persisted declaration is already the candidate declaration. Keep the
  // old generation marked as retained so the proxy can validate it from its
  // observed labels instead of mistaking it for an incomplete active
  // generation from the new spec.
  rename_old_slots(slots, state).await?;
  if restart {
    for slot in slots.iter().filter(|slot| {
      slot.role == CargoReplicaProcessRole::Sandbox
        && previously_running(previous, &slot.process.key)
    }) {
      start_process(&slot.process, state).await?;
    }
    for slot in slots.iter().filter(|slot| {
      slot.role == CargoReplicaProcessRole::App
        && previously_running(previous, &slot.process.key)
    }) {
      start_process(&slot.process, state).await?;
    }
  }
  Ok(())
}

async fn stop_slots(
  slots: &[RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  for slot in slots
    .iter()
    .filter(|slot| slot.role == CargoReplicaProcessRole::App)
  {
    stop_process(&slot.process, state).await?;
  }
  for slot in slots
    .iter()
    .filter(|slot| slot.role == CargoReplicaProcessRole::Init)
  {
    stop_process(&slot.process, state).await?;
    let inspected = inspect_process(&slot.process.key, state).await?;
    #[cfg(test)]
    let inspected =
      replacement::stop_fault::observe(&slot.process.kind_key, inspected);
    // A successful stop request alone must not release the replacement init.
    // Require explicit stopped evidence, including for an already-stopped init.
    confirm_init_stopped(&inspected)?;
  }
  for slot in slots
    .iter()
    .filter(|slot| slot.role == CargoReplicaProcessRole::Sandbox)
  {
    stop_process(&slot.process, state).await?;
  }
  Ok(())
}

async fn delete_slots(
  slots: &[RuntimeSlot],
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  for role in RUNTIME_DELETION_ORDER {
    for slot in slots.iter().filter(|slot| slot.role == role) {
      #[cfg(test)]
      rollback_fault::before_cleanup(&slot.process)?;
      lifecycle::delete_instance(
        &slot.process.key,
        Some(RemoveContainerOptions {
          force: true,
          ..Default::default()
        }),
        state,
      )
      .await?;
    }
  }
  Ok(())
}

async fn create_candidate(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  state: &CargoRuntimeContext,
) -> Result<ReplicaRuntime, CargoCandidateFailure> {
  let gateway = internal_gateway(cargo, state).await?;
  let attempt_id = uuid::Uuid::new_v4().to_string();
  let mut slots = Vec::new();
  let result = async {
    let sandbox_config =
      compile_sandbox_config(cargo, task, &gateway, state).await?;
    let sandbox = if let Some(config) = sandbox_config {
      let mapping = ensure_mapping(
        task,
        CargoReplicaProcessRole::Sandbox,
        SANDBOX_LOGICAL_NAME,
        true,
        state,
      )
      .await?;
      let process = create_process(
        cargo,
        task,
        CargoReplicaProcessRole::Sandbox,
        SANDBOX_LOGICAL_NAME,
        &config,
        true,
        state,
      )
      .await?;
      let id = process.key.clone();
      slots.push(RuntimeSlot {
        mapping,
        process,
        role: CargoReplicaProcessRole::Sandbox,
        container_name: SANDBOX_LOGICAL_NAME.to_owned(),
        essential: true,
      });
      start_process(
        &slots
          .last()
          .expect("a sandbox candidate was just inserted")
          .process,
        state,
      )
      .await?;
      Some(id)
    } else {
      None
    };
    create_candidate_containers(
      cargo,
      task,
      &attempt_id,
      &gateway,
      &mut slots,
      state,
    )
    .await?;
    for declared in &cargo.spec.containers {
      let config = compile_declared(CompileDeclaredOpts {
        cargo,
        task,
        declared,
        role: CargoReplicaProcessRole::App,
        sandbox_id: sandbox.as_deref(),
        attempt_id: &attempt_id,
        gateway: &gateway,
        state,
      })
      .await?;
      let mapping = ensure_mapping(
        task,
        CargoReplicaProcessRole::App,
        &declared.name,
        declared.essential,
        state,
      )
      .await?;
      let process = create_process(
        cargo,
        task,
        CargoReplicaProcessRole::App,
        &declared.name,
        &config,
        true,
        state,
      )
      .await?;
      slots.push(RuntimeSlot {
        mapping,
        process,
        role: CargoReplicaProcessRole::App,
        container_name: declared.name.clone(),
        essential: declared.essential,
      });
      start_process(
        &slots
          .last()
          .expect("an application candidate was just inserted")
          .process,
        state,
      )
      .await?;
    }
    wait_until_ready(&slots, state).await
  }
  .await;
  match result {
    Ok(_) => Ok(ReplicaRuntime { slots }),
    Err(error) => {
      rollback_result(delete_slots(&slots, state).await.is_err())?;
      Err(CargoCandidateFailure {
        error,
        tracked_candidate_removed: !slots.is_empty(),
      })
    }
  }
}

async fn remove_stale_mappings(
  task: &CargoReplicaTask,
  candidate: &ReplicaRuntime,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  let desired = candidate
    .slots
    .iter()
    .map(|slot| (slot.role, slot.container_name.as_str()))
    .collect::<HashSet<_>>();
  let mappings =
    CargoReplicaProcessDb::list_by_replica(task.key, &state.inner.pool).await?;
  for mapping in mappings {
    if !desired.contains(&(mapping.role, mapping.container_name.as_str())) {
      CargoReplicaProcessDb::delete_owned(
        mapping.key,
        Some(state.operation.owner()),
        state.lease.clone(),
        &state.inner.pool,
      )
      .await?;
    }
  }
  Ok(())
}

fn rollback_can_resolve_candidate_failure(
  error: &IoError,
  tracked_candidate_removed: bool,
  previous_retained: bool,
) -> bool {
  tracked_candidate_removed
    && previous_retained
    && matches!(
      CargoRuntimeError::get(error),
      Some(CargoRuntimeError::Candidate(_))
    )
}

fn confirmed_rollback_error(error: IoError, confirmed: bool) -> IoError {
  if !confirmed {
    return rollback_result(true).unwrap_err();
  }
  if rollback_can_resolve_candidate_failure(&error, true, true) {
    CargoRuntimeError::settle_candidate("Cargo update rolled back", error)
  } else {
    error
  }
}

async fn confirm_candidate_rollback(
  failure: CargoCandidateFailure,
  old: &mut [RuntimeSlot],
  previous: &CargoPreviousRuntime,
  state: &CargoRuntimeContext,
) -> IoError {
  if !rollback_can_resolve_candidate_failure(
    &failure.error,
    failure.tracked_candidate_removed,
    previous_runtime_matches_ids(
      previous,
      old.iter().map(|slot| slot.process.key.as_str()),
    ),
  ) {
    return failure.error;
  }
  // Successful cleanup cannot discharge an uncertain create or remote work.
  // For tracked local failures, also positively observe the retained runtime.
  if confirm_previous_runtime(old, previous, state)
    .await
    .is_err()
  {
    return rollback_result(true).unwrap_err();
  }
  confirmed_rollback_error(failure.error, true)
}

async fn prepare_replica_update(
  cargo: &Cargo,
  task: &CargoReplicaTask,
  stop_first: bool,
  remove_first: bool,
  state: &CargoRuntimeContext,
) -> IoResult<PreparedReplicaUpdate> {
  preflight_replica(cargo, task, state).await?;
  let mut old = active_slots(task, state).await?;
  let previous = capture_previous_runtime(task, &mut old, state).await?;
  if let Err(error) = rename_old_slots(&mut old, state).await {
    rollback_result(
      retain_old_slots(&mut old, false, &previous, state)
        .await
        .is_err(),
    )?;
    return Err(error);
  }
  if stop_first && let Err(error) = stop_slots(&old, state).await {
    rollback_result(
      retain_old_slots(&mut old, true, &previous, state)
        .await
        .is_err(),
    )?;
    return Err(error);
  }
  if remove_first {
    if let Err(error) = delete_slots(&old, state).await {
      if let Err(restore_error) =
        retain_old_slots(&mut old, true, &previous, state).await
      {
        log::error!(
          "Unable to restore Cargo {} replica {} after fixed-port cleanup failure: {restore_error}",
          cargo.spec.cargo_key,
          task.key
        );
        rollback_result(true)?;
      }
      return Err(error);
    }
    // A fixed host-port rollout deliberately trades rollback for releasing the
    // old sandbox listener before the replacement sandbox is created.
    old.clear();
  }
  let mut candidate = match create_candidate(cargo, task, state).await {
    Ok(candidate) => candidate,
    Err(failure) => {
      if let Err(restore_error) =
        retain_old_slots(&mut old, stop_first, &previous, state).await
      {
        log::error!(
          "Unable to restore Cargo {} replica {} after update failure: {restore_error}",
          cargo.spec.cargo_key,
          task.key
        );
        rollback_result(true)?;
      }
      return Err(
        confirm_candidate_rollback(failure, &mut old, &previous, state).await,
      );
    }
  };
  if let Err(error) =
    refresh_slot_observations(&mut candidate.slots, state).await
  {
    let cleanup_failed = delete_slots(&candidate.slots, state).await.is_err();
    let restore_failed =
      retain_old_slots(&mut old, stop_first, &previous, state)
        .await
        .is_err();
    rollback_result(cleanup_failed || restore_failed)?;
    return Err(
      confirm_candidate_rollback(
        CargoCandidateFailure {
          error,
          tracked_candidate_removed: !candidate.slots.is_empty(),
        },
        &mut old,
        &previous,
        state,
      )
      .await,
    );
  }
  Ok(PreparedReplicaUpdate {
    task: task.clone(),
    old,
    previous,
    candidate,
    stop_first,
  })
}

fn candidate_attachments(
  prepared: &[PreparedReplicaUpdate],
) -> Vec<(uuid::Uuid, Option<String>, bool)> {
  prepared
    .iter()
    .flat_map(|replica| &replica.candidate.slots)
    .map(|slot| {
      (
        slot.mapping.key,
        Some(slot.process.key.clone()),
        slot.essential,
      )
    })
    .collect()
}

fn previous_attachments(
  prepared: &[PreparedReplicaUpdate],
) -> Vec<(uuid::Uuid, Option<String>, bool)> {
  prepared
    .iter()
    .flat_map(|replica| &replica.candidate.slots)
    .map(|slot| {
      (
        slot.mapping.key,
        slot.mapping.process_key.clone(),
        slot.mapping.essential,
      )
    })
    .collect()
}

fn rollback_result(failed: bool) -> IoResult<()> {
  if failed {
    Err(RuntimeError::unconfirmed(IoError::interrupted(
      "Cargo rollback",
      "Cargo cleanup or restoration was not fully confirmed; operation remains pending",
    )))
  } else {
    Ok(())
  }
}

async fn rollback_prepared_updates(
  prepared: &mut [PreparedReplicaUpdate],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  // Every successful preparation returned all its candidate IDs. Require both
  // concrete candidates and a complete previous snapshot, including proven absence.
  let tracked = !prepared.is_empty()
    && prepared.iter().all(|replica| {
      !replica.candidate.slots.is_empty()
        && previous_runtime_matches_ids(
          &replica.previous,
          replica.old.iter().map(|slot| slot.process.key.as_str()),
        )
    });
  let mut failed = false;
  for replica in prepared.iter_mut().rev() {
    if let Err(error) =
      set_candidate_marker(&mut replica.candidate.slots, true, state).await
    {
      log::error!(
        "Unable to mark failed Cargo replica {} candidate as pending: {error}",
        replica.task.key
      );
      failed = true;
    }
  }
  for replica in prepared.iter().rev() {
    if let Err(error) = delete_slots(&replica.candidate.slots, state).await {
      log::error!(
        "Unable to delete failed Cargo replica {} candidate: {error}",
        replica.task.key
      );
      failed = true;
    }
  }
  for replica in prepared.iter_mut().rev() {
    if let Err(error) = retain_old_slots(
      &mut replica.old,
      replica.stop_first,
      &replica.previous,
      state,
    )
    .await
    {
      log::error!(
        "Unable to restore Cargo replica {} after rollout failure: {error}",
        replica.task.key
      );
      failed = true;
      continue;
    }
    if let Err(error) =
      confirm_previous_runtime(&mut replica.old, &replica.previous, state).await
    {
      log::error!(
        "Unable to refresh restored Cargo replica {} observations: {error}",
        replica.task.key
      );
      failed = true;
    }
  }
  rollback_result(failed || !tracked)?;
  Ok(tracked)
}

async fn revalidate_prepared_candidates(
  prepared: &mut [PreparedReplicaUpdate],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  #[cfg(test)]
  rollback_fault::before_revalidation(&state.operation.resource_key)?;
  let mut any_healthcheck = false;
  for replica in prepared {
    any_healthcheck |=
      wait_until_ready(&replica.candidate.slots, state).await?;
    refresh_slot_observations(&mut replica.candidate.slots, state).await?;
  }
  Ok(any_healthcheck)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RollbackCandidateCleanup {
  BeforeRetainedRestart,
  AfterRouteRefresh,
  PreserveForLiveness,
}

fn rollback_candidate_cleanup(
  stop_first: bool,
  retained_ready: bool,
) -> RollbackCandidateCleanup {
  if stop_first {
    RollbackCandidateCleanup::BeforeRetainedRestart
  } else if retained_ready {
    RollbackCandidateCleanup::AfterRouteRefresh
  } else {
    RollbackCandidateCleanup::PreserveForLiveness
  }
}

async fn restore_retained_updates(
  prepared: &mut [PreparedReplicaUpdate],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let mut all_ready = true;
  for replica in prepared {
    if let Err(error) = retain_old_slots(
      &mut replica.old,
      replica.stop_first,
      &replica.previous,
      state,
    )
    .await
    {
      log::error!(
        "Unable to restore Cargo replica {} during rollback: {error}",
        replica.task.key
      );
      all_ready = false;
    }
    if let Err(error) =
      confirm_previous_runtime(&mut replica.old, &replica.previous, state).await
    {
      log::error!(
        "Unable to refresh restored Cargo replica {} observations: {error}",
        replica.task.key
      );
      all_ready = false;
    }
  }
  rollback_result(!all_ready)?;
  Ok(all_ready)
}

async fn snapshot_prepared_candidate_readiness(
  cargo: &Cargo,
  prepared: &mut [PreparedReplicaUpdate],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  if prepared.iter().any(|replica| {
    !required_candidate_topology_complete(
      cargo,
      replica
        .candidate
        .slots
        .iter()
        .map(|slot| (slot.role, slot.container_name.as_str(), slot.essential)),
    )
  }) {
    return Ok(false);
  }
  let targets = prepared
    .iter()
    .enumerate()
    .flat_map(|(replica_index, replica)| {
      replica
        .candidate
        .slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| {
          requires_steady_state_readiness(slot.role, slot.essential)
        })
        .map(move |(slot_index, slot)| {
          (replica_index, slot_index, slot.process.key.clone())
        })
    })
    .collect::<Vec<_>>();
  let observations = try_join_all(
    targets
      .iter()
      .map(|(_, _, process_key)| inspect_process(process_key, state)),
  )
  .await?;
  let mut ready = true;
  for ((replica_index, slot_index, _), inspected) in
    targets.into_iter().zip(observations)
  {
    let slot = &mut prepared[replica_index].candidate.slots[slot_index];
    let slot_ready = if slot.role == CargoReplicaProcessRole::Sandbox {
      running_for_readiness(&inspected)
    } else {
      observed_container_ready(&inspected)
    };
    if !slot_ready {
      ready = false;
    }
    let data = serde_json::to_value(&inspected)
      .map_err(|error| error.map_err_context(|| "ObserveCargoProcess"))?;
    let updated_at = chrono::Utc::now().naive_utc();
    ProcessDb::update_owned(
      &slot.process.key,
      ProcessUpdateDb {
        data: Some(data),
        updated_at: Some(updated_at),
        ..Default::default()
      },
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await?;
    slot.process.data = inspected;
    slot.process.updated_at = updated_at;
  }
  Ok(ready)
}

fn candidate_readiness_error(key: &str, phase: &str) -> IoError {
  IoError::interrupted(
    "CargoReadiness",
    &format!(
      "Cargo {key:?} candidate changed readiness during {phase}; retained generation was preserved"
    ),
  )
}

async fn rollback_committed_update(
  cargo: &Cargo,
  prepared: &mut [PreparedReplicaUpdate],
  previous_attachments: &[(uuid::Uuid, Option<String>, bool)],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let tracked = !prepared.is_empty()
    && prepared.iter().all(|replica| {
      !replica.candidate.slots.is_empty()
        && previous_runtime_matches_ids(
          &replica.previous,
          replica.old.iter().map(|slot| slot.process.key.as_str()),
        )
    });
  let mut failed = false;
  for replica in prepared.iter_mut().rev() {
    if let Err(error) =
      set_candidate_marker(&mut replica.candidate.slots, true, state).await
    {
      log::error!(
        "Unable to hide Cargo replica {} candidate during rollback: {error}",
        replica.task.key
      );
      failed = true;
    }
  }
  let attachments_restored = match CargoReplicaProcessDb::set_processes_owned(
    previous_attachments.to_vec(),
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
  {
    Ok(_) => true,
    Err(error) => {
      log::error!(
        "Unable to restore Cargo {:?} process mappings during rollback: {error}",
        cargo.spec.cargo_key
      );
      failed = true;
      false
    }
  };
  let stop_first = prepared.iter().any(|replica| replica.stop_first);
  if rollback_candidate_cleanup(stop_first, false)
    == RollbackCandidateCleanup::BeforeRetainedRestart
  {
    for replica in prepared.iter().rev() {
      if let Err(error) = delete_slots(&replica.candidate.slots, state).await {
        log::error!(
          "Unable to release Cargo replica {} candidate before restoring its retained fixed-port generation: {error}",
          replica.task.key
        );
        failed = true;
      }
    }
  }
  let retained_ready = match restore_retained_updates(prepared, state).await {
    Ok(ready) => ready && attachments_restored,
    Err(_) => {
      failed = true;
      false
    }
  };
  let candidate_cleanup =
    rollback_candidate_cleanup(stop_first, retained_ready);
  if let Err(error) = lifecycle::set_health(
    &cargo.spec.cargo_key,
    &ObjPsHealthStatusKind::Unhealthy,
    state,
  )
  .await
  {
    log::error!(
      "Unable to mark rolled-back Cargo {:?} unhealthy: {error}",
      cargo.spec.cargo_key
    );
    failed = true;
  }
  if let Err(error) = ObjPsStatusDb::update_owned(
    &cargo.spec.cargo_key,
    ObjPsStatusUpdate {
      actual: Some(ObjPsStatusKind::Fail.to_string()),
      // Preserve an explicit failed-update marker even when readiness changed
      // after the provisional Start commit. Delayed reconciliation events must
      // not reinterpret the restored old topology as a successful candidate.
      prev_actual: Some(ObjPsStatusKind::Updating.to_string()),
      ..Default::default()
    },
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
  {
    log::error!(
      "Unable to mark rolled-back Cargo {:?} failed: {error}",
      cargo.spec.cargo_key
    );
    failed = true;
  }
  if candidate_cleanup != RollbackCandidateCleanup::PreserveForLiveness {
    state
      .emit_normal_native_action_sync(cargo, NativeEventAction::Unhealthy)
      .await;
  }
  match candidate_cleanup {
    RollbackCandidateCleanup::BeforeRetainedRestart => {}
    RollbackCandidateCleanup::AfterRouteRefresh => {
      ntex::time::sleep(ROUTE_HANDOFF_GRACE).await;
      for replica in prepared.iter().rev() {
        if let Err(error) = delete_slots(&replica.candidate.slots, state).await
        {
          log::error!(
            "Unable to delete Cargo replica {} candidate after rollback route handoff: {error}",
            replica.task.key
          );
          failed = true;
        }
      }
    }
    RollbackCandidateCleanup::PreserveForLiveness => {
      log::error!(
        "Cargo {:?} retained generation did not recover; hidden candidates and the existing route were preserved as a liveness fallback",
        cargo.spec.cargo_key
      );
    }
  }
  // A liveness fallback deliberately keeps candidates. Reject missing proof
  // here as well, including callers whose original error is otherwise terminal.
  let confirmed = tracked
    && retained_ready
    && candidate_cleanup != RollbackCandidateCleanup::PreserveForLiveness;
  rollback_result(failed || !confirmed)?;
  Ok(confirmed)
}

/// Replace every locally assigned replica serially. Replicas without Cargo
/// port bindings keep their old serving sandbox until the candidate is ready.
/// Port-bound or host-network replicas are explicitly stopped first so Docker
/// cannot race the old listener for the same host socket.
pub(crate) async fn update(
  cargo: &Cargo,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let key = &cargo.spec.cargo_key;
  let replicas = CargoReplicaDb::list_by_cargo(key, &state.inner.pool).await?;
  if replicas.len() != cargo.spec.replicas
    || replicas.iter().any(|replica| replica.node_name.is_none())
  {
    return Err(IoError::other(
      "CargoUpdate",
      &format!(
        "Cargo {key:?} has {} durable replicas, {} desired replicas, or an unassigned replica",
        replicas.len(),
        cargo.spec.replicas
      ),
    ));
  }
  if let Some(remote) = replicas.iter().find(|replica| {
    replica.node_name.as_deref().is_some_and(|node| {
      node != state.inner.config.hostname && node != "init-test.nanocl.io"
    })
  }) {
    return Err(IoError::other(
      "CargoUpdate",
      &format!(
        "Cargo {key:?} replica {} is assigned to remote node {:?}; distributed rollout is not yet safe",
        remote.key, remote.node_name
      ),
    ));
  }
  let tasks = replicas
    .into_iter()
    .filter(|replica| replica.node_name.is_some())
    .map(|replica| CargoReplicaTask {
      key: replica.key,
      ordinal: replica.ordinal,
    })
    .collect::<Vec<_>>();
  validate_local_fixed_port_ownership(cargo, tasks.len())?;
  for task in &tasks {
    preflight_replica(cargo, task, state).await?;
  }
  let stop_first = requires_stop_before_replacement(cargo);
  let remove_first = requires_removal_before_replacement(cargo);
  let mut prepared = Vec::with_capacity(tasks.len());
  for task in &tasks {
    match prepare_replica_update(cargo, task, stop_first, remove_first, state)
      .await
    {
      Ok(replica) => prepared.push(replica),
      Err(error) => {
        // The failing replica carries its own cleanup/restoration evidence.
        // An empty prepared prefix has no other candidates to roll back.
        if !prepared.is_empty() {
          rollback_prepared_updates(&mut prepared, state).await?;
        }
        return Err(error);
      }
    }
  }
  let any_healthcheck =
    match revalidate_prepared_candidates(&mut prepared, state).await {
      Ok(any_healthcheck) => any_healthcheck,
      Err(error) => {
        let confirmed = rollback_prepared_updates(&mut prepared, state).await?;
        return Err(confirmed_rollback_error(error, confirmed));
      }
    };
  match snapshot_prepared_candidate_readiness(cargo, &mut prepared, state).await
  {
    Ok(true) => {}
    Ok(false) => {
      rollback_prepared_updates(&mut prepared, state).await?;
      return Err(candidate_readiness_error(key, "pre-promotion snapshot"));
    }
    Err(error) => {
      let confirmed = rollback_prepared_updates(&mut prepared, state).await?;
      return Err(confirmed_rollback_error(error, confirmed));
    }
  }
  let previous_attachments = previous_attachments(&prepared);
  if let Err(error) = CargoReplicaProcessDb::set_processes_owned(
    candidate_attachments(&prepared),
    Some(state.operation.owner()),
    state.lease.clone(),
    &state.inner.pool,
  )
  .await
  {
    let confirmed = rollback_prepared_updates(&mut prepared, state).await?;
    return Err(confirmed_rollback_error(error, confirmed));
  }
  // Keep the aggregate status Updating while candidates become visible. The
  // proxy therefore continues to select the retained generation, and Docker
  // health events cannot race the reconciler's final readiness decision.
  for replica in &mut prepared {
    if let Err(error) =
      activate_candidate_slots(&mut replica.candidate.slots, state).await
    {
      let confirmed = rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(confirmed_rollback_error(error, confirmed));
    }
  }
  if let Err(error) = revalidate_prepared_candidates(&mut prepared, state).await
  {
    let confirmed = rollback_committed_update(
      cargo,
      &mut prepared,
      &previous_attachments,
      state,
    )
    .await?;
    return Err(confirmed_rollback_error(error, confirmed));
  }
  match snapshot_prepared_candidate_readiness(cargo, &mut prepared, state).await
  {
    Ok(true) => {}
    Ok(false) => {
      rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(candidate_readiness_error(key, "promotion snapshot"));
    }
    Err(error) => {
      let confirmed = rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(confirmed_rollback_error(error, confirmed));
    }
  }
  let status_result = async {
    if any_healthcheck {
      lifecycle::set_health(key, &ObjPsHealthStatusKind::Healthy, state)
        .await?;
    }
    ObjPsStatusDb::update_actual_status_owned(
      key,
      &ObjPsStatusKind::Start,
      Some(state.operation.owner()),
      state.lease.clone(),
      &state.inner.pool,
    )
    .await
  }
  .await;
  if let Err(error) = status_result {
    let confirmed = rollback_committed_update(
      cargo,
      &mut prepared,
      &previous_attachments,
      state,
    )
    .await?;
    return Err(confirmed_rollback_error(error, confirmed));
  }
  match snapshot_prepared_candidate_readiness(cargo, &mut prepared, state).await
  {
    Ok(true) => {}
    Ok(false) => {
      rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(candidate_readiness_error(key, "status commit"));
    }
    Err(error) => {
      let confirmed = rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(confirmed_rollback_error(error, confirmed));
    }
  }
  for action in promotion_actions(any_healthcheck) {
    state.emit_normal_native_action_sync(cargo, action).await;
  }
  ntex::time::sleep(ROUTE_HANDOFF_GRACE).await;
  let handoff_ready =
    snapshot_prepared_candidate_readiness(cargo, &mut prepared, state).await;
  let status = ObjPsStatusDb::read_by_pk(key, &state.inner.pool).await;
  match (handoff_ready, status) {
    (Ok(true), Ok(status))
      if status.actual == ObjPsStatusKind::Start.to_string() => {}
    (Err(error), _) | (_, Err(error)) => {
      let confirmed = rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(confirmed_rollback_error(error, confirmed));
    }
    _ => {
      rollback_committed_update(
        cargo,
        &mut prepared,
        &previous_attachments,
        state,
      )
      .await?;
      return Err(candidate_readiness_error(key, "route handoff"));
    }
  }
  let mut cleanup_failed = false;
  for replica in &prepared {
    if let Err(error) = delete_slots(&replica.old, state).await {
      log::error!(
        "Cargo {} replica {} is ready but its retained generation could not be removed: {error}",
        cargo.spec.cargo_key,
        replica.task.key
      );
      cleanup_failed = true;
      continue;
    }
    if let Err(error) =
      remove_stale_mappings(&replica.task, &replica.candidate, state).await
    {
      log::error!(
        "Cargo {} replica {} is ready but stale mappings could not be removed: {error}",
        cargo.spec.cargo_key,
        replica.task.key
      );
      cleanup_failed = true;
    }
  }
  rollback_result(cleanup_failed)
}

/// Delete Cargo processes on this node (or all nodes when requested).
pub async fn delete_instances(
  key: &str,
  all: bool,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  ensure_current(state).await?;
  let cargo = CargoDb::transform_read_by_pk(key, &state.inner.pool).await?;
  let node_name = state.inner.config.hostname.clone();
  let mut filter = GenericFilter::new();
  if !all {
    filter = filter.r#where("node_name", GenericClause::Eq(node_name.clone()));
  }
  let processes =
    ProcessDb::read_by_kind_key(key, Some(filter), &state.inner.pool).await?;
  let mut remote_nodes = HashSet::new();
  let mut local = Vec::new();
  for process in processes {
    if process.node_name == node_name {
      local.push(process);
    } else {
      remote_nodes.insert(process.node_name);
    }
  }
  local.sort_by_key(|process| {
    let role = process_identity(process)
      .map(|identity| identity.role)
      .unwrap_or(CargoReplicaProcessRole::App);
    match role {
      CargoReplicaProcessRole::App => 0,
      CargoReplicaProcessRole::Init => 1,
      CargoReplicaProcessRole::Sandbox => 2,
    }
  });
  for process in local {
    validate_target(
      &cargo,
      state.operation.incarnation_key,
      &process.key,
      state,
    )
    .await?;
    lifecycle::delete_instance(
      &process.key,
      Some(RemoveContainerOptions {
        force: true,
        ..Default::default()
      }),
      state,
    )
    .await?;
  }
  for remote_node in remote_nodes {
    ensure_current(state).await?;
    let node = NodeDb::read_by_pk(&remote_node, &state.inner.pool).await?;
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: node.endpoint,
      ssl: None,
      version: Some(node.version),
    })?;
    client
      .delete_node_cargo_operation(&DeleteNodeCargoOperationParams {
        cargo_key: key.to_owned(),
        operation_key: state.operation.key,
        incarnation_key: state.operation.incarnation_key,
        spec_key: state.operation.spec_key,
      })
      .await
      .map_err(|_| {
        RuntimeError::unconfirmed(IoError::interrupted(
          "Cargo remote execution",
          "Node did not confirm deletion of the accepted Cargo runtime",
        ))
      })?;
  }
  Ok(())
}

/// Delete Cargo runtime and desired state.
pub(crate) async fn delete(
  key: &str,
  state: &CargoRuntimeContext,
) -> IoResult<()> {
  // The coordinator atomically deletes the live definition and completes the
  // operation only after every node acknowledges runtime removal.
  delete_instances(key, true, state).await
}

#[cfg(test)]
mod tests {
  use bollard_next::models::{
    ContainerConfig, ContainerInspectResponse, ContainerState, Health,
    HealthConfig, HealthStatusEnum,
  };
  use nanocl_stubs::process::ProcessKind;

  use crate::utils::container::cargo_compiler::{
    LABEL_CONTAINER, LABEL_ESSENTIAL, LABEL_REPLICA, LABEL_REPLICA_ORDINAL,
    LABEL_ROLE,
  };

  use super::*;

  #[test]
  fn start_action_unpauses_by_flag_or_status_and_starts_stopped_processes() {
    use ProcessStartAction::{AlreadyRunning, Start, Unpause};
    use bollard_next::models::ContainerStateStatusEnum::{
      EXITED, PAUSED, RUNNING,
    };

    for (running, paused, status, expected) in [
      (Some(true), Some(true), None, Unpause),
      (Some(true), None, Some(PAUSED), Unpause),
      (None, None, Some(PAUSED), Unpause),
      (Some(true), Some(false), Some(RUNNING), AlreadyRunning),
      (Some(false), Some(false), Some(EXITED), Start),
      (None, None, None, Start),
    ] {
      let inspected = ContainerInspectResponse {
        state: Some(ContainerState {
          running,
          paused,
          status,
          ..Default::default()
        }),
        ..Default::default()
      };
      assert_eq!(process_start_action(&inspected), expected);
    }
    assert_eq!(
      process_start_action(&ContainerInspectResponse::default()),
      Start
    );
  }

  #[test]
  fn unpause_errors_require_a_fresh_running_observation_of_the_same_process() {
    use bollard_next::errors::Error as DockerError;

    let response = |status_code| DockerError::DockerResponseServerError {
      status_code,
      message: "unpause failed".into(),
    };
    let mut observed = ContainerInspectResponse {
      id: Some("owned-id".to_owned()),
      state: Some(ContainerState {
        running: Some(true),
        status: Some(ContainerStateStatusEnum::RUNNING),
        ..Default::default()
      }),
      ..Default::default()
    };
    for error in [
      response(409),
      response(500),
      DockerError::RequestTimeoutError,
    ] {
      assert!(
        settle_unpause_error("owned-id", error, Ok(observed.clone())).is_ok()
      );
    }
    assert!(!unpause_confirmed("other-id", &observed));
    for status in [
      Some(ContainerStateStatusEnum::RESTARTING),
      Some(ContainerStateStatusEnum::PAUSED),
      None,
    ] {
      observed.state.as_mut().unwrap().status = status;
      assert!(!unpause_confirmed("owned-id", &observed));
    }
    let state = observed.state.as_mut().unwrap();
    state.status = Some(ContainerStateStatusEnum::RUNNING);
    state.paused = Some(true);
    for (status, uncertain) in [(409, false), (500, true)] {
      let error = settle_unpause_error(
        "owned-id",
        response(status),
        Ok(observed.clone()),
      )
      .unwrap_err();
      assert_eq!(RuntimeError::is_uncertain(&error), uncertain);
    }
    for status in [409, 500] {
      let unavailable = CargoRuntimeError::candidate(IoError::interrupted(
        "InspectCargoProcess",
        "inspection failed",
      ));
      let error =
        settle_unpause_error("owned-id", response(status), Err(unavailable))
          .unwrap_err();
      assert!(RuntimeError::is_uncertain(&error));
    }
  }

  pub(super) fn declared_container(
    name: &str,
    essential: bool,
  ) -> ContainerSpec {
    ContainerSpec {
      name: name.to_owned(),
      essential,
      secrets: Vec::new(),
      image_pull_secret: None,
      image_pull_policy: ImagePullPolicy::default(),
      container_config: DockerConfig::default(),
    }
  }

  pub(super) fn readiness_cargo(replicas: usize) -> Cargo {
    let mut cargo = Cargo::default();
    cargo.spec.replicas = replicas;
    cargo.spec.containers = vec![
      declared_container("api", true),
      declared_container("metrics", false),
    ];
    cargo
  }

  pub(super) fn topology_cargo(
    app_count: usize,
    init_count: usize,
    network_mode: Option<&str>,
  ) -> Cargo {
    let mut cargo = Cargo::default();
    cargo.spec.network_mode =
      network_mode.map(|mode| CargoNetworkMode::new(mode).unwrap());
    cargo.spec.containers = (0..app_count)
      .map(|index| declared_container(&format!("app-{index}"), true))
      .collect();
    cargo.spec.init_containers = (0..init_count)
      .map(|index| declared_container(&format!("init-{index}"), true))
      .collect();
    cargo
  }

  fn compilable_topology_cargo(
    app_count: usize,
    init_count: usize,
    network_mode: Option<&str>,
  ) -> Cargo {
    let mut cargo = topology_cargo(app_count, init_count, network_mode);
    for container in cargo
      .spec
      .containers
      .iter_mut()
      .chain(&mut cargo.spec.init_containers)
    {
      container.container_config.image = Some("example/app:1".to_owned());
    }
    cargo
  }

  fn compiler_runtime() -> CargoRuntimeMetadata<'static> {
    CargoRuntimeMetadata {
      cargo_key: "global.demo",
      namespace: "global",
      replica_id: "7a9778c5-6e52-49a0-99f8-b63bb15a4337",
      replica_ordinal: 0,
      node_name: "node-a",
      node_address: "10.0.0.12",
    }
  }

  fn config_network_mode(config: &DockerConfig) -> Option<&str> {
    config
      .host_config
      .as_ref()
      .and_then(|host| host.network_mode.as_deref())
  }

  pub(super) fn readiness_process(
    replica: uuid::Uuid,
    process_name: &str,
    role: &str,
    logical_name: &str,
    essential: bool,
    running: bool,
    health: Option<HealthStatusEnum>,
  ) -> Process {
    let healthcheck = health.map(|_| HealthConfig {
      test: Some(vec!["CMD".to_owned(), "true".to_owned()]),
      ..Default::default()
    });
    Process {
      key: uuid::Uuid::new_v4().to_string(),
      created_at: chrono::Utc::now().naive_utc(),
      updated_at: chrono::Utc::now().naive_utc(),
      name: process_name.to_owned(),
      kind: ProcessKind::Cargo,
      node_name: "node-a".to_owned(),
      kind_key: "global.api".to_owned(),
      ip_address: None,
      data: ContainerInspectResponse {
        config: Some(ContainerConfig {
          healthcheck,
          labels: Some(HashMap::from([
            (LABEL_REPLICA.to_owned(), replica.to_string()),
            (LABEL_REPLICA_ORDINAL.to_owned(), "0".to_owned()),
            (LABEL_ROLE.to_owned(), role.to_owned()),
            (LABEL_CONTAINER.to_owned(), logical_name.to_owned()),
            (LABEL_ESSENTIAL.to_owned(), essential.to_string()),
          ])),
          ..Default::default()
        }),
        state: Some(ContainerState {
          running: Some(running),
          health: health.map(|status| Health {
            status: Some(status),
            ..Default::default()
          }),
          ..Default::default()
        }),
        ..Default::default()
      },
    }
  }

  pub(super) fn ready_replica_processes(replica: uuid::Uuid) -> Vec<Process> {
    vec![
      readiness_process(
        replica,
        "global.api-sandbox.c",
        "sandbox",
        SANDBOX_LOGICAL_NAME,
        true,
        true,
        None,
      ),
      readiness_process(
        replica,
        "global.api-api.c",
        "app",
        "api",
        true,
        true,
        None,
      ),
    ]
  }

  fn naming_fixture() -> (Cargo, CargoReplicaTask) {
    let mut cargo = Cargo {
      namespace_name: "global".to_owned(),
      ..Default::default()
    };
    cargo.spec.name = "deploy-example".to_owned();
    let task = CargoReplicaTask {
      key: uuid::Uuid::nil(),
      ordinal: 0,
    };
    (cargo, task)
  }

  fn assert_process_name(
    cargo: &Cargo,
    task: &CargoReplicaTask,
    role: CargoReplicaProcessRole,
    logical_name: &str,
    prefix: &str,
    suffix: &str,
    pending: bool,
  ) -> String {
    let name = process_name(cargo, task, role, logical_name, pending);
    let identity_prefix = prefix;
    let runtime_suffix = format!("{suffix}{CARGO_PROCESS_SUFFIX}");
    let short_id = name
      .strip_prefix(identity_prefix)
      .and_then(|value| value.strip_suffix(&runtime_suffix))
      .unwrap_or_else(|| {
        panic!(
          "runtime name {name:?} does not match {identity_prefix:?} and {runtime_suffix:?}"
        )
      });
    assert_eq!(short_id.len(), 6);
    assert!(short_id.chars().all(|value| value.is_ascii_alphanumeric()));
    name
  }

  #[test]
  fn process_name_composes_reserved_role_and_lifecycle_suffixes() {
    let (cargo, task) = naming_fixture();
    for (role, logical_name, prefix, role_suffix) in [
      (
        CargoReplicaProcessRole::Sandbox,
        SANDBOX_LOGICAL_NAME,
        "global.deploy-example-r0-sandbox-",
        "",
      ),
      (
        CargoReplicaProcessRole::App,
        "api",
        "global.deploy-example-r0-api-",
        "",
      ),
      (
        CargoReplicaProcessRole::Init,
        "migrate",
        "global.deploy-example-r0-migrate-",
        ".init",
      ),
    ] {
      assert_process_name(
        &cargo,
        &task,
        role,
        logical_name,
        prefix,
        role_suffix,
        false,
      );
      assert_process_name(
        &cargo,
        &task,
        role,
        logical_name,
        prefix,
        &format!("{role_suffix}.candidate"),
        true,
      );
    }
  }

  #[test]
  fn process_names_use_safe_bounded_container_names() {
    let (cargo, task) = naming_fixture();
    for (logical_name, expected) in [
      ("web-api", "web-api"),
      ("Worker.v2_1", "Worker.v2_1"),
      ("../web / worker\\beta\t", "web-worker-beta"),
      (" \t../...", "container"),
      ("服务", "container"),
      ("api😀worker", "api-worker"),
      ("api.candidate.c", "api.candidate.c"),
    ] {
      let name = assert_process_name(
        &cargo,
        &task,
        CargoReplicaProcessRole::App,
        logical_name,
        &format!("global.deploy-example-r0-{expected}-"),
        "",
        false,
      );
      assert!(name.chars().all(|character| {
        character.is_ascii_alphanumeric()
          || matches!(character, '.' | '_' | '-')
      }));
      assert!(!is_rollout_process_name(&name));
    }

    let logical_name = "a".repeat(128);
    let expected = "a".repeat(32);
    assert_process_name(
      &cargo,
      &task,
      CargoReplicaProcessRole::App,
      &logical_name,
      &format!("global.deploy-example-r0-{expected}-"),
      "",
      false,
    );
    let logical_name = format!("{}-tail", "a".repeat(31));
    let expected = "a".repeat(31);
    assert_process_name(
      &cargo,
      &task,
      CargoReplicaProcessRole::Init,
      &logical_name,
      &format!("global.deploy-example-r0-{expected}-"),
      ".init.candidate",
      true,
    );
  }

  #[test]
  fn needs_sandbox_matches_application_count_and_cargo_network_mode() {
    for (app_count, network_mode, expected) in [
      (1, None, false),
      (1, Some("private"), false),
      (1, Some("none"), false),
      (1, Some("host"), false),
      (2, None, true),
      (2, Some("private"), true),
      (2, Some("none"), true),
      (2, Some("host"), false),
    ] {
      let cargo = topology_cargo(app_count, 0, network_mode);
      assert_eq!(
        needs_sandbox(&cargo),
        expected,
        "unexpected sandbox decision for {app_count} applications and Cargo network mode {network_mode:?}"
      );
    }
  }

  #[test]
  fn needs_sandbox_ignores_init_container_count() {
    for init_count in [0, 3] {
      assert!(!needs_sandbox(&topology_cargo(1, init_count, None)));
      assert!(needs_sandbox(&topology_cargo(2, init_count, None)));
    }
  }

  #[test]
  fn needs_sandbox_counts_applications_with_container_network_escapes() {
    for network_mode in ["host", "none"] {
      let mut cargo = topology_cargo(2, 0, None);
      cargo.spec.containers[1]
        .container_config
        .host_config
        .get_or_insert_default()
        .network_mode = Some(network_mode.to_owned());

      assert!(
        needs_sandbox(&cargo),
        "an application using {network_mode:?} must still count toward Cargo topology"
      );
    }
  }

  #[test]
  fn runtime_sandbox_compilation_uses_the_desired_topology() {
    for (app_count, init_count, network_mode, expected) in [
      (1, 0, None, false),
      (1, 2, None, false),
      (2, 0, None, true),
      (2, 2, None, true),
      (2, 0, Some("host"), false),
      (1, 0, Some("none"), false),
      (2, 0, Some("none"), true),
    ] {
      let cargo =
        compilable_topology_cargo(app_count, init_count, network_mode);
      assert_eq!(
        compile_sandbox_config_base(
          &cargo,
          DEFAULT_SANDBOX_IMAGE,
          compiler_runtime(),
          "172.18.0.1",
        )
        .unwrap()
        .is_some(),
        expected,
        "unexpected sandbox config selection for {app_count} apps, {init_count} init containers, and Cargo network mode {network_mode:?}"
      );
    }

    let mut cargo = compilable_topology_cargo(2, 0, None);
    for override_mode in ["host", "none"] {
      cargo.spec.containers[1]
        .container_config
        .host_config
        .get_or_insert_default()
        .network_mode = Some(override_mode.to_owned());
      assert!(
        compile_sandbox_config_base(
          &cargo,
          DEFAULT_SANDBOX_IMAGE,
          compiler_runtime(),
          "172.18.0.1",
        )
        .unwrap()
        .is_some()
      );
    }
  }

  #[test]
  fn runtime_application_compilation_selects_direct_or_shared_ownership() {
    let ports = HashMap::from([(
      "8080/tcp".to_owned(),
      Some(vec![bollard_next::models::PortBinding {
        host_ip: Some("0.0.0.0".to_owned()),
        host_port: Some("8080".to_owned()),
      }]),
    )]);
    let mut direct = compilable_topology_cargo(1, 0, Some("private"));
    direct.spec.port_bindings = Some(ports.clone());
    let direct_config = compile_declared_config(
      &direct,
      &direct.spec.containers[0],
      CargoReplicaProcessRole::App,
      None,
      compiler_runtime(),
      "172.18.0.1",
    )
    .unwrap();
    assert_eq!(config_network_mode(&direct_config), Some("private"));
    assert_eq!(
      direct_config
        .host_config
        .as_ref()
        .and_then(|host| host.port_bindings.as_ref()),
      Some(&ports)
    );
    assert!(
      direct_config
        .exposed_ports
        .as_ref()
        .is_some_and(|ports| ports.contains(&"8080/tcp".to_owned()))
    );

    let mut shared = compilable_topology_cargo(2, 0, Some("private"));
    shared.spec.port_bindings = Some(ports);
    let shared_config = compile_declared_config(
      &shared,
      &shared.spec.containers[0],
      CargoReplicaProcessRole::App,
      Some("sandbox-docker-id"),
      compiler_runtime(),
      "172.18.0.1",
    )
    .unwrap();
    assert_eq!(
      config_network_mode(&shared_config),
      Some("container:sandbox-docker-id")
    );
    assert!(
      shared_config
        .host_config
        .as_ref()
        .and_then(|host| host.port_bindings.as_ref())
        .is_none()
    );
    assert!(shared_config.exposed_ports.is_none());
  }

  #[test]
  fn runtime_projects_hostname_and_dns_only_to_long_running_network_owners() {
    let gateway = "10.42.0.1";
    let cargo_dns = vec!["$$INTERNAL_GATEWAY".to_owned()];

    let mut direct = compilable_topology_cargo(1, 1, Some("private"));
    direct.spec.hostname = Some("api".to_owned());
    direct.spec.dns = Some(cargo_dns.clone());
    direct.spec.init_containers[0].container_config.hostname =
      Some("migrate".to_owned());
    direct.spec.init_containers[0]
      .container_config
      .host_config
      .get_or_insert_default()
      .dns = Some(vec!["8.8.8.8".to_owned()]);

    let direct_app = compile_declared_config(
      &direct,
      &direct.spec.containers[0],
      CargoReplicaProcessRole::App,
      None,
      compiler_runtime(),
      gateway,
    )
    .unwrap();
    assert_eq!(direct_app.hostname.as_deref(), Some("api"));
    assert_eq!(
      direct_app.host_config.unwrap().dns,
      Some(vec![gateway.to_owned()])
    );

    let direct_init = compile_declared_config(
      &direct,
      &direct.spec.init_containers[0],
      CargoReplicaProcessRole::Init,
      None,
      compiler_runtime(),
      gateway,
    )
    .unwrap();
    assert_eq!(direct_init.hostname.as_deref(), Some("migrate"));
    assert_eq!(
      direct_init.host_config.unwrap().dns,
      Some(vec!["8.8.8.8".to_owned()])
    );

    let mut shared = compilable_topology_cargo(2, 1, Some("private"));
    shared.spec.hostname = Some("api".to_owned());
    shared.spec.dns = Some(cargo_dns);
    let sandbox = compile_sandbox_config_base(
      &shared,
      DEFAULT_SANDBOX_IMAGE,
      compiler_runtime(),
      gateway,
    )
    .unwrap()
    .unwrap();
    assert_eq!(sandbox.hostname.as_deref(), Some("api"));
    assert_eq!(
      sandbox.host_config.unwrap().dns,
      Some(vec![gateway.to_owned()])
    );

    for declared in &shared.spec.containers {
      let config = compile_declared_config(
        &shared,
        declared,
        CargoReplicaProcessRole::App,
        Some("sandbox-docker-id"),
        compiler_runtime(),
        gateway,
      )
      .unwrap();
      assert!(config.hostname.is_none());
      assert!(config.host_config.unwrap().dns.is_none());
    }

    shared.spec.containers[1]
      .container_config
      .host_config
      .get_or_insert_default()
      .network_mode = Some("host".to_owned());
    let escaped = compile_declared_config(
      &shared,
      &shared.spec.containers[1],
      CargoReplicaProcessRole::App,
      Some("sandbox-docker-id"),
      compiler_runtime(),
      gateway,
    )
    .unwrap();
    assert!(escaped.hostname.is_none());
    assert!(escaped.host_config.unwrap().dns.is_none());

    let mut host = compilable_topology_cargo(2, 0, Some("host"));
    host.spec.hostname = Some("api".to_owned());
    host.spec.dns = Some(vec!["1.1.1.1".to_owned()]);
    assert!(
      compile_sandbox_config_base(
        &host,
        DEFAULT_SANDBOX_IMAGE,
        compiler_runtime(),
        gateway,
      )
      .unwrap()
      .is_none()
    );
    for declared in &host.spec.containers {
      let config = compile_declared_config(
        &host,
        declared,
        CargoReplicaProcessRole::App,
        None,
        compiler_runtime(),
        gateway,
      )
      .unwrap();
      assert_eq!(config.hostname.as_deref(), Some("api"));
      assert_eq!(
        config.host_config.unwrap().dns,
        Some(vec!["1.1.1.1".to_owned()])
      );
    }
  }

  #[test]
  fn runtime_init_compilation_is_direct_and_never_projects_cargo_ports() {
    for app_count in [1, 2] {
      let mut cargo = compilable_topology_cargo(app_count, 1, Some("private"));
      cargo.spec.port_bindings = Some(HashMap::from([(
        "8080/tcp".to_owned(),
        Some(vec![bollard_next::models::PortBinding {
          host_ip: Some("0.0.0.0".to_owned()),
          host_port: Some("8080".to_owned()),
        }]),
      )]));
      let config = compile_declared_config(
        &cargo,
        &cargo.spec.init_containers[0],
        CargoReplicaProcessRole::Init,
        None,
        compiler_runtime(),
        "172.18.0.1",
      )
      .unwrap();
      assert_eq!(config_network_mode(&config), Some("private"));
      assert!(
        config
          .host_config
          .as_ref()
          .and_then(|host| host.port_bindings.as_ref())
          .is_none()
      );
      assert!(config.exposed_ports.is_none());
    }

    let mut cargo = compilable_topology_cargo(2, 1, Some("private"));
    for override_mode in ["host", "none"] {
      cargo.spec.init_containers[0]
        .container_config
        .host_config
        .get_or_insert_default()
        .network_mode = Some(override_mode.to_owned());
      let config = compile_declared_config(
        &cargo,
        &cargo.spec.init_containers[0],
        CargoReplicaProcessRole::Init,
        None,
        compiler_runtime(),
        "172.18.0.1",
      )
      .unwrap();
      assert_eq!(config_network_mode(&config), Some(override_mode));
    }
  }

  #[test]
  fn process_lifecycle_renames_change_only_reserved_suffixes() {
    for (active, candidate, retained) in [
      (
        "global.foo-r0-api-a1B2c3.c",
        "global.foo-r0-api-a1B2c3.candidate.c",
        "global.foo-r0-api-a1B2c3.tmp.c",
      ),
      (
        "global.foo-r0-migrate-d4E5f6.init.c",
        "global.foo-r0-migrate-d4E5f6.init.candidate.c",
        "global.foo-r0-migrate-d4E5f6.init.tmp.c",
      ),
      (
        "global.foo-r0-sandbox-g7H8i9.c",
        "global.foo-r0-sandbox-g7H8i9.candidate.c",
        "global.foo-r0-sandbox-g7H8i9.tmp.c",
      ),
      (
        "global.foo-r0-2deaf4196297fb9d-yY03yU.c",
        "global.foo-r0-2deaf4196297fb9d-yY03yU.candidate.c",
        "global.foo-r0-2deaf4196297fb9d-yY03yU.tmp.c",
      ),
    ] {
      assert_eq!(with_lifecycle_suffix(active, "candidate"), candidate);
      assert_eq!(without_candidate_suffix(candidate).as_deref(), Some(active));
      assert_eq!(with_lifecycle_suffix(active, "tmp"), retained);
      assert!(is_candidate_process_name(candidate));
      assert!(is_retained_process_name(retained));
    }
  }

  #[test]
  fn declaration_positions_are_zero_based_within_each_container_role() {
    let mut cargo = Cargo::default();
    cargo.spec.cargo_key = "global.api".to_owned();
    cargo.spec.init_containers = vec![
      declared_container("prepare", true),
      declared_container("migrate", true),
    ];
    cargo.spec.containers = vec![
      declared_container("api", true),
      declared_container("worker", true),
    ];

    assert_eq!(
      declared_container_position(
        &cargo,
        &cargo.spec.init_containers[1],
        CargoReplicaProcessRole::Init,
      )
      .unwrap(),
      1
    );
    assert_eq!(
      declared_container_position(
        &cargo,
        &cargo.spec.containers[1],
        CargoReplicaProcessRole::App,
      )
      .unwrap(),
      1
    );
    assert!(
      declared_container_position(
        &cargo,
        &cargo.spec.containers[0],
        CargoReplicaProcessRole::Sandbox,
      )
      .is_err()
    );
  }

  #[test]
  fn runtime_cleanup_orders_applications_before_sandbox() {
    assert_eq!(
      RUNTIME_DELETION_ORDER,
      [
        CargoReplicaProcessRole::App,
        CargoReplicaProcessRole::Init,
        CargoReplicaProcessRole::Sandbox,
      ]
    );
  }

  #[test]
  fn missing_process_requires_positive_docker_absence() {
    assert!(!docker_reports_missing(
      &Ok::<_, bollard_next::errors::Error>(())
    ));
    for status_code in [304, 403, 404, 500] {
      let result =
        Err::<(), _>(bollard_next::errors::Error::DockerResponseServerError {
          status_code,
          message: "inspect result".to_owned(),
        });
      assert_eq!(docker_reports_missing(&result), status_code == 404);
    }
  }

  #[test]
  fn restarting_previous_runtime_allows_repair_but_not_rollback_confirmation() {
    let mut runtime = ContainerInspectResponse::default();
    assert_eq!(previous_running_state(&runtime), None);
    for running in [None, Some(false), Some(true)] {
      runtime.state = Some(ContainerState {
        running,
        restarting: Some(true),
        ..Default::default()
      });
      assert_eq!(previous_running_state(&runtime), Some(true));
      assert_eq!(observed_running_state(&runtime), None);
    }
    runtime.state = Some(ContainerState::default());
    assert_eq!(previous_running_state(&runtime), None);
  }

  #[test]
  fn previous_snapshot_failure_is_terminal_only_after_prior_rollback() {
    let error = previous_snapshot_error(CargoRuntimeError::candidate(
      IoError::interrupted("InspectCargoProcess", "read failed"),
    ));
    assert_eq!(error.context(), Some("Cargo update preflight"));
    assert_eq!(error.inner.to_string(), "read failed");
    assert!(!RuntimeError::is_uncertain(&error));
    let error = confirmed_rollback_error(error, false);
    assert_eq!(error.context(), Some("Cargo rollback"));
    assert!(RuntimeError::is_uncertain(&error));
  }

  #[test]
  fn previous_runtime_snapshot_distinguishes_absence_from_lost_ids() {
    assert!(previous_runtime_matches_ids(
      &CargoPreviousRuntime::Absent,
      []
    ));
    assert!(!previous_runtime_matches_ids(
      &CargoPreviousRuntime::Absent,
      ["untracked"]
    ));
    let stopped = CargoPreviousRuntime::Observed(HashMap::from([(
      "old".to_owned(),
      false,
    )]));
    assert!(previous_runtime_matches_ids(&stopped, ["old"]));
    assert!(!previously_running(&stopped, "old"));
    assert!(!previous_runtime_matches_ids(&stopped, []));
    assert!(!previous_runtime_matches_ids(&stopped, ["replacement"]));
    assert!(!previous_runtime_matches_ids(
      &CargoPreviousRuntime::Observed(HashMap::new()),
      []
    ));
    let running =
      CargoPreviousRuntime::Observed(HashMap::from([("old".to_owned(), true)]));
    assert!(previously_running(&running, "old"));
  }

  #[test]
  fn prior_running_snapshot_requires_explicit_stable_observation() {
    let mut runtime = ContainerInspectResponse::default();
    assert_eq!(observed_running_state(&runtime), None);
    runtime.state = Some(ContainerState::default());
    assert_eq!(observed_running_state(&runtime), None);
    for running in [false, true] {
      runtime.state = Some(ContainerState {
        running: Some(running),
        ..Default::default()
      });
      assert_eq!(observed_running_state(&runtime), Some(running));
      runtime.state.as_mut().unwrap().restarting = Some(true);
      assert_eq!(observed_running_state(&runtime), None);
    }
  }

  #[test]
  fn prior_absence_rejects_orphaned_or_unidentified_runtime() {
    let replica = uuid::Uuid::new_v4();
    let other = uuid::Uuid::new_v4();
    assert!(replica_absent_from_inventory(replica, [], []));
    assert!(replica_absent_from_inventory(
      replica,
      [Some(other)],
      [Some(other)]
    ));
    for uncertain in [Some(replica), None] {
      assert!(!replica_absent_from_inventory(replica, [uncertain], []));
      assert!(!replica_absent_from_inventory(replica, [], [uncertain]));
    }
  }

  #[test]
  fn confirmed_rollback_requires_tracked_candidate_and_previous_runtime() {
    let error = CargoRuntimeError::candidate(IoError::interrupted(
      "renamed runtime check",
      "unknown candidate observation",
    ));
    assert!(RuntimeError::is_uncertain(&error));
    assert!(rollback_can_resolve_candidate_failure(&error, true, true));
    assert!(!rollback_can_resolve_candidate_failure(&error, false, true));
    assert!(!rollback_can_resolve_candidate_failure(&error, true, false));
    let error = IoError::interrupted("InspectCargoProcess", "unknown outcome");
    assert!(!rollback_can_resolve_candidate_failure(&error, true, true));
    let error = RuntimeError::unconfirmed(error);
    assert!(RuntimeError::is_uncertain(&error));
    assert!(!rollback_can_resolve_candidate_failure(&error, true, true));
  }

  #[test]
  fn aggregate_rollback_normalizes_only_confirmed_local_failures() {
    use bollard_next::errors::Error as DockerError;
    let candidate_error = || {
      CargoRuntimeError::candidate(
        DockerError::RequestTimeoutError
          .map_err_context(|| "InspectCargoProcess"),
      )
    };
    let error = confirmed_rollback_error(candidate_error(), true);
    assert_eq!(error.context(), Some("Cargo update rolled back"));
    assert_eq!(error.inner.kind(), std::io::ErrorKind::InvalidData);
    assert!(matches!(
      error
        .inner
        .get_ref()
        .and_then(|error| error.downcast_ref::<DockerError>()),
      Some(DockerError::RequestTimeoutError)
    ));
    assert!(!RuntimeError::is_uncertain(&error));
    // Includes missing prior slots and the candidate-preserving liveness path.
    let error = confirmed_rollback_error(candidate_error(), false);
    assert_eq!(error.context(), Some("Cargo rollback"));
    assert!(RuntimeError::is_uncertain(&error));
    let error = RuntimeError::unconfirmed(IoError::interrupted(
      "CreateProcess",
      "untracked outcome",
    ));
    let error = confirmed_rollback_error(error, true);
    assert_eq!(error.context(), Some("CreateProcess"));
    assert!(RuntimeError::is_uncertain(&error));
  }

  #[test]
  fn confirmed_rollback_preserves_readiness_failure_evidence() {
    for confirmed in [true, false] {
      for error in [
        CargoRuntimeError::readiness_exit("web", "candidate-web"),
        CargoRuntimeError::readiness_unhealthy("web", "candidate-web"),
        CargoRuntimeError::readiness_timeout(vec![
          ("web".to_owned(), "candidate-web".to_owned()),
          ("worker".to_owned(), "candidate-worker".to_owned()),
        ]),
      ] {
        let evidence = error.to_string();
        let error = confirmed_rollback_error(error, confirmed);
        assert_eq!(RuntimeError::is_uncertain(&error), !confirmed);
        if confirmed {
          assert_eq!(error.to_string(), evidence);
          assert!(CargoRuntimeError::get(&error).is_some());
        } else {
          assert_eq!(error.context(), Some("Cargo rollback"));
        }
      }
    }
  }

  #[test]
  fn aggregate_rollback_without_evidence_keeps_terminal_errors_pending() {
    for context in ["CargoReadiness", "NodeDb", "Cargo process rejection"] {
      let error = confirmed_rollback_error(
        IoError::interrupted(context, "otherwise terminal failure"),
        false,
      );
      assert_eq!(error.context(), Some("Cargo rollback"));
      assert!(RuntimeError::is_uncertain(&error));
    }
  }

  #[test]
  fn rollback_cleanup_preserves_a_serving_candidate_until_old_is_safe() {
    assert_eq!(
      rollback_candidate_cleanup(true, false),
      RollbackCandidateCleanup::BeforeRetainedRestart
    );
    assert_eq!(
      rollback_candidate_cleanup(false, true),
      RollbackCandidateCleanup::AfterRouteRefresh
    );
    assert_eq!(
      rollback_candidate_cleanup(false, false),
      RollbackCandidateCleanup::PreserveForLiveness
    );
  }
}
