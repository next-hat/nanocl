use std::{
  collections::HashMap,
  sync::{Arc, Mutex, atomic::AtomicBool},
};

use futures::channel::mpsc;
use ntex::rt;

use nanocl_stubs::{config::DaemonConfig, system::Event};

use super::{Pool, RawEventEmitter, TaskManager};

/// Retry only the local trigger, never a cached readiness decision.
pub(crate) struct PendingCargoEvent {
  pub(crate) id: String,
  pub(crate) incarnation: uuid::Uuid,
  pub(crate) spec: uuid::Uuid,
  pub(crate) operation: Option<uuid::Uuid>,
  pub(crate) updated_at: chrono::NaiveDateTime,
}

#[derive(Default)]
pub(crate) struct PendingObservations {
  pub(crate) process_sync: AtomicBool,
  pub(crate) cargo_events: Mutex<HashMap<String, PendingCargoEvent>>,
}

/// This structure represent the state of the system.
/// Used to share the state between the different handlers.
/// It contains the database connection pool, the docker client, the config and the event emitter.
pub struct SystemStateInner {
  /// The database connection pool
  pub pool: Pool,
  /// The docker client
  pub docker_api: bollard_next::Docker,
  /// The config of the daemon
  pub config: DaemonConfig,
  /// Manager of the tasks
  pub task_manager: TaskManager,
  /// Event emitter
  pub(crate) event_emitter: mpsc::UnboundedSender<Event>,
  /// Http event client
  pub(crate) event_emitter_raw: RawEventEmitter,
  /// Failed observations to retry on the existing inventory cadence.
  pub(crate) pending_observations: PendingObservations,
  /// task event loop
  pub(crate) arbiter: rt::Arbiter,
}

#[derive(Clone)]
pub struct SystemState {
  pub inner: Arc<SystemStateInner>,
}

impl ntex::web::State for SystemState {
  type Error = ntex::web::DefaultError;
}
