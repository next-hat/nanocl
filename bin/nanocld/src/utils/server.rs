use std::{
  io::{Error, ErrorKind},
  os::unix::fs::{MetadataExt, PermissionsExt},
  path::Path,
};

use ntex::{
  tls::{
    Openssl,
    server::{AlpnMismatch, ClientAuth, TlsServerConfig},
    x509::{Certificate, Identity},
  },
  web,
};
use ntex_cors::Cors;
use openssl::{
  pkey::PKey,
  x509::{X509, store::X509StoreBuilder},
};

use nanocl_stubs::system::SslConfig;
use nanocl_utils::ntex::middlewares;

use crate::{models::SystemState, services, vars};

fn is_default_socket(path: &Path) -> bool {
  let default = Path::new(vars::DEFAULT_SOCKET);
  if path == default {
    return true;
  }
  // Directory aliases such as /var/run may lead to the same bound socket.
  // Compare the entries themselves so a symlink to a custom socket is distinct.
  if path.file_name() == default.file_name()
    && let (Ok(bound), Ok(expected)) =
      (path.symlink_metadata(), default.symlink_metadata())
  {
    return bound.dev() == expected.dev() && bound.ino() == expected.ino();
  }
  false
}

fn server_tls(ssl: &SslConfig) -> std::io::Result<TlsServerConfig> {
  let (Some(cert), Some(key), Some(ca)) =
    (&ssl.cert, &ssl.cert_key, &ssl.cert_ca)
  else {
    return Err(Error::new(
      ErrorKind::InvalidInput,
      "TLS requires --cert, --cert-key and --cert-ca",
    ));
  };
  // ntex needs PKCS#8. Keep accepting the traditional OpenSSL PEM formats.
  let key = PKey::private_key_from_pem(&std::fs::read(key)?)?;
  let identity =
    Identity::from_pem(&std::fs::read(cert)?, &key.private_key_to_pem_pkcs8()?)
      .map_err(Error::other)?;
  let ca = std::fs::read(ca)?;
  let roots = Certificate::from_pem_multi(&ca).map_err(Error::other)?;
  Ok(
    TlsServerConfig::new(identity)
      .alpn_mismatch(AlpnMismatch::Ignore)
      .client_auth(ClientAuth::Required(roots))
      .openssl_hook(move |builder| {
        // Preserve set_ca_file's full-chain verification. ntex otherwise
        // enables PARTIAL_CHAIN for every certificate in the bundle.
        let mut store = X509StoreBuilder::new()?;
        for cert in X509::stack_from_pem(&ca)? {
          store.add_cert(cert)?;
        }
        builder.set_cert_store(store.build());
        Ok(())
      }),
  )
}

/// This function will generate the HTTP server with the given configuration.
/// It will also bind the server to the given address.
/// The server will be returned.
/// NOTE: In development we bind the address to [http://0.0.0.0:8585](http://0.0.0.0:8585)
///       with an explorer on [http://0.0.0.0:8585/explorer/](http://0.0.0.0:8585/explorer/)
pub async fn generate(
  daemon_state: &SystemState,
) -> std::io::Result<ntex::server::Server> {
  log::info!("server::gen: start");
  let daemon_state_ptr = daemon_state.clone();
  #[cfg(test)]
  let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
  #[cfg(test)]
  let ready_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(ready_tx)));
  let mut server = web::server_with_config(
    async move || Ok::<_, std::io::Error>(daemon_state_ptr.clone()),
    async move |_| {
      let app = web::App::<SystemState>::new()
        .with_config(services::app_config())
        // ntex 4 runs middleware in registration order.
        .middleware(web::middleware::Logger::default())
        .middleware(middlewares::SerializeError)
        .middleware(middlewares::Versioning::new(vars::VERSION).finish())
        .middleware(Cors::new().build())
        .configure(services::ntex_config)
        .default_service(web::route().to(services::unhandled));
      #[cfg(not(test))]
      {
        app
      }
      #[cfg(test)]
      {
        // Routing is built during worker startup. ServiceFactory::create is
        // deferred until an accepted connection, so it cannot signal startup.
        let app = app.build();
        if let Some(ready_tx) = ready_tx.lock().unwrap().take() {
          let _ = ready_tx.send(());
        }
        app
      }
    },
  );
  let config = &daemon_state.inner.config;
  for host in &config.hosts {
    if let Some(addr) = host.strip_prefix("unix://") {
      server = match server.bind_uds(addr, ntex::SharedCfg::default()) {
        Err(err) => {
          log::error!("server::gen: {addr}: {err}");
          return Err(err);
        }
        Ok(server) => server,
      };
      // bind_uds replaces the old socket on restart. Set the mode on the new
      // socket before workers start, leaving custom listener modes alone.
      if is_default_socket(Path::new(addr)) {
        std::fs::set_permissions(addr, std::fs::Permissions::from_mode(0o770))?;
      }
    } else if let Some(addr) = host.strip_prefix("tcp://") {
      if let Some(ssl) = &config.ssl {
        log::debug!("server::gen: {addr}: with ssl");
        server = match server.bind_tls(
          addr,
          &server_tls(ssl)?,
          Openssl,
          ntex::SharedCfg::default(),
        ) {
          Err(err) => {
            log::error!("server::gen: {addr}: {err}");
            return Err(err);
          }
          Ok(server) => server,
        };
      } else {
        server = match server.bind(addr, ntex::SharedCfg::default()) {
          Err(err) => {
            log::error!("server::gen: {addr}: {err}");
            return Err(err);
          }
          Ok(server) => server,
        };
      }
    } else {
      log::error!(
        "server::gen: {} invalid protocol [tcp:// | unix://] allowed",
        host
      );
      return Err(std::io::Error::other(
        "invalid protocol [tcp:// | unix://] allowed",
      ));
    }
    log::info!("server::gen: {host}");
  }
  #[cfg(feature = "dev")]
  {
    server = server.bind("0.0.0.0:8585", ntex::SharedCfg::default())?;
    log::debug!("server::gen: dev mode http://0.0.0.0:8585");
    log::debug!(
      "server::gen: swagger available at http://0.0.0.0:8585/explorer/"
    );
  }
  server = server.disable_signals();
  let server = server.run();
  // Tests wait for a worker to construct the application routing before
  // starting a TLS handshake; binding the listener alone does not prove this.
  #[cfg(test)]
  ntex::time::timeout(std::time::Duration::from_secs(10), ready_rx)
    .await
    .map_err(|_| {
      std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "HTTP server application construction timed out",
      )
    })?
    .map_err(std::io::Error::other)?;
  log::info!("server::gen: ready");
  Ok(server)
}

/// Server init test
#[cfg(test)]
mod tests {
  use std::time::Duration;

  use clap::Parser;
  use nanocl_stubs::system::BinaryInfo;
  use ntex::http::StatusCode;
  use openssl::ssl::{SslConnector, SslFiletype, SslMethod, SslVerifyMode};

  use super::*;

  use crate::{cli::Cli, config, utils::tests::*};

  #[test]
  fn default_socket_ignores_redundant_path_components() {
    for path in [
      "/run/nanocl/nanocl.sock",
      "/run/nanocl/./nanocl.sock",
      "/run//nanocl/nanocl.sock",
    ] {
      assert!(is_default_socket(Path::new(path)));
    }
    assert!(!is_default_socket(Path::new("/run/nanocl/custom.sock")));
  }

  #[test]
  fn tls_rejects_incomplete_configuration_before_reading_files() {
    for (cert, cert_key, cert_ca) in [
      (None, Some("key"), Some("ca")),
      (Some("cert"), None, Some("ca")),
      (Some("cert"), Some("key"), None),
    ] {
      let config = SslConfig {
        cert: cert.map(str::to_owned),
        cert_key: cert_key.map(str::to_owned),
        cert_ca: cert_ca.map(str::to_owned),
        ..Default::default()
      };
      assert!(matches!(
        server_tls(&config),
        Err(err) if err.kind() == ErrorKind::InvalidInput
      ));
    }
  }

  fn init_test_config(cmd: Vec<&str>) -> Cli {
    before();
    let mut cmd = cmd.clone();
    let home = std::env::var("HOME").expect("Failed to get home dir");
    let state_dir = format!("{home}/.nanocl_dev/state");
    cmd.push("--state-dir");
    cmd.push(&state_dir);
    cmd.push("--store-addr");
    cmd.push("postgresql://root:root@store.nanocl.internal:26258/defaultdb");
    Cli::parse_from(cmd)
  }

  async fn test_config(
    args: Cli,
  ) -> Result<ntex::server::Server, std::io::Error> {
    let daemon_conf = config::init(&args).expect("Expect config to be valid");
    let daemon_state = SystemState::new(&daemon_conf)
      .await
      .expect("Init daemon state to be ok");
    generate(&daemon_state).await
  }

  async fn assert_config_ok(args: Cli) {
    assert!(
      test_config(args.clone()).await.is_ok(),
      "Expected success for {:#?}",
      args
    );
  }

  async fn assert_config_err(args: Cli) {
    assert!(
      test_config(args.clone()).await.is_err(),
      "Expected error for {:#?}",
      args
    );
  }

  /// Test to create a server on unix socket
  #[ntex::test]
  async fn server_on_tmp_unix_socket() {
    let args =
      init_test_config(vec!["nanocl", "-H", "unix:///tmp/nanocl_test.sock"]);
    assert_config_ok(args).await;
  }

  /// Test to create a server on tcp socket
  #[ntex::test]
  async fn server_on_tcp_socket() {
    let args = init_test_config(vec!["nanocl", "-H", "tcp://127.0.0.1:9999"]);
    assert_config_ok(args).await;
  }

  ///  Test to create 2 server on same tcp socket
  /// Expect the 2nd one to fail
  #[ntex::test]
  async fn server_on_same_tcp_socket() {
    let args = init_test_config(vec!["nanocl", "-H", "tcp://127.0.0.1:9888"]);
    assert_config_ok(args.clone()).await;
    assert_config_err(args).await;
  }

  /// Test with invalid host uri
  /// Expect the server to fail
  #[ntex::test]
  async fn server_on_invalid_host() {
    let args = init_test_config(vec!["nanocl", "-H", "not_valid"]);
    assert_config_err(args).await;
  }

  #[ntex::test]
  async fn ssl_valid_client() {
    let args = init_test_config(vec![
      "nanocl",
      "-H",
      "tcp://0.0.0.0:6443",
      "--cert",
      "../../tests/server.crt",
      "--cert-key",
      "../../tests/server.key",
      "--cert-ca",
      "../../tests/ca.crt",
    ]);
    assert_config_ok(args).await;
    // Configure SSL/TLS settings
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder
      .set_certificate_file("../../tests/client.crt", SslFiletype::PEM)
      .unwrap();
    builder
      .set_private_key_file("../../tests/client.key", SslFiletype::PEM)
      .unwrap();
    let client = ntex::client::Client::builder()
      .tls_connector(ntex::connect::openssl::SslConnector::new(builder.build()))
      .build(ntex::SharedCfg::default());
    let res = client
      .get("https://0.0.0.0:6443/v0.16/version")
      .timeout(Duration::from_secs(10))
      .send()
      .await
      .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let version = res.json::<BinaryInfo>().await.unwrap();
    assert_eq!(version.version, vars::VERSION);
  }

  #[ntex::test]
  async fn ssl_wrong_client() {
    let args = init_test_config(vec![
      "nanocl",
      "-H",
      "tcp://0.0.0.0:4443",
      "--cert",
      "../../tests/server.crt",
      "--cert-key",
      "../../tests/server.key",
      "--cert-ca",
      "../../tests/ca.crt",
    ]);
    assert_config_ok(args).await;
    // Configure SSL/TLS settings
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    let client = ntex::client::Client::builder()
      .tls_connector(ntex::connect::openssl::SslConnector::new(builder.build()))
      .build(ntex::SharedCfg::default());
    let res = client
      .get("https://0.0.0.0:4443/v0.16/version")
      .send()
      .await;
    assert!(res.is_err());
  }
}
