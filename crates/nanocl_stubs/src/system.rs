use std::str::FromStr;

use bollard_next::models::{NetworkInspect, SystemInfo};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

#[cfg(feature = "utoipa")]
use super::generic::Any;

use crate::config::DaemonConfig;

#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
pub struct SslConfig {
  /// The certificate content
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  #[cfg_attr(feature = "clap", clap(long))]
  pub cert: Option<String>,
  /// The certificate key content
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  #[cfg_attr(feature = "clap", clap(long))]
  pub cert_key: Option<String>,
  /// The certificate authority content
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  #[cfg_attr(feature = "clap", clap(long))]
  pub cert_ca: Option<String>,
  /// Verify certificate authority
  #[cfg_attr(feature = "clap", clap(long))]
  pub verify: bool,
  /// The certificate password if any
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  #[cfg_attr(feature = "clap", clap(long))]
  pub password: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum ObjPsStatusKind {
  #[default]
  Create,
  Starting,
  Start,
  Updating,
  Update,
  Destroying,
  Destroy,
  Stopping,
  Stop,
  Fail,
  Finish,
  Unknown,
}

impl FromStr for ObjPsStatusKind {
  type Err = std::io::Error;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "create" => Ok(Self::Create),
      "starting" => Ok(Self::Starting),
      "start" => Ok(Self::Start),
      "updating" => Ok(Self::Updating),
      "update" => Ok(Self::Update),
      "destroying" => Ok(Self::Destroying),
      "destroy" => Ok(Self::Destroy),
      "stopping" => Ok(Self::Stopping),
      "stop" => Ok(Self::Stop),
      "fail" => Ok(Self::Fail),
      "finish" => Ok(Self::Finish),
      _ => Ok(Self::Unknown),
    }
  }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum ObjPsHealthStatusKind {
  Healthy,
  Unhealthy,
  #[default]
  Unknown,
}

impl FromStr for ObjPsHealthStatusKind {
  type Err = std::io::Error;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "healthy" => Ok(Self::Healthy),
      "unhealthy" => Ok(Self::Unhealthy),
      _ => Ok(Self::Unknown),
    }
  }
}

impl std::fmt::Display for ObjPsHealthStatusKind {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let data = match self {
      Self::Healthy => "healthy",
      Self::Unhealthy => "unhealthy",
      Self::Unknown => "unknown",
    };
    write!(f, "{data}")
  }
}

impl std::fmt::Display for ObjPsStatusKind {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let data = match self {
      Self::Create => "create",
      Self::Starting => "starting",
      Self::Start => "start",
      Self::Updating => "updating",
      Self::Update => "update",
      Self::Destroying => "destroying",
      Self::Destroy => "destroy",
      Self::Stopping => "stopping",
      Self::Stop => "stop",
      Self::Fail => "fail",
      Self::Finish => "finish",
      Self::Unknown => "<unknown>",
    };
    write!(f, "{data}")
  }
}

#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct ObjPsStatus {
  pub updated_at: chrono::DateTime<chrono::Utc>,
  pub wanted: ObjPsStatusKind,
  pub prev_wanted: ObjPsStatusKind,
  pub actual: ObjPsStatusKind,
  pub prev_actual: ObjPsStatusKind,
  pub health: ObjPsHealthStatusKind,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct ObjPsStatusPartial {
  pub key: String,
  pub wanted: ObjPsStatusKind,
  pub prev_wanted: ObjPsStatusKind,
  pub actual: ObjPsStatusKind,
  pub prev_actual: ObjPsStatusKind,
  pub health: ObjPsHealthStatusKind,
}

/// HostInfo contains information about the host and the docker daemon
#[derive(Debug, Clone)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct HostInfo {
  /// Docker contains information about the docker daemon
  #[cfg_attr(feature = "serde", serde(flatten))]
  pub docker: SystemInfo,
  /// HostGateway is the gateway address of the host
  pub host_gateway: String,
  /// Network configuration
  pub network: NetworkInspect,
  /// Daemon configuration
  pub config: DaemonConfig,
}

/// Details about the binary
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct BinaryInfo {
  /// Arch is the architecture of the current binary
  pub arch: String,
  /// Channel is the channel of the current binary
  pub channel: String,
  /// Version is the version of the current binary
  pub version: String,
  /// CommitID is the commit id of the current binary
  pub commit_id: String,
}

/// Kind is the type of event related to the actor kind
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub enum EventActorKind {
  Namespace,
  Cargo,
  Vm,
  Job,
  Resource,
  Secret,
  Process,
  ContainerImage,
}

impl std::fmt::Display for EventActorKind {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      EventActorKind::Namespace => write!(f, "Namespace"),
      EventActorKind::Cargo => write!(f, "Cargo"),
      EventActorKind::Vm => write!(f, "Vm"),
      EventActorKind::Job => write!(f, "Job"),
      EventActorKind::Resource => write!(f, "Resource"),
      EventActorKind::Secret => write!(f, "Secret"),
      EventActorKind::Process => write!(f, "Process"),
      EventActorKind::ContainerImage => write!(f, "ContainerImage"),
    }
  }
}

/// Action is the action that triggered the event
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum NativeEventAction {
  Create,
  Starting,
  Start,
  Updating,
  Update,
  Destroying,
  Destroy,
  Stopping,
  Stop,
  Restart,
  Healthy,
  Unhealthy,
  Finish,
  Fail,
  Die,
  Downloading,
  Download,
  Other(String),
}

impl FromStr for NativeEventAction {
  type Err = std::io::Error;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "create" => Ok(NativeEventAction::Create),
      "starting" => Ok(NativeEventAction::Starting),
      "start" => Ok(NativeEventAction::Start),
      "updating" => Ok(NativeEventAction::Updating),
      "update" => Ok(NativeEventAction::Update),
      "destroying" => Ok(NativeEventAction::Destroying),
      "destroy" => Ok(NativeEventAction::Destroy),
      "stopping" => Ok(NativeEventAction::Stopping),
      "stop" => Ok(NativeEventAction::Stop),
      "restart" => Ok(NativeEventAction::Restart),
      "healthy" => Ok(NativeEventAction::Healthy),
      "unhealthy" => Ok(NativeEventAction::Unhealthy),
      "finish" => Ok(NativeEventAction::Finish),
      "fail" => Ok(NativeEventAction::Fail),
      "die" => Ok(NativeEventAction::Die),
      "downloading" => Ok(NativeEventAction::Downloading),
      "download" => Ok(NativeEventAction::Download),
      _ => Ok(NativeEventAction::Other(s.to_owned())),
    }
  }
}

impl std::fmt::Display for NativeEventAction {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      NativeEventAction::Create => write!(f, "create"),
      NativeEventAction::Starting => write!(f, "starting"),
      NativeEventAction::Start => write!(f, "start"),
      NativeEventAction::Updating => write!(f, "updating"),
      NativeEventAction::Update => write!(f, "update"),
      NativeEventAction::Stopping => write!(f, "stopping"),
      NativeEventAction::Stop => write!(f, "stop"),
      NativeEventAction::Destroying => write!(f, "destroying"),
      NativeEventAction::Destroy => write!(f, "destroy"),
      NativeEventAction::Restart => write!(f, "restart"),
      NativeEventAction::Healthy => write!(f, "healthy"),
      NativeEventAction::Unhealthy => write!(f, "unhealthy"),
      NativeEventAction::Finish => write!(f, "finish"),
      NativeEventAction::Fail => write!(f, "fail"),
      NativeEventAction::Die => write!(f, "die"),
      NativeEventAction::Downloading => write!(f, "downloading"),
      NativeEventAction::Download => write!(f, "download"),
      NativeEventAction::Other(s) => write!(f, "{}", s),
    }
  }
}

impl NativeEventAction {
  /// Describe a normal lifecycle notification in operator-facing output.
  pub fn lifecycle_note(&self, actor: &EventActor) -> String {
    let phase = match self {
      Self::Create => "created",
      Self::Starting => "start requested",
      Self::Start => "started",
      Self::Updating => "update requested",
      Self::Update => "updated",
      Self::Destroying => "deletion requested",
      Self::Destroy => "deleted",
      Self::Stopping => "stop requested",
      Self::Stop => "stopped",
      Self::Restart => "restarted",
      Self::Healthy => "is healthy",
      Self::Unhealthy => "is unhealthy",
      Self::Finish => "finished",
      Self::Fail => "failed",
      Self::Die => "exited",
      Self::Downloading => "download in progress",
      Self::Download => "downloaded",
      Self::Other(action) => action,
    };
    format!("{actor} {phase}")
  }
}

/// Kind of event (Error, Normal, Warning), new types could be added in the future.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum EventKind {
  Error,
  Normal,
  Warning,
}

impl FromStr for EventKind {
  type Err = std::io::Error;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "error" => Ok(EventKind::Error),
      "normal" => Ok(EventKind::Normal),
      "warning" => Ok(EventKind::Warning),
      _ => Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("invalid event kind: {}", s),
      )),
    }
  }
}

impl std::fmt::Display for EventKind {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      EventKind::Error => write!(f, "error"),
      EventKind::Normal => write!(f, "normal"),
      EventKind::Warning => write!(f, "warning"),
    }
  }
}

/// Actor is the actor that triggered the event
#[derive(Clone, Debug)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct EventActor {
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub key: Option<String>,
  pub kind: EventActorKind,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  #[cfg_attr(feature = "utoipa", schema(value_type = HashMap<String, Any>))]
  pub attributes: Option<serde_json::Value>,
}

impl std::fmt::Display for EventActor {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self.kind {
      EventActorKind::Vm => f.write_str("VM")?,
      _ => write!(f, "{}", self.kind)?,
    }
    if let Some(key) = &self.key {
      write!(f, " {key}")?;
    }
    Ok(())
  }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct EventPartial {
  /// Reporting Node is the name of the node where the Event was generated.
  pub reporting_node: String,
  /// Reporting Controller is the name of the controller that emitted this Event.
  /// e.g. `nanocl.io/core`. This field cannot be empty for new Events.
  pub reporting_controller: String,
  /// Kind of this event (Error, Normal, Warning), new types could be added in the future.
  /// It is machine-readable. This field cannot be empty for new Events.
  pub kind: EventKind,
  /// Action is what action was taken/failed regarding to the regarding actor.
  /// It is machine-readable.
  /// This field cannot be empty for new Events and it can have at most 128 characters.
  pub action: String,
  /// Stable reason for the action, used by consumers (e.g. `state_sync`).
  /// This field cannot be empty for new Events and it can have at most 128 characters.
  pub reason: String,
  /// Human-readable description of the status of this operation
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub note: Option<String>,
  /// Actor contains the object this Event is about.
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub actor: Option<EventActor>,
  /// Optional secondary actor for more complex actions.
  /// E.g. when regarding actor triggers a creation or deletion of related actor.
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub related: Option<EventActor>,
  /// Event-specific details. Operation notifications may include `Operation`
  /// and `SpecKey`. Process health updates may include `HealthStatus`
  /// (`starting`, `healthy`, or `unhealthy`). Job and VM exit events may
  /// include `ContainerId`, `ExitCode`, and `OOMKilled` when confirmed.
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub metadata: Option<serde_json::Value>,
}

/// Event is a generic event type that is used to notify state changes
#[derive(Clone, Debug)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct Event {
  /// Unique identifier of this event.
  pub key: uuid::Uuid,
  /// When the event was created.
  pub created_at: chrono::DateTime<chrono::Utc>,
  /// When the event expires.
  pub expires_at: chrono::DateTime<chrono::Utc>,
  /// Reporting Node is the name of the node where the Event was generated.
  pub reporting_node: String,
  /// Reporting Controller is the name of the controller that emitted this Event.
  /// e.g. `nanocl.io/core`. This field cannot be empty for new Events.
  pub reporting_controller: String,
  /// Kind of this event (Error, Normal, Warning), new types could be added in the future.
  /// It is machine-readable. This field cannot be empty for new Events.
  pub kind: EventKind,
  /// Action is what action was taken/failed regarding to the regarding actor.
  /// It is machine-readable.
  /// This field cannot be empty for new Events and it can have at most 128 characters.
  pub action: String,
  /// Stable reason for the action, used by consumers (e.g. `state_sync`).
  /// This field cannot be empty for new Events and it can have at most 128 characters.
  pub reason: String,
  /// Human-readable description of the status of this operation
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub note: Option<String>,
  /// Actor contains the object this Event is about.
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub actor: Option<EventActor>,
  /// Optional secondary actor for more complex actions.
  /// E.g. when regarding actor triggers a creation or deletion of related actor.
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub related: Option<EventActor>,
  /// Event-specific details. Operation notifications may include `Operation`
  /// and `SpecKey`. Process health updates may include `HealthStatus`
  /// (`starting`, `healthy`, or `unhealthy`). Job and VM exit events may
  /// include `ContainerId`, `ExitCode`, and `OOMKilled` when confirmed.
  #[cfg_attr(feature = "utoipa", schema(value_type = HashMap<String, Any>))]
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub metadata: Option<serde_json::Value>,
}

impl EventPartial {
  /// Notify controllers that local process observations are ready to re-read.
  pub fn process_inventory_sync(node: String, controller: String) -> Self {
    Self {
      reporting_node: node,
      reporting_controller: controller,
      kind: EventKind::Normal,
      action: NativeEventAction::Update.to_string(),
      reason: "state_sync".into(),
      note: Some("Local process inventory scan completed".into()),
      actor: Some(EventActor {
        key: None,
        kind: EventActorKind::Process,
        attributes: None,
      }),
      related: None,
      metadata: None,
    }
  }
}

impl Event {
  /// Recognize a notification that local process observations are ready to re-read.
  pub fn is_process_inventory_sync(&self) -> bool {
    self.kind == EventKind::Normal
      && self.action == "update"
      && self.reason == "state_sync"
      && self.actor.as_ref().is_some_and(|actor| {
        actor.kind == EventActorKind::Process && actor.key.is_none()
      })
  }
}

/// A watch ends after every supplied condition has matched a delivered event.
/// Kind and action each match any value in their list. Omitted actor and
/// related fields impose no restriction.
#[derive(Default, Clone, Debug)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "PascalCase"))]
pub struct EventCondition {
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub actor_key: Option<String>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub actor_kind: Option<EventActorKind>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub related_key: Option<String>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  pub related_kind: Option<EventActorKind>,
  pub kind: Vec<EventKind>,
  pub action: Vec<NativeEventAction>,
}

impl std::cmp::PartialEq<Event> for EventCondition {
  fn eq(&self, other: &Event) -> bool {
    fn matches_actor(
      actor: Option<&EventActor>,
      key: Option<&str>,
      kind: Option<&EventActorKind>,
    ) -> bool {
      let actual_key = actor.and_then(|actor| actor.key.as_deref());
      let actual_kind = actor.map(|actor| &actor.kind);
      key.is_none_or(|key| Some(key) == actual_key)
        && kind.is_none_or(|kind| Some(kind) == actual_kind)
    }
    self.kind.contains(&other.kind)
      && matches_actor(
        other.actor.as_ref(),
        self.actor_key.as_deref(),
        self.actor_kind.as_ref(),
      )
      && matches_actor(
        other.related.as_ref(),
        self.related_key.as_deref(),
        self.related_kind.as_ref(),
      )
      && NativeEventAction::from_str(&other.action)
        .is_ok_and(|action| self.action.contains(&action))
  }
}

#[cfg(test)]
mod event_condition_tests {
  use super::*;

  #[test]
  fn matches_optional_actor_and_related_fields_independently() {
    let mut event = Event {
      key: uuid::Uuid::nil(),
      created_at: Default::default(),
      expires_at: Default::default(),
      reporting_node: "test".into(),
      reporting_controller: "nanocl.io/core".into(),
      kind: EventKind::Normal,
      action: "start".into(),
      reason: "state_sync".into(),
      note: None,
      actor: None,
      related: None,
      metadata: None,
    };
    let mut condition = EventCondition {
      kind: vec![EventKind::Normal],
      action: vec![NativeEventAction::Start],
      ..Default::default()
    };
    assert_eq!(condition, event);
    condition.related_key = Some("global.app".into());
    assert_ne!(condition, event);
    event.related = Some(EventActor {
      key: Some("global.app".into()),
      kind: EventActorKind::Cargo,
      attributes: None,
    });
    assert_eq!(condition, event);
    condition.related_kind = Some(EventActorKind::Job);
    assert_ne!(condition, event);
    condition.related_kind = Some(EventActorKind::Cargo);
    condition.actor_key = Some("web".into());
    assert_ne!(condition, event);
    event.actor = Some(EventActor {
      key: Some("web".into()),
      kind: EventActorKind::Process,
      attributes: None,
    });
    assert_eq!(condition, event);
    condition.actor_kind = Some(EventActorKind::Vm);
    assert_ne!(condition, event);
    condition.actor_kind = Some(EventActorKind::Process);
    condition.kind.clear();
    assert_ne!(condition, event);
    condition.kind.push(EventKind::Normal);
    condition.action.clear();
    assert_ne!(condition, event);
  }
}
