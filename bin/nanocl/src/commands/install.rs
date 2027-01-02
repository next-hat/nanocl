use std::collections::HashMap;

use bollard_next::{
  Docker,
  container::LogOutput,
  models::{ContainerInspectResponse, NetworkCreateRequest},
  query_parameters::{
    InspectContainerOptions, InspectNetworkOptions, LogsOptions,
    StartContainerOptions,
  },
};
use futures::{StreamExt, stream::FuturesUnordered};
use nix::unistd::Group;

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_utils::unix;
use nanocld_client::{
  ConnectOpts, NanocldClient,
  stubs::{
    cargo_spec::{CargoSpec, ContainerSpec},
    statefile::Statefile,
    system::EventActorKind,
  },
};

use crate::{
  commands::state,
  models::{
    Context, ContextEndpoint, ContextMetaData, ImagePullProgress, InstallOpts,
    NanocldArg, StateOutput, StateRoot,
  },
  utils,
};

pub(super) mod plugins;

fn docker_optional<T>(
  result: Result<T, bollard_next::errors::Error>,
  context: &str,
) -> IoResult<Option<T>> {
  match result {
    Ok(value) => Ok(Some(value)),
    Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 404,
      ..
    }) => Ok(None),
    Err(err) => Err(err.map_err_context(|| context).into()),
  }
}

/// Any operation identity puts a container under daemon lifecycle control.
pub(super) fn has_operation_labels(labels: &HashMap<String, String>) -> bool {
  [
    "io.nanocl.cargo.incarnation",
    "io.nanocl.cargo.spec",
    "io.nanocl.cargo.operation",
  ]
  .iter()
  .any(|label| labels.contains_key(*label))
}

/// A fixed name alone is not enough to reuse or remove a Docker container.
fn bootstrap_identity(
  key: &str,
  inspect: ContainerInspectResponse,
) -> IoResult<(String, bool)> {
  let labels = inspect
    .config
    .and_then(|config| config.labels)
    .unwrap_or_default();
  if labels.get("io.nanocl").map(String::as_str) != Some("enabled")
    || labels.get("io.nanocl.kind").map(String::as_str) != Some("cargo")
    || labels.get("io.nanocl.c").map(String::as_str) != Some(key)
    || has_operation_labels(&labels)
  {
    return Err(IoError::invalid_data(
      "Installer",
      &format!("{key}.c is not a NanoCL bootstrap container"),
    ));
  }
  let id = inspect.id.filter(|id| !id.is_empty()).ok_or_else(|| {
    IoError::invalid_data("Installer", "Missing container ID")
  })?;
  Ok((id, inspect.state.and_then(|s| s.running).unwrap_or(false)))
}

pub(super) async fn bootstrap_container(
  docker: &Docker,
  key: &str,
) -> IoResult<Option<(String, bool)>> {
  docker_optional(
    docker
      .inspect_container(&format!("{key}.c"), None::<InspectContainerOptions>)
      .await,
    &format!("Unable to inspect container {key}.c"),
  )?
  .map(|container| bootstrap_identity(key, container))
  .transpose()
}

async fn ensure_image(
  container: &ContainerSpec,
  docker: &Docker,
  force: bool,
  pg: &indicatif::ProgressBar,
  display: &ImagePullProgress<'_>,
) -> IoResult<()> {
  let image = container.container_config.image.as_deref().ok_or_else(|| {
    IoError::invalid_data(
      "Installer",
      &format!("Missing image for {}", container.name),
    )
  })?;
  if !force
    && docker_optional(
      docker.inspect_image(image).await,
      &format!("Unable to inspect {image}"),
    )?
    .is_some()
  {
    return Ok(());
  }
  let (name, tag) = image
    .rsplit_once(':')
    .filter(|(_, tag)| !tag.contains('/'))
    .ok_or_else(|| {
      IoError::invalid_data(
        "Installer",
        &format!("Expected image:tag for {}", container.name),
      )
    })?;
  utils::progress::set_state_message(
    pg,
    display.summary,
    "Pulling",
    display.output,
  )?;
  utils::docker::install_image(name, tag, docker, display).await
}

async fn start_core(
  docker: &Docker,
  key: &str,
  namespace: &str,
  cargo: &CargoSpec,
  force_pull: bool,
  pg: &indicatif::ProgressBar,
  display: &ImagePullProgress<'_>,
) -> IoResult<(String, &'static str)> {
  let container = utils::docker::single_application_container(cargo)?;
  let existing = bootstrap_container(docker, key).await?;
  if existing.is_none() || force_pull {
    ensure_image(container, docker, force_pull, pg, display).await?;
  }
  let phase = |message| {
    utils::progress::set_state_message(
      pg,
      display.summary,
      message,
      display.output,
    )
  };
  let id = match existing {
    Some((id, true)) => return Ok((id, "Unchanged")),
    Some((id, false)) => id,
    None => {
      phase("Creating")?;
      utils::docker::create_cargo_container(cargo, namespace, docker)
        .await?
        .id
    }
  };
  phase("Starting")?;
  docker
    .start_container(&id, None::<StartContainerOptions>)
    .await
    .map_err(|err| {
      err.map_err_context(|| format!("Unable to start cargo {key}"))
    })?;
  Ok((id, "Running"))
}

fn daemon_args(args: &InstallOpts) -> IoResult<NanocldArg> {
  let (docker_host, is_docker_desktop) = utils::docker::docker_host(
    args.docker_host.as_deref(),
    args.is_docker_desktop,
  )?;
  let docker_uds_path = utils::docker::local_socket(&docker_host)?.to_owned();
  let home_dir = std::env::var("HOME").map_err(|err| {
    IoError::interrupted("Unable to get $HOME env variable", &err.to_string())
  })?;
  let state_dir = match &args.state_dir {
    Some(state_dir) => state_dir.to_owned(),
    None => {
      if is_docker_desktop {
        format!("{}/.nanocl/state", home_dir)
      } else {
        "/var/lib/nanocl".to_owned()
      }
    }
  };
  let conf_dir = args.conf_dir.as_deref().unwrap_or("/etc/nanocl").to_owned();
  let gateway = match &args.gateway {
    None => {
      if is_docker_desktop {
        "127.0.0.1".to_owned()
      } else {
        unix::network::get_default_ip()?.to_string()
      }
    }
    Some(gateway) => gateway.clone(),
  };
  let advertise_addr = match &args.advertise_addr {
    None => gateway.clone(),
    Some(advertise_addr) => advertise_addr.clone(),
  };
  let group = args.group.as_deref().unwrap_or("nanocl");
  let hosts = args
    .daemon_hosts
    .clone()
    .unwrap_or(vec!["unix:///run/nanocl/nanocl.sock".into()]);
  let group = Group::from_name(group)
    .map_err(|err| IoError::with_context("Group", err.into()))?
    .ok_or(IoError::not_found(
      "Group",
      &format!(
        "Error cannot find group: {group}\n\
  Those command can help:\n\
  sudo groupadd {group}\n\
  sudo usermod -aG {group} $USER\n\
  newgrp {group}\n"
      ),
    ))?;
  let hostname = match &args.hostname {
    Some(hostname) => hostname.to_owned(),
    None => unix::network::get_hostname()?,
  };
  let docker_uds_host_path =
    utils::docker::socket_host_path(&docker_uds_path, is_docker_desktop)
      .to_owned();
  Ok(NanocldArg {
    docker_host,
    docker_uds_path,
    docker_uds_host_path,
    state_dir,
    conf_dir,
    gateway,
    hosts,
    hostname,
    advertise_addr,
    is_docker_desktop,
    gid: group.gid.into(),
    home_dir,
    channel: crate::version::CHANNEL.to_owned(),
  })
}

/// Bootstrap Docker services, then apply the selected Cargoes through nanocld.
pub async fn exec_install(args: &InstallOpts) -> IoResult<()> {
  let nanocld_args = daemon_args(args)?;
  let is_docker_desktop = nanocld_args.is_docker_desktop;
  let installer =
    utils::installer::get_template(args.template.as_deref(), None).await?;
  let data: liquid::Object = nanocld_args.clone().into();
  let installer = utils::state::compile(&installer, &data, StateRoot::None)?;
  let deployment =
    serde_yaml::from_str::<Statefile>(&installer).map_err(|err| {
      err.map_err_context(|| "Unable to extract deployment from installer")
    })?;
  let cargoes = deployment
    .cargoes
    .filter(|cargoes| !cargoes.is_empty())
    .ok_or_else(|| {
      IoError::invalid_data("Installer", "No core Cargoes found")
    })?;
  let namespace = deployment.namespace.as_deref().unwrap_or("system");
  let targets_daemon = plugins::targets_daemon(namespace, &cargoes)?;
  let selected = plugins::select(args, targets_daemon)?;
  let mut manifests = Vec::new();
  for plugin in selected {
    let raw =
      utils::installer::get_template(args.template.as_deref(), Some(plugin))
        .await?;
    // Validate the selection before changing Docker. Existing daemons can use a
    // different state directory, which is resolved from the API below.
    let cargo = plugins::render(
      plugin,
      &raw,
      &nanocld_args.state_dir,
      nanocld_args.gid,
      is_docker_desktop,
      &nanocld_args.channel,
    )?;
    manifests.push((plugin, raw, cargo));
  }
  let daemon_url =
    plugins::daemon_url(is_docker_desktop, &nanocld_args.home_dir);
  if is_docker_desktop {
    std::fs::create_dir_all(format!("{}/.nanocl/run", nanocld_args.home_dir))?;
  }
  let client = NanocldClient::connect_to(&ConnectOpts {
    url: daemon_url.clone(),
    ..Default::default()
  })?;
  let docker = utils::docker::connect(&nanocld_args.docker_host)?;
  if docker_optional(
    docker
      .inspect_network("nanoclbr0", None::<InspectNetworkOptions>)
      .await,
    "Unable to inspect nanoclbr0 network",
  )?
  .is_none()
  {
    docker
      .create_network(NetworkCreateRequest {
        name: "nanoclbr0".to_owned(),
        driver: Some("bridge".to_owned()),
        internal: Some(false),
        attachable: Some(true),
        ingress: Some(false),
        enable_ipv6: Some(false),
        ..Default::default()
      })
      .await
      .map_err(|err| {
        err.map_err_context(|| "Unable to create nanoclbr0 network")
      })?;
  }
  let output = args.json.then(|| StateOutput {
    operation: "install",
    statefile: args.template.clone(),
  });
  let (progress, summary) = utils::progress::create_state_progress(
    (cargoes.len() + manifests.len()) as u64,
    "Installing",
    output.as_ref(),
  )?;
  let mut items = Vec::new();
  let mut log_targets = Vec::new();
  let result = async {
    let progress = &progress;
    let summary = &summary;
    let output = output.as_ref();
    let docker = &docker;
    let client = &client;
    let node = &nanocld_args.hostname;
    let mut daemon_config = None;
    let need_capacity = !manifests.is_empty();
    for (index, cargo) in cargoes.iter().enumerate() {
      let wait_for_daemon = targets_daemon && index + 1 == cargoes.len();
      let key = utils::process::resource_key(&cargo.name, namespace)?;
      let token = format!("cargo/{key}");
      let display = ImagePullProgress {
        progress,
        summary,
        resource: &token,
        node,
        output,
      };
      let log_targets = &mut log_targets;
      let daemon_config = &mut daemon_config;
      utils::progress::run_state_step(
        progress,
        summary,
        &mut items,
        &token,
        output,
        None,
        |pg| async move {
          let (id, status) = start_core(
            docker,
            &key,
            namespace,
            cargo,
            args.force_pull,
            &pg,
            &display,
          )
          .await?;
          log_targets.push((cargo.name.clone(), id));
          // On Desktop the daemon socket is only forwarded once vpnkit starts.
          if wait_for_daemon {
            utils::progress::set_state_message(
              &pg,
              summary,
              "Waiting for daemon",
              output,
            )?;
            let (_, id) = log_targets
              .iter()
              .find(|(name, _)| name == "ndaemon")
              .ok_or_else(|| {
                IoError::invalid_data("Installer", "Missing daemon container")
              })?;
            *daemon_config =
              Some(plugins::daemon_ready(client, id, need_capacity).await?);
          }
          Ok(status)
        },
      )
      .await?;
    }
    for (plugin, raw, mut cargo) in manifests {
      let config = daemon_config.as_ref().ok_or_else(|| {
        IoError::invalid_data("Installer", "Missing daemon configuration")
      })?;
      if config.state_dir != nanocld_args.state_dir
        || config.gid != nanocld_args.gid
      {
        cargo = plugins::render(
          plugin,
          &raw,
          &config.state_dir,
          config.gid,
          is_docker_desktop,
          &nanocld_args.channel,
        )?;
      }
      let key = utils::process::resource_key(&cargo.name, namespace)?;
      let token = format!("cargo/{key}");
      let key = key.as_str();
      let display = ImagePullProgress {
        progress,
        summary,
        resource: &token,
        node: &config.hostname,
        output,
      };
      let log_targets = &mut log_targets;
      utils::progress::run_state_step(
        progress,
        summary,
        &mut items,
        &token,
        output,
        Some((client, key, EventActorKind::Cargo)),
        |pg| async move {
          let existing = state::optional_read(client.inspect_cargo(key).await)?;
          if let Some(current) = &existing
            && !plugins::is_managed(key, current.spec.metadata.as_ref())
          {
            return Err(IoError::invalid_data(
              "Installer",
              &format!("Cargo {key} already exists outside the plugin group"),
            ));
          }
          if args.force_pull {
            for container in
              cargo.init_containers.iter().chain(&cargo.containers)
            {
              ensure_image(container, docker, true, &pg, &display).await?;
            }
          }
          let message = |phase: &str| {
            utils::progress::set_state_message(&pg, summary, phase, output)
          };
          let reload = plugins::should_reload(
            args.force_pull,
            existing.as_ref().map(|cargo| &cargo.status.actual),
          );
          let status = state::apply_cargo(
            client, key, namespace, &cargo, existing, reload, message,
          )
          .await?;
          message("Waiting for plugin")?;
          let installed =
            plugins::ready(client, plugin, key, is_docker_desktop).await?;
          for process in installed.instances {
            if process.data.state.and_then(|s| s.running) == Some(true) {
              log_targets.push((process.name, process.key));
            }
          }
          Ok(status)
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
      "Installed"
    } else {
      "Install failed"
    },
    result.is_err(),
    output.as_ref(),
  )?;
  result?;
  if is_docker_desktop {
    eprintln!("Docker desktop detected");
    eprintln!("Setting up context for docker desktop");
    let context = Context {
      name: "desktop-linux".into(),
      meta_data: ContextMetaData {
        description: "Docker desktop".into(),
      },
      endpoints: {
        let mut map = HashMap::new();
        map.insert(
          "Nanocl".into(),
          ContextEndpoint {
            host: daemon_url,
            ssl: None,
          },
        );
        map
      },
    };
    if let Err(err) = Context::write(&context) {
      eprintln!("WARN: Unable to create context for docker desktop: {err}");
    }
    if let Err(err) = Context::r#use("desktop-linux") {
      eprintln!("WARN: Unable to use context for docker desktop: {err}");
    }
  }
  if args.follow {
    log_targets
      .into_iter()
      .map(move |(name, id)| {
        let docker_ptr = docker.clone();
        async move {
          let opts = LogsOptions {
            follow: true,
            stdout: true,
            stderr: true,
            ..Default::default()
          };
          let mut stream = docker_ptr.logs(&id, Some(opts));
          while let Some(log) = stream.next().await {
            match log {
              Ok(log) => {
                match log {
                  LogOutput::StdOut { message }
                  | LogOutput::Console { message } => {
                    let message = String::from_utf8_lossy(&message);
                    print!("{name}: {message}");
                  }
                  LogOutput::StdErr { message } => {
                    let message = String::from_utf8_lossy(&message);
                    eprint!("{name}: {message}");
                  }
                  _ => {}
                };
              }
              Err(err) => {
                eprintln!("WARN: Unable to get logs: {err}");
              }
            }
          }
        }
      })
      .collect::<FuturesUnordered<_>>()
      .collect::<Vec<_>>()
      .await;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn docker_inspect_only_treats_not_found_as_absent() {
    use bollard_next::errors::Error;

    assert_eq!(docker_optional(Ok(()), "inspect").unwrap(), Some(()));
    let response = |status_code| Error::DockerResponseServerError {
      status_code,
      message: "docker error".to_owned(),
    };
    assert!(
      docker_optional::<()>(Err(response(404)), "inspect")
        .unwrap()
        .is_none()
    );
    let error =
      docker_optional::<()>(Err(response(500)), "inspect").unwrap_err();
    assert!(error.to_string().contains("inspect"));
    assert!(error.to_string().contains("docker error"));
    let error = docker_optional::<()>(
      Err(Error::IOError {
        err: std::io::Error::new(
          std::io::ErrorKind::PermissionDenied,
          "denied",
        ),
      }),
      "inspect",
    )
    .unwrap_err();
    assert!(error.to_string().to_ascii_lowercase().contains("denied"));
  }

  const INSTALLER: &str = include_str!("../../../../installer.yml");

  fn render_installer(
    template: &str,
    channel: &str,
    is_docker_desktop: bool,
  ) -> Statefile {
    let socket = "/var/run/docker.sock";
    let data = liquid::object!({
      "docker_host": "unix:///var/run/docker.sock",
      "state_dir": "/tmp/state",
      "conf_dir": "/tmp/conf",
      "gateway": "127.0.0.1",
      "hostname": "localhost",
      "advertise_addr": "127.0.0.1",
      "is_docker_desktop": is_docker_desktop,
      "gid": 0,
      "home_dir": "/tmp/home",
      "channel": channel,
      "docker_uds_path": socket,
      "docker_uds_host_path": utils::docker::socket_host_path(socket, is_docker_desktop),
    });
    let installer =
      utils::state::compile(template, &data, StateRoot::None).unwrap();
    serde_yaml::from_str(&installer).unwrap()
  }

  #[test]
  fn installer_uses_embedded_storage_and_metrics() {
    for channel in ["nightly", "stable"] {
      for desktop in [false, true] {
        let cargoes = render_installer(INSTALLER, channel, desktop)
          .cargoes
          .unwrap();
        assert!(plugins::targets_daemon("system", &cargoes).unwrap());
        assert!(!plugins::targets_daemon("global", &cargoes).unwrap());
        let names = cargoes.iter().map(|c| c.name.as_str()).collect::<Vec<_>>();
        let mut expected = vec!["ndaemon"];
        if desktop {
          expected.push("ncvpnkit");
        }
        assert_eq!(names, expected);
        let socket = if desktop {
          "/var/run/docker.sock.raw:/var/run/docker.sock"
        } else {
          "/var/run/docker.sock:/var/run/docker.sock"
        };
        for cargo in &cargoes {
          let container =
            utils::docker::single_application_container(cargo).unwrap();
          if cargo.name == "ndaemon" {
            let host = container.container_config.host_config.as_ref().unwrap();
            assert!(host.binds.as_ref().unwrap().iter().any(|b| b == socket));
          }
        }
      }
    }
  }

  #[test]
  fn dev_installer_bootstraps_only_the_watched_core() {
    let compose: serde_yaml::Value =
      serde_yaml::from_str(include_str!("../../../../docker-compose.yaml"))
        .unwrap();
    let services = compose["services"].as_mapping().unwrap();
    assert_eq!(services.len(), 2);
    for desktop in [false, true] {
      let state = render_installer(
        include_str!("../../../../dev/installer.yml"),
        "nightly",
        desktop,
      );
      let cargoes = state.cargoes.unwrap();
      assert!(
        plugins::targets_daemon(state.namespace.as_deref().unwrap(), &cargoes)
          .unwrap()
      );
      let names = cargoes.iter().map(|c| c.name.as_str()).collect::<Vec<_>>();
      assert_eq!(
        names,
        if desktop {
          vec!["ndaemon", "ncvpnkit"]
        } else {
          vec!["ndaemon"]
        }
      );
      for cargo in &cargoes {
        let config = &utils::docker::single_application_container(cargo)
          .unwrap()
          .container_config;
        let binary = if cargo.name == "ndaemon" {
          "nanocld"
        } else {
          "ncvpnkit"
        };
        let service = &services[binary];
        assert_eq!(service["image"].as_str(), config.image.as_deref());
        let compose_cmd: Vec<String> =
          serde_yaml::from_value(service["command"].clone()).unwrap();
        let cmd = config.cmd.as_ref().unwrap();
        assert_eq!(&cmd[..4], &compose_cmd[..4]);
        assert_eq!(cmd[0], "watch");
        assert!(cmd[4].contains(&format!("--features dev -p {binary}")));
        let binds =
          config.host_config.as_ref().unwrap().binds.as_ref().unwrap();
        let socket = if desktop {
          "//run/guest-services/nanocl"
        } else {
          "/run/nanocl"
        };
        assert!(binds.contains(&format!("{socket}:/run/nanocl")));
        if cargo.name == "ndaemon" {
          let ports = cargo.port_bindings.as_ref().unwrap();
          assert!(
            ports.contains_key("8585/tcp") && ports.contains_key("9443/tcp")
          );
          assert!(binds.iter().any(|b| b == "/tmp/state:/tmp/state"));
        }
      }
    }
  }

  #[test]
  fn bootstrap_requires_owned_container_identity() {
    let key = "system.ndaemon";
    let inspect = ContainerInspectResponse {
      id: Some("bootstrap".into()),
      config: Some(bollard_next::models::ContainerConfig {
        labels: Some(HashMap::from([
          ("io.nanocl".into(), "enabled".into()),
          ("io.nanocl.kind".into(), "cargo".into()),
          ("io.nanocl.c".into(), key.into()),
        ])),
        ..Default::default()
      }),
      ..Default::default()
    };
    assert_eq!(
      bootstrap_identity(key, inspect.clone()).unwrap(),
      ("bootstrap".into(), false)
    );
    assert!(bootstrap_identity("system.ncproxy", inspect.clone()).is_err());
    assert!(
      bootstrap_identity(key, ContainerInspectResponse::default()).is_err()
    );
    for label in [
      "io.nanocl.cargo.incarnation",
      "io.nanocl.cargo.spec",
      "io.nanocl.cargo.operation",
    ] {
      let mut managed = inspect.clone();
      managed
        .config
        .as_mut()
        .unwrap()
        .labels
        .as_mut()
        .unwrap()
        .insert(label.into(), "managed".into());
      assert!(bootstrap_identity(key, managed).is_err());
    }
  }

  #[test]
  fn remote_docker_is_rejected_before_bootstrap() {
    use clap::Parser;
    for host in [
      "http://host:2375",
      "https://host:2376",
      "tcp://host:2375",
      "ssh://host",
      "unix://host/socket",
      "unix://",
    ] {
      for flags in [
        &[][..],
        &["--minimal"],
        &["--plugins", "ncproxy"],
        &["--docker-desktop", "--json"],
      ] {
        let args = InstallOpts::try_parse_from(
          ["install", "--docker-host", host].iter().chain(flags),
        )
        .unwrap();
        let Err(err) = daemon_args(&args) else {
          panic!("accepted remote Docker host {host}");
        };
        assert!(err.to_string().contains("Remote Docker installation"));
      }
    }
    for path in [
      "/var/run/docker.sock",
      "/home/user/.docker/desktop/docker.sock",
    ] {
      assert_eq!(
        utils::docker::local_socket(&format!("unix://{path}")).unwrap(),
        path
      );
    }
  }

  #[test]
  fn system_plugins_cannot_be_bootstrapped_inline() {
    let mut cargoes = render_installer(INSTALLER, "nightly", false)
      .cargoes
      .unwrap();
    let mut inline = cargoes[0].clone();
    for plugin in crate::models::INSTALL_PLUGINS {
      inline.name = plugin.name.into();
      cargoes.push(inline.clone());
      assert!(plugins::targets_daemon("system", &cargoes).is_err());
      assert!(!plugins::targets_daemon("global", &cargoes).unwrap());
      cargoes.pop();
    }
  }
}
