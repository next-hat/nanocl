use std::sync::Arc;

use futures::channel::mpsc;
use futures_util::{SinkExt, StreamExt};
use ntex::rt;

use nanocl_error::io::{FromIo, IoError, IoResult};

use nanocl_stubs::{
  config::DaemonConfig,
  system::{
    Event, EventActor, EventCondition, EventKind, EventPartial,
    NativeEventAction,
  },
};

use crate::{
  models::{
    EventDb, RawEventEmitter, RawEventReceiver, SystemState, SystemStateInner,
    TaskManager,
  },
  repositories::generic::*,
  utils, vars,
};

impl SystemState {
  /// Create a new instance of the system state
  /// It will create the database connection pool and the docker client
  /// and the event emitter
  pub async fn new(conf: &DaemonConfig) -> IoResult<Self> {
    let pool = utils::store::init(&conf.state_dir).await?;
    Self::with_pool(conf, pool).await
  }

  pub(crate) async fn with_pool(
    conf: &DaemonConfig,
    pool: crate::models::Pool,
  ) -> IoResult<Self> {
    let docker = bollard_next::Docker::connect_with_unix(
      &conf.docker_host,
      120,
      bollard_next::API_DEFAULT_VERSION,
    )
    .map_err(|err| err.map_err_context(|| "Docker"))?;
    let (sx, rx) = mpsc::unbounded();
    let system_state = SystemState {
      inner: Arc::new(SystemStateInner {
        pool,
        docker_api: docker.clone(),
        config: conf.to_owned(),
        event_emitter: sx,
        event_emitter_raw: RawEventEmitter::new(),
        pending_observations: Default::default(),
        task_manager: TaskManager::new(),
        arbiter: rt::Arbiter::new(),
      }),
    };
    system_state.clone().run(rx);
    Ok(system_state)
  }

  /// Start the system event loop
  /// It will handle events and execute some actions
  /// It will also emit the event to the raw event emitter for the http clients
  fn run(self, mut rx: mpsc::UnboundedReceiver<Event>) {
    self.inner.arbiter.clone().handle().spawn(async move {
      rt::spawn(async move {
        while let Some(e) = rx.next().await {
          if let Err(err) = super::exec_event(&e, &self).await {
            log::error!("system::run: exec_event {err}");
          }
          if let Err(err) = self.inner.event_emitter_raw.emit(&e) {
            log::error!("system::run: emit {err}");
          }
        }
      });
    });
  }

  /// Emit an event to the system event loop
  pub async fn emit_event(&self, new_ev: EventPartial) -> IoResult<()> {
    let ev: Event = EventDb::create_try_from(new_ev, &self.inner.pool)
      .await?
      .try_into()?;
    self
      .inner
      .event_emitter
      .clone()
      .send(ev)
      .await
      .map_err(|err| {
        IoError::interrupted("Event Emitter", err.to_string().as_str())
      })?;
    Ok(())
  }

  /// Emit an event in the background to the system event loop
  pub fn spawn_emit_event(&self, event: EventPartial) {
    let self_ptr = self.clone();
    rt::spawn(async move {
      if let Err(err) = self_ptr.emit_event(event).await {
        log::warn!("system::spawn_emit_event: {err}");
      }
    });
  }

  /// Subscribe an http client to the event loop
  pub async fn subscribe_raw(
    &self,
    condition: Option<Vec<EventCondition>>,
  ) -> IoResult<RawEventReceiver> {
    self.inner.event_emitter_raw.subscribe(condition).await
  }

  pub(crate) fn action_event(
    &self,
    actor: &EventActor,
    action: NativeEventAction,
    kind: EventKind,
    reason: &str,
    note: Option<String>,
    metadata: Option<serde_json::Value>,
  ) -> EventPartial {
    EventPartial {
      reporting_controller: vars::CONTROLLER_NAME.to_owned(),
      reporting_node: self.inner.config.hostname.clone(),
      kind,
      action: action.to_string(),
      related: None,
      reason: reason.to_owned(),
      note,
      metadata,
      actor: Some(actor.clone()),
    }
  }

  pub(crate) fn normal_action_event(
    &self,
    actor: &EventActor,
    action: NativeEventAction,
  ) -> EventPartial {
    let note = action.lifecycle_note(actor);
    self.action_event(
      actor,
      action,
      EventKind::Normal,
      "state_sync",
      Some(note),
      None,
    )
  }

  pub async fn emit_action_sync(
    &self,
    actor: &EventActor,
    action: NativeEventAction,
    kind: EventKind,
    reason: &str,
    note: Option<String>,
    metadata: Option<serde_json::Value>,
  ) {
    let event = self.action_event(actor, action, kind, reason, note, metadata);
    if let Err(err) = self.emit_event(event).await {
      log::warn!("system::emit_event: {err}");
    }
  }

  pub fn emit_action(
    &self,
    actor: &EventActor,
    action: NativeEventAction,
    kind: EventKind,
    reason: &str,
    note: Option<String>,
    metadata: Option<serde_json::Value>,
  ) {
    let event = self.action_event(actor, action, kind, reason, note, metadata);
    self.spawn_emit_event(event);
  }

  pub fn emit_warning_native_action<A>(
    &self,
    actor: &A,
    action: NativeEventAction,
    note: Option<String>,
  ) where
    A: Into<EventActor> + Clone,
  {
    let actor = actor.clone().into();
    self.emit_action(
      &actor,
      action,
      EventKind::Warning,
      "state_sync",
      note,
      None,
    );
  }

  /// Emit a Error event action
  pub fn emit_error_native_action<A>(
    &self,
    actor: &A,
    action: NativeEventAction,
    note: Option<String>,
  ) where
    A: Into<EventActor> + Clone,
  {
    let actor = actor.clone().into();
    self.emit_action(
      &actor,
      action,
      EventKind::Error,
      "state_sync",
      note,
      None,
    );
  }

  /// Emit a normal event action
  pub fn emit_normal_native_action<A>(
    &self,
    actor: &A,
    action: NativeEventAction,
  ) where
    A: Into<EventActor> + Clone,
  {
    let event = self.normal_action_event(&actor.clone().into(), action);
    self.spawn_emit_event(event);
  }

  /// Emit a normal event action
  pub async fn emit_normal_native_action_sync<A>(
    &self,
    actor: &A,
    action: NativeEventAction,
  ) where
    A: Into<EventActor> + Clone,
  {
    let event = self.normal_action_event(&actor.clone().into(), action);
    if let Err(err) = self.emit_event(event).await {
      log::warn!("system::emit_event: {err}");
    }
  }

  /// Wait for the event loop to finish
  pub async fn wait_event_loop(&self) {
    self.inner.event_emitter.clone().flush().await.unwrap();
    self.inner.arbiter.stop();
    self.inner.arbiter.clone().join().unwrap();
  }
}
