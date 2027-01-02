use clap::Parser;
use indicatif::{MultiProgress, ProgressBar};

use super::StateOutput;

/// Plugins shipped alongside the installer in a NanoCL release.
pub struct InstallPlugin {
  pub name: &'static str,
  pub description: &'static str,
  pub recommended: bool,
  pub socket: &'static str,
}

pub(crate) const INSTALL_PLUGINS: &[InstallPlugin] = &[
  InstallPlugin {
    name: "ncproxy",
    description: "HTTP, HTTPS and stream proxy",
    recommended: true,
    socket: "/run/nanocl/proxy.sock",
  },
  InstallPlugin {
    name: "ncdns",
    description: "DNS server",
    recommended: true,
    socket: "/run/nanocl/dns.sock",
  },
];

fn plugin_values() -> clap::builder::PossibleValuesParser {
  clap::builder::PossibleValuesParser::new(
    INSTALL_PLUGINS
      .iter()
      .map(|p| clap::builder::PossibleValue::new(p.name).help(p.description)),
  )
}

/// Progress display and output context for a direct Docker image pull.
pub struct ImagePullProgress<'a> {
  pub progress: &'a MultiProgress,
  pub summary: &'a ProgressBar,
  pub resource: &'a str,
  pub node: &'a str,
  pub output: Option<&'a StateOutput>,
}

/// `nanocl install` available options
#[derive(Clone, Parser)]
pub struct InstallOpts {
  /// Local Docker socket, for example unix:///var/run/docker.sock
  #[clap(long)]
  pub(crate) docker_host: Option<String>,
  /// Use Docker Desktop socket forwarding. The desktop-linux context enables it automatically
  #[clap(long = "docker-desktop")]
  pub(crate) is_docker_desktop: bool,
  /// The state directory to store the state of the nanocl daemon default is /var/lib/nanocl
  #[clap(long)]
  pub(crate) state_dir: Option<String>,
  /// The configuration directory to store the configuration of the nanocl daemon default is /etc/nanocl
  #[clap(long)]
  pub(crate) conf_dir: Option<String>,
  /// The gateway address to use for the nanocl daemon default is detected
  #[clap(long)]
  pub(crate) gateway: Option<String>,
  /// The hosts to use for the nanocl daemon default is detected
  #[clap(long)]
  pub(crate) advertise_addr: Option<String>,
  /// The hosts to use for the nanocl daemon default is detected
  #[clap(long)]
  pub(crate) daemon_hosts: Option<Vec<String>>,
  /// The group to use for the nanocl daemon default is nanocl
  #[clap(long)]
  pub(crate) group: Option<String>,
  /// The hostname to use for the nanocl daemon default is detected
  #[clap(long)]
  pub(crate) hostname: Option<String>,
  /// Read a local installer template. Resolve bin/ncproxy/Statefile.yml and
  /// bin/ncdns/Statefile.yml relative to its directory for selected plugins.
  /// By default, fetch the installer and plugins from the same CLI release
  #[clap(short, long)]
  pub(crate) template: Option<String>,
  /// Install only the named plugins alongside the core services without prompting
  #[clap(long, value_name = "NAME", num_args = 1.., value_parser = plugin_values())]
  pub(crate) plugins: Vec<String>,
  /// Install only the core services, leaving existing plugins untouched
  #[clap(long, conflicts_with = "plugins")]
  pub(crate) minimal: bool,
  /// Accept the recommended plugins without prompting
  #[clap(short = 'y', long)]
  pub(crate) yes: bool,
  /// Pull the core and selected plugin images again. Reuse existing core containers
  #[clap(short = 'p', long)]
  pub(crate) force_pull: bool,
  /// Attach to the container logs after installation
  #[clap(short = 'f')]
  pub(crate) follow: bool,
  /// Stream newline-delimited JSON to stdout. Records use schema_version 1
  /// and operation install, with state, item, image and final result events.
  /// The statefile field identifies the supplied template. Conflicts with -f
  #[clap(long, conflicts_with = "follow")]
  pub(crate) json: bool,
}

/// Arguments for the nanocl daemon used by the install template
#[derive(Clone)]
pub struct NanocldArg {
  /// Docker host to use
  pub(crate) docker_host: String,
  /// State directory to use
  pub(crate) state_dir: String,
  /// Configuration directory to use
  pub(crate) conf_dir: String,
  /// Public ip address of the current node
  pub(crate) gateway: String,
  /// Hosts to connect to
  pub(crate) hosts: Vec<String>,
  /// Hostname of the current node
  pub(crate) hostname: String,
  /// Group id to use
  pub(crate) gid: u32,
  /// Advertise address to broadcast to other nodes
  pub(crate) advertise_addr: String,
  /// Home directory of the current user
  pub(crate) home_dir: String,
  /// Specify if the docker host is docker desktop
  /// detected if docker context is desktop-linux
  pub(crate) is_docker_desktop: bool,
  /// Build channel used
  pub(crate) channel: String,
  /// Docker socket path inside the daemon container
  pub(crate) docker_uds_path: String,
  /// Docker Desktop exposes a separate raw socket on the host
  pub(crate) docker_uds_host_path: String,
}

/// Convert Nanocld to liquid::Object
impl From<NanocldArg> for liquid::Object {
  fn from(arg: NanocldArg) -> Self {
    liquid::object!({
      "docker_host": arg.docker_host,
      "state_dir": arg.state_dir,
      "conf_dir": arg.conf_dir,
      "gateway": arg.gateway,
      "hosts": arg.hosts,
      "hostname": arg.hostname,
      "gid": arg.gid,
      "advertise_addr": arg.advertise_addr,
      "is_docker_desktop": arg.is_docker_desktop,
      "home_dir": arg.home_dir,
      "channel": arg.channel,
      "docker_uds_path": arg.docker_uds_path,
      "docker_uds_host_path": arg.docker_uds_host_path,
    })
  }
}
