use std::{
  collections::{BTreeMap, HashMap, HashSet},
  sync::{Arc, Mutex, MutexGuard, atomic::AtomicBool},
};

use futures::channel::mpsc;
use ntex::rt;

use nanocl_stubs::{config::DaemonConfig, system::Event};

use super::{
  CargoReadinessVersion, PendingCargoLookup, Pool, RawEventEmitter, TaskManager,
};

/// Retry only the local trigger, never a cached readiness decision.
pub(crate) struct PendingCargoEvent {
  pub(crate) id: String,
  pub(crate) version: CargoReadinessVersion,
}

type PendingCargoEvents = HashMap<String, Arc<PendingCargoEvent>>;
type PendingBootstraps = BTreeMap<String, HashSet<String>>;

#[derive(Default)]
pub(crate) struct PendingObservations {
  pub(crate) process_sync: AtomicBool,
  cargo_events: Mutex<PendingCargoEvents>,
  cargo_lookups: Mutex<BTreeMap<String, PendingCargoLookup>>,
  bootstraps: Mutex<PendingBootstraps>,
}

impl PendingObservations {
  /// Only immutable IDs from a busy startup adoption, never cached configs.
  pub(crate) fn bootstraps(&self) -> MutexGuard<'_, PendingBootstraps> {
    self
      .bootstraps
      .lock()
      .unwrap_or_else(|error| error.into_inner())
  }

  pub(crate) fn cargo_lookups(
    &self,
  ) -> MutexGuard<'_, BTreeMap<String, PendingCargoLookup>> {
    self.cargo_lookups.lock().unwrap_or_else(|e| e.into_inner())
  }

  pub(crate) fn cargo_events(&self) -> MutexGuard<'_, PendingCargoEvents> {
    self
      .cargo_events
      .lock()
      .unwrap_or_else(|error| error.into_inner())
  }

  /// A scan cannot retire a trigger registered after its snapshot, even
  /// when another event for the same immutable ID has identical labels.
  pub(crate) fn discard_stale(&self, stale: PendingCargoEvents) {
    if !stale.is_empty() {
      self.cargo_events().retain(|key, current| {
        !stale.get(key).is_some_and(|old| Arc::ptr_eq(old, current))
      });
    }
  }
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
