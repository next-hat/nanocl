use nanocl_error::http::HttpError;
use nanocl_error::http_client::{HttpClientError, HttpClientResult};
use nanocl_error::io::{FromIo, IoResult};
use ntex::client::error::{ClientError, ConnectError};
use ntex::client::{Client, ClientBuilder};

use crate::{
  models::InstallPlugin,
  version::{CHANNEL, VERSION},
};

#[cfg(any(feature = "vendored", test))]
fn should_probe_certs(
  file: Option<std::ffi::OsString>,
  dir: Option<std::ffi::OsString>,
) -> bool {
  file.is_none() && dir.is_none()
}

#[cfg(any(feature = "vendored", test))]
fn client_with_roots(
  file: Option<std::path::PathBuf>,
  dirs: Vec<std::path::PathBuf>,
) -> HttpClientResult<ClientBuilder> {
  use ntex::tls::client::{Openssl, TlsClientConfig};

  let tls = TlsClientConfig::new().openssl_hook(move |builder| {
    if let Some(file) = &file {
      builder.set_ca_file(file)?;
    }
    for dir in &dirs {
      builder.load_verify_locations(None, Some(dir))?;
    }
    Ok(())
  });
  Client::builder().tls(tls, Openssl).map_err(|err| {
    err
      .map_err_context(|| "Unable to configure installer TLS")
      .into()
  })
}

fn installer_client_builder() -> HttpClientResult<ClientBuilder> {
  // Vendored OpenSSL looks under /usr/local/ssl, which may not contain
  // the host's trust store. Leave explicit OpenSSL settings in charge.
  #[cfg(feature = "vendored")]
  if should_probe_certs(
    std::env::var_os("SSL_CERT_FILE"),
    std::env::var_os("SSL_CERT_DIR"),
  ) {
    let roots = openssl_probe::probe();
    return client_with_roots(roots.cert_file, roots.cert_dir);
  }
  Ok(Client::builder())
}

fn fetch_error(err: ClientError) -> HttpClientError {
  let context = || "Unable to fetch installer template";
  match err {
    ClientError::Connect(ConnectError::Disconnected(Some(cause))) => {
      cause.map_err_context(context).into()
    }
    err => err.map_err_context(context).into(),
  }
}

/// Fetch all manifests from the same CLI release.
async fn get(client: Client, path: &str) -> HttpClientResult<String> {
  let url = format!(
    "https://raw.githubusercontent.com/next-hat/nanocl/release/{CHANNEL}/bin/nanocl/{VERSION}/{path}"
  );
  let res = client
    .get(url)
    .send()
    .await
    .map_err(|err| fetch_error(err.into_error()))?;
  let status = res.status();
  if !status.is_success() {
    return Err(HttpClientError::HttpError(HttpError::new(
      status,
      format!("Unable to fetch installer template {path}"),
    )));
  }
  let body = res.body().await.map_err(|err| {
    err.map_err_context(|| "Unable to fetch installer template")
  })?;
  let body = String::from_utf8(body.to_vec()).map_err(|err| {
    err.map_err_context(|| "Unable to fetch installer template")
  })?;
  Ok(body)
}

/// A custom installer and its plugins always come from the same local tree.
fn template_path(
  template: Option<&str>,
  plugin: Option<&InstallPlugin>,
) -> std::path::PathBuf {
  let mut path = std::path::PathBuf::from(template.unwrap_or("installer.yml"));
  if let Some(plugin) = plugin {
    path.pop();
    path.push(format!("bin/{}/Statefile.yml", plugin.name));
  }
  path
}

pub async fn get_template(
  template: Option<&str>,
  plugin: Option<&InstallPlugin>,
) -> IoResult<String> {
  let path = template_path(template, plugin);
  match template {
    None => {
      let client =
        installer_client_builder()?.build(ntex::SharedCfg::default());
      Ok(get(client, &path.to_string_lossy()).await?)
    }
    Some(_) => Ok(std::fs::read_to_string(&path).map_err(|err| {
      err.map_err_context(|| {
        format!("Unable to read installer template {}", path.display())
      })
    })?),
  }
}

#[cfg(test)]
mod tests {
  use nanocl_error::io::IoError;

  use super::*;

  #[test]
  fn plugin_paths_follow_the_installer_source() {
    use std::path::Path;
    let local = Some("/custom/install-core.yml");
    assert_eq!(
      template_path(local, None),
      Path::new("/custom/install-core.yml")
    );
    assert_eq!(template_path(None, None), Path::new("installer.yml"));
    for plugin in crate::models::INSTALL_PLUGINS {
      let relative = format!("bin/{}/Statefile.yml", plugin.name);
      assert_eq!(template_path(None, Some(plugin)), Path::new(&relative));
      assert_eq!(
        template_path(local, Some(plugin)),
        Path::new("/custom").join(&relative)
      );
      assert_eq!(
        template_path(Some("installer.yml"), Some(plugin)),
        Path::new(&relative)
      );
    }
  }

  #[test]
  fn installer_respects_explicit_ca_paths() {
    assert!(should_probe_certs(None, None));
    assert!(!should_probe_certs(Some("custom.pem".into()), None));
    assert!(!should_probe_certs(None, Some("custom-certs".into())));
    assert!(!should_probe_certs(Some("".into()), None));
  }

  #[test]
  fn installer_reports_ca_file_and_directory_errors() {
    // OpenSSL looks up certificates lazily in directories, but rejects an
    // empty path immediately. Exercise the second directory as well.
    client_with_roots(None, vec![".".into()]).unwrap();
    for (file, dirs) in [
      (Some("".into()), vec![]),
      (None, vec![".".into(), "".into()]),
    ] {
      let err = IoError::from(client_with_roots(file, dirs).unwrap_err());
      assert_eq!(err.context(), Some("Unable to configure installer TLS"));
    }
  }

  #[ntex::test]
  async fn installer_disconnect_reports_tls_cause() {
    use ntex::client::ServiceRequest;
    use ntex::service::fn_layer;

    // Intercept the request before the transport can open a connection.
    let client = installer_client_builder()
      .unwrap()
      .middleware(fn_layer(async |mut req: ServiceRequest, _| {
        assert_eq!(req.head().method, ntex::http::Method::GET);
        assert_eq!(
          req.head().uri.to_string(),
          format!(
            "https://raw.githubusercontent.com/next-hat/nanocl/\
             release/{CHANNEL}/bin/nanocl/{VERSION}/installer.yml"
          )
        );
        let cause = std::io::Error::other("certificate verify failed");
        let err = ConnectError::Disconnected(Some(cause));
        Err(ClientError::Connect(err).into())
      }))
      .build(ntex::SharedCfg::default());
    let err = get(client, "installer.yml").await.unwrap_err();
    assert_eq!(
      err.to_string(),
      "Unable to fetch installer template: Certificate verify failed"
    );
  }

  #[test]
  fn installer_keeps_other_connection_errors() {
    for (cause, kind) in [
      (ClientError::Timeout, std::io::ErrorKind::TimedOut),
      (
        ClientError::Connect(ConnectError::Disconnected(None)),
        std::io::ErrorKind::ConnectionAborted,
      ),
    ] {
      let err = IoError::from(fetch_error(cause));
      assert_eq!(err.context(), Some("Unable to fetch installer template"));
      assert_eq!(err.inner.kind(), kind);
    }
  }
}
