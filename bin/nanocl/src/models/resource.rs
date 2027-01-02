use clap::{Parser, Subcommand};
use tabled::Tabled;

use nanocl_stubs::resource::Resource;

use super::{
  GenericHistoryOpts, GenericInspectOpts, GenericListOpts, GenericRemoveOpts,
};

/// `nanocl resource` available commands
#[derive(Clone, Subcommand)]
pub enum ResourceCommand {
  /// Remove existing resource
  #[clap(alias("rm"))]
  Remove(GenericRemoveOpts),
  /// List existing resources
  #[clap(alias("ls"))]
  List(GenericListOpts),
  /// Inspect a resource
  Inspect(GenericInspectOpts),
  /// List resource specification history or inspect a revision
  History(GenericHistoryOpts),
  /// Revert a resource to a specific history
  Revert(ResourceRevertOpts),
}

/// `nanocl resource` available arguments
#[derive(Clone, Parser)]
pub struct ResourceArg {
  #[clap(subcommand)]
  pub command: ResourceCommand,
}

/// A row of the resource table
#[derive(Clone, Tabled)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ResourceRow {
  /// Name of the resource
  pub name: String,
  /// Kind of resource
  pub kind: String,
  /// When the resource was created
  #[tabled(rename = "CREATED AT", display = "super::display_datetime")]
  pub created_at: chrono::DateTime<chrono::Utc>,
  /// When the resource was updated
  #[tabled(rename = "UPDATED AT", display = "super::display_datetime")]
  pub updated_at: chrono::DateTime<chrono::Utc>,
  #[tabled(skip)]
  pub age: String,
}

/// A compact row of the resource table
#[derive(Tabled)]
#[tabled(rename_all = "UPPERCASE")]
pub struct ResourceCompactRow {
  pub name: String,
  pub kind: String,
  pub age: String,
}

impl From<ResourceRow> for ResourceCompactRow {
  fn from(row: ResourceRow) -> Self {
    Self {
      name: row.name,
      kind: row.kind,
      age: row.age,
    }
  }
}

impl From<Resource> for ResourceRow {
  fn from(resource: Resource) -> Self {
    let age = super::format_age(Some(&resource.created_at), chrono::Utc::now());
    Self {
      name: resource.spec.resource_key,
      kind: format!("{}/{}", resource.kind, resource.spec.version),
      created_at: resource.created_at,
      updated_at: resource.spec.created_at,
      age,
    }
  }
}

/// `nanocl resource revert` available options
#[derive(Clone, Parser)]
pub struct ResourceRevertOpts {
  /// The name of the resource to revert
  pub name: String,
  /// The key of the history to revert to
  pub key: String,
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::commands::GenericCommandLs;
  use nanocl_stubs::resource::ResourceSpec;

  #[test]
  fn resource_list_compact_wide_and_quiet() {
    let created_at = chrono::Utc::now() - chrono::Duration::days(3);
    let updated_at = chrono::Utc::now() - chrono::Duration::hours(1);
    let fixture = || Resource {
      kind: "ProxyRule".to_owned(),
      created_at,
      spec: ResourceSpec {
        key: uuid::Uuid::nil(),
        version: "v1".to_owned(),
        created_at: updated_at,
        resource_key: "web-route".to_owned(),
        data: serde_json::json!({}),
        metadata: None,
      },
    };
    let row = ResourceRow::from(fixture());
    assert_eq!(row.age, "3d");
    let exact_created_at = super::super::display_datetime(&row.created_at);
    let exact_updated_at = super::super::display_datetime(&row.updated_at);
    let mut opts =
      GenericListOpts::<super::super::GenericDefaultOpts>::default();
    let compact = ResourceArg::render_list(&opts, vec![row]);
    assert_eq!(ResourceCompactRow::headers(), ["NAME", "KIND", "AGE"]);
    assert!(compact.contains("web-route"));
    assert!(compact.contains("ProxyRule/v1"));
    assert!(compact.contains("3d"));
    assert!(!compact.contains("CREATED AT"));
    assert!(!compact.contains("UPDATED AT"));

    opts.wide = true;
    let wide =
      ResourceArg::render_list(&opts, vec![ResourceRow::from(fixture())]);
    assert!(wide.contains("CREATED AT"));
    assert!(wide.contains("UPDATED AT"));
    assert!(wide.contains(&exact_created_at));
    assert!(wide.contains(&exact_updated_at));

    opts.quiet = true;
    assert_eq!(
      ResourceArg::render_list(&opts, vec![ResourceRow::from(fixture())]),
      "web-route"
    );
  }
}
