use super::{CargoReplicaDb, CargoReplicaProcessDb, JobRunDb, JobRunStepDb};
use nanocl_stubs::resize::ContainerLimits;
use std::collections::HashMap;

/// Recheck the same assignments or run at SQL commit, after Docker inspection.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ResizeSnapshot {
  Cargo {
    slots: Vec<(CargoReplicaDb, CargoReplicaProcessDb)>,
    status: nanocl_stubs::system::ObjPsStatusKind,
  },
  Job {
    local_run: Option<JobRunDb>,
    steps: Vec<JobRunStepDb>,
  },
}

/// Docker creation labels are immutable. Only these exact attached IDs may
/// retain an earlier creation revision after a successful resource-only edit.
pub(crate) type CreationSpecs = HashMap<String, uuid::Uuid>;

pub(crate) struct ResizeTarget {
  pub id: String,
  pub limits: ContainerLimits,
  pub started_at: chrono::DateTime<chrono::Utc>,
  pub update: bool,
}
