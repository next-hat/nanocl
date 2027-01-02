use std::collections::HashMap;

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocld_client::{
  ConnectOpts, NanocldClient,
  stubs::{
    cargo::CargoDeleteQuery,
    statefile::Statefile,
    system::{EventActorKind, NativeEventAction},
  },
};

use bollard_next::{
  Docker,
  query_parameters::{ListContainersOptions, RemoveContainerOptions},
};

use crate::{
  commands::{
    install::{bootstrap_container, has_operation_labels, plugins},
    state,
  },
  models::{INSTALL_PLUGINS, StateOutput, StateRoot, UninstallOpts},
  utils, version,
};

fn offline_plugin_key(labels: &HashMap<String, String>) -> Option<&str> {
  let key = labels.get("io.nanocl.c")?;
  let name = key.strip_prefix("system.")?;
  (has_operation_labels(labels)
    && INSTALL_PLUGINS.iter().any(|p| p.name == name))
  .then_some(key)
}

/// A partial or repeated uninstall can have no daemon left to query. Never
/// remove managed containers directly or silently leave them running.
async fn check_offline_plugins(docker: &Docker) -> IoResult<()> {
  let containers = docker
    .list_containers(Some(ListContainersOptions {
      all: true,
      filters: Some(HashMap::from([(
        "label".to_owned(),
        vec!["io.nanocl.kind=cargo".to_owned()],
      )])),
      ..Default::default()
    }))
    .await
    .map_err(|err| {
      err.map_err_context(|| "Unable to check installed plugins")
    })?;
  ensure_no_plugins(containers.iter().filter_map(|c| c.labels.as_ref()))
}

fn ensure_no_plugins<'a>(
  mut labels: impl Iterator<Item = &'a HashMap<String, String>>,
) -> IoResult<()> {
  if let Some(key) = labels.find_map(offline_plugin_key) {
    return Err(IoError::other(
      "Uninstall",
      &format!(
        "Restore the daemon to remove {key} safely, then retry uninstall"
      ),
    ));
  }
  Ok(())
}

/// This function is called when running `nanocl uninstall`.
/// It will remove nanocl system containers but not the images
/// It will keep existing cargoes, virtual machines and volumes
pub async fn exec_uninstall(args: &UninstallOpts) -> IoResult<()> {
  let (docker_host, desktop) = match &args.docker_host {
    Some(host) => (host.clone(), false),
    None => utils::docker::detect_docker_host()?,
  };
  let is_docker_desktop = args.is_docker_desktop || desktop;
  let docker = utils::docker::connect(&docker_host)?;
  let installer =
    utils::installer::get_template(args.template.as_deref(), None).await?;
  let socket = docker_host.trim_start_matches("unix://");
  let data = liquid::object!({
    "docker_host": docker_host,
    "state_dir": "/tmp/random",
    "conf_dir": "/tmp/random",
    "docker_uds_path": socket,
    "docker_uds_host_path": utils::docker::socket_host_path(socket, is_docker_desktop),
    "gateway": "127.0.0.1",
    "hosts": "tcp://127.0.0.1:8585",
    "hostname": "localhost",
    "advertise_addr": "127.0.0.1:8585",
    "is_docker_desktop": is_docker_desktop,
    "gid": "0",
    "home_dir": "/tmp/random",
    "channel": version::CHANNEL.to_owned(),
  });
  let installer = utils::state::compile(&installer, &data, StateRoot::None)?;
  let installer = serde_yaml::from_str::<Statefile>(&installer)
    .map_err(|err| err.map_err_context(|| "Unable to parse installer"))?;
  let cargoes = installer.cargoes.unwrap_or_default();
  let namespace = installer.namespace.as_deref().unwrap_or("system");
  let plugins = if plugins::targets_daemon(namespace, &cargoes)? {
    INSTALL_PLUGINS
  } else {
    &[]
  };
  let output = args.json.then(|| StateOutput {
    operation: "uninstall",
    statefile: args.template.clone(),
  });
  let (progress, summary) = utils::progress::create_state_progress(
    (cargoes.len() + plugins.len()) as u64,
    "Uninstalling",
    output.as_ref(),
  )?;
  let mut items = Vec::new();
  let result = async {
    let progress = &progress;
    let summary = &summary;
    let output = output.as_ref();
    let docker = &docker;
    // Keep the daemon and the Desktop socket available until plugin removal
    // has completed. Never send these operations to the active CLI context.
    let client = if plugins.is_empty() {
      None
    } else if let Some((id, true)) =
      bootstrap_container(docker, "system.ndaemon").await?
      && (docker_host.starts_with("unix://")
        || is_docker_desktop
        || std::path::Path::new("/run/nanocl/nanocl.sock").try_exists()?)
    {
      let home = std::env::var("HOME").unwrap_or_default();
      let client = NanocldClient::connect_to(&ConnectOpts {
        url: plugins::daemon_url(is_docker_desktop, &home),
        ..Default::default()
      })?;
      // Unlike install, uninstall does not need to wait for a daemon to boot.
      // Only remove the core offline if Docker confirms no plugins remain.
      match plugins::verify_daemon(&client, &id).await {
        Ok(()) => Some(client),
        Err(_) => {
          check_offline_plugins(docker).await?;
          None
        }
      }
    } else {
      check_offline_plugins(docker).await?;
      None
    };
    let client = client.as_ref();
    let targets = plugins
      .iter()
      .map(|p| (p.name, true))
      .chain(cargoes.iter().map(|cargo| (cargo.name.as_str(), false)));
    for (name, plugin) in targets {
      let key = utils::process::resource_key(name, namespace)?;
      let token = format!("cargo/{key}");
      utils::progress::run_state_step(
        progress,
        summary,
        &mut items,
        &token,
        output,
        None,
        |pg| async move {
          if plugin {
            let Some(client) = client else {
              return Ok("Unchanged");
            };
            let Some(cargo) =
              state::optional_read(client.inspect_cargo(&key).await)?
            else {
              return Ok("Unchanged");
            };
            if !plugins::is_managed(&key, cargo.spec.metadata.as_ref()) {
              return Ok("Unchanged");
            }
            utils::progress::set_state_message(
              &pg, summary, "Removing", output,
            )?;
            utils::process::wait_process_operation(
              &key,
              EventActorKind::Cargo,
              NativeEventAction::Destroy,
              client,
              client.delete_process_operation(
                "cargo",
                &key,
                Some(CargoDeleteQuery { force: Some(true) }),
              ),
            )
            .await?;
            return Ok("Destroyed");
          }
          let Some((id, _)) = bootstrap_container(docker, &key).await? else {
            return Ok("Unchanged");
          };
          utils::progress::set_state_message(&pg, summary, "Removing", output)?;
          docker
            .remove_container(
              &id,
              Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
              }),
            )
            .await
            .map_err(|err| {
              err
                .map_err_context(|| format!("Unable to remove container {key}"))
            })?;
          Ok("Destroyed")
        },
      )
      .await?;
    }
    Ok::<_, IoError>(())
  }
  .await;
  utils::progress::finish_state_progress(
    &summary,
    if result.is_ok() {
      "Uninstalled"
    } else {
      "Uninstall failed"
    },
    result.is_err(),
    output.as_ref(),
  )?;
  result?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn cleanup_follows_the_daemon_even_with_additional_services() {
    let template: Statefile = serde_yaml::from_str(
      "ApiVersion: v0.20\nNamespace: system\nCargoes:\n\
       - Name: helper\n  Containers: [{Name: helper, Image: example/helper:1}]\n\
       - Name: ndaemon\n  Containers: [{Name: ndaemon, Image: example/nanocld:1}]",
    )
    .unwrap();
    let cargoes = template.cargoes.unwrap();
    assert!(plugins::targets_daemon("system", &cargoes).unwrap());
    assert!(!plugins::targets_daemon("system", &cargoes[..1]).unwrap());
    assert!(!plugins::targets_daemon("global", &cargoes).unwrap());
  }

  #[test]
  fn offline_cleanup_allows_only_a_core_without_managed_plugins() {
    let mut labels =
      HashMap::from([("io.nanocl.c".into(), "system.ndaemon".into())]);
    let unrelated = HashMap::from([
      ("io.nanocl.c".into(), "global.ncproxy".into()),
      ("io.nanocl.cargo.incarnation".into(), "workload".into()),
    ]);
    assert!(ensure_no_plugins([&labels, &unrelated].into_iter()).is_ok());
    for label in [
      "io.nanocl.cargo.incarnation",
      "io.nanocl.cargo.operation",
      "io.nanocl.cargo.spec",
    ] {
      for key in ["system.ncproxy", "system.ncdns"] {
        labels = HashMap::from([
          ("io.nanocl.c".into(), key.into()),
          (label.into(), "managed".into()),
        ]);
        let err =
          ensure_no_plugins([&unrelated, &labels].into_iter()).unwrap_err();
        assert!(err.to_string().contains(key));
      }
    }
  }

  #[test]
  fn offline_check_distinguishes_plugins_from_bootstrap_and_workloads() {
    let mut labels =
      HashMap::from([("io.nanocl.c".into(), "system.ncproxy".into())]);
    assert_eq!(offline_plugin_key(&labels), None);
    labels.insert("io.nanocl.cargo.incarnation".into(), "managed".into());
    for key in ["system.ncproxy", "system.ncdns"] {
      labels.insert("io.nanocl.c".into(), key.into());
      assert_eq!(offline_plugin_key(&labels), Some(key));
    }
    for key in [
      "global.ncproxy",
      "system.ndaemon",
      "system.user",
      "system.ncdns-copy",
    ] {
      labels.insert("io.nanocl.c".into(), key.into());
      assert_eq!(offline_plugin_key(&labels), None);
    }
  }
}
