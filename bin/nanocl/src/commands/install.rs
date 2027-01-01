use std::collections::HashMap;
use std::time::Duration;

use bollard_next::{
  container::LogOutput,
  models::NetworkCreateRequest,
  query_parameters::{
    InspectNetworkOptions, LogsOptions, StartContainerOptions,
  },
};
use futures::{StreamExt, stream::FuturesUnordered};
use nix::unistd::Group;

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_utils::unix;
use nanocld_client::stubs::statefile::Statefile;

use crate::{
  models::{
    Context, ContextEndpoint, ContextMetaData, ImagePullProgress, InstallOpts,
    NanocldArg, StateOutput, StateRoot,
  },
  utils,
};

#[cfg(target_arch = "x86_64")]
pub(super) fn supports_modern_cockroachdb_image() -> bool {
  const EXTENDED_FEATURES_LEAF: u32 = 0x8000_0001;
  const LAHF_SAHF_BIT: u32 = 1 << 0;

  // Rust does not expose LAHF/SAHF through is_x86_feature_detected!.
  let maximum_extended_leaf = std::arch::x86_64::__cpuid(0x8000_0000).eax;
  let has_lahf_sahf = maximum_extended_leaf >= EXTENDED_FEATURES_LEAF
    && (std::arch::x86_64::__cpuid(EXTENDED_FEATURES_LEAF).ecx & LAHF_SAHF_BIT
      != 0);

  has_lahf_sahf
    && std::is_x86_feature_detected!("cmpxchg16b")
    && std::is_x86_feature_detected!("popcnt")
    && std::is_x86_feature_detected!("sse3")
    && std::is_x86_feature_detected!("ssse3")
    && std::is_x86_feature_detected!("sse4.1")
    && std::is_x86_feature_detected!("sse4.2")
    // x86-64-v3 is cumulative. Rust's AVX detection also verifies that the
    // operating system has enabled XSAVE state for XMM and YMM registers.
    && std::is_x86_feature_detected!("avx")
    && std::is_x86_feature_detected!("avx2")
    && std::is_x86_feature_detected!("bmi1")
    && std::is_x86_feature_detected!("bmi2")
    && std::is_x86_feature_detected!("f16c")
    && std::is_x86_feature_detected!("fma")
    && std::is_x86_feature_detected!("lzcnt")
    && std::is_x86_feature_detected!("movbe")
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn supports_modern_cockroachdb_image() -> bool {
  true
}

pub(super) fn docker_resource_exists<T>(
  result: Result<T, bollard_next::errors::Error>,
  context: &str,
) -> IoResult<bool> {
  match result {
    Ok(_) => Ok(true),
    Err(bollard_next::errors::Error::DockerResponseServerError {
      status_code: 404,
      ..
    }) => Ok(false),
    Err(err) => Err(err.map_err_context(|| context).into()),
  }
}

/// This function is called when running `nanocl install`
/// It will install nanocl system containers
///
pub async fn exec_install(args: &InstallOpts) -> IoResult<()> {
  let home_dir = std::env::var("HOME").map_err(|err| {
    IoError::interrupted("Unable to get $HOME env variable", &err.to_string())
  })?;
  let detected_host = utils::docker::detect_docker_host()?;
  let (docker_host, is_docker_desktop) = match &args.docker_host {
    Some(docker_host) => (docker_host.to_owned(), args.is_docker_desktop),
    None => detected_host,
  };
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
  let docker_uds_path = if docker_host.starts_with("unix://") {
    Some(docker_host.replace("unix://", ""))
  } else {
    None
  };
  let docker_uds_host_path =
    if is_docker_desktop && docker_host.starts_with("unix://") {
      Some("/var/run/docker.sock.raw".to_owned())
    } else {
      docker_uds_path.clone()
    };
  let nanocld_args = NanocldArg {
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
    supports_modern_cockroachdb_image: supports_modern_cockroachdb_image(),
    gid: group.gid.into(),
    home_dir: home_dir.clone(),
    channel: crate::version::CHANNEL.to_owned(),
  };
  let installer = utils::installer::get_template(args.template.clone()).await?;
  let data: liquid::Object = nanocld_args.clone().into();
  let installer = utils::state::compile(&installer, &data, StateRoot::None)?;
  let deployment =
    serde_yaml::from_str::<Statefile>(&installer).map_err(|err| {
      err.map_err_context(|| "Unable to extract deployment from installer")
    })?;
  let cargoes = deployment
    .cargoes
    .ok_or(IoError::invalid_data("Cargoes", "Not founds"))?;
  let docker = utils::docker::connect(&nanocld_args.docker_host)?;
  if !docker_resource_exists(
    docker
      .inspect_network("nanoclbr0", None::<InspectNetworkOptions>)
      .await,
    "Unable to inspect nanoclbr0 network",
  )? {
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
  let namespace = deployment.namespace.as_deref().unwrap_or("system");
  let output = args.json.then(|| StateOutput {
    operation: "install",
    statefile: args.template.clone(),
  });
  let (progress, summary) = utils::progress::create_state_progress(
    cargoes.len() as u64,
    "Installing",
    output.as_ref(),
  )?;
  let mut items = Vec::new();
  let result = async {
    let progress = &progress;
    let summary = &summary;
    let output = output.as_ref();
    let docker = &docker;
    let node = &nanocld_args.hostname;
    for cargo in &cargoes {
      let token = format!("cargo/{namespace}.{}", cargo.name);
      let resource = token.as_str();
      utils::progress::run_state_step(
        progress,
        summary,
        &mut items,
        &token,
        output,
        None,
        |pg| async move {
          let container = utils::docker::single_application_container(cargo)?;
          let image = container.container_config.image.as_deref().ok_or(
            IoError::invalid_data(
              format!("Cargo {} image", cargo.name),
              "is not specified".to_owned(),
            ),
          )?;
          let image_details = image.split(':').collect::<Vec<_>>();
          let [image_name, image_tag] = image_details[..] else {
            return Err(IoError::invalid_data(
              format!("Cargo {} image", cargo.name),
              "invalid format expect image:tag".into(),
            ));
          };
          let image_exists = docker_resource_exists(
            docker.inspect_image(image).await,
            &format!("Unable to inspect image for cargo {}", cargo.name),
          )?;
          if !image_exists || args.force_pull {
            utils::progress::set_state_message(
              &pg, summary, "Pulling", output,
            )?;
            utils::docker::install_image(
              image_name,
              image_tag,
              docker,
              &ImagePullProgress {
                progress,
                summary,
                resource,
                node,
                output,
              },
            )
            .await?;
          }
          utils::progress::set_state_message(&pg, summary, "Creating", output)?;
          let container =
            utils::docker::create_cargo_container(cargo, namespace, docker)
              .await?;
          utils::progress::set_state_message(&pg, summary, "Starting", output)?;
          docker
            .start_container(&container.id, None::<StartContainerOptions>)
            .await
            .map_err(|err| {
              err.map_err_context(|| {
                format!("Unable to start cargo {}", cargo.name)
              })
            })?;
          ntex::time::sleep(Duration::from_secs(2)).await;
          Ok("Running")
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
            host: format!("unix://{home_dir}/.nanocl/run/nanocl.sock"),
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
    cargoes
      .into_iter()
      .map(move |cargo| {
        let docker_ptr = docker.clone();
        async move {
          let opts = LogsOptions {
            follow: true,
            stdout: true,
            stderr: true,
            ..Default::default()
          };
          let mut stream =
            docker_ptr.logs(&format!("system.{}.c", cargo.name), Some(opts));
          while let Some(log) = stream.next().await {
            match log {
              Ok(log) => {
                match log {
                  LogOutput::StdOut { message } => {
                    let message = String::from_utf8_lossy(&message);
                    print!("{}: {}", cargo.name, message);
                  }
                  LogOutput::StdErr { message } => {
                    let message = String::from_utf8_lossy(&message);
                    eprint!("{}: {}", cargo.name, message);
                  }
                  LogOutput::Console { message } => {
                    let message = String::from_utf8_lossy(&message);
                    print!("{}: {}", cargo.name, message);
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

    assert!(docker_resource_exists(Ok(()), "inspect").unwrap());
    let response = |status_code| Error::DockerResponseServerError {
      status_code,
      message: "docker error".to_owned(),
    };
    assert!(
      !docker_resource_exists::<()>(Err(response(404)), "inspect").unwrap()
    );
    let error =
      docker_resource_exists::<()>(Err(response(500)), "inspect").unwrap_err();
    assert!(error.to_string().contains("inspect"));
    assert!(error.to_string().contains("docker error"));
    let error = docker_resource_exists::<()>(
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

  fn render_installer(
    channel: &str,
    is_docker_desktop: bool,
    supports_modern_cockroachdb_image: bool,
  ) -> Statefile {
    let data = liquid::object!({
      "docker_host": "unix:///var/run/docker.sock",
      "state_dir": "/tmp/state",
      "conf_dir": "/tmp/conf",
      "gateway": "127.0.0.1",
      "hostname": "localhost",
      "advertise_addr": "127.0.0.1",
      "is_docker_desktop": is_docker_desktop,
      "supports_modern_cockroachdb_image": supports_modern_cockroachdb_image,
      "gid": 0,
      "home_dir": "/tmp/home",
      "channel": channel,
      "docker_uds_path": "/var/run/docker.sock",
      "docker_uds_host_path": "/var/run/docker.sock",
    });
    let installer = utils::state::compile(
      include_str!("../../../../installer.yml"),
      &data,
      StateRoot::None,
    )
    .unwrap();
    serde_yaml::from_str(&installer).unwrap()
  }

  #[test]
  fn installer_uses_built_in_node_metrics() {
    for channel in ["nightly", "stable"] {
      for desktop in [false, true] {
        let cargoes = render_installer(channel, desktop, true).cargoes.unwrap();
        let names = cargoes.iter().map(|c| c.name.as_str()).collect::<Vec<_>>();
        let mut expected = vec!["nstore", "ncproxy", "ncdns", "ndaemon"];
        if desktop {
          expected.push("ncvpnkit");
        }
        assert_eq!(names, expected);
      }
    }
  }

  fn nstore_image(supports_modern_cockroachdb_image: bool) -> String {
    let deployment =
      render_installer("nightly", false, supports_modern_cockroachdb_image);
    let nstore = deployment
      .cargoes
      .unwrap()
      .into_iter()
      .find(|cargo| cargo.name == "nstore")
      .unwrap();
    utils::docker::single_application_container(&nstore)
      .unwrap()
      .container_config
      .image
      .clone()
      .unwrap()
  }

  #[test]
  fn installer_selects_cockroachdb_image_for_x86_64_v3_support() {
    assert_eq!(
      nstore_image(true),
      "docker.io/cockroachdb/cockroach:v25.4.13"
    );
    assert_eq!(
      nstore_image(false),
      "docker.io/cockroachdb/cockroach:v23.1.30"
    );
  }
}
