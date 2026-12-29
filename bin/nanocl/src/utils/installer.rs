use nanocl_error::http::HttpError;
use nanocl_error::http_client::{HttpClientError, HttpClientResult};
use nanocl_error::io::{FromIo, IoResult};
use ntex::client::Client;
use ntex::client::error::{ClientError, ConnectError};

use crate::version::{CHANNEL, VERSION};

fn installer_client() -> HttpClientResult<Client> {
  // Vendored OpenSSL looks under /usr/local/ssl, which may not contain
  // the host's trust store. Leave explicit OpenSSL settings in charge.
  #[cfg(feature = "vendored")]
  if std::env::var_os("SSL_CERT_FILE").is_none()
    && std::env::var_os("SSL_CERT_DIR").is_none()
  {
    use ntex::tls::client::{Openssl, TlsClientConfig};

    let roots = openssl_probe::probe();
    let tls = TlsClientConfig::new().openssl_hook(move |builder| {
      if let Some(file) = &roots.cert_file {
        builder.set_ca_file(file)?;
      }
      for dir in &roots.cert_dir {
        builder.load_verify_locations(None, Some(dir))?;
      }
      Ok(())
    });
    return Ok(
      Client::builder()
        .tls(tls, Openssl)
        .map_err(|err| {
          err.map_err_context(|| "Unable to configure installer TLS")
        })?
        .build(ntex::SharedCfg::default()),
    );
  }
  Ok(Client::new())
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

/// Get template from our GitHub repo for installation
async fn get() -> HttpClientResult<String> {
  let client = installer_client()?;
  let url = format!(
    "https://raw.githubusercontent.com/next-hat/nanocl/release/{CHANNEL}/bin/nanocl/{VERSION}/installer.yml"
  );
  let res = client
    .get(url)
    .send()
    .await
    .map_err(|err| fetch_error(err.into_error()))?;
  let status = res.status();
  if status.is_server_error() || status.is_client_error() {
    return Err(HttpClientError::HttpError(HttpError::new(
      status,
      "Unable to fetch installer template",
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

/// Get template from our GitHub repo or from the specified file if it's provided
pub async fn get_template(template: Option<String>) -> IoResult<String> {
  match template {
    None => {
      let template = get().await?;
      Ok(template)
    }
    Some(template) => {
      let template = std::fs::read_to_string(std::path::Path::new(&template))
        .map_err(|err| {
        err.map_err_context(|| "Unable to read installer template")
      })?;
      Ok(template)
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn installer_disconnect_reports_tls_cause() {
    let cause = std::io::Error::other("certificate verify failed");
    let err = fetch_error(ClientError::Connect(ConnectError::Disconnected(
      Some(cause),
    )));
    assert_eq!(
      err.to_string(),
      "Unable to fetch installer template: Certificate verify failed"
    );
  }
}
