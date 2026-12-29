use clap::Parser;
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::resize::{ContainerLimits, ContainerResizeOptions};

fn cpu_nanos(value: &str) -> Result<i64, String> {
  let (whole, digits) = value.split_once('.').unwrap_or((value, ""));
  if whole.is_empty()
    || digits.len() > 9
    || !whole
      .bytes()
      .chain(digits.bytes())
      .all(|b| b.is_ascii_digit())
  {
    return Err(
      "Specify a positive CPU count with at most nine decimal places".into(),
    );
  }
  format!("{whole}{digits:0<9}")
    .parse::<i64>()
    .ok()
    .filter(|v| *v > 0)
    .ok_or_else(|| {
      "CPU count must be positive and representable in NanoCpus".into()
    })
}

fn mib(value: &str) -> Result<i64, String> {
  value
    .parse::<i64>()
    .ok()
    .filter(|v| *v > 0)
    .and_then(|v| v.checked_mul(1024 * 1024))
    .ok_or_else(|| "Specify a positive size in MiB".into())
}

fn swap(value: &str) -> Result<i64, String> {
  if value == "-1" { Ok(-1) } else { mib(value) }
}

#[derive(Clone, Parser)]
#[clap(group(clap::ArgGroup::new("limits").required(true).multiple(true).args(["cpu", "memory", "cpu_shares", "cpuset_cpus", "pids_limit", "memory_swap"])))]
pub struct ContainerResizeOpts {
  /// Canonical Cargo key or Job name
  pub key: String,
  /// CPU quota in cores (minimum 0.01, e.g. 0.5)
  #[clap(long, alias = "cpus", value_parser = cpu_nanos)]
  pub cpu: Option<i64>,
  /// RAM limit in MiB. Lowering it can kill processes
  #[clap(long, value_parser = mib)]
  pub memory: Option<i64>,
  /// Relative CPU weight (2 to 262144)
  #[clap(long, value_parser = clap::value_parser!(i64).range(2..=262144))]
  pub cpu_shares: Option<i64>,
  /// Allowed CPU list, e.g. 0,2-3
  #[clap(long)]
  pub cpuset_cpus: Option<String>,
  /// Maximum number of tasks, or -1 for unlimited
  #[clap(long, allow_negative_numbers = true)]
  pub pids_limit: Option<i64>,
  /// Combined RAM and swap in MiB. Switch to unlimited (-1) only before start
  #[clap(long, alias = "swap", allow_negative_numbers = true, value_parser = swap)]
  pub memory_swap: Option<i64>,
}

impl ContainerResizeOpts {
  pub fn request(
    &self,
    spec: uuid::Uuid,
    run: Option<uuid::Uuid>,
    count: usize,
    index: Option<usize>,
  ) -> IoResult<ContainerResizeOptions> {
    let index = index
      .or_else(|| (count == 1).then_some(0))
      .filter(|&i| i < count)
      .ok_or_else(|| {
        IoError::invalid_input(
          "Container resize",
          "Select an existing Cargo --container name or zero-based Job --step",
        )
      })?;
    let mut containers = vec![ContainerLimits::default(); count];
    containers[index] = ContainerLimits {
      nano_cpus: self.cpu,
      memory: self.memory,
      cpu_shares: self.cpu_shares,
      cpuset_cpus: self.cpuset_cpus.clone(),
      pids_limit: self.pids_limit,
      memory_swap: self.memory_swap,
    };
    let options = ContainerResizeOptions {
      expected_spec_key: spec,
      expected_run_key: run,
      containers,
      verify_only: false,
    };
    options
      .validate()
      .map_err(|e| IoError::invalid_input("Container resize", &e))?;
    Ok(options)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{CargoArg, CargoCommand, JobArg, JobCommand};

  #[test]
  fn container_resize_cli_units_and_selection() {
    assert!(
      CargoArg::try_parse_from(["cargo", "resize", "global.web"]).is_err()
    );
    let args = CargoArg::try_parse_from([
      "cargo",
      "resize",
      "global.web",
      "--container",
      "api",
      "--cpu",
      "1.25",
      "--memory",
      "64",
      "--cpu-shares",
      "1024",
      "--cpuset-cpus",
      "0,2-3",
      "--pids-limit",
      "-1",
      "--memory-swap",
      "96",
    ])
    .unwrap();
    let CargoCommand::Resize { options, container } = args.command else {
      panic!()
    };
    assert_eq!(container.as_deref(), Some("api"));
    let key = uuid::Uuid::from_u128(42);
    assert!(options.request(key, None, 2, None).is_err());
    let request = options.request(key, None, 2, Some(1)).unwrap();
    let [skipped, api] = request.containers.as_slice() else {
      panic!("expected two patches")
    };
    assert!(skipped.is_empty());
    assert_eq!(
      *api,
      ContainerLimits {
        nano_cpus: Some(1_250_000_000),
        memory: Some(64 << 20),
        cpu_shares: Some(1024),
        cpuset_cpus: Some("0,2-3".into()),
        pids_limit: Some(-1),
        memory_swap: Some(96 << 20)
      }
    );
    let args = JobArg::try_parse_from([
      "job",
      "resize",
      "backup",
      "--step",
      "0",
      "--memory-swap",
      "-1",
    ])
    .unwrap();
    let JobCommand::Resize { options, step } = args.command else {
      panic!()
    };
    let run = Some(uuid::Uuid::from_u128(55));
    let request = options.request(key, run, 2, step).unwrap();
    assert_eq!(request.expected_run_key, run);
    let [target, skipped] = request.containers.as_slice() else {
      panic!("expected two steps")
    };
    assert_eq!(target.memory_swap, Some(-1));
    assert!(skipped.is_empty());
    assert!(options.request(key, run, 1, Some(1)).is_err());
    for bad in ["0", "-1", "1.0000000001", "NaN", "9223372037"] {
      assert!(cpu_nanos(bad).is_err());
    }
    assert!(mib("18446744073709551615").is_err());
  }
}
