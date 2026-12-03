use std::str::FromStr;

use nanocl_error::io::IoResult;
use nanocl_stubs::{
  cargo::Cargo,
  generic::GenericFilter,
  system::{
    Event, EventActor, EventActorKind, EventKind, NativeEventAction,
    ObjPsStatusKind,
  },
};

fn cargo_references_secret(cargo: &Cargo, key: &str) -> bool {
  cargo.spec.secrets.iter().any(|secret| secret == key)
    || cargo
      .spec
      .containers
      .iter()
      .chain(&cargo.spec.init_containers)
      .any(|container| {
        container.secrets.iter().any(|secret| secret == key)
          || container.image_pull_secret.as_deref() == Some(key)
      })
}

use crate::{
  models::{CargoDb, DistributedMutexDb, ObjPsStatusDb, SystemState, VmDb},
  repositories::generic::*,
  tasks::generic::*,
};

fn starting(
  key: &str,
  actor: &EventActor,
  state: &SystemState,
) -> Option<ObjTaskFuture> {
  match actor.kind {
    EventActorKind::Vm => {
      let task = VmDb::create_start_task(key, state);
      Some(task)
    }
    _ => None,
  }
}

/// Handle delete event for living objects (job, cargo, vm)
/// by checking if the event is `NativeEventAction::Deleting`
/// and pushing into the task manager the task to delete the object
fn destroying(
  key: &str,
  actor: &EventActor,
  state: &SystemState,
) -> Option<ObjTaskFuture> {
  match actor.kind {
    EventActorKind::Vm => {
      let task = VmDb::create_delete_task(key, state);
      Some(task)
    }
    _ => None,
  }
}

fn updating(
  key: &str,
  actor: &EventActor,
  state: &SystemState,
) -> Option<ObjTaskFuture> {
  match actor.kind {
    EventActorKind::Vm => {
      let task = VmDb::create_update_task(key, state);
      Some(task)
    }
    _ => None,
  }
}

async fn update(
  key: &str,
  actor: &EventActor,
  state: &SystemState,
) -> Option<ObjTaskFuture> {
  match actor.kind {
    // If a secret is updated we check for the cargoes using it and fire an update for them
    EventActorKind::Secret => {
      log::debug!("handling update event for secret {key}");
      let cargoes = match CargoDb::transform_read_by(
        &GenericFilter::new(),
        &state.inner.pool,
      )
      .await
      {
        Ok(cargoes) => cargoes
          .into_iter()
          .filter(|cargo| cargo_references_secret(cargo, key))
          .collect::<Vec<_>>(),
        Err(error) => {
          log::error!("unable to find Cargoes using secret {key}: {error}");
          return None;
        }
      };
      log::debug!("found {} cargoes using secret {key}", cargoes.len());
      for cargo in cargoes {
        // Preserve the existing completion barrier, then accept a refresh of
        // the captured revision. Waiting outside the serial event loop lets
        // rollout handoff events reach subscribers before retained cleanup.
        let state = state.clone();
        let secret_key = key.to_owned();
        ntex::rt::spawn(async move {
          state
            .inner
            .task_manager
            .wait_task(&format!("Cargo@{}", cargo.spec.cargo_key))
            .await;
          match crate::tasks::cargo::refresh(&cargo, &state).await {
            Ok(Some(_)) => {}
            Ok(None) => log::info!(
              "Deferred secret refresh for Cargo {} after update to secret {}",
              cargo.spec.cargo_key.escape_debug(),
              secret_key.escape_debug()
            ),
            Err(error) => {
              log::warn!(
                "unable to refresh Cargo {} after secret change: {error}",
                cargo.spec.cargo_key
              );
              state.emit_error_native_action(
                &cargo,
                NativeEventAction::Update,
                Some("Secret refresh could not acquire ownership of the captured Cargo revision".into()),
              );
            }
          }
        });
      }
      None
    }
    _ => None,
  }
}

fn stopping(
  key: &str,
  actor: &EventActor,
  state: &SystemState,
) -> Option<ObjTaskFuture> {
  match actor.kind {
    EventActorKind::Vm => {
      let task = VmDb::create_stop_task(key, state);
      Some(task)
    }
    _ => None,
  }
}

fn event_waits_for_object_task(
  actor_kind: &EventActorKind,
  action: &NativeEventAction,
  active_task_kind: Option<&NativeEventAction>,
) -> bool {
  match actor_kind {
    // Cargo update tasks emit their route-handoff actions before completing.
    // Waiting for that same task here would delay raw subscribers (including
    // ncproxy) until after retained-generation cleanup. Other tasks retain the
    // existing completion barrier.
    EventActorKind::Cargo
      if active_task_kind == Some(&NativeEventAction::Updating)
        && matches!(
          action,
          NativeEventAction::Start
            | NativeEventAction::Healthy
            | NativeEventAction::Unhealthy
        ) =>
    {
      false
    }
    EventActorKind::Cargo => true,
    EventActorKind::Vm => true,
    _ => false,
  }
}

/// Take action when event is received
/// and push the action into the task manager
/// The task manager will execute the action in background
/// eg: starting, deleting, updating a living object
pub async fn exec_event(e: &Event, state: &SystemState) -> IoResult<()> {
  match e.kind {
    EventKind::Error | EventKind::Warning => return Ok(()),
    _ => {}
  }
  let Some(ref actor) = e.actor else {
    return Ok(());
  };
  let key = actor.key.clone().unwrap_or_default();
  log::info!(
    "exec_event: {} {} {}",
    e.kind,
    e.action,
    actor.key.clone().unwrap_or_default()
  );
  // Specific key of the task for this object
  // If a task is already running for this object, we wait for it to finish
  // This is to avoid data races conditions when manipulating an object
  let task_key = format!("{}@{key}", actor.kind);
  let action = NativeEventAction::from_str(e.action.as_str())?;
  let active_task_kind = if actor.kind == EventActorKind::Cargo
    && matches!(
      &action,
      NativeEventAction::Start
        | NativeEventAction::Healthy
        | NativeEventAction::Unhealthy
    ) {
    state
      .inner
      .task_manager
      .get_task(&task_key)
      .await
      .map(|task| task.kind)
  } else {
    None
  };
  // Check if the task already exists
  if event_waits_for_object_task(
    &actor.kind,
    &action,
    active_task_kind.as_ref(),
  ) {
    state.inner.task_manager.wait_task(&task_key).await;
  }
  let task: Option<ObjTaskFuture> = match action {
    NativeEventAction::Starting => starting(&key, actor, state),
    NativeEventAction::Stopping => stopping(&key, actor, state),
    NativeEventAction::Updating => updating(&key, actor, state),
    NativeEventAction::Update => update(&key, actor, state).await,
    NativeEventAction::Destroying => destroying(&key, actor, state),
    _ => None,
  };
  let Some(task) = task else { return Ok(()) };
  // push the task into the task manager
  let state_ptr = state.clone();
  let actor = actor.clone();
  state
    .inner
    .task_manager
    .add_task(&task_key, action.clone(), task, move |err| async move {
      log::error!(
        "exec_event add_task: error {action} {} {:#?} {err}",
        actor.kind,
        actor.key
      );
      let action = match action {
        NativeEventAction::Starting => NativeEventAction::Start,
        NativeEventAction::Stopping => NativeEventAction::Stop,
        NativeEventAction::Updating => NativeEventAction::Update,
        NativeEventAction::Destroying => NativeEventAction::Destroy,
        _ => return Ok(()),
      };
      let state = state_ptr.clone();
      let key = actor.key.clone().unwrap_or_default();
      // Owned tasks release only the mutex they acquired, including on failure.
      // A generic resource-key cleanup could delete a subsequent operation's lock.
      if !matches!(actor.kind, EventActorKind::Vm | EventActorKind::Cargo)
        && let Err(err) = DistributedMutexDb::del_lock(
          &actor.kind.to_string(),
          &key,
          &state.inner.pool,
        )
        .await
      {
        log::error!("Failed to release lock for {} {key}: {err}", actor.kind);
      }
      // Owned operations record failure/observed state under their lifecycle
      // guard. This later callback must not overwrite a newer operation.
      if !matches!(actor.kind, EventActorKind::Vm | EventActorKind::Cargo) {
        ObjPsStatusDb::update_actual_status(
          &key,
          &ObjPsStatusKind::Fail,
          &state.inner.pool,
        )
        .await?;
      }
      state_ptr.emit_error_native_action(&actor, action, Some(err.to_string()));
      Ok(())
    })
    .await;
  Ok(())
}

#[cfg(test)]
mod tests {
  use nanocl_stubs::{
    cargo_spec::{Config, ContainerSpec},
    generic::ImagePullPolicy,
  };

  use super::*;

  fn container(name: &str) -> ContainerSpec {
    ContainerSpec {
      name: name.to_owned(),
      essential: true,
      secrets: Vec::new(),
      image_pull_secret: None,
      image_pull_policy: ImagePullPolicy::IfNotPresent,
      container_config: Config {
        image: Some("example/app:1".to_owned()),
        ..Default::default()
      },
    }
  }

  #[test]
  fn secret_updates_cover_shared_container_init_and_pull_references() {
    let mut cargo = Cargo::default();
    cargo.spec.secrets = vec!["shared".to_owned()];
    cargo.spec.containers = vec![container("app")];
    cargo.spec.containers[0].secrets = vec!["app-env".to_owned()];
    cargo.spec.containers[0].image_pull_secret = Some("registry".to_owned());
    cargo.spec.init_containers = vec![container("migrate")];
    cargo.spec.init_containers[0].secrets = vec!["init-env".to_owned()];
    cargo.spec.init_containers[0].image_pull_secret =
      Some("init-registry".to_owned());

    for key in ["shared", "app-env", "registry", "init-env", "init-registry"] {
      assert!(cargo_references_secret(&cargo, key));
    }
    assert!(!cargo_references_secret(&cargo, "unrelated"));
  }

  #[test]
  fn cargo_handoff_events_bypass_the_update_task_but_completion_waits() {
    assert!(!event_waits_for_object_task(
      &EventActorKind::Cargo,
      &NativeEventAction::Start,
      Some(&NativeEventAction::Updating),
    ));
    assert!(!event_waits_for_object_task(
      &EventActorKind::Cargo,
      &NativeEventAction::Healthy,
      Some(&NativeEventAction::Updating),
    ));
    assert!(!event_waits_for_object_task(
      &EventActorKind::Cargo,
      &NativeEventAction::Unhealthy,
      Some(&NativeEventAction::Updating),
    ));

    for action in [
      NativeEventAction::Starting,
      NativeEventAction::Stopping,
      NativeEventAction::Updating,
      NativeEventAction::Update,
      NativeEventAction::Destroying,
    ] {
      assert!(event_waits_for_object_task(
        &EventActorKind::Cargo,
        &action,
        Some(&NativeEventAction::Updating),
      ));
    }
    assert!(event_waits_for_object_task(
      &EventActorKind::Cargo,
      &NativeEventAction::Start,
      Some(&NativeEventAction::Starting),
    ));
    assert!(event_waits_for_object_task(
      &EventActorKind::Vm,
      &NativeEventAction::Start,
      Some(&NativeEventAction::Updating),
    ));
  }
}
