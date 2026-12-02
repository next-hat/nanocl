use clap::Parser;

#[derive(Parser)]
pub struct Cli {
  /// Path to nginx config directory
  #[clap(long, default_value = "/etc/nginx")]
  pub nginx_dir: String,
  /// Path to the Nginx controller state directory.
  #[clap(long, required_unless_present = "nitka_socket")]
  pub state_dir: Option<String>,
  /// Enable the experimental HTTP controller using Nitka's private Unix socket.
  #[clap(long, conflicts_with = "recover_nginx_fences")]
  pub nitka_socket: Option<std::path::PathBuf>,
  /// NanoCL callback socket for the experimental controller.
  #[clap(long, requires = "nitka_socket")]
  pub callback_socket: Option<std::path::PathBuf>,
  /// NanoCL daemon socket for the experimental controller.
  #[clap(long, requires = "nitka_socket")]
  pub nanocl_socket: Option<std::path::PathBuf>,
  /// Recover startup fences after stopping every old controller and nginx.
  #[clap(long, requires = "acknowledge_nginx_stopped")]
  pub recover_nginx_fences: bool,
  /// Confirm all controllers, nginx masters, workers, and launchers sharing
  /// this state directory or /run are stopped and prevented from restarting.
  #[clap(long, requires = "recover_nginx_fences")]
  pub acknowledge_nginx_stopped: bool,
}

impl Cli {
  pub(crate) fn nginx_state_dir(&self) -> &str {
    self
      .state_dir
      .as_deref()
      .expect("Nginx mode requires --state-dir")
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parse() {
    let args = Cli::parse_from([
      "ncproxy",
      "--nginx-dir",
      "/test/nginx",
      "--state-dir",
      "/test/state",
    ]);
    assert_eq!(args.nginx_dir, "/test/nginx");
    assert_eq!(args.state_dir.as_deref(), Some("/test/state"));
    let args = Cli::parse_from(["ncproxy", "--state-dir", "/test/state"]);
    assert_eq!(args.nginx_dir, "/etc/nginx");
    assert_eq!(args.state_dir.as_deref(), Some("/test/state"));
    let _ = Cli::try_parse();
  }

  #[test]
  fn nitka_mode_requires_an_explicit_management_socket() {
    let args = Cli::try_parse_from([
      "ncproxy",
      "--nitka-socket",
      "/test/nitka.sock",
      "--callback-socket",
      "/test/proxy.sock",
    ])
    .unwrap();
    assert!(args.state_dir.is_none());
    assert!(Cli::try_parse_from(["ncproxy"]).is_err());
    assert!(
      Cli::try_parse_from([
        "ncproxy",
        "--state-dir",
        "/test/state",
        "--callback-socket",
        "/test/proxy.sock",
      ])
      .is_err()
    );
  }

  #[test]
  fn recovery_requires_explicit_stopped_acknowledgement() {
    assert!(
      Cli::try_parse_from([
        "ncproxy",
        "--state-dir",
        "/test/state",
        "--recover-nginx-fences"
      ])
      .is_err()
    );
    assert!(
      Cli::try_parse_from([
        "ncproxy",
        "--state-dir",
        "/test/state",
        "--acknowledge-nginx-stopped"
      ])
      .is_err()
    );
    let cli = Cli::try_parse_from([
      "ncproxy",
      "--state-dir",
      "/test/state",
      "--recover-nginx-fences",
      "--acknowledge-nginx-stopped",
    ])
    .unwrap();
    assert!(cli.recover_nginx_fences && cli.acknowledge_nginx_stopped);
  }
}
