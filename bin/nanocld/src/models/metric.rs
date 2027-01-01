use diesel::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use nanocl_error::io::IoResult;

use nanocl_stubs::metric::MetricPartial;

use crate::{schema::metrics, utils};

/// Persisted node sample. The API and placement queries use these field names.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct NodeMetrics<'a> {
  pub cpus: Vec<CpuMetric<'a>>,
  pub memory: MemoryMetric,
  pub disks: Vec<DiskMetric<'a>>,
  pub networks: Vec<NetworkMetric<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct CpuMetric<'a> {
  pub name: &'a str,
  pub vendor_id: &'a str,
  pub brand: &'a str,
  pub frequency: u64,
  pub usage: f32,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct MemoryMetric {
  pub total: u64,
  pub free: u64,
  pub used: u64,
  pub swap_total: u64,
  pub swap_free: u64,
  pub swap_used: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum DiskMetricKind {
  Hdd,
  Ssd,
  Unknown(isize),
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DiskMetric<'a> {
  pub kind: DiskMetricKind,
  pub device_name: &'a str,
  pub file_system: &'a str,
  pub mount_point: String,
  pub total_space: u64,
  pub available_space: u64,
  pub is_removable: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct NetworkMetric<'a> {
  pub name: &'a str,
  pub mac_addr: String,
  pub received: u64,
  pub transmitted: u64,
  pub packets_received: u64,
  pub packets_transmitted: u64,
  pub error_received: u64,
  pub error_transmitted: u64,
}

/// This structure represent a metric in the database.
/// A metric is a data point that can be used to monitor the system.
/// It is stored as a json object in the database.
/// We use the `node_name` to link the metric to the node.
#[derive(
  Debug, Insertable, Identifiable, Queryable, Serialize, Deserialize,
)]
#[serde(rename_all = "PascalCase")]
#[diesel(primary_key(key))]
#[diesel(table_name = metrics)]
pub struct MetricDb {
  /// The key of the metric in the database `UUID`
  #[diesel(serialize_as = crate::models::DbUuid)]
  pub key: Uuid,
  /// When the metric was created
  pub created_at: chrono::DateTime<chrono::Utc>,
  /// When the metric will expire
  pub expires_at: chrono::DateTime<chrono::Utc>,
  /// The node who saved the metric
  pub node_name: String,
  /// The kind of the metric
  pub kind: String,
  /// The data of the metric
  pub data: serde_json::Value,
  /// Optional note about the metric
  pub note: Option<String>,
}

/// This structure is used to insert a metric in the database.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetricNodePartial {
  /// The kind of the metric
  pub kind: String,
  /// The node who saved the metric
  pub node_name: String,
  /// The data of the metric
  pub data: serde_json::Value,
  /// Optional note about the metric
  pub note: Option<String>,
}

impl MetricNodePartial {
  pub fn try_new_node(node_name: &str, item: &MetricPartial) -> IoResult<Self> {
    utils::key::ensure_kind(&item.kind)?;
    Ok(MetricNodePartial {
      node_name: node_name.to_owned(),
      kind: item.kind.clone(),
      data: item.data.clone(),
      note: item.note.clone(),
    })
  }
}

impl From<&MetricNodePartial> for MetricDb {
  fn from(p: &MetricNodePartial) -> Self {
    let now = chrono::Utc::now();
    MetricDb {
      key: Uuid::new_v4(),
      created_at: now,
      expires_at: now + chrono::Duration::days(30),
      node_name: p.node_name.clone(),
      kind: p.kind.clone(),
      data: p.data.clone(),
      note: p.note.clone(),
    }
  }
}

/// Most recent sample and placement labels for one registered node.
#[derive(diesel::QueryableByName)]
pub(crate) struct MetricNodeDb {
  #[diesel(sql_type = diesel::sql_types::Text)]
  pub node_name: String,
  #[diesel(sql_type = diesel::sql_types::Jsonb)]
  pub data: serde_json::Value,
  #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Jsonb>)]
  pub metadata: Option<serde_json::Value>,
}

/// Weights used by the balanced node selection strategy
#[derive(Debug, Clone)]
pub struct BalanceWeights {
  pub cpu_weight: f32,
  pub mem_weight: f32,
}

/// Query parameters for capacity-based node selection.
/// This bundles optional requirements, caps, recency window and limit,
/// and optionally the weights for the balanced strategy.
#[derive(Debug, Clone)]
pub struct CapacityQuery {
  pub cpu_cores_required: Option<usize>,
  pub mem_bytes_required: Option<usize>,
  pub storage_bytes_required: Option<usize>,
  pub cpu_utilization_cap: Option<f32>,
  pub mem_utilization_cap: Option<f32>,
  pub recency_seconds: Option<i64>,
  pub limit: usize,
  /// When Some, indicates that balanced strategy should be used with these weights
  pub weights: Option<BalanceWeights>,
  /// Generic metadata constraints (require): Eq on path segments -> value
  /// Example: path ["regions"], value "eu-west-1"
  pub require_constraints_eq: Vec<(Vec<String>, String)>,
  /// Generic metadata constraints (require): Ne on path segments -> value
  pub require_constraints_ne: Vec<(Vec<String>, String)>,
}
