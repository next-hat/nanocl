use std::io::{self, Write};

use futures::{StreamExt, stream::FuturesUnordered};
use indicatif::{MultiProgress, ProgressBar};
use serde_json::Value;

use nanocl_error::{
  http_client::{HttpClientError, HttpClientResult},
  io::{FromIo, IoError, IoResult},
};
use nanocld_client::stubs::{
  cargo_spec::{CargoSpec, Config},
  generic::{GenericClause, GenericFilter, GenericFilterNsp},
  job::JobPartial,
  resize::{ContainerLimits, ContainerResizeOptions},
  resource::{ResourcePartial, ResourceUpdate},
  secret::{SecretPartial, SecretUpdate},
  statefile::Statefile,
  system::{EventActorKind, NativeEventAction, ObjPsStatusKind},
  vm::{VmResizeOptions, VmResources},
  vm_spec::{VmHostConfig, VmSpecPartial, VmSpecUpdate},
};

use crate::{
  config::CliConfig,
  models::{
    StateApplyOpts, StateCargoReceipt, StateLogsOpts, StateOutput,
    StateOutputEvent, StateRef, VmApplyAction,
  },
  utils::{self, cargo::cargo_spec_from_revision},
};

use super::{
  ArgParseMode, get_nanocl_group, logs::state_logs, parse_build_args,
  parse_state_file_recurr, print_states, read_state_file, remove::state_remove,
  state_item_count,
};

pub(in crate::commands) fn insert_nanocl_group(
  metadata: &Option<serde_json::Value>,
  group: &str,
) -> serde_json::Value {
  match metadata {
    Some(metadata) => {
      let mut metadata = metadata.clone();
      metadata.as_object_mut().unwrap().insert(
        "io.nanocl.group".to_owned(),
        Value::String(group.to_owned()),
      );
      metadata
    }
    None => serde_json::json!({
      "io.nanocl.group": group,
    }),
  }
}

/// Only a daemon 404 means an object is absent; other failures must stop apply.
pub(in crate::commands) fn optional_read<T>(
  result: HttpClientResult<T>,
) -> IoResult<Option<T>> {
  match result {
    Ok(value) => Ok(Some(value)),
    Err(HttpClientError::HttpError(err)) if err.status.as_u16() == 404 => {
      Ok(None)
    }
    Err(err) => Err(err.into()),
  }
}

fn normalize_container_map_keys(config: &mut Config) {
  // These native vectors represent Docker map keys. Canonicalize only the
  // comparison copies; the authored payload and ordered fields stay intact.
  for keys in [&mut config.exposed_ports, &mut config.volumes]
    .into_iter()
    .flatten()
  {
    keys.sort_unstable();
  }
}

// Compare the complete declarations after removing precisely the fields
// supported by Docker update. Never mutate the authored Statefile.
fn take_limits(config: &mut Config) -> ContainerLimits {
  normalize_container_map_keys(config);
  let Some(host) = &mut config.host_config else {
    return ContainerLimits::default();
  };
  let limits = ContainerLimits::from(&*host);
  host.nano_cpus = None;
  host.memory = None;
  host.cpu_shares = None;
  host.cpuset_cpus = None;
  host.pids_limit = None;
  host.memory_swap = None;
  if host == &Default::default() {
    config.host_config = None;
  }
  limits
}

fn resize_request(
  spec: uuid::Uuid,
  run: Option<uuid::Uuid>,
  previous: Vec<ContainerLimits>,
  mut desired: Vec<ContainerLimits>,
) -> IoResult<ContainerResizeOptions> {
  let verify_only = previous == desired;
  for (old, new) in previous.iter().zip(&mut desired) {
    if !verify_only && old == new {
      *new = ContainerLimits::default();
      continue;
    }
    // Docker treats omitted or zero values as "don't change". Do not
    // silently keep an old limit or fall through to replacing a workload.
    if old.nano_cpus.is_some() && new.nano_cpus.is_none()
      || old.memory.is_some() && new.memory.is_none()
      || old.cpu_shares.is_some() && new.cpu_shares.is_none()
      || old.cpuset_cpus.is_some() && new.cpuset_cpus.is_none()
      || old.pids_limit.is_some() && new.pids_limit.is_none()
      || old.memory_swap.is_some() && new.memory_swap.is_none()
    {
      return Err(IoError::invalid_input(
        "Statefile resize",
        "Removing a Docker limit requires an explicit replacement with --reload; use -1 for unlimited PidsLimit or MemorySwap",
      ));
    }
  }
  Ok(ContainerResizeOptions {
    expected_spec_key: spec,
    expected_run_key: run,
    containers: desired,
    verify_only,
  })
}

fn resize_status(
  request: &ContainerResizeOptions,
  saved_key: uuid::Uuid,
) -> IoResult<&'static str> {
  if request.verify_only {
    return Ok("Unchanged");
  }
  // An explicit CLI retry may repair drift on the same revision. A
  // Statefile diff, however, always requires a newly saved revision.
  if saved_key == request.expected_spec_key {
    return Err(IoError::invalid_data(
      "Statefile resize",
      "The daemon did not confirm a new revision. Inspect the resource before retrying",
    ));
  }
  Ok("Resized")
}

pub(super) fn job_resize(
  current: JobPartial,
  desired: &JobPartial,
  spec: uuid::Uuid,
  run: Option<uuid::Uuid>,
) -> IoResult<Option<ContainerResizeOptions>> {
  let mut current = current;
  let mut desired = desired.clone();
  let old = current.containers.iter_mut().map(take_limits).collect();
  let new = desired.containers.iter_mut().map(take_limits).collect();
  if current != desired {
    return Ok(None);
  }
  resize_request(spec, run, old, new).map(Some)
}

pub(super) fn cargo_resize(
  current: &CargoSpec,
  desired: &CargoSpec,
  spec: uuid::Uuid,
) -> IoResult<Option<ContainerResizeOptions>> {
  let mut current = current.clone();
  let mut desired = desired.clone();
  let limits = |s: &mut CargoSpec| {
    s.containers
      .iter_mut()
      .chain(&mut s.init_containers)
      .map(|c| take_limits(&mut c.container_config))
      .collect()
  };
  let old = limits(&mut current);
  let new = limits(&mut desired);
  if current != desired {
    return Ok(None);
  }
  resize_request(spec, None, old, new).map(Some)
}

#[cfg(test)]
fn cargo_specs_match(current: &CargoSpec, desired: &CargoSpec) -> bool {
  matches!(cargo_resize(current, desired, uuid::Uuid::nil()), Ok(Some(request)) if request.verify_only)
}

fn vm_spec_for_comparison(
  desired: &VmSpecPartial,
  current: &VmSpecPartial,
) -> IoResult<VmSpecPartial> {
  utils::state_diff::validate_vm_identity(
    desired.mac_address.as_deref(),
    current.mac_address.as_deref(),
  )?;
  // Creation stores the canonical image path, but PATCH cannot replace the
  // disk. Accept equivalent paths without requiring an unchanged absolute
  // path to still exist on the CLI host.
  if desired.image != current.image
    && !utils::path::resolve_full_path(&desired.image)
      .is_ok_and(|image| image == current.image)
  {
    return Err(IoError::invalid_input(
      "VM specification",
      "Image is immutable; create a new VM to use another disk",
    ));
  }
  // Resolve omitted values only for comparison. PATCH must retain omissions
  // so a concurrent change after this inspect is not overwritten.
  let mut desired = desired.clone();
  desired.image = current.image.clone();
  desired.host_config =
    desired.host_config.or_else(|| current.host_config.clone());
  desired.mac_address = current.mac_address.clone();
  desired.cloud_init = desired.cloud_init.or(current.cloud_init);
  desired.cloud_init_user_data = desired
    .cloud_init_user_data
    .clone()
    .or_else(|| current.cloud_init_user_data.clone());
  desired.console = desired.console.or(current.console);
  if matches!(
    desired.cloud_init_user_data,
    Some(nanocld_client::stubs::vm_spec::VmCloudInitUserData::Reset)
  ) {
    desired.cloud_init_user_data = None;
  }
  Ok(desired)
}

fn vm_apply_action(
  mut current: VmSpecPartial,
  desired: &VmSpecPartial,
  actual: &ObjPsStatusKind,
  reload: bool,
) -> IoResult<VmApplyAction> {
  let declares_resources = desired.host_config.is_some();
  let mut desired = vm_spec_for_comparison(desired, &current)?;
  if reload {
    return Ok(VmApplyAction::Replace);
  }
  // QEMU boots zero-valued resources at their defaults. Resize persists
  // both observed totals, even when only one resource changed.
  let defaults = VmHostConfig::default();
  for host in [&mut current.host_config, &mut desired.host_config]
    .into_iter()
    .flatten()
  {
    if host.cpu == 0 {
      host.cpu = defaults.cpu;
    }
    if host.memory == 0 {
      host.memory = defaults.memory;
    }
  }
  for config in [&mut current.init_container, &mut desired.init_container]
    .into_iter()
    .flatten()
  {
    normalize_container_map_keys(config);
  }
  // Compare the entire normalized declaration except for the two live
  // resources. A change to either boot limit still requires replacement.
  if declares_resources
    && *actual == ObjPsStatusKind::Start
    && let (Some(from), Some(to)) =
      (&mut current.host_config, &desired.host_config)
  {
    let changed = from.cpu != to.cpu || from.memory != to.memory;
    from.cpu = to.cpu;
    from.memory = to.memory;
    if current == desired {
      // QEMU can grow before the SQL revision commits. Check both totals
      // even when the previous Statefile still matches the saved spec.
      let targets = VmResizeOptions {
        cpu: Some(to.cpu),
        memory: Some(to.memory),
        ..Default::default()
      };
      return Ok(if changed {
        VmApplyAction::Resize(targets)
      } else {
        VmApplyAction::Verify(targets)
      });
    }
  } else if current == desired {
    return Ok(VmApplyAction::Unchanged);
  }
  Ok(VmApplyAction::Replace)
}

fn check_vm_resources(
  key: &str,
  options: &VmResizeOptions,
  resources: &VmResources,
) -> IoResult<()> {
  if !resources.persistent {
    return Err(IoError::other(
      "StateApply",
      &format!(
        "VM {key} allocation is not persisted. Check \
         nanocl vm resources {key} before restarting",
      ),
    ));
  }
  if options.cpu != Some(resources.cpu)
    || options.memory != Some(resources.memory)
  {
    return Err(IoError::other(
      "StateApply",
      &format!(
        "VM {key} has {} vCPUs and {} MiB, which differs from the Statefile. \
         Check nanocl vm resources {key} before retrying",
        resources.cpu, resources.memory
      ),
    ));
  }
  Ok(())
}

async fn apply_matching_vm(
  client: &nanocld_client::NanocldClient,
  key: &str,
  actual: &ObjPsStatusKind,
  pg: &ProgressBar,
  summary: &ProgressBar,
  output: Option<&StateOutput>,
) -> IoResult<&'static str> {
  match actual {
    ObjPsStatusKind::Start => Ok("Unchanged"),
    ObjPsStatusKind::Stop => {
      utils::progress::set_state_message(pg, summary, "Starting", output)?;
      utils::process::wait_process_operation(
        key,
        EventActorKind::Vm,
        NativeEventAction::Start,
        client,
        client.start_process_operation("vm", key),
      )
      .await?;
      Ok("Running")
    }
    _ => Err(IoError::other(
      "StateApply",
      &format!(
        "VM {key} has observed status {actual:?}; expected Start or Stop"
      ),
    )),
  }
}

/// A best-effort snapshot after the existing operation has completed. This is
/// reporting, not an additional readiness gate: an unavailable snapshot must
/// not turn a successful operation into a failed deployment.
async fn report_cargo_receipt(
  client: &nanocld_client::NanocldClient,
  key: &str,
  token: &str,
  progress: &MultiProgress,
  output: Option<&StateOutput>,
  wide: bool,
) {
  let inspect = tokio::time::timeout(
    std::time::Duration::from_secs(5),
    client.inspect_cargo(key),
  )
  .await;
  let receipt = match inspect {
    Ok(Ok(inspect)) => {
      Some(utils::state_receipt::cargo_receipt(token, &inspect))
    }
    _ => None,
  };
  if output.is_some() {
    write_cargo_receipt(
      token,
      receipt.as_ref(),
      progress,
      output,
      wide,
      utils::print::terminal_width(),
      &mut io::stdout().lock(),
    );
  } else {
    write_cargo_receipt(
      token,
      receipt.as_ref(),
      progress,
      None,
      wide,
      utils::print::stderr_width(),
      &mut io::stderr(),
    );
  }
}

fn write_cargo_receipt(
  token: &str,
  receipt: Option<&StateCargoReceipt>,
  progress: &MultiProgress,
  output: Option<&StateOutput>,
  wide: bool,
  width: usize,
  writer: &mut impl Write,
) {
  // Receipts are optional observations. Their output must not interrupt later
  // Statefile items or replace an already completed operation's result.
  if let Some(output) = output {
    let _ = output.write_to(
      writer,
      StateOutputEvent::CargoReceipt {
        resource: token,
        status: if receipt.is_some() {
          "observed"
        } else {
          "unavailable"
        },
        receipt,
      },
    );
  } else {
    let line = receipt.map_or_else(
      || format!("  {token}  snapshot unavailable\n    Inspect with nanocl state status"),
      |receipt| utils::state_receipt::format_cargo_receipt(receipt, wide),
    );
    let line = if wide {
      line
    } else {
      wrap_cargo_receipt(&line, width)
    };
    if progress.is_hidden() {
      let _ = writeln!(writer, "{line}");
    } else {
      let _ = progress.println(line);
    }
  }
}

fn wrap_cargo_receipt(text: &str, width: usize) -> String {
  text
    .lines()
    .map(|line| {
      let indent = line.chars().take_while(|ch| *ch == ' ').count();
      utils::print::wrap_lines(line, width, indent)
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// Apply one Cargo using the same operation receipts for Statefiles and plugins.
pub(in crate::commands) async fn apply_cargo(
  client: &nanocld_client::NanocldClient,
  key: &str,
  namespace: &str,
  cargo: &CargoSpec,
  existing: Option<nanocld_client::stubs::cargo::CargoInspect>,
  reload: bool,
  set_message: impl Fn(&str) -> IoResult<()>,
) -> IoResult<&'static str> {
  match existing {
    None => {
      set_message("Creating")?;
      client.create_cargo(cargo, Some(namespace)).await?;
      set_message("Starting")?;
      utils::process::wait_process_operation(
        key,
        EventActorKind::Cargo,
        NativeEventAction::Start,
        client,
        client.start_process_operation("cargo", key),
      )
      .await?;
    }
    Some(inspect) => {
      let cmp = cargo_spec_from_revision(&inspect.spec);
      let resize = if reload {
        None
      } else {
        cargo_resize(&cmp, cargo, inspect.spec.key)?
      };
      if let Some(request) = &resize
        && (!request.verify_only
          || (inspect.status.actual == ObjPsStatusKind::Start
            && request.containers.iter().any(|limits| !limits.is_empty())))
      {
        let label = if request.verify_only {
          "Verifying"
        } else {
          "Resizing"
        };
        set_message(label)?;
        let saved = client.resize_cargo(key, request).await?;
        return resize_status(request, saved.spec_key);
      }
      if resize.is_none() {
        set_message("Updating")?;
        utils::process::wait_process_operation(
          key,
          EventActorKind::Cargo,
          NativeEventAction::Update,
          client,
          client.put_cargo_operation(key, cargo),
        )
        .await?;
        set_message("Updated")?;
      } else {
        match inspect.status.actual {
          ObjPsStatusKind::Start => return Ok("Unchanged"),
          ObjPsStatusKind::Create
          | ObjPsStatusKind::Stop
          | ObjPsStatusKind::Fail
          | ObjPsStatusKind::Finish => {
            set_message("Starting")?;
            utils::process::wait_process_operation(
              key,
              EventActorKind::Cargo,
              NativeEventAction::Start,
              client,
              client.start_process_operation("cargo", key),
            )
            .await?;
          }
          actual => {
            return Err(IoError::other(
              "StateApply",
              &format!(
                "Cargo {key} has observed status {actual:?}; expected a settled Start, Create, Stop, Fail, or Finish status"
              ),
            ));
          }
        }
      }
    }
  }
  Ok("Running")
}

async fn state_apply(
  cli_conf: &CliConfig,
  opts: &StateApplyOpts,
  state_file: &StateRef<Statefile>,
  progress: &MultiProgress,
  summary: &ProgressBar,
  items: &mut Vec<ProgressBar>,
  output: Option<&StateOutput>,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let namespace = state_file.data.namespace.as_deref().unwrap_or("global");
  let nanocl_group = &get_nanocl_group(state_file);
  if let Some(secrets) = &state_file.data.secrets {
    for secret in secrets.iter() {
      let mut secret = secret.to_owned();
      let token = format!("secret/{}", secret.name);
      utils::progress::run_state_step(
        progress,
        summary,
        items,
        &token,
        output,
        None,
        |pg| async move {
          let metadata = insert_nanocl_group(&secret.metadata, nanocl_group);
          secret.metadata = Some(metadata);
          utils::progress::set_state_message(&pg, summary, "Applying", output)?;
          match optional_read(client.inspect_secret(&secret.name).await)? {
            None => {
              client.create_secret(&secret).await?;
              Ok("Created")
            }
            Some(inspect) => {
              let cmp: SecretPartial = inspect.into();
              if cmp != secret {
                let update: SecretUpdate = secret.clone().into();
                client.patch_secret(&secret.name, &update).await?;
                Ok("Updated")
              } else {
                Ok("Unchanged")
              }
            }
          }
        },
      )
      .await?;
    }
  }

  if let Some(jobs) = &state_file.data.jobs {
    for job in jobs.iter() {
      let mut job = job.to_owned();
      let key = job.name.clone();
      let token = format!("job/{key}");
      utils::progress::run_state_step(
        progress,
        summary,
        items,
        &token,
        output,
        Some((client, &key, EventActorKind::Job)),
        |pg| async move {
          let metadata = insert_nanocl_group(&job.metadata, nanocl_group);
          job.metadata = Some(metadata);
          if let Some(previous) =
            optional_read(client.inspect_job(&job.name).await)?
          {
            if !opts.reload
              && let Some(request) = job_resize(
                previous.spec.into(),
                &job,
                previous.spec_key,
                previous.current_run_key,
              )?
            {
              if request.verify_only
                && request.containers.iter().all(ContainerLimits::is_empty)
              {
                return Ok("Unchanged");
              }
              let label = if request.verify_only {
                "Verifying"
              } else {
                "Resizing"
              };
              utils::progress::set_state_message(&pg, summary, label, output)?;
              let saved = client.resize_job(&job.name, &request).await?;
              return resize_status(&request, saved.spec_key);
            }
            utils::progress::set_state_message(
              &pg, summary, "Clearing", output,
            )?;
            utils::process::wait_job_deletion(
              &job.name,
              previous.incarnation_key,
              previous.current_run_key,
              client,
              client.delete_job_if_current(
                &job.name,
                previous.incarnation_key,
                previous.current_run_key,
              ),
            )
            .await?;
            utils::progress::set_state_message(
              &pg, summary, "Cleared", output,
            )?;
          }
          utils::progress::set_state_message(&pg, summary, "Creating", output)?;
          client.create_job(&job).await?;
          utils::progress::set_state_message(&pg, summary, "Starting", output)?;
          client.start_process("job", &job.name).await?;
          Ok("Accepted")
        },
      )
      .await?;
    }
  }

  if let Some(cargoes) = &state_file.data.cargoes {
    for cargo in cargoes.iter() {
      let mut cargo = cargo.to_owned();
      let key = utils::process::resource_key(&cargo.name, namespace)?;
      let token = format!("cargo/{key}");
      utils::progress::run_state_step(
        progress,
        summary,
        items,
        &token,
        output,
        Some((client, &key, EventActorKind::Cargo)),
        |pg| {
          let key = &key;
          async move {
            let metadata = insert_nanocl_group(&cargo.metadata, nanocl_group);
            cargo.metadata = Some(metadata);
            let existing = optional_read(client.inspect_cargo(key).await)?;
            apply_cargo(
              client,
              key,
              namespace,
              &cargo,
              existing,
              opts.reload,
              |message| {
                utils::progress::set_state_message(
                  &pg, summary, message, output,
                )
              },
            )
            .await
          }
        },
      )
      .await?;
      report_cargo_receipt(client, &key, &token, progress, output, opts.wide)
        .await;
    }
  }

  if let Some(vms) = &state_file.data.virtual_machines {
    for vm in vms.iter() {
      let mut vm = vm.to_owned();
      let key = utils::process::resource_key(&vm.name, namespace)?;
      let token = format!("vm/{key}");
      utils::progress::run_state_step(
        progress,
        summary,
        items,
        &token,
        output,
        Some((client, &key, EventActorKind::Vm)),
        |pg| {
          let key = &key;
          async move {
            let metadata = insert_nanocl_group(&vm.metadata, nanocl_group);
            vm.metadata = Some(metadata);
            match optional_read(client.inspect_vm(key).await)? {
              None => {
                utils::progress::set_state_message(
                  &pg, summary, "Creating", output,
                )?;
                let image_full_path =
                  utils::path::resolve_full_path(&vm.image)?;
                vm.image = image_full_path;
                client.create_vm(&vm, Some(namespace)).await?;
                utils::progress::set_state_message(
                  &pg, summary, "Starting", output,
                )?;
                utils::process::wait_process_operation(
                  key,
                  EventActorKind::Vm,
                  NativeEventAction::Start,
                  client,
                  client.start_process_operation("vm", key),
                )
                .await?;
              }
              Some(inspect) => {
                let actual = &inspect.status.actual;
                let spec_key = inspect.spec.key;
                match vm_apply_action(
                  inspect.spec.into(),
                  &vm,
                  actual,
                  opts.reload,
                )? {
                  VmApplyAction::Unchanged => {
                    return apply_matching_vm(
                      client, key, actual, &pg, summary, output,
                    )
                    .await;
                  }
                  VmApplyAction::Verify(targets) => {
                    let resources = client.vm_resources(key).await?;
                    check_vm_resources(key, &targets, &resources)?;
                    return Ok("Unchanged");
                  }
                  VmApplyAction::Resize(mut options) => {
                    options.expected_spec_key = Some(spec_key);
                    utils::progress::set_state_message(
                      &pg, summary, "Resizing", output,
                    )?;
                    // A failed resize may already have changed QEMU. Never
                    // fall back to a destructive PATCH after an error.
                    let resources = client.resize_vm(key, &options).await?;
                    check_vm_resources(key, &options, &resources)?;
                    return Ok("Resized");
                  }
                  VmApplyAction::Replace => {
                    let update: VmSpecUpdate = vm.into();
                    utils::progress::set_state_message(
                      &pg, summary, "Updating", output,
                    )?;
                    utils::process::wait_process_operation(
                      key,
                      EventActorKind::Vm,
                      NativeEventAction::Update,
                      client,
                      client.patch_vm_operation(key, &update),
                    )
                    .await?;
                    utils::progress::set_state_message(
                      &pg, summary, "Updated", output,
                    )?;
                  }
                }
              }
            }
            Ok("Running")
          }
        },
      )
      .await?;
    }
  }

  if let Some(resources) = &state_file.data.resources {
    for resource in resources.iter() {
      let mut resource = resource.to_owned();
      let token = format!("resource/{}", resource.name);
      utils::progress::run_state_step(
        progress,
        summary,
        items,
        &token,
        output,
        None,
        |pg| async move {
          let metadata = insert_nanocl_group(&resource.metadata, nanocl_group);
          resource.metadata = Some(metadata);
          utils::progress::set_state_message(&pg, summary, "Applying", output)?;
          match optional_read(client.inspect_resource(&resource.name).await)? {
            None => {
              client.create_resource(&resource).await?;
              Ok("Created")
            }
            Some(inspect) => {
              let cmp: ResourcePartial = inspect.into();
              if (cmp != resource) || opts.reload {
                let update: ResourceUpdate = resource.clone().into();
                client.put_resource(&resource.name, &update).await?;
                Ok("Updated")
              } else {
                Ok("Unchanged")
              }
            }
          }
        },
      )
      .await?;
    }
  }

  Ok(())
}

async fn remove_orphans(
  cli_conf: &CliConfig,
  state: &StateRef<Statefile>,
  json: bool,
) -> IoResult<()> {
  let filter = GenericFilter::new().r#where(
    "metadata",
    GenericClause::Contains(serde_json::json!({
      "io.nanocl.group": get_nanocl_group(state),
    })),
  );
  let old_secrets: Vec<SecretPartial> = cli_conf
    .client
    .list_secret(Some(&filter))
    .await?
    .iter()
    .map(|secret| secret.clone().into())
    .collect();
  let old_cargoes: Vec<CargoSpec> = cli_conf
    .client
    .list_cargo(Some(&GenericFilterNsp {
      filter: Some(filter.clone()),
      namespace: Some(
        state
          .data
          .namespace
          .clone()
          .unwrap_or_else(|| "global".to_owned()),
      ),
    }))
    .await?
    .iter()
    .map(|cargo| cargo_spec_from_revision(&cargo.spec))
    .collect();
  let old_vms: Vec<VmSpecPartial> = cli_conf
    .client
    .list_vm(Some(&GenericFilterNsp {
      filter: Some(filter.clone()),
      namespace: Some(
        state
          .data
          .namespace
          .clone()
          .unwrap_or_else(|| "global".to_owned()),
      ),
    }))
    .await?
    .iter()
    .map(|vm| vm.spec.clone().into())
    .collect();
  let old_resources: Vec<ResourcePartial> = cli_conf
    .client
    .list_resource(Some(&filter))
    .await?
    .iter()
    .map(|resource| resource.clone().into())
    .collect();
  let removed_secrets = state.data.secrets.as_ref().map(|secrets| {
    old_secrets
      .into_iter()
      .filter(|s| !secrets.iter().any(|ns| ns.name == s.name))
      .collect::<Vec<_>>()
  });
  let removed_cargoes = state.data.cargoes.as_ref().map(|cargoes| {
    old_cargoes
      .into_iter()
      .filter(|c| !cargoes.iter().any(|nc| nc.name == c.name))
      .collect::<Vec<_>>()
  });
  let removed_vms = state.data.virtual_machines.as_ref().map(|vms| {
    old_vms
      .into_iter()
      .filter(|v| !vms.iter().any(|nv| nv.name == v.name))
      .collect::<Vec<_>>()
  });
  let removed_resources = state.data.resources.as_ref().map(|resources| {
    old_resources
      .into_iter()
      .filter(|r| !resources.iter().any(|nr| nr.name == r.name))
      .collect::<Vec<_>>()
  });
  let old_state = StateRef {
    raw: "".to_owned(),
    format: state.format.clone(),
    data: Statefile {
      secrets: removed_secrets,
      cargoes: removed_cargoes,
      virtual_machines: removed_vms,
      resources: removed_resources,
      ..state.data.clone()
    },
    root: state.root.clone(),
    location: state.location.clone(),
  };
  state_remove(cli_conf, &old_state, json).await?;
  Ok(())
}

/// Function called when running `nanocl state apply`
pub(super) async fn exec_state_apply(
  cli_conf: &CliConfig,
  opts: &StateApplyOpts,
) -> IoResult<()> {
  let format = cli_conf.user_config.display_format.clone();
  let state_file = read_state_file(&opts.source, &format).await?;
  let args = parse_build_args(
    &state_file.data,
    ArgParseMode::Apply,
    &opts.args,
    opts.json,
  )?;
  let states =
    parse_state_file_recurr(cli_conf, &state_file, &args, false).await?;
  // Validate rendered schedules before submitting any jobs to the daemon.
  for state in &states {
    for job in state.data.jobs.iter().flatten() {
      job.validate_schedule().map_err(|err| {
        IoError::invalid_input(&format!("Job {} schedule", job.name), &err)
      })?;
    }
  }
  if !opts.skip_confirm {
    print_states(&states);
    utils::dialog::confirm("Are you sure to apply this state ?")
      .map_err(|err| err.map_err_context(|| "StateApply"))?;
  } else {
    // Show every rendered source before mutations, including orphan removal.
    // Interactive users still review the complete Statefile above.
    for state in &states {
      let summary =
        utils::state_summary::summarize_state(state, &get_nanocl_group(state));
      if opts.json {
        StateOutput {
          operation: "apply",
          statefile: Some(summary.source.clone()),
        }
        .emit(StateOutputEvent::Summary {
          summary: &summary,
          reload: opts.reload,
          remove_orphans: opts.remove_orphans,
        })?;
      } else {
        eprintln!("{}", utils::state_summary::format_state_summary(&summary));
        if opts.reload || opts.remove_orphans {
          eprintln!(
            "  Options: reload={}, remove-orphans={}",
            opts.reload, opts.remove_orphans
          );
        }
      }
    }
  }
  for state in &states {
    if opts.remove_orphans {
      remove_orphans(cli_conf, state, opts.json).await?;
    }
    let output = opts.json.then(|| StateOutput {
      operation: "apply",
      statefile: Some(state.location.clone()),
    });
    let (progress, summary) = utils::progress::create_state_progress(
      state_item_count(state),
      "Applying",
      output.as_ref(),
    )?;
    let mut items = Vec::new();
    let result = state_apply(
      cli_conf,
      opts,
      state,
      &progress,
      &summary,
      &mut items,
      output.as_ref(),
    )
    .await;
    utils::progress::finish_state_progress(
      &summary,
      if result.is_ok() {
        "Applied"
      } else {
        "Apply failed"
      },
      result.is_err(),
      output.as_ref(),
    )?;
    result?;
  }
  if opts.follow {
    states
      .iter()
      .map(|state| async {
        state_logs(
          cli_conf,
          &StateLogsOpts {
            source: Some(state.root.to_string()),
            follow: true,
            ..Default::default()
          },
          state,
        )
        .await;
      })
      .collect::<FuturesUnordered<_>>()
      .collect::<Vec<_>>()
      .await;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use futures::{
    channel::{mpsc, oneshot},
    future::Either,
  };
  use nanocld_client::{ConnectOpts, NANOCLD_DEFAULT_VERSION, NanocldClient};
  use ntex::{util::Bytes, web};

  use super::*;

  fn vm_specs_match(
    current: &VmSpecPartial,
    desired: &VmSpecPartial,
  ) -> IoResult<bool> {
    Ok(matches!(
      vm_apply_action(
        current.clone(),
        desired,
        &ObjPsStatusKind::Start,
        false,
      )?,
      VmApplyAction::Unchanged | VmApplyAction::Verify(_)
    ))
  }

  #[test]
  fn vm_apply_selects_live_resize_only_for_running_resource_changes() {
    use ObjPsStatusKind::{Start, Stop};
    use VmApplyAction::{Replace, Resize, Unchanged};

    let current = VmSpecPartial {
      name: "guest".into(),
      image: "/vm.qcow2".into(),
      mac_address: Some("02:ab:cd:ef:00:01".into()),
      console: Some(true),
      host_config: Some(VmHostConfig {
        cpu: 2,
        memory: 1024,
        max_cpu: Some(8),
        max_memory: Some(4096),
        ..Default::default()
      }),
      ..Default::default()
    };
    let plan = |desired: &VmSpecPartial, actual, reload| {
      vm_apply_action(current.clone(), desired, &actual, reload).unwrap()
    };
    let mut desired = current.clone();
    desired.mac_address = None;
    desired.console = None;
    assert_eq!(
      plan(&desired, Start, false),
      VmApplyAction::Verify(VmResizeOptions {
        cpu: Some(2),
        memory: Some(1024),
        ..Default::default()
      })
    );
    assert_eq!(plan(&desired, Stop, false), Unchanged);
    let mut omitted = desired.clone();
    omitted.host_config = None;
    assert_eq!(plan(&omitted, Start, false), Unchanged);
    for (cpu, memory) in [
      (4, 1024),
      (2, 2048),
      (4, 2048),
      // Unsupported requests go through resize validation, never PATCH.
      (1, 1024),
      (2, 1025),
      (9, 1024),
    ] {
      let config = desired.host_config.as_mut().unwrap();
      config.cpu = cpu;
      config.memory = memory;
      assert_eq!(
        plan(&desired, Start, false),
        Resize(VmResizeOptions {
          cpu: Some(cpu),
          memory: Some(memory),
          ..Default::default()
        })
      );
      assert_eq!(plan(&desired, Stop, false), Replace);
      assert_eq!(plan(&desired, Start, true), Replace);
    }
    desired.host_config.as_mut().unwrap().cpu = 4;
    desired.console = Some(false);
    assert_eq!(plan(&desired, Start, false), Replace);
    desired.console = None;
    desired.host_config.as_mut().unwrap().max_cpu = Some(6);
    assert_eq!(plan(&desired, Start, false), Replace);
    desired.image = "/another.qcow2".into();
    assert!(vm_apply_action(current, &desired, &Start, true).is_err());
  }

  #[test]
  fn vm_apply_reuses_effective_defaults_after_resize() {
    use ObjPsStatusKind::Start;
    use VmApplyAction::{Replace, Resize, Verify};

    for (cpu, memory, expected) in [
      (4, 0, serde_json::json!({"Cpu": 4, "Memory": 512})),
      (0, 2048, serde_json::json!({"Cpu": 1, "Memory": 2048})),
    ] {
      let mut current = VmSpecPartial {
        name: "guest".into(),
        image: "/vm.qcow2".into(),
        mac_address: Some("02:ab:cd:ef:00:01".into()),
        host_config: Some(VmHostConfig {
          cpu: 0,
          memory: 0,
          max_cpu: Some(8),
          max_memory: Some(4096),
          ..Default::default()
        }),
        ..Default::default()
      };
      let mut desired = current.clone();
      let host = desired.host_config.as_mut().unwrap();
      host.cpu = cpu;
      host.memory = memory;
      let original = desired.clone();
      let Resize(options) =
        vm_apply_action(current.clone(), &desired, &Start, false).unwrap()
      else {
        panic!("expected live resize");
      };
      options.validate().unwrap();
      assert_eq!(serde_json::to_value(&options).unwrap(), expected);
      let stored = current.host_config.as_mut().unwrap();
      stored.cpu = options.cpu.unwrap();
      stored.memory = options.memory.unwrap();
      assert_eq!(
        vm_apply_action(current.clone(), &desired, &Start, false).unwrap(),
        Verify(options)
      );
      assert_eq!(
        vm_apply_action(current, &desired, &Start, true).unwrap(),
        Replace
      );
      assert_eq!(desired, original);
    }
  }

  #[test]
  fn vm_apply_requires_persisted_statefile_totals() {
    let options = VmResizeOptions {
      cpu: Some(4),
      memory: Some(512),
      ..Default::default()
    };
    let mut resources = VmResources {
      cpu: 4,
      memory: 512,
      disk_size: 1073741824,
      max_cpu: 8,
      max_memory: 2048,
      persistent: true,
    };
    check_vm_resources("global.guest", &options, &resources).unwrap();
    for (cpu, memory, persistent) in
      [(4, 1024, true), (2, 512, true), (4, 512, false)]
    {
      resources.cpu = cpu;
      resources.memory = memory;
      resources.persistent = persistent;
      assert!(
        check_vm_resources("global.guest", &options, &resources).is_err()
      );
    }
  }

  #[test]
  fn apply_optional_read_only_treats_http_404_as_missing() {
    use nanocl_error::http::HttpError;

    assert_eq!(optional_read(Ok(7)).unwrap(), Some(7));
    assert_eq!(
      optional_read::<()>(Err(HttpError::not_found("missing").into())).unwrap(),
      None
    );
    for status in [401, 403, 500] {
      let error = HttpError::new(
        ntex::http::StatusCode::from_u16(status).unwrap(),
        "daemon read failed",
      );
      let error = optional_read::<()>(Err(error.into())).unwrap_err();
      assert!(error.to_string().contains(&status.to_string()));
      assert!(error.to_string().contains("daemon read failed"));
    }
    let error = IoError::without_context(io::Error::new(
      io::ErrorKind::NotFound,
      "socket path missing",
    ));
    let error = optional_read::<()>(Err(error.into())).unwrap_err();
    assert_eq!(error.inner.to_string(), "socket path missing");
  }

  fn cargo_comparison_fixture() -> CargoSpec {
    use nanocld_client::stubs::cargo_spec::ContainerSpec;

    let container = |name: &str| ContainerSpec {
      name: name.to_owned(),
      essential: true,
      secrets: Vec::new(),
      image_pull_secret: None,
      image_pull_policy: Default::default(),
      container_config: Config {
        image: Some("alpine:latest".to_owned()),
        exposed_ports: Some(vec!["9000/tcp".to_owned(), "8080/tcp".to_owned()]),
        volumes: Some(vec!["/logs".to_owned(), "/data".to_owned()]),
        env: Some(vec!["A=1".to_owned(), "B=2".to_owned()]),
        cmd: Some(vec!["first".to_owned(), "second".to_owned()]),
        ..Default::default()
      },
    };
    CargoSpec {
      name: "app".to_owned(),
      init_containers: vec![container("prepare"), container("migrate")],
      containers: vec![container("api"), container("worker")],
      ..Default::default()
    }
  }

  #[test]
  fn container_resize_yaml_matches_docker_field_names_on_cargo_and_job() {
    let source = r#"
ApiVersion: v0.19
Cargoes:
- Name: web
  Containers:
  - Name: api
    Image: alpine:latest
    HostConfig: &limits
      NanoCpus: 500000000
      Memory: 134217728
      MemorySwap: 268435456
      CpuShares: 512
      CpusetCpus: "0-1"
      PidsLimit: 64
Jobs:
- Name: backup
  Containers:
  - Image: alpine:latest
    HostConfig: *limits
"#;
    let state: Statefile = serde_yaml::from_str(source).unwrap();
    let cargo = state.cargoes.unwrap().remove(0);
    let job = state.jobs.unwrap().remove(0);
    let expected = ContainerLimits {
      nano_cpus: Some(500_000_000),
      memory: Some(128 << 20),
      memory_swap: Some(256 << 20),
      cpu_shares: Some(512),
      cpuset_cpus: Some("0-1".into()),
      pids_limit: Some(64),
    };
    cargo.validate().unwrap();
    let [api] = cargo.containers.as_slice() else {
      panic!("expected one application")
    };
    let [step] = job.containers.as_slice() else {
      panic!("expected one step")
    };
    assert_eq!(api.name, "api");
    assert_eq!(
      ContainerLimits::from_config(&api.container_config),
      expected
    );
    assert_eq!(ContainerLimits::from_config(step), expected);
    let mut before = cargo.clone();
    for app in &mut before.containers {
      app.container_config.host_config = None;
    }
    let options = cargo_resize(&before, &cargo, uuid::Uuid::from_u128(42))
      .unwrap()
      .unwrap();
    assert_eq!(options.containers, vec![expected]);
    assert!(!options.verify_only);
  }

  #[test]
  fn container_resize_statefile_changes_only_container_limits() {
    let spec = uuid::Uuid::from_u128(1);
    let mut before = cargo_comparison_fixture();
    let mut after = before.clone();
    let limits = ContainerLimits {
      nano_cpus: Some(500_000_000),
      memory: Some(64 << 20),
      cpu_shares: Some(64),
      cpuset_cpus: Some("0-2".into()),
      pids_limit: Some(32),
      memory_swap: Some(128 << 20),
    };
    limits.apply(&mut after.containers[1].container_config);
    let req = cargo_resize(&before, &after, spec).unwrap().unwrap();
    assert!(!req.verify_only);
    assert_eq!(req.expected_spec_key, spec);
    assert!(resize_status(&req, spec).is_err());
    assert_eq!(
      resize_status(&req, uuid::Uuid::from_u128(2)).unwrap(),
      "Resized"
    );
    let [api, worker, prepare, migrate] = req.containers.as_slice() else {
      panic!("expected two applications and two init containers")
    };
    assert_eq!(worker, &limits);
    assert!(api.is_empty() && prepare.is_empty() && migrate.is_empty());
    let mut init = after.clone();
    limits.apply(&mut init.init_containers[0].container_config);
    let req = cargo_resize(&before, &init, spec).unwrap().unwrap();
    assert_eq!(req.containers[2], limits);
    assert!(req.containers[3].is_empty());
    let check = cargo_resize(&after, &after, spec).unwrap().unwrap();
    assert!(check.verify_only);
    assert_eq!(resize_status(&check, spec).unwrap(), "Unchanged");
    assert!(cargo_resize(&after, &before, spec).is_err());
    let mut lower = after.clone();
    lower.containers[1]
      .container_config
      .host_config
      .as_mut()
      .unwrap()
      .memory = Some(32 << 20);
    assert!(
      !cargo_resize(&after, &lower, spec)
        .unwrap()
        .unwrap()
        .verify_only
    );
    for change in 0..5 {
      let mut mixed = after.clone();
      match change {
        0 => {
          let api = mixed
            .containers
            .iter_mut()
            .find(|app| app.name == "api")
            .unwrap();
          api.container_config.image = Some("new".into());
        }
        1 => mixed.containers.swap(0, 1),
        2 => mixed.init_containers[0].container_config.cmd = None,
        3 => mixed.replicas += 1,
        _ => {
          mixed.containers[1]
            .container_config
            .host_config
            .as_mut()
            .unwrap()
            .privileged = Some(true)
        }
      }
      assert!(cargo_resize(&before, &mixed, spec).unwrap().is_none());
    }
    before.containers[1]
      .container_config
      .volumes
      .as_mut()
      .unwrap()
      .reverse();
    assert!(cargo_resize(&before, &after, spec).unwrap().is_some());
  }

  #[test]
  fn container_resize_statefile_pins_job_run_and_step_order() {
    let key = uuid::Uuid::from_u128(3);
    let run = Some(uuid::Uuid::from_u128(4));
    let before = JobPartial {
      name: "backup".into(),
      containers: vec![
        Config::default(),
        Config {
          image: Some("second".into()),
          ..Default::default()
        },
      ],
      ..Default::default()
    };
    let mut after = before.clone();
    let limits = ContainerLimits {
      pids_limit: Some(20),
      ..Default::default()
    };
    let [first, _] = after.containers.as_mut_slice() else {
      panic!("expected two steps")
    };
    limits.apply(first);
    let req = job_resize(before.clone(), &after, key, run)
      .unwrap()
      .unwrap();
    assert_eq!(req.expected_run_key, run);
    assert_eq!(req.containers, vec![limits, ContainerLimits::default()]);
    assert!(
      job_resize(after.clone(), &after, key, run)
        .unwrap()
        .unwrap()
        .verify_only
    );
    after.containers.swap(0, 1);
    assert!(
      job_resize(before.clone(), &after, key, run)
        .unwrap()
        .is_none()
    );
    after.containers.swap(0, 1);
    after.ttl = Some(5);
    assert!(job_resize(before, &after, key, run).unwrap().is_none());
  }

  #[test]
  fn cargo_state_apply_skips_reordered_map_keys_without_mutating_payloads() {
    let current = cargo_comparison_fixture();
    let mut desired = current.clone();
    for container in desired
      .init_containers
      .iter_mut()
      .chain(&mut desired.containers)
    {
      container
        .container_config
        .exposed_ports
        .as_mut()
        .unwrap()
        .reverse();
      container
        .container_config
        .volumes
        .as_mut()
        .unwrap()
        .reverse();
    }
    let original_desired = desired.clone();
    let original_current = current.clone();
    assert_ne!(current, desired);
    assert!(cargo_specs_match(&current, &desired));
    assert_eq!(current, original_current);
    assert_eq!(desired, original_desired);
  }

  #[test]
  fn cargo_state_apply_preserves_real_map_and_ordered_field_changes() {
    let current = cargo_comparison_fixture();
    for init in [false, true] {
      for field in ["ExposedPorts", "Volumes", "Env", "Cmd", "Containers"] {
        let mut desired = current.clone();
        let containers = if init {
          &mut desired.init_containers
        } else {
          &mut desired.containers
        };
        let config = &mut containers.first_mut().unwrap().container_config;
        match field {
          "ExposedPorts" => {
            config.exposed_ports.as_mut().unwrap().pop();
          }
          "Volumes" => {
            config.volumes.as_mut().unwrap().pop();
          }
          "Env" => config.env.as_mut().unwrap().reverse(),
          "Cmd" => config.cmd.as_mut().unwrap().reverse(),
          _ => containers.reverse(),
        }
        assert!(
          !cargo_specs_match(&current, &desired),
          "init={init} {field}"
        );
      }
    }
  }

  struct FailingReceiptWriter {
    fail_on_flush: bool,
    writes: usize,
    flushes: usize,
  }

  impl Write for FailingReceiptWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
      self.writes += 1;
      if self.fail_on_flush {
        Ok(bytes.len())
      } else {
        Err(io::Error::new(
          io::ErrorKind::BrokenPipe,
          "closed receipt sink",
        ))
      }
    }

    fn flush(&mut self) -> io::Result<()> {
      self.flushes += 1;
      Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "closed receipt sink",
      ))
    }
  }

  #[test]
  fn optional_cargo_receipt_ignores_write_and_flush_failures() {
    let progress =
      MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::hidden());
    let output = StateOutput {
      operation: "apply",
      statefile: None,
    };
    let receipt = StateCargoReceipt {
      resource: "cargo/global.web".to_owned(),
      revision: "revision".to_owned(),
      running: 0,
      total: 0,
      processes: Vec::new(),
    };
    for receipt in [Some(&receipt), None] {
      for output in [Some(&output), None] {
        for fail_on_flush in [false, true] {
          let mut writer = FailingReceiptWriter {
            fail_on_flush,
            writes: 0,
            flushes: 0,
          };
          write_cargo_receipt(
            "cargo/global.web",
            receipt,
            &progress,
            output,
            false,
            80,
            &mut writer,
          );
          assert!(writer.writes > 0);
          assert_eq!(
            writer.flushes,
            usize::from(output.is_some() && fail_on_flush),
          );
          // Required output retains its existing error contract.
          if let Some(output) = output {
            assert!(
              output
                .write_to(
                  &mut writer,
                  StateOutputEvent::Result {
                    success: true,
                    error: None,
                  }
                )
                .is_err()
            );
          }
        }
      }
    }
  }

  #[test]
  fn optional_cargo_receipt_writes_json_and_plain_snapshots() {
    let progress =
      MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::hidden());
    let output = StateOutput {
      operation: "apply",
      statefile: None,
    };
    let mut bytes = Vec::new();
    write_cargo_receipt(
      "cargo/global.web",
      None,
      &progress,
      Some(&output),
      false,
      80,
      &mut bytes,
    );
    let record: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(record["type"], "cargo_receipt");
    assert_eq!(record["resource"], "cargo/global.web");
    assert_eq!(record["status"], "unavailable");
    assert!(record.get("success").is_none());
    bytes.clear();
    write_cargo_receipt(
      "cargo/global.web",
      None,
      &progress,
      None,
      false,
      80,
      &mut bytes,
    );
    assert_eq!(
      String::from_utf8(bytes).unwrap(),
      "  cargo/global.web  snapshot unavailable\n    Inspect with nanocl state status\n"
    );
  }

  #[test]
  fn compact_receipt_wrapping_preserves_parent_and_process_indentation() {
    let wrapped = wrap_cargo_receipt(
      "  cargo/global.web  app processes 1/1 running/observed\n    r0-api-abcdef@node-a  running  health disabled",
      40,
    );
    assert!(wrapped.starts_with("  cargo/global.web"));
    assert!(wrapped.contains("\n    r0-api-abcdef@node-a"));
    assert!(wrapped.lines().all(|line| line.len() <= 40));
    assert!(wrapped.contains("running/observed"));
  }

  #[test]
  fn wide_receipts_do_not_change_json_records() {
    let progress =
      MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::hidden());
    let output = StateOutput {
      operation: "apply",
      statefile: None,
    };
    let receipt = StateCargoReceipt {
      resource: "cargo/global.web".to_owned(),
      revision: "revision-full-id".to_owned(),
      running: 0,
      total: 0,
      processes: Vec::new(),
    };
    let records = [false, true].map(|wide| {
      let mut bytes = Vec::new();
      write_cargo_receipt(
        "cargo/global.web",
        Some(&receipt),
        &progress,
        Some(&output),
        wide,
        80,
        &mut bytes,
      );
      serde_json::from_slice::<Value>(&bytes).unwrap()
    });
    assert_eq!(records[0], records[1]);
    assert_eq!(records[0]["receipt"]["revision"], "revision-full-id");
    assert!(records[0].get("success").is_none());
  }

  #[ntex::test]
  async fn state_and_cli_resize_send_the_same_scoped_requests() {
    use crate::{
      commands,
      models::{CargoArg, JobArg},
    };
    use clap::Parser;
    use nanocld_client::stubs::{
      cargo::CargoInspect,
      cargo_spec::CargoSpecRevision,
      job::{JobInspect, JobSpec},
      resize::ContainerResizeResult,
      system::ObjPsStatus,
    };
    use serde_json::json;
    use uuid::Uuid;

    let declaration = |limit: i64| {
      let data = json!({
        "ApiVersion": "v0.19.0",
        "Jobs": [{"Name": "batch", "Containers": [
          {"Image": "first"},
          {"Image": "second", "HostConfig": {"PidsLimit": limit}}
        ]}],
        "Cargoes": [{"Name": "app", "Containers": [
          {"Name": "api", "Image": "api"},
          {"Name": "worker", "Image": "worker", "HostConfig": {"PidsLimit": limit}}
        ]}]
      });
      StateRef {
        raw: String::new(),
        root: Default::default(),
        format: Default::default(),
        location: "resize.yml".into(),
        data: serde_json::from_value::<Statefile>(data).unwrap(),
      }
    };
    let initial = declaration(64).data;
    let metadata = Some(insert_nanocl_group(&None, "resize.yml"));
    let status = ObjPsStatus {
      actual: ObjPsStatusKind::Start,
      wanted: ObjPsStatusKind::Start,
      ..Default::default()
    };
    let key = Uuid::from_u128(42);
    let run = Uuid::from_u128(43);
    let cargo = CargoInspect {
      namespace_name: "global".into(),
      created_at: Default::default(),
      instance_total: 0,
      instance_running: 0,
      instances: vec![],
      status: status.clone(),
      spec: CargoSpecRevision {
        name: "app".into(),
        cargo_key: "global.app".into(),
        metadata: metadata.clone(),
        key,
        containers: initial.cargoes.unwrap().pop().unwrap().containers,
        ..Default::default()
      },
    };
    let job = JobInspect {
      incarnation_key: Uuid::from_u128(41),
      spec_key: key,
      current_run_key: Some(run),
      created_at: Default::default(),
      updated_at: Default::default(),
      status,
      instance_total: 0,
      instance_running: 0,
      instance_failed: 0,
      instance_success: 0,
      instances: vec![],
      spec: JobSpec {
        name: "batch".into(),
        job_key: "batch".into(),
        metadata,
        key,
        containers: initial.jobs.unwrap().pop().unwrap().containers,
        ..Default::default()
      },
    };
    let requests =
      Arc::new(Mutex::new(Vec::<(String, ContainerResizeOptions)>::new()));
    let recorded = requests.clone();
    let server = web::test::server(async move |_| {
      web::App::new()
        .with_config(
          web::WebAppConfig::new()
            .set_value(cargo.clone())
            .set_value(job.clone())
            .set_value(recorded.clone()),
        )
        .default_service(web::route().to(
          async |req: web::HttpRequest, body: Bytes| {
            let path = req.path();
            if path.ends_with("/cargoes/global.app/inspect") {
              return web::HttpResponse::Ok()
                .json(req.app_value::<CargoInspect>().unwrap());
            }
            if path.ends_with("/jobs/batch/inspect") {
              return web::HttpResponse::Ok()
                .json(req.app_value::<JobInspect>().unwrap());
            }
            if path.ends_with("/events/watch") {
              return web::HttpResponse::Ok().build();
            }
            let requests = req
              .app_value::<Arc<Mutex<Vec<(String, ContainerResizeOptions)>>>>()
              .unwrap();
            let request: ContainerResizeOptions =
              serde_json::from_slice(&body).unwrap_or_default();
            requests
              .lock()
              .unwrap()
              .push((path.into(), request.clone()));
            let mut result = ContainerResizeResult {
              spec_key: if request.verify_only {
                request.expected_spec_key
              } else {
                Uuid::from_u128(44)
              },
              containers: request.containers,
              live_containers: 1,
            };
            // Simulate an incomplete acknowledgement after a partial update.
            if let Some(last) = result.containers.last_mut()
              && last.pids_limit == Some(99)
            {
              last.pids_limit = None;
            }
            web::HttpResponse::Ok().json(&result)
          },
        ))
    });
    let cli = CliConfig {
      client: NanocldClient::connect_to(&ConnectOpts {
        url: format!("http://localhost:{}", server.addr().port()),
        ..Default::default()
      })
      .unwrap(),
      host: String::new(),
      context: Default::default(),
      user_config: Default::default(),
    };
    let opts = StateApplyOpts::try_parse_from(["apply"]).unwrap();
    let progress =
      MultiProgress::with_draw_target(indicatif::ProgressDrawTarget::hidden());
    for limit in [32, 64, 99] {
      let state = declaration(limit);
      let mut items = Vec::new();
      let summary = progress.add(ProgressBar::new(state_item_count(&state)));
      let result =
        state_apply(&cli, &opts, &state, &progress, &summary, &mut items, None)
          .await;
      if limit == 99 {
        assert!(result.is_err());
      } else {
        result.unwrap();
        assert_eq!(items.len(), 2);
        let expected = if limit == 32 { "Resized" } else { "Unchanged" };
        assert!(items.iter().all(|item| item.message() == expected));
      }
    }
    let job = JobArg::try_parse_from([
      "job",
      "resize",
      "batch",
      "--step",
      "1",
      "--pids-limit",
      "32",
    ])
    .unwrap();
    commands::exec_job(&cli, &job).await.unwrap();
    let cargo = CargoArg::try_parse_from([
      "cargo",
      "resize",
      "global.app",
      "--container",
      "worker",
      "--pids-limit",
      "32",
    ])
    .unwrap();
    commands::exec_cargo(&cli, &cargo).await.unwrap();
    let requests = requests.lock().unwrap();
    let [
      job,
      cargo,
      check_job,
      check_cargo,
      failed,
      manual_job,
      manual_cargo,
    ] = requests.as_slice()
    else {
      panic!("unexpected mutation or replacement: {requests:?}");
    };
    assert_eq!(manual_job, job);
    assert_eq!(manual_cargo, cargo);
    assert!(failed.0.ends_with("/jobs/batch/resize"));
    for (write, check, path, expected_run) in [
      (job, check_job, "jobs/batch", Some(run)),
      (cargo, check_cargo, "cargoes/global.app", None),
    ] {
      assert_eq!(
        write.0,
        format!("/v{NANOCLD_DEFAULT_VERSION}/{path}/resize")
      );
      assert_eq!(write.1.expected_spec_key, key);
      assert_eq!(write.1.expected_run_key, expected_run);
      assert!(!write.1.verify_only);
      let [first, second] = write.1.containers.as_slice() else {
        panic!("expected two patches")
      };
      assert!(first.is_empty());
      assert_eq!(second.pids_limit, Some(32));
      assert_eq!(check.0, write.0);
      assert!(check.1.verify_only);
    }
  }

  struct VmApplyRequests {
    paths: Vec<String>,
    mutations: Vec<Value>,
    observed_cpu: u64,
    persistent: Option<bool>,
    conditions: Option<Value>,
    started: Option<oneshot::Sender<()>>,
    events: Option<mpsc::UnboundedReceiver<Result<Bytes, std::io::Error>>>,
    reject_start: bool,
  }

  struct VmApplyFixture {
    client: NanocldClient,
    _server: web::test::TestServer,
    requests: Arc<Mutex<VmApplyRequests>>,
    started: oneshot::Receiver<()>,
    events: mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
  }

  fn vm_event(
    failed: bool,
    action: &str,
    actor_key: &str,
    actor_kind: &str,
  ) -> Bytes {
    let event = serde_json::json!({
      "Key": "3e8f6eef-f03a-446d-9e7a-635728c3f565",
      "CreatedAt": "2026-01-01T00:00:00Z",
      "ExpiresAt": "2026-01-01T01:00:00Z",
      "ReportingNode": "test",
      "ReportingController": "nanocl.io/core",
      "Kind": if failed { "error" } else { "normal" },
      "Action": action,
      "Reason": "VM start",
      "Note": if failed { "VM start failed" } else { "VM started" },
      "Actor": {"Key": actor_key, "Kind": actor_kind},
      "Metadata": {"Operation": "a54feac1-3cdf-43bd-9f02-1ad2183f9e92"},
    });
    Bytes::from(format!("{event}\n"))
  }

  async fn watch_vm_start(
    req: web::HttpRequest,
    body: Bytes,
  ) -> web::HttpResponse {
    let requests = req.app_value::<Arc<Mutex<VmApplyRequests>>>().unwrap();
    let events = {
      let mut requests = requests.lock().unwrap();
      requests.paths.push(req.path().to_owned());
      assert!(body.is_empty());
      requests.conditions = Some(Value::Null);
      requests.events.take().unwrap()
    };
    web::HttpResponse::Ok().streaming(Box::pin(events))
  }

  async fn start_matching_vm(req: web::HttpRequest) -> web::HttpResponse {
    let requests = req.app_value::<Arc<Mutex<VmApplyRequests>>>().unwrap();
    let mut requests = requests.lock().unwrap();
    requests.paths.push(req.path().to_owned());
    let _ = requests.started.take().unwrap().send(());
    if requests.reject_start {
      web::HttpResponse::Conflict()
        .json(&serde_json::json!({"msg": "VM start rejected"}))
    } else {
      web::HttpResponse::Accepted()
        .set_header(
          "X-Nanocl-Operation",
          "a54feac1-3cdf-43bd-9f02-1ad2183f9e92",
        )
        .build()
    }
  }

  async fn inspect_running_vm(req: web::HttpRequest) -> web::HttpResponse {
    let requests = req.app_value::<Arc<Mutex<VmApplyRequests>>>().unwrap();
    requests.lock().unwrap().paths.push(req.path().to_owned());
    let mut vm = nanocld_client::stubs::vm::VmInspect::default();
    vm.status.actual = ObjPsStatusKind::Start;
    vm.status.wanted = ObjPsStatusKind::Start;
    vm.spec.name = "guest".into();
    vm.spec.key = uuid::Uuid::from_u128(42);
    vm.spec.vm_key = "global.guest".into();
    vm.spec.image = "/vm.qcow2".into();
    vm.spec.mac_address = Some("02:ab:cd:ef:00:01".into());
    vm.spec.metadata = Some(insert_nanocl_group(&None, "vm.yml"));
    vm.spec.host_config.cpu = 2;
    vm.spec.host_config.memory = 512;
    vm.spec.host_config.max_cpu = Some(8);
    web::HttpResponse::Ok().json(&vm)
  }

  async fn running_vm_resources(
    req: web::HttpRequest,
    body: Bytes,
  ) -> web::HttpResponse {
    let requests = req.app_value::<Arc<Mutex<VmApplyRequests>>>().unwrap();
    let mut requests = requests.lock().unwrap();
    requests.paths.push(req.path().to_owned());
    if req.method() != ntex::http::Method::GET {
      requests
        .mutations
        .push(serde_json::from_slice(&body).unwrap());
    }
    if req.method() == ntex::http::Method::PATCH {
      return web::HttpResponse::Ok()
        .set_header(
          "X-Nanocl-Operation",
          "a54feac1-3cdf-43bd-9f02-1ad2183f9e92",
        )
        .build();
    }
    let Some(persistent) = requests.persistent else {
      return web::HttpResponse::Conflict()
        .json(&serde_json::json!({"msg": "VM resize rejected"}));
    };
    web::HttpResponse::Ok().json(&serde_json::json!({
      "Cpu": requests.observed_cpu, "Memory": 512, "MaxCpu": 8, "MaxMemory": 512,
      "DiskSize": 1073741824, "Persistent": persistent
    }))
  }

  fn vm_apply_fixture(reject_start: bool) -> VmApplyFixture {
    let (start, started) = oneshot::channel();
    let (events, stream) = mpsc::unbounded();
    let requests = Arc::new(Mutex::new(VmApplyRequests {
      paths: Vec::new(),
      mutations: Vec::new(),
      observed_cpu: 4,
      persistent: Some(true),
      conditions: None,
      started: Some(start),
      events: Some(stream),
      reject_start,
    }));
    let server_requests = requests.clone();
    let server = web::test::server(async move |_| {
      let vm = format!("/v{NANOCLD_DEFAULT_VERSION}/vms/global.guest");
      web::App::new()
        .with_config(
          web::WebAppConfig::new().set_value(server_requests.clone()),
        )
        .service(
          web::resource(format!("{vm}/inspect"))
            .route(web::get().to(inspect_running_vm)),
        )
        .service(
          web::resource(format!("{vm}/resources"))
            .route(web::get().to(running_vm_resources)),
        )
        .service(
          web::resource(format!("{vm}/resize"))
            .route(web::post().to(running_vm_resources)),
        )
        .service(web::resource(vm).route(web::patch().to(running_vm_resources)))
        .service(
          web::resource(format!("/v{NANOCLD_DEFAULT_VERSION}/events/watch"))
            .route(web::post().to(watch_vm_start)),
        )
        .service(
          web::resource(format!(
            "/v{NANOCLD_DEFAULT_VERSION}/processes/vm/global.guest/start"
          ))
          .route(web::post().to(start_matching_vm)),
        )
    });
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: format!("http://localhost:{}", server.addr().port()),
      ..Default::default()
    })
    .unwrap();
    VmApplyFixture {
      client,
      _server: server,
      requests,
      started,
      events,
    }
  }

  #[ntex::test]
  async fn vm_apply_checks_resize_persistence_and_only_patches_on_reload() {
    use clap::Parser;

    let vm = format!("/v{NANOCLD_DEFAULT_VERSION}/vms/global.guest");
    for (cpu, observed, reload, persistent) in [
      (4, 4, false, Some(true)),
      (4, 4, false, Some(false)),
      (4, 4, false, None),
      (4, 4, true, None),
      (2, 2, false, Some(true)),
      // The old declaration still matches SQL after a failed hot-add.
      (2, 4, false, Some(false)),
      (2, 4, false, Some(true)),
      (2, 2, false, None),
    ] {
      let state = StateRef {
        raw: String::new(),
        root: Default::default(),
        format: Default::default(),
        location: "vm.yml".into(),
        data: serde_json::from_value(serde_json::json!({
          "ApiVersion": "v0.19.0",
          "VirtualMachines": [{
            "Name": "guest", "Image": "/vm.qcow2",
            "HostConfig": {"Cpu": cpu, "Memory": 0, "MaxCpu": 8}
          }]
        }))
        .unwrap(),
      };
      let fixture = vm_apply_fixture(false);
      {
        let mut requests = fixture.requests.lock().unwrap();
        requests.observed_cpu = observed;
        requests.persistent = persistent;
      }
      fixture
        .events
        .unbounded_send(Ok(vm_event(false, "update", "global.guest", "Vm")))
        .unwrap();
      fixture.events.close_channel();
      let cli = CliConfig {
        client: fixture.client,
        host: String::new(),
        context: Default::default(),
        user_config: Default::default(),
      };
      let mut opts = StateApplyOpts::try_parse_from(["apply"]).unwrap();
      opts.reload = reload;
      let progress = MultiProgress::with_draw_target(
        indicatif::ProgressDrawTarget::hidden(),
      );
      let summary = progress.add(ProgressBar::new(state_item_count(&state)));
      let mut items = Vec::new();
      let result =
        state_apply(&cli, &opts, &state, &progress, &summary, &mut items, None)
          .await;
      let requests = fixture.requests.lock().unwrap();
      if reload {
        result.unwrap();
        assert_eq!(
          requests.paths,
          [
            format!("{vm}/inspect"),
            format!("/v{NANOCLD_DEFAULT_VERSION}/events/watch"),
            vm.clone()
          ]
        );
        assert_eq!(requests.mutations[0]["HostConfig"]["Memory"], 0);
        assert_eq!(items[0].message(), "Running");
      } else if cpu == 2 {
        assert_eq!(
          requests.paths,
          [format!("{vm}/inspect"), format!("{vm}/resources")]
        );
        assert!(requests.mutations.is_empty());
        if observed == cpu && persistent == Some(true) {
          result.unwrap();
          assert_eq!(items[0].message(), "Unchanged");
        } else {
          assert!(result.is_err());
          assert_eq!(items[0].message(), "Failed");
        }
      } else {
        assert_eq!(
          requests.paths,
          [format!("{vm}/inspect"), format!("{vm}/resize")]
        );
        assert_eq!(
          requests.mutations,
          [serde_json::json!({
            "Cpu": 4, "Memory": 512, "ExpectedSpecKey": uuid::Uuid::from_u128(42)
          })]
        );
        match persistent {
          Some(true) => {
            result.unwrap();
            assert_eq!(items[0].message(), "Resized");
          }
          Some(false) => {
            assert!(result.unwrap_err().to_string().contains("not persisted"))
          }
          None => assert!(result.is_err()),
        }
      }
    }
  }

  async fn stopped_vm_apply(
    events: Vec<Result<Bytes, std::io::Error>>,
    close_stream: bool,
  ) -> IoResult<&'static str> {
    let fixture = vm_apply_fixture(false);
    fixture
      .events
      .unbounded_send(Ok(vm_event(false, "starting", "global.guest", "Vm")))
      .unwrap();
    let pg = ProgressBar::hidden();
    let summary = ProgressBar::hidden();
    let apply = apply_matching_vm(
      &fixture.client,
      "global.guest",
      &ObjPsStatusKind::Stop,
      &pg,
      &summary,
      None,
    );
    futures::pin_mut!(apply);
    match tokio::time::timeout(
      std::time::Duration::from_secs(5),
      futures::future::select(apply.as_mut(), fixture.started),
    )
    .await
    .expect("apply did not request start")
    {
      Either::Left((result, _)) => {
        panic!("apply finished before requesting start: {result:?}");
      }
      Either::Right((started, _)) => started.unwrap(),
    }
    // The accepted HTTP request alone cannot produce a successful apply.
    assert!(futures::poll!(apply.as_mut()).is_pending());
    for event in events {
      fixture.events.unbounded_send(event).unwrap();
    }
    if close_stream {
      fixture.events.close_channel();
    }
    // When close_stream is false, success must not depend on receiving EOF.
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), apply)
      .await
      .expect("apply did not settle after the supplied events");
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
      requests.paths,
      [
        format!("/v{NANOCLD_DEFAULT_VERSION}/events/watch"),
        format!("/v{NANOCLD_DEFAULT_VERSION}/processes/vm/global.guest/start"),
      ]
    );
    assert_eq!(requests.conditions, Some(Value::Null));
    result
  }

  #[ntex::test]
  async fn vm_state_apply_matching_running_is_unchanged() {
    let fixture = vm_apply_fixture(false);
    let result = apply_matching_vm(
      &fixture.client,
      "global.guest",
      &ObjPsStatusKind::Start,
      &ProgressBar::hidden(),
      &ProgressBar::hidden(),
      None,
    )
    .await
    .unwrap();
    assert_eq!(result, "Unchanged");
    assert!(fixture.requests.lock().unwrap().paths.is_empty());
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_waits_for_start() {
    assert_eq!(
      stopped_vm_apply(
        vec![Ok(vm_event(false, "start", "global.guest", "Vm"))],
        false,
      )
      .await
      .unwrap(),
      "Running"
    );
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_start_failure() {
    let error = stopped_vm_apply(
      vec![Ok(vm_event(true, "start", "global.guest", "Vm"))],
      false,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("VM start failed"));
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_update_failure() {
    let error = stopped_vm_apply(
      vec![Ok(vm_event(true, "update", "global.guest", "Vm"))],
      false,
    )
    .await
    .unwrap_err();
    assert_eq!(error.inner.to_string(), "VM start failed");
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_starting_failure() {
    let error = stopped_vm_apply(
      vec![Ok(vm_event(true, "starting", "global.guest", "Vm"))],
      false,
    )
    .await
    .unwrap_err();
    assert_eq!(error.inner.to_string(), "VM start failed");
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_start_rejection() {
    let fixture = vm_apply_fixture(true);
    fixture
      .events
      .unbounded_send(Ok(vm_event(false, "starting", "global.guest", "Vm")))
      .unwrap();
    let result = apply_matching_vm(
      &fixture.client,
      "global.guest",
      &ObjPsStatusKind::Stop,
      &ProgressBar::hidden(),
      &ProgressBar::hidden(),
      None,
    )
    .await;
    // Close the fixture's event stream after the rejected request.
    fixture.events.close_channel();
    assert!(
      result
        .unwrap_err()
        .to_string()
        .contains("VM start rejected")
    );
    assert_eq!(fixture.requests.lock().unwrap().paths.len(), 2);
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_rejects_empty_eof() {
    let fixture = vm_apply_fixture(false);
    fixture.events.close_channel();
    let pg = ProgressBar::hidden();
    let summary = ProgressBar::hidden();
    let apply = apply_matching_vm(
      &fixture.client,
      "global.guest",
      &ObjPsStatusKind::Stop,
      &pg,
      &summary,
      None,
    );
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), apply)
      .await
      .expect("apply did not settle after empty EOF")
      .unwrap_err();
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
    assert!(error.to_string().contains("global.guest"));
    assert!(
      error
        .to_string()
        .contains("before the requested completion")
    );
    assert_eq!(fixture.requests.lock().unwrap().paths.len(), 2);
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_rejects_nonterminal_eof() {
    let error = stopped_vm_apply(Vec::new(), true).await.unwrap_err();
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
    assert!(
      error
        .to_string()
        .contains("before the requested completion")
    );
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_rejects_unrelated_events_then_eof() {
    for (failed, action, actor_key, actor_kind) in [
      (false, "start", "global.other", "Vm"),
      (false, "start", "global.guest", "Cargo"),
      (false, "stop", "global.guest", "Vm"),
      (false, "starting", "global.guest", "Vm"),
      (true, "start", "global.other", "Vm"),
      (true, "start", "global.guest", "Cargo"),
      (true, "update", "global.other", "Vm"),
      (true, "update", "global.guest", "Cargo"),
    ] {
      let error = stopped_vm_apply(
        vec![Ok(vm_event(failed, action, actor_key, actor_kind))],
        true,
      )
      .await
      .unwrap_err();
      assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
      assert!(error.to_string().contains("global.guest"));
      assert!(
        error
          .to_string()
          .contains("before the requested completion")
      );
    }
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_stream_decode_failure() {
    let error =
      stopped_vm_apply(vec![Ok(Bytes::from_static(b"invalid event\n"))], true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Unable to parse stream"));
  }

  #[ntex::test]
  async fn vm_state_apply_matching_stopped_propagates_stream_transport_failure()
  {
    let error = stopped_vm_apply(
      vec![Err(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "event stream disconnected",
      ))],
      true,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Unable to read stream"));
  }

  #[ntex::test]
  async fn vm_state_apply_matching_other_statuses_fail_without_requests() {
    for actual in [
      ObjPsStatusKind::Create,
      ObjPsStatusKind::Fail,
      ObjPsStatusKind::Starting,
    ] {
      let fixture = vm_apply_fixture(false);
      let error = apply_matching_vm(
        &fixture.client,
        "global.guest",
        &actual,
        &ProgressBar::hidden(),
        &ProgressBar::hidden(),
        None,
      )
      .await
      .unwrap_err();
      assert!(error.to_string().contains(&format!("{actual:?}")));
      assert!(error.to_string().contains("global.guest"));
      assert!(fixture.requests.lock().unwrap().paths.is_empty());
    }
  }

  #[test]
  fn vm_state_apply_compares_init_map_keys_without_masking_real_changes() {
    let current = VmSpecPartial {
      name: "guest".to_owned(),
      image: "/vm.qcow2".to_owned(),
      mac_address: Some("02:ab:cd:ef:00:01".to_owned()),
      init_container: Some(
        cargo_comparison_fixture()
          .containers
          .into_iter()
          .next()
          .unwrap()
          .container_config,
      ),
      ..Default::default()
    };
    let mut desired = current.clone();
    desired.mac_address = None;
    let config = desired.init_container.as_mut().unwrap();
    config.exposed_ports.as_mut().unwrap().reverse();
    config.volumes.as_mut().unwrap().reverse();
    let original_current = current.clone();
    let original_desired = desired.clone();
    assert!(vm_specs_match(&current, &desired).unwrap());
    assert_eq!(current, original_current);
    assert_eq!(desired, original_desired);

    for field in ["ExposedPorts", "Volumes", "Env", "Cmd"] {
      let mut changed = desired.clone();
      let config = changed.init_container.as_mut().unwrap();
      match field {
        "ExposedPorts" => {
          config.exposed_ports.as_mut().unwrap().pop();
        }
        "Volumes" => {
          config.volumes.as_mut().unwrap().pop();
        }
        "Env" => config.env.as_mut().unwrap().reverse(),
        _ => config.cmd.as_mut().unwrap().reverse(),
      }
      assert!(!vm_specs_match(&current, &changed).unwrap(), "{field}");
    }
    let mut changed = desired.clone();
    changed.init_container = None;
    assert!(!vm_specs_match(&current, &changed).unwrap());
    changed.mac_address = Some("02:00:00:00:00:02".to_owned());
    assert!(vm_specs_match(&current, &changed).is_err());
    let mut invalid_current = current;
    invalid_current.mac_address = None;
    assert!(vm_specs_match(&invalid_current, &desired).is_err());
  }

  #[test]
  fn vm_state_apply_preserves_generated_identity_and_omitted_options() {
    let current = VmSpecPartial {
      name: "guest".to_owned(),
      image: "/vm.qcow2".to_owned(),
      mac_address: Some("02:ab:cd:ef:00:01".to_owned()),
      cloud_init: Some(false),
      cloud_init_user_data: Some(
        serde_json::from_value(serde_json::json!({"packages": ["curl"]}))
          .unwrap(),
      ),
      console: Some(true),
      host_config: Some(nanocld_client::stubs::vm_spec::VmHostConfig {
        cpu: 4,
        memory: 2048,
        runtime: Some("custom-qemu".to_owned()),
        ..Default::default()
      }),
      ..Default::default()
    };
    let mut desired = VmSpecPartial {
      name: current.name.clone(),
      image: current.image.clone(),
      ..Default::default()
    };
    assert_eq!(vm_spec_for_comparison(&desired, &current).unwrap(), current);
    let payload =
      serde_json::to_value(VmSpecUpdate::from(desired.clone())).unwrap();
    for field in [
      "MacAddress",
      "CloudInit",
      "CloudInitUserData",
      "Console",
      "HostConfig",
    ] {
      assert!(payload.get(field).is_none(), "{field} must remain omitted");
    }
    desired.console = Some(false);
    desired.cloud_init_user_data = Some(String::new().into());
    let comparison = vm_spec_for_comparison(&desired, &current).unwrap();
    assert_eq!(comparison.console, Some(false));
    assert_eq!(comparison.cloud_init_user_data, Some(String::new().into()));
    assert_eq!(desired.console, Some(false));
    assert_eq!(desired.cloud_init_user_data, Some(String::new().into()));
    desired.mac_address = Some("02:00:00:00:00:02".to_owned());
    assert!(vm_spec_for_comparison(&desired, &current).is_err());
    let mut invalid_current = current.clone();
    invalid_current.mac_address = None;
    assert!(vm_spec_for_comparison(&desired, &invalid_current).is_err());
    desired.mac_address = None;
    assert!(vm_spec_for_comparison(&desired, &invalid_current).is_err());
  }

  #[test]
  fn vm_state_apply_rejects_image_changes() {
    let current = VmSpecPartial {
      name: "guest".into(),
      image: "/vm.qcow2".into(),
      mac_address: Some("02:ab:cd:ef:00:01".into()),
      ..Default::default()
    };
    let mut desired = current.clone();
    desired.image = "/another-vm.qcow2".into();
    for hostname in [None, Some("changed-hostname".to_owned())] {
      desired.hostname = hostname;
      let error = vm_specs_match(&current, &desired).unwrap_err();
      assert_eq!(error.inner.kind(), io::ErrorKind::InvalidInput);
      assert!(error.to_string().contains("Image is immutable"));
      assert!(error.to_string().contains("create a new VM"));
    }
  }

  #[test]
  fn vm_state_apply_normalizes_equivalent_image_paths() {
    // Only path identity is compared, so the process working directory is a
    // self-contained stand-in for an image, with no disk fixture required.
    let image = utils::path::resolve_full_path(".").unwrap();
    let current = VmSpecPartial {
      name: "guest".into(),
      image: image.clone(),
      mac_address: Some("02:ab:cd:ef:00:01".into()),
      host_config: Some(Default::default()),
      ..Default::default()
    };
    let absolute_alias = std::path::Path::new(&image)
      .join(".")
      .to_str()
      .unwrap()
      .to_owned();
    for image in [".".to_owned(), "./.".to_owned(), absolute_alias] {
      let desired = VmSpecPartial {
        name: current.name.clone(),
        image,
        ..Default::default()
      };
      let original = desired.clone();
      for _ in 0..2 {
        assert!(vm_specs_match(&current, &desired).unwrap());
        assert_eq!(desired, original);
      }
      let update = serde_json::to_value(VmSpecUpdate::from(desired)).unwrap();
      assert!(update.get("HostConfig").is_none());
    }
  }

  #[test]
  fn vm_state_apply_compares_explicit_host_config_without_merging_it() {
    use nanocld_client::stubs::vm_spec::VmHostConfig;

    let current = VmSpecPartial {
      name: "guest".into(),
      image: "/vm.qcow2".into(),
      mac_address: Some("02:ab:cd:ef:00:01".into()),
      host_config: Some(VmHostConfig {
        runtime: Some("custom-qemu".into()),
        ..Default::default()
      }),
      ..Default::default()
    };
    let mut desired = current.clone();
    assert!(vm_specs_match(&current, &desired).unwrap());
    for host_config in [
      VmHostConfig::default(),
      VmHostConfig {
        cpu: 2,
        ..current.host_config.clone().unwrap()
      },
      VmHostConfig {
        memory: 1024,
        ..current.host_config.clone().unwrap()
      },
    ] {
      desired.host_config = Some(host_config.clone());
      assert!(!vm_specs_match(&current, &desired).unwrap());
      let comparison = vm_spec_for_comparison(&desired, &current).unwrap();
      assert_eq!(comparison.host_config, Some(host_config.clone()));
      let update = VmSpecUpdate::from(desired.clone());
      assert_eq!(
        update
          .host_config
          .unwrap()
          .apply_to(current.host_config.as_ref().unwrap()),
        host_config,
      );
    }
  }

  #[test]
  fn vm_state_apply_explicit_null_clears_user_data_without_mutating_payload() {
    let current = VmSpecPartial {
      name: "guest".into(),
      image: "/vm.qcow2".into(),
      mac_address: Some("02:ab:cd:ef:00:01".into()),
      cloud_init_user_data: Some("#cloud-config\n".to_owned().into()),
      ..Default::default()
    };
    let desired: VmSpecPartial = serde_json::from_value(serde_json::json!({
      "Name": "guest", "Image": "/vm.qcow2", "CloudInitUserData": null,
    }))
    .unwrap();
    let comparison = vm_spec_for_comparison(&desired, &current).unwrap();
    assert!(comparison.cloud_init_user_data.is_none());
    assert_ne!(comparison, current);
    let payload = serde_json::to_value(VmSpecUpdate::from(desired)).unwrap();
    assert_eq!(payload.get("CloudInitUserData"), Some(&Value::Null));
  }
}
