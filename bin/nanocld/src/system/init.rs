use std::{process::Stdio, time::Duration};

use ntex::rt;
use tokio::{
  fs,
  io::{AsyncBufReadExt, BufReader},
  process::Command as TokioCommand,
};

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_stubs::config::DaemonConfig;
use nanocl_stubs::generic::{GenericClause, GenericFilter};

use crate::{
  models::{DistributedMutexDb, NodeDb, SystemState},
  repositories::generic::RepositoryDelBy,
  utils,
};

/// Create a new thread and spawn and manage a crond instance to run cron jobs
///
fn spawn_crond() {
  log::debug!("boot::spawn_crond: start thread");
  rt::Arbiter::new().handle().spawn(async move {
    // Spawn crond in foreground with piped stdout/stderr
    match TokioCommand::new("crond")
      .args(["-f", "-d", "8", "-l", "8", "-L", "/dev/stdout"])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
    {
      Ok(mut child) => {
        // Stream stdout
        if let Some(stdout) = child.stdout.take() {
          rt::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
              match lines.next_line().await {
                Ok(Some(line)) => log::info!("{line}"),
                Ok(None) => break,
                Err(err) => {
                  log::warn!("crond stdout read error: {err}");
                  break;
                }
              }
            }
          });
        }
        // Stream stderr
        if let Some(stderr) = child.stderr.take() {
          rt::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
              match lines.next_line().await {
                Ok(Some(line)) => log::warn!("{line}"),
                Ok(None) => break,
                Err(err) => {
                  log::warn!("crond stderr read error: {err}");
                  break;
                }
              }
            }
          });
        }
        // Wait for crond to exit
        match child.wait().await {
          Ok(status) => {
            log::info!("boot::spawn_crond: crond exited with {status}");
          }
          Err(err) => {
            log::error!("boot::spawn_crond: wait error: {err}");
          }
        }
      }
      Err(err) => {
        log::error!("boot::spawn_crond: spawn error: {err}");
      }
    }
    log::debug!("boot::spawn_crond: stop thread");
  });
}

/// Create a new thread and periodically delete expired distributed mutexes.
///
/// CockroachDB used TTL table options, but PostgreSQL does not.
/// We emulate TTL by running a delete loop every second.
fn spawn_distributed_mutexes_gc(state: &SystemState) {
  log::debug!("boot::spawn_distributed_mutexes_gc: start thread");
  let pool = state.inner.pool.clone();
  rt::Arbiter::new().handle().spawn(async move {
    loop {
      let filter = GenericFilter::new().r#where(
        "expires_at",
        GenericClause::Le(chrono::Utc::now().to_rfc3339()),
      );
      if let Err(err) = DistributedMutexDb::del_by(&filter, &pool).await {
        log::warn!("boot::spawn_distributed_mutexes_gc: {err}");
      }
      tokio::time::sleep(Duration::from_secs(1)).await;
    }
  });
}

/// Ensure that the state dir exists and is ready to use
///
async fn ensure_state_dir(state_dir: &str) -> IoResult<()> {
  fs::create_dir_all(format!("{state_dir}/secrets"))
    .await
    .map_err(|err| {
      err.map_err_context(|| format!("Unable to create {state_dir}/secrets"))
    })?;
  Ok(())
}

pub fn docker_healthcheck(state: &SystemState) {
  let state = state.clone();
  rt::Arbiter::new().handle().spawn(async move {
    loop {
      if let Err(err) = state.inner.docker_api.ping().await {
        log::error!(
          "boot::docker_healthcheck: Docker daemon not reachable: {err}"
        );
        let error = IoError::interrupted(
          "Docker Healthcheck",
          "Docker daemon not reachable",
        );
        error.print_and_exit();
      }
      tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
  });
}

/// Prepare a one-shot start after listener binding. Failed restoration leaves
/// schedules disabled without blocking API repair.
fn deferred_crond_start(
  restored: IoResult<()>,
  start: impl FnOnce(),
) -> impl FnOnce() {
  let start = match restored {
    Ok(()) => Some(start),
    Err(error) => {
      log::error!(
        "boot::init: Job scheduler disabled because schedules could not be restored: {error}; continuing daemon startup so Jobs can be repaired through the API"
      );
      None
    }
  };
  move || {
    if let Some(start) = start {
      start();
    }
  }
}

/// Init function called before http server start.
/// To boot and initialize our state and database.
/// Return the scheduler starter for invocation only after HTTP listeners bind.
pub async fn init(
  conf: &DaemonConfig,
) -> IoResult<(SystemState, impl FnOnce())> {
  ensure_state_dir(&conf.state_dir).await?;
  let system_state = SystemState::new(conf).await?;
  let start_crond = deferred_crond_start(
    utils::cron::restore_cron_rules(&system_state).await,
    spawn_crond,
  );
  docker_healthcheck(&system_state);
  spawn_distributed_mutexes_gc(&system_state);
  NodeDb::register(&system_state).await?;
  utils::container::network::reconcile_networks(&system_state).await?;
  utils::system::register_namespace("global", &system_state).await?;
  utils::system::register_namespace("system", &system_state).await?;
  let recovery_state = system_state.clone();
  let (initial, inventory) = tokio::sync::oneshot::channel();
  rt::spawn(async move {
    let result = utils::system::sync_processes(&recovery_state).await;
    // Recovery also retries when the initial runtime inventory was unavailable.
    utils::container::vm::recovery::spawn(&recovery_state);
    utils::container::cargo::recovery::spawn(&recovery_state);
    utils::container::job::spawn_reconciliation(&recovery_state);
    let _ = initial.send(result);
  });
  super::docker_event::analyze(&system_state, inventory);
  super::metric::spawn(&system_state);
  Ok((system_state, start_crond))
}

/// Init unit test
#[cfg(test)]
mod tests {
  use futures_util::StreamExt;

  use nanocl_stubs::resource::Resource;

  use super::*;

  use crate::{cli, config, utils::tests::*};

  #[test]
  fn cron_restore_failure_keeps_startup_available_without_starting_crond() {
    for kind in [
      std::io::ErrorKind::NotFound,
      std::io::ErrorKind::PermissionDenied,
      std::io::ErrorKind::Interrupted,
    ] {
      let started = std::cell::Cell::new(false);
      let start = deferred_crond_start(
        Err(IoError::with_context(
          "Cron job",
          std::io::Error::new(kind, "restoration failed"),
        )),
        || started.set(true),
      );
      assert!(!started.get());
      start();
      assert!(
        !started.get(),
        "crond must not consume stale rules after {kind:?}"
      );
    }
  }

  #[test]
  fn cron_start_is_deferred_and_discarded_after_listener_failure() {
    let started = std::cell::Cell::new(false);
    let start = deferred_crond_start(Ok(()), || started.set(true));
    assert!(!started.get(), "restoration must not start crond");
    // Failed listener binding drops the starter without invoking it.
    drop(start);
    assert!(!started.get());

    let start = deferred_crond_start(Ok(()), || started.set(true));
    assert!(!started.get());
    // Successful listener binding permits the one-shot scheduler start.
    start();
    assert!(started.get());
  }

  /// Test init
  #[ntex::test]
  async fn basic_init() {
    // Init cli args
    before();
    let home = std::env::var("HOME").expect("Failed to get home dir");
    let args = cli::Cli {
      gid: 0,
      state_dir: Some(format!("{home}/.nanocl_dev/state")),
      store_addr: Some(
        "postgresql://root:root@store.nanocl.internal:26258/defaultdb"
          .to_owned(),
      ),
      // Reuse the test daemon identity so this initialization does not leave a
      // synthetic node eligible for later Cargo placement in the shared store.
      hostname: Some("nanocl.internal".to_owned()),
      gateway: Some("127.0.0.1".to_owned()),
      conf_dir: String::from("/etc/nanocl"),
      nodes: Vec::default(),
      ..Default::default()
    };
    log::debug!("args: {args:?}");
    let config = config::init(&args).expect("Expect to init config");
    log::debug!("config: {config:?}");
    // Test state
    let (state, _start_crond) = init(&config).await.unwrap();
    let state_ptr = state.clone();
    let mut raw_sub = state.subscribe_raw(None).await.unwrap();
    rt::spawn(async move {
      ntex::time::sleep(std::time::Duration::from_secs(1)).await;
      let actor = Resource::default();
      state_ptr
        .emit_normal_native_action_sync(
          &actor,
          nanocl_stubs::system::NativeEventAction::Create,
        )
        .await;
    });
    raw_sub.next().await;
    let state_ptr = state.clone();
    rt::spawn(async move {
      ntex::time::sleep(std::time::Duration::from_secs(1)).await;
      let actor = Resource::default();
      state_ptr
        .emit_normal_native_action_sync(
          &actor,
          nanocl_stubs::system::NativeEventAction::Create,
        )
        .await;
    });
  }
}
