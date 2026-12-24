use chrono::TimeZone;
use clap::{Parser, Subcommand};
use serde::Serialize;
use tabled::Tabled;

use nanocl_error::io::IoError;
use nanocl_stubs::secret::{Secret, SecretPartial, SecretUpdate};

use super::{GenericInspectOpts, GenericListOpts, GenericRemoveOpts};

/// `nanocl resource` available commands
#[derive(Clone, Subcommand)]
pub enum SecretCommand {
  /// Remove existing secret
  #[clap(alias("rm"))]
  Remove(GenericRemoveOpts),
  /// List existing secret
  #[clap(alias("ls"))]
  List(GenericListOpts),
  /// Inspect a secret
  Inspect(GenericInspectOpts),
  /// Create a new secret
  Create(SecretCreateOpts),
  /// Update a secret data
  Patch(SecretPatchOpts),
}

/// `nanocl secret` available arguments
#[derive(Clone, Parser)]
pub struct SecretArg {
  /// Secret command
  #[clap(subcommand)]
  pub command: SecretCommand,
}

/// Create a new nanocl.io/env secret
#[derive(Clone, Parser)]
pub struct EnvCreateOpts {
  /// List of values in the form of `key=value`
  #[clap(required = true)]
  pub values: Vec<String>,
}

/// Create a new nanocl.io/tls secret
#[derive(Clone, Parser, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TlsCreateOpts {
  /// Certificate
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate: Option<String>,
  /// Certificate path to read from a file
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate_path: Option<String>,
  /// Certificate key
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate_key: Option<String>,
  /// Certificate key path to read from a file
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate_key_path: Option<String>,
  /// Client certificate
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate_client: Option<String>,
  /// Client certificate path to read from a file
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub certificate_client_path: Option<String>,
  /// DHParam
  #[clap(long)]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dhparam: Option<String>,
  /// Verify client
  #[clap(long)]
  pub verify_client: bool,
}

impl TlsCreateOpts {
  fn into_data(mut self) -> Result<serde_json::Value, IoError> {
    if self.certificate.is_none() && self.certificate_path.is_none() {
      return Err(IoError::interrupted("Certificate", "is required"));
    }
    if self.certificate_key.is_none() && self.certificate_key_path.is_none() {
      return Err(IoError::interrupted("Certificate key", "is required"));
    }
    // A file takes precedence over inline data. Never send local paths.
    if let Some(path) = self.certificate_path.take() {
      self.certificate = Some(std::fs::read_to_string(path)?);
    }
    if let Some(path) = self.certificate_key_path.take() {
      self.certificate_key = Some(std::fs::read_to_string(path)?);
    }
    if let Some(path) = self.certificate_client_path.take() {
      self.certificate_client = Some(std::fs::read_to_string(path)?);
    }
    Ok(serde_json::to_value(self)?)
  }
}

/// Create a new nanocl.io/container-registry secret
#[derive(Clone, Parser, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerRegistryCreateOpts {
  pub username: Option<String>,
  pub password: Option<String>,
  pub auth: Option<String>,
  pub email: Option<String>,
  pub serveraddress: Option<String>,
  pub identitytoken: Option<String>,
  pub registrytoken: Option<String>,
}

impl TryFrom<SecretCreateOpts> for SecretPartial {
  type Error = IoError;

  fn try_from(opts: SecretCreateOpts) -> Result<Self, Self::Error> {
    let (kind, data) = match opts.kind {
      SecretKindCreateCommand::Env(env) => {
        ("nanocl.io/env", serde_json::to_value(env.values)?)
      }
      SecretKindCreateCommand::Tls(tls) => ("nanocl.io/tls", tls.into_data()?),
      SecretKindCreateCommand::ContainerRegistry(container_registry) => (
        "nanocl.io/container-registry",
        serde_json::to_value(container_registry)?,
      ),
    };
    Ok(Self {
      name: opts.name,
      kind: kind.to_string(),
      immutable: false,
      data,
      metadata: None,
    })
  }
}

#[derive(Clone, Subcommand)]
pub enum SecretKindCreateCommand {
  Env(EnvCreateOpts),
  Tls(TlsCreateOpts),
  ContainerRegistry(ContainerRegistryCreateOpts),
}

/// `nanocl secret create` available options
#[derive(Clone, Parser)]
pub struct SecretCreateOpts {
  /// Name of your secret
  pub name: String,
  /// Kind of secret
  #[clap(subcommand)]
  pub kind: SecretKindCreateCommand,
}

/// Kind for patching secret data
#[derive(Clone, Subcommand)]
pub enum SecretKindPatchCommand {
  /// Update env secret values
  Env(EnvCreateOpts),
  /// Update TLS secret values
  Tls(TlsCreateOpts),
  /// Update container registry secret values
  ContainerRegistry(ContainerRegistryCreateOpts),
}

/// `nanocl secret patch` available options
#[derive(Clone, Parser)]
pub struct SecretPatchOpts {
  /// Name of your secret to update
  pub name: String,
  /// New data of the secret according to its kind
  #[clap(subcommand)]
  pub kind: SecretKindPatchCommand,
}

impl TryFrom<SecretPatchOpts> for SecretUpdate {
  type Error = IoError;

  fn try_from(opts: SecretPatchOpts) -> Result<Self, Self::Error> {
    let data = match opts.kind {
      SecretKindPatchCommand::Env(env) => serde_json::to_value(env.values)?,
      SecretKindPatchCommand::Tls(tls) => tls.into_data()?,
      SecretKindPatchCommand::ContainerRegistry(container_registry) => {
        serde_json::to_value(container_registry)?
      }
    };
    Ok(SecretUpdate {
      metadata: None,
      data,
    })
  }
}

/// A row of the secret table
#[derive(Tabled)]
#[tabled(rename_all = "UPPERCASE")]
pub struct SecretRow {
  /// The name of the secret
  pub name: String,
  /// The kind of secret
  pub kind: String,
  /// When the secret have been created
  #[tabled(rename = "CREATED AT")]
  pub created_at: String,
  /// When the secret have been updated
  #[tabled(rename = "UPDATED AT")]
  pub updated_at: String,
  #[tabled(skip)]
  pub age: String,
}

/// A compact row of the secret table
#[derive(Tabled)]
#[tabled(rename_all = "UPPERCASE")]
pub struct SecretCompactRow {
  pub name: String,
  pub kind: String,
  pub age: String,
}

impl From<SecretRow> for SecretCompactRow {
  fn from(row: SecretRow) -> Self {
    Self {
      name: row.name,
      kind: row.kind,
      age: row.age,
    }
  }
}

impl From<Secret> for SecretRow {
  fn from(secret: Secret) -> Self {
    let age =
      super::format_age(Some(&secret.created_at.and_utc()), chrono::Utc::now());
    // Get the current timezone
    let binding = chrono::Local::now();
    let tz = binding.offset();
    // Convert the created_at and updated_at to the current timezone
    let created_at = tz
      .timestamp_opt(secret.created_at.and_utc().timestamp(), 0)
      .unwrap()
      .format("%Y-%m-%d %H:%M:%S");
    let updated_at = tz
      .timestamp_opt(secret.updated_at.and_utc().timestamp(), 0)
      .unwrap()
      .format("%Y-%m-%d %H:%M:%S");
    Self {
      name: secret.name,
      kind: secret.kind,
      created_at: format!("{created_at}"),
      updated_at: format!("{updated_at}"),
      age,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::commands::GenericCommandLs;

  #[test]
  fn registry_create_and_patch_share_the_same_payload() {
    let args = [
      "secret",
      "images",
      "container-registry",
      "user",
      "password",
      "auth",
      "user@example.test",
      "registry.example.test",
    ];
    let create = SecretCreateOpts::try_parse_from(args).unwrap();
    let patch = SecretPatchOpts::try_parse_from(args).unwrap();
    let created = SecretPartial::try_from(create).unwrap();
    let updated = SecretUpdate::try_from(patch).unwrap();
    assert_eq!(created.kind, "nanocl.io/container-registry");
    assert_eq!(
      created.data,
      serde_json::json!({
        "Username": "user",
        "Password": "password",
        "Auth": "auth",
        "Email": "user@example.test",
        "Serveraddress": "registry.example.test",
        "Identitytoken": null,
        "Registrytoken": null,
      })
    );
    assert_eq!(updated.data, created.data);
  }

  #[test]
  fn inline_tls_create_and_patch_share_the_same_payload() {
    let args = [
      "secret",
      "web",
      "tls",
      "--certificate",
      "leaf",
      "--certificate-key",
      "key",
      "--certificate-client",
      "ca",
      "--verify-client",
    ];
    let create = SecretCreateOpts::try_parse_from(args).unwrap();
    let patch = SecretPatchOpts::try_parse_from(args).unwrap();
    let created = SecretPartial::try_from(create).unwrap();
    let updated = SecretUpdate::try_from(patch).unwrap();
    assert_eq!(created.kind, "nanocl.io/tls");
    assert_eq!(
      created.data,
      serde_json::json!({
        "Certificate": "leaf",
        "CertificateKey": "key",
        "CertificateClient": "ca",
        "VerifyClient": true,
      })
    );
    assert_eq!(updated.data, created.data);

    for (input, field) in
      [(&args[..3], "Certificate"), (&args[..5], "Certificate key")]
    {
      let patch = SecretPatchOpts::try_parse_from(input).unwrap();
      assert_eq!(
        SecretUpdate::try_from(patch).unwrap_err().context(),
        Some(field)
      );
    }
  }

  #[test]
  fn secret_list_compact_wide_and_quiet() {
    let created_at =
      (chrono::Utc::now() - chrono::Duration::days(3)).naive_utc();
    let updated_at =
      (chrono::Utc::now() - chrono::Duration::hours(1)).naive_utc();
    let fixture = || Secret {
      name: "registry-credentials".to_owned(),
      created_at,
      updated_at,
      kind: "nanocl.io/container-registry".to_owned(),
      immutable: false,
      metadata: None,
      data: serde_json::json!({}),
    };
    let row = SecretRow::from(fixture());
    assert_eq!(row.age, "3d");
    let exact_created_at = row.created_at.clone();
    let exact_updated_at = row.updated_at.clone();
    let mut opts =
      GenericListOpts::<super::super::GenericDefaultOpts>::default();
    let compact = SecretArg::render_list(&opts, vec![row]);
    assert_eq!(SecretCompactRow::headers(), ["NAME", "KIND", "AGE"]);
    assert!(compact.contains("registry-credentials"));
    assert!(compact.contains("nanocl.io/container-registry"));
    assert!(compact.contains("3d"));
    assert!(!compact.contains("CREATED AT"));
    assert!(!compact.contains("UPDATED AT"));

    opts.wide = true;
    let wide = SecretArg::render_list(&opts, vec![SecretRow::from(fixture())]);
    assert!(wide.contains("CREATED AT"));
    assert!(wide.contains("UPDATED AT"));
    assert!(wide.contains(&exact_created_at));
    assert!(wide.contains(&exact_updated_at));

    opts.quiet = true;
    assert_eq!(
      SecretArg::render_list(&opts, vec![SecretRow::from(fixture())]),
      "registry-credentials"
    );
  }
}
