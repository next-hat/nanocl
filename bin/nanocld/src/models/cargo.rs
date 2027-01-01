use diesel::prelude::*;
use nanocl_stubs::cargo_spec::{CargoSpec, CargoSpecPatch};

use crate::schema::cargoes;

use super::NamespaceDb;

/// This structure represent the cargo in the database.
/// A cargo is a replicable container that can be used to deploy a service.
/// His specification is stored as a relation to a `CargoSpecDb`.
/// To keep track of the history of the cargo.
#[derive(Clone, Debug, Queryable, Identifiable, Insertable, Associations)]
#[diesel(primary_key(key))]
#[diesel(table_name = cargoes)]
#[diesel(belongs_to(NamespaceDb, foreign_key = namespace_name))]
pub struct CargoDb {
  /// The key of the cargo generated with `namespace_name` and `name`
  pub key: String,
  /// The created at date
  pub created_at: chrono::DateTime<chrono::Utc>,
  /// The name of the cargo
  pub name: String,
  /// The spec key reference
  #[diesel(serialize_as = crate::models::DbUuid)]
  pub spec_key: uuid::Uuid,
  /// The status key reference
  pub status_key: String,
  /// The namespace name
  pub namespace_name: String,
  /// Immutable identity retained after this live definition is deleted.
  #[diesel(serialize_as = crate::models::DbUuid)]
  pub incarnation_key: uuid::Uuid,
}

#[derive(Debug)]
pub(crate) struct AcceptedCargoOperation {
  pub cargo: nanocl_stubs::cargo::Cargo,
  pub operation: super::OperationDb,
}

pub(crate) enum CargoAdmission {
  Required,
  IfChanged,
  SecretRefresh {
    spec: uuid::Uuid,
    observed_operation: Option<uuid::Uuid>,
  },
}

/// Versioned node observation carried in the existing HTTP error message.
/// It is never authoritative for operation settlement.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CargoNodeMissingSecretReport {
  pub kind: String,
  pub operation: uuid::Uuid,
  pub incarnation: uuid::Uuid,
  pub spec: uuid::Uuid,
  pub name: String,
}

pub(crate) type CargoLifecycleLocks = std::sync::Mutex<
  std::collections::HashMap<String, std::sync::Weak<CargoLifecycleLock>>,
>;

/// Reserve one mutation while waiting for an in-flight readiness check.
#[derive(Default)]
pub(crate) struct CargoLifecycleLock {
  pub mutation: std::sync::Arc<tokio::sync::Mutex<()>>,
  pub observation: std::sync::Arc<tokio::sync::Mutex<()>>,
  pub deferred: std::sync::Mutex<Option<DeferredCargoEvents>>,
}

/// One waiter per busy Cargo. Only IDs, never readiness samples, survive
/// the wait. A destroy also requires a scan if no event ID remains mapped.
#[derive(Default)]
pub(crate) struct DeferredCargoEvents {
  pub ids: std::collections::BTreeSet<String>,
  pub requires_scan: bool,
}

/// Fence an observation against the exact lifecycle decision that it read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct CargoReadinessVersion {
  pub incarnation: uuid::Uuid,
  pub spec: uuid::Uuid,
  pub operation: Option<uuid::Uuid>,
  pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// An unreadable row must not discard a batch or let a new, unverified
/// event inherit the identity of an older one. At most one batch waits
/// at each lookup. Revalidate each known owner before merging IDs.
#[derive(Default)]
pub(crate) struct PendingCargoLookup {
  pub operation: Option<DeferredCargoEvents>,
  pub cargo: Option<(Option<uuid::Uuid>, DeferredCargoEvents)>,
  pub slots: Option<(CargoReadinessVersion, DeferredCargoEvents)>,
}

pub(crate) enum CargoReadinessTrigger<'a> {
  Scan,
  /// Inventory found no mismatch. Only a still-current saved event may run.
  Retry,
  Destroy,
  Container(&'a str),
  Deferred(DeferredCargoEvents),
}

pub(crate) struct CargoObservationGuard {
  pub _observation: tokio::sync::OwnedMutexGuard<()>,
  // Keep the weak registry entry alive until the protected work completes.
  pub _lock: std::sync::Arc<CargoLifecycleLock>,
}

pub(crate) struct CargoLifecycleGuard {
  pub _mutation: tokio::sync::OwnedMutexGuard<()>,
  pub _observation: CargoObservationGuard,
}

pub(crate) type CargoOperationLease =
  (std::sync::Arc<CargoLifecycleGuard>, super::OperationGuard);
pub(crate) type CargoRuntimeLease = (
  std::sync::Arc<CargoLifecycleGuard>,
  Option<super::OperationGuard>,
);

/// Captured operation identity and worker lifetime, including delegated workers.
#[derive(Clone)]
pub(crate) struct CargoRuntimeContext {
  pub operation: super::OperationDb,
  pub lease: CargoRuntimeLease,
  pub state: super::SystemState,
}

impl std::ops::Deref for CargoRuntimeContext {
  type Target = super::SystemState;

  fn deref(&self) -> &Self::Target {
    &self.state
  }
}

/// This structure is used to update a cargo in the database.
#[derive(Debug, Default, AsChangeset)]
#[diesel(table_name = cargoes)]
pub struct CargoUpdateDb {
  /// The key of the cargo generated with `namespace_name` and `name`
  pub key: Option<String>,
  /// The name of the cargo
  pub name: Option<String>,
  /// The namespace name
  pub namespace_name: Option<String>,
  /// The spec key reference
  #[diesel(serialize_as = crate::models::DbUuid)]
  pub spec_key: Option<uuid::Uuid>,
}

/// Arguments to create a new cargo obj
pub struct CargoObjCreateIn {
  pub namespace: String,
  pub spec: CargoSpec,
  pub version: String,
}

/// Arguments to create a new cargo history entry
pub struct CargoObjPutIn {
  pub spec: CargoSpec,
  pub version: String,
}

/// Arguments to update a cargo history entry
pub struct CargoObjPatchIn {
  pub spec: CargoSpecPatch,
  pub version: String,
}
