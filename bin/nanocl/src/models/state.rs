use std::{
  fmt::{Display, Formatter},
  path::PathBuf,
};

use clap::{Parser, Subcommand};

use super::DisplayFormat;

/// How to apply a Statefile to an existing VM.
#[cfg_attr(
  feature = "man-pages",
  allow(dead_code, reason = "build.rs only needs the CLI definitions")
)]
#[derive(Debug, PartialEq)]
pub(crate) enum VmApplyAction {
  Unchanged,
  Verify(nanocl_stubs::vm::VmResizeOptions),
  Resize(nanocl_stubs::vm::VmResizeOptions),
  Replace,
}

/// `nanocl state apply` available options
#[derive(Parser, Clone)]
pub struct StateApplyOpts {
  /// Path or Url to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Follow logs of the deployed cargo
  #[clap(long, short = 'f')]
  pub follow: bool,
  /// Skip confirmation and show a concise Statefile summary
  #[clap(long = "yes", short = 'y')]
  pub skip_confirm: bool,
  /// Stream newline-delimited JSON to stdout (requires --yes)
  #[clap(long, requires = "skip_confirm", conflicts_with = "follow")]
  pub json: bool,
  /// Show full process, revision, and image identifiers in apply receipts
  #[clap(long, conflicts_with = "json")]
  pub wide: bool,
  /// Perform an apply even if state didn't changed
  #[clap(long, short = 'r')]
  pub reload: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
  /// Remove orphaned elements
  #[clap(long)]
  pub remove_orphans: bool,
}

/// In-memory declarations observed or previewed in Statefile apply order.
pub type StateDiffSnapshot =
  std::collections::BTreeMap<(String, String), Option<serde_json::Value>>;

/// `nanocl state diff` available options
#[derive(Parser)]
pub struct StateDiffOpts {
  /// Path or URL to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Output a single JSON document with secret values hidden
  #[clap(long)]
  pub json: bool,
  /// Show planned actions and counts instead of the full configuration diff
  #[clap(long, conflicts_with = "json")]
  pub summary: bool,
  /// Keep output open in a pager (interactive default for full diffs only)
  #[clap(long, conflicts_with_all = ["no_pager", "json"])]
  pub pager: bool,
  /// Print directly to the terminal without a pager
  #[clap(long)]
  pub no_pager: bool,
  /// Preview the orphan removals performed by apply --remove-orphans
  #[clap(long)]
  pub remove_orphans: bool,
  /// Preview an apply with --reload
  #[clap(long, short = 'r')]
  pub reload: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state status` available options
#[derive(Parser)]
pub struct StateStatusOpts {
  /// Path or URL to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Refresh status every two seconds until Ctrl-C
  #[clap(long)]
  pub watch: bool,
  /// Show the full status table with exact failure timestamps
  #[clap(long)]
  pub wide: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state stats` available options
#[derive(Parser)]
pub struct StateStatsOpts {
  /// Path or URL to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Disable streaming stats and print a single snapshot
  #[clap(long)]
  pub no_stream: bool,
  /// Include memory limits, network and block I/O, and PIDs
  #[clap(long)]
  pub wide: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state logs` available options
#[derive(Default, Parser)]
pub struct StateLogsOpts {
  /// Path or Url to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
  /// Only include logs since unix timestamp
  #[clap(long, value_parser = super::parse_log_time, allow_negative_numbers = true)]
  pub since: Option<chrono::DateTime<chrono::Utc>>,
  /// Only include logs until unix timestamp
  #[clap(short = 'u', value_parser = super::parse_log_time, allow_negative_numbers = true)]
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

/// `nanocl state render` available options
#[derive(Parser, Clone)]
pub struct StateRenderOpts {
  /// Path or Url to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Output path for the rendered statefile
  #[clap(long, short = 'o')]
  pub output: Option<String>,
  /// Skip the confirmation prompt
  #[clap(long = "yes", short = 'y')]
  pub skip_confirm: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state rm` available options
#[derive(Parser)]
pub struct StateRemoveOpts {
  /// Path or Url to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Skip the confirmation prompt
  #[clap(long = "yes", short = 'y')]
  pub skip_confirm: bool,
  /// Stream newline-delimited JSON to stdout (requires --yes)
  #[clap(long, requires = "skip_confirm")]
  pub json: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state start` available options
#[derive(Parser)]
pub struct StateStartOpts {
  /// Path or URL to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Skip the confirmation prompt
  #[clap(long = "yes", short = 'y')]
  pub skip_confirm: bool,
  /// Stream newline-delimited JSON to stdout (requires --yes)
  #[clap(long, requires = "skip_confirm")]
  pub json: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

/// `nanocl state stop` available options
#[derive(Parser)]
pub struct StateStopOpts {
  /// Path or URL to the Statefile
  #[clap(long, short = 's')]
  pub source: Option<String>,
  /// Skip the confirmation prompt
  #[clap(long = "yes", short = 'y')]
  pub skip_confirm: bool,
  /// Stream newline-delimited JSON to stdout (requires --yes)
  #[clap(long, requires = "skip_confirm")]
  pub json: bool,
  /// Additional arguments to pass to the file
  #[clap(last = true, raw = true)]
  pub args: Vec<String>,
}

#[derive(Parser)]
pub struct StateManOpts {
  /// Path or URL to the statefile
  #[clap(long, short = 's')]
  pub source: String,
}

/// `nanocl state` available commands
#[derive(Subcommand)]
pub enum StateCommand {
  /// Display documentation for a statefile
  Man(StateManOpts),
  /// Create or Update elements from a Statefile
  Apply(StateApplyOpts),
  /// Preview Statefile changes without modifying the daemon
  Diff(StateDiffOpts),
  /// Show running instances, health, and recent failures from a Statefile
  Status(StateStatusOpts),
  /// Show process resource usage from a Statefile
  Stats(StateStatsOpts),
  /// Start cargoes, VMs, and jobs from a Statefile
  Start(StateStartOpts),
  /// Stop cargoes, VMs, and jobs from a Statefile
  Stop(StateStopOpts),
  /// Render a Statefile with args to an output file
  Render(StateRenderOpts),
  /// Logs elements from a Statefile
  Logs(StateLogsOpts),
  /// Remove elements from a Statefile
  #[clap(alias("rm"))]
  Remove(StateRemoveOpts),
}

/// `nanocl state` available arguments
#[derive(Parser)]
pub struct StateArg {
  #[clap(subcommand)]
  pub command: StateCommand,
}

#[derive(Clone, Default, Debug)]
pub enum StateRoot {
  #[default]
  None,
  Url(String),
  File(PathBuf),
}

impl Display for StateRoot {
  fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
    match self {
      StateRoot::File(path) => {
        write!(f, "{}", path.as_os_str().to_str().expect("can't get root"))
      }
      StateRoot::Url(url) => write!(f, "{}", url),
      StateRoot::None => write!(f, ""),
    }
  }
}

/// Reference to a Statefile with his metadata once serialized
#[derive(Clone)]
pub struct StateRef<T>
where
  T: serde::Serialize + serde::de::DeserializeOwned,
{
  /// Raw data of the Statefile
  pub raw: String,
  /// Format of the Statefile
  pub format: DisplayFormat,
  /// Data of the Statefile (serialized)
  pub data: T,
  /// Include directory of the Statefile
  pub root: StateRoot,
  /// Path to the Statefile
  pub location: String,
}

#[cfg(test)]
mod tests {
  use crate::models::{Cli, Command, StateCommand};
  use clap::Parser;

  #[test]
  fn state_start_accepts_source_confirmation_and_template_arguments() {
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "start",
      "-ys",
      "deploy.yml",
      "--",
      "--name",
      "example",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Start(opts) = state.command else {
      panic!("expected start")
    };
    assert_eq!(opts.source.as_deref(), Some("deploy.yml"));
    assert!(opts.skip_confirm);
    assert!(!opts.json);
    assert_eq!(opts.args, ["--name", "example"]);

    let cli = Cli::try_parse_from(["nanocl", "state", "start"]).unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Start(opts) = state.command else {
      panic!("expected start")
    };
    assert!(opts.source.is_none());
    assert!(!opts.skip_confirm && !opts.json);
    assert!(opts.args.is_empty());
  }

  #[test]
  fn state_stop_accepts_source_confirmation_and_template_arguments() {
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "stop",
      "-ys",
      "deploy.yml",
      "--",
      "--name",
      "example",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Stop(opts) = state.command else {
      panic!("expected stop")
    };
    assert_eq!(opts.source.as_deref(), Some("deploy.yml"));
    assert!(opts.skip_confirm);
    assert!(!opts.json);
    assert_eq!(opts.args, ["--name", "example"]);

    let cli = Cli::try_parse_from(["nanocl", "state", "stop"]).unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Stop(opts) = state.command else {
      panic!("expected stop")
    };
    assert!(opts.source.is_none());
    assert!(!opts.skip_confirm && !opts.json);
    assert!(opts.args.is_empty());
  }

  #[test]
  fn state_stats_accepts_source_snapshot_and_template_arguments() {
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "stats",
      "-s",
      "deploy.yml",
      "--no-stream",
      "--",
      "--name",
      "example",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Stats(opts) = state.command else {
      panic!("expected stats")
    };
    assert_eq!(opts.source.as_deref(), Some("deploy.yml"));
    assert!(opts.no_stream);
    assert_eq!(opts.args, ["--name", "example"]);

    let cli = Cli::try_parse_from(["nanocl", "state", "stats"]).unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Stats(opts) = state.command else {
      panic!("expected stats")
    };
    assert!(opts.source.is_none());
    assert!(!opts.no_stream);
    assert!(opts.args.is_empty());
  }

  #[test]
  fn state_status_accepts_source_watch_and_template_arguments() {
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "status",
      "-s",
      "deploy.yml",
      "--watch",
      "--",
      "--name",
      "example",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Status(opts) = state.command else {
      panic!("expected status")
    };
    assert_eq!(opts.source.as_deref(), Some("deploy.yml"));
    assert!(opts.watch);
    assert_eq!(opts.args, ["--name", "example"]);

    let cli = Cli::try_parse_from(["nanocl", "state", "status"]).unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Status(opts) = state.command else {
      panic!("expected status")
    };
    assert!(opts.source.is_none());
    assert!(!opts.watch);
    assert!(opts.args.is_empty());
  }

  #[test]
  fn state_diff_accepts_json_and_apply_preview_flags_without_confirmation() {
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "diff",
      "--json",
      "--remove-orphans",
      "--reload",
      "-s",
      "deploy.yml",
      "--",
      "--image",
      "alpine:latest",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state")
    };
    let StateCommand::Diff(opts) = state.command else {
      panic!("expected diff")
    };
    assert!(opts.json && opts.remove_orphans && opts.reload);
    assert!(!opts.pager && !opts.no_pager);
    assert_eq!(opts.source.as_deref(), Some("deploy.yml"));
    assert_eq!(opts.args, ["--image", "alpine:latest"]);
    assert!(Cli::try_parse_from(["nanocl", "state", "diff"]).is_ok());
  }

  #[test]
  fn state_diff_pager_flags_accept_modes_and_reject_conflicts() {
    for (flags, pager, no_pager, json) in [
      (vec![], false, false, false),
      (vec!["--pager"], true, false, false),
      (vec!["--no-pager"], false, true, false),
      (vec!["--json", "--no-pager"], false, true, true),
    ] {
      let cli = Cli::try_parse_from(
        ["nanocl", "state", "diff"].into_iter().chain(flags),
      )
      .unwrap();
      let Command::State(state) = cli.command else {
        panic!("expected state")
      };
      let StateCommand::Diff(opts) = state.command else {
        panic!("expected diff")
      };
      assert_eq!(
        (opts.pager, opts.no_pager, opts.json),
        (pager, no_pager, json)
      );
    }
    for conflict in ["--no-pager", "--json"] {
      let error =
        Cli::try_parse_from(["nanocl", "state", "diff", "--pager", conflict])
          .err()
          .expect("conflicting pager flags must fail");
      assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
  }

  #[test]
  fn state_json_flags_require_yes_and_reject_follow() {
    for command in ["apply", "remove", "rm", "start", "stop"] {
      let cli =
        Cli::try_parse_from(["nanocl", "state", command, "--json", "-y"])
          .unwrap();
      let Command::State(state) = cli.command else {
        panic!("expected state command")
      };
      match state.command {
        StateCommand::Apply(opts) => assert!(opts.json && opts.skip_confirm),
        StateCommand::Remove(opts) => assert!(opts.json && opts.skip_confirm),
        StateCommand::Start(opts) => assert!(opts.json && opts.skip_confirm),
        StateCommand::Stop(opts) => assert!(opts.json && opts.skip_confirm),
        _ => panic!("expected apply, remove, start, or stop"),
      }
      assert!(
        Cli::try_parse_from(["nanocl", "state", command, "--json"]).is_err()
      );
    }
    assert!(
      Cli::try_parse_from([
        "nanocl", "state", "apply", "--json", "-y", "--follow"
      ])
      .is_err()
    );
  }

  #[test]
  fn state_compact_output_options_preserve_modes_and_reject_json_conflicts() {
    for command in ["apply", "status", "stats"] {
      let cli =
        Cli::try_parse_from(["nanocl", "state", command, "--wide"]).unwrap();
      let Command::State(state) = cli.command else {
        panic!("expected state command")
      };
      match state.command {
        StateCommand::Apply(opts) => assert!(opts.wide),
        StateCommand::Status(opts) => assert!(opts.wide),
        StateCommand::Stats(opts) => assert!(opts.wide),
        _ => panic!("expected compact-capable state command"),
      }
    }
    let cli = Cli::try_parse_from([
      "nanocl",
      "state",
      "diff",
      "--summary",
      "--no-pager",
      "--reload",
    ])
    .unwrap();
    let Command::State(state) = cli.command else {
      panic!("expected state command")
    };
    let StateCommand::Diff(opts) = state.command else {
      panic!("expected diff")
    };
    assert!(opts.summary && opts.no_pager && opts.reload);
    for args in [
      vec!["nanocl", "state", "apply", "-y", "--wide", "--json"],
      vec!["nanocl", "state", "diff", "--summary", "--json"],
    ] {
      assert_eq!(
        Cli::try_parse_from(args).err().unwrap().kind(),
        clap::error::ErrorKind::ArgumentConflict,
      );
    }
  }
}
