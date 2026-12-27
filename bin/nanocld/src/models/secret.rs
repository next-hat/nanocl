use diesel::prelude::*;
use serde::{Deserialize, Serialize};

use nanocl_error::io::IoError;

use nanocl_stubs::secret::{Secret, SecretPartial, SecretUpdate};

use crate::schema::secrets;

/// Environment and TLS material read together from one secret query.
#[derive(Default)]
pub(crate) struct ResolvedSecrets {
  pub(crate) env: Vec<String>,
  pub(crate) tls: Vec<(String, nanocl_stubs::proxy::ProxySslConfig)>,
}

/// This structure represent the secret in the database.
/// A secret is a key/value pair that can be used by the user to store
/// sensitive data. It is stored as a json object in the database.
#[derive(
  Clone, Serialize, Deserialize, Queryable, Identifiable, Insertable,
)]
#[serde(rename_all = "PascalCase")]
#[diesel(primary_key(key))]
#[diesel(table_name = secrets)]
pub struct SecretDb {
  /// The key of the secret
  pub key: String,
  /// The creation date
  pub created_at: chrono::NaiveDateTime,
  /// The last update date
  pub updated_at: chrono::NaiveDateTime,
  /// The kind of secret
  pub kind: String,
  /// The secret cannot be updated
  pub immutable: bool,
  /// The secret data
  pub data: serde_json::Value,
  // The metadata (user defined)
  #[serde(skip_serializing_if = "Option::is_none")]
  pub metadata: Option<serde_json::Value>,
}

impl From<&SecretPartial> for SecretDb {
  fn from(secret: &SecretPartial) -> Self {
    Self {
      key: secret.name.clone(),
      created_at: chrono::Utc::now().naive_utc(),
      updated_at: chrono::Utc::now().naive_utc(),
      kind: secret.kind.clone(),
      immutable: secret.immutable,
      data: secret.data.clone(),
      metadata: secret.metadata.clone(),
    }
  }
}

impl TryFrom<SecretDb> for Secret {
  type Error = IoError;

  fn try_from(db: SecretDb) -> Result<Self, Self::Error> {
    Ok(Secret {
      name: db.key,
      created_at: db.created_at,
      updated_at: db.updated_at,
      kind: db.kind,
      immutable: db.immutable,
      data: db.data,
      metadata: db.metadata,
    })
  }
}

/// This structure is used to update a secret in the database.
#[derive(Debug, Default, AsChangeset)]
#[diesel(table_name = secrets)]
pub struct SecretUpdateDb {
  /// The secret data
  pub data: Option<serde_json::Value>,
  // The metadata (user defined)
  pub metadata: Option<serde_json::Value>,
}

impl From<&SecretUpdate> for SecretUpdateDb {
  fn from(update: &SecretUpdate) -> Self {
    Self {
      data: Some(update.data.clone()),
      metadata: update.metadata.clone(),
    }
  }
}

/// Carries a missing reference without changing the human-readable error.
#[derive(Debug)]
pub(crate) struct MissingSecretReference(pub String);

impl std::fmt::Display for MissingSecretReference {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(formatter, "Secret {:?} does not exist", self.0)
  }
}

impl std::error::Error for MissingSecretReference {}
