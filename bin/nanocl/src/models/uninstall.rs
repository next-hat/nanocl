use clap::Parser;

/// `nanocl uninstall` available options
#[derive(Clone, Parser)]
pub struct UninstallOpts {
  /// Docker endpoint of the installation, normally unix:///var/run/docker.sock
  #[clap(long)]
  pub(crate) docker_host: Option<String>,
  /// Read a local installer template instead of the template from the CLI release
  #[clap(short, long)]
  pub(crate) template: Option<String>,
  /// Use Docker Desktop socket forwarding. The desktop-linux context enables it automatically
  #[clap(long = "docker-desktop")]
  pub(crate) is_docker_desktop: bool,
  /// Stream newline-delimited JSON to stdout. Records use schema_version 1
  /// and operation uninstall, with state, item and final result events.
  /// The statefile field identifies the supplied template
  #[clap(long)]
  pub(crate) json: bool,
}
