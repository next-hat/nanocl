use std::time::Duration;

use ntex::rt;
use sysinfo::{
  DiskKind, DiskRefreshKind, Disks, MINIMUM_CPU_UPDATE_INTERVAL, Networks,
  System,
};
use tokio::time::{self, MissedTickBehavior};

use nanocl_error::io::{IoError, IoResult};

use crate::{
  models::{
    CpuMetric, DiskMetric, DiskMetricKind, MemoryMetric, MetricDb,
    MetricNodePartial, NetworkMetric, NodeMetrics, SystemState,
  },
  repositories::generic::*,
};

fn collect<'a>(
  system: &'a System,
  disks: &'a Disks,
  networks: &'a Networks,
) -> NodeMetrics<'a> {
  NodeMetrics {
    cpus: system
      .cpus()
      .iter()
      .map(|cpu| CpuMetric {
        name: cpu.name(),
        vendor_id: cpu.vendor_id(),
        brand: cpu.brand(),
        frequency: cpu.frequency(),
        usage: cpu.cpu_usage(),
      })
      .collect(),
    memory: MemoryMetric {
      total: system.total_memory(),
      free: system.free_memory(),
      used: system.used_memory(),
      swap_total: system.total_swap(),
      swap_free: system.free_swap(),
      swap_used: system.used_swap(),
    },
    disks: disks
      .iter()
      .map(|disk| DiskMetric {
        kind: match disk.kind() {
          DiskKind::HDD => DiskMetricKind::Hdd,
          DiskKind::SSD => DiskMetricKind::Ssd,
          DiskKind::Unknown(value) => DiskMetricKind::Unknown(value),
        },
        device_name: disk.name().to_str().unwrap_or_default(),
        file_system: disk.file_system().to_str().unwrap_or_default(),
        mount_point: disk.mount_point().display().to_string(),
        total_space: disk.total_space(),
        available_space: disk.available_space(),
        is_removable: disk.is_removable(),
      })
      .collect(),
    networks: networks
      .iter()
      .map(|(name, net)| NetworkMetric {
        name,
        mac_addr: net.mac_address().to_string(),
        received: net.received(),
        transmitted: net.transmitted(),
        packets_received: net.packets_received(),
        packets_transmitted: net.packets_transmitted(),
        error_received: net.errors_on_received(),
        error_transmitted: net.errors_on_transmitted(),
      })
      .collect(),
  }
}

fn node_metric(
  node: &str,
  sample: &NodeMetrics<'_>,
) -> IoResult<MetricNodePartial> {
  // An incomplete sample must not replace the last usable capacity reading.
  if sample.cpus.is_empty() || sample.memory.total == 0 {
    return Err(IoError::invalid_data(
      "metrics",
      "Missing CPU or memory data",
    ));
  }
  let cpu = sample.cpus.iter().map(|cpu| cpu.usage).sum::<f32>()
    / sample.cpus.len() as f32;
  let memory = sample.memory.used as f32 / sample.memory.total as f32 * 100.0;
  Ok(MetricNodePartial {
    node_name: node.to_owned(),
    kind: "nanocl.io/metrs".to_owned(),
    data: serde_json::to_value(sample)?,
    note: Some(format!(
      "CPU {:02}% | MEMORY {:02}%",
      cpu as u32, memory as u32
    )),
  })
}

/// Keep synchronous system reads off the HTTP workers.
pub fn spawn(state: &SystemState) {
  let node = state.inner.config.hostname.clone();
  let pool = state.inner.pool.clone();
  rt::Arbiter::new().handle().spawn(async move {
    // CPU usage and network counters are deltas between successive refreshes.
    let mut system = System::new();
    system.refresh_cpu_usage();
    let mut networks = Networks::new_with_refreshed_list();
    let mut disks = Disks::new();
    let mut timer = time::interval_at(
      time::Instant::now() + MINIMUM_CPU_UPDATE_INTERVAL,
      Duration::from_secs(10),
    );
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
      timer.tick().await;
      system.refresh_cpu_all();
      system.refresh_memory();
      networks.refresh(true);
      disks.refresh_specifics(
        true,
        DiskRefreshKind::nothing().with_kind().with_storage(),
      );
      let sample = collect(&system, &disks, &networks);
      match node_metric(&node, &sample) {
        Ok(metric) => {
          if let Err(err) = MetricDb::create_from(&metric, &pool).await {
            log::warn!("Unable to persist node metrics: {err}");
          }
        }
        Err(err) => log::warn!("Unable to collect node metrics: {err}"),
      }
    }
  });
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn sample() -> NodeMetrics<'static> {
    NodeMetrics {
      cpus: [("cpu0", 3.5), ("cpu1", 10.0)]
        .into_iter()
        .map(|(name, usage)| CpuMetric {
          name,
          vendor_id: "vendor",
          brand: "brand",
          frequency: 2400,
          usage,
        })
        .collect(),
      memory: MemoryMetric {
        total: 1024,
        free: 640,
        used: 256,
        swap_total: 128,
        swap_free: 96,
        swap_used: 32,
      },
      disks: vec![DiskMetric {
        kind: DiskMetricKind::Unknown(-1),
        device_name: "/dev/vda",
        file_system: "ext4",
        mount_point: "/".into(),
        total_space: 8_000_000_000,
        available_space: 5_000_000_000,
        is_removable: false,
      }],
      networks: vec![NetworkMetric {
        name: "eth0",
        mac_addr: "02:00:00:00:00:01".into(),
        received: 1234,
        transmitted: 4321,
        packets_received: 56,
        packets_transmitted: 78,
        error_received: 1,
        error_transmitted: 2,
      }],
    }
  }

  #[test]
  fn preserves_node_metric_payload_and_summary() {
    let metric = node_metric("node-a", &sample()).unwrap();
    assert_eq!(metric.node_name, "node-a");
    assert_eq!(metric.kind, "nanocl.io/metrs");
    assert_eq!(metric.note.as_deref(), Some("CPU 06% | MEMORY 25%"));
    assert_eq!(
      metric.data,
      json!({
        "Cpus": [
          {"Name":"cpu0", "VendorId":"vendor", "Brand":"brand", "Frequency":2400, "Usage":3.5},
          {"Name":"cpu1", "VendorId":"vendor", "Brand":"brand", "Frequency":2400, "Usage":10.0}
        ],
        "Memory": {
          "Total":1024, "Free":640, "Used":256,
          "SwapTotal":128, "SwapFree":96, "SwapUsed":32
        },
        "Disks": [{
          "Kind":{"UNKNOWN":-1}, "DeviceName":"/dev/vda", "FileSystem":"ext4",
          "MountPoint":"/", "TotalSpace":8_000_000_000_u64,
          "AvailableSpace":5_000_000_000_u64, "IsRemovable":false
        }],
        "Networks": [{
          "Name":"eth0", "MacAddr":"02:00:00:00:00:01",
          "Received":1234, "Transmitted":4321,
          "PacketsReceived":56, "PacketsTransmitted":78,
          "ErrorReceived":1, "ErrorTransmitted":2
        }]
      })
    );
    assert_eq!(json!(DiskMetricKind::Hdd), "HDD");
    assert_eq!(json!(DiskMetricKind::Ssd), "SSD");
  }

  #[test]
  fn rejects_missing_capacity_data() {
    let mut no_cpu = sample();
    no_cpu.cpus.clear();
    assert!(node_metric("node-a", &no_cpu).is_err());
    let mut no_memory = sample();
    no_memory.memory.total = 0;
    assert!(node_metric("node-a", &no_memory).is_err());
  }
}
