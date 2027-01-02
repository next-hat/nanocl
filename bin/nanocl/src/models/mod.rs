use clap::{Parser, Subcommand, ValueEnum};
use nanocl_stubs::process::ProcessLogQuery;
use serde::{Deserialize, Serialize};

mod backup;
mod cargo;
mod completion;
mod context;
mod event;
mod generic;
mod history;
mod install;
mod job;
mod metric;
mod namespace;
mod node;
mod process;
mod resize;
mod resource;
mod secret;
mod state;
mod state_diff;
mod state_output;
mod state_receipt;
mod state_status;
mod state_summary;
mod stats;
mod uninstall;
mod version;
mod vm;

pub use backup::*;
pub use cargo::*;
pub use completion::*;
pub use context::*;
pub use event::*;
pub use generic::*;
pub use history::*;
pub use install::*;
pub use job::*;
pub use metric::*;
pub use namespace::*;
pub use node::*;
pub use process::*;
pub use resize::*;
pub use resource::*;
pub use secret::*;
pub use state::*;
pub use state_diff::*;
pub use state_output::*;
pub use state_receipt::*;
pub use state_status::*;
pub use state_summary::*;
pub use stats::*;
pub use uninstall::*;
pub use vm::*;

const LONG_ABOUT: &str = r#"Nanocl is a modern, self-sufficient orchestrator for containers and virtual machines.
It delivers a clean dev→prod workflow with declarative Statefiles (YAML/TOML/JSON) and opinionated, predictable defaults.
Built in Rust for performance and safety, it keeps operational overhead low while remaining powerful and extensible.
Manage cargoes, resources, jobs, and VMs with dynamic routing, DNS, and end-to-end TLS.
Start local on a single node and scale out when ready — simple to learn, production-grade by design."#;

/// Cli available options and commands
#[derive(Parser)]
#[clap(
  name = "nanocl",
  version,
  about,
  long_about = LONG_ABOUT,
  after_help = "Generate shell completion setup: COMPLETE=<shell> nanocl\nSee doc/shell-completion.md for installation instructions."
)]
pub struct Cli {
  /// Nanocld host default: unix://run/nanocl/nanocl.sock
  #[clap(long, short = 'H')]
  pub host: Option<String>,
  /// Commands
  #[clap(subcommand)]
  pub command: Command,
}

/// `nanocl logs` available options
#[derive(Clone, Parser)]
pub struct LogsOpts {
  /// Name(s) of processes to show logs
  pub names: Vec<String>,
  /// Only include logs since unix timestamp
  #[clap(short = 's', value_parser = parse_log_time, allow_negative_numbers = true)]
  pub since: Option<chrono::DateTime<chrono::Utc>>,
  /// Only include logs until unix timestamp
  #[clap(short = 'u', value_parser = parse_log_time, allow_negative_numbers = true)]
  pub until: Option<chrono::DateTime<chrono::Utc>>,
  /// If integer only return last n logs, if "all" returns all logs
  #[clap(short = 't')]
  pub tail: Option<String>,
  /// Bool, if set include timestamp to ever log line
  #[clap(long = "timestamps")]
  pub timestamps: bool,
  /// Bool, if set open the log as stream
  #[clap(short = 'f')]
  pub follow: bool,
}

impl From<LogsOpts> for ProcessLogQuery {
  fn from(opts: LogsOpts) -> Self {
    Self {
      since: opts.since,
      until: opts.until,
      tail: opts.tail,
      timestamps: Some(opts.timestamps),
      follow: Some(opts.follow),
      stderr: Some(true),
      stdout: Some(true),
    }
  }
}

/// Nanocl available commands
#[derive(Subcommand)]
pub enum Command {
  /// Manage namespaces
  Namespace(NamespaceArg),
  /// Manage secrets
  Secret(SecretArg),
  /// Manage jobs
  Job(JobArg),
  /// Manage cargoes
  Cargo(CargoArg),
  /// Manage virtual machines
  Vm(VmArg),
  /// Manage resources
  Resource(ResourceArg),
  /// Manage metrics
  Metric(MetricArg),
  /// Manage contexts
  Context(ContextArg),
  /// Manage nodes (experimental)
  Node(NodeArg),
  /// Preview, apply, monitor or remove a Statefile
  State(StateArg),
  /// Show or watch events
  Event(EventArg),
  /// Show processes
  Ps(GenericListOpts<ProcessFilter>),
  /// Get logs of a process
  Logs(LogsOpts),
  /// Inspect a process
  Inspect(GenericInspectOpts),
  /// Execute a command in a process
  Exec(ExecOpts),
  /// Send a signal to a process
  Kill(KillOpts),
  /// Show nanocl host information
  Info,
  /// Show nanocl version information
  Version,
  /// Install components
  ///
  /// Run nanocl install on the Docker host. Docker starts nanocld and, on
  /// Docker Desktop, ncvpnkit. The installer uses the local daemon socket
  /// independently of the selected CLI context. Remote Docker endpoints
  /// are unsupported, including with --minimal.
  ///
  /// The prompt preselects ncproxy and ncdns. Press Space to toggle a
  /// plugin and Enter to confirm. Without an interactive terminal or with
  /// --json, the recommended plugins are selected automatically. An explicit
  /// selection takes precedence.
  ///
  /// Run nanocl install --minimal for the core alone. Add the proxy with
  /// nanocl install --plugins ncproxy or both controllers with
  /// nanocl install --plugins ncproxy ncdns.
  ///
  /// The daemon manages each plugin as a Cargo in the system namespace.
  /// Repeating the command reuses the core containers and the state
  /// directory of the running daemon. Omitted plugins stay in place.
  ///
  /// From a source checkout, run nanocl install -t installer.yml --plugins
  /// ncproxy ncdns. To apply a plugin independently, run nanocl state apply
  /// -s bin/ncproxy/Statefile.yml -- --nightly. Omit --nightly for stable
  /// images and pass --docker_desktop after -- for Docker Desktop mounts.
  ///
  /// Progress includes image downloads, each Cargo and a final summary.
  /// Redirected progress goes to stderr.
  Install(InstallOpts),
  /// Uninstall components
  ///
  /// When the template includes system.ndaemon, remove the managed ncproxy
  /// and ncdns Cargoes through the daemon before removing the core. Other
  /// workloads, rules, volumes, images and state directories are preserved.
  ///
  /// If the daemon is unavailable, the core can be removed only when Docker
  /// confirms that no managed plugin containers remain. Otherwise restore
  /// the daemon and retry. For a stopped installation, nanocl install
  /// --minimal starts the core without changing the plugins.
  ///
  /// Missing containers are reported as unchanged. Redirected progress
  /// and the final summary go to stderr.
  Uninstall(UninstallOpts),
  /// Backup the current state
  Backup(BackupOpts),
  /// Stats of the process
  Stats(StatsOpts),
}

/// `nanocl` available display formats `yaml` by default
#[derive(Default, Clone, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "PascalCase")]
pub enum DisplayFormat {
  #[default]
  Yaml,
  Toml,
  Json,
}

impl std::fmt::Display for DisplayFormat {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let data = match self {
      Self::Yaml => "yaml",
      Self::Toml => "toml",
      Self::Json => "json",
    };
    write!(f, "{data}")
  }
}

impl std::str::FromStr for DisplayFormat {
  type Err = std::io::Error;

  fn from_str(s: &str) -> std::io::Result<Self> {
    match s {
      "yaml" | "yml" => Ok(DisplayFormat::Yaml),
      "toml" => Ok(DisplayFormat::Toml),
      "json" => Ok(DisplayFormat::Json),
      _ => Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("Invalid display format {s}"),
      )),
    }
  }
}
