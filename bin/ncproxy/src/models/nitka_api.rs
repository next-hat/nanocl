use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const NITKA_RESOURCE_PREFIX: &str = "ncproxy-";
pub(crate) const NITKA_ID_BYTES: usize = 24;
pub(crate) const NITKA_COMMIT: &str =
  "8b4bbf1c7dcc05a0e18935f71ffcda630aae8ca9";

// The normal Nitka daemon grants the service UID this Unix API writer.
const WRITER_KIND: &str = "api";
const WRITER_ID: &str = "manual";

pub(crate) fn is_ncproxy_name(name: &str) -> bool {
  name.strip_prefix(NITKA_RESOURCE_PREFIX).is_some_and(|id| {
    id.len() == NITKA_ID_BYTES * 2
      && id
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
  })
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum NitkaResourceKind {
  Listener,
  Server,
  Route,
  Upstream,
}

impl NitkaResourceKind {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::Listener => "Listener",
      Self::Server => "Server",
      Self::Route => "Route",
      Self::Upstream => "Upstream",
    }
  }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NitkaResource {
  pub kind: NitkaResourceKind,
  pub name: String,
  pub spec: Value,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Owner<T> {
  kind: T,
  id: T,
}

impl Owner<&'static str> {
  pub(crate) const WRITER: Self = Self {
    kind: WRITER_KIND,
    id: WRITER_ID,
  };
}

#[derive(Deserialize)]
pub(crate) struct ResourceSummary {
  pub kind: String,
  pub name: String,
  owner: Owner<String>,
}

impl ResourceSummary {
  pub(crate) fn is_managed(&self) -> bool {
    self.owner.kind == WRITER_KIND
      && self.owner.id == WRITER_ID
      && is_ncproxy_name(&self.name)
      && matches!(
        self.kind.as_str(),
        "Listener" | "Server" | "Route" | "Upstream"
      )
  }
}

#[derive(Deserialize)]
pub(crate) struct ResourceList {
  pub desired_revision: i64,
  pub resources: Vec<ResourceSummary>,
}

#[derive(Serialize)]
pub(crate) struct ResourceKey<'a> {
  pub kind: &'a str,
  pub name: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum BatchOperation<'a> {
  Upsert { resource: &'a NitkaResource },
  Delete { key: ResourceKey<'a> },
}

#[derive(Serialize)]
pub(crate) struct Batch<'a> {
  pub api_version: u32,
  pub expected_desired_revision: i64,
  pub owner: Owner<&'static str>,
  pub operations: Vec<BatchOperation<'a>>,
}

#[derive(Serialize)]
pub(crate) struct RevisionRequest {
  pub api_version: u32,
  pub desired_revision: i64,
}

#[derive(Deserialize)]
pub(crate) struct Reply<T> {
  pub api_version: u32,
  #[serde(flatten)]
  pub data: T,
}

#[derive(Deserialize)]
pub(crate) struct RevisionReply {
  pub desired_revision: i64,
}

#[derive(Deserialize)]
pub(crate) struct BuildIdentity {
  pub source_commit: Option<String>,
  pub source_dirty: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct Status {
  pub build: BuildIdentity,
  pub store_instance_id: String,
  pub desired_revision: i64,
  pub active_desired_revision: Option<i64>,
  pub control_api_lifecycle: String,
  pub reconcile_lifecycle: Option<String>,
  pub in_flight_apply_id: Option<String>,
  pub reconcile_queue_depth: Option<usize>,
}

impl Status {
  pub(crate) fn is_running(&self) -> bool {
    self.control_api_lifecycle == "running"
      && self.reconcile_lifecycle.as_deref() == Some("running")
  }

  pub(crate) fn is_settled(&self, revision: i64) -> bool {
    self.is_running()
      && self.desired_revision == revision
      && self.active_desired_revision == Some(revision)
  }
}

#[derive(Deserialize)]
pub(crate) struct ApplyAdmission {
  pub apply_id: String,
  pub desired_revision: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ApplyState {
  Queued,
  Preparing,
  Activating,
  Activated,
  Refreshed,
  Unchanged,
  Blocked,
  Superseded,
  PublishedUnsettled,
  Failed,
}

impl ApplyState {
  pub(crate) fn is_pending(&self) -> bool {
    matches!(self, Self::Queued | Self::Preparing | Self::Activating)
  }
}

#[derive(Deserialize)]
pub(crate) struct ApplyReason {
  pub category: String,
}

#[derive(Deserialize)]
pub(crate) struct Apply {
  pub apply_id: String,
  pub desired_revision: i64,
  pub state: ApplyState,
  pub reason: Option<ApplyReason>,
}

#[derive(Deserialize)]
pub(crate) struct ApplyList {
  pub applies: Vec<Apply>,
}

#[derive(Deserialize)]
pub(crate) struct ApplyReply {
  pub apply: Apply,
}

#[derive(Deserialize)]
pub(crate) struct ErrorDetail {
  pub code: String,
}

#[derive(Deserialize)]
pub(crate) struct ErrorReply {
  pub error: ErrorDetail,
}
