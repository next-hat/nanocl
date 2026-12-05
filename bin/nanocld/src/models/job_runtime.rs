use std::{
  collections::{HashMap, HashSet},
  sync::{Arc, Mutex, Weak},
};

/// Local serialization only. Durable admission and cancellation live in SQL.
pub(crate) type JobLifecycleLocks =
  Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>;

/// A fresh inspection distinguishes unstarted containers from observed exits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JobRuntimeObservation {
  Running,
  NotStarted,
  Exited(i64),
}

#[derive(Default)]
pub(crate) struct JobRunInventory {
  pub present:
    Vec<(i32, String, bollard_next::models::ContainerInspectResponse)>,
  /// Recorded or previously inspected IDs whose fresh Docker inspection was 404.
  pub absent: Vec<(i32, String)>,
}

/// Claims from the incarnation-wide Docker and Process inventories, checked
/// against the retained steps as each page is loaded.
#[derive(Default)]
pub(crate) struct JobDeletionInventory {
  pub by_run: HashMap<uuid::Uuid, HashMap<i32, String>>,
  pub by_id: HashMap<String, (uuid::Uuid, i32)>,
  pub process_ids: HashSet<String>,
  /// Historical IDs confirmed absent during this deletion's active-run preflight.
  pub absent_terminal_ids: HashSet<String>,
}

pub(crate) type JobLifecycleLock = Arc<tokio::sync::Mutex<()>>;

/// A cron invocation is pinned to the incarnation that installed its rule.
#[derive(serde::Deserialize)]
pub(crate) struct JobStartQuery {
  pub incarnation: Option<uuid::Uuid>,
}
