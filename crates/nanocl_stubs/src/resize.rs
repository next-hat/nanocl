//! Resource-only changes to existing Docker workloads.
use crate::cargo_spec::{Config, HostConfig};

/// Sparse HostConfig patch. Memory and total memory plus swap are in bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
  feature = "serde",
  serde(deny_unknown_fields, rename_all = "PascalCase")
)]
pub struct ContainerLimits {
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// CPU quota in billionths of one core. Incompatible with CpuPeriod or CpuQuota.
  pub nano_cpus: Option<i64>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// RAM limit in bytes, at least 6 MiB. Lowering it can kill processes.
  pub memory: Option<i64>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// Relative CPU weight, 2 through 262144.
  pub cpu_shares: Option<i64>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// Comma-separated CPU IDs or ranges available on this host.
  pub cpuset_cpus: Option<String>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// Maximum number of tasks, or -1 for unlimited.
  pub pids_limit: Option<i64>,
  #[cfg_attr(
    feature = "serde",
    serde(skip_serializing_if = "Option::is_none")
  )]
  /// Combined RAM and swap in bytes. Switch to unlimited (-1) only before start.
  pub memory_swap: Option<i64>,
}

impl ContainerLimits {
  pub fn from_config(config: &Config) -> Self {
    config
      .host_config
      .as_ref()
      .map(Self::from)
      .unwrap_or_default()
  }

  pub fn is_empty(&self) -> bool {
    self == &Self::default()
  }

  /// Require confirmation for each requested field, ignoring unselected fields.
  pub fn matches(&self, observed: &Self) -> bool {
    (self.nano_cpus.is_none() || self.nano_cpus == observed.nano_cpus)
      && (self.memory.is_none() || self.memory == observed.memory)
      && (self.cpu_shares.is_none() || self.cpu_shares == observed.cpu_shares)
      && (self.cpuset_cpus.is_none()
        || self.cpuset_cpus == observed.cpuset_cpus)
      && (self.pids_limit.is_none() || self.pids_limit == observed.pids_limit)
      && (self.memory_swap.is_none()
        || self.memory_swap == observed.memory_swap)
  }

  /// Apply only selected limits, preserving every other Docker setting.
  pub fn apply(&self, config: &mut Config) {
    if self.is_empty() {
      return;
    }
    let host = config.host_config.get_or_insert_default();
    if let Some(value) = self.nano_cpus {
      host.nano_cpus = Some(value);
    }
    if let Some(value) = self.memory {
      host.memory = Some(value);
    }
    if let Some(value) = self.cpu_shares {
      host.cpu_shares = Some(value);
    }
    if let Some(value) = &self.cpuset_cpus {
      host.cpuset_cpus = Some(value.clone());
    }
    if let Some(value) = self.pids_limit {
      host.pids_limit = Some(value);
    }
    if let Some(value) = self.memory_swap {
      host.memory_swap = Some(value);
    }
  }

  pub fn validate(&self) -> Result<(), String> {
    // Docker uses a 100 ms period and Linux requires at least 1 ms quota.
    if self.nano_cpus.is_some_and(|v| v < 10_000_000) {
      return Err("NanoCpus must be at least 10000000 (0.01 CPU)".into());
    }
    if self.memory.is_some_and(|v| v < 6 * 1024 * 1024) {
      return Err("Memory must be at least 6 MiB".into());
    }
    if self.cpu_shares.is_some_and(|v| !(2..=262144).contains(&v)) {
      return Err("CpuShares must be between 2 and 262144".into());
    }
    if self.cpuset_cpus.as_deref().is_some_and(|set| {
      !set.split(',').all(|part| {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let cpu = |s: &str| {
          s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u32>().ok())
            .flatten()
        };
        matches!((cpu(start),cpu(end)), (Some(a), Some(b)) if a <= b)
      })
    }) {
      return Err(
        "CpusetCpus must be a comma-separated CPU list, e.g. 0,2-3".into(),
      );
    }
    if self.pids_limit.is_some_and(|v| v != -1 && v <= 0) {
      return Err("PidsLimit must be positive or -1".into());
    }
    if let Some(total) = self.memory_swap
      && total != -1
      && (total <= 0 || self.memory.is_some_and(|ram| total < ram))
    {
      return Err(
        "MemorySwap must be -1 or a positive total at least as large as Memory"
          .into(),
      );
    }
    Ok(())
  }

  /// Validate a complete declaration after merging any sparse resize patch.
  pub fn validate_config(config: &Config) -> Result<(), String> {
    let Some(host) = config.host_config.as_ref() else {
      return Ok(());
    };
    let limits = Self::from(host);
    limits.validate()?;
    if limits.nano_cpus.is_some()
      && (host.cpu_quota.unwrap_or_default() != 0
        || host.cpu_period.unwrap_or_default() != 0)
    {
      return Err("NanoCpus conflicts with CpuPeriod or CpuQuota".into());
    }
    if let Some(memory) = limits.memory {
      if host.memory_reservation.is_some_and(|v| v > memory) {
        return Err("Memory cannot be below MemoryReservation".into());
      }
      if limits.memory_swap.is_none() && memory.checked_mul(2).is_none() {
        return Err("Default MemorySwap overflows".into());
      }
    } else if limits.memory_swap.is_some_and(|total| total > 0) {
      return Err("A finite MemorySwap requires a Memory limit".into());
    }
    Ok(())
  }
}

impl From<&HostConfig> for ContainerLimits {
  fn from(host: &HostConfig) -> Self {
    // Docker inspection and exported Statefiles can spell an unset limit
    // as zero or the empty CPU list. These values cannot clear a live limit.
    Self {
      nano_cpus: host.nano_cpus.filter(|v| *v != 0),
      memory: host.memory.filter(|v| *v != 0),
      cpu_shares: host.cpu_shares.filter(|v| *v != 0),
      cpuset_cpus: host.cpuset_cpus.clone().filter(|v| !v.is_empty()),
      pids_limit: host.pids_limit.filter(|v| *v != 0),
      memory_swap: host.memory_swap.filter(|v| *v != 0),
    }
  }
}

/// Cargo patches follow Containers then InitContainers in declaration order.
/// Job patches follow step order. An empty object skips that position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
  feature = "serde",
  serde(deny_unknown_fields, rename_all = "PascalCase")
)]
pub struct ContainerResizeOptions {
  /// The revision returned by the last inspection.
  pub expected_spec_key: uuid::Uuid,
  /// Exact current Job run, including a terminal one. Omit for Cargo or no run.
  pub expected_run_key: Option<uuid::Uuid>,
  pub containers: Vec<ContainerLimits>,
  /// Check the authored limits against Docker without changing anything.
  #[cfg_attr(feature = "serde", serde(default))]
  pub verify_only: bool,
}

impl ContainerResizeOptions {
  pub fn validate(&self) -> Result<(), String> {
    if self.containers.iter().all(ContainerLimits::is_empty) {
      return Err("Specify at least one container limit".into());
    }
    for limits in &self.containers {
      limits.validate()?;
    }
    Ok(())
  }
}

/// Saved resource declarations and number of live containers verified.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
  feature = "serde",
  serde(deny_unknown_fields, rename_all = "PascalCase")
)]
pub struct ContainerResizeResult {
  pub spec_key: uuid::Uuid,
  pub containers: Vec<ContainerLimits>,
  pub live_containers: usize,
}

#[cfg(all(test, feature = "serde"))]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn container_resize_wire_contract_and_boundaries() {
    let patch = json!({"NanoCpus":1250000000,"Memory":67108864,"CpuShares":512,"CpusetCpus":"0-1,4","PidsLimit":-1,"MemorySwap":-1});
    let limits: ContainerLimits =
      serde_json::from_value(patch.clone()).unwrap();
    limits.validate().unwrap();
    let mut config = Config::default();
    limits.apply(&mut config);
    assert_eq!(serde_json::to_value(&limits).unwrap(), patch);
    assert_eq!(ContainerLimits::from_config(&config), limits);
    for bad in [
      json!({"NanoCpus":0}),
      json!({"NanoCpus":9999999}),
      json!({"Memory":-1}),
      json!({"CpuShares":1}),
      json!({"CpusetCpus":"2-0"}),
      json!({"CpusetCpus":"2,,4"}),
      json!({"CpusetCpus":""}),
      json!({"CpusetCpus":"0-a"}),
      json!({"PidsLimit":0}),
      json!({"PidsLimit":-2}),
      json!({"MemorySwap":-2}),
      json!({"Memory":67108864,"MemorySwap":33554432}),
    ] {
      assert!(
        serde_json::from_value::<ContainerLimits>(bad)
          .unwrap()
          .validate()
          .is_err()
      );
    }
    assert!(
      serde_json::from_value::<ContainerLimits>(json!({"Privileged":true}))
        .is_err()
    );
    assert!(
      serde_json::from_value::<ContainerResizeOptions>(
        json!({"Containers":[patch]})
      )
      .is_err()
    );
    assert!(ContainerResizeOptions::default().validate().is_err());
    let defaults = HostConfig {
      memory: Some(0),
      memory_swap: Some(0),
      nano_cpus: Some(0),
      cpu_shares: Some(0),
      cpuset_cpus: Some(String::new()),
      pids_limit: Some(0),
      ..Default::default()
    };
    assert!(ContainerLimits::from(&defaults).is_empty());
  }
}
