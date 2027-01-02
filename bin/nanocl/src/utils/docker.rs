use std::{
  collections::HashMap,
  ffi::OsString,
  path::{Path, PathBuf},
};

use futures::StreamExt;

use bollard_next::models::{
  ContainerCreateResponse, HostConfig, RestartPolicy, RestartPolicyNameEnum,
};
use bollard_next::query_parameters::CreateContainerOptions;
use bollard_next::query_parameters::CreateImageOptions;
use bollard_next::{API_DEFAULT_VERSION, Docker};

use nanocl_error::io::{FromIo, IoError, IoResult};

use nanocld_client::stubs::cargo_spec::{
  CARGO_CONTAINER_POSITION_LABEL, CargoSpec, Config, ContainerSpec,
};

use crate::models::{DockerContextMeta, ImagePullProgress};
use crate::utils::hash;
use crate::utils::state_progress::{
  clear_layers, image_output_record, render_image_progress,
};

const LABEL_CARGO_NETWORK_MODE: &str = "io.nanocl.cargo.network-mode";
const DEFAULT_CARGO_NETWORK_MODE: &str = "nanoclbr0";

fn cargo_network_mode(cargo: &CargoSpec) -> &str {
  cargo
    .network_mode
    .as_ref()
    .map_or(DEFAULT_CARGO_NETWORK_MODE, |mode| mode.as_str())
}

/// Install image directly with docker and output progress
pub async fn install_image(
  from_image: &str,
  tag: &str,
  docker_api: &Docker,
  image_progress: &ImagePullProgress<'_>,
) -> IoResult<()> {
  let ImagePullProgress {
    progress,
    summary,
    resource,
    node,
    output,
  } = *image_progress;
  let options = Some(CreateImageOptions {
    from_image: Some(from_image.to_owned()),
    tag: Some(tag.to_owned()),
    ..Default::default()
  });
  let mut stream = docker_api.create_image(options, None, None);
  let mut layers = HashMap::new();
  let image = format!("{from_image}:{tag}");
  let result = async {
    while let Some(res) = stream.next().await {
      let data = match res {
        Ok(data) => data,
        Err(err) => {
          let err: IoError =
            err.map_err_context(|| "Install image stream failed").into();
          if let Some(output) = output {
            output.emit(image_output_record(
              resource,
              &image,
              node,
              None,
              Some("failed"),
              Some(&err.to_string()),
            ))?;
          }
          return Err(err);
        }
      };
      if let Some(output) = output {
        output.emit(image_output_record(
          resource,
          &image,
          node,
          Some(&data),
          None,
          None,
        ))?;
      } else if !progress.is_hidden() {
        render_image_progress(
          node,
          &image,
          &data,
          progress,
          summary,
          &mut layers,
        );
      }
      if let Some(error) = data
        .error_detail
        .as_ref()
        .and_then(|detail| detail.message.as_deref())
      {
        return Err(IoError::other("Install image", error));
      }
    }
    if let Some(output) = output {
      output.emit(image_output_record(
        resource,
        &image,
        node,
        None,
        Some("downloaded"),
        None,
      ))?;
    }
    Ok(())
  }
  .await;
  clear_layers(progress, &mut layers, None);
  result
}

/// Generate a docker client from the docker host
pub fn connect(docker_host: &str) -> IoResult<Docker> {
  let docker = match &docker_host {
    docker_host if docker_host.starts_with("unix://") => {
      #[cfg(not(target_os = "windows"))]
      {
        let path = docker_host.trim_start_matches("unix://");
        if !std::path::Path::new(&path).exists() {
          return Err(IoError::not_found(
            "Unix socket file can't be found at",
            path,
          ));
        }
        Docker::connect_with_unix(path, 120, API_DEFAULT_VERSION).map_err(
          |err| {
            err.map_err_context(|| {
              format!("Unable to connect to docker at {path}")
            })
          },
        )?
      }
      #[cfg(target_os = "windows")]
      {
        return Err(IoError::invalid_data(
          "Url",
          "Unix socket file is not supported on windows",
        ));
      }
    }
    docker_host
      if docker_host.starts_with("http://")
        | docker_host.starts_with("https://") =>
    {
      Docker::connect_with_http(docker_host, 120, API_DEFAULT_VERSION).map_err(
        |err| {
          err.map_err_context(|| {
            format!("Unable to connect to docker at {docker_host}")
          })
        },
      )?
    }
    _ => {
      return Err(IoError::invalid_data(
        "Url",
        &format!("{docker_host} have invalid schema"),
      ));
    }
  };
  Ok(docker)
}

/// Hook labels for a container
pub fn hook_labels(
  key: &str,
  namespace: &str,
  replica_id: &str,
  cargo: &CargoSpec,
  container: &ContainerSpec,
  labels: &HashMap<String, String>,
) -> HashMap<String, String> {
  let mut hooked_labels = labels.clone();
  hooked_labels.insert("io.nanocl".to_owned(), "enabled".to_owned());
  hooked_labels.insert("io.nanocl.kind".to_owned(), "cargo".to_owned());
  hooked_labels.insert("io.nanocl.c".to_owned(), key.to_owned());
  hooked_labels.insert("io.nanocl.n".to_owned(), namespace.to_owned());
  hooked_labels.insert("io.nanocl.not-init-c".to_owned(), "true".to_owned());
  hooked_labels
    .insert("io.nanocl.cargo.replica".to_owned(), replica_id.to_owned());
  hooked_labels
    .insert("io.nanocl.cargo.replica-ordinal".to_owned(), "0".to_owned());
  hooked_labels.insert(
    "io.nanocl.cargo.container".to_owned(),
    container.name.clone(),
  );
  hooked_labels.insert("io.nanocl.cargo.role".to_owned(), "app".to_owned());
  hooked_labels.insert(
    "io.nanocl.cargo.essential".to_owned(),
    container.essential.to_string(),
  );
  hooked_labels.insert(
    LABEL_CARGO_NETWORK_MODE.to_owned(),
    cargo_network_mode(cargo).to_owned(),
  );
  hooked_labels
    .insert(CARGO_CONTAINER_POSITION_LABEL.to_owned(), "0".to_owned());
  hooked_labels.insert(
    "com.docker.compose.project".to_owned(),
    format!("nanocl_{namespace}"),
  );
  hooked_labels
}

fn hook_config_binds(config: &Config) -> IoResult<Config> {
  let Some(host_config) = &config.host_config else {
    return Ok(config.clone());
  };
  let Some(binds) = &host_config.binds else {
    return Ok(config.clone());
  };
  let mut new_binds = Vec::new();
  for bind in binds {
    let bind_split = bind.split(':').collect::<Vec<&str>>();
    let new_bind = if bind_split.len() == 2 {
      let host_path = bind_split[0];
      if host_path.starts_with('.') {
        let curr_path = std::env::current_dir()?;
        let path = std::path::Path::new(&curr_path)
          .join(std::path::PathBuf::from(host_path));
        let path = path.display().to_string();
        format!("{}:{}", path, bind_split[1])
      } else {
        bind.clone()
      }
    } else {
      bind.clone()
    };
    new_binds.push(new_bind);
  }
  Ok(Config {
    host_config: Some(HostConfig {
      binds: Some(new_binds),
      ..host_config.clone()
    }),
    ..config.clone()
  })
}

fn hook_container_binds(container: &ContainerSpec) -> IoResult<ContainerSpec> {
  Ok(ContainerSpec {
    container_config: hook_config_binds(&container.container_config)?,
    ..container.clone()
  })
}

/// Hook Cargo binds to replace relative paths with absolute paths.
pub fn hook_binds(cargo: &CargoSpec) -> IoResult<CargoSpec> {
  Ok(CargoSpec {
    init_containers: cargo
      .init_containers
      .iter()
      .map(hook_container_binds)
      .collect::<IoResult<Vec<_>>>()?,
    containers: cargo
      .containers
      .iter()
      .map(hook_container_binds)
      .collect::<IoResult<Vec<_>>>()?,
    ..cargo.clone()
  })
}

/// Select the only application container supported by the local installer.
pub fn single_application_container(
  cargo: &CargoSpec,
) -> IoResult<&ContainerSpec> {
  match cargo.containers.as_slice() {
    [container] => Ok(container),
    [] => Err(IoError::invalid_data(
      format!("Cargo {} containers", cargo.name),
      "no application container is declared".to_owned(),
    )),
    _ => Err(IoError::invalid_data(
      format!("Cargo {} containers", cargo.name),
      "the local installer supports exactly one application container"
        .to_owned(),
    )),
  }
}

/// Project final Cargo-level networking onto the local installer's one
/// application container.
fn installer_container_config(
  cargo: &CargoSpec,
  container: &ContainerSpec,
) -> Config {
  let mut config = container.container_config.clone();
  let mut host_config = config.host_config.clone().unwrap_or_default();
  if !matches!(host_config.network_mode.as_deref(), Some("host" | "none")) {
    host_config.network_mode = Some(cargo_network_mode(cargo).to_owned());
  }
  if let Some(port_bindings) = &cargo.port_bindings {
    host_config.port_bindings = Some(port_bindings.clone());
    let exposed_ports = config.exposed_ports.get_or_insert_default();
    for port in port_bindings.keys() {
      if !exposed_ports.contains(port) {
        exposed_ports.push(port.clone());
      }
    }
  }
  config.host_config = Some(host_config);
  config
}

/// Create a container from a cargo config
pub async fn create_cargo_container(
  cargo: &CargoSpec,
  namespace: &str,
  docker: &Docker,
) -> IoResult<ContainerCreateResponse> {
  let hooked_cargo = hook_binds(cargo)?;
  let name = &hooked_cargo.name;
  let declared = single_application_container(&hooked_cargo)?;
  let config = installer_container_config(&hooked_cargo, declared);
  let key =
    nanocld_client::stubs::resource_key::ResourceKey::new(name, namespace)
      .map_err(|err| IoError::invalid_input("Cargo key", &err.to_string()))?
      .to_string();
  let host_config = config.host_config.clone().unwrap_or_default();
  let replica_id = uuid::Uuid::new_v4().to_string();
  let hooked_container = Config {
    labels: Some(hook_labels(
      &key,
      namespace,
      &replica_id,
      &hooked_cargo,
      declared,
      &config.labels.clone().unwrap_or_default(),
    )),
    host_config: Some(HostConfig {
      network_mode: Some(
        host_config.network_mode.unwrap_or("nanoclbr0".to_owned()),
      ),
      restart_policy: Some(RestartPolicy {
        name: Some(RestartPolicyNameEnum::ALWAYS),
        ..Default::default()
      }),
      ..host_config
    }),
    ..config
  };
  let container = docker
    .create_container(
      Some(CreateContainerOptions {
        name: Some(format!("{key}.c")),
        ..Default::default()
      }),
      hooked_container,
    )
    .await
    .map_err(|err| err.map_err_context(|| format!("Cargo {name}")))?;
  Ok(container)
}

/// Both the daemon and the installer need a local Unix socket.
pub(crate) fn local_socket(host: &str) -> IoResult<&str> {
  host
    .strip_prefix("unix://")
    .filter(|path| path.starts_with('/') && path.len() > 1)
    .ok_or_else(|| {
      IoError::invalid_input(
        "Installer",
        "Remote Docker installation is unsupported. Run the command on \
         the Docker host using a local unix:///path/to/docker.sock endpoint.",
      )
    })
}

pub(crate) fn socket_host_path(socket: &str, desktop: bool) -> &str {
  if desktop {
    "/var/run/docker.sock.raw"
  } else {
    socket
  }
}

fn docker_config_dir(
  config: Option<OsString>,
  home: Option<OsString>,
) -> IoResult<PathBuf> {
  if let Some(dir) = config.filter(|dir| !dir.is_empty()) {
    return Ok(dir.into());
  }
  let home =
    home.ok_or_else(|| std::io::Error::other("Could not get $HOME"))?;
  Ok(PathBuf::from(home).join(".docker"))
}

/// A socket supplied through --docker-host or DOCKER_HOST bypasses the
/// active context, but Desktop still needs its raw socket and VPNKit.
pub(crate) fn docker_host(
  host: Option<&str>,
  desktop: bool,
) -> IoResult<(String, bool)> {
  let (host, desktop_context) = match host {
    Some(host) => (host.to_owned(), false),
    None => detect_docker_host()?,
  };
  let desktop_socket = host.strip_prefix("unix://").is_some_and(|path| {
    let path = Path::new(path);
    path.ends_with(".docker/desktop/docker.sock")
      || path.ends_with(".docker/run/docker.sock")
  });
  Ok((host, desktop || desktop_context || desktop_socket))
}

/// Never fall back to the local engine when Docker targets another host.
fn detect_docker_host() -> IoResult<(String, bool)> {
  let context = std::env::var("DOCKER_CONTEXT")
    .ok()
    .filter(|s| !s.is_empty());
  let config_dir = || {
    docker_config_dir(
      std::env::var_os("DOCKER_CONFIG"),
      std::env::var_os("HOME"),
    )
  };
  if context.is_none()
    && let Ok(host) = std::env::var("DOCKER_HOST")
    && !host.is_empty()
  {
    local_socket(&host)?;
    // A custom Desktop endpoint can live outside the standard socket paths.
    // The optional context never overrides the selected host.
    let desktop = config_dir()
      .and_then(|dir| read_context(&dir, "desktop-linux"))
      .is_ok_and(|(endpoint, _)| endpoint == host);
    return Ok((host, desktop));
  }
  let dir = config_dir()?;
  let context = if let Some(context) = context {
    context
  } else {
    let data = match std::fs::read_to_string(dir.join("config.json")) {
      Ok(data) => data,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
        return Ok(("unix:///var/run/docker.sock".into(), false));
      }
      Err(err) => return Err(err.into()),
    };
    let config =
      serde_json::from_str::<serde_json::Value>(&data).map_err(|err| {
        std::io::Error::new(
          std::io::ErrorKind::InvalidData,
          format!("Could not parse docker config: {err}"),
        )
      })?;
    config["currentContext"]
      .as_str()
      .unwrap_or("default")
      .to_owned()
  };
  if context.is_empty() || context == "default" {
    return Ok(("unix:///var/run/docker.sock".into(), false));
  }
  read_context(&dir, &context)
}

fn read_context(dir: &Path, context: &str) -> IoResult<(String, bool)> {
  let hash = hash::calculate_sha256(context);
  let path = dir.join(format!("contexts/meta/{hash}/meta.json"));
  context_endpoint(context, &std::fs::read_to_string(path)?)
}

fn context_endpoint(context: &str, data: &str) -> IoResult<(String, bool)> {
  let config =
    serde_json::from_str::<DockerContextMeta>(data).map_err(|err| {
      std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("Could not parse docker config: {err}"),
      )
    })?;
  let endpoint = config.endpoints.get("docker").ok_or_else(|| {
    IoError::invalid_data("Docker context", "Missing Docker endpoint")
  })?;
  local_socket(&endpoint.host)?;
  Ok((endpoint.host.to_owned(), context == "desktop-linux"))
}

#[cfg(test)]
mod tests {
  use nanocld_client::stubs::cargo_spec::{CargoNetworkMode, PortBinding};

  use super::*;

  #[test]
  fn desktop_socket_overrides_do_not_require_a_context() {
    for (host, desktop) in [
      ("unix:///home/user/.docker/desktop/docker.sock", true),
      ("unix:///Users/user/.docker/run/docker.sock", true),
      ("unix:///var/run/docker.sock", false),
      ("unix:///run/user/1000/docker.sock", false),
      ("unix:///home/user/other.docker/desktop/docker.sock", false),
    ] {
      assert_eq!(
        docker_host(Some(host), false).unwrap(),
        (host.to_owned(), desktop)
      );
      assert!(docker_host(Some(host), true).unwrap().1);
    }
  }

  #[test]
  fn docker_context_respects_config_and_requires_a_local_endpoint() {
    let home = Some(OsString::from("/home/user"));
    assert_eq!(
      docker_config_dir(Some("/custom".into()), home.clone()).unwrap(),
      PathBuf::from("/custom")
    );
    for config in [None, Some(OsString::new())] {
      assert_eq!(
        docker_config_dir(config, home.clone()).unwrap(),
        PathBuf::from("/home/user/.docker")
      );
    }
    assert!(context_endpoint("remote", r#"{"Endpoints":{}}"#).is_err());
    let remote = r#"{"Endpoints":{"docker":{"Host":"ssh://host"}}}"#;
    assert!(context_endpoint("desktop-linux", remote).is_err());
    let local = r#"{"Endpoints":{"docker":{"Host":"unix:///docker.sock"}}}"#;
    for (name, desktop) in [("desktop-linux", true), ("other", false)] {
      assert_eq!(
        context_endpoint(name, local).unwrap(),
        ("unix:///docker.sock".to_owned(), desktop)
      );
    }
  }

  fn container(config: Config) -> ContainerSpec {
    ContainerSpec {
      name: "api".to_owned(),
      essential: true,
      secrets: Vec::new(),
      image_pull_secret: None,
      image_pull_policy: Default::default(),
      container_config: config,
    }
  }

  #[test]
  fn installer_projects_cargo_network_and_ports_without_losing_config() {
    let port_bindings = HashMap::from([(
      "8080/tcp".to_owned(),
      Some(vec![PortBinding {
        host_ip: Some("127.0.0.1".to_owned()),
        host_port: Some("8080".to_owned()),
      }]),
    )]);
    let cargo = CargoSpec {
      name: "api".to_owned(),
      network_mode: Some(CargoNetworkMode::new("private").unwrap()),
      port_bindings: Some(port_bindings.clone()),
      ..Default::default()
    };
    let declared = container(Config {
      env: Some(vec!["KEEP=yes".to_owned()]),
      exposed_ports: Some(vec!["9000/tcp".to_owned()]),
      host_config: Some(HostConfig {
        binds: Some(vec!["data:/data".to_owned()]),
        privileged: Some(true),
        ..Default::default()
      }),
      ..Default::default()
    });

    let config = installer_container_config(&cargo, &declared);
    assert_eq!(
      config.env.as_deref(),
      Some(["KEEP=yes".to_owned()].as_slice())
    );
    let host = config.host_config.unwrap();
    assert_eq!(host.network_mode.as_deref(), Some("private"));
    assert_eq!(host.port_bindings, Some(port_bindings));
    assert_eq!(
      host.binds.as_deref(),
      Some(["data:/data".to_owned()].as_slice())
    );
    assert_eq!(host.privileged, Some(true));
    let exposed = config.exposed_ports.unwrap();
    assert!(exposed.contains(&"8080/tcp".to_owned()));
    assert!(exposed.contains(&"9000/tcp".to_owned()));
  }

  #[test]
  fn installer_preserves_valid_application_network_escapes() {
    let cargo = CargoSpec {
      name: "api".to_owned(),
      network_mode: Some(CargoNetworkMode::new("private").unwrap()),
      ..Default::default()
    };

    for mode in ["host", "none"] {
      let declared = container(Config {
        host_config: Some(HostConfig {
          network_mode: Some(mode.to_owned()),
          ..Default::default()
        }),
        ..Default::default()
      });
      let config = installer_container_config(&cargo, &declared);
      assert_eq!(
        config
          .host_config
          .and_then(|host_config| host_config.network_mode)
          .as_deref(),
        Some(mode)
      );
      let labels = hook_labels(
        "system.api",
        "system",
        "7a9778c5-6e52-49a0-99f8-b63bb15a4337",
        &cargo,
        &declared,
        &HashMap::new(),
      );
      assert_eq!(
        labels[LABEL_CARGO_NETWORK_MODE], "private",
        "application {mode} escape must retain the Cargo base mode"
      );
    }
  }

  #[test]
  fn installer_labels_describe_one_ordered_application_replica() {
    let declared = container(Config {
      image: Some("alpine:latest".to_owned()),
      ..Default::default()
    });
    let labels = hook_labels(
      "system.api",
      "system",
      "7a9778c5-6e52-49a0-99f8-b63bb15a4337",
      &CargoSpec {
        name: "api".to_owned(),
        ..Default::default()
      },
      &declared,
      &HashMap::from([("example.owner".to_owned(), "platform".to_owned())]),
    );

    assert_eq!(labels["io.nanocl"], "enabled");
    assert_eq!(labels["io.nanocl.kind"], "cargo");
    assert_eq!(labels["io.nanocl.c"], "system.api");
    assert_eq!(
      labels["io.nanocl.cargo.replica"],
      "7a9778c5-6e52-49a0-99f8-b63bb15a4337"
    );
    assert_eq!(labels["io.nanocl.cargo.replica-ordinal"], "0");
    assert_eq!(labels["io.nanocl.cargo.container"], "api");
    assert_eq!(labels["io.nanocl.cargo.role"], "app");
    assert_eq!(labels["io.nanocl.cargo.essential"], "true");
    assert_eq!(labels[LABEL_CARGO_NETWORK_MODE], "nanoclbr0");
    assert_eq!(labels[CARGO_CONTAINER_POSITION_LABEL], "0");
    assert_eq!(labels["io.nanocl.not-init-c"], "true");
    assert_eq!(labels["example.owner"], "platform");

    for mode in ["default", "host", "none"] {
      let cargo = CargoSpec {
        name: "api".to_owned(),
        network_mode: Some(CargoNetworkMode::new(mode).unwrap()),
        ..Default::default()
      };
      let labels = hook_labels(
        "system.api",
        "system",
        "7a9778c5-6e52-49a0-99f8-b63bb15a4337",
        &cargo,
        &declared,
        &HashMap::new(),
      );
      assert_eq!(labels[LABEL_CARGO_NETWORK_MODE], mode);
    }
  }
}
