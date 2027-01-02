use std::{io::IsTerminal, time::Duration};

use dialoguer::{MultiSelect, theme::ColorfulTheme};
use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocld_client::{
  ConnectOpts, NanocldClient,
  stubs::{
    cargo::CargoInspect,
    cargo_spec::CargoSpec,
    config::DaemonConfig,
    generic::{GenericClause, GenericFilter},
    statefile::Statefile,
    system::ObjPsStatusKind,
  },
};

use crate::{
  commands::state,
  models::{INSTALL_PLUGINS, InstallOpts, InstallPlugin, StateRoot},
  utils,
};

/// Additional bootstrap services do not change who owns the plugins.
pub(in crate::commands) fn targets_daemon(
  namespace: &str,
  cargoes: &[CargoSpec],
) -> IoResult<bool> {
  if namespace != "system" {
    return Ok(false);
  }
  if let Some(inline) = cargoes
    .iter()
    .find(|c| INSTALL_PLUGINS.iter().any(|p| p.name == c.name))
  {
    return Err(IoError::invalid_input(
      "Installer",
      &format!("system.{} must use its own plugin Statefile", inline.name),
    ));
  }
  Ok(cargoes.iter().any(|c| c.name == "ndaemon"))
}

fn automatic_selection(
  args: &InstallOpts,
  interactive: bool,
) -> Option<Vec<&'static InstallPlugin>> {
  if args.minimal {
    return Some(Vec::new());
  }
  if !args.plugins.is_empty() {
    return Some(
      INSTALL_PLUGINS
        .iter()
        .filter(|p| args.plugins.iter().any(|name| name == p.name))
        .collect(),
    );
  }
  if args.yes || args.json || !interactive {
    return Some(INSTALL_PLUGINS.iter().filter(|p| p.recommended).collect());
  }
  None
}

pub(super) fn select(
  args: &InstallOpts,
  targets_daemon: bool,
) -> IoResult<Vec<&'static InstallPlugin>> {
  if !targets_daemon {
    if args.minimal || !args.plugins.is_empty() {
      return Err(IoError::invalid_input(
        "Installer",
        "Plugin selection requires system.ndaemon in the installer template",
      ));
    }
    return Ok(Vec::new());
  }
  let interactive = std::io::stdin().is_terminal()
    && std::io::stdout().is_terminal()
    && std::io::stderr().is_terminal();
  if let Some(selected) = automatic_selection(args, interactive) {
    return Ok(selected);
  }
  let items = INSTALL_PLUGINS
    .iter()
    .map(|p| {
      let suffix = if p.recommended { " (recommended)" } else { "" };
      format!("{} - {}{suffix}", p.name, p.description)
    })
    .collect::<Vec<_>>();
  let defaults = INSTALL_PLUGINS
    .iter()
    .map(|p| p.recommended)
    .collect::<Vec<_>>();
  let selected = MultiSelect::with_theme(&ColorfulTheme::default())
    .with_prompt("Install plugins (Space to toggle, Enter to confirm)")
    .items(&items)
    .defaults(&defaults)
    .interact()
    .map_err(|err| {
      IoError::interrupted("Plugin selection", &err.to_string())
    })?;
  Ok(selected.into_iter().map(|i| &INSTALL_PLUGINS[i]).collect())
}

/// Each bundled Statefile owns one Cargo. All its containers are managed by nanocld.
pub(super) fn render(
  plugin: &InstallPlugin,
  raw: &str,
  state_dir: &str,
  gid: u32,
  desktop: bool,
  channel: &str,
) -> IoResult<CargoSpec> {
  let data = liquid::object!({
    "Config": { "state_dir": state_dir, "gid": gid },
    "Args": { "docker_desktop": desktop, "nightly": channel == "nightly" },
  });
  let rendered = utils::state::compile(raw, &data, StateRoot::None)?;
  let state: Statefile = serde_yaml::from_str(&rendered).map_err(|err| {
    err.map_err_context(|| format!("Invalid {} Statefile", plugin.name))
  })?;
  let key = format!("system.{}", plugin.name);
  let mut cargoes = state.cargoes.unwrap_or_default();
  if state.namespace.as_deref() != Some("system")
    || state.group.as_deref() != Some(&key)
    || state.sub_states.is_some()
    || state.secrets.is_some()
    || state.jobs.is_some()
    || state.resources.is_some()
    || state.virtual_machines.is_some()
    || cargoes.len() != 1
    || cargoes[0].name != plugin.name
    || cargoes[0].metadata.as_ref().is_some_and(|m| !m.is_object())
  {
    return Err(IoError::invalid_data(
      "Plugin Statefile",
      &format!("Expected only Cargo {key} in group {key}"),
    ));
  }
  let mut cargo = cargoes.remove(0);
  cargo
    .validate()
    .map_err(|err| IoError::invalid_data("Plugin Cargo", &err.to_string()))?;
  cargo.metadata = Some(state::insert_nanocl_group(&cargo.metadata, &key));
  utils::docker::hook_binds(&cargo)
}

pub(in crate::commands) fn is_managed(
  key: &str,
  metadata: Option<&serde_json::Value>,
) -> bool {
  metadata
    .and_then(|m| m.get("io.nanocl.group"))
    .and_then(serde_json::Value::as_str)
    == Some(key)
}

/// Pulling images does not require a rollout before the first Start.
/// A previously created plugin has no replica assignments to replace.
pub(super) fn should_reload(
  force_pull: bool,
  actual: Option<&ObjPsStatusKind>,
) -> bool {
  force_pull && actual.is_some_and(|status| *status != ObjPsStatusKind::Create)
}

/// Always address the local bootstrap socket, independently of CLI context.
pub(in crate::commands) fn daemon_url(desktop: bool, home: &str) -> String {
  if desktop {
    format!("unix://{home}/.nanocl/run/nanocl.sock")
  } else {
    "unix:///run/nanocl/nanocl.sock".to_owned()
  }
}

async fn wait_ready<T>(
  service: &str,
  mut check: impl AsyncFnMut() -> IoResult<T>,
) -> IoResult<T> {
  let mut last_error = None;
  tokio::time::timeout(Duration::from_secs(90), async {
    loop {
      match check().await {
        Ok(value) => return value,
        Err(err) => last_error = Some(err),
      }
      tokio::time::sleep(Duration::from_millis(500)).await;
    }
  })
  .await
  .map_err(|_| {
    let cause = last_error
      .map(|e| e.to_string())
      .unwrap_or_else(|| "No response".to_owned());
    IoError::other(&format!("Timed out waiting for {service}"), &cause)
  })
}

pub(in crate::commands) async fn cleanup_needs_daemon(
  mut verify: impl AsyncFnMut() -> IoResult<()>,
  check_offline: impl AsyncFnOnce() -> IoResult<()>,
) -> IoResult<bool> {
  if verify().await.is_ok() {
    return Ok(true);
  }
  // A core-only install can be removed immediately. When plugins may
  // remain, give a starting daemon time to report its Docker identity.
  let Err(offline_error) = check_offline().await else {
    return Ok(false);
  };
  wait_ready("system.ndaemon", verify)
    .await
    .map_err(|_| offline_error)?;
  Ok(true)
}

pub(in crate::commands) async fn verify_daemon(
  client: &NanocldClient,
  id: &str,
) -> IoResult<()> {
  let daemon = client.inspect_cargo("system.ndaemon").await?;
  if !daemon.instances.iter().any(|p| p.key == id) {
    return Err(IoError::other(
      "Installer",
      "The daemon socket has not reported the selected Docker container",
    ));
  }
  Ok(())
}

pub(super) async fn daemon_ready(
  client: &NanocldClient,
  id: &str,
  need_capacity: bool,
) -> IoResult<DaemonConfig> {
  wait_ready("system.ndaemon", async || {
    verify_daemon(client, id).await?;
    let config = client.info().await?.config;
    if need_capacity {
      // Cargo placement needs a persisted capacity sample even on a single machine.
      let since = chrono::Utc::now() - chrono::Duration::minutes(4);
      let filter = GenericFilter::new()
        .r#where("kind", GenericClause::Eq("nanocl.io/metrs".into()))
        .r#where("node_name", GenericClause::Eq(config.hostname.clone()))
        .r#where("created_at", GenericClause::Ge(since.to_rfc3339()))
        .limit(1);
      if client.list_metric(Some(&filter)).await?.is_empty() {
        return Err(IoError::other(
          "Installer",
          "Waiting for a local capacity metric",
        ));
      }
    }
    Ok(config)
  })
  .await
}

pub(super) async fn ready(
  client: &NanocldClient,
  plugin: &InstallPlugin,
  key: &str,
  desktop: bool,
) -> IoResult<CargoInspect> {
  let kind = format!("{}.io/rule", plugin.name);
  let url = format!("unix://{}", plugin.socket);
  wait_ready(key, async || {
    let cargo = client.inspect_cargo(key).await?;
    if cargo.status.actual != ObjPsStatusKind::Start
      || cargo.instance_running == 0
    {
      return Err(IoError::other("Plugin", "Waiting for a running Cargo"));
    }
    let registration = client.inspect_resource_kind(&kind).await?;
    if !registration
      .versions
      .iter()
      .any(|v| v.data.url.as_deref() == Some(&url))
    {
      return Err(IoError::other(
        "Plugin",
        &format!("Waiting for {kind} registration"),
      ));
    }
    // Docker Desktop only forwards the daemon socket to the host.
    if !desktop {
      let controller = NanocldClient::connect_to(&ConnectOpts {
        url: url.clone(),
        version: Some(String::new()),
        ssl: None,
      })?;
      let response = controller.send_get("health", None::<()>).await?;
      if !response.status().is_success() {
        return Err(IoError::other("Plugin", "Health check failed"));
      }
    }
    Ok(cargo)
  })
  .await
}

#[cfg(test)]
mod tests {
  use super::*;
  use clap::Parser;

  #[test]
  fn selection_defaults_and_explicit_names() {
    use crate::models::{Cli, Command};
    let cli = Cli::try_parse_from([
      "nanocl",
      "install",
      "-t",
      "installer.yml",
      "--plugins",
      "ncproxy",
      "ncdns",
      "--json",
    ])
    .unwrap();
    let Command::Install(install) = cli.command else {
      panic!("expected install command");
    };
    assert_eq!(install.plugins, ["ncproxy", "ncdns"]);
    assert_eq!(install.template.as_deref(), Some("installer.yml"));
    assert!(install.json);
    let selection = |options: &[&str], interactive| {
      let args = InstallOpts::try_parse_from(
        std::iter::once("install").chain(options.iter().copied()),
      )
      .unwrap();
      automatic_selection(&args, interactive)
        .map(|plugins| plugins.iter().map(|p| p.name).collect::<Vec<_>>())
    };
    let both = Some(vec!["ncproxy", "ncdns"]);
    assert_eq!(selection(&[], true), None);
    assert_eq!(selection(&[], false), both);
    assert_eq!(selection(&["--json"], true), both);
    assert_eq!(selection(&["-y"], true), both);
    assert_eq!(selection(&["--plugins", "ncproxy", "ncdns"], true), both);
    assert_eq!(
      selection(&["--plugins", "ncdns", "ncproxy", "ncdns"], false),
      both
    );
    assert_eq!(
      selection(&["--yes", "--plugins", "ncproxy"], true),
      Some(vec!["ncproxy"])
    );
    assert_eq!(
      selection(&["--plugins", "ncdns", "--json"], true),
      Some(vec!["ncdns"])
    );
    assert_eq!(selection(&["--minimal"], true), Some(vec![]));
    assert_eq!(selection(&["--minimal", "--json"], false), Some(vec![]));
    for opts in [
      vec!["install", "--plugins"],
      vec!["install", "--plugins", "unknown"],
      vec!["install", "--plugins", "../ncproxy"],
      vec!["install", "--minimal", "--plugins", "ncdns"],
    ] {
      assert!(InstallOpts::try_parse_from(opts).is_err());
    }
  }

  const PROXY: &str = include_str!("../../../../ncproxy/Statefile.yml");
  const DNS: &str = include_str!("../../../../ncdns/Statefile.yml");

  #[test]
  fn forced_pull_allows_the_first_plugin_start() {
    assert!(!should_reload(true, None));
    assert!(!should_reload(true, Some(&ObjPsStatusKind::Create)));
    assert!(should_reload(true, Some(&ObjPsStatusKind::Start)));
    assert!(should_reload(true, Some(&ObjPsStatusKind::Stop)));
    assert!(!should_reload(false, Some(&ObjPsStatusKind::Start)));
  }

  #[ntex::test]
  async fn cleanup_retries_only_when_the_daemon_is_needed() {
    let mut probes = 0;
    let use_api = cleanup_needs_daemon(
      async || {
        probes += 1;
        Err(IoError::other("test", "unavailable"))
      },
      async || Ok(()),
    )
    .await
    .unwrap();
    assert!(!use_api);
    assert_eq!(probes, 1);

    probes = 0;
    let use_api = cleanup_needs_daemon(
      async || {
        probes += 1;
        if probes == 1 {
          return Err(IoError::other("test", "starting"));
        }
        Ok(())
      },
      async || Err(IoError::other("test", "managed plugin remains")),
    )
    .await
    .unwrap();
    assert!(use_api);
    assert_eq!(probes, 2);

    let online = cleanup_needs_daemon(
      async || Ok(()),
      async || panic!("a verified daemon does not require offline inspection"),
    )
    .await
    .unwrap();
    assert!(online);
  }

  #[test]
  fn plugin_ownership_requires_its_exact_group() {
    let key = "system.ncproxy";
    assert!(is_managed(
      key,
      Some(&serde_json::json!({"io.nanocl.group": key}))
    ));
    assert!(!is_managed(key, None));
    for metadata in [
      serde_json::json!({}),
      serde_json::json!({"io.nanocl.group": "system.ncdns"}),
      serde_json::json!({"io.nanocl.group": 42}),
    ] {
      assert!(!is_managed(key, Some(&metadata)));
    }
  }

  #[test]
  fn dev_plugins_work_with_the_installer_and_compose() {
    use nanocld_client::stubs::statefile::{StatefileArgsValue, SubState};

    let root: Statefile =
      serde_yaml::from_str(include_str!("../../../../../Statefile.yml"))
        .unwrap();
    assert!(root.cargoes.is_none());
    let children = root.sub_states.unwrap();
    assert_eq!(children.len(), 2);
    for (plugin, raw, dir) in [
      (
        &INSTALL_PLUGINS[0],
        include_str!("../../../../../dev/bin/ncproxy/Statefile.yml"),
        "proxy",
      ),
      (
        &INSTALL_PLUGINS[1],
        include_str!("../../../../../dev/bin/ncdns/Statefile.yml"),
        "dns",
      ),
    ] {
      let path = format!("./dev/bin/{}/Statefile.yml", plugin.name);
      let child = children
        .iter()
        .find_map(|child| match child {
          SubState::Definition(def) if def.path == path => Some(def),
          _ => None,
        })
        .unwrap();
      assert!(child.args.iter().flatten().any(|arg| {
        arg.name == "compose"
          && matches!(arg.value, StatefileArgsValue::Boolean(true))
      }));
      // State apply reads the YAML before injecting the daemon configuration.
      serde_yaml::from_str::<Statefile>(raw).unwrap();
      let data = liquid::object!({
        "Config": { "state_dir": "/tmp/dev", "gid": 1250 },
        "Args": { "compose": true },
      });
      let yaml = utils::state::compile(raw, &data, StateRoot::None).unwrap();
      let state: Statefile = serde_yaml::from_str(&yaml).unwrap();
      assert_eq!(state.group.unwrap(), format!("system.{}", plugin.name));
      let [declared] = state.cargoes.as_deref().unwrap() else {
        panic!("expected a single plugin Cargo");
      };
      let from_compose = utils::docker::hook_binds(declared).unwrap();
      for desktop in [false, true] {
        let cargo =
          render(plugin, raw, "/tmp/dev", 1250, desktop, "nightly").unwrap();
        let config = &utils::docker::single_application_container(&cargo)
          .unwrap()
          .container_config;
        assert_eq!(
          config.image.as_deref(),
          Some("ghcr.io/next-hat/nanocl-dev:dev")
        );
        let cmd = config.cmd.as_ref().unwrap();
        assert_eq!(
          &cmd[..4],
          [
            "watch",
            "-w",
            &format!("/project/bin/{}/src", plugin.name),
            "-x"
          ]
        );
        assert!(cmd[4].contains(&format!("/tmp/dev/{dir}")));
        let binds =
          config.host_config.as_ref().unwrap().binds.as_ref().unwrap();
        let socket = if desktop {
          "//run/guest-services/nanocl"
        } else {
          "/run/nanocl"
        };
        assert!(binds.contains(&format!("{socket}:/run/nanocl")));
        if desktop {
          assert_eq!(from_compose.containers, cargo.containers);
        }
      }
    }
  }

  #[test]
  fn plugin_statefiles_support_both_channels_and_desktop() {
    for (plugin, raw, version, dir) in [
      (&INSTALL_PLUGINS[0], PROXY, "0.17.0", "proxy"),
      (&INSTALL_PLUGINS[1], DNS, "0.12.0", "dns"),
    ] {
      // The standalone state command parses YAML before evaluating Liquid.
      let state = serde_yaml::from_str::<Statefile>(raw).unwrap();
      assert_eq!(state.api_version, "v0.20");
      assert_eq!(
        state
          .args
          .unwrap()
          .iter()
          .map(|arg| arg.name.as_str())
          .collect::<Vec<_>>(),
        ["nightly", "docker_desktop"]
      );
      for (channel, suffix) in [("nightly", "-nightly"), ("stable", "")] {
        for desktop in [false, true] {
          let cargo =
            render(plugin, raw, "/custom/state", 1250, desktop, channel)
              .unwrap();
          assert_eq!(cargo.name, plugin.name);
          assert_eq!(
            cargo.metadata.unwrap()["io.nanocl.group"],
            format!("system.{}", plugin.name)
          );
          assert_eq!(cargo.network_mode.unwrap().as_str(), "host");
          let config = &cargo
            .containers
            .iter()
            .find(|c| c.name == plugin.name)
            .unwrap()
            .container_config;
          assert_eq!(
            config.image.as_ref().unwrap(),
            &format!("ghcr.io/next-hat/{}:{version}{suffix}", plugin.name)
          );
          let path = format!("/custom/state/{dir}");
          assert_eq!(config.user.as_deref(), Some("0:1250"));
          assert_eq!(
            config.env.as_ref().unwrap(),
            &[format!("STATE_DIR={path}")]
          );
          let cmd = config.cmd.as_ref().unwrap();
          assert_eq!(&cmd[..2], &["--state-dir", &path]);
          let binds =
            config.host_config.as_ref().unwrap().binds.as_ref().unwrap();
          assert!(binds.contains(&format!("{path}:{path}")));
          assert_eq!(
            binds.iter().any(|b| b.contains("/guest-services/")),
            desktop
          );
          if dir == "proxy" {
            assert!(
              binds.contains(&format!("{path}/letsencrypt:/etc/letsencrypt"))
            );
            assert!(binds.contains(
              &if desktop { "//run:/run" } else { "/run:/run" }.to_owned()
            ));
          } else {
            assert_eq!(&cmd[2..], ["--dns", "1.1.1.1", "--dns", "1.0.0.1"]);
            assert_eq!(
              binds.iter().any(|b| b == "/run/nanocl:/run/nanocl"),
              !desktop
            );
          }
        }
      }
    }
  }

  #[test]
  fn plugin_accepts_multiple_containers_only_in_its_own_cargo() {
    let render_proxy = |raw: &str| {
      render(&INSTALL_PLUGINS[0], raw, "/state", 123, false, "nightly")
    };
    let multi =
      format!("{PROXY}\n  - Name: sidecar\n    Image: example/sidecar:1\n");
    let cargo = render_proxy(&multi).unwrap();
    assert_eq!(cargo.containers.len(), 2);
    assert_eq!(cargo.containers[1].name, "sidecar");
    for invalid in [
      DNS.to_owned(),
      PROXY.replace("Namespace: system", "Namespace: global"),
      PROXY.replace("Group: system.ncproxy", "Group: custom"),
      format!("{PROXY}\n- Name: unrelated\n  Containers: []"),
      format!("{PROXY}\nSubStates: [other.yml]"),
    ] {
      assert!(render_proxy(&invalid).is_err());
    }
  }
}
